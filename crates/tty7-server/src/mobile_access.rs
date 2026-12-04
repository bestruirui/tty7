use std::sync::Arc;

use tokio::sync::Mutex;
use tonic::Status;
use tty7_proto::v1::{
    PairedDevice, PairingInfo, RemoteAccessState, RemoteAccessStatus, remote_access_status,
};
use tty7_transport::iroh::{EndpointId, Listener, SecretKey};

use crate::grpc::Service;

pub(crate) struct MobileAccess {
    listener: Mutex<Option<Listener>>,
    pairing: Mutex<Option<(String, std::time::Instant)>>,
}

impl MobileAccess {
    pub async fn stop(&self) {
        if let Some(listener) = self.listener.lock().await.take() {
            listener.close().await;
        }
    }

    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            listener: Mutex::new(None),
            pairing: Mutex::new(None),
        })
    }

    pub async fn set_enabled(
        &self,
        service: &Service,
        enabled: bool,
    ) -> Result<RemoteAccessState, Status> {
        let mut listener = self.listener.lock().await;
        if enabled && listener.is_none() {
            let key = service
                .store
                .edit(false, |data| {
                    Ok(*data
                        .endpoint_key
                        .get_or_insert_with(|| SecretKey::generate().to_bytes()))
                })
                .await?;
            let proxy = service
                .store
                .snapshot()
                .await
                .config
                .unwrap()
                .http_proxy
                .map(|url| url.parse())
                .transpose()
                .map_err(|_| Status::invalid_argument("invalid proxy URL"))?;
            let (bound, incoming) = Listener::bind(SecretKey::from_bytes(&key), proxy)
                .await
                .map_err(|error| Status::unavailable(error.to_string()))?;
            let router = service.router();
            tokio::spawn(async move {
                if let Err(error) = router.serve_with_incoming(incoming).await {
                    log::debug!("Iroh gRPC listener ended: {error}");
                }
            });
            *listener = Some(bound);
        } else if !enabled {
            if let Some(bound) = listener.take() {
                bound.close().await;
            }
            *self.pairing.lock().await = None;
        }
        let status = match listener.as_ref() {
            Some(bound) => remote_access_status::Status::Running(remote_access_status::Running {
                id: Some(bound.id().to_string()),
                since: Some(now()),
            }),
            None => remote_access_status::Status::Stopped(pbjson_types::Empty {}),
        };
        service
            .store
            .edit(false, move |data| {
                let access = data.state.access.as_mut().unwrap();
                access.enabled = enabled;
                access.status = Some(RemoteAccessStatus {
                    status: Some(status),
                });
                if !enabled {
                    access.pairing = None;
                }
                Ok(access.clone())
            })
            .await
    }

    pub async fn create_pairing(
        self: &Arc<Self>,
        service: &Service,
    ) -> Result<PairingInfo, Status> {
        let listener = self.listener.lock().await;
        let listener = listener
            .as_ref()
            .ok_or_else(|| Status::failed_precondition("remote access is not enabled"))?;
        let address = listener.address();
        let secret = uuid::Uuid::new_v4().to_string();
        let name = hostname::get().unwrap_or_default();
        let name = name.to_string_lossy();
        let host_name = name
            .split('.')
            .next()
            .filter(|part| !part.is_empty())
            .unwrap_or("unknown");
        let info = PairingInfo {
            host_id: Some(address.id),
            host_name: Some(host_name.to_owned()),
            relay: address.relay,
            addrs: address.addrs,
            secret: Some(secret.clone()),
            machine: Some(service.store.id.to_string()),
        };
        *self.pairing.lock().await = Some((
            secret.clone(),
            std::time::Instant::now() + std::time::Duration::from_secs(600),
        ));
        let stored = secret.clone();
        service
            .store
            .edit(false, move |data| {
                data.state.access.as_mut().unwrap().pairing = Some(stored);
                Ok(())
            })
            .await?;
        let remote = self.clone();
        let service = service.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(600)).await;
            let _ = remote.cancel_pairing(&service, &secret).await;
        });
        Ok(info)
    }

    pub async fn cancel_pairing(&self, service: &Service, secret: &str) -> Result<(), Status> {
        let mut pairing = self.pairing.lock().await;
        if pairing
            .as_ref()
            .is_some_and(|(current, _)| current == secret)
        {
            *pairing = None;
            service
                .store
                .edit(false, |data| {
                    data.state.access.as_mut().unwrap().pairing = None;
                    Ok(())
                })
                .await?;
        }
        Ok(())
    }

    pub async fn pair(
        &self,
        service: &Service,
        peer: EndpointId,
        secret: String,
        name: String,
    ) -> Result<(), Status> {
        let mut pairing = self.pairing.lock().await;
        if !pairing.as_ref().is_some_and(|(expected, expires)| {
            expected == &secret && *expires > std::time::Instant::now()
        }) {
            return Err(Status::permission_denied(
                "invalid or expired pairing secret",
            ));
        }
        service
            .store
            .edit(false, move |data| {
                let access = data.state.access.as_mut().unwrap();
                access
                    .devices
                    .retain(|device| device.id.as_deref() != Some(&peer.to_string()));
                access.devices.push(PairedDevice {
                    id: Some(peer.to_string()),
                    name: Some(name),
                    paired_at: Some(now()),
                });
                access.pairing = None;
                Ok(())
            })
            .await?;
        service.auth.pair(peer);
        *pairing = None;
        Ok(())
    }

    pub async fn revoke(
        &self,
        service: &Service,
        peer: EndpointId,
    ) -> Result<RemoteAccessState, Status> {
        let access = service
            .store
            .edit(false, move |data| {
                let access = data.state.access.as_mut().unwrap();
                access
                    .devices
                    .retain(|device| device.id.as_deref() != Some(&peer.to_string()));
                Ok(access.clone())
            })
            .await?;
        service.auth.revoke(&peer);
        if let Some(listener) = self.listener.lock().await.as_ref() {
            listener.disconnect(peer);
        }
        Ok(access)
    }
}

fn now() -> pbjson_types::Timestamp {
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    pbjson_types::Timestamp {
        seconds: time.as_secs() as i64,
        nanos: time.subsec_nanos() as i32,
    }
}
