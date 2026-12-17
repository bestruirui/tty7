mod boxdraw;
pub mod element;
pub mod fps;
mod grid;
pub(crate) mod images;
pub mod input;
mod loopback;
pub mod palette;
pub(crate) mod remote;
pub(crate) mod scrollbar;
pub mod search;
pub mod view;

pub use remote::{PaneRoute, PaneWorkspace, RemoteTerminal};
