use crate::core::server::{Host, HostId};
use crate::core::session::{WorkspaceId, WorkspaceStore};
use crate::ui::host_registry::HostRegistry;
use gpui::{App, Global};

#[derive(Default)]
pub struct LocalLink {
    connecting: bool,
    installed: bool,
    retry_at: Option<std::time::Instant>,
}
impl Global for LocalLink {}

impl LocalLink {
    pub fn install(cx: &mut App) {
        if cx.default_global::<Self>().installed {
            return;
        }
        cx.default_global::<Self>().installed = true;
        cx.spawn(async move |cx| {
            loop {
                cx.update(Self::tick);
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(250))
                    .await;
            }
        })
        .detach();
    }

    pub fn invalidate(cx: &mut App) {
        HostRegistry::remove(cx, HostId::LOCAL);
        cx.default_global::<Self>().retry_at = None;
        Self::tick(cx);
        cx.refresh_windows();
    }

    fn tick(cx: &mut App) {
        if crate::core::QUITTING.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        if HostRegistry::lookup(cx, HostId::LOCAL).is_some() {
            crate::ui::remote_workspace::relink_panes(cx, HostId::LOCAL);
            return;
        }
        let link = cx.default_global::<Self>();
        if link.connecting
            || link
                .retry_at
                .is_some_and(|at| at > std::time::Instant::now())
        {
            return;
        }
        link.connecting = true;
        let connected = crate::core::server::runtime().spawn(async {
            let (client, info) = tty7_client::Client::open_local().await?;
            Host::subscribe(HostId::LOCAL, client, info).await
        });
        cx.spawn(async move |cx| {
            let connected = connected.await;
            cx.update(|cx| {
                let link = cx.default_global::<Self>();
                link.connecting = false;
                match connected {
                    Ok(Ok(host)) => {
                        link.retry_at = None;
                        HostRegistry::insert(cx, host);
                    }
                    result => {
                        link.retry_at =
                            Some(std::time::Instant::now() + std::time::Duration::from_secs(1));
                        log::debug!(
                            "server connection failed: {}",
                            match result {
                                Ok(Err(error)) => error.to_string(),
                                Err(error) => error.to_string(),
                                _ => unreachable!(),
                            }
                        );
                    }
                }
            });
        })
        .detach();
    }

    pub(crate) fn status_of(
        cx: &App,
        workspace: WorkspaceId,
    ) -> Option<crate::ui::remote_workspace::RemoteStatus> {
        if !WorkspaceStore::host_of(cx, workspace).is_local() {
            return None;
        }
        Some(if HostRegistry::lookup(cx, HostId::LOCAL).is_some() {
            crate::ui::remote_workspace::RemoteStatus::Attached
        } else {
            crate::ui::remote_workspace::RemoteStatus::Connecting
        })
    }
}
