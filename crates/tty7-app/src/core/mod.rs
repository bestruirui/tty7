pub mod actions;
pub mod cli_install;
pub mod config;
pub mod default_terminal;
pub mod explorer_context_menu;
pub mod keychain;
pub mod notifications;
pub mod rate_meter;
pub mod remote;
pub mod session;
#[cfg(target_os = "windows")]
pub mod toast_activator;
pub mod update;
pub mod window_state;
pub static QUITTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub mod launch;
pub mod server;
pub mod ssh;
