use crate::v1::{AgentKind, PaneNotification, pane_notification::Content};

pub struct Templates {
    pub waiting: &'static str,
    pub turn_finished: &'static str,
    pub agent_finished: &'static str,
    pub command_finished: &'static str,
    pub named_command_finished: &'static str,
}

pub struct Notification {
    pub pane_id: String,
    pub agent: Option<AgentKind>,
    pub title: String,
    pub body: String,
}

impl Templates {
    pub fn render(&self, event: PaneNotification) -> Option<Notification> {
        let agent = event.agent.and_then(|kind| AgentKind::try_from(kind).ok());
        let content = event.content?;
        let title = match &content {
            Content::Raw(note) => note.title.clone().unwrap_or_default(),
            _ => {
                let lead = agent.map_or("tty7", |kind| kind.display_name());
                match event.workspace_name.filter(|name| !name.is_empty()) {
                    Some(name) => format!("{lead} · {name}"),
                    None => lead.to_owned(),
                }
            }
        };
        let body = match content {
            Content::Raw(note) => note.body.unwrap_or_default(),
            Content::AgentWaiting(waiting) => waiting
                .message
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| self.waiting.to_owned()),
            Content::AgentFinished(finished) => match finished.elapsed_seconds {
                Some(secs) => self.agent_finished.replace("{secs}", &secs.to_string()),
                None => self.turn_finished.to_owned(),
            },
            Content::CommandFinished(finished) => {
                let command = finished.command.trim();
                let secs = finished.elapsed_seconds.to_string();
                if command.is_empty() {
                    self.command_finished.replace("{secs}", &secs)
                } else {
                    self.named_command_finished
                        .replace("{secs}", &secs)
                        .replace("{command}", command)
                }
            }
        };
        Some(Notification {
            pane_id: event.pane_id,
            agent,
            title,
            body,
        })
    }
}
