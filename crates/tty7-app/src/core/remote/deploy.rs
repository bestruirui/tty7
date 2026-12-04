use std::sync::Arc;
use std::time::Duration;

use crate::core::ssh::command::{ExecOutput, exec};

use crate::core::ssh::sftp::{SftpEntryKind, SftpManager, SftpOp, SftpOpResult};
use crate::core::ssh::{SshConnection, SshManager};

use super::{RemoteOps, RemoteStat, windows_host};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

impl RemoteOps for Arc<SshConnection> {
    fn home_dir(&self) -> Result<String, String> {
        match SftpManager::global().op(
            self,
            &SftpOp::Realpath {
                path: ".".to_string(),
            },
        )? {
            SftpOpResult::Link(path) if path.starts_with('/') => Ok(path),
            SftpOpResult::Link(path) => Err(format!(
                "the remote resolved its home to {path:?}, which is not absolute"
            )),
            other => Err(format!(
                "unexpected SFTP reply resolving the home directory: {other:?}"
            )),
        }
    }

    fn run(&self, cmd: &str) -> Result<ExecOutput, String> {
        SshManager::global().handle().block_on(async {
            match tokio::time::timeout(COMMAND_TIMEOUT, exec(self, cmd)).await {
                Ok(result) => result,
                Err(_) => Err(format!(
                    "the remote did not finish `{}` within {COMMAND_TIMEOUT:?}",
                    windows_host::label(cmd)
                )),
            }
        })
    }

    fn stat(&self, path: &str) -> Result<Option<RemoteStat>, String> {
        match SftpManager::global().op(
            self,
            &SftpOp::Stat {
                path: path.to_string(),
            },
        ) {
            Ok(SftpOpResult::Stat(entry)) => Ok(Some(RemoteStat {
                mode: entry.permissions,
                is_dir: entry.kind == SftpEntryKind::Dir,
            })),
            Ok(other) => Err(format!("unexpected SFTP reply for stat: {other:?}")),
            Err(e) if is_not_found(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn mkdir(&self, path: &str) -> Result<(), String> {
        match SftpManager::global().op(
            self,
            &SftpOp::Mkdir {
                path: path.to_string(),
            },
        ) {
            Ok(_) => Ok(()),
            Err(e) => match self.stat(path) {
                Ok(Some(stat)) if stat.is_dir => Ok(()),
                _ => Err(e),
            },
        }
    }

    fn chmod(&self, path: &str, mode: u32) -> Result<(), String> {
        SftpManager::global()
            .op(
                self,
                &SftpOp::Chmod {
                    path: path.to_string(),
                    mode,
                },
            )
            .map(|_| ())
    }

    fn put(&self, path: &str, bytes: &[u8]) -> Result<(), String> {
        SftpManager::global().put_bytes(self, path, bytes, &|_| {})
    }

    fn put_with_progress(
        &self,
        path: &str,
        bytes: &[u8],
        on_progress: &(dyn Fn(u64) + Send + Sync),
    ) -> Result<(), String> {
        SftpManager::global().put_bytes(self, path, bytes, on_progress)
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        SftpManager::global()
            .op(
                self,
                &SftpOp::Rename {
                    from: from.to_string(),
                    to: to.to_string(),
                },
            )
            .map(|_| ())
    }

    fn remove_file(&self, path: &str) -> Result<(), String> {
        SftpManager::global()
            .op(
                self,
                &SftpOp::RemoveFile {
                    path: path.to_string(),
                },
            )
            .map(|_| ())
    }

    fn list_dir(&self, path: &str) -> Result<Option<Vec<String>>, String> {
        match SftpManager::global().list(self, path) {
            Ok(entries) => Ok(Some(entries.into_iter().map(|e| e.name).collect())),
            Err(e) if is_not_found(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

fn is_not_found(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("no such file")
        || lower.contains("nosuchfile")
        || lower.contains("not found")
        || lower.contains("does not exist")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_files_are_recognised_across_server_wordings() {
        for msg in [
            "2: No such file",
            "No such file or directory",
            "NoSuchFile",
            "file not found",
            "The system cannot find the path specified: does not exist",
        ] {
            assert!(is_not_found(msg), "{msg:?} means absent");
        }
    }

    #[test]
    fn real_failures_are_not_mistaken_for_absence() {
        for msg in [
            "3: Permission denied",
            "4: Failure",
            "no space left on device",
            "disk quota exceeded",
            "connection reset by peer",
        ] {
            assert!(!is_not_found(msg), "{msg:?} is a failure, not an absence");
        }
    }
}
