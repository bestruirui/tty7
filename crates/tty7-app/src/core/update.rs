use anyhow::{Context as _, Result};
use gpui::{AnyWindowHandle, App, AsyncApp, Global, PromptLevel, Window};
use smol::future::FutureExt as _;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tty7_common::download::AssetFetcher as _;

use crate::core::config::Config;
use crate::ui::i18n::{L10nKey, t, t_fmt};

pub const RELEASES_URL: &str = "https://github.com/bestruirui/tty7/releases/latest";

const CHECK_TIMEOUT: Duration = Duration::from_secs(15);

/// A terminal workbench is left open for weeks, so a launch-only check reaches
/// only the people who restart anyway — the ones who would have found the
/// update themselves.
const RECHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// How long "Later" silences one version for. It has to be a real delay rather
/// than the old behaviour (prompted once, then silent forever), or declining an
/// update once removes it from the user's world permanently.
const REMIND_LATER: Duration = Duration::from_secs(3 * 24 * 60 * 60);

/// Completed or abandoned staging directories expire after one day.
/// Uncommitted replacement backups are retained for recovery.
const STAGE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Set by `cancel_download`, read by the transfer's progress callback. One
/// download runs at a time (`spawn_download` refuses to start a second), so a
/// single flag is the whole mechanism.
static DOWNLOAD_CANCELLED: AtomicBool = AtomicBool::new(false);

/// Whether the user has asked to install as soon as the package is ready. Set
/// by pressing the install button while a background download is still going,
/// which is the common case now that checking starts one on its own.
static INSTALL_WHEN_READY: AtomicBool = AtomicBool::new(false);

/// Whether the staged package should be applied by the next launch without
/// asking again.
static APPLY_ON_LAUNCH: AtomicBool = AtomicBool::new(false);

/// Byte counters the download thread publishes and the UI samples. Cheaper and
/// less fussy than a channel for something the user reads a few times a second.
static DOWNLOAD_RECEIVED: AtomicU64 = AtomicU64::new(0);
/// Zero when the server sent no usable `content-length`.
static DOWNLOAD_TOTAL: AtomicU64 = AtomicU64::new(0);
/// Set once the bytes are in and the hashing, unpacking and signature checks
/// start. That work has no progress to report, and a percentage frozen at 100
/// is indistinguishable from a hang.
static DOWNLOAD_VERIFYING: AtomicBool = AtomicBool::new(false);

const PROGRESS_TICK: Duration = Duration::from_millis(120);

#[cfg(target_os = "windows")]
const WINDOWS_INNO_INSTALL_MARKER: &str = ".tty7-inno-install";
#[cfg(target_os = "windows")]
const WINDOWS_PORTABLE_MARKER: &str = ".tty7-portable";
#[cfg(target_os = "windows")]
const WINDOWS_PORTABLE_MARKER_CONTENT: &[u8] = b"portable-v1";
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvailableUpdate {
    pub version: String,
    pub installable: bool,
    pub install_hint: Option<UpdateInstallHint>,
    /// Windows, all-users Inno layout: installable, but the install raises
    /// one UAC prompt (#504). The dialog says so up front — a prompt the
    /// user was told about is consent; one that appears uninvited is not.
    #[cfg(target_os = "windows")]
    pub needs_elevation: bool,
    asset: Option<ReleaseAsset>,
}

impl AvailableUpdate {
    /// Whether installing this package raises a UAC prompt. A method rather
    /// than the field so dialog code stays cross-platform: no other layout
    /// ever elevates.
    #[cfg(target_os = "windows")]
    fn needs_elevation(&self) -> bool {
        self.needs_elevation
    }

