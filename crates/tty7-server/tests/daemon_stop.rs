use std::process::Command;

#[test]
fn stop_waits_for_lock_release_and_removes_the_runtime_file() {
    let home = tempfile::tempdir().unwrap();
    tty7_common::paths::set_config_dir(home.path().join(tty7_common::paths::CONFIG_SUBDIR));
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
    let runtime = tty7_common::config::read_json::<tty7_common::config::ServerRuntime>(&path)
        .unwrap()
        .unwrap();
    assert!(runtime.port.is_some());
    server("--stop");
    let tty7_common::singleton::Claim::Held(seat) = tty7_common::singleton::claim() else {
        panic!("--stop returned while the daemon still held the server lock");
    };
    drop(seat);
    assert!(!path.try_exists().unwrap());
}
