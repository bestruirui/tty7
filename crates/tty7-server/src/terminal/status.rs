use std::time::Duration;

use tokio::sync::{broadcast, oneshot};
use tokio::time::Instant;
use tty7_ghostty::*;
use tty7_proto::v1::{
    CommandNotification, CommandResult, PaneRing, PaneStatus, ProgramNotification, ProgramState,
    ProgramStatus, PromptState, ShellMark, TerminalEvent, pane_notification::Content,
    terminal_event,
};

use super::pane::Live;
use super::screen::ProgramReport;
use crate::notifications::Publisher;

const NOTICE_SETTLE: Duration = Duration::from_millis(1500);

struct Command {
    text: String,
    started: Instant,
    deadline: Instant,
}

struct ProgramRecord {
    status: ProgramStatus,
    percent: Option<u32>,
}

#[derive(Default)]
pub struct Status {
    pub prompt: PromptState,
    command: Option<Command>,
    terminal_ring: Option<PaneRing>,
    programs: Vec<ProgramRecord>,
    program_started: Option<Instant>,
    terminal_notice: Option<Instant>,
    counted_command: Option<Instant>,
    pending: Option<oneshot::Sender<bool>>,
}

impl Live {
    pub(crate) fn apply_status(
        &mut self,
        publisher: &Publisher<'_>,
        events: &broadcast::Sender<TerminalEvent>,
    ) -> bool {
        let mut effects = self.screen.effects.lock().unwrap();
        let status = &mut self.status;
        let focused = !self.focused_viewers.is_empty();
        let mut finished = false;
        let mut unread = 0;
        let programs_changed = !effects.program_status.is_empty() || !effects.prompts.is_empty();
        for (kind, text, exit) in effects.prompts.drain(..) {
            let mark = match kind {
                GHOSTTY_SEMANTIC_PROMPT_PROMPT_START => ShellMark::PromptStart,
                GHOSTTY_SEMANTIC_PROMPT_INPUT_START => ShellMark::PromptEnd,
                GHOSTTY_SEMANTIC_PROMPT_OUTPUT_START => ShellMark::CommandStart,
                GHOSTTY_SEMANTIC_PROMPT_COMMAND_END => ShellMark::CommandEnd,
                _ => continue,
            };
            status.prompt.active = true;
            status.prompt.at_prompt = mark != ShellMark::CommandStart;
            let _ = events.send(TerminalEvent {
                event: Some(terminal_event::Event::ShellMark(mark as i32)),
            });
            if matches!(mark, ShellMark::PromptStart | ShellMark::CommandEnd) {
                status.terminal_ring = None;
                status.programs.retain(|record| {
                    matches!(
                        record.status.state(),
                        ProgramState::Done | ProgramState::Error
                    )
                });
            }
            match mark {
                ShellMark::PromptStart => status.command = None,
                ShellMark::CommandStart => {
                    if let Some(pending) = status.pending.take() {
                        let _ = pending.send(true);
                    }
                    status.terminal_ring = None;
                    status.programs.clear();
                    status.program_started = None;
                    status.terminal_notice = None;
                    status.counted_command = None;
                    let started = Instant::now();
                    let settings = publisher.state.settings.as_ref().unwrap();
                    let threshold = Duration::from_secs(settings.notify_threshold_secs.unwrap());
                    status.command = Some(Command {
                        text,
                        started,
                        deadline: started + threshold,
                    });
                }
                ShellMark::CommandEnd => {
                    finished = true;
                    status.prompt.last_exit = exit;
                    if let Some(command) = status.command.take() {
                        let now = Instant::now();
                        let elapsed = now - command.started;
                        if now >= command.deadline && !status.recent_notice() {
                            unread += 1;
                            status.counted_command = (!focused).then_some(now);
                            if status
                                .pending
                                .as_ref()
                                .is_none_or(oneshot::Sender::is_closed)
                            {
                                let note = CommandNotification {
                                    command: command.text.clone(),
                                    elapsed_seconds: elapsed.as_secs(),
                                };
                                status.pending = Some(publisher.defer(
                                    None,
                                    Content::Command(note),
                                    NOTICE_SETTLE,
                                ));
                            }
                        }
                        let result = CommandResult {
                            command: command.text,
                            elapsed: Some(elapsed.into()),
                            exit_code: exit,
                        };
                        let _ = events.send(TerminalEvent {
                            event: Some(terminal_event::Event::CommandFinished(result)),
                        });
                    }
                }
                _ => {}
            }
            let _ = events.send(TerminalEvent {
                event: Some(terminal_event::Event::Prompt(status.prompt)),
            });
        }
        for report in effects.program_status.drain(..) {
            status.program(report, publisher);
        }
        for report in effects.progress_reports.drain(..) {
            status.terminal_ring = match report.state {
                GHOSTTY_TERMINAL_PROGRESS_STATE_REMOVE => None,
                GHOSTTY_TERMINAL_PROGRESS_STATE_INDETERMINATE => Some(PaneRing { percent: None }),
                GHOSTTY_TERMINAL_PROGRESS_STATE_SET
                | GHOSTTY_TERMINAL_PROGRESS_STATE_ERROR
                | GHOSTTY_TERMINAL_PROGRESS_STATE_PAUSE => Some(PaneRing {
                    percent: u32::try_from(report.progress).ok(),
                }),
                _ => continue,
            };
        }
        for note in effects.notifications.drain(..) {
            if note.title.is_none() && note.body.is_none() {
                continue;
            }
            let duplicate = status
                .counted_command
                .take()
                .is_some_and(|at| at.elapsed() <= NOTICE_SETTLE);
            if !duplicate {
                unread += 1;
            }
            status.pending = None;
            status.terminal_notice = Some(Instant::now());
            let app = status
                .programs
                .iter()
                .find(|record| record.status.id.is_empty())
                .and_then(|record| record.status.app.as_deref());
            publisher.publish(app, Content::Terminal(note));
        }
        if !focused && unread > 0 {
            let pane = self.pane.status.get_or_insert_default();
            pane.unread_count = pane.unread_count.saturating_add(unread);
        }
        if programs_changed {
            let pane = self.pane.status.get_or_insert_default();
            pane.programs = status
                .programs
                .iter()
                .map(|record| record.status.clone())
                .collect();
        }
        for event in effects.events.drain(..) {
            let _ = events.send(event);
        }
        finished
    }