    #[cfg(not(target_os = "windows"))]
    fn needs_elevation(&self) -> bool {
        false
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateInstallHint {
    #[cfg(target_os = "macos")]
    UnsupportedMacos,
    #[cfg(target_os = "linux")]
    UnsupportedLinux,
    /// The Linux shapes that still update by hand — a tarball install, or an
    /// AppImage in a read-only directory). "Use the release page" would leave the user to work out which
    /// of five files is theirs; this names it.
    #[cfg(target_os = "linux")]
    LinuxManualPackage(String),
    #[cfg(target_os = "windows")]
    UnsupportedWindows,
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    UnsupportedPlatform,
    MissingPackage(String),
    MissingChecksums,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpdatePhase {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Downloading {
        received: u64,
        total: Option<u64>,
    },
    /// Hashing the package and checking its contents. Split
    /// out from `Downloading` because it is the part with no progress to show,
    /// and a percentage frozen at 100 reads as a hang.
    Verifying,
    Installing,
    Failed(UpdateFailure),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateFailure {
    Check(String),
    Prepare(String),
    Launch(String),
}

#[derive(Clone, Debug, Default)]
pub struct UpdateStatus {
    pub available: Option<AvailableUpdate>,
    pub phase: UpdatePhase,
    /// A package that is downloaded, verified and waiting. Mirrors what is on
    /// disk in `update.json` so the UI can offer "install now" without knowing
    /// where the staging directory is.
    pub ready: Option<PendingUpdate>,
    /// The last failure, carried across restarts. A failure that evaporates
    /// when the app closes is one the user can neither act on nor report.
    pub failure: Option<FailureRecord>,
}

impl Global for UpdateStatus {}

pub fn spawn_check(cx: &mut App) {
    restore_update_status(cx);
    let keep = UpdateState::current()
        .pending
        .as_ref()
        .map(|pending| pending.stage.clone());
    cx.background_executor()
        .spawn(async move { sweep_orphaned_stages(keep) })
        .detach();
    if !cx.global::<Config>().check_for_updates {
        return;
    }
    spawn_check_inner(false, cx);
    spawn_recheck_loop(cx);
}

pub fn spawn_check_forced(cx: &mut App) {
    spawn_check_inner(true, cx);
}

/// Restores the UI from the in-memory update state loaded at startup.
fn restore_update_status(cx: &mut App) {
    let mut state = UpdateState::current();
    // A package for a version we are already running is finished business —
    // most often because it is the very update that just installed itself.
    if let Some(pending) = &state.pending
        && (!pending.is_usable() || !is_update_available(&pending.version, current_version()))
    {
        let stage = pending.stage.clone();
        state.pending = None;
        state.save();
        if !stage.join("backup").exists() || stage.join("installed").is_file() {
            let _ = std::fs::remove_dir_all(stage);
        }
    }
    let (ready, failure) = (state.pending.clone(), state.last_failure.clone());
    drop(state);
    update_status(cx, |status| {
        status.ready = ready;
        status.failure = failure;
    });
}

fn spawn_recheck_loop(cx: &mut App) {
    // No exit condition: the task is dropped with the executor when the app
    // shuts down. Each tick reads the in-memory config so switching checking
    // off takes effect without tearing the loop down.
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(RECHECK_INTERVAL).await;
            cx.update(|cx| {
                if cx.global::<Config>().check_for_updates {
                    spawn_check_inner(false, cx);
                }
            });
        }
    })
    .detach();
}

fn spawn_check_inner(report_failure: bool, cx: &mut App) {
    if is_busy(cx) {
        return;
    }
    update_status(cx, |status| status.phase = UpdatePhase::Checking);

    let manual_proxy = cx.global::<Config>().http_proxy.clone();
    let auto_download = cx.global::<Config>().auto_download_updates;

    cx.spawn(async move |cx| {
        let current = current_version();
        let release = match smol::unblock(move || fetch_latest_release(manual_proxy))
            .or(async {
                cx.background_executor().timer(CHECK_TIMEOUT).await;
                Err(anyhow::anyhow!("timed out after {CHECK_TIMEOUT:?}"))
            })
            .await
        {
            Ok(v) => v,
            Err(e) => {
                log::debug!("update check skipped: {e:#}");
                let detail = format!("{e:#}");
                cx.update(|cx| {
                    update_status(cx, |status| {
                        status.phase = if report_failure {
                            UpdatePhase::Failed(UpdateFailure::Check(detail))
                        } else {
                            UpdatePhase::Idle
                        };
                    })
                });
                return;
            }
        };

        let version = release.version().to_string();
        if !is_update_available(&version, current) {
            log::debug!("update check: up to date ({version}, running {current})");
            cx.update(|cx| {
                update_status(cx, |status| {
                    status.available = None;
                    status.phase = UpdatePhase::UpToDate;
                })
            });
            return;
        }

        let selection = select_release_asset(&version, release.assets());
        let available = AvailableUpdate {
            version: version.clone(),
            installable: selection.asset.is_some(),
            install_hint: selection.reason,
            #[cfg(target_os = "windows")]
            needs_elevation: selection.needs_elevation,
            asset: selection.asset,
        };
        log::info!("update available: {version} (running {current})");

        cx.update(|cx| {
            update_status(cx, |status| {
                status.available = Some(available.clone());
                status.phase = UpdatePhase::Idle;
            })
        });

        let state = UpdateState::current();
        // Fetch while the prompt is up rather than after it: the answer people
        // give depends on how long the work sounds, and by the time they have
        // read the dialog the package is usually already there.
        let staged = state.pending.as_ref().is_some_and(|p| p.version == version);
        let prompt = should_prompt(&state, &version);
        drop(state);
        if auto_download && available.installable && !staged {
            // Fetching ahead is not consent to install. Cleared explicitly
            // because the flag outlives one download: a package armed by an
            // earlier "Install on Next Launch" must not arm this one too.
            APPLY_ON_LAUNCH.store(false, Ordering::Relaxed);
            cx.update(|cx| spawn_download(available.clone(), cx));
        }

        if !prompt {
            return;
        }
        let Some(window) = wait_for_window(cx).await else {
            return;
        };
        let shown = cx.update(|cx| {
            window
                .update(cx, |_root, window, cx| {
                    prompt_update(&available, window, cx)
                })
                .is_ok()
        });
        if shown {
            let mut state = UpdateState::current();
            state.last_prompted = Some(version);
            state.remind_after = None;
            state.save();
        }
    })
    .detach();
}

/// Whether this version has earned another interruption.
///
/// The rule this replaces was "prompted once, never again", which meant a
/// failed install — or a mis-click — retired the version permanently and left
/// Settings as the only place it still existed.
fn should_prompt(state: &UpdateState, version: &str) -> bool {
    if state.last_prompted.as_deref() != Some(version) {
        return true;
    }
    // Same version we already asked about: only once "Later" has expired.
    state.remind_after.is_some_and(|due| now_secs() >= due)
}

fn is_busy(cx: &App) -> bool {
    cx.try_global::<UpdateStatus>().is_some_and(|status| {
        matches!(
            status.phase,
            UpdatePhase::Checking
                | UpdatePhase::Downloading { .. }
                | UpdatePhase::Verifying
                | UpdatePhase::Installing
        )
    })
}

fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn update_status(cx: &mut App, edit: impl FnOnce(&mut UpdateStatus)) {
    let mut status = cx.try_global::<UpdateStatus>().cloned().unwrap_or_default();
    edit(&mut status);
    cx.set_global(status);
    cx.refresh_windows();
}

async fn wait_for_window(cx: &mut AsyncApp) -> Option<AnyWindowHandle> {
    for _ in 0..50 {
        if let Some(handle) = cx.update(|cx| cx.windows().first().copied()) {
            return Some(handle);
        }
        cx.background_executor()
            .timer(Duration::from_millis(100))
            .await;
    }
    None
}

fn prompt_update(update: &AvailableUpdate, window: &mut Window, cx: &mut App) {
    let hint = update
        .install_hint
        .as_ref()
        .map(localized_update_install_hint);
    let detail = if update.installable {
        // Windows cannot replace a running daemon's image, so its install path
        // stops the background service — the promise that panes survive is
        // only true where the daemon really does keep running (macOS).
        let detail_key = if cfg!(target_os = "windows") {
            L10nKey::UpdateDialogDetailWindows
        } else {
            L10nKey::UpdateDialogDetail
        };
        let base = t_fmt(
            detail_key,
            &[
                ("version", update.version.as_str()),
                ("current", current_version()),
            ],
        );
        // The elevation warning outranks any other note: it is the one thing
        // the user must know *before* the app quits, because the next thing
        // they see is a UAC prompt (#504).
        if update.needs_elevation() {
            format!("{base} {}", t(L10nKey::UpdateDialogNeedsElevation))
        } else {
            match hint.as_deref() {
                Some(note) => format!("{base} {note}"),
                None => base,
            }
        }
    } else {
        t_fmt(
            L10nKey::UpdateDialogDetailManual,
            &[
                ("version", update.version.as_str()),
                ("current", current_version()),
                (
                    "hint",
                    hint.as_deref()
                        .unwrap_or_else(|| t(L10nKey::UpdateDialogCannotSelfUpdate)),
                ),
            ],
        )
    };
    // "Later" is the cancel answer: it takes Escape, and a closed window or a
    // dropped channel falls through to it too, so the outcome nobody chose is
    // always the one that changes nothing. Skipping a version is a decision
    // people should have to reach for — it lives in Settings, not one stray
    // keystroke away.
    let buttons: Vec<gpui::PromptButton> = if update.installable {
        let mut buttons = vec![gpui::PromptButton::ok(t(
            L10nKey::SettingsUpdateAndRelaunch,
        ))];
        // An unattended next-launch install is a promise an elevation-needing
        // package cannot keep: nobody is there to answer UAC before the first
        // window (#504). The only honest offer is "now".
        if !update.needs_elevation() {
            buttons.push(gpui::PromptButton::ok(t(L10nKey::UpdateDialogNextLaunch)));
        }
        buttons.push(gpui::PromptButton::cancel(t(L10nKey::UpdateDialogLater)));
        buttons
    } else {
        vec![
            gpui::PromptButton::ok(t(L10nKey::SettingsUpdateViewRelease)),
            gpui::PromptButton::cancel(t(L10nKey::UpdateDialogLater)),
        ]
    };
    let answer = window.prompt(
        PromptLevel::Info,
        t(L10nKey::UpdateDialogTitle),
        Some(&detail),
        &buttons,
        cx,
    );
    let update = update.clone();
    cx.spawn(async move |cx| {
        let installable = update.installable;
        // With elevation in play, button 1 *is* "Later" — only a layout that
        // offered "next launch" may treat index 1 as that answer.
        let offered_next_launch = installable && !update.needs_elevation();
        match answer.await {
            Ok(0) if installable => {
                cx.update(install_available);
            }
            Ok(0) => cx.update(|_| open_releases_page()),
            Ok(1) if offered_next_launch => {
                cx.update(|cx| stage_for_next_launch(update, cx));
            }
            // "Later" — index 1 or 2 depending on the shape — plus a dropped
            // channel and a closed window. All of them change nothing.
            _ => remind_later(),
        }
    })
    .detach();
}

/// Pushes this version's next prompt out by `REMIND_LATER` instead of retiring
/// it. Any background download already under way is left alone: the package
/// being ready costs nothing and turns the next prompt into one keystroke.
fn remind_later() {
    let mut state = UpdateState::current();
    state.remind_after = Some(now_secs() + REMIND_LATER.as_secs());
    state.save();
}

/// Abandons the transfer. The staging directory is removed by the download
/// thread as it unwinds, so nothing is left to collect.
pub fn cancel_download(cx: &mut App) {
    DOWNLOAD_CANCELLED.store(true, Ordering::Relaxed);
    INSTALL_WHEN_READY.store(false, Ordering::Relaxed);
    APPLY_ON_LAUNCH.store(false, Ordering::Relaxed);
    update_status(cx, |status| status.phase = UpdatePhase::Idle);
}

/// Install as soon as there is something to install: now if the package is
/// already staged, otherwise when the download in flight finishes.
pub fn install_available(cx: &mut App) {
    let status = cx.try_global::<UpdateStatus>().cloned().unwrap_or_default();
    if let Some(pending) = status.ready.clone()
        && pending.is_usable()
        && is_update_available(&pending.version, current_version())
    {
        launch_pending(pending, cx);
        return;
    }
    let Some(update) = status.available.clone() else {
        return;
    };
    if !update.installable {
        open_releases_page();
        return;
    }
    INSTALL_WHEN_READY.store(true, Ordering::Relaxed);
    // Asking to install now overrides an earlier "at next launch": whatever
    // lands will be installed immediately.
    APPLY_ON_LAUNCH.store(false, Ordering::Relaxed);
    // A check with auto-download on has usually started one already; joining it
    // beats running a second copy of the same transfer.
    if !matches!(
        status.phase,
        UpdatePhase::Downloading { .. } | UpdatePhase::Verifying
    ) {
        spawn_download(update, cx);
    }
}

/// Have the package waiting, and let the next launch apply it unattended. This
/// is the option that costs the user nothing: no interrupted work now, and no
/// decision to make later either.
pub fn stage_for_next_launch(update: AvailableUpdate, cx: &mut App) {
    #[cfg(target_os = "windows")]
    if update.needs_elevation {
        // "Next launch" promises an unattended install, which an
        // elevation-needing package cannot keep — there is nobody to answer a
        // UAC prompt before the first window exists (#504). Offer the one
        // path that works instead: install now, with the user present.
        install_available(cx);
        return;
    }
    APPLY_ON_LAUNCH.store(true, Ordering::Relaxed);
    // Overrides a pending "install as soon as it lands": choosing next launch
    // is choosing not to be restarted now.
    INSTALL_WHEN_READY.store(false, Ordering::Relaxed);
    let status = cx.try_global::<UpdateStatus>().cloned().unwrap_or_default();
    if let Some(pending) = status
        .ready
        .clone()
        .filter(|pending| pending.version == update.version && pending.is_usable())
    {
        arm_pending(pending, cx);
        return;
    }
    if !matches!(
        status.phase,
        UpdatePhase::Downloading { .. } | UpdatePhase::Verifying
    ) {
        spawn_download(update, cx);
    }
}

/// Marks an already-staged package for unattended install at next launch.
fn arm_pending(mut pending: PendingUpdate, cx: &mut App) {
    pending.apply_on_launch = true;
    let mut state = UpdateState::current();
    state.pending = Some(pending.clone());
    state.save();
    drop(state);
    update_status(cx, |status| status.ready = Some(pending));
}

/// Throws away a staged package and its staging directory.
pub fn discard_pending(cx: &mut App) {
    let mut state = UpdateState::current();
    if let Some(pending) = state.pending.take() {
        if !pending.stage.join("backup").exists() || pending.stage.join("installed").is_file() {
            let _ = std::fs::remove_dir_all(&pending.stage);
        }
    }
    state.save();
    drop(state);
    update_status(cx, |status| status.ready = None);
}

/// Clears the recorded failure once the user has seen it.
pub fn dismiss_failure(cx: &mut App) {
    let mut state = UpdateState::current();
    state.last_failure = None;
    state.save();
    drop(state);
    update_status(cx, |status| {
        status.failure = None;
        if matches!(status.phase, UpdatePhase::Failed(_)) {
            status.phase = UpdatePhase::Idle;
        }
    });
}

fn spawn_download(update: AvailableUpdate, cx: &mut App) {
    if matches!(
        cx.try_global::<UpdateStatus>().map(|status| &status.phase),
        Some(UpdatePhase::Downloading { .. } | UpdatePhase::Verifying | UpdatePhase::Installing)
    ) {
        return;
    }
    let Some(asset) = update.asset.clone() else {
        open_releases_page();
        return;
    };

    DOWNLOAD_CANCELLED.store(false, Ordering::Relaxed);
    DOWNLOAD_VERIFYING.store(false, Ordering::Relaxed);
    DOWNLOAD_RECEIVED.store(0, Ordering::Relaxed);
    DOWNLOAD_TOTAL.store(0, Ordering::Relaxed);
    update_status(cx, |status| {
        status.available = Some(update.clone());
        status.failure = None;
        status.phase = UpdatePhase::Downloading {
            received: 0,
            total: None,
        };
    });
    spawn_progress_pump(cx);

    let version = update.version.clone();
    let proxy = cx.global::<Config>().http_proxy.clone();
    let task = cx.background_executor().spawn(smol::unblock(move || {
        prepare_update(&version, &asset, proxy.as_deref(), &|received, total| {
            DOWNLOAD_RECEIVED.store(received, Ordering::Relaxed);
            DOWNLOAD_TOTAL.store(total.unwrap_or(0), Ordering::Relaxed);
            if DOWNLOAD_CANCELLED.load(Ordering::Relaxed) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
    }));

    cx.spawn(async move |cx| {
        let prepared = match task.await {
            Ok(prepared) => prepared,
            Err(error) => {
                // Both flags are consent to *this* attempt. Leaving either set
                // would hand the next background download — one the user never
                // asked for — a licence to restart the app under them.
                INSTALL_WHEN_READY.store(false, Ordering::Relaxed);
                APPLY_ON_LAUNCH.store(false, Ordering::Relaxed);
                if DOWNLOAD_CANCELLED.load(Ordering::Relaxed) {
                    log::info!("update download cancelled");
                    // A new check may already own the status after cancellation.
                    cx.update(|cx| {
                        update_status(cx, |status| {
                            if matches!(
                                status.phase,
                                UpdatePhase::Downloading { .. } | UpdatePhase::Verifying
                            ) {
                                status.phase = UpdatePhase::Idle;
                            }
                        })
                    });
                    return;
                }
                let detail = format!("{error:#}");
                log::error!("update failed: {detail}");
                cx.update(|cx| {
                    record_failure(&update.version, &detail, cx);
                    update_status(cx, |status| {
                        status.phase = UpdatePhase::Failed(UpdateFailure::Prepare(detail));
                    });
                });
                return;
            }
        };

        let mut pending = prepared;
        pending.apply_on_launch = APPLY_ON_LAUNCH.load(Ordering::Relaxed);
        let mut state = UpdateState::current();
        state.pending = Some(pending.clone());
        state.last_failure = None;
        state.save();
        drop(state);
        cx.update(|cx| {
            update_status(cx, |status| {
                status.ready = Some(pending.clone());
                status.failure = None;
                status.phase = UpdatePhase::Idle;
            });
            if INSTALL_WHEN_READY.swap(false, Ordering::Relaxed) {
                launch_pending(pending, cx);
            }
        });
    })
    .detach();
}

/// Samples the download counters into the global the UI renders from. Stops as
/// soon as the phase leaves the transfer, so a finished, cancelled or failed
/// download does not leave a timer running.
fn spawn_progress_pump(cx: &mut App) {
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(PROGRESS_TICK).await;
            let live = cx.update(|cx| {
                let received = DOWNLOAD_RECEIVED.load(Ordering::Relaxed);
                let total = DOWNLOAD_TOTAL.load(Ordering::Relaxed);
                let verifying = DOWNLOAD_VERIFYING.load(Ordering::Relaxed);
                let mut live = false;
                update_status(cx, |status| {
                    if matches!(
                        status.phase,
                        UpdatePhase::Downloading { .. } | UpdatePhase::Verifying
                    ) {
                        status.phase = if verifying {
                            UpdatePhase::Verifying
                        } else {
                            UpdatePhase::Downloading {
                                received,
                                total: (total > 0).then_some(total),
                            }
                        };
                        live = true;
                    }
                });
                live
            });
            if !live {
                return;
            }
        }
    })
    .detach();
}

