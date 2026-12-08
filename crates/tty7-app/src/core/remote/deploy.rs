use std::sync::Arc;
use std::time::Duration;

use crate::core::ssh::command::{ExecOutput, exec};

use crate::core::ssh::sftp::SftpManager;
use crate::core::ssh::{SshConnection, SshManager};

use super::{RemoteOps, RemoteStat, windows_host};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

impl RemoteOps for Arc<SshConnection> {
    fn home_dir(&self) -> Result<String, String> {
        let path = SftpManager::global()
            .op(self, |sftp| async move {
                sftp.canonicalize(".").await.map_err(anyhow::Error::from)
            })
            .map_err(|error| error.to_string())?;
        if !path.starts_with('/') {
            return Err(format!(
                "the remote resolved its home to {path:?}, which is not absolute"
            ));
        }
        Ok(path)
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
        match SftpManager::global().op(self, |sftp| async move {
            sftp.metadata(path).await.map_err(anyhow::Error::from)
        }) {
            Ok(attrs) => Ok(Some(RemoteStat {
                mode: attrs.permissions.unwrap_or(0),
                is_dir: attrs.is_dir(),
            })),
            Err(error) if is_not_found(&error) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    fn mkdir(&self, path: &str) -> Result<(), String> {
        match SftpManager::global().op(self, |sftp| async move {
            sftp.create_dir(path).await.map_err(anyhow::Error::from)
        }) {
            Ok(()) => Ok(()),
            Err(error) => match self.stat(path) {
                Ok(Some(stat)) if stat.is_dir => Ok(()),
                _ => Err(error.to_string()),
            },
        }
    }

    fn chmod(&self, path: &str, mode: u32) -> Result<(), String> {
        SftpManager::global()
            .op(self, |sftp| async move {
                let mut attrs = russh_sftp::protocol::FileAttributes::empty();
                attrs.permissions = Some(mode);
                sftp.set_metadata(path, attrs)
                    .await
                    .map_err(anyhow::Error::from)
            })
            .map_err(|error| error.to_string())
    }

    fn put(&self, path: &str, bytes: &[u8]) -> Result<(), String> {
        SftpManager::global()
            .put_bytes(self, path, bytes, &|_| {})
            .map_err(|error| error.to_string())
    }

    fn put_with_progress(
        &self,
        path: &str,
        bytes: &[u8],
        on_progress: &(dyn Fn(u64) + Send + Sync),
    ) -> Result<(), String> {
        SftpManager::global()
            .put_bytes(self, path, bytes, on_progress)
            .map_err(|error| error.to_string())
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        SftpManager::global()
            .op(self, |sftp| async move {
                sftp.rename(from, to).await.map_err(anyhow::Error::from)
            })
            .map_err(|error| error.to_string())
    }

    fn remove_file(&self, path: &str) -> Result<(), String> {
        SftpManager::global()
            .op(self, |sftp| async move {
                sftp.remove_file(path).await.map_err(anyhow::Error::from)
            })
            .map_err(|error| error.to_string())
    }

    fn list_dir(&self, path: &str) -> Result<Option<Vec<String>>, String> {
        match SftpManager::global().list(self, path) {
            Ok(entries) => Ok(Some(entries)),
            Err(e) if is_not_found(&e) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }
}

fn is_not_found(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref::<russh_sftp::client::error::Error>(),
        Some(russh_sftp::client::error::Error::Status(status))
            if status.status_code == russh_sftp::protocol::StatusCode::NoSuchFile)
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh_sftp::client::error::Error;
    use russh_sftp::protocol::{Status, StatusCode};

    #[test]
    fn absence_is_decided_by_status_code() {
        for (status_code, message, missing) in [
            (StatusCode::NoSuchFile, "missing", true),
            (StatusCode::PermissionDenied, "file not found", false),
            (StatusCode::Failure, "No such file", false),
        ] {
            let error = Error::Status(Status {
                id: 0,
                status_code,
                error_message: message.into(),
                language_tag: String::new(),
            });
            assert_eq!(is_not_found(&error.into()), missing);
        }
    }
}
