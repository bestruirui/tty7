use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::core::server::HostId;
use gpui::component::WindowExt as _;
use gpui::{Context, PromptLevel, Window};

use crate::core::remote::InstallDecision;
use crate::core::session::{RemoteRef, RemoteTarget, WorkspaceId, WorkspaceStore};
use crate::ui::app::Tty7App;
use crate::ui::i18n::{L10nKey, t, t_fmt};
use crate::ui::remote_connect::{self, HostChoice, RemoteWorkspaceRow};

pub enum ConnectFlow {
    Connecting { choice: HostChoice },
    Failed { choice: HostChoice, error: String },
}

impl ConnectFlow {
    pub fn choice(&self) -> &HostChoice {
        match self {
            ConnectFlow::Connecting { choice } | ConnectFlow::Failed { choice, .. } => choice,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteStatus {
    Connecting,
    Attached,
    Failed(String),
    /// The machine answered, and answered as tty7 — with a server the other
    /// side of a control-dialect bump. Carries the refusal verbatim so it can
    /// be restated for a reader. Parked like `RouteLost`, because a retry is
    /// just as hopeless: nothing about either build changes between attempts.
    /// Unlike `RouteLost` there is something to do about it, so this one keeps
    /// a button — the one that updates the server over there.
    ServerMismatch(String),
    /// The profile was deleted, so no reconnect can succeed. Parked: no
    /// retry button, just the truth plus the way back.
    RouteLost,
}

impl RemoteStatus {
    pub fn strip_message(&self, machine: &str) -> Option<String> {
        match self {
            RemoteStatus::Attached => None,
            RemoteStatus::Connecting => Some(t_fmt(
                L10nKey::RemoteStripConnecting,
                &[("machine", machine)],
            )),
            RemoteStatus::Failed(e) => Some(t_fmt(
                L10nKey::RemoteStripFailed,
                &[("machine", machine), ("error", e)],
            )),
            // The protocol layer's wording reads like the far end is not tty7
            // at all, and it is 20 words of dialect numbers. Say which side is
            // behind instead. Nothing becomes `ServerMismatch` unless the
            // refusal parsed — `is_dialect_refusal` is that same parse — so the
            // fallback is unreachable; it costs nothing and beats an empty
            // strip if that ever stops being true.
            RemoteStatus::ServerMismatch(e) => Some(
                remote_connect::api_complaint(e, machine).unwrap_or_else(|| {
                    t_fmt(
                        L10nKey::RemoteStripFailed,
                        &[("machine", machine), ("error", e)],
                    )
                }),
            ),
            RemoteStatus::RouteLost => Some(t_fmt(
                L10nKey::RemoteStripRouteLost,
                &[("machine", machine)],
            )),
        }
    }

    pub fn input_notice(&self) -> Option<&'static str> {
        match self {
            RemoteStatus::Attached => None,
            _ => Some(t(L10nKey::RemoteNoticeDisconnected)),
        }
    }

    pub fn action_label(&self) -> Option<&'static str> {
        match self {
            RemoteStatus::Attached | RemoteStatus::Connecting => None,
            RemoteStatus::Failed(_) => Some(t(L10nKey::RemoteActionRetry)),
            // Not "retry" — retrying is what the strip used to offer here, and
            // it can only fail the same way. The only move that changes the
            // answer is installing the server this build speaks to.
            RemoteStatus::ServerMismatch(e) => Some(t(mismatch_action_key(e))),
            // A retry on a dead route fails deterministically; the switcher
            // row carries the honest actions (forget the entry, or dismiss).
            RemoteStatus::RouteLost => None,
        }
    }
}

/// Which way the one button points.
///
/// Both directions do the same thing — put *this* build's server on that
/// machine — and that is an update only while the machine is behind. On one
/// that is ahead it is a downgrade, and the copy beside the button says so:
/// updating tty7 here is the first suggestion, replacing the server there the
/// second. The button is the second one, so it should not wear the first one's
/// word.
pub(crate) fn mismatch_action_key(refusal: &str) -> L10nKey {
    match remote_connect::api_mismatch(refusal) {
        Some((version, _)) if version > 1 => L10nKey::RemoteMismatchDowngradeServer,
        _ => L10nKey::RemoteMismatchReplaceServer,
    }
}

/// One line for an install in flight — bytes moved, or the wait for the far end
/// to come back up. Shared by the switcher's progress bar and the strip's, so a
/// user watching both is not told two different things.
pub(crate) fn install_phase_caption(phase: crate::core::remote::InstallPhase) -> String {
    use crate::core::remote::InstallPhase;
    use crate::ui::remote_connect::human_bytes;
    match phase {
        InstallPhase::Restarting => t(L10nKey::SwitcherStartingServer).to_string(),
        InstallPhase::Downloading { done, total } => match total {
            Some(total) => t_fmt(
                L10nKey::SwitcherDownloadingServerWithTotal,
                &[("done", &human_bytes(done)), ("total", &human_bytes(total))],
            ),
            None => t_fmt(
                L10nKey::SwitcherDownloadingServerNoTotal,
                &[("done", &human_bytes(done))],
            ),
        },
        InstallPhase::Uploading { done, total } => t_fmt(
            L10nKey::SwitcherCopyingServer,
            &[("done", &human_bytes(done)), ("total", &human_bytes(total))],
        ),
    }
}

/// How tall the filled bar is, wherever it is drawn.
const PROGRESS_H: f32 = 3.0;

/// The thin filled bar under an install's caption. `Restarting` has no
/// fraction to show — the far end is either back or it is not — so it draws
/// empty, which is what the switcher has always done and is still better than
/// the bar vanishing for the last leg.
///
/// The switcher draws this one too. It used to build its own copy of exactly
/// this shape, which is one copy too many for a bar whose whole point is that
/// both places say the same thing.
pub(crate) fn install_progress_bar(
    phase: crate::core::remote::InstallPhase,
    cx: &gpui::App,
) -> impl gpui::IntoElement + use<> {
    use gpui::component::ActiveTheme as _;
    use gpui::{InteractiveElement as _, ParentElement as _, Styled as _};
    let theme = cx.theme();
    gpui::div()
        .debug_selector(|| "remote-install-bar".into())
        .w_full()
        .h(gpui::px(PROGRESS_H))
        // The fill is a percentage of this track, and the track is rounded.
        // Clipping to it means no fraction and no rounding can put a pixel of
        // warning colour outside the groove it belongs in.
        .overflow_hidden()
        .rounded_full()
        .bg(theme.border)
        .child(
            gpui::div()
                .h_full()
                .w(gpui::relative(phase.fraction().unwrap_or(0.0)))
                .rounded_full()
                .bg(theme.warning),
        )
}

/// How wide a remote status card is when the window can spare the room.
const STATUS_CARD_W: f32 = 560.0;

/// How much of a narrow window a status card may take.
const STATUS_CARD_MAX: f32 = 0.92;

/// The frame both remote status strips share: home draws one under the logo, a
/// window with tabs floats one over its panes. Same machine, same sentence, and
/// — since a startup failure now carries the far end's own words — the same
/// need to survive a message that is a paragraph rather than a phrase.
///
/// A definite width is the whole of it. Sized by its content instead, the card
/// grew with the message: at 1440px, one startup failure laid it out 1978px
/// wide, so the far half of the sentence and the retry button were off the
/// screen. It also gives the progress bar's `w_full` something bounded to be a
/// percentage of, which is what #774's first screenshot doubts — though a bar
/// escaping its card never did reproduce here, before the change or after.
pub(crate) fn status_card(cx: &gpui::App) -> gpui::Div {
    use gpui::component::ActiveTheme as _;
    use gpui::{InteractiveElement as _, Styled as _};
    let theme = cx.theme();
    gpui::component::v_flex()
        .debug_selector(|| "remote-status-card".into())
        .w(gpui::px(STATUS_CARD_W))
        .max_w(gpui::relative(STATUS_CARD_MAX))
        .min_w_0()
        .gap(gpui::px(6.))
        .px(gpui::px(12.))
        .py(gpui::px(6.))
        .rounded(gpui::px(10.))
        .bg(theme.popover)
        .border_1()
        .border_color(theme.border)
        .text_xs()
        .text_color(theme.muted_foreground)
}

/// The row inside a status card: icon, message, and the one button. It wraps,
/// so a long message pushes the button to a second line instead of off the
/// window.
pub(crate) fn status_row() -> gpui::Div {
    use gpui::Styled as _;
    gpui::component::h_flex()
        .w_full()
        .min_w_0()
        .flex_wrap()
        .items_center()
        .gap_2()
}

/// The message half of that row. `flex_1` with `min_w_0` is what lets it be
/// narrower than its longest word, which is what makes wrapping possible at
/// all.
pub(crate) fn status_message(message: String) -> gpui::Div {
    use gpui::{InteractiveElement as _, ParentElement as _, Styled as _};
    gpui::div()
        .debug_selector(|| "remote-status-message".into())
        .flex_1()
        .min_w_0()
        .whitespace_normal()
        .child(message)
}

/// What the remote strip's button is for, once the status has been read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StripAction {
    /// Connect, reconnect, retry, take back — every move that amounts to
    /// "try the link again now".
    Retry,
    UpdateServer {
        target: RemoteTarget,
        label: String,
        /// The word for it, carried rather than recomputed: the confirmation
        /// this ends in must offer the same one the button did.
        action: L10nKey,
    },
}

