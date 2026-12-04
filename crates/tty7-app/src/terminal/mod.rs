mod boxdraw;
mod color_scheme;
mod command_cursor;
mod composer;
pub mod element;
pub mod fps;
pub(crate) mod images;
pub mod input;
mod loopback;
mod notifications;
pub mod palette;
pub(crate) mod remote;
pub(crate) mod scrollbar;
pub mod search;
mod size;
mod smart_select;
pub mod view;

#[cfg(all(test, target_os = "windows"))]
pub(crate) use notifications::notify_desktop_for_pane;
#[cfg(target_os = "windows")]
pub(crate) use notifications::toast_activated;
pub use remote::{PaneRoute, PaneWorkspace, RemoteTerminal};
pub use size::TermSize;

pub(crate) mod paste;
