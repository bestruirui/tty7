mod link;

// The Rust half of the tty7 mobile app.
//
// The WebView draws; this side holds the network. The phone's iroh endpoint,
// its key, the list of paired machines and every live stream live here, and
// the frontend reaches them through a handful of commands. Terminal output
// crosses to the WebView as raw bytes on a Tauri channel — an `ArrayBuffer`
// on the far side, handed to xterm.js as-is — batched so a flood of output
// costs a few dozen bridge crossings a second rather than one per chunk.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use crate::link::{Host, LinkInfo, Session};
use serde::{Deserialize, Serialize};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{Manager, State};
use tokio::sync::{Mutex, OnceCell, mpsc};
use tty7_client::v1::{
    StateEvent, TakeTerminalLeaseRequest, TerminalCreated, TerminalEvent, TerminalInput,
    TerminalLeaseRequest, TerminalOpen, terminal_event, terminal_input, terminal_lease_request,
};
use tty7_common::term_modes::{BRACKETED_PASTE, TerminalModes, keyboard, paste};
use tty7_transport::iroh::{self, Address, Endpoint, Peer, SecretKey};

/// How often the link's path and round trip are reported while a machine is
/// on screen.
const LINK_REPORT: Duration = Duration::from_secs(2);

struct AppState {
    dir: PathBuf,
    hosts: std::sync::Mutex<Vec<Host>>,
    endpoint: OnceCell<Endpoint>,
    sessions: Mutex<HashMap<String, Session>>,
    connecting: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Cancellation handles for each host state stream.
    controls: Mutex<HashMap<u32, (String, tokio::sync::oneshot::Sender<()>)>>,
    next_watch: AtomicU32,
    panes: Mutex<HashMap<u32, mpsc::UnboundedSender<PaneInput>>>,
    next_pane: AtomicU32,
    uploads: Mutex<HashMap<u32, Arc<Mutex<tty7_client::upload::Upload>>>>,
    next_upload: AtomicU32,
}

type CmdResult<T> = Result<T, String>;

#[derive(Deserialize)]
struct GridSize {
    cols: u16,
    rows: u16,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum PaneInput {
    Raw {
        data: String,
    },
    Key {
        key: keyboard::Keystroke,
    },
    Paste {
        data: String,
    },
    #[serde(skip)]
    Request(TerminalInput),
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_error_says_each_thing_once() {
        let e = anyhow::anyhow!("aborted by peer: refused")
            .context("aborted by peer: refused")
            .context("could not reach studio");
        assert_eq!(
            super::err(e),
            "could not reach studio: aborted by peer: refused"
        );
    }
}

fn err(e: impl std::fmt::Display) -> String {
    // `{:#}` walks anyhow's chain, so "could not reach studio: no route"
    // reaches the user rather than just the outermost context. A chain can
    // say the same thing at several layers — QUIC's close reason is repeated
    // by each wrapper around it — and once is enough.
    let full = format!("{e:#}");
    let mut said: Vec<&str> = Vec::new();
    for part in full.split(": ") {
        if !said.contains(&part) {
            said.push(part);
        }
    }
    said.join(": ")
}

impl AppState {
    async fn endpoint(&self) -> anyhow::Result<&Endpoint> {
        self.endpoint
            .get_or_try_init(|| async {
                let key = load_or_create_key(&self.dir.join("phone.key"))?;
                iroh::bind(key).await
            })
            .await
    }

    fn hosts_path(&self) -> PathBuf {
        self.dir.join("hosts.json")
    }

    fn host(&self, id: &str) -> CmdResult<Host> {
        self.hosts
            .lock()
            .unwrap()
            .iter()
            .find(|host| host.id.as_deref() == Some(id))
            .cloned()
            .ok_or_else(|| "that machine is not paired".to_string())
    }

