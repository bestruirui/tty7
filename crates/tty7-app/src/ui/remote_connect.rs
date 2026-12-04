use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::App;

use crate::core::config::Config;
use crate::core::remote::route::RouteAction;
use crate::core::remote::{
    InstallConfirm, InstallDecision, InstallPhase, InstallProgress, InstallRequest,
};
use crate::core::server::Host as RemoteHost;
use crate::core::server::HostId;
use crate::core::session::{RemoteRef, RemoteTarget, WorkspaceId};
use crate::core::ssh::{AuthPromptKind, AuthResponse, SshSpec};
use crate::ui::i18n::{L10nKey, t, t_fmt};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostChoice {
    pub target: RemoteTarget,
    pub label: String,
    pub detail: String,
}

pub fn available_hosts(cx: &App) -> Vec<HostChoice> {
    cx.global::<Config>()
        .ssh_profiles
        .iter()
        .map(|profile| HostChoice {
            detail: endpoint_label(&profile.user, &profile.host, profile.port),
            label: profile_label(profile),
            target: RemoteTarget::Profile { id: profile.id },
        })
        .collect()
}

/// A label for a bare target when no route snapshot is at hand (a pane's
/// `PaneWorkspace` carries only the target): the live listing while it
/// exists, the target's own spelling when that is human-readable, and the
/// deleted-profile placeholder for the bare-UUID case (#485).
pub fn target_label(cx: &App, target: &RemoteTarget) -> String {
    label_from_hosts(&available_hosts(cx), target)
}

/// `target_label`'s rule applied to a listing the caller already has. The
/// switcher builds `available_hosts` once per frame and names several targets
/// from it. One rule, two entry points — so a name shown next to a pane and the
/// same name shown in the switcher cannot drift apart (#485).
pub fn label_from_hosts(hosts: &[HostChoice], target: &RemoteTarget) -> String {
    if let Some(choice) = hosts.iter().find(|h| h.target == *target) {
        return choice.label.clone();
    }
    match target {
        RemoteTarget::Profile { .. } => t(L10nKey::RemoteProfileGone).to_string(),
        other => other.to_string(),
    }
}

/// Whether the saved profile still exists; direct targets carry their endpoint.
pub fn route_resolvable(cx: &App, target: &RemoteTarget) -> bool {
    target.resolvable(&cx.global::<Config>().ssh_profiles)
}

/// The name a route entry answers to: the live listing while the route still
/// exists, then the remembered snapshot, and — for a profile entry saved
/// before snapshots existed — a placeholder, but never the bare profile UUID
/// (#485).
pub fn route_label(cx: &App, host: &RemoteRef) -> String {
    match live_label(cx, &host.target) {
        Some(label) => label,
        None => host.route_label(t(L10nKey::RemoteProfileGone)),
    }
}

/// A managed profile's current name; other targets carry their own labels.
fn live_label(cx: &App, target: &RemoteTarget) -> Option<String> {
    match target {
        RemoteTarget::Profile { id } => cx
            .global::<Config>()
            .ssh_profiles
            .iter()
            .find(|p| p.id == *id)
            .map(profile_label),
        RemoteTarget::Direct { .. } => None,
    }
}

/// What a profile calls itself in a host listing: its name, or the address
/// when it was saved without one.
fn profile_label(profile: &crate::core::ssh::profile::SshProfile) -> String {
    if profile.name.trim().is_empty() {
        profile.host.clone()
    } else {
        profile.name.clone()
    }
}

pub fn filter_hosts(hosts: &[HostChoice], query: &str) -> Vec<HostChoice> {
    let query = query.trim();
    if query.is_empty() {
        return hosts.to_vec();
    }
    let mut scored: Vec<(i32, &HostChoice)> = hosts
        .iter()
        .filter_map(|host| host_score(query, host).map(|score| (score, host)))
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    scored.into_iter().map(|(_, host)| host.clone()).collect()
}

fn host_score(query: &str, host: &HostChoice) -> Option<i32> {
    let label = crate::ui::fuzzy_score(query, &host.label);
    let detail = crate::ui::fuzzy_score(query, &host.detail).map(|score| score - 3);
    label.into_iter().chain(detail).max()
}

fn endpoint_label(user: &str, host: &str, port: u16) -> String {
    let base = if user.is_empty() {
        host.to_string()
    } else {
        format!("{user}@{host}")
    };
    if port == 22 {
        base
    } else {
        format!("{base}:{port}")
    }
}

