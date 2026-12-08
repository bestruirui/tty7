pub mod checksums;
pub mod config;
pub mod crash;
#[cfg(feature = "download")]
pub mod download;
pub mod logfile;
pub mod paths;
pub mod proc;
#[cfg(feature = "download")]
pub mod proxy;
pub mod shell;
pub mod singleton;
#[cfg(windows)]
pub mod winstr;

pub mod path;
pub mod shell_quote;
