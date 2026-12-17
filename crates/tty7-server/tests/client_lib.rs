use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use tty7_client::{Client, terminal::Session, v1::*};

struct Server {
    child: Child,
    home: tempfile::TempDir,
}

impl Server {
    async fn start() -> Self {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp");
        std::fs::create_dir_all(&root).unwrap();
        let home = tempfile::tempdir_in(root).unwrap();
        let child = tty7_common::proc::hide_console(
            Command::new(env!("CARGO_BIN_EXE_tty7-server"))
                .arg("--daemon")
                .env("TTY7_DAEMON_CHILD", "1")
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        )
        .spawn()
        .unwrap();
        let server = Self { child, home };
        server.client().await;
        server
    }

    async fn client(&self) -> Client {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let path = self
                    .home
                    .path()
                    .join(tty7_common::paths::CONFIG_SUBDIR)
                    .join("runtime.json");
                if let Ok(Some(record)) =
                    tty7_common::config::read_json::<tty7_common::config::ServerRuntime>(&path)
                    && let (Some(port), Some(token)) = (record.port, record.token)
                    && let Ok((client, _)) =
                        Client::open(tty7_client::transport::Loopback(port.get()), Some(token))
                            .await
                {
                    return client;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("server ready")
    }

    fn stop(&mut self) {
        let output = tty7_common::proc::hide_console(
            Command::new(env!("CARGO_BIN_EXE_tty7-server"))
                .arg("--stop")
                .env("HOME", self.home.path())
                .env("USERPROFILE", self.home.path()),
        )
        .output()
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the server did not exit after releasing its lock"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn restart(&mut self) {
        self.child = tty7_common::proc::hide_console(
            Command::new(env!("CARGO_BIN_EXE_tty7-server"))
                .arg("--daemon")
                .env("TTY7_DAEMON_CHILD", "1")
                .env("HOME", self.home.path())
                .env("USERPROFILE", self.home.path())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        )
        .spawn()
        .unwrap();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = tty7_common::proc::hide_console(
                Command::new(env!("CARGO_BIN_EXE_tty7-server"))
                    .arg("--stop")
                    .env("HOME", self.home.path())
                    .env("USERPROFILE", self.home.path()),
            )
            .output();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn start(directory: &std::path::Path, command: Option<&str>) -> PaneStart {
    PaneStart {
        cwd: Some(directory.to_string_lossy().into_owned()),
        shell: Some(ShellInfo {
            program: Some(if cfg!(windows) { "cmd.exe" } else { "/bin/sh" }.into()),
            args: match command {
                Some(command) if cfg!(windows) => vec!["/d".into(), "/c".into(), command.into()],
                Some(command) => vec!["-c".into(), command.into()],
                None if cfg!(windows) => vec!["/d".into(), "/q".into()],
                None => vec!["-i".into()],
            },
            ..Default::default()
        }),
        size: Some(TerminalSize {
            cols: Some(120),
            rows: Some(30),
            cell_w: 8,
            cell_h: 16,
        }),
    }
}

async fn create(
    client: &mut Client,
    workspace: &str,
    start: PaneStart,
    group: Option<String>,
) -> Session {
    Session::open(
        client,
        TerminalOpen {
            target: Some(terminal_open::Target::CreateTab(CreateTabRequest {
                workspace_id: Some(workspace.into()),
                group_id: group,
                auto_group: None,
                at: None,
                source: Some(TabSource {
                    source: Some(tab_source::Source::Start(start)),
                }),
            })),
            mode: Some(TerminalMode::Control as i32),
            allow_remote_clipboard_write: false,
            size: None,
            claim_size: true,
        },
    )
    .await
    .unwrap()
}

fn marker_command(prefix: &str, suffix: &str) -> Vec<u8> {
    // Keep the marker out of the command echo so only executed output matches.
    let separator = if cfg!(windows) { "^" } else { "''" };
    format!("echo {prefix}{separator}{suffix}\r").into_bytes()
}

async fn output_until(session: &mut Session, marker: &[u8]) {
    tokio::time::timeout(Duration::from_secs(20), async {
        let mut bytes = Vec::new();
        loop {
            let event = session
                .events
                .message()
                .await
                .unwrap()
                .expect("terminal still open");
            match event.event.unwrap() {
                terminal_event::Event::Output(output) => bytes.extend(output),
                terminal_event::Event::Error(error) => panic!("{error:?}"),
                terminal_event::Event::Exited(exit) => panic!("exited before marker: {exit:?}"),
                _ => {}
            }
            if bytes.windows(marker.len()).any(|part| part == marker) {
                break;
            }
        }
    })
    .await
    .expect("terminal output");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn creation_stream_keeps_early_output_and_exit_status() {
    let server = Server::start().await;
    let mut client = server.client().await;
    let workspace = client
        .rpc
        .create_workspace(CreateWorkspaceRequest { name: None })
        .await
        .unwrap()
        .into_inner()
        .id
        .unwrap();
    let command = if cfg!(windows) {
        "echo early-output&exit /b 7"
    } else {
        "printf 'early-output\\n'; exit 7"
    };
    let mut session = Session::open(
        &mut client,
        TerminalOpen {
            target: Some(terminal_open::Target::CreateTab(CreateTabRequest {
                workspace_id: Some(workspace),
                source: Some(TabSource {
                    source: Some(tab_source::Source::Start(start(
                        server.home.path(),
                        Some(command),
                    ))),
                }),
                ..Default::default()
            })),
            mode: Some(TerminalMode::Control as i32),
            allow_remote_clipboard_write: false,
            size: None,
            claim_size: true,
        },
    )
    .await
    .unwrap();
    assert!(session.created.is_some());
    let (bytes, exit) = tokio::time::timeout(Duration::from_secs(20), async {
        let mut bytes = Vec::new();
        while let Some(event) = session.events.message().await.unwrap() {
            match event.event.unwrap() {
                terminal_event::Event::Output(output) => bytes.extend(output),
                terminal_event::Event::Exited(exit) => return (bytes, exit.exit_code),
                _ => {}
            }
        }
        panic!("missing exit event");
    })
    .await
    .unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains("early-output"));
    assert_eq!(exit, Some(7));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grpc_creation_input_observation_and_group_changes_stay_consistent() {
    let server = Server::start().await;
    let mut client = server.client().await;
    let path = server
        .home
        .path()
        .join(tty7_common::paths::CONFIG_SUBDIR)
        .join("runtime.json");
    let record = tty7_common::config::read_json::<tty7_common::config::ServerRuntime>(&path)
        .unwrap()
        .unwrap();
    let mut unauthenticated = Client::connect(
        tty7_client::transport::Loopback(record.port.unwrap().get()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        unauthenticated.server_info().await.unwrap_err().code(),
        tonic::Code::Unauthenticated
    );
    let workspace = client
        .rpc
        .create_workspace(CreateWorkspaceRequest { name: None })
        .await
        .unwrap()
        .into_inner()
        .id
        .unwrap();
    let group = uuid::Uuid::new_v4().to_string();
    client
        .rpc
        .set_workspace_groups(SetWorkspaceGroupsRequest {
            assignments: Vec::new(),
            workspace_id: Some(workspace.clone()),
            groups: Some(WorkspaceGroups {
                pinned: vec![TabGroup {
                    id: Some(group.clone()),
                    name: Some("work".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }),
        })
        .await
        .unwrap();
    let mut subscription = tty7_client::events::Subscription::open(&mut client)
        .await
        .unwrap();
    let mut session = create(
        &mut client,
        &workspace,
        start(server.home.path(), None),
        Some(group.clone()),
    )
    .await;
    let created = session.created.clone().unwrap();
    let id = created.pane.unwrap().id.unwrap();
    let tab = created.tab.unwrap();
    assert_eq!(tab.group_id, Some(group.clone()));
    let missing = uuid::Uuid::new_v4().to_string();
    let rejected = client
        .rpc
        .move_pane(MovePaneRequest {
            pane_id: Some(id.clone()),
            target: Some(move_pane_request::Target::ToTabId(missing.clone())),
            axis: Some(SplitAxis::Horizontal as i32),
            first: Some(false),
        })
        .await
        .unwrap_err();
    assert_eq!(rejected.code(), tonic::Code::NotFound);
    for (source, destination) in [
        (tab.id.clone().unwrap(), missing.clone()),
        (missing, tab.id.clone().unwrap()),
    ] {
        let rejected = client
            .rpc
            .merge_tabs(MergeTabsRequest {
                tab_id: Some(source),
                target: Some(merge_tabs_request::Target::ToTabId(destination)),
                axis: Some(SplitAxis::Horizontal as i32),
                first: Some(false),
            })
            .await
            .unwrap_err();
        assert_eq!(rejected.code(), tonic::Code::NotFound);
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        while subscription.state.revision < created.revision {
            subscription.next().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert!(subscription.state.tabs.iter().any(|value| value == &tab));

    let groups = subscription.state.workspaces[0].groups.clone().unwrap();
    let rejected = client
        .rpc
        .set_workspace_groups(SetWorkspaceGroupsRequest {
            workspace_id: Some(workspace.clone()),
            groups: Some(groups.clone()),
            assignments: vec![
                SetTabGroupRequest {
                    tab_id: tab.id.clone(),
                    group_id: None,
                },
                SetTabGroupRequest {
                    tab_id: Some(uuid::Uuid::new_v4().to_string()),
                    group_id: None,
                },
            ],
        })
        .await
        .unwrap_err();
    assert_eq!(rejected.code(), tonic::Code::InvalidArgument);
    assert_eq!(
        client
            .rpc
            .get_state(GetStateRequest {})
            .await
            .unwrap()
            .into_inner()
            .tabs[0]
            .group_id,
        Some(group.clone())
    );
    let second = create(
        &mut client,
        &workspace,
        start(server.home.path(), None),
        Some(group),
    )
    .await;
    let second_id = second
        .created
        .as_ref()
        .unwrap()
        .tab
        .as_ref()
        .unwrap()
        .id
        .clone()
        .unwrap();
    client
        .rpc
        .set_workspace_groups(SetWorkspaceGroupsRequest {
            workspace_id: Some(workspace.clone()),
            groups: Some(groups),
            assignments: vec![
                SetTabGroupRequest {
                    tab_id: tab.id.clone(),
                    group_id: None,
                },
                SetTabGroupRequest {
                    tab_id: Some(second_id.clone()),
                    group_id: None,
                },
            ],
        })
        .await
        .unwrap();
    let order = vec![second_id.clone(), tab.id.clone().unwrap()];
    client
        .rpc
        .set_tab_order(SetTabOrderRequest {
            workspace_id: Some(workspace.clone()),
            tab_ids: order.clone(),
        })
        .await
        .unwrap();
    let reordered = client
        .rpc
        .get_state(GetStateRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reordered.workspaces[0].tab_ids, order);
    assert!(reordered.tabs.iter().all(|tab| tab.group_id.is_none()));
    client
        .rpc
        .close_tab(CloseTabRequest {
            tab_id: Some(second_id),
        })
        .await
        .unwrap();
    drop(second);

    // A separate input request and snapshot must leave the controller connected.
    client
        .rpc
        .send_input(SendInputRequest {
            pane_id: Some(id.clone()),
            data: marker_command("first-", "marker"),
        })
        .await
        .unwrap();
    output_until(&mut session, b"first-marker").await;
    let snapshot = tty7_client::terminal::capture(&mut client, id.clone(), true)
        .await
        .unwrap();
    let terminal = tty7_ghostty::SnapshotDecoder::new(std::io::Cursor::new(snapshot.data))
        .unwrap()
        .decode()
        .unwrap();
    assert!(
        String::from_utf8_lossy(terminal.formatter().unwrap().format().unwrap().as_ref())
            .contains("first-marker")
    );
    session
        .input
        .send(TerminalInput {
            payload: Some(terminal_input::Payload::Input(marker_command(
                "still-",
                "connected",
            ))),
        })
        .await
        .unwrap();
    output_until(&mut session, b"still-connected").await;

    let mut phone = Session::open(
        &mut client,
        TerminalOpen {
            target: Some(terminal_open::Target::PaneId(id.clone())),
            mode: Some(TerminalMode::Control as i32),
            allow_remote_clipboard_write: false,
            size: None,
            claim_size: true,
        },
    )
    .await
    .unwrap();
    phone
        .input
        .send(TerminalInput {
            payload: Some(terminal_input::Payload::Input(marker_command(
                "phone-", "stream",
            ))),
        })
        .await
        .unwrap();
    output_until(&mut phone, b"phone-stream").await;
    output_until(&mut session, b"phone-stream").await;
    let mut replacement = Session::open(
        &mut client,
        TerminalOpen {
            target: Some(terminal_open::Target::PaneId(id.clone())),
            mode: Some(TerminalMode::Control as i32),
            allow_remote_clipboard_write: false,
            size: None,
            claim_size: true,
        },
    )
    .await
    .unwrap();
    replacement
        .input
        .send(TerminalInput {
            payload: Some(terminal_input::Payload::Input(marker_command(
                "replacement-",
                "marker",
            ))),
        })
        .await
        .unwrap();
    output_until(&mut replacement, b"replacement-marker").await;

    let hook = env!("CARGO_BIN_EXE_tty7-server");
    let command = if cfg!(windows) {
        format!(
            "set \"USERPROFILE={}\"&echo {{\"session_id\":\"s-1\"}}|\"{hook}\" agent-hook claude prompt-submit\r",
            server.home.path().display()
        )
    } else {
        format!(
            "printf '%s' '{{\"session_id\":\"s-1\"}}' | {} agent-hook claude prompt-submit\r",
            tty7_common::shell_quote::quote_for_shell(hook, Some("sh"))
        )
    };
    replacement
        .input
        .send(TerminalInput {
            payload: Some(terminal_input::Payload::Input(command.into_bytes())),
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let state = client
                .rpc
                .get_state(GetStateRequest {})
                .await
                .unwrap()
                .into_inner();
            if state
                .panes
                .iter()
                .find(|pane| pane.id.as_ref() == Some(&id))
                .and_then(|pane| pane.agent.as_ref())
                .is_some_and(|agent| {
                    agent.hook_reported && agent.status == Some(AgentStatus::Working as i32)
                })
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("hook report reaches its owning pane");

    client
        .rpc
        .close_tab(CloseTabRequest { tab_id: tab.id })
        .await
        .unwrap();
    let state = client
        .rpc
        .get_state(GetStateRequest {})
        .await
        .unwrap()
        .into_inner();
    assert!(!state.panes.iter().any(|pane| pane.id.as_ref() == Some(&id)));
    assert_eq!(
        client
            .rpc
            .send_input(SendInputRequest {
                pane_id: Some(id),
                data: vec![b'x']
            })
            .await
            .unwrap_err()
            .code(),
        tonic::Code::NotFound
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_and_restarting_restores_the_same_pane_and_its_scrollback() {
    use tty7_ghostty::{
        GHOSTTY_POINT_TAG_VIEWPORT, GhosttyPoint, GhosttyPointCoordinate, GhosttyPointValue,
    };

    let mut server = Server::start().await;
    let mut client = server.client().await;
    let workspace = client
        .rpc
        .create_workspace(CreateWorkspaceRequest { name: None })
        .await
        .unwrap()
        .into_inner()
        .id
        .unwrap();
    let mut session = create(
        &mut client,
        &workspace,
        start(server.home.path(), None),
        None,
    )
    .await;
    let id = session
        .created
        .as_ref()
        .unwrap()
        .pane
        .as_ref()
        .unwrap()
        .id
        .clone()
        .unwrap();
    let command = if cfg!(windows) {
        "echo kept-^history&(for /L %i in (1,1,60) do @echo %i)&echo kept-^screen\r"
    } else {
        "echo kept-''history; i=0; while [ $i -lt 60 ]; do echo $i; i=$((i+1)); done; echo kept-''screen\r"
    };
    session
        .input
        .send(TerminalInput {
            payload: Some(terminal_input::Payload::Input(command.as_bytes().to_vec())),
        })
        .await
        .unwrap();
    output_until(&mut session, b"kept-screen").await;
    let current = tty7_client::terminal::capture(&mut client, id.clone(), false)
        .await
        .unwrap();
    let screen = tty7_ghostty::SnapshotDecoder::new(std::io::Cursor::new(current.data))
        .unwrap()
        .ready()
        .unwrap();
    let point = |x, y| GhosttyPoint {
        tag: GHOSTTY_POINT_TAG_VIEWPORT,
        value: GhosttyPointValue {
            coordinate: GhosttyPointCoordinate { x, y },
        },
    };
    let (cols, rows) = screen.size().unwrap();
    let visible = screen
        .text(point(0, 0), point(cols - 1, u32::from(rows - 1)), false)
        .unwrap();
    let visible = String::from_utf8_lossy(visible.as_ref());
    assert!(visible.contains("kept-screen"));
    assert!(!visible.contains("kept-history"));
    drop(session);
    server.stop();
    server.restart();
    let mut client = server.client().await;
    let state = client
        .rpc
        .get_state(GetStateRequest {})
        .await
        .unwrap()
        .into_inner();
    assert!(state.panes.iter().any(|pane| pane.id.as_ref() == Some(&id)));
    let snapshot = tty7_client::terminal::capture(&mut client, id, true)
        .await
        .unwrap();
    let terminal = tty7_ghostty::SnapshotDecoder::new(std::io::Cursor::new(snapshot.data))
        .unwrap()
        .decode()
        .unwrap();
    let text = terminal.formatter().unwrap().format().unwrap();
    let text = String::from_utf8_lossy(text.as_ref());
    assert!(text.contains("kept-screen"));
    assert!(
        text.contains("kept-history"),
        "the restored snapshot is missing the line that scrolled off before shutdown"
    );
}
