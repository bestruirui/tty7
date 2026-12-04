use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio_stream::{Stream, StreamExt, wrappers::TcpListenerStream};
use tonic::transport::{Channel, Endpoint, Error};

pub struct Loopback(pub u16);

impl crate::Transport for Loopback {
    async fn connect(self) -> Result<Channel, Error> {
        Endpoint::from_shared(format!("http://127.0.0.1:{}", self.0))
            .unwrap()
            .connect_timeout(Duration::from_secs(10))
            .connect()
            .await
    }
}

pub async fn listen(
    port: u16,
) -> io::Result<(SocketAddr, impl Stream<Item = io::Result<TcpStream>>)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    Ok((
        listener.local_addr()?,
        TcpListenerStream::new(listener).map(|stream| {
            stream.and_then(|stream| {
                stream.set_nodelay(true)?;
                Ok(stream)
            })
        }),
    ))
}