    /// The live session to a machine, dialing a new one if there is none or
    /// the last one has dropped (the app was backgrounded, the network moved).
    ///
    /// The lock is not held while dialing: a machine that is offline takes a
    /// long time to fail, and `forget` must not wait behind it.
    async fn session(&self, host_id: &str) -> CmdResult<Session> {
        let gate = self
            .connecting
            .lock()
            .await
            .entry(host_id.to_owned())
            .or_default()
            .clone();
        let _connecting = gate.lock().await;
        if let Some(s) = self.sessions.lock().await.get(host_id)
            && !s.is_closed()
        {
            return Ok(s.clone());
        }
        let host = self.host(host_id)?;
        let endpoint = self.endpoint().await.map_err(err)?;
        let session = Session::connect(endpoint, &host).await.map_err(err)?;
        let mut sessions = self.sessions.lock().await;
        // Forgotten while dialing: the session is not wanted.
        if self.host(host_id).is_err() {
            session.close();
            return Err("that machine is not paired".into());
        }
        sessions.insert(host_id.to_string(), session.clone());
        Ok(session)
    }
}

/// The phone's identity. Kept in the app's private data directory; moving it
/// to the Keychain / Keystore is a follow-up.
fn load_or_create_key(path: &std::path::Path) -> anyhow::Result<SecretKey> {
    if let Ok(bytes) = std::fs::read(path) {
        let bytes: [u8; 32] = bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("this phone's pairing key is damaged — pair again"))?;
        return Ok(SecretKey::from_bytes(&bytes));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let key = SecretKey::generate();
    std::fs::write(path, key.to_bytes())?;
    Ok(key)
}

#[tauri::command]
fn hosts(state: State<'_, Arc<AppState>>) -> Vec<Host> {
    state.hosts.lock().unwrap().clone()
}

#[tauri::command]
async fn pair(
    state: State<'_, Arc<AppState>>,
    code: String,
    device_name: String,
) -> CmdResult<Host> {
    let endpoint = state.endpoint().await.map_err(err)?.clone();
    let code = tty7_client::pairing::decode(&code).map_err(err)?;
    let peer = Peer {
        endpoint,
        address: Address {
            id: code.host_id.clone().unwrap(),
            relay: code.relay.clone(),
            addrs: code.addrs.clone(),
        },
    };
    let mut client = tty7_client::Client::connect(peer, None)
        .await
        .map_err(err)?;
    client
        .rpc
        .pair(tty7_client::v1::PairRequest {
            secret: code.secret.clone(),
            device_name: Some(device_name),
        })
        .await
        .map_err(err)?;
    let host = Host {
        id: code.host_id,
        name: code.host_name,
        relay: code.relay,
        addrs: code.addrs,
        machine: code.machine,
        paired_at: Some({
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap();
            pbjson_types::Timestamp {
                seconds: now.as_secs() as i64,
                nanos: now.subsec_nanos() as i32,
            }
        }),
    };
    let mut hosts = state.hosts.lock().unwrap();
    hosts.retain(|h| h.id != host.id);
    hosts.push(host.clone());
    tty7_common::config::write_json(&state.hosts_path(), &*hosts, true).map_err(err)?;
    Ok(host)
}

#[tauri::command]
async fn forget(state: State<'_, Arc<AppState>>, host_id: String) -> CmdResult<()> {
    // Off the list first, so a dial still under way finds it gone.
    {
        let mut hosts = state.hosts.lock().unwrap();
        hosts.retain(|h| h.id.as_ref() != Some(&host_id));
        tty7_common::config::write_json(&state.hosts_path(), &*hosts, true).map_err(err)?;
    }
    if let Some(s) = state.sessions.lock().await.remove(&host_id) {
        s.close();
    }
    // After the close, so a refresh in flight on it fails rather than holds
    // the lock.
    state
        .controls
        .lock()
        .await
        .retain(|_, (host, _)| *host != host_id);
    Ok(())
}

/// How long a machine has to answer, back from the background, before its
/// connection is taken for dead. A few round trips even over a relay; much
/// less than the idle timeout a stale connection would otherwise wait out.
const ALIVE_WAIT: Duration = Duration::from_secs(3);

/// Whether the connection to a machine still works, asked as the app comes
/// back from the background. One that does keeps its streams, and what
/// happened meanwhile arrives on them; one that does not is closed and
/// dropped, so the next dial starts fresh rather than on the dead one.
#[tauri::command]
async fn alive(state: State<'_, Arc<AppState>>, host_id: String) -> CmdResult<bool> {
    let Some(session) = state.sessions.lock().await.get(&host_id).cloned() else {
        return Ok(false);
    };
    if session.answers(ALIVE_WAIT).await {
        return Ok(true);
    }
    session.close();
    let mut sessions = state.sessions.lock().await;
    // Dialed again meanwhile: that one is not this one's to drop.
    if sessions.get(&host_id).is_some_and(|s| s.is_closed()) {
        sessions.remove(&host_id);
    }
    Ok(false)
}

/// What a machine's screen hears about it.
#[derive(Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum TreeMsg {
    State {
        event: StateEvent,
    },
    Link {
        link: LinkInfo,
    },
    /// The stream ended; `message` says why when it broke rather than ended.
    Closed {
        message: Option<String>,
    },
}

/// Subscribes to a machine's tree. Resolves once the subscription is up; the
/// tree itself, and link reports, arrive on `on_event` until the stream ends.
#[tauri::command]
async fn watch(
    state: State<'_, Arc<AppState>>,
    host_id: String,
    on_event: Channel<TreeMsg>,
) -> CmdResult<u32> {
    let session = state.session(&host_id).await?;
    let mut events = session
        .client
        .rpc
        .clone()
        .watch_state(tty7_client::v1::WatchStateRequest {})
        .await
        .map_err(err)?
        .into_inner();
    let (sender, mut stopped) = tokio::sync::oneshot::channel();
    let id = state.next_watch.fetch_add(1, Ordering::Relaxed);
    state.controls.lock().await.insert(id, (host_id, sender));
    let app_state = state.inner().clone();

    tokio::spawn(async move {
        let mut link = tokio::time::interval(LINK_REPORT);
        'stream: loop {
            tokio::select! {
                _ = &mut stopped => break,
                event = events.message() => {
                    let (msg, last) = match event {
                        Ok(Some(event)) => (TreeMsg::State { event }, false),
                        Err(error) => {
                            (TreeMsg::Closed { message: Some(err(error)) }, true)
                        }
                        Ok(None) => (TreeMsg::Closed { message: None }, true),
                    };
                    if on_event.send(msg).is_err() {
                        break 'stream;
                    }
                    if last {
                        break 'stream;
                    }
                }
                _ = link.tick() => {
                    if on_event.send(TreeMsg::Link { link: session.link() }).is_err() {
                        break 'stream;
                    }
                }
            }
        }
        app_state.controls.lock().await.remove(&id);
    });
    Ok(id)
}

