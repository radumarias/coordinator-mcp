//! The state file: one writer, replaced whole, readable by its owner only.

use std::fs::{File, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use tokio::sync::Mutex;

use crate::model::State;

pub struct Store {
    file: PathBuf,
    state: Mutex<State>,
    /// Held for as long as the store is open, so two coordinators can't share a folder.
    _lock: File,
}

impl Store {
    pub fn open(dir: &Path) -> Result<Store> {
        create_private_dir(dir)?;
        let lock = File::create(dir.join("lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => bail!("a coordinator is already running on {}", dir.display()),
            Err(TryLockError::Error(e)) => return Err(e).context("can't lock the data folder"),
        }
        let file = dir.join("state.json");
        let state = match std::fs::read_to_string(&file) {
            Ok(text) => serde_json::from_str(&text).with_context(|| format!("{} is damaged", file.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(e) => return Err(e).with_context(|| format!("can't read {}", file.display())),
        };
        Ok(Store { file, state: Mutex::new(state), _lock: lock })
    }

    pub async fn read<T>(&self, f: impl FnOnce(&State) -> T) -> T {
        f(&*self.state.lock().await)
    }

    /// Changes the state and saves it. When `f` or saving fails, nothing changes.
    pub async fn update<T>(&self, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        let mut state = self.state.lock().await;
        let mut next = state.clone();
        let value = f(&mut next)?;
        write_private(&self.file, serde_json::to_string(&next)?.as_bytes()).context("can't save the state")?;
        *state = next;
        Ok(value)
    }
}

pub fn create_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("can't create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Replaces a file in one step. A temporary file is created with owner-only access.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("no parent folder")?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}
