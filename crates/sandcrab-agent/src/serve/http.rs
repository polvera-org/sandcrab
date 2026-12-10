use super::runtime::ServeCore;
use super::wire::{ApiError, ErrorType};
use crate::cli::{Cli, ServeArgs};
use crate::llm::provider::Secret;
use anyhow::{Context, ensure};
use bytes::Bytes;
use http::{Request, Response};
use http_body_util::{BodyExt, Full, combinators::UnsyncBoxBody};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use sha2::{Digest, Sha256};
use std::convert::Infallible;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use subtle::ConstantTimeEq;
use tokio::net::{TcpListener, UnixListener};

pub(super) type Body = UnsyncBoxBody<Bytes, Infallible>;

pub(super) fn json(status: u16, value: impl serde::Serialize) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(
            Full::new(Bytes::from(
                serde_json::to_vec(&value).expect("JSON response"),
            ))
            .boxed_unsync(),
        )
        .unwrap()
}

struct SocketFile(PathBuf, u64, u64);
impl Drop for SocketFile {
    fn drop(&mut self) {
        if std::fs::symlink_metadata(&self.0).is_ok_and(|m| (m.dev(), m.ino()) == (self.1, self.2))
        {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

async fn unix(path: &Path) -> anyhow::Result<(UnixListener, SocketFile)> {
    let dir = path.parent().context("socket needs a parent directory")?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let m = std::fs::symlink_metadata(dir)?;
    let uid = rustix::process::geteuid().as_raw();
    ensure!(
        m.is_dir() && m.uid() == uid && m.mode() & 0o777 == 0o700,
        "socket directory must be owned by this user with mode 0700"
    );
    let directory = std::fs::File::open(dir)?;
    rustix::fs::flock(
        &directory,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )
    .context("another socket is being bound in this directory")?;
    match std::fs::symlink_metadata(path) {
        Ok(m) => {
            ensure!(
                m.file_type().is_socket() && m.uid() == uid,
                "socket path contains another file"
            );
            match tokio::net::UnixStream::connect(path).await {
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                    std::fs::remove_file(path)?
                }
                _ => anyhow::bail!("socket is already in use"),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    let tmp = dir.join(format!(".s{}", std::process::id()));
    let listener = UnixListener::bind(&tmp)?;
    let m = std::fs::symlink_metadata(&tmp)?;
    let mut guard = SocketFile(tmp.clone(), m.dev(), m.ino());
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&tmp, path)?;
    guard.0 = path.to_owned();
    Ok((listener, guard))
}

pub async fn run(cli: &Cli, args: &ServeArgs) -> anyhow::Result<u8> {
    let token = match &args.bearer_token_file {
        Some(path) => Some(Secret::new(
            std::fs::read_to_string(path)?
                .trim_end_matches(['\r', '\n'])
                .to_owned(),
        )),
        None => args.bearer_token.clone(),
    };
    if let Some(t) = &token {
        ensure!(
            !t.expose().is_empty() && t.expose().bytes().all(|b| b.is_ascii_graphic()),
            "invalid bearer token"
        );
    }
    if let Some(addr) = args.listen {
        ensure!(addr.ip().is_loopback(), "TCP listener must be loopback");
        ensure!(token.is_some(), "TCP listener requires a bearer token");
    }
    let core = Arc::new(ServeCore::new(cli, args).await?);
    let token = Arc::new(token);
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let stop = async {
        tokio::select! { _ = term.recv()=>(), _ = tokio::signal::ctrl_c()=>() }
    };
    if let Some(addr) = args.listen {
        let listener = TcpListener::bind(addr).await?;
        eprintln!("listening on {}", listener.local_addr()?);
        let listener = &listener;
        accept_loop(
            || async move { listener.accept().await.map(|(io, _)| io) },
            stop,
            |io: tokio::net::TcpStream| serve_conn(io, core.clone(), token.clone()),
        )
        .await;
    } else {
        let path = args
            .socket
            .clone()
            .unwrap_or(crate::session::state_root(cli)?.join("agent/serve.sock"));
        let (listener, _guard) = unix(&path).await?;
        eprintln!("listening on {}", path.display());
        let listener = &listener;
        accept_loop(
            || async move { listener.accept().await.map(|(io, _)| io) },
            stop,
            |conn: tokio::net::UnixStream| {
                if conn
                    .peer_cred()
                    .is_ok_and(|c| c.uid() == rustix::process::geteuid().as_raw())
                {
                    serve_conn(conn, core.clone(), token.clone());
                }
            },
        )
        .await;
    }
    core.shutdown().await;
    Ok(0)
}

/// Serve accepted connections until `stop`. A failed accept is logged and retried after a
/// pause: errors such as `EMFILE` or `ECONNABORTED` pass, and the daemon must stay up to
/// shut its live sandboxes down. The pause keeps an error that repeats from spinning.
async fn accept_loop<C, F, A>(
    mut accept: A,
    stop: impl Future<Output = ()>,
    mut serve: impl FnMut(C),
) where
    A: FnMut() -> F,
    F: Future<Output = std::io::Result<C>>,
{
    tokio::pin!(stop);
    loop {
        tokio::select! {
            () = &mut stop => break,
            conn = accept() => match conn {
                Ok(conn) => serve(conn),
                Err(e) => {
                    eprintln!("accept: {e}");
                    tokio::time::sleep(ACCEPT_RETRY).await;
                }
            },
        }
    }
}

const ACCEPT_RETRY: std::time::Duration = std::time::Duration::from_millis(100);

fn serve_conn(
    io: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    core: Arc<ServeCore>,
    token: Arc<Option<Secret>>,
) {
    tokio::spawn(async move {
        let service = hyper::service::service_fn(move |req: Request<Incoming>| {
            let core = core.clone();
            let token = token.clone();
            async move {
                let result = if token.as_ref().as_ref().is_some_and(|t| {
                    !req.headers()
                        .get("authorization")
                        .and_then(|h| h.to_str().ok())
                        .and_then(|s| s.strip_prefix("Bearer "))
                        .is_some_and(|s| {
                            bool::from(
                                Sha256::digest(t.expose().as_bytes())
                                    .ct_eq(&Sha256::digest(s.as_bytes())),
                            )
                        })
                }) {
                    Err(ApiError::new(
                        ErrorType::AuthenticationError,
                        "invalid bearer token",
                        None,
                        None,
                    ))
                } else {
                    core.route(req).await
                };
                Ok::<_, Infallible>(result.unwrap_or_else(|e| json(e.status, e.body)))
            }
        });
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(io), service)
            .await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn accept_errors_do_not_stop_the_listener() {
        // Popped from the back: a connection, a failed accept, another connection.
        let mut accepts = vec![
            Ok(2),
            Err(std::io::Error::other("too many open files")),
            Ok(1),
        ];
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let mut stop = Some(stop);
        let mut served = Vec::new();
        accept_loop(
            || {
                let next = accepts.pop();
                async move {
                    match next {
                        Some(result) => result,
                        None => std::future::pending::<std::io::Result<u32>>().await,
                    }
                }
            },
            async {
                let _ = stopped.await;
            },
            |conn| {
                served.push(conn);
                if served.len() == 2 {
                    stop.take().unwrap().send(()).unwrap();
                }
            },
        )
        .await;
        assert_eq!(served, [1, 2]);
    }
}