/// Ends a watch: dropping its sender finishes the stream, the backend stops
/// sending, and the reading task ends with it.
#[tauri::command]
async fn unwatch(state: State<'_, Arc<AppState>>, watch: u32) -> CmdResult<()> {
    state.controls.lock().await.remove(&watch);
    Ok(())
}

#[tauri::command]
async fn set_workspace_groups(
    state: State<'_, Arc<AppState>>,
    host_id: String,
    request: tty7_client::v1::SetWorkspaceGroupsRequest,
) -> CmdResult<tty7_client::v1::Workspace> {
    let session = state.session(&host_id).await?;
    session
        .client
        .rpc
        .clone()
        .set_workspace_groups(request)
        .await
        .map(|response| response.into_inner())
        .map_err(err)
}

/// Closes a pane on the machine for good, ending whatever runs in it — not
/// [`pane_close`], which only stops this phone watching one. The tree drops
/// it on its own.
#[tauri::command]
async fn pane_kill(
    state: State<'_, Arc<AppState>>,
    host_id: String,
    pane_id: String,
) -> CmdResult<()> {
    let session = state.session(&host_id).await?;
    session
        .client
        .rpc
        .clone()
        .close_pane(tty7_client::v1::ClosePaneRequest {
            pane_id: Some(pane_id),
        })
        .await
        .map(|_| ())
        .map_err(err)
}

/// Closes a tab and its terminal processes.
#[tauri::command]
async fn tab_close(
    state: State<'_, Arc<AppState>>,
    host_id: String,
    tab_id: String,
) -> CmdResult<()> {
    let session = state.session(&host_id).await?;
    session
        .client
        .rpc
        .clone()
        .close_tab(tty7_client::v1::CloseTabRequest {
            tab_id: Some(tab_id),
        })
        .await
        .map(|_| ())
        .map_err(err)
}

#[tauri::command]
async fn upload_start(
    state: State<'_, Arc<AppState>>,
    host_id: String,
    name: String,
    size: u64,
) -> CmdResult<u32> {
    let session = state.session(&host_id).await?;
    let upload = tty7_client::upload::Upload::start(
        &mut session.client.clone(),
        tty7_client::v1::UploadStart {
            name: Some(name),
            size: Some(size),
            directory: false,
        },
    )
    .await
    .map_err(err)?;
    let id = state.next_upload.fetch_add(1, Ordering::Relaxed);
    state
        .uploads
        .lock()
        .await
        .insert(id, Arc::new(Mutex::new(upload)));
    Ok(id)
}

#[tauri::command]
async fn upload_chunk(
    state: State<'_, Arc<AppState>>,
    request: tauri::ipc::Request<'_>,
) -> CmdResult<()> {
    let id: u32 = request
        .headers()
        .get("x-upload")
        .and_then(|header| header.to_str().ok())
        .and_then(|id| id.parse().ok())
        .ok_or("no upload given")?;
    let tauri::ipc::InvokeBody::Raw(bytes) = request.body() else {
        return Err("the chunk did not arrive as bytes".into());
    };
    let upload = state
        .uploads
        .lock()
        .await
        .get(&id)
        .cloned()
        .ok_or("upload is no longer active")?;
    let bytes = bytes.clone();
    let result = upload.lock().await.write(bytes).await;
    if result.is_err() {
        state.uploads.lock().await.remove(&id);
    }
    result.map_err(err)
}

#[tauri::command]
async fn upload_finish(state: State<'_, Arc<AppState>>, id: u32) -> CmdResult<String> {
    let upload = state
        .uploads
        .lock()
        .await
        .remove(&id)
        .ok_or("upload is no longer active")?;
    let upload = Arc::try_unwrap(upload)
        .map_err(|_| "upload is still writing".to_string())?
        .into_inner();
    upload.finish().await.map_err(err)
}

#[tauri::command]
async fn upload_abort(state: State<'_, Arc<AppState>>, id: u32) -> CmdResult<()> {
    state.uploads.lock().await.remove(&id);
    Ok(())
}