#[derive(Default)]
pub struct AuthSheetQueue {
    holder: Option<HostId>,
    waiting: std::collections::VecDeque<HostId>,
}

impl AuthSheetQueue {
    pub fn request(&mut self, who: HostId) -> bool {
        match self.holder {
            Some(current) if current == who => true,
            Some(_) => {
                if !self.waiting.contains(&who) {
                    self.waiting.push_back(who);
                }
                false
            }
            None => {
                self.holder = Some(who);
                self.waiting.retain(|w| *w != who);
                true
            }
        }
    }

    pub fn release(&mut self, who: HostId) -> Option<HostId> {
        if self.holder != Some(who) {
            self.waiting.retain(|w| *w != who);
            return None;
        }
        self.holder = self.waiting.pop_front();
        self.holder
    }
}

impl Tty7App {
    pub(crate) fn spawn_host(&self, cx: &gpui::App) -> HostId {
        WorkspaceStore::host_of(cx, self.workspace)
    }

    pub(crate) fn can_spawn_locally(&self, cx: &gpui::App) -> bool {
        self.spawn_host(cx).is_local()
    }

    pub(crate) fn guard_local_spawn(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.can_spawn_locally(cx) {
            return true;
        }
        match self.window_workspace(cx) {
            Some(ws) if ws.ssh_spec().is_ok() => true,
            _ => {
                let machine = self.remote_machine_label(cx);
                window.push_notification(
                    t_fmt(L10nKey::RemoteNoConnectionDetails, &[("machine", &machine)]),
                    cx,
                );
                false
            }
        }
    }

    pub(crate) fn window_workspace(
        &self,
        cx: &gpui::App,
    ) -> Option<crate::terminal::PaneWorkspace> {
        pane_workspace_for(cx, self.workspace)
    }

    pub(crate) fn remote_machine_label(&self, cx: &gpui::App) -> String {
        match WorkspaceStore::remote_ref(cx, self.workspace) {
            Some(host) => remote_connect::route_label(cx, &host),
            None => t(L10nKey::RemoteThisComputer).to_string(),
        }
    }

    pub(crate) fn default_shell(&self) -> Option<&tty7_client::v1::ShellInfo> {
        self.shells.iter().find(|shell| shell.is_default)
    }

