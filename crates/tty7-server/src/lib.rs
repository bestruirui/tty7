pub mod agent;
pub mod agent_hooks;
pub mod auth;
pub mod config;
pub mod git;
pub mod grpc;
#[cfg(unix)]
pub mod handoff;
mod mobile_access;
pub mod saved;
pub mod shells;
pub mod state;
pub mod terminal;

#[cfg(windows)]
pub fn stop_event_name(pid: u32, token: uuid::Uuid) -> Vec<u16> {
    format!("Global\\tty7-stop-{pid}-{token}\0")
        .encode_utf16()
        .collect()
}
