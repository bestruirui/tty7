use std::collections::HashMap;

use gpui::{App, Global};
use tty7_client::events::Update;

pub use crate::core::server::HostId;
pub type SharedHost = std::sync::Arc<crate::core::server::Host>;

#[derive(Default)]
pub struct HostRegistry {
    hosts: HashMap<HostId, SharedHost>,
}

impl Global for HostRegistry {}

impl HostRegistry {
    pub fn get(cx: &App, id: HostId) -> Option<SharedHost> {
        cx.try_global::<HostRegistry>()?.hosts.get(&id).cloned()
    }

    pub fn lookup(cx: &App, id: HostId) -> Option<SharedHost> {
        Self::get(cx, id).filter(|host| host.connected())
    }

    pub fn insert(cx: &mut App, host: SharedHost) {
        let id = host.id;
        let registry = cx.default_global::<HostRegistry>();
        if let Some(current) = registry.hosts.get(&id)
            && std::sync::Arc::ptr_eq(current, &host)
        {
            return;
        }
        registry.hosts.insert(id, host.clone());
        let updates = host.updates.clone();
        if id.is_local() {
            crate::core::launch::remember_local_version(host.info.version.clone());
        }
        let weak = std::sync::Arc::downgrade(&host);
        cx.spawn(async move |cx| {
            while let Ok(update) = updates.recv().await {
                let current = cx.update(|cx| {
                    let Some(host) = weak.upgrade() else {
                        return false;
                    };
                    if !Self::get(cx, id)
                        .is_some_and(|current| std::sync::Arc::ptr_eq(&current, &host))
                    {
                        return false;
                    }
                    match update {
                        Ok(Update::State) => crate::ui::tree_sync::on_state(cx, id, false),
                        Ok(Update::Notification(event)) => {
                            crate::core::notifications::deliver(id, event, cx);
                        }
                        Err(error) => {
                            log::warn!("server connection ended: {error}");
                            if id.is_local() {
                                crate::ui::local_link::LocalLink::invalidate(cx);
                            } else {
                                Self::remove(cx, id);
                            }
                            cx.refresh_windows();
                            return false;
                        }
                    }
                    true
                });
                if !current {
                    break;
                }
            }
        })
        .detach();
        crate::ui::tree_sync::on_state(cx, id, true);
    }

    pub fn remove(cx: &mut App, id: HostId) {
        cx.default_global::<HostRegistry>().hosts.remove(&id);
    }

    pub fn ids(cx: &mut App) -> Vec<HostId> {
        let mut ids: Vec<HostId> = cx
            .default_global::<HostRegistry>()
            .hosts
            .keys()
            .copied()
            .collect();
        ids.sort_unstable();
        ids
    }
}