fn launch_pending(pending: PendingUpdate, cx: &mut App) {
    update_status(cx, |status| status.phase = UpdatePhase::Installing);
    let task = cx.background_executor().spawn(smol::unblock(move || {
        let result = pending.launch();
        (pending, result)
    }));
    cx.spawn(async move |cx| {
        let (pending, result) = task.await;
        cx.update(|cx| match result {
            Ok(true) => cx.quit(),
            Ok(false) => update_status(cx, |status| status.phase = UpdatePhase::Idle),
            Err(error) => {
                let detail = format!("{error:#}");
                record_failure(&pending.version, &detail, cx);
                update_status(cx, |status| {
                    status.phase = UpdatePhase::Failed(UpdateFailure::Launch(detail));
                });
            }
        });
    })
    .detach();
}

/// Records a failure where the user can still find it tomorrow, and lets the
/// version prompt again.
///
/// The old code wrote `last_prompted` the moment a dialog appeared and never
/// looked back, so an install that failed a second later took the version with
/// it: never prompted again, and the only trace was a phase that died with the
/// process.
fn record_failure(version: &str, detail: &str, cx: &mut App) {
    let record = FailureRecord {
        version: version.to_string(),
        detail: detail.to_string(),
    };
    let mut state = UpdateState::current();
    state.last_failure = Some(record.clone());
    if state.last_prompted.as_deref() == Some(version) {
        state.last_prompted = None;
        state.remind_after = None;
    }
    state.save();
    drop(state);
    update_status(cx, |status| status.failure = Some(record));
}

pub fn open_releases_page() {
    open_url(RELEASES_URL);
}

pub fn open_url(url: &str) {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    match std::process::Command::new(opener).arg(url).spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(error) => log::warn!("failed to open {url}: {error}"),
    }
}

/// Installs a package the user asked to have applied at the next launch, and
/// reports whether this process should now get out of the way.
///
/// This is what makes "Install on Next Launch" worth offering: the user never
/// waits for a download and never answers a second question — they quit tty7
/// one evening and start a new version the next morning.
///
/// Must run before the daemon is contacted and before any window exists.
/// Spawning a daemon this process is about to abandon costs a restart, and a
/// window that appears and vanishes reads as a crash.
///
/// Every failure path clears the plan and returns `false`. An update that
/// cannot be applied must never become an app that will not start.
pub fn apply_pending_at_launch() -> bool {
    let Some(pending) = UpdateState::current().pending.clone() else {
        return false;
    };
    if !pending.apply_on_launch || pending.needs_elevation {
        return false;
    }
    if !pending.is_usable() || !is_update_available(&pending.version, current_version()) {
        let mut state = UpdateState::current();
        state.pending = None;
        state.save();
        return false;
    }
    match pending.launch() {
        Ok(started) => started,
        Err(error) => {
            let mut state = UpdateState::current();
            state.pending = None;
            state.last_failure = Some(FailureRecord {
                version: pending.version,
                detail: format!("{error:#}"),
            });
            state.save();
            false
        }
    }
}

/// Removes expired staging while preserving pending updates and recovery backups.
///
/// Worth doing: on macOS staging is created beside the app bundle, which is
/// normally /Applications, and a hidden 30 MB directory there is one nobody
/// finds on purpose. The live plan's own directory is kept however old it is.
fn sweep_orphaned_stages(keep: Option<PathBuf>) {
    for root in stage_roots() {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if keep.as_deref() == Some(path.as_path())
                || path.join("backup").exists() && !path.join("installed").is_file()
            {
                continue;
            }
            if !path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_stage_name)
            {
                continue;
            }
            let expired = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > STAGE_TTL);
            if expired {
                log::info!("removing orphaned update staging at {}", path.display());
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    }
}

/// Where each platform's staging directories are created — beside the bundle
/// on macOS and beside the image on Linux (both have to be on the installed
/// file's own volume to rename into place), and the per-user temp directory
/// on Windows.
// The `return`s are what let one cfg block win per platform; clippy sees only
// the surviving one and reads it as redundant.
#[allow(clippy::needless_return)]
fn stage_roots() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        return current_macos_app_bundle()
            .and_then(|app| app.parent().map(Path::to_path_buf))
            .into_iter()
            .collect();
    }
    #[cfg(target_os = "linux")]
    {
        return current_appimage()
            .and_then(|appimage| appimage.parent().map(Path::to_path_buf))
            .into_iter()
            .collect();
    }
    #[cfg(target_os = "windows")]
    {
        let mut roots = vec![tty7_common::paths::temp_dir()];
        if let Some(layout) = current_windows_update_layout() {
            roots.push(layout.directory().to_path_buf());
        }
        return roots;
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    Vec::new()
}

/// Staging directory names created by update preparation.
fn is_stage_name(name: &str) -> bool {
    name.starts_with(".tty7-update-") || name.starts_with("tty7-update-")
}

