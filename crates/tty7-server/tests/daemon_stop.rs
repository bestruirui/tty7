use std::process::Command;
use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};

#[test]
fn stop_waits_for_exit_and_removes_the_runtime_file() {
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
    let runtime = tty7_common::config::read_json::<tty7_common::config::ServerRuntime>(&path)
        .unwrap()
        .unwrap();
    assert!(runtime.port.is_some());
    let pid = Pid::from_u32(runtime.pid.expect("the daemon publishes its PID"));
    let mut system = System::new().unwrap();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().without_tasks(),
    );
    let started = system
        .process(pid)
        .expect("the daemon is running")
        .start_time();
    server("--stop");
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().without_tasks(),
    );
    assert!(
        !system.process(pid).is_some_and(|process| {
            process.start_time() == started && process.status() != ProcessStatus::Zombie
        }),
        "--stop returned while the daemon was still running"
    );
    assert!(!path.try_exists().unwrap());
}
