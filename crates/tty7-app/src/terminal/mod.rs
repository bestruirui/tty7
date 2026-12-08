mod boxdraw;
pub mod element;
pub mod fps;
mod grid;
pub(crate) mod images;
pub mod input;
mod loopback;
mod notifications;
pub mod palette;
pub(crate) mod remote;
pub(crate) mod scrollbar;
pub mod search;
mod size;
pub mod view;

#[cfg(any(target_os = "windows", target_os = "macos"))]
pub(crate) use notifications::init_notifications;
#[cfg(target_os = "windows")]
pub(crate) use notifications::toast_activated;
pub use remote::{PaneRoute, PaneWorkspace, RemoteTerminal};
pub use size::TermSize;