    pub(crate) fn refresh_shells(&mut self, cx: &mut Context<Self>) {
        let host_id = self.spawn_host(cx);
        if self.shells_host != host_id {
            self.server_config = None;
            self.shells.clear();
            self.installed_agents.clear();
        }
        self.shells_host = host_id;
        let Some(host) = crate::ui::host_registry::HostRegistry::lookup(cx, host_id) else {
            self.shells.clear();
            cx.notify();
            return;
        };
        let requested_client = host.client.clone();
        self.server_config = host.state.read().unwrap().settings.clone();
        let out = crate::core::server::runtime().spawn(async move { host.shell_inventory().await });
        cx.spawn(async move |this, cx| {
            let out = out.await;
            let _ = this.update_in(cx, |app, window, cx| {
                if app.shells_host != host_id
                    || !crate::ui::host_registry::HostRegistry::lookup(cx, host_id)
                        .is_some_and(|host| Arc::ptr_eq(&host.client, &requested_client))
                {
                    return;
                }
                match out {
                    Ok(Ok((agents, shells))) => {
                        app.installed_agents = agents
                            .into_iter()
                            .map(|agent| agent.try_into().unwrap())
                            .collect();
                        app.shells = shells;
                        if app.active_settings().is_some() {
                            app.refresh_settings_controls(L10nKey::SettingsProgram, window, cx);
                            app.refresh_settings_controls(L10nKey::SettingsCustomPath, window, cx);
                        }
                    }
                    result => log::warn!("shell query failed: {result:?}"),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn panes(&self) -> Vec<gpui::Entity<crate::terminal::view::TerminalView>> {
        self.tabs
            .iter()
            .flat_map(|tab| tab.pane.terminals())
            .collect()
    }

    pub(crate) fn remote_status(&self, cx: &gpui::App) -> Option<RemoteStatus> {
        // A workspace on this computer has no link of its own to report on,
        // only whether another client took it: the same strip, the same pill
        // and the same Take Back as a remote workspace that was taken over.
        let Some(own) = WorkspaceStore::remote_ref(cx, self.workspace) else {
            return crate::ui::local_link::LocalLink::status_of(cx, self.workspace);
        };
        let supervised = RemoteLinks::status_of(cx, self.workspace);
        let resolvable = remote_connect::route_resolvable(cx, &own.target);
        resolve_status(self.connect.as_ref(), &own.target, supervised, resolvable)
    }

    /// The strip's one button: its label, and what pressing it does.
    ///
    /// These used to be decided separately — `action_label` picked the word and
    /// the button always called `remote_retry` — which is exactly how the one
    /// state a retry cannot fix ended up wearing a Retry Now button and looping
    /// on it forever.
    pub(crate) fn remote_strip_action(
        &self,
        status: &RemoteStatus,
        cx: &gpui::App,
    ) -> Option<(&'static str, StripAction)> {
        let label = status.action_label()?;
        let RemoteStatus::ServerMismatch(refusal) = status else {
            return Some((label, StripAction::Retry));
        };
        let own = WorkspaceStore::remote_ref(cx, self.workspace)?;
        Some((
            label,
            StripAction::UpdateServer {
                target: own.target.clone(),
                label: self.remote_machine_label(cx),
                action: mismatch_action_key(refusal),
            },
        ))
    }

    /// What the install running against *this* window's machine has reached, if
    /// one is running at all.
    ///
    /// The switcher has drawn this since installs got a progress bar, but the
    /// strip never did — so pressing Update Server on a parked workspace with
    /// no switcher open froze the screen for as long as the download took and
    /// then produced a modal, with nothing in between. Same source, so
    /// the two cannot disagree about how far along it is.
    pub(crate) fn remote_strip_progress(
        &self,
        cx: &gpui::App,
    ) -> Option<crate::core::remote::InstallPhase> {
        let own = WorkspaceStore::remote_ref(cx, self.workspace)?;
        remote_connect::install_progress_for(own.target.host_id())
    }

    pub(crate) fn run_strip_action(
        &mut self,
        action: StripAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            StripAction::Retry => self.remote_retry(cx),
            StripAction::UpdateServer {
                target,
                label,
                action,
            } => self.confirm_replace_remote_server(target, label, action, window, cx),
        }
    }

    pub(crate) fn remote_retry(&mut self, cx: &mut Context<Self>) {
        // The only button a local workspace's strip ever wears is Take Back.
        if WorkspaceStore::remote_ref(cx, self.workspace).is_none() {
            crate::ui::local_link::LocalLink::invalidate(cx);
            cx.notify();
            return;
        }
        match &self.connect {
            Some(ConnectFlow::Failed { choice, .. }) => {
                let choice = choice.clone();
                self.connect_to_host(choice, cx);
            }
            _ => RemoteLinks::retry_now(cx, self.workspace),
        }
        cx.notify();
    }

    pub(crate) fn connect_to_host(&mut self, choice: HostChoice, cx: &mut Context<Self>) {
        remote_connect::register();
        // Whatever went wrong last time is about to be answered by this attempt.
        self.remote_host_errors.remove(&choice.target.to_string());
        let spec = match remote_connect::connection_spec(&choice.target, cx) {
            Ok(spec) => spec,
            Err(e) => {
                self.connect = Some(ConnectFlow::Failed { choice, error: e });
                cx.notify();
                return;
            }
        };
        let target = choice.target.clone();
        cx.default_global::<RemoteLinks>()
            .suspended
            .remove(&choice.target.host_id());
        self.connect = Some(ConnectFlow::Connecting {
            choice: choice.clone(),
        });
        cx.notify();

        let host = target.host_id();
        cx.default_global::<RemoteLinks>().connecting.insert(host);
        remote_connect::clear_install_progress(host);
        let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
        self.watch_for_remote_operation(host, running.clone(), cx);
        let proxy = cx
            .global::<crate::core::config::Config>()
            .http_proxy
            .clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    crate::core::server::runtime()
                        .spawn(async move {
                            remote_connect::connect(&target, spec, proxy.as_deref()).await
                        })
                        .await
                        .unwrap_or_else(|error| Err(error.to_string()))
                })
                .await;
            running.store(false, std::sync::atomic::Ordering::Relaxed);
            remote_connect::clear_install_progress(host);
            cx.update(|cx| {
                cx.default_global::<RemoteLinks>().connecting.remove(&host);
            });
            let _ = this.update_in(cx, |this, window, cx| {
                this.finish_connect(result, window, cx)
            });
        })
        .detach();
    }

    fn finish_connect(
        &mut self,
        result: Result<remote_connect::Connected, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(choice) = self.connect.as_ref().map(ConnectFlow::choice).cloned() else {
            return;
        };
        match result {
            Ok(connected) => {
                let rows = connected.rows;
                self.host_snapshots.insert(
                    choice.target.host_id(),
                    crate::ui::switcher::HostSnapshot {
                        target: choice.target.clone(),
                        rows: rows.clone(),
                    },
                );
                crate::ui::host_registry::HostRegistry::insert(cx, connected.host);
                WorkspaceStore::sync_remote(cx, &choice.target, &rows);
                self.connect = None;
                // A create that was waiting on this link (the switcher's form,
                // asked of a machine that was not connected yet) can now run:
                // the link just told us the home directory to root it at.
                if let Some(pending) = self.take_create_waiting_on(&choice.target) {
                    self.close_switcher(window, cx);
                    self.create_workspace(Some(pending.target), pending.name, window, cx);
                }
            }
            Err(error) => {
                log::warn!("connect to {} failed: {error}", choice.label);
                if self
                    .pending_create
                    .as_ref()
                    .is_some_and(|p| p.target == choice.target)
                {
                    // A dialect refusal is the one failure with a button on
                    // it — the "update server" this window is about to offer.
                    // The create moves aside to wait for that answer instead
                    // of dying with the attempt, or the update would end in
                    // nothing and the user would have to ask all over again.
                    // Every other failure still calls the create off.
                    if remote_connect::api_mismatch(&error).is_some() {
                        self.parked_create = self.pending_create.take();
                    } else {
                        self.pending_create = None;
                    }
                }
                if remote_connect::api_mismatch(&error).is_some() {
                    cx.default_global::<RemoteLinks>()
                        .suspended
                        .insert(choice.target.host_id());
                    self.confirm_replace_remote_server(
                        choice.target.clone(),
                        choice.label.clone(),
                        mismatch_action_key(&error),
                        window,
                        cx,
                    );
                }
                self.connect = Some(ConnectFlow::Failed { choice, error });
            }
        }
        cx.notify();
    }

    /// The create waiting on this machine's link, wherever it waits: parked on
    /// the app by the form (`pending_create`), or set aside by a dialect
    /// refusal until the server over there was updated (`parked_create`).
    /// Either way it is spent by the connect that finally lands.
    fn take_create_waiting_on(
        &mut self,
        target: &RemoteTarget,
    ) -> Option<crate::ui::switcher::PendingCreate> {
        for slot in [&mut self.pending_create, &mut self.parked_create] {
            if slot.as_ref().is_some_and(|p| &p.target == target) {
                return slot.take();
            }
        }
        None
    }

    fn server_replaced(
        &mut self,
        target: &RemoteTarget,
        label: &str,
        host: Arc<crate::core::server::Host>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = host.id;
        let links = cx.default_global::<RemoteLinks>();
        links.errors.remove(&id);
        links.retry_at.remove(&id);
        links.suspended.remove(&id);
        self.connect = Some(ConnectFlow::Connecting {
            choice: HostChoice {
                target: target.clone(),
                label: label.to_string(),
                detail: String::new(),
            },
        });
        let rows = remote_connect::list_workspaces(&host);
        self.finish_connect(Ok(remote_connect::Connected { host, rows }), window, cx);
        cx.defer(move |cx| {
            crate::ui::tree_sync::on_state(cx, id, true);
            relink_panes(cx, id);
            cx.refresh_windows();
        });
    }

    pub(crate) fn open_remote_workspace(
        &mut self,
        target: RemoteTarget,
        row: RemoteWorkspaceRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host = RemoteRef::new(target, row.id);
        let id = WorkspaceStore::claim_remote(cx, host);
        self.enter_remote_workspace(id, window, cx);
    }

    fn enter_remote_workspace(
        &mut self,
        id: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.connect = None;
        RemoteLinks::ensure_running(cx);
        self.switch_workspace(Some(id), window, cx);
        cx.notify();
    }

    pub(crate) fn reopen_remote_at_startup(&self, cx: &mut Context<Self>) {
        RemoteLinks::supervise(cx, self.workspace);
    }

    pub(crate) fn prompt_install_consent(
        &mut self,
        pending: remote_connect::PendingInstall,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = remote_connect::install_title(&pending.request);
        let detail = remote_connect::install_detail(&pending.request);
        let answer = window.prompt(
            PromptLevel::Warning,
            &title,
            Some(&detail),
            &crate::ui::confirm_answers(t(L10nKey::SettingsInstall), t(L10nKey::Cancel)),
            cx,
        );
        let host = remote_connect::origin_host(&pending.request.host);
        cx.spawn(async move |_, cx| {
            let decision = match answer.await {
                Ok(0) => InstallDecision::Approve,
                _ => InstallDecision::Decline,
            };
            if decision == InstallDecision::Decline
                && let Some(host) = host
            {
                cx.update(|cx| {
                    cx.default_global::<RemoteLinks>().suspended.insert(host);
                });
            }
            pending.answer(decision);
        })
        .detach();
    }

    pub(crate) fn confirm_restart_remote_server(
        &mut self,
        target: RemoteTarget,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let answer = window.prompt(
            PromptLevel::Warning,
            &t_fmt(L10nKey::RemoteRestartTitle, &[("machine", &label)]),
            Some(&t_fmt(L10nKey::RemoteRestartBody, &[("machine", &label)])),
            &crate::ui::confirm_answers(t(L10nKey::RestartServer), t(L10nKey::Cancel)),
            cx,
        );
        cx.spawn(async move |this, cx| {
            if !matches!(answer.await, Ok(0)) {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.restart_remote_server(target, label, window, cx);
            });
        })
        .detach();
    }

