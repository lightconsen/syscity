#![cfg(unix)]
//! Contract tests for the SSH remote adapter's local process boundary.
//!
//! A fake `ssh` executable on PATH records the argv and stdin the adapter
//! builds, and can fail or hang on demand. This exercises the real command
//! spawning, timeout and clipboard paths without a reachable SSH server.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use syscity_computer::{
    ComputerAdapter, ComputerError, DesktopAction, RemoteControlAdapter, RemoteControlConfig,
};

fn fake_ssh_script() -> &'static str {
    r#"#!/bin/sh
last=""
for arg in "$@"; do
  last="$arg"
done
printf '%s\n' "$*" >> "$FAKE_SSH_DIR/argv.log"
if [ -f "$FAKE_SSH_DIR/sleep" ]; then
  exec sleep 2
fi
if [ -f "$FAKE_SSH_DIR/fail" ]; then
  echo "remote boom" >&2
  exit 7
fi
if [ -f "$FAKE_SSH_DIR/read-stdin" ]; then
  cat > "$FAKE_SSH_DIR/stdin.out"
  exit 0
fi
case "$last" in
  *"xclip -o"*) printf 'clipboard-text' ;;
  *) printf 'ok' ;;
esac
"#
}

#[tokio::test]
async fn ssh_adapter_builds_commands_handles_stdin_failures_and_timeouts() {
    let dir = tempfile::tempdir().expect("fake ssh temp dir");
    let bin = dir.path().join("bin");
    fs::create_dir(&bin).expect("fake ssh bin dir");
    let fake_ssh = bin.join("ssh");
    fs::write(&fake_ssh, fake_ssh_script()).expect("write fake ssh");
    let mut permissions = fs::metadata(&fake_ssh)
        .expect("fake ssh metadata")
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_ssh, permissions).expect("make fake ssh executable");

    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![bin];
    paths.extend(std::env::split_paths(&old_path));
    let path = std::env::join_paths(paths).expect("join fake ssh PATH");
    std::env::set_var("PATH", path);
    std::env::set_var("FAKE_SSH_DIR", dir.path());

    let config = RemoteControlConfig {
        host: "fake-host".to_string(),
        user: "tester".to_string(),
        port: 2222,
        display: Some(":7".to_string()),
        connect_timeout: Duration::from_secs(2),
        ..RemoteControlConfig::default()
    };
    let adapter = RemoteControlAdapter::new_unchecked(config, Arc::new(PathBuf::from(dir.path())));

    let read = adapter
        .execute(DesktopAction::ClipboardGet)
        .await
        .expect("fake ssh clipboard read");
    assert!(read.success, "clipboard read failed: {read:?}");
    assert!(
        read.message.contains("clipboard-text"),
        "fake ssh output was not returned: {read:?}"
    );
    let log = fs::read_to_string(dir.path().join("argv.log")).expect("ssh argv log");
    assert!(
        log.contains("tester@fake-host") && log.contains("-p 2222"),
        "destination/port missing from ssh argv: {log}"
    );
    assert!(
        log.contains("DISPLAY=:7 xclip -o -selection clipboard"),
        "remote display prefix or clipboard command missing: {log}"
    );

    fs::write(dir.path().join("read-stdin"), b"").expect("stdin marker");
    let wrote = adapter
        .execute(DesktopAction::ClipboardSet {
            text: "ssh-stdin-payload".to_string(),
        })
        .await
        .expect("fake ssh clipboard write");
    assert!(wrote.success, "clipboard write failed: {wrote:?}");
    let stdin_payload =
        fs::read_to_string(dir.path().join("stdin.out")).expect("captured fake ssh stdin");
    assert_eq!(stdin_payload, "ssh-stdin-payload");

    fs::remove_file(dir.path().join("read-stdin")).expect("remove stdin marker");
    fs::write(dir.path().join("fail"), b"").expect("fail marker");
    match adapter.execute(DesktopAction::ClipboardGet).await {
        Err(ComputerError::Other(message)) => {
            assert!(
                message.contains("Remote command 'xclip' failed")
                    && message.contains("remote boom"),
                "remote failure detail lost: {message}"
            );
        }
        other => panic!("expected a remote command failure, got {other:?}"),
    }
    fs::remove_file(dir.path().join("fail")).expect("remove fail marker");

    fs::write(dir.path().join("sleep"), b"").expect("sleep marker");
    let timeout_adapter = RemoteControlAdapter::new_unchecked(
        RemoteControlConfig {
            host: "fake-host".to_string(),
            user: "tester".to_string(),
            port: 2222,
            display: Some(":7".to_string()),
            connect_timeout: Duration::from_millis(500),
            ..RemoteControlConfig::default()
        },
        Arc::new(PathBuf::from(dir.path())),
    );
    let started = Instant::now();
    match timeout_adapter.execute(DesktopAction::ClipboardGet).await {
        Err(ComputerError::Other(message)) => {
            assert!(
                message.contains("did not finish within") && message.contains("SSH command failed"),
                "timeout detail lost: {message}"
            );
        }
        other => panic!("expected a timed-out remote command, got {other:?}"),
    }
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "ssh timeout waited for the remote command instead of the configured bound"
    );
}
