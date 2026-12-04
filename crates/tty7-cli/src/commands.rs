use std::io::{Read, Write};
use std::time::Duration;

use anyhow::{Result, bail};
use serde_json::{Value, json};
use tty7_client::v1::*;

use crate::address::{self, Context};
use crate::backend::CaptureSegment;
use crate::cli::{Cli, Command, MachineCmd, PaneCmd, ServerCmd, TabCmd, WaitState, WsCmd};

#[derive(Debug)]
pub struct Report {
    pub human: String,
    pub json: Value,
}
#[derive(Debug)]
pub enum Outcome {
    Exit(i32, Report),
    Report(Report),
}

pub async fn execute(cli: Cli, context: &Context) -> Result<Outcome> {
    if matches!(cli.command, Some(Command::Server(ServerCmd::Logs))) {
        if cli.machine.is_some() {
            bail!("server logs are available on the local machine");
        }
        let path = tty7_common::config::config_path("logs/tty7.log")
            .ok_or_else(|| anyhow::anyhow!("configuration directory is unavailable"))?;
        let text = tokio::fs::read_to_string(&path).await?;
        let mut lines = text.lines().rev().take(40).collect::<Vec<_>>();
        lines.reverse();
        return Ok(Outcome::Report(Report {
            human: lines.join("\n"),
            json: json!({"path": path, "lines": lines}),
        }));
    }
    if let Some(Command::Machine(command)) = &cli.command {
        return match command {
            MachineCmd::Ls => {
                let routes = tty7_client::connection::forwarded_servers()?;
                let rows = routes
                    .iter()
                    .map(|route| vec![route.key.clone(), route.port.to_string()])
                    .collect::<Vec<_>>();
                Ok(Outcome::Report(Report {
                    human: crate::output::table(&["MACHINE", "PORT"], &rows),
                    json: json!(routes),
                }))
            }
            _ => bail!("manage SSH connections in the GUI"),
        };
    }
    if cli.command.is_none() {
        if cli.machine.is_some() {
            bail!("GUI launch requires a local target");
        }
        if let Ok((mut client, _)) = crate::backend::connect(None).await {
            if client
                .rpc
                .open_window(OpenWindowRequest {
                    path: cli
                        .path
                        .as_ref()
                        .map(|path| path.to_string_lossy().into_owned()),
                    workspace_id: None,
                })
                .await?
                .into_inner()
                .delivered
            {
                return Ok(Outcome::Report(Report {
                    human: String::new(),
                    json: json!({"opened": true}),
                }));
            }
        }
        crate::gui::launch(cli.path.as_deref())?;
        return Ok(Outcome::Report(Report {
            human: String::new(),
            json: json!({"opened": true}),
        }));
    }
    let (mut client, info) = crate::backend::connect(cli.machine.as_deref()).await?;
    let command = cli.command.unwrap();
    match command {
        Command::Run(args) => {
            let workspace_id = if let Some(value) = args.ws.as_deref().or(context.ws.as_deref()) {
                Some(address::workspace_id(&mut client, Some(value), context).await?)
            } else {
                None
            };
            let mut args_iter = args.cmd.into_iter();
            let program = args_iter.next().unwrap();
            let mut stream = client
                .rpc
                .run_command(RunCommandRequest {
                    program: Some(program),
                    args: args_iter.collect(),
                    cwd: args.cwd,
                    workspace_id,
                })
                .await?
                .into_inner();
            let exit = loop {
                let message = tokio::select! {
                    _ = tokio::signal::ctrl_c() => return Ok(Outcome::Exit(130, Report { human: String::new(), json: Value::Null })),
                    message = stream.message() => message?,
                }.ok_or_else(|| anyhow::anyhow!("command stream ended without a result"))?;
                match message.event.unwrap() {
                    run_command_response::Event::Stdout(bytes) => crate::stdio::out(&bytes),
                    run_command_response::Event::Stderr(bytes) => {
                        let mut stderr = std::io::stderr().lock();
                        stderr.write_all(&bytes)?;
                        stderr.flush()?;
                    }
                    run_command_response::Event::Finished(result) => break result.exit_code,
                }
            };
            Ok(Outcome::Exit(
                exit.unwrap_or(1),
                Report {
                    human: String::new(),
                    json: json!({"exit": exit, "exit_code_known": exit.is_some()}),
                },
            ))
        }
        Command::Exec(args) => {
            let pane_id = address::pane(args.target.as_deref(), context)?;
            let mut request = tonic::Request::new(ExecuteCommandRequest {
                pane_id: Some(pane_id.clone()),
                command: Some(args.cmd.join(" ")),
            });
            if let Some(seconds) = args.timeout {
                request.set_timeout(Duration::from_secs(seconds));
            }
            let mut stream = client.rpc.execute_command(request).await?.into_inner();
            let mut segments = Vec::new();
            let mut size = terminal_size();
            let result = loop {
                let message = match stream.message().await {
                    Ok(Some(message)) => message,
                    Ok(None) => bail!("execution stream ended without a result"),
                    Err(error) if error.code() == tonic::Code::DeadlineExceeded => {
                        let output = crate::screen::render(&segments);
                        return Ok(Outcome::Exit(
                            124,
                            Report {
                                human: output.clone(),
                                json: json!({"pane": pane_id, "output": output, "timed_out": true}),
                            },
                        ));
                    }
                    Err(error) => return Err(error.into()),
                };
                match message.event.unwrap() {
                    execute_command_response::Event::Size(value) => size = value,
                    execute_command_response::Event::Output(bytes) => {
                        if let Some(last) = segments
                            .last_mut()
                            .filter(|last: &&mut CaptureSegment| last.size == size)
                        {
                            last.bytes.extend(bytes);
                        } else {
                            segments.push(CaptureSegment {
                                size: size.clone(),
                                bytes,
                            });
                        }
                    }
                    execute_command_response::Event::Finished(result) => break result,
                }
            };
            let output = if args.raw {
                String::from_utf8_lossy(
                    &segments
                        .iter()
                        .flat_map(|segment| segment.bytes.iter().copied())
                        .collect::<Vec<_>>(),
                )
                .into_owned()
            } else {
                crate::screen::render(&segments)
            };
            Ok(Outcome::Exit(
                if result.ran {
                    result.exit_code.unwrap_or(1)
                } else {
                    1
                },
                Report {
                    human: output.clone(),
                    json: json!({"pane": pane_id, "output": output, "ran": result.ran, "exit": result.exit_code}),
                },
            ))
        }
        Command::Capture(args) => {
            let id = address::pane(args.target.as_deref(), context)?;
            let snapshot = tty7_client::terminal::capture(&mut client, id.clone()).await?;
            let mut segments: Vec<CaptureSegment> = Vec::new();
            let mut size = terminal_size();
            for event in snapshot.events {
                match event.event.unwrap() {
                    terminal_replay_event::Event::Size(value) => size = value,
                    terminal_replay_event::Event::Output(bytes) => {
                        if let Some(last) = segments.last_mut().filter(|last| last.size == size) {
                            last.bytes.extend(bytes);
                        } else {
                            segments.push(CaptureSegment {
                                size: size.clone(),
                                bytes,
                            });
                        }
                    }
                    _ => {}
                }
            }
            if !args.scrollback && segments.len() > 1 {
                let mut modes = tty7_common::term_modes::TerminalModes::new();
                for segment in segments.drain(..segments.len() - 1) {
                    modes.feed(&segment.bytes);
                }
                if let Some(mut prefix) = modes.restore_bytes() {
                    prefix.append(&mut segments[0].bytes);
                    segments[0].bytes = prefix;
                }
            }
            let mut output = if args.plain {
                crate::screen::render(&segments)
            } else {
                String::from_utf8_lossy(
                    &segments
                        .iter()
                        .flat_map(|segment| segment.bytes.iter().copied())
                        .collect::<Vec<_>>(),
                )
                .into_owned()
            };
            if let Some(tail) = args.tail {
                let lines: Vec<_> = output.lines().collect();
                output = lines[lines.len().saturating_sub(tail as usize)..].join("\n");
            }
            Ok(Outcome::Report(Report {
                human: output.clone(),
                json: json!({"pane": id, "output": output}),
            }))
        }
        Command::Send(args) => {
            let explicit = args.second.is_some()
                || args.stdin
                || args.from_file.is_some()
                || args
                    .first
                    .as_ref()
                    .is_some_and(|value| value.starts_with('%'));
            let target = if explicit {
                args.first.as_deref()
            } else {
                None
            };
            let id = address::pane(target, context)?;
            let text = if args.stdin {
                tokio::task::spawn_blocking(|| {
                    let mut bytes = Vec::new();
                    std::io::stdin().read_to_end(&mut bytes)?;
                    Ok::<_, std::io::Error>(bytes)
                })
                .await??
            } else if let Some(path) = args.from_file {
                tokio::fs::read(path).await?
            } else {
                args.second
                    .or(if explicit { None } else { args.first })
                    .unwrap_or_default()
                    .into_bytes()
            };
            let count = text.len();
            if args.paste {
                if text.is_empty() {
                    bail!("paste requires text");
                }
                client
                    .rpc
                    .paste_input(PasteInputRequest {
                        pane_id: Some(id.clone()),
                        data: text,
                    })
                    .await?;
            } else if !text.is_empty() {
                client
                    .rpc
                    .send_input(SendInputRequest {
                        pane_id: Some(id.clone()),
                        data: text,
                    })
                    .await?;
            }
            let mut keys = args.keys;
            if args.enter {
                keys.push(crate::keys::parse("enter").unwrap());
            }
            let mut previous = count != 0;
            for key in &keys {
                if previous {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                client
                    .rpc
                    .send_input(SendInputRequest {
                        pane_id: Some(id.clone()),
                        data: key.bytes.clone(),
                    })
                    .await?;
                previous = true;
            }
            if count == 0 && keys.is_empty() {
                bail!("send requires text or a key");
            }
            Ok(Outcome::Report(Report {
                human: String::new(),
                json: json!({"pane": id, "bytes": count, "paste": args.paste}),
            }))
        }
        Command::Events => {
            let mut events = client
                .rpc
                .watch_state(WatchStateRequest {})
                .await?
                .into_inner();
            while let Some(event) = events.message().await? {
                crate::stdio::line(&serde_json::to_string(&event)?);
            }
            Ok(Outcome::Report(Report {
                human: String::new(),
                json: Value::Null,
            }))
        }
        Command::Wait(args) => {
            let id = address::pane(args.target.as_deref(), context)?;
            let mut subscription = tty7_client::state::Subscription::open(&mut client).await?;
            let baseline = subscription
                .state
                .panes
                .iter()
                .find(|pane| pane.id.as_ref() == Some(&id))
                .and_then(|pane| pane.agent.as_ref())
                .and_then(|agent| agent.status);
            let mut saw_busy = subscription
                .state
                .panes
                .iter()
                .find(|pane| pane.id.as_ref() == Some(&id))
                .is_some_and(|pane| pane.busy == Some(true));
            let mut changed = !args.changed;
            let started = std::time::Instant::now();
            loop {
                let pane = subscription
                    .state
                    .panes
                    .iter()
                    .find(|pane| pane.id.as_ref() == Some(&id));
                let status = pane
                    .and_then(|pane| pane.agent.as_ref())
                    .and_then(|agent| agent.status);
                changed |= status != baseline;
                saw_busy |= pane.is_some_and(|pane| pane.busy == Some(true));
                let state = if pane.is_none() {
                    WaitState::Exit
                } else {
                    match status.and_then(|status| AgentStatus::try_from(status).ok()) {
                        Some(AgentStatus::Idle) => WaitState::Idle,
                        Some(AgentStatus::Working) => WaitState::Working,
                        Some(AgentStatus::Waiting) => WaitState::Waiting,
                        Some(AgentStatus::Done) => WaitState::Done,
                        _ => WaitState::NoAgent,
                    }
                };
                let matched =
                    if args.until.contains(&state) && (state == WaitState::Exit || changed) {
                        Some(state)
                    } else if args.until.contains(&WaitState::Free)
                        && pane.is_some_and(|pane| pane.busy == Some(false))
                        && (!args.changed || saw_busy)
                    {
                        Some(WaitState::Free)
                    } else {
                        None
                    };
                if let Some(state) = matched {
                    return Ok(Outcome::Report(Report {
                        human: state.name().into(),
                        json: json!({"pane": id, "status": state.name()}),
                    }));
                }
                if let Some(seconds) = args.timeout {
                    let remaining = Duration::from_secs(seconds).saturating_sub(started.elapsed());
                    match tokio::time::timeout(remaining, subscription.next()).await {
                        Ok(result) => {
                            result?;
                        }
                        Err(_) => {
                            return Ok(Outcome::Exit(
                                124,
                                Report {
                                    human: String::new(),
                                    json: json!({"pane": id, "timed_out": true}),
                                },
                            ));
                        }
                    }
                } else {
                    subscription.next().await?;
                }
            }
        }
        Command::Status | Command::Server(ServerCmd::Status) => {
            let stats = client
                .rpc
                .get_server_stats(GetServerStatsRequest {})
                .await?
                .into_inner();
            Ok(Outcome::Report(Report {
                human: format!(
                    "pid: {}\npanes: {}\nsocket: {}",
                    stats.pid.unwrap(),
                    stats.pane_count,
                    stats.socket.as_deref().unwrap()
                ),
                json: serde_json::to_value(stats)?,
            }))
        }
        Command::Doctor => {
            let hooks = client
                .rpc
                .list_hooks(ListHooksRequest {})
                .await?
                .into_inner();
            let installed = client
                .rpc
                .list_installed_agents(ListInstalledAgentsRequest {})
                .await?
                .into_inner();
            let rows = hooks
                .hooks
                .iter()
                .map(|hook| {
                    vec![
                        AgentKind::try_from(hook.agent.unwrap())
                            .unwrap()
                            .as_str_name()
                            .into(),
                        HookStatus::try_from(hook.status.unwrap())
                            .unwrap()
                            .as_str_name()
                            .into(),
                        hook.target.clone().unwrap(),
                    ]
                })
                .collect::<Vec<_>>();
            Ok(Outcome::Report(Report {
                human: format!(
                    "server: {}\nAPI: {}\n{}",
                    info.build.as_deref().unwrap(),
                    info.api_version.unwrap(),
                    crate::output::table(&["AGENT", "HOOK", "CONFIG"], &rows)
                ),
                json: json!({"server": info, "hooks": hooks, "installed": installed, "pane": context.pane, "workspace": context.ws}),
            }))
        }
        command => {
            let value = match command {
                Command::Ls | Command::Ws(WsCmd::Ls) => json!(
                    client
                        .rpc
                        .get_state(GetStateRequest {})
                        .await?
                        .into_inner()
                        .workspaces
                ),
                Command::Ws(WsCmd::Tree { ws }) => {
                    let state = client.rpc.get_state(GetStateRequest {}).await?.into_inner();
                    let workspace =
                        address::workspace(&state, ws.as_deref().or(context.ws.as_deref()))?;
                    let tabs = workspace
                        .tab_ids
                        .iter()
                        .map(|id| {
                            state
                                .tabs
                                .iter()
                                .find(|tab| tab.id.as_ref() == Some(id))
                                .unwrap()
                        })
                        .collect::<Vec<_>>();
                    let ids = tabs
                        .iter()
                        .flat_map(|tab| address::pane_ids(tab.layout.as_ref().unwrap()))
                        .collect::<Vec<_>>();
                    json!({"workspace": workspace, "tabs": tabs, "panes": state.panes.iter().filter(|pane| ids.contains(&pane.id.as_deref().unwrap())).collect::<Vec<_>>()})
                }
                Command::Ws(WsCmd::New { name }) => serde_json::to_value(
                    client
                        .rpc
                        .create_workspace(CreateWorkspaceRequest { name })
                        .await?
                        .into_inner(),
                )?,
                Command::Ws(WsCmd::Rename { ws, name }) => {
                    let workspace_id =
                        Some(address::workspace_id(&mut client, Some(&ws), context).await?);
                    serde_json::to_value(
                        client
                            .rpc
                            .rename_workspace(RenameWorkspaceRequest {
                                workspace_id,
                                name: Some(name),
                            })
                            .await?
                            .into_inner(),
                    )?
                }
                Command::Ws(WsCmd::Rm { ws }) => {
                    let id = Some(address::workspace_id(&mut client, Some(&ws), context).await?);
                    client
                        .rpc
                        .remove_workspace(RemoveWorkspaceRequest {
                            workspace_id: id.clone(),
                        })
                        .await?;
                    json!({"removed": id})
                }
                Command::Ws(WsCmd::Stop { .. }) => bail!("workspace stop is not implemented"),
                Command::New { path, open } => {
                    let workspace = client
                        .rpc
                        .create_workspace(CreateWorkspaceRequest { name: None })
                        .await?
                        .into_inner();
                    let tab = client
                        .rpc
                        .create_tab(CreateTabRequest {
                            workspace_id: workspace.id.clone(),
                            at: None,
                            group_id: None,
                            auto_group: None,
                            source: Some(TabSource {
                                source: Some(tab_source::Source::Start(PaneStart {
                                    cwd: path,
                                    shell: None,
                                    size: Some(terminal_size()),
                                })),
                            }),
                        })
                        .await?
                        .into_inner();
                    if open {
                        client
                            .rpc
                            .open_window(OpenWindowRequest {
                                path: None,
                                workspace_id: workspace.id.clone(),
                            })
                            .await?;
                    }
                    json!({"workspace": workspace, "tab": tab})
                }
                Command::Tab(TabCmd::Ls { ws }) => {
                    let state = client.rpc.get_state(GetStateRequest {}).await?.into_inner();
                    let workspace =
                        address::workspace(&state, ws.as_deref().or(context.ws.as_deref()))?;
                    json!(
                        workspace
                            .tab_ids
                            .iter()
                            .map(|id| state
                                .tabs
                                .iter()
                                .find(|tab| tab.id.as_ref() == Some(id))
                                .unwrap())
                            .collect::<Vec<_>>()
                    )
                }
                Command::Tab(TabCmd::New { ws, cwd, pane }) => {
                    let workspace_id =
                        Some(address::workspace_id(&mut client, ws.as_deref(), context).await?);
                    let source = match pane {
                        Some(pane) => tab_source::Source::Existing(ExistingPane {
                            pane_id: Some(address::pane(Some(&pane), context)?),
                            cwd,
                        }),
                        None => tab_source::Source::Start(PaneStart {
                            cwd,
                            shell: None,
                            size: Some(terminal_size()),
                        }),
                    };
                    serde_json::to_value(
                        client
                            .rpc
                            .create_tab(CreateTabRequest {
                                workspace_id,
                                at: None,
                                group_id: None,
                                auto_group: None,
                                source: Some(TabSource {
                                    source: Some(source),
                                }),
                            })
                            .await?
                            .into_inner(),
                    )?
                }
                Command::Tab(TabCmd::Close { tab }) => {
                    let id = Some(address::tab_id(&mut client, &tab).await?);
                    client
                        .rpc
                        .close_tab(CloseTabRequest { tab_id: id.clone() })
                        .await?;
                    json!({"closed": id})
                }
                Command::Tab(TabCmd::Rename { tab, name }) => {
                    let tab_id = Some(address::tab_id(&mut client, &tab).await?);
                    serde_json::to_value(
                        client
                            .rpc
                            .rename_tab(RenameTabRequest {
                                tab_id,
                                name: Some(name),
                            })
                            .await?
                            .into_inner(),
                    )?
                }
                Command::Tab(TabCmd::Move { tab, index }) => {
                    let id = Some(address::tab_id(&mut client, &tab).await?);
                    client
                        .rpc
                        .move_tab(MoveTabRequest {
                            tab_id: id.clone(),
                            to: Some(u32::try_from(
                                index
                                    .checked_sub(1)
                                    .ok_or_else(|| anyhow::anyhow!("tab positions start at 1"))?,
                            )?),
                        })
                        .await?;
                    json!({"tab": id, "position": index})
                }
                Command::Split(args) | Command::Pane(PaneCmd::Split(args)) => serde_json::to_value(
                    client
                        .rpc
                        .split_pane(SplitPaneRequest {
                            pane_id: Some(address::pane(args.target.as_deref(), context)?),
                            axis: Some(if args.horizontal {
                                SplitAxis::Horizontal
                            } else {
                                SplitAxis::Vertical
                            } as i32),
                            ratio: Some(args.ratio),
                            first: Some(false),
                            start: Some(PaneStart {
                                cwd: None,
                                shell: None,
                                size: Some(terminal_size()),
                            }),
                        })
                        .await?
                        .into_inner(),
                )?,
                Command::Pane(PaneCmd::Ls { ws, all }) => {
                    let state = client.rpc.get_state(GetStateRequest {}).await?.into_inner();
                    if all {
                        json!(state.panes)
                    } else {
                        let workspace =
                            address::workspace(&state, ws.as_deref().or(context.ws.as_deref()))?;
                        let ids = workspace
                            .tab_ids
                            .iter()
                            .flat_map(|id| {
                                address::pane_ids(
                                    state
                                        .tabs
                                        .iter()
                                        .find(|tab| tab.id.as_ref() == Some(id))
                                        .unwrap()
                                        .layout
                                        .as_ref()
                                        .unwrap(),
                                )
                            })
                            .collect::<Vec<_>>();
                        json!(
                            state
                                .panes
                                .iter()
                                .filter(|pane| ids.contains(&pane.id.as_deref().unwrap()))
                                .collect::<Vec<_>>()
                        )
                    }
                }
                Command::Pane(PaneCmd::Close { targets, orphans }) => {
                    let ids = if orphans {
                        let state = client.rpc.get_state(GetStateRequest {}).await?.into_inner();
                        let assigned = state
                            .tabs
                            .iter()
                            .flat_map(|tab| address::pane_ids(tab.layout.as_ref().unwrap()))
                            .collect::<Vec<_>>();
                        state
                            .panes
                            .iter()
                            .filter(|pane| !assigned.contains(&pane.id.as_deref().unwrap()))
                            .map(|pane| pane.id.clone().unwrap())
                            .collect::<Vec<_>>()
                    } else if targets.is_empty() {
                        vec![address::pane(None, context)?]
                    } else {
                        targets
                            .iter()
                            .map(|target| address::pane(Some(target), context))
                            .collect::<Result<Vec<_>>>()?
                    };
                    for id in &ids {
                        client
                            .rpc
                            .close_pane(ClosePaneRequest {
                                pane_id: Some(id.clone()),
                            })
                            .await?;
                    }
                    json!({"closed": ids})
                }
                Command::Procs { target } => serde_json::to_value(
                    client
                        .rpc
                        .get_pane_processes(GetPaneProcessesRequest {
                            pane_id: Some(address::pane(target.as_deref(), context)?),
                        })
                        .await?
                        .into_inner(),
                )?,
                Command::Agents => json!(
                    client
                        .rpc
                        .get_state(GetStateRequest {})
                        .await?
                        .into_inner()
                        .panes
                        .iter()
                        .filter(|pane| pane.agent.is_some())
                        .collect::<Vec<_>>()
                ),
                _ => unreachable!(),
            };
            Ok(Outcome::Report(Report {
                human: crate::output::state(&value),
                json: value,
            }))
        }
    }
}

fn terminal_size() -> TerminalSize {
    TerminalSize {
        cols: Some(120),
        rows: Some(30),
        cell_w: 8,
        cell_h: 16,
    }
}