#[tauri::command]
async fn pane_open(
    state: State<'_, Arc<AppState>>,
    host_id: String,
    open: TerminalOpen,
    on_output: Channel<InvokeResponseBody>,
) -> CmdResult<(u32, Option<TerminalCreated>)> {
    let session = state.session(&host_id).await?;
    let terminal = tty7_client::terminal::Session::open(&mut session.client.clone(), open)
        .await
        .map_err(err)?;
    let created = terminal.created;
    let mut screen = terminal.events;
    let keys = terminal.input;
    let mut modes = TerminalModes::new();
    for event in &terminal.snapshot.events {
        if let Some(tty7_client::v1::terminal_replay_event::Event::Output(bytes)) = &event.event {
            modes.feed(bytes);
        }
    }
    modes.take_queries();
    on_output
        .send(InvokeResponseBody::Json(
            serde_json::to_string(&TerminalEvent {
                event: Some(terminal_event::Event::Snapshot(terminal.snapshot)),
            })
            .unwrap(),
        ))
        .map_err(err)?;
    let handle = state.next_pane.fetch_add(1, Ordering::Relaxed);
    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<PaneInput>();
    state.panes.lock().await.insert(handle, input_tx);
    let app_state = state.inner().clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                input = input_rx.recv() => {
                    let Some(input) = input else { break };
                    let input = match input {
                        PaneInput::Request(request) => request,
                        input => {
                            let bytes = match input {
                                PaneInput::Raw { data } => data.into_bytes(),
                                PaneInput::Key { key } => {
                                    let Some(bytes) = keyboard::keystroke_to_bytes(&key, modes.key_flags(session.conpty)) else { continue; };
                                    bytes
                                }
                                PaneInput::Paste { data } => paste::paste_bytes(data.as_bytes(), modes.is_on(BRACKETED_PASTE)),
                                PaneInput::Request(_) => unreachable!(),
                            };
                            TerminalInput { payload: Some(terminal_input::Payload::Input(bytes)) }
                        }
                    };
                    let result = keys.send(input).await;
                    if let Err(error) = result {
                        let event = TerminalEvent { event: Some(terminal_event::Event::Error(tty7_client::proto::google::rpc::Status {
                            code: 13, message: err(error), details: Vec::new(),
                        })) };
                        let _ = on_output.send(InvokeResponseBody::Json(serde_json::to_string(&event).unwrap()));
                        break;
                    }
                }
                event = screen.message() => {
                    let event = match event {
                        Ok(Some(event)) => event,
                        Err(error) => TerminalEvent { event: Some(terminal_event::Event::Error(tty7_client::proto::google::rpc::Status {
                            code: 14, message: err(error), details: Vec::new(),
                        })) },
                        Ok(None) => TerminalEvent { event: Some(terminal_event::Event::Error(tty7_client::proto::google::rpc::Status {
                            code: 14, message: "terminal stream ended".into(), details: Vec::new(),
                        })) },
                    };
                    let ended = matches!(event.event, Some(terminal_event::Event::Exited(_)) | Some(terminal_event::Event::Error(_)));
                    let sent = match event.event {
                        Some(terminal_event::Event::Output(bytes)) => {
                            modes.feed(&bytes);
                            modes.take_queries();
                            on_output.send(InvokeResponseBody::Raw(bytes))
                        }
                        _ => on_output.send(InvokeResponseBody::Json(serde_json::to_string(&event).unwrap())),
                    };
                    if sent.is_err() || ended { break; }
                }
            }
        }
        app_state.panes.lock().await.remove(&handle);
    });
    Ok((handle, created))
}

#[tauri::command]
async fn pane_input(
    state: State<'_, Arc<AppState>>,
    handle: u32,
    input: PaneInput,
) -> CmdResult<()> {
    match state.panes.lock().await.get(&handle) {
        Some(tx) => tx
            .send(input)
            .map_err(|_| "the pane has closed".to_string()),
        None => Err("the pane has closed".into()),
    }
}

/// Runs the pane at `size` — the phone's screen — or, with none, gives it
/// back to the desktop's. Answered on the pane's channel with a `lease` event.
#[tauri::command]
async fn pane_lease(
    state: State<'_, Arc<AppState>>,
    handle: u32,
    size: Option<GridSize>,
) -> CmdResult<()> {
    let request = TerminalInput {
        payload: Some(terminal_input::Payload::Lease(TerminalLeaseRequest {
            request: Some(match size {
                Some(size) => terminal_lease_request::Request::Take(TakeTerminalLeaseRequest {
                    size: Some(tty7_client::v1::TerminalSize {
                        cols: Some(u32::from(size.cols)),
                        rows: Some(u32::from(size.rows)),
                        cell_w: 8,
                        cell_h: 16,
                    }),
                    by: Some("phone".into()),
                }),
                None => terminal_lease_request::Request::Release(Default::default()),
            }),
        })),
    };
    match state.panes.lock().await.get(&handle) {
        Some(tx) => tx
            .send(PaneInput::Request(request))
            .map_err(|_| "the pane has closed".to_string()),
        None => Err("the pane has closed".into()),
    }
}

