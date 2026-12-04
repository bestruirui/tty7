pub mod command;
#[cfg(unix)]
pub(crate) mod inherited;
pub(crate) mod kitty_graphics;
pub mod osc;
pub mod pane;

pub(crate) mod process;

pub(crate) mod shell_integration;
#[cfg(any(windows, test))]
pub(crate) mod windows_env;

pub(crate) mod clipboard;
