use std::io;
use std::time::Duration;

#[derive(Clone)]
pub struct Authorization {
    token: Option<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>,
}

impl tonic::service::Interceptor for Authorization {
    fn call(
        &mut self,
        mut request: tonic::Request<()>,
    ) -> Result<tonic::Request<()>, tonic::Status> {
        if let Some(token) = &self.token {
            request
                .metadata_mut()
                .insert("authorization", token.clone());
        }
        Ok(request)
    }
}

#[derive(Clone)]
pub struct Client {
    pub rpc: tty7_proto::v1::tty7_service_client::Tty7ServiceClient<
        tonic::service::interceptor::InterceptedService<tonic::transport::Channel, Authorization>,
    >,
}

impl Client {
    #[cfg(feature = "tcp")]
    pub async fn local() -> Result<Self, tonic::Status> {
        let path =
            endpoint_path().map_err(|error| tonic::Status::unavailable(error.to_string()))?;
        let bytes = tokio::fs::read(path)
            .await
            .map_err(|error| tonic::Status::unavailable(error.to_string()))?;
        let runtime: tty7_common::config::ServerRuntime = serde_json::from_slice(&bytes)
            .map_err(|error| tonic::Status::failed_precondition(error.to_string()))?;
        let (Some(port), Some(token)) = (runtime.port, runtime.token) else {
            return Err(tonic::Status::unavailable("server is not listening"));
        };
        Self::connect(tty7_transport::Loopback(port.get()), Some(token)).await
    }

    #[cfg(feature = "tcp")]
    pub async fn open_local() -> Result<(Self, tty7_proto::v1::ServerInfo), tonic::Status> {
        let mut client = Self::local().await?;
        let info = client.server_info().await?;
        Ok((client, info))
    }

    pub async fn connect(
        transport: impl tty7_transport::Transport,
        token: Option<uuid::Uuid>,
    ) -> Result<Self, tonic::Status> {
        let channel = transport
            .connect()
            .await
            .map_err(|error| tonic::Status::unavailable(error.to_string()))?;
        Ok(Self {
            rpc: tty7_proto::v1::tty7_service_client::Tty7ServiceClient::with_interceptor(
                channel,
                Authorization {
                    token: token.map(|token| format!("Bearer {token}").parse().unwrap()),
                },
            )
            .max_decoding_message_size(64 * 1024 * 1024)
            .max_encoding_message_size(64 * 1024 * 1024),
        })
    }

    pub async fn open(
        transport: impl tty7_transport::Transport,
        token: Option<uuid::Uuid>,
    ) -> Result<(Self, tty7_proto::v1::ServerInfo), tonic::Status> {
        let mut client = Self::connect(transport, token).await?;
        let info = client.server_info().await?;
        Ok((client, info))
    }

    pub async fn server_info(&mut self) -> Result<tty7_proto::v1::ServerInfo, tonic::Status> {
        let mut request = tonic::Request::new(tty7_proto::v1::GetServerInfoRequest {});
        request.set_timeout(Duration::from_secs(10));
        let info = self.rpc.get_server_info(request).await?.into_inner();
        if info.api_version != Some(tty7_proto::API_VERSION) {
            return Err(tonic::Status::failed_precondition(format!(
                "server API v{} (version {}) is incompatible with API v{}",
                info.api_version.unwrap_or_default(),
                info.version.as_deref().unwrap_or_default(),
                tty7_proto::API_VERSION,
            )));
        }
        Ok(info)
    }
}

pub fn endpoint_path() -> io::Result<std::path::PathBuf> {
    tty7_common::paths::config_path("runtime.json")
        .ok_or_else(|| io::Error::other("server configuration directory is unavailable"))
}

pub fn recorded_pid() -> Option<u32> {
    tty7_common::config::read_json::<tty7_common::config::ServerRuntime>(&endpoint_path().ok()?)
        .ok()??
        .pid
}

pub fn forwarded_servers() -> io::Result<Vec<tty7_common::config::ForwardedServer>> {
    let path = tty7_common::paths::config_path("connections.json")
        .ok_or_else(|| io::Error::other("user directory is unavailable"))?;
    Ok(tty7_common::config::read_json(&path)?.unwrap_or_default())
}
