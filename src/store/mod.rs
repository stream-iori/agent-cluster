mod artifacts;
mod requests;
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
        let mut db = Connection::open_with_flags(root.join("runtime.db"), flags)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut columns = tx.prepare("SELECT name FROM pragma_table_info('tasks')")?;
        let names = columns
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(columns);
        let _migration_lock = if !names.is_empty() && !names.iter().any(|name| name == "worker_id")
        {
            let lock = lock_file(&root.join("runner.lock"))?
                .context("stop the old foreground runner before upgrading")?;
            tx.execute_batch(
                "ALTER TABLE tasks ADD COLUMN worker_id TEXT NOT NULL DEFAULT 'default';",
            )?;
            Some(lock)
        } else {
            None
        };
        tx.execute_batch(SCHEMA)?;
        tx.commit()?;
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

    pub fn register_worker(&self, worker: &str) -> Result<()> {
        worker_lock_name(worker)?;
        self.db
            .execute("INSERT OR IGNORE INTO workers(id) VALUES (?1)", [worker])?;
        Ok(())
    }

    pub fn try_lock_runner(&self, worker: &str) -> Result<Option<File>> {
        lock_file(&self.root.join(worker_lock_name(worker)?))
    }
}

fn worker_lock_name(worker: &str) -> Result<String> {
    ensure!(
        !worker.is_empty()
            && worker.len() <= 64
            && worker
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "invalid worker ID"
    );
    Ok(if worker == "default" {
        "runner.lock".to_owned()
    } else {
        format!("runner-{worker}.lock")
    })
}

fn lock_file(path: &Path) -> Result<Option<File>> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(error) => Err(error.into()),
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
