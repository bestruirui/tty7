use std::time::Duration;

use anyhow::Result;
use tokio::sync::watch;
use tty7_client::events::{Subscription, Update};
use tty7_client::v1::*;
pub use tty7_client::v1::{LinkState as LinkInfo, PairedHost as Host};
use tty7_transport::iroh::{Address, Connection, Endpoint};

#[derive(Clone)]
pub struct Session {
    connection: Connection,
    pub client: tty7_client::Client,
    pub state: watch::Receiver<Result<State, String>>,
}

impl Session {
    pub async fn connect(endpoint: &Endpoint, host: &Host, app: tauri::AppHandle) -> Result<Self> {
        let host_id = host.id.clone().unwrap();
        let connection = endpoint
            .connect_grpc(&Address {
                id: host_id.clone(),
                relay: host.relay.clone(),
                addrs: host.addrs.clone(),
            })
            .await?;
        let (mut client, _) = tty7_client::Client::open(connection.clone(), None).await?;
        let mut events = Subscription::open(&mut client).await?;
        let (updates, state) = watch::channel(Ok(events.state.clone()));
        tokio::spawn(async move {
            loop {
                let update = tokio::select! {
                    _ = updates.closed() => return,
                    update = events.next() => update,
                };
                match update {
                    Ok(Update::State) => {
                        let _ = updates.send_replace(Ok(events.state.clone()));
                    }
                    Ok(Update::Notification(event)) => {
                        crate::notifications::notify(&app, &host_id, event);
                    }
                    Err(error) => {
                        let _ = updates.send(Err(error.to_string()));
                        return;
                    }
                }
            }
        });
        Ok(Self {
            connection,
            client,
            state,
        })
    }

    pub fn link(&self) -> LinkInfo {
        let paths = self.connection.paths();
        let path = paths.iter().find(|path| path.is_selected());
        LinkInfo {
            path: match &path {
                Some(path) if path.is_ip() => LinkPath::Direct,
                Some(_) => LinkPath::Relay,
                None => LinkPath::Connecting,
            } as i32,
            rtt: path.map(|path| path.rtt().into()),
        }
    }

    pub fn is_closed(&self) -> bool {
        self.connection.close_reason().is_some() || self.state.has_changed().is_err()
    }
    pub fn close(&self) {
        self.connection.close(0u32.into(), b"closed");
    }

    pub async fn answers(&self, wait: Duration) -> bool {
        tokio::time::timeout(wait, self.client.rpc.clone().ping(PingRequest {}))
            .await
            .is_ok_and(|result| result.is_ok())
    }
}
