//! The SDK's `ServerClient` against a server on core's `FakeBackend`. The same client over real
//! processes: `crates/sandcrab-cli/tests/server_ssh.rs`.

mod common;

use std::collections::BTreeMap;

use common::{Harness, new_id};
use sandcrab_sdk::core::ProcessEvent;
use sandcrab_sdk::protocol::api::{ApiError, ProcessSpawnParams, SandboxCreate, SandboxListParams};
use sandcrab_sdk::protocol::{MAX_FRAME_LEN, ProcessOpenParams};
use sandcrab_sdk::server_client::{ServerClient, ServerClientError};
use sandcrab_sdk::{SandboxError, StdinMode};

fn labelled(name: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("name".to_owned(), name.to_owned())])
}

fn program(sandbox_id: &str, argv: &[&str]) -> ProcessSpawnParams {
    let argv = argv.iter().map(|a| (*a).to_owned()).collect();
    let mut open = ProcessOpenParams::new(new_id(), argv);
    open.stdin = StdinMode::Pipe;
    ProcessSpawnParams {
        sandbox_id: sandbox_id.to_owned(),
        open,
    }
}

#[tokio::test]
async fn sandboxes_are_created_listed_and_destroyed_and_errors_say_what_happened() {
    let mut h = Harness::new(|_, _| {}).await;
    let c = ServerClient::new(&h.socket);
    let mut create = SandboxCreate::new("base");
    create.labels = labelled("one");
    create.ttl_secs = Some(None);
    let one = c.create(&create).await.unwrap();
    assert_eq!(one.expires_at, None, "an explicit null: no TTL");
    create.labels = labelled("two");
    c.create(&create).await.unwrap();

    assert_eq!(
        c.list(&SandboxListParams::default()).await.unwrap().len(),
        2
    );
    let only_one = SandboxListParams {
        labels: labelled("one"),
        ..SandboxListParams::default()
    };
    // `sandbox.list` reports the forward counters as zero, and there are none here.
    assert_eq!(c.list(&only_one).await.unwrap(), std::slice::from_ref(&one));
    assert!(c.destroy(&one.sandbox_id).await.unwrap());
    assert!(!c.destroy(&one.sandbox_id).await.unwrap(), "already gone");
    assert!(c.list(&only_one).await.unwrap().is_empty());

    let gone = c.spawn(&program(&one.sandbox_id, &["echo"])).await;
    assert!(
        matches!(
            gone,
            Err(ServerClientError::Refused(ApiError::SandboxNotFound(_)))
        ),
        "{gone:?}"
    );
    let huge = program(&one.sandbox_id, &[&"x".repeat(MAX_FRAME_LEN)]);
    let huge = c.spawn(&huge).await.map(drop);
    assert!(
        matches!(huge, Err(ServerClientError::Unsendable(_))),
        "{huge:?}"
    );
    h.stop().await.unwrap();
    let down = c.list(&only_one).await;
    assert!(
        matches!(down, Err(ServerClientError::Unreachable { .. })),
        "{down:?}"
    );
}

#[tokio::test]
async fn a_process_carries_bytes_both_ways_until_its_exit() {
    let h = Harness::new(|_, _| {}).await;
    let c = ServerClient::new(&h.socket);
    let sb = c.create(&SandboxCreate::new("base")).await.unwrap();
    let data: Vec<u8> = (0..1 << 20).map(|i| (i % 251) as u8).collect();

    let (mut stdin, mut output) = c.spawn(&program(&sb.sandbox_id, &["echo"])).await.unwrap();
    let send = async {
        stdin.write(&data).await.unwrap();
        stdin.close().await.unwrap();
    };
    let receive = async {
        let mut got = Vec::new();
        loop {
            match output.next().await.unwrap() {
                Some(ProcessEvent::Stdout(d)) => got.extend_from_slice(&d),
                Some(ProcessEvent::Exit(exit)) => break (got, exit),
                other => panic!("{other:?}"),
            }
        }
    };
    let ((), (got, exit)) = tokio::join!(send, receive);
    assert!(got == data, "the bytes arrive unchanged and in order");
    assert_eq!(exit.code, Some(0));

    // A connection that ends without an exit is an error, never an end of the output.
    let (_stdin, mut output) = c
        .spawn(&program(&sb.sandbox_id, &["hangup"]))
        .await
        .unwrap();
    let end = loop {
        match output.next().await {
            Ok(Some(ProcessEvent::Stdout(_))) => {}
            other => break other,
        }
    };
    assert!(matches!(end, Err(SandboxError::Lost(_))), "{end:?}");
}