    /// Return the next time the ring can change without more terminal output.
    pub(crate) fn sync_status(&mut self) -> Option<Instant> {
        let status = &self.status;
        let pane = self.pane.status.get_or_insert_with(PaneStatus::default);
        let mut active = false;
        let mut percent = status.terminal_ring.and_then(|ring| ring.percent);
        for record in status.programs.iter().rev() {
            if matches!(
                record.status.state(),
                ProgramState::Working | ProgramState::Waiting
            ) {
                active = true;
                percent = percent.or(record.percent);
            }
        }
        let running = active
            || status.terminal_ring.is_some()
            || status.command.is_some()
            || (status.prompt.active && !status.prompt.at_prompt);
        if status.prompt.active || !status.programs.is_empty() || running || pane.running.is_some()
        {
            pane.running = Some(running);
        }
        pane.ring = (active || status.terminal_ring.is_some()).then_some(PaneRing { percent });
        if pane.ring.is_none()
            && status.programs.is_empty()
            && let Some(command) = &status.command
        {
            if Instant::now() < command.deadline {
                return Some(command.deadline);
            }
            pane.ring = Some(PaneRing { percent: None });
        }
        None
    }
}

impl Status {
    fn recent_notice(&self) -> bool {
        self.terminal_notice
            .is_some_and(|at| at.elapsed() <= NOTICE_SETTLE)
    }

