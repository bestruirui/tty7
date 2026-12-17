use std::time::{Duration, Instant};

use tokio::sync::{broadcast, oneshot};
use tty7_proto::v1::{
    AgentFinished, AgentState, AgentStatus, AgentWaiting, CommandFinished, CommandResult,
    PaneNotification, State, TerminalNotification, pane_notification::Content, server_event,
};

const SETTLE: Duration = Duration::from_millis(1500);

#[derive(Default)]
pub(crate) struct PaneNotices {
    started: Option<Instant>,
    program_at: Option<Instant>,
    pending: Option<oneshot::Sender<bool>>,
}

pub(crate) struct Publisher<'a> {
    pub(crate) channel: &'a broadcast::Sender<server_event::Event>,
    pub(crate) state: &'a State,
    pub(crate) pane_id: &'a str,
}

impl Publisher<'_> {
    fn event(&self, agent: Option<i32>, content: Content) -> server_event::Event {
        server_event::Event::Notification(PaneNotification {
            pane_id: self.pane_id.to_owned(),
            agent,
            workspace_name: self
                .state
                .workspace_for_pane(self.pane_id)
                .and_then(|workspace| workspace.name.clone()),
            content: Some(content),
        })
    }
}

impl PaneNotices {
    pub(crate) fn command_started(&mut self) {
        if let Some(pending) = self.pending.take() {
            let _ = pending.send(true);
        }
        *self = Self::default();
    }

    pub(crate) fn program(
        &mut self,
        publisher: &Publisher,
        agent: Option<i32>,
        note: TerminalNotification,
    ) {
        if note.title.as_deref().is_none_or(str::is_empty)
            && note.body.as_deref().is_none_or(str::is_empty)
        {
            return;
        }
        // A program notification may arrive on either side of its hook.
        let replaced = self.pending.take().is_some_and(|tx| tx.send(false).is_ok());
        self.program_at = (!replaced).then(Instant::now);
        let _ = publisher
            .channel
            .send(publisher.event(agent, Content::Raw(note)));
    }

    pub(crate) fn command_finished(
        &mut self,
        publisher: &Publisher,
        result: &CommandResult,
        hook_reported: bool,
    ) {
        if hook_reported {
            return;
        }
        let elapsed_seconds = result.elapsed.as_ref().unwrap().seconds as u64;
        let content = if result.agent.is_some() {
            Content::AgentFinished(AgentFinished {
                elapsed_seconds: Some(elapsed_seconds),
            })
        } else {
            let settings = publisher.state.settings.as_ref().unwrap();
            if elapsed_seconds < settings.notify_threshold_secs.unwrap() {
                return;
            }
            Content::CommandFinished(CommandFinished {
                command: result.command.clone(),
                elapsed_seconds,
            })
        };
        self.fallback(publisher, result.agent, content);
    }

    pub(crate) fn agent_changed(
        &mut self,
        publisher: &Publisher,
        previous: AgentStatus,
        agent: &AgentState,
    ) {
        let status = agent.status();
        if status == previous {
            return;
        }
        self.pending = None;
        let content = match status {
            AgentStatus::Working => {
                self.program_at = None;
                if previous != AgentStatus::Waiting {
                    self.started = Some(Instant::now());
                }
                return;
            }
            AgentStatus::Waiting => Content::AgentWaiting(AgentWaiting {
                message: agent.message.clone(),
            }),
            AgentStatus::Done
                if matches!(previous, AgentStatus::Working | AgentStatus::Waiting) =>
            {
                Content::AgentFinished(AgentFinished {
                    elapsed_seconds: self.started.take().map(|start| start.elapsed().as_secs()),
                })
            }
            _ => {
                *self = Self::default();
                return;
            }
        };
        self.fallback(publisher, agent.kind, content);
    }

    fn fallback(&mut self, publisher: &Publisher, agent: Option<i32>, content: Content) {
        if self
            .program_at
            .take()
            .is_some_and(|at| at.elapsed() <= SETTLE)
        {
            return;
        }
        let event = publisher.event(agent, content);
        let channel = publisher.channel.clone();
        let (pending, decision) = oneshot::channel();
        self.pending = Some(pending);
        tokio::spawn(async move {
            let deliver = tokio::select! {
                biased;
                decision = decision => decision.unwrap_or(false),
                _ = tokio::time::sleep(SETTLE) => true,
            };
            if deliver {
                let _ = channel.send(event);
            }
        });
    }
}
