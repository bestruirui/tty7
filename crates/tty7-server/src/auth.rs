use std::collections::HashSet;
use std::sync::RwLock;

use tonic::{Request, Status};
use tty7_transport::iroh::EndpointId;

pub struct Auth {
    bearer: String,
    devices: RwLock<HashSet<EndpointId>>,
}

impl Auth {
    pub fn new(token: uuid::Uuid, devices: HashSet<EndpointId>) -> Self {
        Self {
            bearer: format!("Bearer {token}"),
            devices: RwLock::new(devices),
        }
    }

    pub fn authorize<T>(&self, request: &Request<T>) -> Result<(), Status> {
        if let Some(peer) = request.extensions().get::<EndpointId>() {
            return if self.devices.read().unwrap().contains(peer) {
                Ok(())
            } else {
                Err(Status::permission_denied("device is not paired"))
            };
        }
        let bearer = request
            .metadata()
            .get("authorization")
            .ok_or_else(|| Status::unauthenticated("authorization is required"))?;
        if bearer.as_bytes() == self.bearer.as_bytes() {
            Ok(())
        } else {
            Err(Status::unauthenticated("invalid authorization"))
        }
    }

    pub fn pair(&self, peer: EndpointId) {
        self.devices.write().unwrap().insert(peer);
    }

    pub fn revoke(&self, peer: &EndpointId) {
        self.devices.write().unwrap().remove(peer);
    }
}
