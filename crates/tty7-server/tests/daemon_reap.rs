#![cfg(unix)]

use std::process::Command;

#[test]
fn stop_uses_the_singleton_when_the_endpoint_file_is_missing() {
    let home = tempfile::tempdir().unwrap();
    let server = |arg: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_tty7-server"))
            .arg(arg)
            .env("HOME", home.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let runtime = home
        .path()
        .join(tty7_common::paths::CONFIG_SUBDIR)
        .join("runtime.json");
    server("--daemon");
    std::fs::remove_file(&runtime).unwrap();
    server("--stop");
    let stopped = tty7_common::config::read_json::<tty7_common::config::ServerRuntime>(&runtime)
        .unwrap()
        .unwrap();
    assert!(stopped.port.is_none() && stopped.token.is_none());
}