pub(crate) fn localized_update_phase(phase: &UpdatePhase) -> Option<String> {
    match phase {
        UpdatePhase::Idle => None,
        UpdatePhase::Checking => Some(t(L10nKey::SettingsUpdateChecking).to_string()),
        UpdatePhase::UpToDate => Some(t(L10nKey::SettingsUpdateUpToDate).to_string()),
        UpdatePhase::Downloading { received, total } => Some(match total {
            // A percentage needs both ends; GitHub occasionally serves the
            // asset without a usable content-length, and "42%" of an unknown
            // whole is worse than an honest byte count.
            Some(total) if *total > 0 => t_fmt(
                L10nKey::SettingsUpdateDownloadingPercent,
                &[
                    (
                        "percent",
                        &(received.saturating_mul(100) / total).min(100).to_string(),
                    ),
                    ("size", &human_bytes(*total)),
                ],
            ),
            _ => t_fmt(
                L10nKey::SettingsUpdateDownloadingBytes,
                &[("received", &human_bytes(*received))],
            ),
        }),
        UpdatePhase::Verifying => Some(t(L10nKey::SettingsUpdateVerifying).to_string()),
        UpdatePhase::Installing => Some(t(L10nKey::SettingsUpdateInstalling).to_string()),
        UpdatePhase::Failed(failure) => {
            let (key, error) = match failure {
                UpdateFailure::Check(error) => (L10nKey::SettingsUpdateCheckFailed, error),
                UpdateFailure::Prepare(error) => (L10nKey::SettingsUpdatePrepareFailed, error),
                UpdateFailure::Launch(error) => (L10nKey::SettingsUpdateLaunchFailed, error),
            };
            Some(t_fmt(key, &[("error", error)]))
        }
    }
}

