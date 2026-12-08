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
        let mut created = None;
        let snapshot = loop {
            let first = events
                .message()
                .await?
                .ok_or_else(|| Status::unavailable("terminal ended before opening"))?;
            match first.event {
                Some(terminal_event::Event::Created(value)) => created = Some(value),
                Some(terminal_event::Event::Snapshot(snapshot)) => break snapshot,
                _ => {
                    return Err(Status::internal(
                        "terminal did not send its initial snapshot",
                    ));
                }
            }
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
    history: bool,
) -> Result<TerminalSnapshot, Status> {
    let mut session = Session::open(
        client,
        TerminalOpen {
            target: Some(terminal_open::Target::PaneId(pane_id)),
            mode: Some(TerminalMode::Observe as i32),
            allow_remote_clipboard_write: false,
            size: None,
            claim_size: false,
        },
    )
    .await?;
    if !history {
        return Ok(session.snapshot);
    }
    let mut snapshot = session.snapshot;
    loop {
        session
            .input
            .send(TerminalInput {
                payload: Some(terminal_input::Payload::History(snapshot.generation)),
            })
            .await
            .map_err(|_| Status::unavailable("terminal closed while reading history"))?;
        loop {
            let event = session
                .events
                .message()
                .await?
                .ok_or_else(|| Status::unavailable("terminal closed while reading history"))?;
            match event.event {
                Some(terminal_event::Event::Snapshot(replacement)) => snapshot = replacement,
                Some(terminal_event::Event::History(part))
                    if part.generation == snapshot.generation =>
                {
                    snapshot.data.extend(part.data);
                    if part.records == 0 {
                        return Ok(snapshot);
                    }
                }
                _ => continue,
            }
            break;
        }
    }
}
