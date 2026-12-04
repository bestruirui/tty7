//! The one record the auto-updater leaves behind about how an install ended.
//!
//! The updater is a separate process the GUI never waits on: the GUI quits as
//! soon as the helper is spawned, and the helper's only other channel is
//! `update.log`, which nobody reads unprompted. An install that failed
//! therefore looked exactly like one still in flight — and because launching
//! the helper had already cleared the prompt state, the same version simply
//! asked again (issue #540). This file closes that channel: the helper writes
//! it on every terminal path it can still reach, and the next GUI launch
//! merges it into the on-disk update state and deletes it.
//!
//! Both sides live in different binaries (`tty7-app` reads, `tty7-updater`
//! writes), so the schema lives here where neither can drift from the other.

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UpdateOutcome {
    /// The version the attempt tried to install.
    pub version: String,
    pub ok: bool,
    /// Why it failed. Always present when `ok` is false — a failure without
    /// a reason is exactly the silent failure this file exists to kill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use tty7_common::config::read_json;

    #[test]
    fn outcome_round_trips_through_the_file() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("update-outcome.json");

        assert_eq!(read_json::<UpdateOutcome>(&path).unwrap(), None);

        let failure = UpdateOutcome {
            version: "27.0.0".to_string(),
            ok: false,
            detail: Some("the installer exited with exit code 5".to_string()),
        };
        tty7_common::config::write_json(&path, &failure, false).unwrap();
        assert_eq!(read_json::<UpdateOutcome>(&path).unwrap(), Some(failure));

        let success = UpdateOutcome {
            version: "27.0.0".to_string(),
            ok: true,
            detail: None,
        };
        tty7_common::config::write_json(&path, &success, false).unwrap();
        assert_eq!(read_json::<UpdateOutcome>(&path).unwrap(), Some(success));
        let stored: serde_json::Value = read_json(&path).unwrap().unwrap();
        assert!(stored.get("detail").is_none());
    }

    #[test]
    fn a_garbage_outcome_is_an_error_not_a_silent_miss() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("update-outcome.json");
        std::fs::write(&path, b"not json").unwrap();

        let error: std::io::Error = read_json::<UpdateOutcome>(&path).unwrap_err().into();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }
}
