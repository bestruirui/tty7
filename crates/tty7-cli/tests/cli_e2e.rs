use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

fn main() {
    if std::env::var_os("TTY7_CLI_E2E_SERVER").is_some() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(tty7_server::grpc::serve()).unwrap();
        return;
    }
    let server = Server::start();
    let created = server.json(&["new", server.home.path().to_str().unwrap()]);
    let workspace = created["workspace"]["id"].as_str().unwrap();
    let pane_id = created["tab"]["layout"]["paneId"].as_str().unwrap();
    let pane = format!("%{pane_id}");
    server.ok(&["wait", &pane, "--until", "free", "--timeout", "15"]);
    let command = if cfg!(windows) {
        "$cli_test_value = 'exec-output'; Write-Output ('cli-round-' + 'trip')"
    } else {
        "cli_test_value=exec-output; printf '%s\\n' cli-round-''trip"
    };
    server.ok(&["send", &pane, command, "--enter"]);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let captured = server.ok(&["capture", &pane, "--plain"]);
        if captured.contains("cli-round-trip") {
            assert!(!captured.contains('\x1b'));
            break;
        }
        assert!(
            Instant::now() < deadline,
            "capture did not receive shell output; last capture: {captured:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        server.json(&["wait", &pane, "--until", "no-agent,free", "--timeout", "1"])["status"],
        "no-agent"
    );
    server.ok(&["wait", &pane, "--until", "free", "--timeout", "15"]);
    let command = if cfg!(windows) {
        "Write-Output $cli_test_value; cmd.exe /d /c exit 7"
    } else {
        "printf '%s\\n' \"$cli_test_value\"; (exit 7)"
    };
    let executed = server.run(&["exec", &pane, "--timeout", "15", "--json", "--", command]);
    assert_eq!(executed.status.code(), Some(7), "{executed:?}");
    let report: Value = serde_json::from_slice(&executed.stdout).unwrap();
    assert_eq!(report["pane"], pane_id);
    assert_eq!(report["exit"], 7);
    assert_eq!(report["output"].as_str().unwrap().trim(), "exec-output");
    let blocked = if cfg!(windows) {
        "Write-Output 'before-timeout'; while (!(Test-Path exec-release)) { Start-Sleep -Milliseconds 100 }; Set-Content exec-finished done"
    } else {
        "echo before-timeout; while [ ! -f exec-release ]; do sleep 0.1; done; echo done > exec-finished"
    };
    let timed = server.run(&["exec", &pane, "--timeout", "2", "--json", "--", blocked]);
    assert_eq!(timed.status.code(), Some(124), "{timed:?}");
    let report: Value = serde_json::from_slice(&timed.stdout).unwrap();
    assert_eq!(report["timed_out"], true);
    assert_eq!(report["output"].as_str().unwrap().trim(), "before-timeout");
    std::fs::write(server.home.path().join("exec-release"), b"").unwrap();
    server.ok(&["wait", &pane, "--until", "free", "--timeout", "15"]);
    assert!(server.home.path().join("exec-finished").is_file());

    let split = server.json(&["split", &pane, "--horizontal"]);
    assert!(split["layout"]["split"].is_object());
    server.ok(&[
        "tab",
        "close",
        &format!("@{}", split["id"].as_str().unwrap()),
    ]);
    let tree = server.json(&["ws", "tree", workspace]);
    assert!(tree["panes"].as_array().unwrap().is_empty());

    let shell = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
    let prefix: &[&str] = if cfg!(windows) {
        &["/d", "/c"]
    } else {
        &["-c"]
    };
    let mut args = vec!["run", "--", shell];
    args.extend(prefix);
    args.push("echo streamed-output");
    assert!(server.ok(&args).contains("streamed-output"));
    *args.last_mut().unwrap() = "exit 7";
    assert_eq!(server.run(&args).status.code(), Some(7));
    server.ok(&["ws", "rm", workspace]);
    println!("CLI create/split/close, send/capture and command output/exit passed");
}

struct Server {
    child: Child,
    home: tempfile::TempDir,
}

impl Server {
    fn start() -> Self {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp");
        std::fs::create_dir_all(&root).unwrap();
        let home = tempfile::tempdir_in(root).unwrap();
        let config = home.path().join(tty7_common::paths::CONFIG_SUBDIR);
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("server.json"),
            serde_json::to_vec(&serde_json::json!({
                "restoreSession": true, "restoreAgentSessions": false,
                "workingDirectory": {"strategy": "WORKING_DIRECTORY_STRATEGY_INHERIT"},
                "shell": {"program": if cfg!(windows) { "powershell.exe" } else { "/bin/bash" }}
            }))
            .unwrap(),
        )
        .unwrap();
        let child = tty7_common::proc::hide_console(
            Command::new(std::env::current_exe().unwrap())
                .env("TTY7_CLI_E2E_SERVER", "1")
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env_remove("TTY7_SHELL_INTEGRATION")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        )
        .spawn()
        .unwrap();
        let mut server = Self { child, home };
        let deadline = Instant::now() + Duration::from_secs(20);
        while !server.run(&["ls"]).status.success() {
            assert!(
                server.child.try_wait().unwrap().is_none(),
                "test server exited"
            );
            assert!(Instant::now() < deadline, "test server did not listen");
            std::thread::sleep(Duration::from_millis(25));
        }
        server
    }

    fn run(&self, args: &[&str]) -> Output {
        tty7_common::proc::output_within(
            tty7_common::proc::hide_console(
                Command::new(env!("CARGO_BIN_EXE_tty7"))
                    .args(args)
                    .env("HOME", self.home.path())
                    .env("USERPROFILE", self.home.path())
                    .env_remove("TTY7_PANE")
                    .env_remove("TTY7_WS"),
            ),
            Duration::from_secs(25),
        )
        .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut args = args.to_vec();
        args.push("--json");
        serde_json::from_str(&self.ok(&args)).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // Close all test workspaces before ending the in-process server.
        let output = self.run(&["ws", "ls", "--json"]);
        if let Ok(Value::Array(workspaces)) = serde_json::from_slice(&output.stdout) {
            for workspace in workspaces {
                if let Some(id) = workspace["id"].as_str() {
                    let _ = self.run(&["ws", "rm", id]);
                }
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
