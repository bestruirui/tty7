use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Status;
use tty7_proto::v1::{
    TerminalCreated, TerminalEvent, TerminalInput, TerminalMode, TerminalOpen, TerminalSnapshot,
    terminal_event, terminal_input, terminal_open,
};

pub struct Session {
    pub input: mpsc::Sender<TerminalInput>,
    pub events: tonic::Streaming<TerminalEvent>,
    pub snapshot: TerminalSnapshot,
    pub created: Option<TerminalCreated>,
}

impl Session {
    pub async fn open(client: &mut crate::Client, open: TerminalOpen) -> Result<Self, Status> {
        let (input, receiver) = mpsc::channel(32);
        input
            .send(TerminalInput {
                payload: Some(terminal_input::Payload::Open(open)),
            })
            .await
            .unwrap();
        let mut events = client
            .rpc
            .terminal(ReceiverStream::new(receiver))
            .await?
            .into_inner();
        let first = events
            .message()
            .await?
            .ok_or_else(|| Status::unavailable("terminal ended before opening"))?;
        let (created, snapshot) = match first.event.unwrap() {
            terminal_event::Event::Created(created) => (Some(created), TerminalSnapshot::default()),
            terminal_event::Event::Snapshot(snapshot) => (None, snapshot),
            _ => unreachable!("Terminal starts with a creation result or snapshot"),
        };
        Ok(Self {
            input,
            events,
            snapshot,
            created,
        })
    }
}

pub async fn capture(
    client: &mut crate::Client,
    pane_id: String,
) -> Result<TerminalSnapshot, Status> {
    let session = Session::open(
        client,
        TerminalOpen {
            target: Some(terminal_open::Target::PaneId(pane_id)),
            mode: Some(TerminalMode::Observe as i32),
            allow_remote_clipboard_write: false,
        },
    )
    .await?;
    Ok(session.snapshot)
}