pub fn spec_for(target: &RemoteTarget, cx: &App) -> Result<SshSpec, String> {
    spec_from(target, cx, &crate::core::keychain::OsCredentialStore)
}

/// [`spec_for`] with no secrets in it, built without asking the keychain for
/// any: for callers that only describe the route, which run on the UI thread
/// and would strip the password again the moment they had it.
pub fn public_spec_for(target: &RemoteTarget, cx: &App) -> Result<SshSpec, String> {
    spec_from(target, cx, &crate::core::keychain::NoCredentials)
}

fn spec_from(
    target: &RemoteTarget,
    cx: &App,
    store: &dyn crate::core::keychain::CredentialStore,
) -> Result<SshSpec, String> {
    let cfg = cx.global::<Config>();
    match target {
        RemoteTarget::Profile { id } => {
            let profile = cfg
                .ssh_profiles
                .iter()
                .find(|p| p.id == *id)
                .ok_or_else(|| t(L10nKey::RemoteProfileMissing).to_string())?;
            Ok(crate::ui::ssh_connect::build_ssh_spec(
                profile,
                &cfg.ssh_profiles,
                store,
                cfg.verify_host_keys,
            ))
        }
        RemoteTarget::Direct { user, host, port } => {
            let mut profile = crate::core::ssh::profile::SshProfile::new(host.clone());
            profile.host = host.clone();
            profile.user = user.clone();
            profile.port = *port;
            Ok(crate::ui::ssh_connect::build_ssh_spec(
                &profile,
                &[],
                store,
                cfg.verify_host_keys,
            ))
        }
    }
}

pub fn connection_spec(target: &RemoteTarget, cx: &App) -> Result<SshSpec, String> {
    let spec = spec_for(target, cx)?;
    note_origin(&spec, target);
    Ok(spec)
}

pub struct Connected {
    pub host: Arc<RemoteHost>,
    pub rows: Vec<RemoteWorkspaceRow>,
}

pub async fn connect(
    target: &RemoteTarget,
    spec: SshSpec,
    manual_proxy: Option<&str>,
) -> Result<Connected, String> {
    let host = crate::core::remote::route::connect(
        target.host_id(),
        &spec,
        RouteAction::Forward,
        manual_proxy,
    )
    .await
    .map_err(|error| error.to_string())?;
    let rows = list_workspaces(&host);
    let mut rpc = host.client.rpc.clone();
    crate::core::server::runtime().spawn(async move {
        if let Err(error) = rpc
            .refresh_hooks(tty7_client::v1::RefreshHooksRequest {})
            .await
        {
            log::debug!("hook refresh failed: {error}");
        }
    });
    Ok(Connected { host, rows })
}

