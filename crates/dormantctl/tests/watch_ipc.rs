#![cfg(unix)]

use std::time::Duration;

use assert_cmd::cargo::cargo_bin_cmd;
use dormant_core::ipc_proto::IpcRequest;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

#[tokio::test]
async fn watch_prints_events_then_exits_nonzero_on_a_malformed_frame() {
    for (args, expected) in [
        (&["watch"][..], "config reloaded\n"),
        (
            &["watch", "--json"][..],
            "{\"event\":\"config_reloaded\"}\n",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("dormant.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let daemon = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut request = String::new();
            stream.read_line(&mut request).await.unwrap();
            assert_eq!(
                serde_json::from_str::<IpcRequest>(&request).unwrap(),
                IpcRequest::Events
            );
            stream
                .get_mut()
                .write_all(
                    b"{\"event\":\"subscribed\"}\n{\"event\":\"config_reloaded\"}\nnot JSON\n",
                )
                .await
                .unwrap();
        });

        let output = tokio::task::spawn_blocking(move || {
            cargo_bin_cmd!("dormantctl")
                .arg("--socket")
                .arg(socket)
                .args(args)
                .timeout(Duration::from_secs(5))
                .output()
        })
        .await
        .unwrap()
        .unwrap();

        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "watch must fail: {stderr}");
        assert!(
            stderr.contains("event stream failed: parse daemon event"),
            "{stderr}"
        );
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            expected,
            "watch must print the event without printing the readiness frame ({args:?})"
        );
        daemon.await.unwrap();
    }
}
