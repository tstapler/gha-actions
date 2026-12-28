//! Records what the collector accepted, so each run attempt is sent once.

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Longer than the longest window, so a short manual run never forgets what a long one still lists.
const RETENTION: TimeDelta = TimeDelta::days(120);

pub struct State {
    path: PathBuf,
    sent: BTreeMap<String, DateTime<Utc>>,
    /// Held until drop, so overlapping invocations take turns.
    _lock: File,
}

impl State {
    pub fn load(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let lock_path = path.with_extension("lock");
        let lock =
            File::create(&lock_path).with_context(|| format!("create {}", lock_path.display()))?;
        lock.lock()
            .with_context(|| format!("lock {}", lock_path.display()))?;
        let sent = match std::fs::read(path) {
            Ok(body) => serde_json::from_slice(&body).with_context(|| {
                format!(
                    "{} is not valid JSON; delete it to export again",
                    path.display()
                )
            })?,
            Err(e) if e.kind() == ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        Ok(Self {
            path: path.to_path_buf(),
            sent,
            _lock: lock,
        })
    }

    pub fn contains(&self, key: &str) -> bool {
        self.sent.contains_key(key)
    }

    /// Marks `keys` sent, forgets old entries, and replaces the file atomically.
    pub fn record(&mut self, keys: Vec<String>, now: DateTime<Utc>) -> Result<()> {
        self.sent.extend(keys.into_iter().map(|k| (k, now)));
        self.sent.retain(|_, at| now - *at < RETENTION);
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(&self.sent)?)
            .with_context(|| format!("write {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path)
            .with_context(|| format!("replace {}", self.path.display()))
    }
}
