use std::process::Command;

#[test]
fn stop_waits_for_exit_and_withdraws_the_endpoint() {
    let home = tempfile::tempdir().unwrap();
    let server = |arg: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_tty7-server"))
            .arg(arg)
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let path = home
        .path()
        .join(tty7_common::paths::CONFIG_SUBDIR)
        .join("runtime.json");
    server("--daemon");
    let before = tty7_common::config::read_json::<tty7_common::config::ServerRuntime>(&path)
        .unwrap()
        .unwrap();
    assert!(before.port.is_some() && before.pid.is_some());
    server("--stop");
    let after = tty7_common::config::read_json::<tty7_common::config::ServerRuntime>(&path)
        .unwrap()
        .unwrap();
    assert_eq!(after.pid, before.pid);
    assert!(after.port.is_none() && after.token.is_none());
}