    fn restart_remote_server(
        &mut self,
        target: RemoteTarget,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_remote_host_error(&target);
        let spec = match remote_connect::connection_spec(&target, cx) {
            Ok(spec) => spec,
            Err(e) => {
                self.report_remote_host_error(Some(&target), &label, &e, window, cx);
                return;
            }
        };
        let host_id = target.host_id();
        let target_for_error = target.clone();
        log::info!("restarting tty7's server on {label} at the user's request");
        let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
        self.watch_for_remote_operation(host_id, running.clone(), cx);
        let manual_proxy = cx
            .global::<crate::core::config::Config>()
            .http_proxy
            .clone();
        cx.spawn(async move |this, cx| {
            let for_task = label.clone();
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    crate::core::server::runtime()
                        .spawn(async move {
                            remote_connect::restart_server(
                                host_id,
                                spec,
                                crate::core::remote::route::RouteAction::RestartServer,
                                &for_task,
                                manual_proxy.as_deref(),
                            )
                            .await
                        })
                        .await
                        .unwrap_or_else(|error| Err(error.to_string()))
                })
                .await;
            running.store(false, std::sync::atomic::Ordering::Relaxed);
            remote_connect::clear_install_progress(host_id);
            let _ = this.update_in(cx, |this, window, cx| match outcome {
                Ok(host) => {
                    log::info!("{label}'s server is connected");
                    this.server_replaced(&target_for_error, &label, host, window, cx);
                }
                Err(e) => {
                    log::warn!("could not restart tty7's server on {label}: {e}");
                    this.report_remote_host_error(Some(&target_for_error), &label, &e, window, cx);
                }
            });
        })
        .detach();
    }

    /// `action` is the word the thing that led here used on its own button —
    /// Update or Replace, depending on which side is behind. A confirmation
    /// that renames the act between the click and the prompt is asking about
    /// something the user did not choose.
    pub(crate) fn confirm_replace_remote_server(
        &mut self,
        target: RemoteTarget,
        label: String,
        action: L10nKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let answer = window.prompt(
            PromptLevel::Warning,
            &t_fmt(L10nKey::RemoteMismatchTitle, &[("machine", &label)]),
            Some(&t_fmt(L10nKey::RemoteReplaceBody, &[("machine", &label)])),
            &crate::ui::confirm_answers(t(action), t(L10nKey::Cancel)),
            cx,
        );
        cx.spawn(async move |this, cx| {
            if !matches!(answer.await, Ok(0)) {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.replace_remote_server(target, label, window, cx);
            });
        })
        .detach();
    }

    pub(crate) fn confirm_update_remote_server(
        &mut self,
        target: RemoteTarget,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let answer = window.prompt(
            PromptLevel::Warning,
            &t_fmt(L10nKey::RemoteMismatchTitle, &[("machine", &label)]),
            Some(&t_fmt(L10nKey::RemoteUpdateBody, &[("machine", &label)])),
            &crate::ui::confirm_answers(
                t(L10nKey::RemoteMismatchReplaceServer),
                t(L10nKey::Cancel),
            ),
            cx,
        );
        cx.spawn(async move |this, cx| {
            if !matches!(answer.await, Ok(0)) {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.replace_remote_server(target, label, window, cx);
            });
        })
        .detach();
    }

    fn replace_remote_server(
        &mut self,
        target: RemoteTarget,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_remote_host_error(&target);
        let route = match remote_connect::connection_spec(&target, cx) {
            Ok(spec) => spec,
            Err(e) => {
                log::warn!("could not address {label} to replace its server: {e}");
                self.report_remote_host_error(Some(&target), &label, &e, window, cx);
                return;
            }
        };
        let host_id = target.host_id();
        let target_for_error = target.clone();
        log::info!("replacing tty7's server on {label} at the user's request");
        let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
        self.watch_for_remote_operation(host_id, running.clone(), cx);
        let manual_proxy = cx
            .global::<crate::core::config::Config>()
            .http_proxy
            .clone();
        cx.spawn(async move |this, cx| {
            let for_task = label.clone();
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    crate::core::server::runtime()
                        .spawn(async move {
                            remote_connect::restart_server(
                                host_id,
                                route,
                                crate::core::remote::route::RouteAction::UpdateServer,
                                &for_task,
                                manual_proxy.as_deref(),
                            )
                            .await
                        })
                        .await
                        .unwrap_or_else(|error| Err(error.to_string()))
                })
                .await;
            running.store(false, std::sync::atomic::Ordering::Relaxed);
            remote_connect::clear_install_progress(host_id);
            let _ = this.update_in(cx, |this, window, cx| match outcome {
                Ok(host) => {
                    log::info!("{label}'s server is connected");
                    this.server_replaced(&target_for_error, &label, host, window, cx);
                }
                Err(e) => {
                    log::warn!("could not replace tty7's server on {label}: {e}");
                    this.report_remote_host_error(Some(&target_for_error), &label, &e, window, cx);
                }
            });
        })
        .detach();
    }

    /// Retire everything still on screen about this host's last failure. The
    /// switcher paints a failed `connect` in preference to `remote_host_errors`,
    /// so leaving one behind would show the stale complaint again in place of
    /// whatever this attempt has to say.
    fn clear_remote_host_error(&mut self, target: &RemoteTarget) {
        self.remote_host_errors.remove(&target.to_string());
        if let Some(ConnectFlow::Failed { choice, .. }) = &self.connect
            && &choice.target == target
        {
            self.connect = None;
        }
    }

    fn report_remote_host_error(
        &mut self,
        target: Option<&RemoteTarget>,
        label: &str,
        error: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The grouped report is only visible while the switcher is open. Anywhere
        // else — the window menu's "restart server", or a mismatch raised mid-connect
        // — the modal is the only thing the user would see, so keep it.
        if let (Some(target), true) = (target, self.switcher.is_some()) {
            let key = target.to_string();
            self.remote_host_errors.insert(key, error.to_string());
            cx.notify();
            return;
        }

        let answer = window.prompt(
            PromptLevel::Warning,
            &t_fmt(L10nKey::RemoteRestartFailedTitle, &[("machine", label)]),
            Some(error),
            &[t(L10nKey::Ok)],
            cx,
        );
        cx.spawn(async move |_, _| {
            let _ = answer.await;
        })
        .detach();
    }

    pub(crate) fn watch_for_remote_operation(
        &self,
        host: HostId,
        running: Arc<std::sync::atomic::AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let mut painted: Option<crate::core::remote::InstallPhase> = None;
            while running.load(std::sync::atomic::Ordering::Relaxed) {
                if let Some(pending) = remote_connect::take_pending_install(host) {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.prompt_install_consent(pending, window, cx)
                    });
                }
                let reported = remote_connect::install_progress_for(host);
                if reported != painted {
                    painted = reported;
                    let _ = this.update(cx, |_, cx| cx.notify());
                }
                cx.update(pump_auth_sheets);
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
            }
        })
        .detach();
    }
}

