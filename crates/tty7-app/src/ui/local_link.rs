use crate::core::server::{Host, HostId};
use crate::core::session::{WorkspaceId, WorkspaceStore};
use crate::ui::host_registry::HostRegistry;
use gpui::{App, Global};
use std::sync::Arc;

#[derive(Default)]
pub struct LocalLink {
    connecting: bool,
    installed: bool,
    retry_at: Option<std::time::Instant>,
    requests: Option<tokio::task::JoinHandle<()>>,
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

    pub fn client(cx: &mut App) -> Option<Arc<tty7_client::Client>> {
        HostRegistry::lookup(cx, HostId::LOCAL).map(|host| host.client.clone())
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
            let client = tty7_client::Client::local().await?;
            Host::connect(HostId::LOCAL, client).await
        });
        cx.spawn(async move |cx| {
            let connected = connected.await;
            cx.update(|cx| {
                let link = cx.default_global::<Self>();
                link.connecting = false;
                match connected {
                    Ok(Ok(host)) => {
                        link.retry_at = None;
                        Self::connected(cx, host);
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

    pub fn connected(cx: &mut App, host: Arc<Host>) {
        crate::core::launch::remember_local_connection((*host.client).clone(), host.info.clone());
        if let Some(task) = cx.default_global::<Self>().requests.take() {
            task.abort();
        }
        let mut client = (*host.client).clone();
        let (events, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let task = crate::core::server::runtime().spawn(async move {
            match client
                .rpc
                .watch_window_requests(tty7_client::v1::WatchWindowRequestsRequest {})
                .await
            {
                Ok(response) => {
                    let mut stream = response.into_inner();
                    while let Ok(Some(request)) = stream.message().await {
                        if events.send(request).is_err() {
                            break;
                        }
                    }
                }
                Err(error) => log::warn!("window subscription failed: {error}"),
            }
        });
        cx.spawn(async move |cx| {
            while let Some(request) = requests.recv().await {
                cx.update(|cx| {
                    if let Some(workspace) = request.workspace_id {
                        crate::ui::windows::open_named_workspace_from_cli(
                            cx,
                            workspace.parse().unwrap(),
                        );
                    } else {
                        crate::ui::windows::open_from_cli(cx, request.path.map(Into::into));
                    }
                });
            }
        })
        .detach();
        cx.default_global::<Self>().requests = Some(task);
        HostRegistry::insert(cx, host);
        crate::ui::tree_sync::on_state(cx, HostId::LOCAL, true);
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
