mod artifacts;
mod backup;
mod controls;
mod queries;
mod queue;
mod requests;
mod tasks;

use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension};

pub(crate) use self::queries::TaskFilters;
pub(crate) use self::tasks::{RecordedTask, RecoveryContext, TaskStatus};

const TASK_SCHEMA: &str = include_str!("task_schema.sql");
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
        match root.join(backup::QUARANTINE).symlink_metadata() {
            Ok(_) => anyhow::bail!("restored backup is quarantined for read-only reconciliation"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut db = Connection::open_with_flags(root.join("runtime.db"), flags)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = OFF;")?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut columns = tx.prepare("SELECT name FROM pragma_table_info('tasks')")?;
        let names = columns
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(columns);
        let migrating = !names.iter().any(|name| name == "project_id");
        let mut legacy_locks = Vec::new();
        if names.is_empty() {
            tx.execute_batch(TASK_SCHEMA)?;
        } else if migrating {
            let workers = if names.iter().any(|name| name == "worker_id") {
                let mut query = tx.prepare("SELECT id FROM workers")?;
                query
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            } else {
                vec!["default".to_owned()]
            };
            for worker in workers {
                legacy_locks.push(
                    lock_file(&root.join(worker_lock_name(&worker)?))?
                        .context("stop the old foreground runners before upgrading")?,
                );
            }
            if !names.iter().any(|name| name == "worker_id") {
                tx.execute_batch(
                    "ALTER TABLE tasks ADD COLUMN worker_id TEXT NOT NULL DEFAULT 'default';",
                )?;
            }
            tx.execute_batch(&TASK_SCHEMA.replace("IF NOT EXISTS tasks", "tasks_upgrade"))?;
            let fields = "task_id,worker_id,idempotency_key,spec_hash,spec_json,repo,base_commit,
                status,phase,attention,reason,thread_id,turn_id,native_status,settlement_json,
                submitted_at_ms,started_at_ms,updated_at_ms,finished_at_ms";
            tx.execute_batch(&format!(
                "INSERT INTO tasks_upgrade ({fields}) SELECT {fields} FROM tasks;
                DROP TABLE tasks; ALTER TABLE tasks_upgrade RENAME TO tasks;"
            ))?;
        }
        let needs_artifact_upgrade = tx.query_row(
            "SELECT instr(sql, 'change_set_manifest') = 0 FROM sqlite_master WHERE type='table' AND name='artifacts'",
            [], |row| row.get::<_,bool>(0),
        ).optional()?.unwrap_or(false);
        if needs_artifact_upgrade {
            let definition = SCHEMA
                .split_once("CREATE TABLE IF NOT EXISTS artifacts (")
                .context("missing artifact schema")?
                .1
                .split_once("\n);")
                .context("invalid artifact schema")?
                .0;
            tx.execute_batch(&format!(
                "CREATE TABLE artifacts_upgrade ({definition});
                INSERT INTO artifacts_upgrade SELECT * FROM artifacts;
                DROP TABLE artifacts;
                ALTER TABLE artifacts_upgrade RENAME TO artifacts;"
            ))?;
        }
        tx.execute_batch(SCHEMA)?;
        ensure!(
            !(migrating || needs_artifact_upgrade)
                || !tx.prepare("PRAGMA foreign_key_check")?.exists([])?,
            "invalid database references after migration"
        );
        tx.commit()?;
        db.execute_batch("PRAGMA foreign_keys = ON;")?;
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

pub(crate) fn worker_key(project: &str, worker: &str) -> String {
    if project == "default" {
        worker.to_owned()
    } else {
        format!("{project}.{worker}")
    }
}

pub(crate) fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn worker_lock_name(worker: &str) -> Result<String> {
    ensure!(
        worker.split_once('.').map_or_else(
            || valid_id(worker),
            |(project, name)| valid_id(project) && valid_id(name)
        ),
        "invalid worker ID"
    );
    Ok(if worker == "default" {
        "runner.lock".to_owned()
    } else {
        format!("runner-{worker}.lock")
    })
}

pub(crate) fn execution_mode(root: &Path, serve: bool) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("runtime.lock"))?;
    let result = if serve {
        file.try_lock()
    } else {
        file.try_lock_shared()
    };
    result.context("state directory is in use by an incompatible Runtime mode")?;
    Ok(file)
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