#[tauri::command]
async fn pane_close(state: State<'_, Arc<AppState>>, handle: u32) -> CmdResult<()> {
    // Dropping the sender ends the input task, which finishes the stream; the
    // gateway then drops its observer.
    state.panes.lock().await.remove(&handle);
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // iroh builds its reqwest client with `rustls-no-provider`, which panics
    // unless a process-wide provider is installed first. AWS-LC is the one
    // already in the tree. An `Err` means one is installed, which is fine.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    #[cfg(target_os = "ios")]
    launch_link::catch();

    // Links tapped in a pane open in the phone's browser.
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init());
    // Scanning the pairing QR code. Phones only: the desktop dev build has no
    // camera to point and pastes the code instead.
    #[cfg(mobile)]
    let builder = builder
        .plugin(tauri_plugin_barcode_scanner::init())
        .plugin(tauri_plugin_biometric::init())
        .plugin(tauri_plugin_haptics::init());

    builder
        .setup(|app| {
            #[cfg(target_os = "ios")]
            if let Some(window) = app.get_webview_window("main") {
                edge_to_edge(&window);
                keyboard(&window);
            }
            #[cfg(target_os = "ios")]
            background_grace();
            let dir = app.path().app_data_dir()?;
            let hosts: Vec<Host> =
                tty7_common::config::read_json(&dir.join("hosts.json"))?.unwrap_or_default();
            for host in &hosts {
                if host.id.is_none() || host.name.is_none() {
                    return Err("paired host needs an ID and name".into());
                }
            }
            app.manage(Arc::new(AppState {
                dir,
                hosts: std::sync::Mutex::new(hosts),
                endpoint: OnceCell::new(),
                sessions: Mutex::new(HashMap::new()),
                connecting: Mutex::new(HashMap::new()),
                controls: Mutex::new(HashMap::new()),
                panes: Mutex::new(HashMap::new()),
                next_pane: AtomicU32::new(1),
                uploads: Mutex::new(HashMap::new()),
                next_upload: AtomicU32::new(1),
                next_watch: AtomicU32::new(1),
            }));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            hosts,
            pair,
            forget,
            watch,
            unwatch,
            alive,
            keep_alive,
            set_workspace_groups,
            tab_close,
            pane_kill,
            upload_start,
            upload_chunk,
            upload_finish,
            upload_abort,
            pane_open,
            pane_input,
            pane_lease,
            pane_close,
            appearance,
            insets,
            to_background,
            opened_link
        ])
        .build(tauri::generate_context!())
        .expect("error while building tty7")
        .run(|_app, _event| {
            #[cfg(any(target_os = "ios", target_os = "android"))]
            if let tauri::RunEvent::Opened { urls } = _event {
                opened(_app, urls);
            }
        });
}

/// A link the app was opened with that the page has not taken yet: one that
/// launched the app arrives before the page is there to hear it.
static OPENED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// The desktop's pairing code is a `tty7pair:` link, so a phone's camera
/// pointed at its QR code opens the app with it (`Info.ios.plist`, the
/// Android manifest). Kept for the page to ask for, and told to it if it is
/// already listening.
#[cfg(any(target_os = "ios", target_os = "android"))]
fn opened(app: &tauri::AppHandle, urls: Vec<tauri::Url>) {
    use tauri::Emitter as _;
    let Some(link) = urls
        .into_iter()
        .map(String::from)
        .find(|u| u.starts_with("tty7pair:"))
    else {
        return;
    };
    *OPENED.lock().unwrap_or_else(|e| e.into_inner()) = Some(link.clone());
    let _ = app.emit("opened-link", link);
}

/// A link that launches the app on iOS. UIKit hands it to the app's first
/// scene as that connects, in the connection options, and the event loop
/// (tao) passes on only the links that come once the scene is up. So its
/// scene delegate's connect is wrapped to keep the link on the way. The
/// delegate class exists once the app delegate does, which is installed as
/// UIKit starts: the wrap goes on then.
#[cfg(target_os = "ios")]
mod launch_link {
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
    use objc2::sel;
    use std::ffi::{CStr, c_char};
    use std::sync::OnceLock;

    static SET_DELEGATE: OnceLock<usize> = OnceLock::new();
    static CONNECT: OnceLock<usize> = OnceLock::new();

    type SetDelegate = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject);
    type Connect = unsafe extern "C-unwind" fn(
        *mut AnyObject,
        Sel,
        *mut AnyObject,
        *mut AnyObject,
        *mut AnyObject,
    );

    /// Swaps `selector`'s implementation on `class` for `imp`, keeping the
    /// one it had in `previous`.
    unsafe fn wrap(class: *const AnyClass, selector: Sel, imp: Imp, previous: &OnceLock<usize>) {
        unsafe {
            let method = objc2::ffi::class_getInstanceMethod(class, selector);
            if method.is_null() || previous.get().is_some() {
                return;
            }
            if let Some(original) = objc2::ffi::method_setImplementation(method as *mut _, imp) {
                let _ = previous.set(original as usize);
            }
        }
    }

    pub fn catch() {
        if let Some(app) = AnyClass::get(c"UIApplication") {
            unsafe {
                let imp: Imp = std::mem::transmute(set_delegate as SetDelegate);
                wrap(app, sel!(setDelegate:), imp, &SET_DELEGATE);
            }
        }
    }

    unsafe extern "C-unwind" fn set_delegate(
        this: *mut AnyObject,
        cmd: Sel,
        delegate: *mut AnyObject,
    ) {
        unsafe {
            if let Some(&previous) = SET_DELEGATE.get() {
                let previous: SetDelegate = std::mem::transmute(previous);
                previous(this, cmd, delegate);
            }
            if let Some(scene) = AnyClass::get(c"TaoSceneDelegate") {
                let imp: Imp = std::mem::transmute(connect as Connect);
                wrap(
                    scene,
                    sel!(scene:willConnectToSession:options:),
                    imp,
                    &CONNECT,
                );
            }
        }
    }

    unsafe extern "C-unwind" fn connect(
        this: *mut AnyObject,
        cmd: Sel,
        scene: *mut AnyObject,
        session: *mut AnyObject,
        options: *mut AnyObject,
    ) {
        unsafe {
            if !options.is_null() {
                let contexts: *mut AnyObject = msg_send![options, URLContexts];
                let context: *mut AnyObject = if contexts.is_null() {
                    std::ptr::null_mut()
                } else {
                    msg_send![contexts, anyObject]
                };
                let url: *mut AnyObject = if context.is_null() {
                    std::ptr::null_mut()
                } else {
                    msg_send![context, URL]
                };
                let text: *mut AnyObject = if url.is_null() {
                    std::ptr::null_mut()
                } else {
                    msg_send![url, absoluteString]
                };
                let utf8: *const c_char = if text.is_null() {
                    std::ptr::null()
                } else {
                    msg_send![text, UTF8String]
                };
                if !utf8.is_null() {
                    let link = CStr::from_ptr(utf8).to_string_lossy().into_owned();
                    if link.starts_with("tty7pair:") {
                        *super::OPENED.lock().unwrap_or_else(|e| e.into_inner()) = Some(link);
                    }
                }
            }
            if let Some(&previous) = CONNECT.get() {
                let previous: Connect = std::mem::transmute(previous);
                previous(this, cmd, scene, session, options);
            }
        }
    }
}

