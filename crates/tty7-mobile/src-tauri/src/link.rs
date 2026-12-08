use std::time::Duration;

use anyhow::Result;
use tty7_client::v1::*;
pub use tty7_client::v1::{LinkState as LinkInfo, PairedHost as Host};
use tty7_transport::iroh::{Address, Connection, Endpoint};

#[derive(Clone)]
pub struct Session {
    connection: Connection,
    pub client: tty7_client::Client,
}

impl Session {
    pub async fn connect(endpoint: &Endpoint, host: &Host) -> Result<Self> {
        let connection = endpoint
            .connect_grpc(&Address {
                id: host.id.clone().unwrap(),
                relay: host.relay.clone(),
                addrs: host.addrs.clone(),
            })
            .await?;
        let (client, _) = tty7_client::Client::open(connection.clone(), None).await?;
        Ok(Self { connection, client })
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
            rtt: path.map(|path| {
                let rtt = path.rtt();
                pbjson_types::Duration {
                    seconds: rtt.as_secs() as i64,
                    nanos: rtt.subsec_nanos() as i32,
                }
            }),
        }
    }

    pub fn is_closed(&self) -> bool {
        self.connection.close_reason().is_some()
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
