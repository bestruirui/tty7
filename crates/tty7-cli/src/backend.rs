use anyhow::{Result, bail};
use tty7_client::transport::Loopback;
use tty7_client::{Client, v1::TerminalSize};
use tty7_common::config::ForwardedServer;

#[derive(Debug, Clone, PartialEq)]
pub struct CaptureSegment {
    pub size: TerminalSize,
    pub bytes: Vec<u8>,
}

pub async fn connect(machine: Option<&str>) -> Result<(Client, tty7_client::v1::ServerInfo)> {
    let mut client = match machine {
        Some(name) => {
            let routes = tty7_client::connection::forwarded_servers()?;
            let found: Vec<&ForwardedServer> = routes
                .iter()
                .filter(|route| route.key == name || route.host() == Some(name))
                .collect();
            let route = match found.as_slice() {
                [route] => *route,
                [] => bail!("no forwarded connection for {name}; connect through the GUI first"),
                _ => bail!("multiple connections match {name}; use the full connection key"),
            };
            Client::connect(Loopback(route.port), Some(route.token)).await?
        }
        None => Client::local().await?,
    };
    let info = client.server_info().await?;
    Ok((client, info))
}
