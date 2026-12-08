use crate::agent::AgentExt;
use std::collections::HashMap;
use std::time::Instant;

use base64::Engine as _;
use tty7_ghostty::*;
use tty7_proto::v1::{
    CommandResult, Pane, PromptState, ShellMark, TerminalEvent, TerminalNotification,
    terminal_event,
};

#[derive(Default)]
pub struct Osc {
    pub prompt: PromptState,
    command: Option<(String, Instant)>,
    notifications: HashMap<String, TerminalNotification>,
}

impl Osc {
    pub fn semantic(
        &mut self,
        pane: &mut Pane,
        kind: GhosttySemanticPromptKind,
        command: String,
        exit: Option<i32>,
        aliases: &HashMap<String, String>,
    ) -> Vec<TerminalEvent> {
        let mark = match kind {
            GHOSTTY_SEMANTIC_PROMPT_PROMPT_START => ShellMark::PromptStart,
            GHOSTTY_SEMANTIC_PROMPT_INPUT_START => ShellMark::PromptEnd,
            GHOSTTY_SEMANTIC_PROMPT_OUTPUT_START => ShellMark::CommandStart,
            GHOSTTY_SEMANTIC_PROMPT_COMMAND_END => ShellMark::CommandEnd,
            _ => return Vec::new(),
        };
        self.prompt.active = true;
        self.prompt.at_prompt = mark != ShellMark::CommandStart;
        pane.busy = Some(!self.prompt.at_prompt);
        let mut events = vec![TerminalEvent {
            event: Some(terminal_event::Event::ShellMark(mark as i32)),
        }];
        match mark {
            ShellMark::CommandStart => {
                let argv = crate::agent::command_argv(&command);
                let agent = crate::agent::AgentKind::detect_from_argv_with(&argv, aliases);
                crate::agent::set_detected(pane, agent, argv);
                self.command = Some((command, Instant::now()));
            }
            ShellMark::CommandEnd => {
                self.prompt.last_exit = exit;
                if let Some((command, started)) = self.command.take() {
                    let elapsed = started.elapsed();
                    events.push(TerminalEvent {
                        event: Some(terminal_event::Event::CommandFinished(CommandResult {
                            command,
                            elapsed: Some(pbjson_types::Duration {
                                seconds: elapsed.as_secs() as i64,
                                nanos: elapsed.subsec_nanos() as i32,
                            }),
                            exit_code: exit,
                            agent: pane.agent.as_ref().and_then(|agent| agent.kind),
                        })),
                    });
                }
                pane.agent = None;
            }
            _ => {}
        }
        events.push(TerminalEvent {
            event: Some(terminal_event::Event::Prompt(self.prompt.clone())),
        });
        events
    }

    pub fn unknown(&mut self, payload: &[u8]) -> Vec<TerminalEvent> {
        let params: Vec<_> = payload.split(|byte| *byte == b';').collect();
        let Some((&kind, values)) = params.split_first() else {
            return Vec::new();
        };
        let mut events = Vec::new();
        match kind {
            b"133" if values.first() == Some(&b"V".as_slice()) => {
                self.prompt.vi_mode = values.get(1).copied() == Some(b"1");
                events.push(TerminalEvent {
                    event: Some(terminal_event::Event::Prompt(self.prompt.clone())),
                });
            }
            b"99" => {
                let Some(meta) = values.first() else {
                    return events;
                };
                let meta = String::from_utf8_lossy(meta);
                let (mut id, mut done, mut part, mut encoded) = ("", true, "title", false);
                for entry in meta.split(':') {
                    match entry.split_once('=') {
                        Some(("i", value)) => id = value,
                        Some(("d", value)) => done = value != "0",
                        Some(("p", value)) => part = value,
                        Some(("e", value)) => encoded = value == "1",
                        _ => {}
                    }
                }
                if !matches!(part, "title" | "body") {
                    return events;
                }
                let data = values[1..].join(&b';');
                let data = if encoded {
                    let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(data) else {
                        return events;
                    };
                    decoded
                } else {
                    data
                };
                if id.is_empty() {
                    self.notifications.remove(id);
                }
                let pending = self.notifications.entry(id.to_owned()).or_default();
                let text = if part == "title" {
                    &mut pending.title
                } else {
                    &mut pending.body
                };
                text.get_or_insert_with(String::new)
                    .push_str(&String::from_utf8_lossy(&data));
                if done {
                    let mut notification = self.notifications.remove(id).unwrap();
                    if notification.body.as_deref().is_none_or(str::is_empty) {
                        notification.body = notification.title.take();
                    }
                    if notification
                        .body
                        .as_deref()
                        .is_some_and(|body| !body.is_empty())
                    {
                        events.push(TerminalEvent {
                            event: Some(terminal_event::Event::Notification(notification)),
                        });
                    }
                }
            }
            _ => {}
        }
        events
    }
}