/// The link the app was opened with, once.
#[tauri::command]
fn opened_link() -> Option<String> {
    OPENED.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// Light, dark or the system's, for what the page does not draw itself: the
/// status bar, the keyboard, the scanner's chrome. The page follows along, as
/// the WebView reports the window's style as `prefers-color-scheme`.
#[tauri::command]
fn appearance(window: tauri::WebviewWindow, style: String) {
    #[cfg(target_os = "ios")]
    {
        use objc2::msg_send;
        use objc2::runtime::AnyObject;
        // `UIUserInterfaceStyle`: unspecified follows the system.
        let style: isize = match style.as_str() {
            "light" => 1,
            "dark" => 2,
            _ => 0,
        };
        let _ = window.with_webview(move |webview| unsafe {
            let Some(wk) = (webview.inner() as *const AnyObject).as_ref() else {
                return;
            };
            let ui_window: *const AnyObject = msg_send![wk, window];
            if let Some(ui_window) = ui_window.as_ref() {
                let _: () = msg_send![ui_window, setOverrideUserInterfaceStyle: style];
            }
        });
    }
    #[cfg(not(target_os = "ios"))]
    let _ = (window, style);
}

/// Lets the page run under the status bar and the home indicator, and leaves
/// the safe areas to it (`viewport-fit=cover` and `env(safe-area-inset-*)` in
/// the CSS). By default the WKWebView's scroll view insets its content by the
/// safe areas as well, so each was counted twice: the page sat a status bar's
/// height too low, with a blank band under it.
#[cfg(target_os = "ios")]
fn edge_to_edge(window: &tauri::WebviewWindow) {
    use objc2::msg_send;
    use objc2::runtime::AnyObject;
    /// `UIScrollViewContentInsetAdjustmentBehavior.never`.
    const NEVER: isize = 2;
    let _ = window.with_webview(|webview| unsafe {
        let Some(wk) = (webview.inner() as *const AnyObject).as_ref() else {
            return;
        };
        let scroll: *const AnyObject = msg_send![wk, scrollView];
        if let Some(scroll) = scroll.as_ref() {
            let _: () = msg_send![scroll, setContentInsetAdjustmentBehavior: NEVER];
        }
    });
}

/// The keyboard, told to the page. The WebView runs edge to edge, and so it
/// says the keyboard's size unreliably — not at all while WebKit's form bar
/// is up, and halfway through its move otherwise: the page would go on under
/// it, the message box with it. Where its top edge lands, and how long it
/// takes to get there, are sent as a `native-keyboard` event as it starts to
/// move, as Android's MainActivity sends its height. And WebKit's bar over it — the
/// previous, next and Done of a web form — goes: a terminal has no form to
/// step through, and the room is the pane's.
#[cfg(target_os = "ios")]
fn keyboard(window: &tauri::WebviewWindow) {
    use block2::RcBlock;
    use objc2::encode::{Encode, Encoding};
    use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
    use objc2::{msg_send, sel};
    use std::ffi::{CStr, CString};
    use std::ptr::{NonNull, null_mut};

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Pair(f64, f64);
    /// A CGRect: its origin, then its size, laid out alike.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Rect(Pair, Pair);
    unsafe impl Encode for Rect {
        const ENCODING: Encoding = Encoding::Struct(
            "CGRect",
            &[
                Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]),
                Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]),
            ],
        );
    }

    unsafe extern "C-unwind" fn no_bar(_this: *mut AnyObject, _cmd: Sel) -> *mut AnyObject {
        null_mut()
    }
    unsafe fn string(s: &CStr) -> *mut AnyObject {
        match AnyClass::get(c"NSString") {
            Some(class) => msg_send![class, stringWithUTF8String: s.as_ptr()],
            None => null_mut(),
        }
    }

    // Set up on the main thread, where the WebView is handed over; it lives
    // as long as the app, to measure against and to tell. Told directly, not
    // through Tauri's `eval`, which waits on the main thread the keyboard is
    // announced on.
    let _ = window.with_webview(|webview| unsafe {
        let wk = webview.inner() as *mut AnyObject;
        if wk.is_null() {
            return;
        }
        if let Some(content) = AnyClass::get(c"WKContentView") {
            let imp: Imp = std::mem::transmute(
                no_bar as unsafe extern "C-unwind" fn(*mut AnyObject, Sel) -> *mut AnyObject,
            );
            objc2::ffi::class_replaceMethod(
                content as *const AnyClass as *mut AnyClass,
                sel!(inputAccessoryView),
                imp,
                c"@@:".as_ptr(),
            );
        }

        let (Some(center), Some(queue)) = (AnyClass::get(c"NSNotificationCenter"), AnyClass::get(c"NSOperationQueue"))
        else {
            return;
        };
        let center: *mut AnyObject = msg_send![center, defaultCenter];
        let queue: *mut AnyObject = msg_send![queue, mainQueue];
        let end_key: *mut AnyObject = msg_send![string(c"UIKeyboardFrameEndUserInfoKey"), retain];
        let duration_key: *mut AnyObject = msg_send![string(c"UIKeyboardAnimationDurationUserInfoKey"), retain];
        let changed = RcBlock::new(move |note: NonNull<AnyObject>| {
            let info: *mut AnyObject = msg_send![note.as_ref(), userInfo];
            if info.is_null() {
                return;
            }
            let end: *mut AnyObject = msg_send![info, objectForKey: end_key];
            if end.is_null() {
                return;
            }
            let duration: *mut AnyObject = msg_send![info, objectForKey: duration_key];
            let frame: Rect = msg_send![end, CGRectValue];
            let seconds: f64 = if duration.is_null() { 0.25 } else { msg_send![duration, doubleValue] };
            // Where its top edge will be, in the page's own pixels: what is
            // above it is what the page has.
            let local: Rect = msg_send![wk, convertRect: frame, fromView: null_mut::<AnyObject>()];
            let Ok(script) = CString::new(format!(
                "window.dispatchEvent(new CustomEvent('native-keyboard',{{detail:{{top:{},duration:{}}}}}))",
                local.0 .1.round(),
                (seconds * 1000.0).round()
            )) else {
                return;
            };
            let _: () = msg_send![
                wk,
                evaluateJavaScript: string(&script),
                completionHandler: null_mut::<AnyObject>()
            ];
        });
        let token: *mut AnyObject = msg_send![
            center,
            addObserverForName: string(c"UIKeyboardWillChangeFrameNotification"),
            object: null_mut::<AnyObject>(),
            queue: queue,
            usingBlock: &*changed
        ];
        // Watched for as long as the app runs.
        let _: *mut AnyObject = msg_send![token, retain];
    });
}

