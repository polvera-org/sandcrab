//! What a token source that keeps a sign-in in a file needs, whatever the sign-in: the
//! unverified claims of a JWT (to decide when to refresh), the check that a credential file
//! is private, the check that it can be replaced, an exclusive lock beside it, and the
//! atomic replacement of the file (a private temporary file renamed over it).
//!
//! Nothing here reads or prints a token: errors name the file and the I/O error only.

use std::path::{Path, PathBuf};

use base64::Engine;
use serde_json::Value;

/// The claims of a JWT, unverified: only used to decide when to refresh and to compare
/// claims of a token that came straight from the issuer over TLS.
#[must_use]
pub fn jwt_claims(jwt: &str) -> Option<serde_json::Map<String, Value>> {
    let payload = jwt.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    match serde_json::from_slice::<Value>(&bytes).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// The `exp` claim of a JWT, unverified.
#[must_use]
pub fn jwt_exp(jwt: &str) -> Option<i64> {
    jwt_claims(jwt)?.get("exp")?.as_i64()
}

/// The error code of a token endpoint's answer: `{"error": "code"}`,
/// `{"error": {"code": ...}}` or `{"code": ...}`, cut to a safe alphabet. Never the body
/// itself: it may echo a token.
#[must_use]
pub fn oauth_error_code(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    let code = [&v["error"], &v["error"]["code"], &v["code"]]
        .into_iter()
        .find_map(|c| c.as_str())?;
    let clean: String = code
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(64)
        .collect();
    (!clean.is_empty()).then_some(clean)
}

/// Refuse a credential file that others can read, like `ssh` refuses such a key. The
/// message names the file and its mode, never its content.
pub fn check_private(file: &Path, meta: &std::fs::Metadata) -> Result<(), String> {
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", file.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(format!(
                "{} holds sign-in tokens and is accessible to group or others (mode {mode:03o}): \
                 run `chmod 600` on it",
                file.display()
            ));
        }
    }
    Ok(())
}

/// Before a refresh whose result must be stored: the file must be replaceable (not
/// read-only, not hard-linked, writable), because a rotated refresh token that is not
/// stored leaves the file with one that no longer works.
pub fn check_replaceable(file: &Path) -> std::io::Result<()> {
    let meta = std::fs::metadata(file)?;
    if meta.permissions().readonly() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "the file is read-only",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() > 1 {
            return Err(std::io::Error::other("the file is hard-linked"));
        }
    }
    std::fs::OpenOptions::new().write(true).open(file)?;
    Ok(())
}

/// An exclusive lock on `lock_file` (created when missing, mode 0600), held until the
/// returned file is dropped. Blocks: call it off the async runtime (`spawn_blocking`).
pub fn lock(lock_file: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let f = opts.open(lock_file)?;
    f.lock()?;
    Ok(f)
}

/// Create `dir` (and its parents) with mode 0700 when it is missing.
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)
}

/// Replace `file` with `bytes` atomically: a new file in the same directory, private
/// (0600) from its first byte, synced, then renamed over `file`. A symlink keeps its
/// target (the target is replaced). The temporary file is removed on failure.
pub fn write_private(file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let target: PathBuf = match std::fs::canonicalize(file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => file.to_path_buf(),
        Err(e) => return Err(e),
    };
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    let name = target
        .file_name()
        .map_or_else(|| "tokens".into(), |n| n.to_string_lossy().into_owned());
    let tmp = dir.join(format!(".{name}-{}.tmp", uuid::Uuid::new_v4().simple()));
    let write = || -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, &target)
    };
    let res = write();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::json;

    use super::*;

    /// A JWT-shaped token with the given claims (no signature worth the name).
    pub(crate) fn jwt_with(claims: &Value, tag: &str) -> String {
        let b64 =
            |v: &Value| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string());
        format!("{}.{}.sig-{tag}", b64(&json!({"alg": "none"})), b64(claims))
    }

    /// A JWT-shaped token with the given `exp`.
    pub(crate) fn jwt(exp: i64, tag: &str) -> String {
        jwt_with(&json!({"exp": exp, "tag": tag}), tag)
    }

    pub(crate) fn mode(file: &Path) -> u32 {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(file).unwrap().permissions().mode() & 0o777
        }
        #[cfg(not(unix))]
        {
            let _ = file;
            0o600
        }
    }

    pub(crate) fn set_mode(file: &Path, mode: u32) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(not(unix))]
        let _ = (file, mode);
    }

    #[test]
    fn claims_and_private_writes() {
        assert_eq!(jwt_exp(&jwt(1234, "x")), Some(1234));
        assert_eq!(jwt_exp("opaque"), None);
        assert_eq!(jwt_exp("a.!!.c"), None);
        assert_eq!(
            jwt_claims(&jwt_with(&json!({"aud": "c"}), "x")).unwrap()["aud"],
            "c"
        );

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tokens.json");
        write_private(&file, b"one").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"one");
        #[cfg(unix)]
        assert_eq!(mode(&file), 0o600);
        // A file that was readable by others is replaced by a private one.
        set_mode(&file, 0o644);
        write_private(&file, b"two").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"two");
        #[cfg(unix)]
        assert_eq!(mode(&file), 0o600);
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["tokens.json"], "no temporary file is left");

        let meta = std::fs::metadata(&file).unwrap();
        assert!(check_private(&file, &meta).is_ok());
        #[cfg(unix)]
        {
            set_mode(&file, 0o640);
            let meta = std::fs::metadata(&file).unwrap();
            let e = check_private(&file, &meta).unwrap_err();
            assert!(e.contains("group or others") && e.contains("640"), "{e}");
            set_mode(&file, 0o600);
            std::fs::hard_link(&file, dir.path().join("second")).unwrap();
            assert!(check_replaceable(&file).is_err());
        }
        let l = lock(&dir.path().join("tokens.lock")).unwrap();
        drop(l);
    }
}
