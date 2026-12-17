use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, OnceLock};

use super::RemoteOps;
use crate::core::server::{Host, HostId};
use tty7_client::{Client, transport::Loopback};
use tty7_common::config::ForwardedServer;
use tty7_common::shell_quote::{Quoting, quote_literal};

use crate::core::ssh::{
    AuthResponder, ConnectionKey, SshConnection, SshManager, SshSpec,
    forwards::{self, LocalForward},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RouteAction {
    #[default]
    Forward,
    RestartServer,
    UpdateServer,
}

struct Remote {
    hosts: HashMap<HostId, Arc<Host>>,
    ssh: Arc<SshConnection>,
    tunnel: LocalForward,
    binary: String,
}

static AUTH: Mutex<Option<Arc<dyn AuthResponder>>> = Mutex::new(None);
static LINKS: OnceLock<Mutex<HashMap<ConnectionKey, Arc<tokio::sync::Mutex<Option<Remote>>>>>> =
    OnceLock::new();
static RECORDS: Mutex<Vec<ForwardedServer>> = Mutex::new(Vec::new());

pub fn set_route_auth_responder(responder: Arc<dyn AuthResponder>) {
    *AUTH.lock().unwrap() = Some(responder);
}

fn publish(key: &str, record: Option<ForwardedServer>) -> io::Result<()> {
    let mut records = RECORDS.lock().unwrap();
    records.retain(|record| record.key != key);
    if let Some(record) = record {
        records.push(record);
    }
    let directory = tty7_common::paths::prepare_config_dir()?;
    tty7_common::config::write_json(&directory.join("connections.json"), &*records, true)
}

pub async fn connect(
    host_id: HostId,
    spec: &SshSpec,
    action: RouteAction,
    manual_proxy: Option<&str>,
) -> io::Result<Arc<Host>> {
    if crate::core::QUITTING.load(std::sync::atomic::Ordering::Acquire) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "application is quitting",
        ));
    }
    let key = ConnectionKey::from_spec(spec);
    let slot = LINKS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .entry(key.clone())
        .or_default()
        .clone();
    let mut slot = slot.lock().await;
    if action == RouteAction::Forward
        && let Some(remote) = slot.as_mut()
        && remote.ssh.is_alive()
        && !remote.tunnel.is_finished()
    {
        if let Some(host) = remote.hosts.get(&host_id).filter(|host| host.connected()) {
            return Ok(host.clone());
        }
        if let Some(host) = remote.hosts.values().find(|host| host.connected()) {
            let host = Host::subscribe(host_id, (*host.client).clone(), host.info.clone())
                .await
                .map_err(io::Error::other)?;
            remote.hosts.insert(host_id, host.clone());
            return Ok(host);
        }
    }
    slot.take();
    forwards::registry().teardown_host(key.as_str()).await;
    publish(key.as_str(), None)?;
    let auth = AUTH
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| io::Error::other("SSH authentication handler is not initialized"))?;
    let ssh = SshManager::global().connect(spec, auth).await?;
    let mut start_server = false;
    let (host, tunnel, binary, token) = loop {
        let install_ssh = ssh.clone();
        let proxy = manual_proxy.map(str::to_owned);
        let ((port, token), binary, started) = tokio::task::spawn_blocking(move || {
            let home = install_ssh.home_dir().map_err(io::Error::other)?;
            let paths =
                super::asset::remote_paths_on(super::RemotePlatform::of_sftp_home(&home), &home);
            let mut endpoint = if action == RouteAction::Forward && !start_server {
                super::server_endpoint(&install_ssh, &home)?
            } else {
                None
            };
            let started = endpoint.is_none();
            let binary = if started {
                let fetch = super::download::HttpsFetcher::new(proxy.as_deref())
                    .map_err(io::Error::other)?;
                let confirm = super::install_confirm();
                let source = super::ReleaseDownload { fetch: &fetch };
                let installer = super::Installer::with_source(
                    &install_ssh,
                    &source,
                    confirm.as_ref(),
                    install_ssh.key.as_str(),
                );
                match action {
                    RouteAction::Forward => {
                        installer.start_daemon(&paths)?;
                        paths.binary
                    }
                    RouteAction::RestartServer => installer.restart_daemon()?.binary,
                    RouteAction::UpdateServer => installer.deploy()?.binary,
                }
            } else {
                paths.binary
            };
            if started {
                endpoint = super::server_endpoint(&install_ssh, &home)?;
            }
            let endpoint = endpoint.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    "server is not listening after startup",
                )
            })?;
            Ok::<_, io::Error>((endpoint, binary, started))
        })
        .await
        .map_err(io::Error::other)??;
        let tunnel = LocalForward::loopback(ssh.clone(), port).await?;
        let connected = async {
            let (client, info) = Client::open(Loopback(tunnel.port), Some(token)).await?;
            Host::subscribe(host_id, client, info).await
        }
        .await;
        match connected {
            Ok(host) => break (host, tunnel, binary, token),
            Err(error)
                if action == RouteAction::Forward
                    && !started
                    && error.code() == tonic::Code::Unavailable =>
            {
                start_server = true;
            }
            Err(error) => return Err(io::Error::other(error)),
        }
    };
    if crate::core::QUITTING.load(std::sync::atomic::Ordering::Acquire) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "application is quitting",
        ));
    }
    for rule in &spec.forwards {
        forwards::registry()
            .establish_host(key.as_str(), ssh.clone(), rule)
            .await;
    }
    publish(
        key.as_str(),
        Some(ForwardedServer {
            key: key.as_str().to_string(),
            port: tunnel.port,
            token,
        }),
    )?;
    *slot = Some(Remote {
        hosts: HashMap::from([(host_id, host.clone())]),
        ssh,
        tunnel,
        binary,
    });
    Ok(host)
}

