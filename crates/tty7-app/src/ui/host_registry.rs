use std::collections::HashMap;

use gpui::{App, Global};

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

    pub fn insert(cx: &mut App, host: SharedHost) -> Option<SharedHost> {
        let id = host.id;
        let previous = cx
            .default_global::<HostRegistry>()
            .hosts
            .insert(id, host.clone());
        if previous
            .as_ref()
            .is_some_and(|previous| std::sync::Arc::ptr_eq(previous, &host))
        {
            return previous;
        }
        let updates = host.updates.clone();
        if id.is_local() {
            crate::ui::local_link::LocalLink::on_connected(cx, &host);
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
                        Ok(()) => crate::ui::tree_sync::on_state(cx, id, false),
                        Err(error) => {
                            log::warn!("server connection ended: {error}");
                            Self::remove(cx, id);
                            if id.is_local() {
                                crate::ui::local_link::LocalLink::invalidate(cx);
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
        previous
    }

    pub fn remove(cx: &mut App, id: HostId) -> Option<SharedHost> {
        cx.default_global::<HostRegistry>().hosts.remove(&id)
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
