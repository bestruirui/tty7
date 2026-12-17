use tty7_proto::v1::{
    PaneNotification, ServerEvent, State, WatchEventsRequest, server_event, state_change,
};

pub enum Update {
    State,
    Notification(PaneNotification),
}

pub struct Subscription {
    pub state: State,
    stream: tonic::Streaming<ServerEvent>,
}

impl Subscription {
    pub async fn open(client: &mut crate::connection::Client) -> Result<Self, tonic::Status> {
        let mut stream = client
            .rpc
            .watch_events(WatchEventsRequest {})
            .await?
            .into_inner();
        let first = stream
            .message()
            .await?
            .ok_or_else(|| tonic::Status::unavailable("event stream ended before its snapshot"))?;
        let Some(server_event::Event::Snapshot(state)) = first.event else {
            return Err(tonic::Status::data_loss("expected initial state snapshot"));
        };
        Ok(Self { state, stream })
    }

    pub async fn next(&mut self) -> Result<Update, tonic::Status> {
        let event = self
            .stream
            .message()
            .await?
            .ok_or_else(|| tonic::Status::unavailable("event stream ended"))?;
        let batch = match event.event {
            Some(server_event::Event::Changes(batch)) => batch,
            Some(server_event::Event::Notification(note)) => return Ok(Update::Notification(note)),
            _ => return Err(tonic::Status::data_loss("unexpected event after snapshot")),
        };
        for update in batch.changes {
            match update.change.unwrap() {
                state_change::Change::Workspace(workspace) => {
                    upsert(&mut self.state.workspaces, workspace, |a, b| a.id == b.id);
                }
                state_change::Change::Tab(tab) => {
                    upsert(&mut self.state.tabs, tab, |a, b| a.id == b.id);
                }
                state_change::Change::Pane(pane) => {
                    upsert(&mut self.state.panes, pane, |a, b| a.id == b.id);
                }
                state_change::Change::RemovedWorkspaceId(id) => {
                    self.state.workspaces.retain(|v| v.id.as_ref() != Some(&id));
                }
                state_change::Change::RemovedTabId(id) => {
                    self.state.tabs.retain(|v| v.id.as_ref() != Some(&id));
                }
                state_change::Change::RemovedPaneId(id) => {
                    self.state.panes.retain(|v| v.id.as_ref() != Some(&id));
                }
                state_change::Change::Settings(settings) => self.state.settings = Some(settings),
                state_change::Change::Access(access) => self.state.access = Some(access),
            }
        }
        self.state.revision = batch.revision;
        Ok(Update::State)
    }
}

fn upsert<T>(values: &mut Vec<T>, value: T, same_id: impl Fn(&T, &T) -> bool) {
    if let Some(current) = values.iter_mut().find(|current| same_id(current, &value)) {
        *current = value;
    } else {
        values.push(value);
    }
}