    fn program(&mut self, report: ProgramReport, publisher: &Publisher<'_>) {
        if report.state == GHOSTTY_PROGRAM_STATUS_STATE_CLEAR {
            if report.id.is_empty() {
                self.programs.clear();
                self.program_started = None;
            } else {
                self.programs.retain(|record| {
                    record.status.id != report.id
                        && !record
                            .status
                            .id
                            .strip_prefix(&report.id)
                            .is_some_and(|child| child.starts_with('/'))
                });
            }
            return;
        }
        let state = match report.state {
            GHOSTTY_PROGRAM_STATUS_STATE_IDLE => ProgramState::Idle,
            GHOSTTY_PROGRAM_STATUS_STATE_WORKING => ProgramState::Working,
            GHOSTTY_PROGRAM_STATUS_STATE_BLOCKED => ProgramState::Waiting,
            GHOSTTY_PROGRAM_STATUS_STATE_DONE => ProgramState::Done,
            GHOSTTY_PROGRAM_STATUS_STATE_ERROR => ProgramState::Error,
            _ => return,
        };
        let previous = self
            .programs
            .iter()
            .position(|record| record.status.id == report.id)
            .map(|index| self.programs.remove(index).status.state());
        let program = ProgramStatus {
            id: report.id,
            app: (!report.app.is_empty()).then_some(report.app),
            state: state as i32,
            kind: match report.kind {
                GHOSTTY_PROGRAM_STATUS_KIND_PERMISSION => Some("permission".into()),
                GHOSTTY_PROGRAM_STATUS_KIND_QUESTION => Some("question".into()),
                GHOSTTY_PROGRAM_STATUS_KIND_AUTH => Some("auth".into()),
                _ => None,
            },
            title: (!report.title.is_empty()).then_some(report.title),
            message: (!report.message.is_empty()).then_some(report.message),
        };
        if program.id.is_empty() && previous != Some(state) {
            self.pending = None;
            match state {
                ProgramState::Working => {
                    if previous != Some(ProgramState::Waiting) {
                        self.program_started = Some(Instant::now());
                    }
                    self.terminal_notice = None;
                }
                ProgramState::Waiting | ProgramState::Done | ProgramState::Error => {
                    let elapsed_seconds = if state == ProgramState::Waiting {
                        None
                    } else {
                        self.program_started
                            .take()
                            .map(|start| start.elapsed().as_secs())
                    };
                    if !self.recent_notice() {
                        self.pending = Some(publisher.defer(
                            program.app.as_deref(),
                            Content::Program(ProgramNotification {
                                state: program.state,
                                message: program.message.clone(),
                                elapsed_seconds,
                            }),
                            NOTICE_SETTLE,
                        ));
                    }
                }
                ProgramState::Idle | ProgramState::Unspecified => self.program_started = None,
            }
        }
        self.programs.push(ProgramRecord {
            status: program,
            percent: u32::try_from(report.progress).ok(),
        });
    }
}

#[tokio::test]
async fn command_ring_and_unread_follow_the_same_deadline() {
    use crate::terminal::screen::Screen;
    use tty7_proto::v1::{
        CursorShape, Pane, ServerSettings, State, TerminalSettings, TerminalSize,
    };

    let size = TerminalSize {
        cols: Some(80),
        rows: Some(24),
        ..Default::default()
    };
    let settings = TerminalSettings {
        colors: Some(Default::default()),
        cursor_shape: CursorShape::Block as i32,
        ..Default::default()
    };
    let screen = Screen::new(&size, 100, (&settings).into()).unwrap();
    let mut live = Live::new(Pane::default(), size, screen);
    let publisher = Publisher {
        channel: &broadcast::channel(8).0,
        state: &State {
            settings: Some(ServerSettings {
                notify_threshold_secs: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        },
        pane_id: "pane",
    };
    let events = broadcast::channel(8).0;
    let output = |live: &mut Live, bytes: &[u8]| {
        live.screen.terminal.write(bytes);
        live.apply_status(&publisher, &events);
        live.sync_status()
    };

    output(&mut live, b"\x1b]133;C\x07");
    assert!(live.pane.status.as_ref().unwrap().ring.is_none());
    assert!(output(&mut live, b"\x1b]133;D;0\x07").is_none());
    assert_eq!(live.pane.status.as_ref().unwrap().unread_count, 0);

    let deadline = output(&mut live, b"\x1b]133;C\x07").unwrap();
    tokio::time::sleep_until(deadline).await;
    live.sync_status();
    assert_eq!(
        live.pane.status.as_ref().unwrap().ring,
        Some(PaneRing { percent: None })
    );
    output(&mut live, b"\x1b]7501;state=working:app=build\x07");
    output(&mut live, b"\x1b]9;4;1;42\x07");
    assert_eq!(
        live.pane.status.as_ref().unwrap().ring.unwrap().percent,
        Some(42)
    );
    output(&mut live, b"\x1b]9;4;0\x07");
    output(
        &mut live,
        b"\x1b]7501;state=working:app=build:progress=75\x07",
    );
    assert_eq!(
        live.pane.status.as_ref().unwrap().ring.unwrap().percent,
        Some(75)
    );
    output(&mut live, b"\x1b]133;D;0\x07");
    let status = live.pane.status.as_ref().unwrap();
    assert_eq!(
        (status.running, status.ring, status.unread_count),
        (Some(false), None, 1)
    );

    output(&mut live, b"\x1b]777;notify;Done;Result\x07");
    assert_eq!(live.pane.status.as_ref().unwrap().unread_count, 1);
    output(&mut live, b"\x1b]9;Another result\x07");
    assert_eq!(live.pane.status.as_ref().unwrap().unread_count, 2);
}