/// Which of the two accounts of this window's machine the strip should believe.
///
/// `connect` is one window's memory of one manual attempt; the supervisor holds
/// every link and keeps holding it long after that attempt is over. Two things
/// follow. A flow that named a *different* machine has nothing to say here — a
/// failed connect to the GPU box used to replace the strip of a window sitting
/// happily on the build box. And once the supervisor reports the link as
/// Attached, or the workspace as taken over, that is what happened, however
/// badly the window's own last attempt went.
///
/// Everything else keeps the old order, so a connect that is still in flight
/// still says so while the supervisor is still calling the machine unknown.
fn resolve_status(
    connect: Option<&ConnectFlow>,
    own: &RemoteTarget,
    supervised: Option<RemoteStatus>,
    route_resolvable: bool,
) -> Option<RemoteStatus> {
    let mine = connect.filter(|flow| &flow.choice().target == own);
    if matches!(supervised, Some(RemoteStatus::Attached)) {
        return supervised;
    }
    // A route that no longer resolves parks the workspace (#485): nothing it
    // could try would ever succeed, so say that instead of retrying. A live
    // or preempted link outranks it — those panes work regardless of what
    // happened to the profile that made them.
    if !route_resolvable {
        return Some(RemoteStatus::RouteLost);
    }
    match mine {
        Some(ConnectFlow::Connecting { .. }) => Some(RemoteStatus::Connecting),
        // A connect the user ran by hand fails on the dialect exactly as the
        // supervisor's does, and deserves the same answer — the restatement and
        // the Update Server button, not a Retry that cannot work.
        Some(ConnectFlow::Failed { error, .. })
            if remote_connect::api_mismatch(error).is_some() =>
        {
            Some(RemoteStatus::ServerMismatch(error.clone()))
        }
        Some(ConnectFlow::Failed { error, .. }) => Some(RemoteStatus::Failed(error.clone())),
        None => supervised,
    }
}