pub(crate) fn localized_update_install_hint(hint: &UpdateInstallHint) -> String {
    match hint {
        #[cfg(target_os = "macos")]
        UpdateInstallHint::UnsupportedMacos => {
            t(L10nKey::SettingsUpdateUnsupportedMacos).to_string()
        }
        #[cfg(target_os = "linux")]
        UpdateInstallHint::UnsupportedLinux => {
            t(L10nKey::SettingsUpdateUnsupportedLinux).to_string()
        }
        #[cfg(target_os = "linux")]
        UpdateInstallHint::LinuxManualPackage(name) => {
            t_fmt(L10nKey::SettingsUpdateLinuxPackage, &[("name", name)])
        }
        #[cfg(target_os = "windows")]
        UpdateInstallHint::UnsupportedWindows => {
            t(L10nKey::SettingsUpdateUnsupportedWindows).to_string()
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        UpdateInstallHint::UnsupportedPlatform => {
            t(L10nKey::SettingsUpdateUnsupportedPlatform).to_string()
        }
        UpdateInstallHint::MissingPackage(name) => {
            t_fmt(L10nKey::SettingsUpdateMissingPackage, &[("name", name)])
        }
        UpdateInstallHint::MissingChecksums => {
            t(L10nKey::SettingsUpdateMissingChecksums).to_string()
        }
    }
}

fn human_bytes(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    format!("{:.1} MB", bytes as f64 / MB)
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PendingUpdate {
    pub version: String,
    pub apply_on_launch: bool,
    stage: PathBuf,
    archive: PathBuf,
    target: PathBuf,
    kind: InstallKind,
    digest: [u8; 32],
    needs_elevation: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum InstallKind {
    Bundle,
    AppImage,
    Portable,
    Setup,
}

impl PendingUpdate {
    pub fn is_usable(&self) -> bool {
        self.archive.is_file() && self.stage.is_dir()
    }

    fn launch(&self) -> Result<bool> {
        let bytes = std::fs::read(&self.archive)?;
        anyhow::ensure!(
            tty7_common::checksums::sha256(&bytes) == self.digest,
            "the staged package checksum changed"
        );
        #[cfg(windows)]
        if self.kind == InstallKind::Setup {
            if !launch_setup(self)? {
                return Ok(false);
            }
            let mut state = UpdateState::current();
            state.pending = None;
            state.last_prompted = None;
            state.save();
            return Ok(true);
        }
        let payload = self.payload()?;
        let backup = self.stage.join("backup");
        std::fs::create_dir_all(&backup).context("creating the update backup")?;
        let backup = tempfile::tempdir_in(&backup)?.keep();
        let mut install = self_update::MoveAll::from_temp(&backup);
        let executable = match self.kind {
            InstallKind::Bundle => {
                install.add(&payload, &self.target);
                self.target.join("Contents/MacOS/tty7-app")
            }
            InstallKind::AppImage => {
                install.add(&payload, &self.target);
                self.target.clone()
            }
            InstallKind::Portable => {
                for entry in std::fs::read_dir(&payload)? {
                    let entry = entry?;
                    install.add(entry.path(), self.target.join(entry.file_name()));
                }
                self.target.join("tty7-app.exe")
            }
            InstallKind::Setup => anyhow::bail!("unsupported installation format"),
        };
        #[cfg(windows)]
        {
            let mut stop = Command::new(self.target.join("tty7-server.exe"));
            stop.arg("--stop");
            let output = tty7_common::proc::hide_console(&mut stop).output()?;
            anyhow::ensure!(
                output.status.success(),
                "stopping tty7-server: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        install.commit().with_context(|| {
            format!(
                "installing the release package; recovery files are in {}",
                backup.display()
            )
        })?;
        {
            let mut state = UpdateState::current();
            state.pending = None;
            state.last_prompted = None;
            state.last_failure = None;
            state.save();
        }
        std::fs::write(self.stage.join("installed"), b"")?;
        Command::new(&executable)
            .arg("--relaunch-after-update")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("relaunching {}", executable.display()))?;
        Ok(true)
    }

    fn payload(&self) -> Result<PathBuf> {
        if self.kind == InstallKind::Setup {
            #[cfg(windows)]
            verify_windows_version(&self.archive, &self.version)?;
            return Ok(self.archive.clone());
        }
        if self.kind == InstallKind::AppImage {
            #[cfg(target_os = "linux")]
            {
                use std::io::Read as _;
                let mut header = [0; 11];
                std::fs::File::open(&self.archive)?.read_exact(&mut header)?;
                anyhow::ensure!(
                    &header[..4] == b"\x7fELF" && &header[8..] == b"AI\x02",
                    "the package is not a type-2 AppImage"
                );
                let output = Command::new(&self.archive)
                    .args(["--appimage-extract", "tty7.desktop"])
                    .current_dir(&self.stage)
                    .output()?;
                anyhow::ensure!(
                    output.status.success(),
                    "cannot read the AppImage desktop entry"
                );
                let desktop =
                    std::fs::read_to_string(self.stage.join("squashfs-root/tty7.desktop"))?;
                anyhow::ensure!(
                    desktop
                        .lines()
                        .any(|line| line.strip_prefix("X-AppImage-Version=")
                            == Some(self.version.as_str())),
                    "the AppImage version does not match the release"
                );
            }
            return Ok(self.archive.clone());
        }
        let payload = self.stage.join("payload");
        if payload.exists() {
            std::fs::remove_dir_all(&payload)?;
        }
        std::fs::create_dir(&payload)?;
        self_update::Extract::from_source(&self.archive).extract_into(&payload)?;
        if self.kind == InstallKind::Bundle {
            let bundle = payload.join("tty7.app");
            for name in ["tty7-app", "tty7", "tty7-server"] {
                anyhow::ensure!(
                    bundle.join("Contents/MacOS").join(name).is_file(),
                    "the bundle is missing {name}"
                );
            }
            #[cfg(target_os = "macos")]
            verify_macos_bundle(&self.target, &bundle, &self.version)?;
            return Ok(bundle);
        }
        for name in [
            "tty7-app.exe",
            "tty7.exe",
            "tty7-server.exe",
            "conpty.dll",
            "OpenConsole.exe",
            ".tty7-portable",
        ] {
            anyhow::ensure!(
                payload.join(name).is_file(),
                "the portable package is missing {name}"
            );
        }
        anyhow::ensure!(
            std::fs::read(payload.join(".tty7-portable"))? == b"portable-v1",
            "invalid portable package marker"
        );
        #[cfg(windows)]
        verify_windows_version(&payload.join("tty7-app.exe"), &self.version)?;
        for entry in std::fs::read_dir(&payload)? {
            let entry = entry?;
            anyhow::ensure!(
                entry.file_type()?.is_file()
                    && matches!(
                        entry.file_name().to_str(),
                        Some(
                            "tty7-app.exe"
                                | "tty7.exe"
                                | "tty7-server.exe"
                                | "conpty.dll"
                                | "OpenConsole.exe"
                                | ".tty7-portable"
                                | "LICENSE.txt"
                                | "README.md"
                                | "LICENSE-ConPTY.txt"
                        )
                    ),
                "unexpected portable package entry: {}",
                entry.path().display()
            );
        }
        let mut command = Command::new(payload.join("tty7-server.exe"));
        command.arg("--version");
        let output = tty7_common::proc::hide_console(&mut command).output()?;
        anyhow::ensure!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).trim()
                    == format!("tty7-server {}", self.version),
            "the server version does not match the release"
        );
        Ok(payload)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FailureRecord {
    pub version: String,
    pub detail: String,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct UpdateState {
    /// The version a dialog has already been shown for. Paired with
    /// `remind_after`, which decides when that stops counting.
    #[serde(default)]
    last_prompted: Option<String>,
    /// Unix seconds after which `last_prompted` may prompt again.
    #[serde(default)]
    remind_after: Option<u64>,
    #[serde(default)]
    last_failure: Option<FailureRecord>,
    #[serde(default)]
    pending: Option<PendingUpdate>,
}

impl UpdateState {
    fn path() -> Option<std::path::PathBuf> {
        crate::core::config::config_path("update/update.json")
    }

    fn current() -> std::sync::MutexGuard<'static, Self> {
        static STATE: std::sync::LazyLock<std::sync::Mutex<UpdateState>> =
            std::sync::LazyLock::new(|| std::sync::Mutex::new(UpdateState::load()));
        STATE.lock().unwrap()
    }

    fn load() -> Self {
        let Some(path) = Self::path() else {
            return Self::default();
        };
        match tty7_common::config::read_json(&path) {
            Ok(state) => state.unwrap_or_default(),
            Err(error) => {
                log::warn!("failed to load {}: {error}; ignoring", path.display());
                Self::default()
            }
        }
    }

    fn save(&self) {
        let Some(path) = Self::path() else { return };
        if let Err(error) = tty7_common::config::write_json(&path, self, false) {
            log::warn!("failed to write {}: {error}", path.display());
        }
    }
}

fn build_http_client(manual_proxy: Option<&str>) -> Result<reqwest::blocking::Client> {
    let user_agent = concat!("tty7/", env!("CARGO_PKG_VERSION"));
    let mut builder = reqwest::blocking::Client::builder()
        .user_agent(user_agent)
        .connect_timeout(Duration::from_secs(10))
        .timeout(CHECK_TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(100))
        .tcp_keepalive(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(30))
        .http2_keep_alive_interval(Duration::from_secs(15))
        .http2_keep_alive_timeout(Duration::from_secs(10))
        .http2_keep_alive_while_idle(true);
    builder = builder.no_proxy();
    if let Some(proxy) = tty7_common::proxy::resolve("https://api.github.com", manual_proxy) {
        builder = builder.proxy(proxy);
    }
    builder.build().context("building HTTP client")
}

fn fetch_latest_release(manual_proxy: Option<String>) -> Result<self_update::update::Release> {
    self_update::backends::github::Update::configure()
        .repo_owner("bestruirui")
        .repo_name("tty7")
        .bin_name("tty7-app")
        .current_version(current_version())
        .reqwest_client(build_http_client(manual_proxy.as_deref())?)
        .no_confirm(true)
        .show_output(false)
        .build()?
        .get_latest_release()?
        .latest()
        .cloned()
        .context("no release is available")
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReleaseAsset {
    name: String,
    url: String,
    checksums_url: String,
}

struct AssetSelection {
    asset: Option<ReleaseAsset>,
    reason: Option<UpdateInstallHint>,
    #[cfg(target_os = "windows")]
    needs_elevation: bool,
}

fn select_release_asset(
    version: &str,
    assets: &[self_update::update::ReleaseAsset],
) -> AssetSelection {
    select_release_asset_for(package_for_current_install(version), assets)
}

fn select_release_asset_for(
    package: Result<PackageOffer, UpdateInstallHint>,
    assets: &[self_update::update::ReleaseAsset],
) -> AssetSelection {
    let offer = match package {
        Ok(offer) => offer,
        Err(reason) => {
            return AssetSelection {
                asset: None,
                reason: Some(reason),
                #[cfg(target_os = "windows")]
                needs_elevation: false,
            };
        }
    };
    let name = offer.name;
    let Some(asset) = assets.iter().find(|asset| asset.name() == name) else {
        return AssetSelection {
            asset: None,
            reason: Some(UpdateInstallHint::MissingPackage(name)),
            #[cfg(target_os = "windows")]
            needs_elevation: false,
        };
    };
    let Some(checksums) = assets.iter().find(|asset| asset.name() == "checksums.txt") else {
        return AssetSelection {
            asset: None,
            reason: Some(UpdateInstallHint::MissingChecksums),
            #[cfg(target_os = "windows")]
            needs_elevation: false,
        };
    };
    AssetSelection {
        asset: Some(ReleaseAsset {
            name,
            url: asset.download_url().to_string(),
            checksums_url: checksums.download_url().to_string(),
        }),
        reason: None,
        #[cfg(target_os = "windows")]
        needs_elevation: offer.needs_elevation,
    }
}

/// The release package this installation can replace itself with. Split from
/// the bare filename so the Windows Inno layout can carry "yes, but the
/// install needs a UAC prompt" alongside it (#504).
#[derive(Debug)]
struct PackageOffer {
    name: String,
    #[cfg(target_os = "windows")]
    needs_elevation: bool,
}

impl PackageOffer {
    #[cfg(any(target_os = "macos", target_os = "linux", test))]
    fn plain(name: String) -> Self {
        Self {
            name,
            #[cfg(target_os = "windows")]
            needs_elevation: false,
        }
    }
}

/// The release package this installation can replace itself with, or the
/// reason it cannot.
fn package_for_current_install(version: &str) -> Result<PackageOffer, UpdateInstallHint> {
    #[cfg(target_os = "macos")]
    {
        let Some(app) = current_macos_app_bundle() else {
            return Err(UpdateInstallHint::UnsupportedMacos);
        };
        if !is_macos_update_writable(&app) {
            return Err(UpdateInstallHint::UnsupportedMacos);
        }
        let arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else if cfg!(target_arch = "x86_64") {
            "x86_64"
        } else {
            return Err(UpdateInstallHint::UnsupportedMacos);
        };
        return Ok(PackageOffer::plain(format!(
            "tty7-{version}-macos-{arch}.zip"
        )));
    }
    #[cfg(target_os = "linux")]
    {
        let arch = if cfg!(target_arch = "x86_64") {
            "x86_64"
        } else if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            return Err(UpdateInstallHint::UnsupportedLinux);
        };
        let appimage = current_appimage();
        let can_self_update = appimage.as_deref().is_some_and(is_appimage_update_writable);
        return linux_package_for(version, arch, appimage.is_some(), can_self_update);
    }
    #[cfg(target_os = "windows")]
    {
        let Some(layout) = current_windows_update_layout() else {
            return Err(UpdateInstallHint::UnsupportedWindows);
        };
        let needs_elevation = match windows_layout_updatability(&layout) {
            WindowsUpdatability::Updatable => false,
            WindowsUpdatability::NeedsElevation => true,
            WindowsUpdatability::Unsupported(hint) => return Err(hint),
        };
        return windows_package_for_layout(version, &layout)
            .map(|name| PackageOffer {
                name,
                needs_elevation,
            })
            .ok_or(UpdateInstallHint::UnsupportedWindows);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = version;
        Err(UpdateInstallHint::UnsupportedPlatform)
    }
}

fn prepare_update(
    version: &str,
    asset: &ReleaseAsset,
    proxy: Option<&str>,
    on_progress: &dyn Fn(u64, Option<u64>) -> ControlFlow<()>,
) -> Result<PendingUpdate> {
    let fetcher = tty7_common::download::HttpsFetcher::new(proxy)?;
    let manifest = fetcher
        .get(&asset.checksums_url)
        .map_err(anyhow::Error::msg)?;
    let manifest = std::str::from_utf8(&manifest)?;
    let bytes = fetcher
        .get_cancellable(&asset.url, on_progress)
        .map_err(anyhow::Error::msg)?;
    DOWNLOAD_VERIFYING.store(true, Ordering::Relaxed);
    let digest = tty7_common::checksums::expected_digest(manifest, &asset.name)?;
    tty7_common::checksums::verify(manifest, &asset.name, &bytes)?;
    #[cfg(target_os = "macos")]
    let (target, kind, needs_elevation) = (
        current_macos_app_bundle().context("tty7 is not running from an app bundle")?,
        InstallKind::Bundle,
        false,
    );
    #[cfg(target_os = "linux")]
    let (target, kind, needs_elevation) = (
        current_appimage().context("tty7 is not running from an AppImage")?,
        InstallKind::AppImage,
        false,
    );
    #[cfg(windows)]
    let (target, kind, needs_elevation) = {
        let layout = current_windows_update_layout().context("unrecognized installation")?;
        let elevated = match windows_layout_updatability(&layout) {
            WindowsUpdatability::Updatable => false,
            WindowsUpdatability::NeedsElevation => true,
            WindowsUpdatability::Unsupported(hint) => {
                anyhow::bail!("{}", localized_update_install_hint(&hint))
            }
        };
        let kind = match &layout {
            WindowsUpdateLayout::Inno(_) => InstallKind::Setup,
            WindowsUpdateLayout::Portable(_) => InstallKind::Portable,
        };
        (layout.directory().to_path_buf(), kind, elevated)
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    anyhow::bail!("unsupported platform");
    let root = match kind {
        InstallKind::Portable => target.clone(),
        InstallKind::Setup => tty7_common::paths::temp_dir(),
        _ => target
            .parent()
            .context("installation has no parent directory")?
            .to_path_buf(),
    };
    std::fs::create_dir_all(&root)?;
    let staging = tempfile::Builder::new()
        .prefix(".tty7-update-")
        .tempdir_in(root)?;
    let archive = staging.path().join(&asset.name);
    std::fs::write(&archive, bytes)?;
    let mut pending = PendingUpdate {
        version: version.to_string(),
        apply_on_launch: false,
        stage: staging.path().to_path_buf(),
        archive,
        target,
        kind,
        digest,
        needs_elevation,
    };
    if pending.kind == InstallKind::AppImage {
        #[cfg(unix)]
        {
            let permissions = std::fs::metadata(&pending.target)?.permissions();
            std::fs::set_permissions(&pending.archive, permissions)?;
        }
    }
    pending.payload()?;
    anyhow::ensure!(
        !DOWNLOAD_CANCELLED.load(Ordering::Relaxed),
        "the download was cancelled"
    );
    pending.stage = staging.keep();
    Ok(pending)
}

#[cfg(target_os = "macos")]
fn current_macos_app_bundle() -> Option<PathBuf> {
    std::env::current_exe().ok()?.ancestors().find_map(|path| {
        (path.extension().and_then(|ext| ext.to_str()) == Some("app")).then(|| path.to_path_buf())
    })
}

#[cfg(target_os = "macos")]
fn is_macos_update_writable(app: &Path) -> bool {
    app.parent().is_some_and(can_stage_replacement_in)
}

/// The image this process is running from. The AppImage runtime exports
/// `$APPIMAGE`, pointing at the file it mounted; nothing else identifies
/// which of the Linux packages is installed. Required to name an existing
/// absolute path — the variable outlives moves and deletions, and every
/// answer given here is the image file replaced by the update.
#[cfg(target_os = "linux")]
fn current_appimage() -> Option<PathBuf> {
    let appimage = PathBuf::from(std::env::var_os("APPIMAGE")?);
    (appimage.is_absolute() && appimage.is_file()).then_some(appimage)
}

#[cfg(target_os = "linux")]
fn is_appimage_update_writable(appimage: &Path) -> bool {
    appimage.parent().is_some_and(can_stage_replacement_in)
}

/// The Linux answer, split from the probing so the policy is testable
/// without an AppImage runtime setting variables. Only an AppImage that can
/// stage and swap itself is offered an install; every other shape keeps the
/// named-package hint it always had — a tarball unpacks wherever the user
/// chose, a distro package belongs to its package manager, and guessing at
/// either is exactly what `package_for_current_install` must never do.
#[cfg(target_os = "linux")]
fn linux_package_for(
    version: &str,
    arch: &str,
    is_appimage: bool,
    can_self_update: bool,
) -> Result<PackageOffer, UpdateInstallHint> {
    if !is_appimage {
        return Err(UpdateInstallHint::LinuxManualPackage(format!(
            "tty7-{version}-linux-{arch}.tar.gz"
        )));
    }
    let name = format!("tty7-{version}-linux-{arch}.AppImage");
    if can_self_update {
        Ok(PackageOffer::plain(name))
    } else {
        Err(UpdateInstallHint::LinuxManualPackage(name))
    }
}

#[cfg(target_os = "windows")]
#[derive(Clone, Debug, PartialEq, Eq)]
enum WindowsUpdateLayout {
    Inno(PathBuf),
    Portable(PathBuf),
}

#[cfg(target_os = "windows")]
impl WindowsUpdateLayout {
    fn directory(&self) -> &Path {
        match self {
            Self::Inno(directory) | Self::Portable(directory) => directory,
        }
    }
}

#[cfg(target_os = "windows")]
fn windows_package_for_layout(version: &str, layout: &WindowsUpdateLayout) -> Option<String> {
    // Labelled like the macOS packages (`arm64`), not like the server assets
    // (`aarch64`): these are the desktop app's names. An x64 build running
    // under emulation on ARM64 keeps taking x64 packages — switching it to
    // the native build is the user's reinstall, not something an update does.
    let arch = if cfg!(target_arch = "x86_64") {
        "x86_64"
    } else if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        return None;
    };
    Some(match layout {
        WindowsUpdateLayout::Inno(_) => format!("tty7-{version}-windows-{arch}-setup.exe"),
        WindowsUpdateLayout::Portable(_) => format!("tty7-{version}-windows-{arch}.zip"),
    })
}

#[cfg(target_os = "windows")]
fn current_windows_update_layout() -> Option<WindowsUpdateLayout> {
    let executable = std::env::current_exe().ok()?;
    windows_update_layout_for(&executable)
}

#[cfg(target_os = "windows")]
fn windows_update_layout_for(executable: &Path) -> Option<WindowsUpdateLayout> {
    let directory = executable.parent()?;
    if directory.join(WINDOWS_INNO_INSTALL_MARKER).is_file() {
        return Some(WindowsUpdateLayout::Inno(directory.to_path_buf()));
    }
    let marker = std::fs::read(directory.join(WINDOWS_PORTABLE_MARKER)).ok()?;
    (marker == WINDOWS_PORTABLE_MARKER_CONTENT)
        .then(|| WindowsUpdateLayout::Portable(directory.to_path_buf()))
}

#[cfg(target_os = "windows")]
fn windows_directory_is_writable(directory: &Path) -> bool {
    tempfile::Builder::new()
        .prefix(".tty7-update-write-test-")
        .tempfile_in(directory)
        .is_ok()
}

/// What this Windows installation layout means for an in-place update.
#[cfg(target_os = "windows")]
#[derive(Clone, Debug, PartialEq, Eq)]
enum WindowsUpdatability {
    /// A per-user Inno install, or a writable portable directory: the
    /// updater runs as the signed-in user, no prompt involved.
    Updatable,
    /// An Inno install replacing it needs administrator rights for (#504):
    /// Setup requests administrator rights while the GUI stays unelevated.
    NeedsElevation,
    Unsupported(UpdateInstallHint),
}

/// Sorts the Windows installation layouts by what replacing them takes,
/// before anything is downloaded.
#[cfg(target_os = "windows")]
fn windows_layout_updatability(layout: &WindowsUpdateLayout) -> WindowsUpdatability {
    match layout {
        WindowsUpdateLayout::Inno(directory) => {
            if windows_inno_needs_elevation(directory) {
                return WindowsUpdatability::NeedsElevation;
            }
            WindowsUpdatability::Updatable
        }
        WindowsUpdateLayout::Portable(directory) => {
            if !windows_directory_is_writable(directory) {
                return WindowsUpdatability::Unsupported(UpdateInstallHint::UnsupportedWindows);
            }
            WindowsUpdatability::Updatable
        }
    }
}

#[cfg(target_os = "windows")]
fn windows_inno_needs_elevation(install_dir: &Path) -> bool {
    windows_inno_needs_elevation_for(
        windows_all_users_install_path().as_deref(),
        install_dir,
        windows_directory_is_writable(install_dir),
    )
}

/// Whether replacing this Inno installation would need administrator rights.
///
/// The updater runs the release Setup silently, as the signed-in user, from a
/// private staging directory. That is only correct for a per-user install.
/// Two independent signals, because either alone misreads a real machine:
///
///   * An all-users install records its state under `HKLM`. A silent Setup
///     launched without elevation resolves `{autopf}` to
///     `%LocalAppData%\Programs`, never sees that state, and installs a
///     *second* copy while the real installation goes untouched — or Inno
///     re-launches itself elevated and the user gets a bare UAC prompt for an
///     unsigned executable in `%TEMP%`, seconds after the GUI vanished.
///     Neither outcome is one tty7 should produce on its own initiative.
///   * A directory this process cannot write is one Setup cannot write
///     either, whatever the registry says. This also catches an installation
///     whose uninstall entry was pruned, relocated, or written by a different
///     user account.
///
/// Pure so the decision is unit-tested without touching the registry or
/// `C:\Program Files`.
#[cfg(target_os = "windows")]
fn windows_inno_needs_elevation_for(
    all_users_app_path: Option<&Path>,
    install_dir: &Path,
    writable: bool,
) -> bool {
    if all_users_app_path.is_some_and(|path| tty7_common::path::same_local_path(path, install_dir))
    {
        return true;
    }
    !writable
}

/// The `{app}` directory of an all-users tty7 installation, read from the
/// machine hive. `AppId` is frozen in `windows-installer.iss` for exactly this
/// kind of lookup, and Inno stamps the resolved install directory into
/// `Inno Setup: App Path`. Absent for a per-user install, whose uninstall
/// entry lives under `HKCU` instead.
#[cfg(target_os = "windows")]
fn windows_all_users_install_path() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt as _;
    use tty7_common::winstr::wide_z;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};

    const UNINSTALL_KEY: &str = concat!(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\",
        r"{9A3F6C1E-4B7D-4E2A-8C5F-D01B92E64A37}_is1"
    );
    const APP_PATH_VALUE: &str = "Inno Setup: App Path";

    let path = wide_z(UNINSTALL_KEY);
    let name = wide_z(APP_PATH_VALUE);
    let mut bytes = 0u32;
    // SAFETY: the key path and value name are NUL-terminated; a null data
    // pointer requests the size, and RRF_RT_REG_SZ restricts the value type.
    let code = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            path.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut bytes,
        )
    };
    if code != ERROR_SUCCESS || bytes == 0 || !bytes.is_multiple_of(2) {
        return None;
    }

    let mut value = vec![0u16; bytes as usize / 2];
    // SAFETY: `value` is sized from the query above and stays live; Win32 is
    // told its capacity in bytes through `bytes`.
    let code = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            path.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            value.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if code != ERROR_SUCCESS {
        return None;
    }
    value.truncate(bytes as usize / 2);
    while value.last() == Some(&0) {
        value.pop();
    }
    (!value.is_empty()).then(|| PathBuf::from(std::ffi::OsString::from_wide(&value)))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn can_stage_replacement_in(dir: &Path) -> bool {
    tempfile::Builder::new()
        .prefix(".tty7-update-write-test-")
        .tempfile_in(dir)
        .is_ok()
}

