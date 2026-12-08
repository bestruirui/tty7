use tty7_proto::v1::{State, StateEvent, WatchStateRequest, state_change, state_event};

pub struct Subscription {
    pub state: State,
    stream: tonic::Streaming<StateEvent>,
}

impl Subscription {
    pub async fn open(client: &mut crate::connection::Client) -> Result<Self, tonic::Status> {
        let mut stream = client
            .rpc
            .watch_state(WatchStateRequest {})
            .await?
            .into_inner();
        let first = stream.message().await?.ok_or_else(|| {
            tonic::Status::unavailable("state subscription ended before its snapshot")
        })?;
        let state_event::Event::Snapshot(state) = first.event.unwrap() else {
            unreachable!("WatchState starts with a snapshot");
        };
        Ok(Self { state, stream })
    }

    pub async fn next(&mut self) -> Result<(), tonic::Status> {
        let event = self
            .stream
            .message()
            .await?
            .ok_or_else(|| tonic::Status::unavailable("state subscription ended"))?;
        let state_event::Event::Changes(batch) = event.event.unwrap() else {
            unreachable!("WatchState sends one initial snapshot");
        };
        for update in batch.changes {
            match update.change.unwrap() {
                state_change::Change::Workspace(workspace) => {
                    if let Some(current) = self
                        .state
                        .workspaces
                        .iter_mut()
                        .find(|v| v.id == workspace.id)
                    {
                        *current = workspace;
                    } else {
                        self.state.workspaces.push(workspace);
                    }
                }
                state_change::Change::Tab(tab) => {
                    if let Some(current) = self.state.tabs.iter_mut().find(|v| v.id == tab.id) {
                        *current = tab;
                    } else {
                        self.state.tabs.push(tab);
                    }
                }
                state_change::Change::Pane(pane) => {
                    if let Some(current) = self.state.panes.iter_mut().find(|v| v.id == pane.id) {
                        *current = pane;
                    } else {
                        self.state.panes.push(pane);
                    }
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
        Ok(())
    }
}
