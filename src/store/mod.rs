mod artifacts;
mod tasks;

use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags};

pub(crate) use self::tasks::{RecordedTask, RecoveryContext, TaskStatus};

const SCHEMA: &str = include_str!("schema.sql");

pub struct Store {
    root: PathBuf,
    db: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .with_context(|| format!("create state directory {}", path.display()))?;
        Self::open_writable(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )
    }

    pub fn open_existing(path: &Path) -> Result<Self> {
        Self::open_writable(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
    }

    fn open_writable(path: &Path, flags: OpenFlags) -> Result<Self> {
        let root = private_directory(path)?;
        let db = Connection::open_with_flags(root.join("runtime.db"), flags)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")?;
        db.execute_batch(SCHEMA)?;
        Ok(Self { root, db })
    }

    pub fn open_read_only(path: &Path) -> Result<Self> {
        let root = private_directory(path)?;
        let db =
            Connection::open_with_flags(root.join("runtime.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)
                .context("open existing Runtime database")?;
        db.busy_timeout(Duration::from_secs(5))?;
        Ok(Self { root, db })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn try_lock_runner(&self) -> Result<Option<File>> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.root.join("runner.lock"))?;
        match lock.try_lock() {
            Ok(()) => Ok(Some(lock)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

fn private_directory(path: &Path) -> Result<PathBuf> {
    let path = path.canonicalize().context("resolve state directory")?;
    let metadata = path.metadata()?;
    ensure!(
        metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0,
        "state directory {} must be private (0700)",
        path.display()
    );
    Ok(path)
}
