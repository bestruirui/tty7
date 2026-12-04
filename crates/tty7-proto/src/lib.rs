pub mod google {
    pub mod rpc {
        include!(concat!(env!("OUT_DIR"), "/google.rpc.rs"));
        include!(concat!(env!("OUT_DIR"), "/google.rpc.serde.rs"));
    }
}

pub mod tty7 {
    pub mod v1 {
        tonic::include_proto!("tty7.v1");
        include!(concat!(env!("OUT_DIR"), "/tty7.v1.serde.rs"));
    }
}

pub use tty7::v1;