/// Leaving for the background, the app asks iOS for the time it gives to
/// finish what is under way — about half a minute — and spends it keeping the
/// connections up, so locking the phone for a moment or glancing at another
/// app comes back to the same streams, nothing redialed. Past that iOS
/// suspends the app and the connections lapse; the page finds out on its way
/// back (`alive`). The time is handed back on return, or when iOS calls it in.
#[cfg(target_os = "ios")]
fn background_grace() {
    use block2::RcBlock;
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject};
    use std::ptr::{NonNull, null_mut};
    use std::sync::atomic::AtomicUsize;

    /// The task iOS is giving time to; `UIBackgroundTaskInvalid` (0) when none.
    static TASK: AtomicUsize = AtomicUsize::new(0);

    fn application() -> *mut AnyObject {
        match AnyClass::get(c"UIApplication") {
            Some(class) => unsafe { msg_send![class, sharedApplication] },
            None => null_mut(),
        }
    }
    /// Hands the time back. Only on the main queue, where every block here runs.
    fn end() {
        let task = TASK.swap(0, Ordering::Relaxed);
        let app = application();
        if task != 0 && !app.is_null() {
            let _: () = unsafe { msg_send![app, endBackgroundTask: task] };
        }
    }
    unsafe fn string(s: &std::ffi::CStr) -> *mut AnyObject {
        match AnyClass::get(c"NSString") {
            Some(class) => msg_send![class, stringWithUTF8String: s.as_ptr()],
            None => null_mut(),
        }
    }

    unsafe {
        let (Some(center), Some(queue)) = (
            AnyClass::get(c"NSNotificationCenter"),
            AnyClass::get(c"NSOperationQueue"),
        ) else {
            return;
        };
        let center: *mut AnyObject = msg_send![center, defaultCenter];
        let queue: *mut AnyObject = msg_send![queue, mainQueue];
        // Called in when the time is up: handed back at once, or iOS ends the
        // app rather than suspending it.
        let expired = RcBlock::new(end);
        let left = RcBlock::new(move |_: NonNull<AnyObject>| {
            end();
            let app = application();
            if app.is_null() {
                return;
            }
            let task: usize = msg_send![
                app,
                beginBackgroundTaskWithName: string(c"tty7 connections"),
                expirationHandler: &*expired
            ];
            TASK.store(task, Ordering::Relaxed);
        });
        let back = RcBlock::new(|_: NonNull<AnyObject>| end());
        for (name, block) in [
            (c"UIApplicationDidEnterBackgroundNotification", &left),
            (c"UIApplicationWillEnterForegroundNotification", &back),
        ] {
            let token: *mut AnyObject = msg_send![
                center,
                addObserverForName: string(name),
                object: null_mut::<AnyObject>(),
                queue: queue,
                usingBlock: &**block
            ];
            // Watched for as long as the app runs.
            let _: *mut AnyObject = msg_send![token, retain];
        }
    }
}

