pub mod command;
pub mod osc;
pub mod pane;
pub(crate) mod screen;

pub(crate) mod process;

pub(crate) mod shell_integration;
#[cfg(windows)]
pub(crate) mod windows_env;