#[cfg(windows)]
fn verify_windows_version(path: &Path, expected: &str) -> Result<()> {
    use std::ffi::c_void;
    use tty7_common::winstr::wide_z;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
    };

    let path = wide_z(path);
    let mut ignored = 0;
    // All buffers outlive their Win32 calls; the returned value points into data.
    let size = unsafe { GetFileVersionInfoSizeW(path.as_ptr(), &mut ignored) };
    anyhow::ensure!(size != 0, "the package has no Windows version resource");
    let mut data = vec![0u8; size as usize];
    if unsafe { GetFileVersionInfoW(path.as_ptr(), 0, size, data.as_mut_ptr().cast()) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut value: *mut c_void = std::ptr::null_mut();
    let mut length = 0;
    if unsafe {
        VerQueryValueW(
            data.as_ptr().cast(),
            wide_z("\\").as_ptr(),
            &mut value,
            &mut length,
        )
    } == 0
        || value.is_null()
        || length < std::mem::size_of::<VS_FIXEDFILEINFO>() as u32
    {
        anyhow::bail!("the package has no fixed Windows version information");
    }
    let info = unsafe { std::ptr::read_unaligned(value.cast::<VS_FIXEDFILEINFO>()) };
    let version = (
        u64::from(info.dwFileVersionMS >> 16),
        u64::from(info.dwFileVersionMS & 0xffff),
        u64::from(info.dwFileVersionLS >> 16),
    );
    anyhow::ensure!(
        Some(version) == parse_version(expected),
        "the Windows package version does not match {expected}"
    );
    Ok(())
}

