use crate::v1::{PaneNotification, ProgramState, pane_notification::Content};

pub struct Templates {
    pub waiting: &'static str,
    pub task_finished: &'static str,
    pub program_finished: &'static str,
    pub command_finished: &'static str,
    pub named_command_finished: &'static str,
}

pub struct Notification {
    pub pane_id: String,
    pub app: Option<String>,
    pub title: String,
    pub body: String,
}

impl Templates {
    pub fn render(&self, event: PaneNotification) -> Option<Notification> {
        let content = event.content?;
        let title = match &content {
            Content::Terminal(note) => note.title.clone().unwrap_or_default(),
            _ => event
                .workspace_name
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "tty7".to_owned()),
        };
        let body = match content {
            Content::Terminal(note) => note.body.unwrap_or_default(),
            Content::Program(program) => match program.state() {
                ProgramState::Waiting => program.message.unwrap_or_else(|| self.waiting.to_owned()),
                ProgramState::Error => program
                    .message
                    .unwrap_or_else(|| self.task_finished.to_owned()),
                _ => match program.elapsed_seconds {
                    Some(secs) => self.program_finished.replace("{secs}", &secs.to_string()),
                    None => self.task_finished.to_owned(),
                },
            },
            Content::Command(finished) => {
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
            app: event.app,
            title,
            body,
        })
    }
}