pub fn existing(spec: &SshSpec) -> io::Result<Client> {
    let key = ConnectionKey::from_spec(spec);
    let slot = LINKS
        .get()
        .and_then(|links| links.lock().unwrap().get(&key).cloned());
    slot.and_then(|slot| {
        slot.try_lock().ok().and_then(|remote| {
            remote.as_ref().and_then(|remote| {
                remote
                    .hosts
                    .values()
                    .find(|host| host.connected())
                    .map(|host| (*host.client).clone())
            })
        })
    })
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotConnected,
            "remote server is not connected",
        )
    })
}

pub fn ssh(spec: &SshSpec) -> io::Result<Arc<SshConnection>> {
    let key = ConnectionKey::from_spec(spec);
    let slot = LINKS
        .get()
        .and_then(|links| links.lock().unwrap().get(&key).cloned());
    slot.and_then(|slot| {
        slot.try_lock()
            .ok()
            .and_then(|remote| remote.as_ref().map(|remote| remote.ssh.clone()))
    })
    .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "SSH is not connected"))
}

pub fn disconnect(key: &str) -> io::Result<()> {
    let slot = LINKS.get().and_then(|links| {
        links
            .lock()
            .unwrap()
            .iter()
            .find(|(known, _)| known.as_str() == key)
            .map(|(_, slot)| slot.clone())
    });
    if let Some(slot) = slot
        && let Ok(mut remote) = slot.try_lock()
    {
        remote.take();
    }
    forwards::registry().teardown(key);
    publish(key, None)
}

pub async fn shutdown_remote_servers() -> io::Result<()> {
    let slots: Vec<_> = LINKS
        .get()
        .map(|links| links.lock().unwrap().values().cloned().collect())
        .unwrap_or_default();
    for slot in slots {
        let remote = slot
            .lock()
            .await
            .as_ref()
            .map(|remote| (remote.ssh.clone(), remote.binary.clone()));
        if let Some((ssh, binary)) = remote {
            tokio::task::spawn_blocking(move || {
                let command = if super::asset::is_windows_sftp_path(&binary) {
                    super::windows_host::stop_command(&binary)
                } else {
                    format!("{} --stop", quote_literal(&binary, Quoting::PosixOrFish))
                };
                let output = ssh.run(&command).map_err(io::Error::other)?;
                if !output.success() {
                    return Err(io::Error::other(output.failure_reason()));
                }
                Ok(())
            })
            .await
            .map_err(io::Error::other)??;
        }
    }
    Ok(())
}

pub fn close_all() {
    if let Some(links) = LINKS.get() {
        let slots: Vec<_> = links.lock().unwrap().drain().collect();
        for (key, slot) in slots {
            if let Ok(mut remote) = slot.try_lock() {
                remote.take();
            }
            forwards::registry().teardown(key.as_str());
        }
    }
    RECORDS.lock().unwrap().clear();
    if let Some(directory) = tty7_common::paths::config_dir_path() {
        let _ = std::fs::remove_file(directory.join("connections.json"));
    }
}