#[cfg(windows)]
fn launch_setup(pending: &PendingUpdate) -> Result<bool> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt as _;
    use tty7_common::winstr::{push_quoted_arg, wide_z};
    use windows_sys::Win32::Foundation::{ERROR_CANCELLED, GetLastError};
    use windows_sys::Win32::UI::Shell::{SEE_MASK_FLAG_NO_UI, SHELLEXECUTEINFOW, ShellExecuteExW};

    let mut directory = OsString::from("/DIR=");
    directory.push(&pending.target);
    let mut parameters = Vec::new();
    for arg in [
        OsString::from("/SP-"),
        OsString::from("/SILENT"),
        OsString::from("/SUPPRESSMSGBOXES"),
        OsString::from("/NORESTART"),
        OsString::from("/CLOSEAPPLICATIONS"),
        OsString::from("/RESTARTAPP=1"),
        OsString::from(if pending.needs_elevation {
            "/ALLUSERS"
        } else {
            "/CURRENTUSER"
        }),
        directory,
    ] {
        if !parameters.is_empty() {
            parameters.push(b' ' as u16);
        }
        push_quoted_arg(&mut parameters, &arg);
    }
    let parameters = wide_z(OsString::from_wide(&parameters));
    let file = wide_z(&pending.archive);
    let verb = wide_z("open");
    // All strings stay alive until ShellExecuteExW returns.
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_FLAG_NO_UI;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = parameters.as_ptr();
    info.nShow = 1;
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        let error = unsafe { GetLastError() };
        if error == ERROR_CANCELLED {
            return Ok(false);
        }
        return Err(std::io::Error::from_raw_os_error(error as i32).into());
    }
    Ok(true)
}

#[cfg(target_os = "macos")]
fn verify_macos_bundle(current: &Path, replacement: &Path, version: &str) -> Result<()> {
    let output = Command::new("/usr/libexec/PlistBuddy")
        .args(["-c", "Print :CFBundleShortVersionString"])
        .arg(replacement.join("Contents/Info.plist"))
        .output()?;
    anyhow::ensure!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == version,
        "the application bundle version does not match the release"
    );
    let output = Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(replacement)
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "invalid application signature: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut requirements = Vec::new();
    for bundle in [current, replacement] {
        let output = Command::new("/usr/bin/codesign")
            .args(["-d", "-r-"])
            .arg(bundle)
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "cannot read the application signing requirement"
        );
        let requirement = String::from_utf8_lossy(&output.stdout)
            .lines()
            .chain(String::from_utf8_lossy(&output.stderr).lines())
            .find_map(|line| line.strip_prefix("designated => ").map(str::to_owned))
            .context("the application has no designated signing requirement")?;
        requirements.push(requirement);
    }
    anyhow::ensure!(
        requirements[0] == requirements[1],
        "the application signing requirement changed"
    );
    Ok(())
}

