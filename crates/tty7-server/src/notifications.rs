use std::time::Duration;

use tokio::sync::{broadcast, oneshot};
use tty7_proto::v1::{PaneNotification, State, pane_notification::Content, server_event};

pub(crate) struct Publisher<'a> {
    pub(crate) channel: &'a broadcast::Sender<server_event::Event>,
    pub(crate) state: &'a State,
    pub(crate) pane_id: &'a str,
}

impl Publisher<'_> {
    fn notification(&self, app: Option<&str>, content: Content) -> PaneNotification {
        PaneNotification {
            pane_id: self.pane_id.to_owned(),
            app: app.map(str::to_owned),
            workspace_name: self
                .state
                .workspace_for_pane(self.pane_id)
                .and_then(|workspace| workspace.name.clone()),
            content: Some(content),
        }
    }

    pub(crate) fn publish(&self, app: Option<&str>, content: Content) {
        let notification = self.notification(app, content);
        let _ = self
            .channel
            .send(server_event::Event::Notification(notification));
    }

    pub(crate) fn defer(
        &self,
        app: Option<&str>,
        content: Content,
        delay: Duration,
    ) -> oneshot::Sender<bool> {
        let notification = self.notification(app, content);
        let channel = self.channel.clone();
        let (pending, decision) = oneshot::channel();
        tokio::spawn(async move {
            let deliver = tokio::select! {
                biased;
                decision = decision => decision.unwrap_or(false),
                _ = tokio::time::sleep(delay) => true,
            };
            if deliver {
                let _ = channel.send(server_event::Event::Notification(notification));
            }
        });
        pending
    }
}
