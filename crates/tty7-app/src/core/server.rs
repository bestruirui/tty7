use std::sync::{Arc, RwLock};

use tty7_client::Client;
use tty7_client::v1::{ServerInfo, State};
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct HostId(pub u64);

impl HostId {
    pub const LOCAL: HostId = HostId(0);

    pub fn from_connection_key(key: &str) -> HostId {
        let h = fnv1a64(key.as_bytes());
        HostId(if h == 0 { 1 } else { h })
    }

    pub fn is_local(self) -> bool {
        self == HostId::LOCAL
    }
}

pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

pub struct Host {
    pub id: HostId,
    pub client: Arc<Client>,
    pub info: ServerInfo,
    pub state: Arc<RwLock<Arc<State>>>,
    pub updates: smol::channel::Receiver<Result<(), String>>,
    inventory: tokio::sync::Mutex<
        Option<(
            std::time::Instant,
            Vec<i32>,
            tty7_client::v1::ListShellsResponse,
        )>,
    >,
    task: tokio::task::JoinHandle<()>,
}

impl Host {
    pub async fn connect(id: HostId, mut client: Client) -> Result<Arc<Self>, tonic::Status> {
        let info = client.server_info().await?;
        Self::subscribe(id, client, info).await
    }

    pub async fn subscribe(
        id: HostId,
        mut client: Client,
        info: ServerInfo,
    ) -> Result<Arc<Self>, tonic::Status> {
        let mut subscription = tty7_client::state::Subscription::open(&mut client).await?;
        let state = Arc::new(RwLock::new(Arc::new(subscription.state.clone())));
        let shared = state.clone();
        let (changed, updates) = smol::channel::bounded(1);
        let task = tokio::spawn(async move {
            loop {
                match subscription.next().await {
                    Ok(_) => {
                        *shared.write().unwrap() = Arc::new(subscription.state.clone());
                        // The shared state includes every batch; one pending notification is enough.
                        let _ = changed.try_send(Ok(()));
                    }
                    Err(error) => {
                        let _ = changed.send(Err(error.to_string())).await;
                        return;
                    }
                }
            }
        });
        Ok(Arc::new(Self {
            id,
            client: Arc::new(client),
            info,
            state,
            updates,
            inventory: Default::default(),
            task,
        }))
    }

    pub fn connected(&self) -> bool {
        !self.task.is_finished()
    }

    pub async fn invalidate_inventory(&self) {
        *self.inventory.lock().await = None;
    }

    pub async fn shell_inventory(
        &self,
    ) -> Result<(Vec<i32>, tty7_client::v1::ListShellsResponse), tonic::Status> {
        let requested = std::time::Instant::now();
        let mut cached = self.inventory.lock().await;
        if let Some((at, agents, shells)) = cached.as_ref()
            && *at >= requested
        {
            return Ok((agents.clone(), shells.clone()));
        }
        let mut agents_rpc = self.client.rpc.clone();
        let mut shells_rpc = self.client.rpc.clone();
        let (agents, shells) = tokio::try_join!(
            agents_rpc.list_installed_agents(tty7_client::v1::ListInstalledAgentsRequest {}),
            shells_rpc.list_shells(tty7_client::v1::ListShellsRequest {}),
        )?;
        let result = (agents.into_inner().agents, shells.into_inner());
        *cached = Some((
            std::time::Instant::now(),
            result.0.clone(),
            result.1.clone(),
        ));
        Ok(result)
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("tty7-network")
            .build()
            .unwrap()
    })
}
