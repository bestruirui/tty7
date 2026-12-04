use crate::agent::AgentExt;
use std::collections::HashMap;
use std::time::Instant;

use base64::Engine as _;
use tty7_proto::v1::{
    CommandResult, Pane, PromptState, ShellMark, TerminalEvent, TerminalNotification,
    terminal_event,
};

#[derive(Default)]
pub struct Osc {
    parser: vte::Parser,
    pub prompt: PromptState,
    command: Option<(String, Instant)>,
    notifications: HashMap<String, TerminalNotification>,
}

struct Handler<'a> {
    pane: &'a mut Pane,
    aliases: &'a HashMap<String, String>,
    prompt: &'a mut PromptState,
    command: &'a mut Option<(String, Instant)>,
    notifications: &'a mut HashMap<String, TerminalNotification>,
    events: Vec<TerminalEvent>,
    dispatched: bool,
}

impl Osc {
    pub fn feed(
        &mut self,
        pane: &mut Pane,
        bytes: &[u8],
        aliases: &HashMap<String, String>,
    ) -> Vec<TerminalEvent> {
        let mut handler = Handler {
            pane,
            aliases,
            prompt: &mut self.prompt,
            command: &mut self.command,
            notifications: &mut self.notifications,
            events: Vec::new(),
            dispatched: false,
        };
        let mut events = Vec::new();
        let mut at = 0;
        while at < bytes.len() {
            handler.dispatched = false;
            let consumed = self
                .parser
                .advance_until_terminated(&mut handler, &bytes[at..]);
            events.push(TerminalEvent {
                event: Some(terminal_event::Event::Output(
                    bytes[at..at + consumed].to_vec(),
                )),
            });
            events.append(&mut handler.events);
            at += consumed;
        }
        events
    }
}

impl vte::Perform for Handler<'_> {
    fn osc_dispatch(&mut self, params: &[&[u8]], _: bool) {
        self.dispatched = true;
        let Some((&kind, values)) = params.split_first() else {
            return;
        };
        match kind {
            b"0" | b"2" => {
                let title = String::from_utf8_lossy(&values.join(&b';')).into_owned();
                self.pane.terminal_title = (!title.is_empty()).then_some(title);
            }
            b"7" => {
                let bytes = values.join(&b';');
                let path = if let Some(uri) = bytes.strip_prefix(b"file://") {
                    let Some(at) = uri.iter().position(|b| *b == b'/') else {
                        return;
                    };
                    &uri[at..]
                } else if bytes.starts_with(b"/") {
                    bytes.as_slice()
                } else {
                    return;
                };
                let path = decode_percent(path);
                #[cfg(windows)]
                let path = if path.as_bytes().get(2) == Some(&b':')
                    && path.starts_with('/')
                    && path.as_bytes()[1].is_ascii_alphabetic()
                {
                    path[1..].to_owned()
                } else {
                    path
                };
                if !path.is_empty() {
                    self.pane.cwd = Some(path);
                }
            }
            b"133" => {
                let Some(&mark) = values.first() else { return };
                if mark == b"V" {
                    self.prompt.vi_mode = values.get(1).copied() == Some(b"1");
                    self.events.push(TerminalEvent {
                        event: Some(terminal_event::Event::Prompt(self.prompt.clone())),
                    });
                    return;
                }
                let mark = match mark {
                    b"A" => ShellMark::PromptStart,
                    b"B" => ShellMark::PromptEnd,
                    b"C" => ShellMark::CommandStart,
                    b"D" => ShellMark::CommandEnd,
                    _ => return,
                };
                self.prompt.active = true;
                self.prompt.at_prompt = mark != ShellMark::CommandStart;
                self.pane.busy = Some(!self.prompt.at_prompt);
                self.events.push(TerminalEvent {
                    event: Some(terminal_event::Event::ShellMark(mark as i32)),
                });
                match mark {
                    ShellMark::CommandStart => {
                        let command = decode_percent(&values[1..].join(&b';'));
                        let argv = crate::agent::command_argv(&command);
                        let agent =
                            crate::agent::AgentKind::detect_from_argv_with(&argv, self.aliases);
                        crate::agent::set_detected(self.pane, agent, argv);
                        *self.command = Some((command, Instant::now()));
                    }
                    ShellMark::CommandEnd => {
                        self.prompt.last_exit = values
                            .get(1)
                            .and_then(|value| std::str::from_utf8(value).ok())
                            .and_then(|value| value.parse().ok());
                        if let Some((command, started)) = self.command.take() {
                            let elapsed = started.elapsed();
                            self.events.push(TerminalEvent {
                                event: Some(terminal_event::Event::CommandFinished(
                                    CommandResult {
                                        command,
                                        elapsed: Some(pbjson_types::Duration {
                                            seconds: elapsed.as_secs() as i64,
                                            nanos: elapsed.subsec_nanos() as i32,
                                        }),
                                        exit_code: self.prompt.last_exit,
                                        agent: self
                                            .pane
                                            .agent
                                            .as_ref()
                                            .and_then(|agent| agent.kind),
                                    },
                                )),
                            });
                        }
                        self.pane.agent = None;
                    }
                    _ => {}
                }
                self.events.push(TerminalEvent {
                    event: Some(terminal_event::Event::Prompt(self.prompt.clone())),
                });
            }
            b"9" => {
                let Some(&first) = values.first() else { return };
                if matches!(
                    first,
                    b"0" | b"1"
                        | b"2"
                        | b"3"
                        | b"4"
                        | b"5"
                        | b"6"
                        | b"7"
                        | b"8"
                        | b"9"
                        | b"10"
                        | b"11"
                        | b"12"
                ) {
                    return;
                }
                let body = String::from_utf8_lossy(&values.join(&b';')).into_owned();
                if !body.is_empty() {
                    self.events.push(TerminalEvent {
                        event: Some(terminal_event::Event::Notification(TerminalNotification {
                            title: None,
                            body: Some(body),
                        })),
                    });
                }
            }
            b"777" if values.first() == Some(&b"notify".as_slice()) => {
                let Some(title) = values.get(1) else { return };
                let title = String::from_utf8_lossy(title).into_owned();
                let body = String::from_utf8_lossy(&values[2..].join(&b';')).into_owned();
                let (title, body) = if body.is_empty() {
                    (None, title)
                } else {
                    (Some(title), body)
                };
                if !body.is_empty() {
                    self.events.push(TerminalEvent {
                        event: Some(terminal_event::Event::Notification(TerminalNotification {
                            title,
                            body: Some(body),
                        })),
                    });
                }
            }
            b"99" => {
                let Some(meta) = values.first() else { return };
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
                    return;
                }
                let data = values[1..].join(&b';');
                let data = if encoded {
                    let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(data) else {
                        return;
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
                        self.events.push(TerminalEvent {
                            event: Some(terminal_event::Event::Notification(notification)),
                        });
                    }
                }
            }
            _ => {}
        }
    }

    fn terminated(&self) -> bool {
        self.dispatched
    }
}

fn decode_percent(bytes: &[u8]) -> String {
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%'
            && at + 2 < bytes.len()
            && let (Some(high), Some(low)) = (
                (bytes[at + 1] as char).to_digit(16),
                (bytes[at + 2] as char).to_digit(16),
            )
        {
            decoded.push((high * 16 + low) as u8);
            at += 3;
        } else {
            decoded.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}
