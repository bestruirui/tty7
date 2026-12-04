#[cfg(feature = "iroh")]
pub mod iroh;
#[cfg(feature = "tcp")]
pub mod tcp;

#[cfg(feature = "tcp")]
pub use tcp::Loopback;

pub trait Transport {
    fn connect(
        self,
    ) -> impl Future<Output = Result<tonic::transport::Channel, tonic::transport::Error>> + Send;
}
