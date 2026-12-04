use std::io;
use std::str::FromStr as _;
use std::time::Duration;

pub use ::iroh::endpoint::Connection;
use ::iroh::endpoint::{QuicTransportConfig, RecvStream, SendStream, presets};
pub use ::iroh::{EndpointId, SecretKey};
use anyhow::{Context as _, Result};

use ::iroh::{EndpointAddr, RelayUrl};
use iroh_mdns_address_lookup::MdnsAddressLookup;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::Channel;

const ALPN: &[u8] = b"tty7/1";
const MDNS_SERVICE: &str = "tty7";

pub struct GrpcStream {
    send: SendStream,
    recv: RecvStream,
    connection: Connection,
}

async fn open_stream(connection: Connection) -> io::Result<hyper_util::rt::TokioIo<GrpcStream>> {
    let (send, recv) = connection.open_bi().await.map_err(io::Error::other)?;
    Ok(hyper_util::rt::TokioIo::new(GrpcStream {
        send,
        recv,
        connection,
    }))
}

impl crate::Transport for Connection {
    async fn connect(self) -> Result<Channel, tonic::transport::Error> {
        tonic::transport::Endpoint::from_static("http://iroh")
            .connect_with_connector(tower::service_fn(move |_| open_stream(self.clone())))
            .await
    }
}

pub struct Peer {
    pub endpoint: Endpoint,
    pub address: Address,
}

impl crate::Transport for Peer {
    async fn connect(self) -> Result<Channel, tonic::transport::Error> {
        tonic::transport::Endpoint::from_static("http://iroh")
            .connect_timeout(Duration::from_secs(10))
            .connect_with_connector(tower::service_fn(move |_| {
                let endpoint = self.endpoint.clone();
                let address = self.address.clone();
                async move { open_stream(endpoint.connect_grpc(&address).await?).await }
            }))
            .await
    }
}

impl tokio::io::AsyncRead for GrpcStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        tokio::io::AsyncRead::poll_read(std::pin::Pin::new(&mut self.get_mut().recv), cx, buf)
    }
}

impl tokio::io::AsyncWrite for GrpcStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        tokio::io::AsyncWrite::poll_write(std::pin::Pin::new(&mut self.get_mut().send), cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        tokio::io::AsyncWrite::poll_flush(std::pin::Pin::new(&mut self.get_mut().send), cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        tokio::io::AsyncWrite::poll_shutdown(std::pin::Pin::new(&mut self.get_mut().send), cx)
    }
}

impl tonic::transport::server::Connected for GrpcStream {
    type ConnectInfo = EndpointId;

    fn connect_info(&self) -> Self::ConnectInfo {
        self.connection.remote_id()
    }
}

#[derive(Clone, Debug)]
pub struct Endpoint {
    inner: ::iroh::Endpoint,
}

impl Endpoint {
    pub async fn connect_grpc(&self, address: &Address) -> io::Result<Connection> {
        let address = address.addr().map_err(io::Error::other)?;
        self.inner
            .connect(address, ALPN)
            .await
            .map_err(io::Error::other)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Address {
    pub id: String,
    pub relay: Option<String>,
    pub addrs: Vec<String>,
}

impl Address {
    fn addr(&self) -> Result<EndpointAddr> {
        let mut addr = EndpointAddr::new(EndpointId::from_str(&self.id)?);
        if let Some(relay) = &self.relay {
            addr = addr.with_relay_url(RelayUrl::from_str(relay)?);
        }
        for address in &self.addrs {
            addr = addr.with_ip_addr(address.parse()?);
        }
        Ok(addr)
    }
}

pub async fn bind(secret: SecretKey) -> Result<Endpoint> {
    let transport = QuicTransportConfig::builder()
        .max_idle_timeout(Duration::from_secs(12).try_into().ok())
        .build();
    let mdns = MdnsAddressLookup::builder()
        .service_name(MDNS_SERVICE)
        .advertise(false);
    let inner = match ::iroh::Endpoint::builder(presets::N0)
        .secret_key(secret.clone())
        .transport_config(transport.clone())
        .address_lookup(mdns)
        .bind()
        .await
    {
        Ok(endpoint) => endpoint,
        Err(_) => ::iroh::Endpoint::builder(presets::N0)
            .secret_key(secret)
            .transport_config(transport)
            .bind()
            .await
            .context("could not start the connection")?,
    };
    Ok(Endpoint { inner })
}

pub struct Listener {
    endpoint: ::iroh::Endpoint,
    connections: std::sync::Arc<std::sync::Mutex<Vec<Connection>>>,
}

impl Listener {
    pub async fn bind(
        key: SecretKey,
        proxy: Option<url::Url>,
    ) -> Result<(Self, ReceiverStream<io::Result<GrpcStream>>)> {
        let mut builder = ::iroh::Endpoint::builder(presets::N0)
            .secret_key(key)
            .alpns(vec![ALPN.to_vec()])
            .address_lookup(MdnsAddressLookup::builder().service_name(MDNS_SERVICE));
        if let Some(proxy) = proxy {
            builder = builder.proxy_url(proxy);
        }
        let endpoint = builder.bind().await?;
        let connections = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Connection>::new()));
        let (sender, streams) = mpsc::channel(32);
        tokio::spawn({
            let endpoint = endpoint.clone();
            let connections = connections.clone();
            async move {
                loop {
                    let incoming = tokio::select! {
                        incoming = endpoint.accept() => match incoming { Some(incoming) => incoming, None => break },
                        _ = sender.closed() => break,
                    };
                    let sender = sender.clone();
                    let connections = connections.clone();
                    tokio::spawn(async move {
                        let connection = match incoming.await {
                            Ok(connection) => connection,
                            Err(error) => {
                                let _ = sender.send(Err(io::Error::other(error))).await;
                                return;
                            }
                        };
                        {
                            let mut active = connections.lock().unwrap();
                            active.retain(|connection| connection.close_reason().is_none());
                            active.push(connection.clone());
                        }
                        while let Ok((send, recv)) = connection.accept_bi().await {
                            let stream = GrpcStream {
                                send,
                                recv,
                                connection: connection.clone(),
                            };
                            if sender.send(Ok(stream)).await.is_err() {
                                break;
                            }
                        }
                    });
                }
            }
        });
        Ok((
            Self {
                endpoint,
                connections,
            },
            ReceiverStream::new(streams),
        ))
    }

    pub fn id(&self) -> EndpointId {
        self.endpoint.id()
    }

    pub fn address(&self) -> Address {
        let address = self.endpoint.addr();
        Address {
            id: self.id().to_string(),
            relay: address.relay_urls().next().map(ToString::to_string),
            addrs: address.ip_addrs().map(ToString::to_string).collect(),
        }
    }

    pub fn disconnect(&self, peer: EndpointId) {
        self.connections.lock().unwrap().retain(|connection| {
            if connection.remote_id() == peer {
                connection.close(0u32.into(), b"device revoked");
                return false;
            }
            connection.close_reason().is_none()
        });
    }

    pub async fn close(&self) {
        self.endpoint.close().await;
    }
}