pub(crate) fn pane_workspace_for(
    cx: &gpui::App,
    workspace: WorkspaceId,
) -> Option<crate::terminal::PaneWorkspace> {
    let host = WorkspaceStore::remote_ref(cx, workspace)?;
    let spec = remote_connect::public_spec_for(&host.target, cx)
        .ok()
        .map(Box::new);
    // The workspace's own name where it has one, the machine's otherwise —
    // what the pane's tab falls back to when nothing has titled it, and what
    // a dead link's "— disconnected" suffix hangs off.
    let label = WorkspaceStore::all(cx)
        .get(workspace)
        .and_then(|w| w.label.clone())
        .or_else(|| Some(remote_connect::route_label(cx, &host)))
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty());
    let pane = crate::terminal::PaneWorkspace {
        workspace,
        target: host.target,
        spec,
        label,
    };
    if let Ok(spec) = pane.ssh_spec() {
        remote_connect::note_origin(spec, &pane.target);
    }
    Some(pane)
}

pub(crate) fn pane_route_for(cx: &gpui::App, workspace: WorkspaceId) -> crate::terminal::PaneRoute {
    crate::terminal::PaneRoute::for_workspace(pane_workspace_for(cx, workspace).as_ref())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MachineStatus {
    Connecting,
    Attached,
    Failed(String),
}

#[derive(Default)]
pub(crate) struct RemoteLinks {
    connecting: std::collections::HashSet<HostId>,
    suspended: std::collections::HashSet<HostId>,
    errors: std::collections::HashMap<HostId, String>,
    retry_at: std::collections::HashMap<HostId, Instant>,
    pub(crate) auth: AuthSheetQueue,
    pumping: bool,
}
impl gpui::Global for RemoteLinks {}

fn install_event_observer(cx: &mut gpui::App) {
    let (sender, receiver) = smol::channel::unbounded();
    crate::core::ssh::forwards::set_observer(Arc::new(move |owner, forwards| {
        let _ = sender.try_send((owner, forwards));
    }));
    cx.spawn(async move |cx| {
        while let Ok((owner, forwards)) = receiver.recv().await {
            let mut changed = std::collections::HashMap::from([(owner, forwards)]);
            while let Ok((owner, forwards)) = receiver.try_recv() {
                changed.insert(owner, forwards);
            }
            cx.update(|cx| {
                for (_, app) in crate::ui::windows::WindowRegistry::open_windows(cx) {
                    if let Some(app) = app.upgrade() {
                        app.update(cx, |app, cx| {
                            let owner = app
                                .right_panel
                                .procs_forwards
                                .as_ref()
                                .and_then(|route| route.owner_key());
                            if let Some(forwards) =
                                owner.as_ref().and_then(|owner| changed.get(owner))
                            {
                                app.loopback_panel.managed = forwards.clone();
                                cx.notify();
                            }
                        });
                    }
                }
            });
        }
    })
    .detach();
}
impl RemoteLinks {
    pub(crate) fn ensure_running(cx: &mut gpui::App) {
        if cx.default_global::<Self>().pumping {
            return;
        }
        cx.default_global::<Self>().pumping = true;
        install_event_observer(cx);
        cx.spawn(async move |cx| {
            loop {
                cx.update(|cx| {
                    if crate::core::QUITTING.load(std::sync::atomic::Ordering::Acquire) {
                        return;
                    }
                    pump_auth_sheets(cx);
                    let targets: Vec<_> = WorkspaceStore::all(cx)
                        .views
                        .iter()
                        .filter(|view| view.open)
                        .filter_map(|view| view.host.as_ref().map(|host| host.target.clone()))
                        .collect();
                    for target in targets {
                        let id = target.host_id();
                        if crate::ui::host_registry::HostRegistry::lookup(cx, id).is_some() {
                            relink_panes(cx, id);
                            continue;
                        }
                        let links = cx.default_global::<Self>();
                        if links.connecting.contains(&id)
                            || links.suspended.contains(&id)
                            || links
                                .retry_at
                                .get(&id)
                                .is_some_and(|at| *at > Instant::now())
                        {
                            continue;
                        }
                        let spec = match remote_connect::connection_spec(&target, cx) {
                            Ok(spec) => spec,
                            Err(error) => {
                                cx.default_global::<Self>().errors.insert(id, error);
                                continue;
                            }
                        };
                        cx.default_global::<Self>().connecting.insert(id);
                        let window = crate::ui::windows::WindowRegistry::open_windows(cx)
                            .into_iter()
                            .find(|(workspace, _)| WorkspaceStore::host_of(cx, *workspace) == id);
                        let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
                        remote_connect::clear_install_progress(id);
                        if let Some((_, app)) = &window
                            && let Some(app) = app.upgrade()
                        {
                            app.update(cx, |app, cx| {
                                app.watch_for_remote_operation(id, running.clone(), cx)
                            });
                        }
                        let label = remote_connect::target_label(cx, &target);
                        let proxy = cx
                            .global::<crate::core::config::Config>()
                            .http_proxy
                            .clone();
                        let target_for_task = target.clone();
                        let result = crate::core::server::runtime().spawn(async move {
                            remote_connect::connect(&target_for_task, spec, proxy.as_deref()).await
                        });
                        cx.spawn(async move |cx| {
                            let result = result.await;
                            running.store(false, std::sync::atomic::Ordering::Relaxed);
                            remote_connect::clear_install_progress(id);
                            cx.update(|cx| {
                                let links = cx.default_global::<Self>();
                                links.connecting.remove(&id);
                                match result {
                                    Ok(Ok(connected)) => {
                                        links.errors.remove(&id);
                                        links.retry_at.remove(&id);
                                        crate::ui::host_registry::HostRegistry::insert(
                                            cx,
                                            connected.host,
                                        );
                                    }
                                    result => {
                                        let error = match result {
                                            Ok(Err(error)) => error,
                                            Err(error) => error.to_string(),
                                            _ => unreachable!(),
                                        };
                                        let mismatch =
                                            remote_connect::api_mismatch(&error).is_some();
                                        links.errors.insert(id, error.clone());
                                        links
                                            .retry_at
                                            .insert(id, Instant::now() + Duration::from_secs(2));
                                        if mismatch {
                                            links.suspended.insert(id);
                                            if let Some((workspace, app)) = window
                                                && let Some(handle) =
                                                    crate::ui::windows::WindowRegistry::window_for(
                                                        cx, workspace,
                                                    )
                                                && let Some(app) = app.upgrade()
                                            {
                                                let _ = handle.update(cx, |_, window, cx| {
                                                    app.update(cx, |app, cx| {
                                                        app.confirm_replace_remote_server(
                                                            target,
                                                            label,
                                                            mismatch_action_key(&error),
                                                            window,
                                                            cx,
                                                        )
                                                    });
                                                });
                                            }
                                        }
                                    }
                                }
                                cx.refresh_windows();
                            });
                        })
                        .detach();
                    }
                });
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
            }
        })
        .detach();
    }
    pub(crate) fn supervise(cx: &mut gpui::App, workspace: WorkspaceId) {
        if WorkspaceStore::remote_ref(cx, workspace).is_some() {
            remote_connect::register();
            Self::ensure_running(cx);
        }
    }
    pub(crate) fn status_of(cx: &gpui::App, workspace: WorkspaceId) -> Option<RemoteStatus> {
        let host = WorkspaceStore::remote_ref(cx, workspace)?.host_id();
        Some(match Self::machine_status(cx, host) {
            Some(MachineStatus::Attached) => RemoteStatus::Attached,
            Some(MachineStatus::Failed(error))
                if remote_connect::api_mismatch(&error).is_some() =>
            {
                RemoteStatus::ServerMismatch(error)
            }
            Some(MachineStatus::Failed(error)) => RemoteStatus::Failed(error),
            _ => RemoteStatus::Connecting,
        })
    }
    pub(crate) fn machine_status(cx: &gpui::App, host: HostId) -> Option<MachineStatus> {
        if crate::ui::host_registry::HostRegistry::lookup(cx, host).is_some() {
            return Some(MachineStatus::Attached);
        }
        let links = cx.try_global::<Self>()?;
        Some(if links.connecting.contains(&host) {
            MachineStatus::Connecting
        } else if let Some(error) = links.errors.get(&host) {
            MachineStatus::Failed(error.clone())
        } else {
            MachineStatus::Connecting
        })
    }
    pub(crate) fn machine_error(cx: &gpui::App, host: HostId) -> Option<String> {
        cx.try_global::<Self>()?.errors.get(&host).cloned()
    }
    pub(crate) fn dismiss_machine_error(cx: &mut gpui::App, host: HostId) {
        cx.default_global::<Self>().errors.remove(&host);
        cx.refresh_windows();
    }
    pub(crate) fn retry_now(cx: &mut gpui::App, workspace: WorkspaceId) {
        if let Some(host) = WorkspaceStore::remote_ref(cx, workspace) {
            Self::retry_machine_now(cx, host.host_id());
        }
    }
    pub(crate) fn retry_machine_now(cx: &mut gpui::App, host: HostId) {
        let links = cx.default_global::<Self>();
        links.suspended.remove(&host);
        links.retry_at.remove(&host);
        Self::ensure_running(cx);
    }
    pub(crate) fn disconnect(cx: &mut gpui::App, host: HostId) {
        cx.default_global::<Self>().suspended.insert(host);
        remote_connect::disconnect(host);
        crate::ui::host_registry::HostRegistry::remove(cx, host);
        cx.refresh_windows();
    }
}

pub(crate) fn link_alive_or_connecting(cx: &mut gpui::App, host: HostId) -> bool {
    crate::ui::host_registry::HostRegistry::lookup(cx, host).is_some()
        || cx
            .default_global::<RemoteLinks>()
            .connecting
            .contains(&host)
}
pub(crate) fn relink_panes(cx: &mut gpui::App, host: HostId) {
    let Some(connection) = crate::ui::host_registry::HostRegistry::lookup(cx, host) else {
        return;
    };
    let workspaces: Vec<_> = WorkspaceStore::all(cx)
        .views
        .iter()
        .filter(|view| view.open && view.host_id() == host)
        .map(|view| view.id)
        .collect();
    for workspace in workspaces {
        let route = pane_route_for(cx, workspace);
        for view in panes_of(cx, workspace) {
            if !view.read(cx).wants_relink() {
                continue;
            }
            let id = view.read(cx).pane_id.to_string();
            let Some(pane) = connection
                .state
                .read()
                .unwrap()
                .panes
                .iter()
                .find(|pane| pane.id.as_ref() == Some(&id))
                .cloned()
            else {
                continue;
            };
            let size = view.update(cx, |view, _| {
                view.mark_relinking();
                view.terminal.size()
            });
            let route = route.clone();
            let client = (*connection.client).clone();
            let result = crate::core::server::runtime().spawn(async move {
                crate::terminal::RemoteTerminal::attach_on(client, &route, size, pane).await
            });
            cx.spawn(async move |cx| {
                let result = result.await;
                view.update(cx, |view, cx| match result {
                    Ok(Ok(terminal)) => view.adopt_relink(terminal, cx),
                    result => {
                        view.relink_settled();
                        log::warn!(
                            "terminal reconnect failed: {}",
                            match result {
                                Ok(Err(error)) => error.to_string(),
                                Err(error) => error.to_string(),
                                _ => unreachable!(),
                            }
                        );
                    }
                });
            })
            .detach();
        }
    }
}
pub(crate) fn pump_auth_sheets(cx: &mut gpui::App) {
    #[cfg(test)]
    let _turn = remote_connect::claim_mailbox();

    let mut inbox: Vec<remote_connect::PendingAuth> = Vec::new();
    while let Some(pending) = remote_connect::take_pending_auth() {
        inbox.push(pending);
    }
    if let Ok(mut parked) = PARKED.lock() {
        inbox.append(&mut parked);
    }

    // First take down any sheet whose attempt has stopped listening, so the
    // host's gate is free again for a prompt that is still wanted.
    retract_abandoned_sheets(cx);

    for pending in inbox {
        // Nobody is waiting for this answer any more. Raising it would put up
        // a sheet whose password goes nowhere; parking it would bring that
        // sheet up later, behind whichever one is on screen now (#820).
        if pending.is_abandoned() {
            log::debug!("dropping a routed auth prompt its attempt gave up on");
            continue;
        }
        let host = pending.host;
        if !cx.default_global::<RemoteLinks>().auth.request(host) {
            park(pending);
            continue;
        }
        match raise_auth_sheet(cx, pending) {
            SheetOutcome::Raised => {}
            outcome => {
                cx.default_global::<RemoteLinks>().auth.release(host);
                if let SheetOutcome::GiveBack(pending) = outcome {
                    park(pending);
                }
            }
        }
    }
}

/// A routed sheet stays up until someone answers it, and nothing on screen
/// knows when the attempt that raised it has given up — so the pump looks, and
/// takes those down itself.
fn retract_abandoned_sheets(cx: &mut gpui::App) {
    if !cx.has_global::<crate::ui::windows::WindowRegistry>() {
        return;
    }
    for (_, app) in crate::ui::windows::WindowRegistry::open_windows(cx) {
        let Some(app) = app.upgrade() else {
            continue;
        };
        if !app.read(cx).routed_auth_abandoned() {
            continue;
        }
        let Some(handle) = app.read(cx).ssh_prompt.window else {
            continue;
        };
        let _ = handle.update(cx, |_, window, cx| {
            app.update(cx, |app, cx| app.retract_abandoned_routed_auth(window, cx))
        });
    }
}

pub(crate) enum SheetOutcome {
    Raised,
    GiveBack(remote_connect::PendingAuth),
    Lost,
}

fn raise_auth_sheet(cx: &mut gpui::App, pending: remote_connect::PendingAuth) -> SheetOutcome {
    let host = pending.host;
    let windows = crate::ui::windows::WindowRegistry::open_windows(cx);
    let target = windows.iter()
        .find(|(_, app)| {
            app.upgrade().is_some_and(|app| {
                app.read(cx).ssh_test.as_ref().is_some_and(|test| {
                    test.result.is_none()
                        && (RemoteTarget::Profile { id: test.profile }).host_id() == host
                })
            })
        })
        .or_else(|| {
            windows.iter().find(|(_, app)| {
                app.upgrade().is_some_and(|app| {
                    matches!(&app.read(cx).connect, Some(ConnectFlow::Connecting { choice }) if choice.target.host_id() == host)
                })
            })
        })
        .or_else(|| {
            windows.iter().find(|(workspace, _)| {
                WorkspaceStore::remote_ref(cx, *workspace).is_some_and(|remote| remote.host_id() == host)
            })
        });
    let Some((workspace, app)) = target else {
        return SheetOutcome::GiveBack(pending);
    };
    let Some(app) = app.upgrade() else {
        return SheetOutcome::GiveBack(pending);
    };
    let handle = match app.read(cx).ssh_test.as_ref() {
        Some(test)
            if test.result.is_none()
                && (RemoteTarget::Profile { id: test.profile }).host_id() == host =>
        {
            test.window
        }
        _ => {
            let Some(handle) = crate::ui::windows::WindowRegistry::window_for(cx, *workspace)
            else {
                return SheetOutcome::GiveBack(pending);
            };
            handle
        }
    };
    handle
        .update(cx, move |_, window, cx| {
            app.update(cx, |app, cx| app.raise_routed_auth(pending, window, cx))
        })
        .unwrap_or(SheetOutcome::Lost)
}

pub(crate) fn release_auth_sheet(host: HostId, cx: &mut gpui::App) {
    cx.default_global::<RemoteLinks>().auth.release(host);
}

static PARKED: Mutex<Vec<remote_connect::PendingAuth>> = Mutex::new(Vec::new());

fn park(pending: remote_connect::PendingAuth) {
    if let Ok(mut parked) = PARKED.lock() {
        parked.push(pending);
    }
}

fn panes_of(
    cx: &mut gpui::App,
    workspace: WorkspaceId,
) -> Vec<gpui::Entity<crate::terminal::view::TerminalView>> {
    crate::ui::windows::WindowRegistry::app_for(cx, workspace)
        .and_then(|app| app.upgrade())
        .map(|app| app.read(cx).panes())
        .unwrap_or_default()
}