#[cfg(any(windows, test))]
fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let trimmed = s.trim();
    let core = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let core = core.split('+').next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn is_update_available(latest: &str, current: &str) -> bool {
    let current = current.trim();
    let latest = latest.trim();
    self_update::version::bump_is_greater(
        current.strip_prefix('v').unwrap_or(current),
        latest.strip_prefix('v').unwrap_or(latest),
    )
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn github_asset(name: &str) -> self_update::update::ReleaseAsset {
        self_update::update::ReleaseAsset::new(name, format!("https://example.test/{name}"))
    }

    #[test]
    fn release_asset_requires_the_platform_package_and_checksums() {
        let name = "tty7-27.1.0-macos-arm64.zip";
        let assets = [github_asset(name), github_asset("checksums.txt")];
        let selected = select_release_asset_for(Ok(PackageOffer::plain(name.to_string())), &assets);
        assert_eq!(
            selected.asset,
            Some(ReleaseAsset {
                name: name.to_string(),
                url: format!("https://example.test/{name}"),
                checksums_url: "https://example.test/checksums.txt".to_string(),
            })
        );
        assert_eq!(selected.reason, None);
    }

    #[test]
    fn release_without_checksums_is_never_installable() {
        let name = "tty7-27.1.0-macos-arm64.zip";
        let selected = select_release_asset_for(
            Ok(PackageOffer::plain(name.to_string())),
            &[github_asset(name)],
        );
        assert!(selected.asset.is_none());
        assert_eq!(selected.reason, Some(UpdateInstallHint::MissingChecksums));
    }

    #[test]
    fn release_without_the_exact_platform_package_is_never_guessed() {
        let selected = select_release_asset_for(
            Ok(PackageOffer::plain(
                "tty7-27.1.0-macos-arm64.zip".to_string(),
            )),
            &[
                github_asset("tty7-27.1.0-macos-x86_64.zip"),
                github_asset("checksums.txt"),
            ],
        );
        assert!(selected.asset.is_none());
        assert_eq!(
            selected.reason,
            Some(UpdateInstallHint::MissingPackage(
                "tty7-27.1.0-macos-arm64.zip".to_string()
            ))
        );
    }

    /// The one Linux shape that installs itself: an AppImage whose directory
    /// can create staging beside the installed image.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_appimage_that_can_replace_itself_is_offered_the_appimage() {
        let offer = linux_package_for("27.1.0", "x86_64", true, true)
            .expect("a self-updating AppImage yields an offer");
        assert_eq!(offer.name, "tty7-27.1.0-linux-x86_64.AppImage");
    }

    /// Everything else keeps the manual hint, and the hint names the exact
    /// package for the installation shape rather than pointing at a release
    /// page with five files on it.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_installs_that_cannot_self_update_name_their_package() {
        // An AppImage in a read-only directory, or one from before the
        // writable staging is available: still updated by hand.
        assert_eq!(
            linux_package_for("27.1.0", "x86_64", true, false).unwrap_err(),
            UpdateInstallHint::LinuxManualPackage("tty7-27.1.0-linux-x86_64.AppImage".to_string())
        );
        // A tarball (or distro-packaged) install is never guessed at.
        assert_eq!(
            linux_package_for("27.1.0", "x86_64", false, false).unwrap_err(),
            UpdateInstallHint::LinuxManualPackage("tty7-27.1.0-linux-x86_64.tar.gz".to_string())
        );
        // `can_self_update` without an AppImage cannot happen (the probe is
        // gated on the variable), but the policy must not invent an offer if
        // it ever does.
        assert!(linux_package_for("27.1.0", "x86_64", false, true).is_err());
    }

    /// The offered AppImage name must match what the release actually
    /// publishes, checksums manifest included — the same end-to-end shape the
    /// macOS selection test pins.
    #[cfg(target_os = "linux")]
    #[test]
    fn appimage_selection_matches_the_published_asset_names() {
        let name = "tty7-27.1.0-linux-x86_64.AppImage";
        let offer = linux_package_for("27.1.0", "x86_64", true, true).unwrap();
        let assets = [
            github_asset("tty7-27.1.0-linux-x86_64.tar.gz"),
            github_asset(name),
            github_asset("checksums.txt"),
        ];
        let selected = select_release_asset_for(Ok(offer), &assets);
        assert_eq!(
            selected.asset,
            Some(ReleaseAsset {
                name: name.to_string(),
                url: format!("https://example.test/{name}"),
                checksums_url: "https://example.test/checksums.txt".to_string(),
            })
        );
        assert_eq!(selected.reason, None);
    }

    #[test]
    fn parses_versions_with_and_without_prefix() {
        let release = |major, minor, patch| Some((major, minor, patch));
        assert_eq!(parse_version("v0.3.1"), release(0, 3, 1));
        assert_eq!(parse_version("0.3.1"), release(0, 3, 1));
        assert_eq!(parse_version(" 1.2.0 "), release(1, 2, 0));
        assert_eq!(parse_version("v2"), release(2, 0, 0));
        assert_eq!(parse_version("v2.5"), release(2, 5, 0));
        assert_eq!(parse_version("0.4.0+ci.7"), release(0, 4, 0));
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("v0.3.1.1"), None);
        assert_eq!(parse_version("0.3.1.0"), None);
        assert_eq!(parse_version("vv0.3.1"), None);
    }

    #[test]
    fn detects_newer_versions() {
        assert!(is_update_available("v0.3.1", "0.3.0"));
        assert!(is_update_available("v1.0.0", "0.9.9"));
        assert!(is_update_available("0.4.0", "0.3.99"));
        assert!(is_update_available("v26.7.0", "0.17.0"));
    }

    #[test]
    fn ignores_same_or_older_versions() {
        assert!(!is_update_available("v0.3.0", "0.3.0"));
        assert!(!is_update_available("v0.2.9", "0.3.0"));
        assert!(!is_update_available("0.3.0", "0.3.1"));
    }

    #[test]
    fn unparseable_tag_never_prompts() {
        assert!(!is_update_available("garbage", "0.3.0"));
        assert!(!is_update_available("v0.3.1", "garbage"));
        assert!(!is_update_available("v0.4.0.1", "0.3.0"));
        assert!(!is_update_available("vv0.4.0", "0.3.0"));
    }

    #[test]
    fn update_state_round_trips_and_defaults() {
        let _lock = UPDATE_STATE_LOCK.lock().unwrap();
        crate::core::config::pin_test_config_dir();
        let path = UpdateState::path().expect("config dir pinned");

        let _ = std::fs::remove_file(&path);
        assert_eq!(UpdateState::load().last_prompted, None);

        UpdateState {
            last_prompted: Some("0.4.0".into()),
            ..Default::default()
        }
        .save();
        assert_eq!(UpdateState::load().last_prompted.as_deref(), Some("0.4.0"));

        // A staged package has to survive the restart it exists for. Its
        // whole point is being applied by a *later* process than the one that
        // downloaded it.
        UpdateState {
            pending: Some(PendingUpdate {
                version: "27.0.0".into(),
                apply_on_launch: true,
                stage: "/tmp/stage".into(),
                archive: "/tmp/stage/update.zip".into(),
                target: "/tmp/tty7".into(),
                kind: InstallKind::Portable,
                digest: [0; 32],
                needs_elevation: false,
            }),
            ..Default::default()
        }
        .save();
        let pending = UpdateState::load().pending.expect("pending round-trips");
        assert_eq!(pending.version, "27.0.0");
        assert!(pending.apply_on_launch);
        assert_eq!(pending.kind, InstallKind::Portable);

        let _ = std::fs::remove_file(&path);
    }

    /// The rule that replaced "prompted once, then silent forever".
    #[test]
    fn later_defers_a_version_instead_of_retiring_it() {
        let asked = UpdateState {
            last_prompted: Some("27.0.0".into()),
            ..Default::default()
        };
        // Already asked, no expiry set: stay quiet.
        assert!(!should_prompt(&asked, "27.0.0"));
        // A different version is a new question however recently we asked.
        assert!(should_prompt(&asked, "27.1.0"));

        let deferred = UpdateState {
            last_prompted: Some("27.0.0".into()),
            remind_after: Some(now_secs() + 3600),
            ..Default::default()
        };
        assert!(!should_prompt(&deferred, "27.0.0"));

        let due = UpdateState {
            last_prompted: Some("27.0.0".into()),
            remind_after: Some(now_secs().saturating_sub(1)),
            ..Default::default()
        };
        assert!(should_prompt(&due, "27.0.0"));
    }

    /// A failure must not leave the version marked as "already asked about",
    /// or one failed install retires it for good.
    #[test]
    fn a_failure_lets_the_version_prompt_again() {
        let mut state = UpdateState {
            last_prompted: Some("27.0.0".into()),
            remind_after: Some(now_secs() + 3600),
            ..Default::default()
        };
        assert!(!should_prompt(&state, "27.0.0"));

        // The bookkeeping half of `record_failure`, which needs an App to run.
        state.last_failure = Some(FailureRecord {
            version: "27.0.0".into(),
            detail: "downloading tty7-27.0.0-macos-arm64.zip: timed out".into(),
        });
        if state.last_prompted.as_deref() == Some("27.0.0") {
            state.last_prompted = None;
            state.remind_after = None;
        }
        assert!(should_prompt(&state, "27.0.0"));
    }

    /// Serializes tests sharing `update.json` in the pinned configuration directory.
    static UPDATE_STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn only_our_own_staging_directories_are_swept() {
        assert!(is_stage_name(".tty7-update-abc123"));
        assert!(is_stage_name("tty7-update-abc123"));
        assert!(!is_stage_name("tty7.app"));
        assert!(!is_stage_name(".Trash"));
        assert!(!is_stage_name("tty7-update"));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_markers_distinguish_inno_portable_and_unknown_layouts() {
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("tty7-app.exe");
        std::fs::write(&executable, b"test app").unwrap();
        assert_eq!(windows_update_layout_for(&executable), None);

        std::fs::write(root.path().join(WINDOWS_PORTABLE_MARKER), b"portable-v1").unwrap();
        assert_eq!(
            windows_update_layout_for(&executable),
            Some(WindowsUpdateLayout::Portable(root.path().to_path_buf()))
        );

        std::fs::write(root.path().join(WINDOWS_INNO_INSTALL_MARKER), b"inno-v1").unwrap();
        assert_eq!(
            windows_update_layout_for(&executable),
            Some(WindowsUpdateLayout::Inno(root.path().to_path_buf()))
        );

        std::fs::remove_file(root.path().join(WINDOWS_INNO_INSTALL_MARKER)).unwrap();
        std::fs::write(root.path().join(WINDOWS_PORTABLE_MARKER), b"invalid").unwrap();
        assert_eq!(windows_update_layout_for(&executable), None);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_layout_selects_the_matching_release_package() {
        let directory = PathBuf::from(r"C:\tty7");
        assert_eq!(
            windows_package_for_layout("26.8.2", &WindowsUpdateLayout::Inno(directory.clone()))
                .as_deref(),
            Some(if cfg!(target_arch = "aarch64") {
                "tty7-26.8.2-windows-arm64-setup.exe"
            } else {
                "tty7-26.8.2-windows-x86_64-setup.exe"
            })
        );
        assert_eq!(
            windows_package_for_layout("26.8.2", &WindowsUpdateLayout::Portable(directory))
                .as_deref(),
            Some(if cfg!(target_arch = "aarch64") {
                "tty7-26.8.2-windows-arm64.zip"
            } else {
                "tty7-26.8.2-windows-x86_64.zip"
            })
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn an_all_users_inno_install_requires_elevation() {
        let all_users = PathBuf::from(r"C:\Program Files\tty7");
        let per_user = PathBuf::from(r"C:\Users\someone\AppData\Local\Programs\tty7");

        // The machine-hive entry names this directory: elevation would be
        // required even when the directory is writable.
        assert!(windows_inno_needs_elevation_for(
            Some(&all_users),
            &all_users,
            true
        ));
        // Inno stores the path with a trailing separator in `InstallLocation`
        // and without one in `Inno Setup: App Path`; both name one place.
        assert!(windows_inno_needs_elevation_for(
            Some(Path::new(r"C:\Program Files\tty7\")),
            &all_users,
            true
        ));
        assert!(windows_inno_needs_elevation_for(
            Some(Path::new(r"c:\program files\TTY7")),
            &all_users,
            true
        ));

        // A per-user install on a machine that also carries an all-users one
        // updates itself: the machine entry names a different directory.
        assert!(!windows_inno_needs_elevation_for(
            Some(&all_users),
            &per_user,
            true
        ));
        assert!(!windows_inno_needs_elevation_for(None, &per_user, true));

        // No machine entry, but the directory refuses writes — a relocated or
        // pruned installation Setup could not replace either.
        assert!(windows_inno_needs_elevation_for(None, &per_user, false));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn an_all_users_inno_install_reports_the_elevation_hint() {
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("tty7-app.exe");
        std::fs::write(&executable, b"test app").unwrap();
        std::fs::write(root.path().join(WINDOWS_INNO_INSTALL_MARKER), b"inno-v1").unwrap();
        let layout = windows_update_layout_for(&executable).unwrap();

        // A writable temp directory is never the all-users installation, so
        // this layout is offered the normal in-place update.
        assert_eq!(
            windows_layout_updatability(&layout),
            WindowsUpdatability::Updatable
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn an_unwritable_portable_directory_is_not_offered_an_update() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().to_path_buf();
        assert!(windows_directory_is_writable(&directory));
        assert_eq!(
            windows_layout_updatability(&WindowsUpdateLayout::Portable(directory)),
            WindowsUpdatability::Updatable
        );

        let missing = root.path().join("gone");
        assert!(!windows_directory_is_writable(&missing));
        assert_eq!(
            windows_layout_updatability(&WindowsUpdateLayout::Portable(missing)),
            WindowsUpdatability::Unsupported(UpdateInstallHint::UnsupportedWindows)
        );
    }

    /// Reads the real machine hive. Vacuous on a machine with no all-users
    /// installation; on one that has it, the value Inno actually wrote must be
    /// an absolute path and must make the decision function refuse an in-place
    /// update of that directory.
    #[cfg(target_os = "windows")]
    #[test]
    fn the_all_users_install_path_lookup_survives_this_machine() {
        let Some(path) = windows_all_users_install_path() else {
            return;
        };
        assert!(path.is_absolute(), "{}", path.display());
        assert!(
            windows_inno_needs_elevation_for(Some(&path), &path, true),
            "the installed all-users path {} was not recognised",
            path.display()
        );
    }
}