pub fn list_workspaces(host: &Arc<RemoteHost>) -> Vec<RemoteWorkspaceRow> {
    rows_from_machine(&host.state.read().unwrap())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteWorkspaceRow {
    pub id: WorkspaceId,
    pub name: String,
}

pub fn rows_from_machine(machine: &tty7_client::v1::State) -> Vec<RemoteWorkspaceRow> {
    machine
        .workspaces
        .iter()
        .map(|ws| RemoteWorkspaceRow {
            id: ws.id.as_ref().unwrap().parse().unwrap(),
            name: crate::ui::machine_mirror::display_name_of(ws, machine),
        })
        .collect()
}

pub fn install_detail(request: &InstallRequest) -> String {
    t_fmt(
        L10nKey::RemoteInstallDetail,
        &[
            ("machine", &request.host),
            ("path", &request.remote_path),
            (
                "version",
                &format!("{} ({})", request.version, request.asset),
            ),
            ("size", &human_bytes(request.size_bytes)),
            ("from", &request.source_url),
            ("sha256", &request.sha256),
            ("path_label", t(L10nKey::RemoteInstallPathLabel)),
            ("version_label", t(L10nKey::RemoteInstallVersionLabel)),
            ("size_label", t(L10nKey::RemoteInstallSizeLabel)),
            ("from_label", t(L10nKey::RemoteInstallFromLabel)),
            ("sha_label", t(L10nKey::RemoteInstallShaLabel)),
        ],
    )
}

pub fn install_title(request: &InstallRequest) -> String {
    t_fmt(L10nKey::RemoteInstallTitle, &[("machine", &request.host)])
}

pub fn human_bytes(n: u64) -> String {
    const KIB: f64 = 1024.0;
    let n = n as f64;
    if n < KIB {
        return format!("{} {}", n as u64, t(L10nKey::RemoteInstallBytes));
    }
    let units = ["KiB", "MiB", "GiB"];
    let mut value = n / KIB;
    for (i, unit) in units.iter().enumerate() {
        if value < KIB || i == units.len() - 1 {
            return format!("{value:.1} {unit}");
        }
        value /= KIB;
    }
    unreachable!("the loop returns on its last iteration")
}

const CONSENT_TIMEOUT: Duration = Duration::from_secs(180);

pub struct PendingInstall {
    pub request: InstallRequest,
    reply: std::sync::mpsc::SyncSender<InstallDecision>,
}

impl PendingInstall {
    pub fn answer(self, decision: InstallDecision) {
        let _ = self.reply.send(decision);
    }
}

static MAILBOX: Mutex<Vec<PendingInstall>> = Mutex::new(Vec::new());

pub struct GuiInstallConfirm;

impl InstallConfirm for GuiInstallConfirm {
    fn confirm(&self, request: &InstallRequest) -> InstallDecision {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        {
            let Ok(mut mailbox) = MAILBOX.lock() else {
                return InstallDecision::Decline;
            };
            mailbox.push(PendingInstall {
                request: request.clone(),
                reply: tx,
            });
        }
        rx.recv_timeout(CONSENT_TIMEOUT)
            .unwrap_or(InstallDecision::Decline)
    }
}

static PROGRESS: Mutex<Vec<(HostId, InstallPhase)>> = Mutex::new(Vec::new());

pub struct GuiInstallProgress;

impl InstallProgress for GuiInstallProgress {
    fn report(&self, host: &str, phase: InstallPhase) {
        let id = origin_host(host).unwrap_or_else(|| HostId::from_connection_key(host));
        let Ok(mut slots) = PROGRESS.lock() else {
            return;
        };
        match slots.iter_mut().find(|(known, _)| *known == id) {
            Some(slot) => slot.1 = phase,
            None => slots.push((id, phase)),
        }
    }
}

pub fn install_progress_for(host: HostId) -> Option<InstallPhase> {
    let slots = PROGRESS.lock().ok()?;
    slots
        .iter()
        .find(|(known, _)| *known == host)
        .map(|(_, phase)| *phase)
}

pub fn clear_install_progress(host: HostId) {
    if let Ok(mut slots) = PROGRESS.lock() {
        slots.retain(|(known, _)| *known != host);
    }
}

pub fn register() {
    crate::core::remote::set_install_confirm(Arc::new(GuiInstallConfirm));
    crate::core::remote::set_install_progress(Arc::new(GuiInstallProgress));
    crate::core::remote::route::set_route_auth_responder(Arc::new(GuiRouteAuth));
}

pub fn take_pending_install(host: HostId) -> Option<PendingInstall> {
    let mut mailbox = MAILBOX.lock().ok()?;
    let index = mailbox.iter().position(|pending| {
        origin_host(&pending.request.host)
            .unwrap_or_else(|| HostId::from_connection_key(&pending.request.host))
            == host
    })?;
    Some(mailbox.remove(index))
}

pub struct PendingAuth {
    pub host: HostId,
    pub prompt: AuthPromptKind,
    pub endpoint: crate::ui::ssh_prompt::PromptEndpoint,
    /// The route already carried a stored password into this attempt, so a
    /// password prompt arriving anyway means the server turned it down.
    pub auto_supplied_password: bool,
    reply: std::sync::mpsc::SyncSender<AuthResponse>,
    /// Alive for exactly as long as someone is waiting on `reply`. The asker
    /// holds the only strong count and drops it the moment it stops waiting —
    /// answered or timed out — so this reads whether an answer can still land.
    asker: std::sync::Weak<()>,
}

impl PendingAuth {
    pub fn answer(self, response: AuthResponse) {
        let _ = self.reply.send(response);
    }

    /// The connection attempt that asked this has given up on it.
    ///
    /// Nothing else retires a prompt: it sits in the mailbox, in the parked
    /// queue behind another host's sheet, or on screen, until someone answers
    /// it. An attempt that stopped waiting leaves it there, so a reconnect
    /// loop that kept asking while nobody was at the keyboard left one behind
    /// per attempt. The user came back to a sheet, typed the password into it
    /// — into nothing — and the next one was already queued behind it; the
    /// one live prompt among them connected, and the dead ones went on coming
    /// up one after another however they were closed (#820).
    pub fn is_abandoned(&self) -> bool {
        self.asker.strong_count() == 0
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        host: HostId,
        prompt: AuthPromptKind,
    ) -> (
        PendingAuth,
        std::sync::mpsc::Receiver<AuthResponse>,
        Arc<()>,
    ) {
        let (reply, rx) = std::sync::mpsc::sync_channel(1);
        let asker = Arc::new(());
        let pending = PendingAuth {
            host,
            prompt,
            endpoint: crate::ui::ssh_prompt::PromptEndpoint {
                user: "u".into(),
                host: "test".into(),
                port: 22,
            },
            auto_supplied_password: false,
            reply,
            asker: Arc::downgrade(&asker),
        };
        (pending, rx, asker)
    }
}

static AUTH_MAILBOX: Mutex<Vec<PendingAuth>> = Mutex::new(Vec::new());

struct RouteOrigin {
    key: String,
    host: HostId,
}

static ORIGINS: Mutex<Vec<RouteOrigin>> = Mutex::new(Vec::new());

pub fn note_origin(route: &SshSpec, target: &RemoteTarget) {
    let key = crate::core::ssh::ConnectionKey::from_spec(&route)
        .as_str()
        .to_string();
    let Ok(mut origins) = ORIGINS.lock() else {
        return;
    };
    let host = target.host_id();
    match origins.iter_mut().find(|o| o.key == key) {
        Some(existing) => {
            existing.host = host;
        }
        None => origins.push(RouteOrigin { key, host }),
    }
}

pub fn origin_host(key: &str) -> Option<HostId> {
    let origins = ORIGINS.lock().ok()?;
    origins.iter().find(|o| o.key == key).map(|o| o.host)
}

pub fn disconnect(host: HostId) {
    let key = ORIGINS
        .lock()
        .unwrap()
        .iter()
        .find(|origin| origin.host == host)
        .map(|origin| origin.key.clone());
    if let Some(key) = key
        && let Err(error) = crate::core::remote::route::disconnect(&key)
    {
        log::warn!("could not close SSH forward: {error}");
    }
}

/// How long a routed prompt is waited on. No longer than the daemon's own
/// handshake waits for it: past that, the attempt behind the sheet has already
/// failed, and a password typed into it would go nowhere.
const AUTH_TIMEOUT: Duration = crate::core::ssh::PROMPT_TIMEOUT;

pub struct GuiRouteAuth;

impl crate::core::ssh::AuthResponder for GuiRouteAuth {
    fn respond(&self, machine: &SshSpec, prompt: &AuthPromptKind) -> AuthResponse {
        ask_routed(machine, prompt, AUTH_TIMEOUT)
    }
}

fn ask_routed(machine: &SshSpec, prompt: &AuthPromptKind, timeout: Duration) -> AuthResponse {
    let key = crate::core::ssh::ConnectionKey::from_spec(machine)
        .as_str()
        .to_string();
    let host = origin_host(&key).unwrap_or_else(|| HostId::from_connection_key(&key));
    let endpoint = crate::ui::ssh_prompt::PromptEndpoint {
        user: machine.user.clone(),
        host: machine.host.clone(),
        port: machine.port,
    };
    let auto_supplied_password = machine.password.is_some();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    // Dropped on the way out of this function, whichever way it leaves —
    // that is what marks the prompt abandoned for the pump and the sheet.
    let asker = Arc::new(());
    {
        let Ok(mut mailbox) = AUTH_MAILBOX.lock() else {
            return AuthResponse::Cancelled;
        };
        mailbox.push(PendingAuth {
            host,
            prompt: prompt.clone(),
            endpoint,
            auto_supplied_password,
            reply: tx,
            asker: Arc::downgrade(&asker),
        });
    }
    rx.recv_timeout(timeout).unwrap_or(AuthResponse::Cancelled)
}

pub fn take_pending_auth() -> Option<PendingAuth> {
    AUTH_MAILBOX.lock().ok()?.pop()
}

#[cfg(test)]
pub(crate) static MAILBOX_TURN: Mutex<()> = Mutex::new(());

#[cfg(test)]
pub(crate) fn claim_mailbox() -> std::sync::MutexGuard<'static, ()> {
    MAILBOX_TURN.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn api_mismatch(error: &str) -> Option<(u32, &str)> {
    let start = error.find("server API v")? + "server API v".len();
    let (version, rest) = error[start..].split_once(" (build ")?;
    let (build, _) = rest.split_once(") is incompatible with API v1")?;
    Some((version.parse().ok()?, build))
}

pub fn api_complaint(error: &str, machine: &str) -> Option<String> {
    let (version, build) = api_mismatch(error)?;
    let key = if version < 1 {
        L10nKey::RemoteServerOutdated
    } else {
        L10nKey::RemoteServerTooNew
    };
    Some(t_fmt(key, &[("machine", machine), ("build", build)]))
}

pub async fn restart_server(
    host: HostId,
    spec: SshSpec,
    action: RouteAction,
    label: &str,
    manual_proxy: Option<&str>,
) -> Result<Arc<RemoteHost>, String> {
    crate::core::remote::route::connect(host, &spec, action, manual_proxy)
        .await
        .map_err(|e| {
            t_fmt(
                L10nKey::RemoteServerRestartFailed,
                &[("machine", label), ("error", &e.to_string())],
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// The one rule for "what do we call a target we cannot resolve" (#485),
    /// pinned where both `target_label` and the switcher's group listing read
    /// it from.
    #[test]
    fn an_unresolvable_profile_is_named_never_spelled_as_its_uuid() {
        let id = uuid::Uuid::new_v4();
        let gone = RemoteTarget::Profile { id };

        let label = label_from_hosts(&[], &gone);
        assert!(
            !label.contains(&id.to_string()),
            "a bare profile UUID reached the UI: {label}"
        );
        assert_eq!(label, t(L10nKey::RemoteProfileGone));

        // While the profile is configured, its own name wins.
        let listed = vec![HostChoice {
            target: gone.clone(),
            label: "lager".into(),
            detail: "qhw@222.29.101.16".into(),
        }];
        assert_eq!(label_from_hosts(&listed, &gone), "lager");

        // Targets that spell themselves readably never need the placeholder.
        let alias = RemoteTarget::Direct {
            user: String::new(),
            host: "build-box".into(),
            port: 22,
        };
        assert_eq!(label_from_hosts(&[], &alias), "build-box");
    }

    fn request() -> InstallRequest {
        InstallRequest {
            host: "me@build-box:22".into(),
            version: "0.9.1".into(),
            asset: "tty7-server-linux-x86_64-musl".into(),
            source_url: "https://example.invalid/v0.9.1/tty7-server".into(),
            remote_path: "/home/me/.tty7/bin/tty7-server".into(),
            size_bytes: 9_437_184,
            sha256: "abc123".into(),
        }
    }

    fn refusal(peer: u32) -> String {
        format!("server API v{peer} (build 26.7.7-nightly) is incompatible with API v1")
    }

    #[test]
    fn a_dialect_refusal_is_restated_as_which_side_is_behind() {
        let behind = api_complaint(&refusal(0), "java").expect("a refusal is recognised");
        assert!(
            behind.contains("java") && behind.contains("26.7.7-nightly"),
            "{behind}"
        );
        assert!(
            !behind.contains("control v"),
            "the dialect numbers mean nothing to the reader: {behind}"
        );

        let ahead = api_complaint(&refusal(2), "java").expect("a refusal is recognised");
        assert_ne!(
            ahead, behind,
            "a server newer than this client needs the opposite advice"
        );
    }

    #[test]
    fn every_other_failure_is_shown_as_it_came() {
        assert_eq!(
            api_complaint("Connection refused (os error 61)", "java"),
            None
        );
    }

    #[test]
    fn the_install_prompt_states_every_field_of_the_request() {
        crate::ui::i18n::set_locale("en");
        let request = request();
        let detail = install_detail(&request);
        for needle in [
            request.remote_path.as_str(),
            request.version.as_str(),
            request.asset.as_str(),
            request.source_url.as_str(),
            request.sha256.as_str(),
        ] {
            assert!(
                detail.contains(needle),
                "{needle:?} missing from:\n{detail}"
            );
        }
        assert!(detail.contains("9.0 MiB"), "{detail}");
        assert_eq!(
            install_title(&request),
            t_fmt(
                L10nKey::RemoteInstallTitle,
                &[("machine", "me@build-box:22")]
            )
        );
    }

    #[test]
    fn human_bytes_reads_in_binary_units() {
        crate::ui::i18n::set_locale("en");
        assert_eq!(
            human_bytes(512),
            format!("512 {}", t(L10nKey::RemoteInstallBytes))
        );
        assert_eq!(human_bytes(1024), "1.0 KiB");
        assert_eq!(human_bytes(1_572_864), "1.5 MiB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }

    #[test]
    fn an_unanswered_install_request_declines() {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let pending = PendingInstall {
            request: request(),
            reply: tx,
        };
        drop(pending);
        assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
    }

    #[test]
    fn answering_an_install_request_delivers_the_decision() {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        PendingInstall {
            request: request(),
            reply: tx,
        }
        .answer(InstallDecision::Approve);
        assert_eq!(rx.recv().unwrap(), InstallDecision::Approve);
    }

    #[test]
    fn the_gui_handler_parks_the_request_for_the_ui_to_answer() {
        let _turn = claim_mailbox();
        let host = origin_host(&request().host)
            .unwrap_or_else(|| HostId::from_connection_key(&request().host));
        while take_pending_install(host).is_some() {}
        let handle = std::thread::spawn(|| GuiInstallConfirm.confirm(&request()));
        let pending = loop {
            if let Some(p) = take_pending_install(host) {
                break p;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(pending.request.host, "me@build-box:22");
        assert!(take_pending_install(host).is_none(), "handed out twice");
        pending.answer(InstallDecision::Approve);
        assert_eq!(handle.join().unwrap(), InstallDecision::Approve);
    }

    fn native_spec(user: &str, host: &str, port: u16) -> SshSpec {
        let mut profile = crate::core::ssh::profile::SshProfile::new(host.to_string());
        profile.host = host.to_string();
        profile.user = user.to_string();
        profile.port = port;
        crate::ui::ssh_connect::build_ssh_spec(
            &profile,
            &[],
            &crate::core::keychain::InMemoryCredentialStore::new(),
            false,
        )
    }

    /// `SshProfile::new` takes a *name*, and the address lives in a separate
    /// `host` field; every production caller assigns both. `native_spec` used
    /// to assign only the name, so the spec it handed back addressed nobody
    /// and `ConnectionKey::from_spec` spelled it `me@:22` — one key for every
    /// machine in this module that talks to port 22.
    ///
    /// `ORIGINS` is keyed by exactly that string, so the two tests below that
    /// note an origin and read it back were writing to and reading from the
    /// same slot. Whichever noted last won, and the other was handed the wrong
    /// machine: 17 failures in 20 runs of this module alone, 6 in 20 of the
    /// whole binary, and none when either test ran by itself.
    #[test]
    fn two_machines_do_not_share_one_route_origin_key() {
        let build = native_spec("me", "build-box", 22);
        let twin = native_spec("me", "twin-box", 22);

        assert_eq!(
            crate::core::ssh::ConnectionKey::from_spec(&build).as_str(),
            "me@build-box:22",
            "a route origin key names the machine it dials"
        );
        assert_ne!(
            crate::core::ssh::ConnectionKey::from_spec(&build).as_str(),
            crate::core::ssh::ConnectionKey::from_spec(&twin).as_str(),
            "two machines sharing one key make `note_origin` overwrite the other's"
        );
    }

    #[test]
    fn a_routed_auth_prompt_carries_the_machine_that_raised_it() {
        let _turn = claim_mailbox();
        while take_pending_auth().is_some() {}
        let target = RemoteTarget::direct("me", "build-box", 22);
        let route = native_spec("me", "build-box", 22);
        note_origin(&route, &target);
        let origin_key = crate::core::ssh::ConnectionKey::from_spec(&route)
            .as_str()
            .to_string();

        let handle = std::thread::spawn(move || {
            use crate::core::ssh::AuthResponder as _;
            GuiRouteAuth.respond(
                &route,
                &AuthPromptKind::Password {
                    user: "me".into(),
                    host: "build-box".into(),
                },
            )
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let pending = loop {
            if let Some(p) = take_pending_auth() {
                break p;
            }
            assert!(
                Instant::now() < deadline,
                "no routed prompt arrived within 10s. `respond` pushes one \
                 unconditionally, so an empty mailbox means something else \
                 drained it first — `pump_auth_sheets` takes all of it, and it \
                 runs from any gpui test here that drives a tick. Responder \
                 thread finished: {}",
                handle.is_finished(),
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(
            pending.host,
            target.host_id(),
            "the prompt names the machine noted under {:?}",
            origin_key
        );
        pending.answer(AuthResponse::Secret("hunter2".into()));
        assert_eq!(
            handle.join().unwrap(),
            AuthResponse::Secret("hunter2".into())
        );
    }

    /// #820. A routed prompt outlives the attempt that asked it unless
    /// something says the attempt is gone. Once the asker has stopped waiting
    /// the prompt has to read as abandoned, or the pump keeps it and raises a
    /// sheet whose password goes nowhere.
    #[test]
    fn a_routed_prompt_reads_abandoned_once_its_asker_gives_up() {
        let _turn = claim_mailbox();
        while take_pending_auth().is_some() {}
        let target = RemoteTarget::direct("me", "gone-box", 22);
        let route = native_spec("me", "gone-box", 22);
        note_origin(&route, &target);

        let handle = std::thread::spawn(move || {
            ask_routed(
                &route,
                &AuthPromptKind::Password {
                    user: "me".into(),
                    host: "gone-box".into(),
                },
                Duration::from_millis(50),
            )
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let pending = loop {
            if let Some(p) = take_pending_auth() {
                break p;
            }
            assert!(Instant::now() < deadline, "no routed prompt arrived");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(
            handle.join().unwrap(),
            AuthResponse::Cancelled,
            "nobody answered in time"
        );
        assert!(
            pending.is_abandoned(),
            "the asker has given up, so the prompt must say so"
        );
    }

    /// The other side: a prompt somebody is still waiting on is not
    /// abandoned, and stops being live only when its asker goes.
    #[test]
    fn a_routed_prompt_is_live_while_its_asker_waits() {
        let (pending, _rx, asker) = PendingAuth::for_test(
            HostId(0x820),
            AuthPromptKind::Password {
                user: "me".into(),
                host: "live-box".into(),
            },
        );
        assert!(!pending.is_abandoned());
        drop(asker);
        assert!(pending.is_abandoned());
    }

    #[test]
    fn a_pane_and_its_workspace_resolve_to_the_same_machine() {
        let target = RemoteTarget::direct("me", "twin-box", 22);
        let spec = native_spec("me", "twin-box", 22);
        note_origin(&spec, &target);
        assert_eq!(
            origin_host(crate::core::ssh::ConnectionKey::from_spec(&spec).as_str()),
            Some(target.host_id())
        );
    }

    #[test]
    fn endpoint_labels_hide_the_default_port() {
        assert_eq!(endpoint_label("me", "box.local", 22), "me@box.local");
        assert_eq!(endpoint_label("me", "box.local", 2222), "me@box.local:2222");
        assert_eq!(endpoint_label("", "box.local", 22), "box.local");
    }

    fn host(label: &str, detail: &str) -> HostChoice {
        HostChoice {
            target: RemoteTarget::Direct {
                user: String::new(),
                host: label.to_string(),
                port: 22,
            },
            label: label.to_string(),
            detail: detail.to_string(),
        }
    }

    #[test]
    fn an_empty_query_keeps_every_machine_in_order() {
        let hosts = vec![
            host("gate2jup", "root@18.143.92.244"),
            host("aws-xy", "root@52.199.113.213"),
        ];
        let all = filter_hosts(&hosts, "   ");
        assert_eq!(all, hosts);
    }

    #[test]
    fn a_query_matches_the_name_or_the_endpoint() {
        let hosts = vec![
            host("gate2jup", "root@18.143.92.244"),
            host("aws-xy", "root@52.199.113.213"),
            host("orb", "default@127.0.0.1:32222"),
        ];

        let by_name = filter_hosts(&hosts, "jup");
        assert_eq!(by_name.len(), 1);
        assert_eq!(by_name[0].label, "gate2jup");

        let by_address = filter_hosts(&hosts, "52.199");
        assert_eq!(by_address.len(), 1);
        assert_eq!(by_address[0].label, "aws-xy");

        let mixed = filter_hosts(&hosts, "or");
        assert_eq!(mixed[0].label, "orb", "a name match beats an endpoint one");
    }

    #[test]
    fn a_query_nothing_matches_returns_nothing() {
        let hosts = vec![host("gate2jup", "root@18.143.92.244")];
        assert!(filter_hosts(&hosts, "zzz").is_empty());
    }
}