/// The system bars and display cutout the page is drawn under, in CSS pixels.
/// Android runs the WebView edge to edge, yet WebViews before 140 report
/// `env(safe-area-inset-*)` as 0, so the page asks here. Zero elsewhere: iOS's
/// WebView reports its own.
#[derive(Serialize, Default)]
struct Insets {
    top: f64,
    right: f64,
    bottom: f64,
    left: f64,
}

#[tauri::command]
async fn insets(window: tauri::WebviewWindow) -> Insets {
    #[cfg(target_os = "android")]
    {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = window.with_webview(move |webview| {
            webview.jni_handle().exec(move |env, activity, _| {
                let insets = android::insets(env, activity).unwrap_or_else(|_| {
                    let _ = env.exception_clear();
                    Insets::default()
                });
                let _ = tx.send(insets);
            })
        });
        rx.await.unwrap_or_default()
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = window;
        Insets::default()
    }
}

/// Back from the first screen: the app goes to the background, as Android's
/// own apps do, rather than being closed.
#[tauri::command]
fn to_background(window: tauri::WebviewWindow) {
    #[cfg(target_os = "android")]
    let _ = window.with_webview(|webview| {
        webview.jni_handle().exec(|env, activity, _| {
            if env
                .call_method(activity, "moveTaskToBack", "(Z)Z", &[true.into()])
                .is_err()
            {
                let _ = env.exception_clear();
            }
        })
    });
    #[cfg(not(target_os = "android"))]
    let _ = window;
}

/// Keeps the connection up while the app is in the background, for as long
/// as `host` is set: the machine it is connected to, or `None` once no screen
/// holds a connection. Android runs a foreground service for it, with its
/// notification, as terminal apps there do. iOS has no such thing for an app
/// like this one; it gets a short grace period instead (`background_grace`).
#[tauri::command]
fn keep_alive(window: tauri::WebviewWindow, host: Option<String>) {
    #[cfg(target_os = "android")]
    let _ = window.with_webview(move |webview| {
        webview.jni_handle().exec(move |env, activity, _| {
            let name = match &host {
                Some(name) => match env.new_string(name) {
                    Ok(name) => jni::objects::JObject::from(name),
                    Err(_) => return,
                },
                None => jni::objects::JObject::null(),
            };
            if env
                .call_method(
                    activity,
                    "keepAlive",
                    "(Ljava/lang/String;)V",
                    &[(&name).into()],
                )
                .is_err()
            {
                let _ = env.exception_clear();
            }
        })
    });
    #[cfg(not(target_os = "android"))]
    let _ = (window, host);
}

#[cfg(target_os = "android")]
mod android {
    use jni::JNIEnv;
    use jni::errors::Result;
    use jni::objects::JObject;

    use super::Insets;

    pub fn insets(env: &mut JNIEnv, activity: &JObject) -> Result<Insets> {
        let window = env
            .call_method(activity, "getWindow", "()Landroid/view/Window;", &[])?
            .l()?;
        let decor = env
            .call_method(&window, "getDecorView", "()Landroid/view/View;", &[])?
            .l()?;
        let insets = env
            .call_method(
                &decor,
                "getRootWindowInsets",
                "()Landroid/view/WindowInsets;",
                &[],
            )?
            .l()?;
        // Not attached yet: nothing to avoid.
        if insets.is_null() {
            return Ok(Insets::default());
        }
        let sdk = env
            .get_static_field("android/os/Build$VERSION", "SDK_INT", "I")?
            .i()?;
        let [top, right, bottom, left] = if sdk >= 30 {
            let types = "android/view/WindowInsets$Type";
            let bars = env
                .call_static_method(types, "systemBars", "()I", &[])?
                .i()?;
            let cutout = env
                .call_static_method(types, "displayCutout", "()I", &[])?
                .i()?;
            let edges = env
                .call_method(
                    &insets,
                    "getInsets",
                    "(I)Landroid/graphics/Insets;",
                    &[(bars | cutout).into()],
                )?
                .l()?;
            let mut side = |name| env.get_field(&edges, name, "I").and_then(|v| v.i());
            [side("top")?, side("right")?, side("bottom")?, side("left")?]
        } else {
            let mut side = |name| {
                env.call_method(&insets, name, "()I", &[])
                    .and_then(|v| v.i())
            };
            [
                side("getSystemWindowInsetTop")?,
                side("getSystemWindowInsetRight")?,
                side("getSystemWindowInsetBottom")?,
                side("getSystemWindowInsetLeft")?,
            ]
        };
        let resources = env
            .call_method(
                activity,
                "getResources",
                "()Landroid/content/res/Resources;",
                &[],
            )?
            .l()?;
        let metrics = env
            .call_method(
                &resources,
                "getDisplayMetrics",
                "()Landroid/util/DisplayMetrics;",
                &[],
            )?
            .l()?;
        let density = f64::from(env.get_field(&metrics, "density", "F")?.f()?).max(1.0);
        let css = |px: i32| f64::from(px) / density;
        Ok(Insets {
            top: css(top),
            right: css(right),
            bottom: css(bottom),
            left: css(left),
        })
    }
}
