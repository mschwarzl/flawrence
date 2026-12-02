//! Run manifest and directory lock that let `--resume` pick up an interrupted run.
//!
//! The artifacts directory is the only state a run leaves behind. The manifest
//! records which run wrote it and whether it finished, so a rerun with the same
//! parameters can tell "complete, do nothing" from "stopped, continue". The lock
//! tells a dead run from a live one: the operating system drops it when the
//! process dies, however it dies.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use crate::prewarm::target_commit;

const MANIFEST_FILE: &str = "run.json";
const LOCK_FILE: &str = "run.lock";

/// How far a run got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Started and never recorded as finished: killed, frozen or crashed.
    Running,
    /// Ended without finishing its work: cancelled subagents or a failed run.
    Interrupted,
    /// Finished normally. `--resume` does nothing for such a run.
    Completed,
}

/// The identity and progress of the run that owns an artifacts directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunManifest {
    /// Agent the run started with.
    pub agent: String,
    /// The query the run started with.
    pub query: String,
    /// Target directory the agent analysed.
    pub directory: String,
    /// The target's HEAD when the run started, if it is a git repository.
    pub commit: Option<String>,
    /// Artifact session whose files belong to this run.
    pub session_id: String,
    /// Root task id. Checkpoint artifact names derive from it.
    pub task_id: String,
    /// How far the run got.
    pub status: RunStatus,
}

impl RunManifest {
    /// Describe a run that is starting now.
    #[must_use]
    pub fn started(
        agent: &str,
        query: &str,
        directory: &Path,
        session_id: &str,
        task_id: &str,
    ) -> Self {
        Self {
            agent: agent.to_string(),
            query: query.to_string(),
            directory: directory.display().to_string(),
            commit: target_commit(directory),
            session_id: session_id.to_string(),
            task_id: task_id.to_string(),
            status: RunStatus::Running,
        }
    }

    /// Read the manifest of an artifacts directory, or `None` if it has none.
    ///
    /// # Errors
    ///
    /// Returns an error if the file exists but cannot be read or parsed.
    pub fn load(artifacts_dir: &Path) -> Result<Option<Self>> {
        let path = artifacts_dir.join(MANIFEST_FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("failed to read {path:?}")),
        };
        serde_json::from_str(&text)
            .map(Some)
            .with_context(|| format!("failed to parse {path:?}"))
    }

    /// Write the manifest atomically, so a kill never leaves half a file.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be written.
    pub fn save(&self, artifacts_dir: &Path) -> Result<()> {
        let path = artifacts_dir.join(MANIFEST_FILE);
        let partial = artifacts_dir.join(format!("{MANIFEST_FILE}.tmp"));
        std::fs::write(&partial, serde_json::to_string_pretty(self)?)
            .with_context(|| format!("failed to write {partial:?}"))?;
        std::fs::rename(&partial, &path).with_context(|| format!("failed to replace {path:?}"))
    }

    /// Refuse to resume a run started with different parameters.
    ///
    /// # Errors
    ///
    /// Returns an error naming the first parameter that differs.
    pub fn ensure_matches(&self, agent: &str, query: &str, directory: &Path) -> Result<()> {
        let directory = directory.display().to_string();
        let differs = |what: &str, saved: &str, now: &str| {
            format!("cannot resume: the saved run used a different {what} ({saved:?}, now {now:?})")
        };
        if self.agent != agent {
            bail!(differs("agent", &self.agent, agent));
        }
        if self.query != query {
            bail!(differs("query", &self.query, query));
        }
        if self.directory != directory {
            bail!(differs("directory", &self.directory, &directory));
        }
        let commit = target_commit(Path::new(&directory));
        ensure!(
            self.commit == commit,
            differs(
                "target commit",
                self.commit.as_deref().unwrap_or("none"),
                commit.as_deref().unwrap_or("none")
            )
        );
        Ok(())
    }
}

/// Exclusive hold on an artifacts directory, released when dropped or when the
/// process ends.
#[derive(Debug)]
pub struct RunLock {
    _file: File,
}

impl RunLock {
    /// Take the directory's lock.
    ///
    /// # Errors
    ///
    /// Returns an error if another runner holds the lock or the lock file
    /// cannot be created.
    pub fn acquire(artifacts_dir: &Path) -> Result<Self> {
        let path: PathBuf = artifacts_dir.join(LOCK_FILE);
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("failed to open {path:?}"))?;
        file.try_lock().map_err(|_| {
            anyhow::anyhow!(
                "another flawrence-runner is using the artifacts directory '{}'",
                artifacts_dir.display()
            )
        })?;
        Ok(Self { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(directory: &Path) -> RunManifest {
        RunManifest::started(
            "security-review",
            "Review it",
            directory,
            "0badcafe",
            "task-1",
        )
    }

    #[test]
    fn missing_manifest_loads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(RunManifest::load(dir.path()).unwrap().is_none());
    }

    #[test]
    fn saved_manifest_round_trips_with_its_status() {
        let dir = tempfile::tempdir().unwrap();
        let mut saved = manifest(dir.path());
        saved.status = RunStatus::Interrupted;
        saved.save(dir.path()).unwrap();
        let loaded = RunManifest::load(dir.path()).unwrap().unwrap();
        assert_eq!(loaded.status, RunStatus::Interrupted);
        assert_eq!(loaded.task_id, "task-1");
        assert!(!dir.path().join("run.json.tmp").exists());
    }

    #[test]
    fn resume_refuses_a_different_query_or_agent() {
        let dir = tempfile::tempdir().unwrap();
        let saved = manifest(dir.path());
        saved
            .ensure_matches("security-review", "Review it", dir.path())
            .unwrap();
        let query = saved
            .ensure_matches("security-review", "Review more", dir.path())
            .unwrap_err();
        assert!(query.to_string().contains("different query"));
        let agent = saved
            .ensure_matches("threat-model", "Review it", dir.path())
            .unwrap_err();
        assert!(agent.to_string().contains("different agent"));
    }

    #[test]
    fn lock_is_exclusive_until_released() {
        let dir = tempfile::tempdir().unwrap();
        let held = RunLock::acquire(dir.path()).unwrap();
        assert!(RunLock::acquire(dir.path()).is_err());
        drop(held);
        // A sibling test's `git` child can hold the descriptor between fork and
        // exec, so the release may be seen a few milliseconds late.
        let released = (0..100).any(|_| {
            RunLock::acquire(dir.path()).is_ok() || {
                std::thread::sleep(std::time::Duration::from_millis(10));
                false
            }
        });
        assert!(released);
    }
}
