use std::fs::{self, DirBuilder, File};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, backup::Backup};
use serde_json::{Value, json};

use super::{Store, private_directory};

const MANIFEST: &str = "backup.json";
pub(super) const QUARANTINE: &str = "restore-quarantine";

fn make_private(path: &Path) -> Result<()> {
    DirBuilder::new()
        .mode(0o700)
        .create(path)
        .with_context(|| format!("create new private directory {}", path.display()))?;
    File::open(
        path.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )?
    .sync_all()?;
    Ok(())
}

fn snapshot(source: &Connection, path: &Path) -> Result<()> {
    let mut destination = Connection::open(path)?;
    Backup::new(source, &mut destination)?.run_to_completion(
        128,
        Duration::from_millis(25),
        None,
    )?;
    File::open(path)?.sync_all()?;
    Ok(())
}

fn copy_artifacts(database: &Connection, source: &Path, destination: &Path) -> Result<usize> {
    let mut stmt = database.prepare(
        "SELECT min(artifact_id),sha256,size_bytes FROM artifacts GROUP BY sha256,size_bytes",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(super::artifacts::Artifact {
            artifact_id: r.get(0)?,
            sha256: r.get(1)?,
            size_bytes: r.get(2)?,
            task_id: String::new(),
            kind: String::new(),
        })
    })?;
    let folder = destination.join("artifacts");
    make_private(&folder)?;
    let mut count = 0;
    for artifact in rows {
        let artifact = artifact?;
        ensure!(
            artifact.sha256.len() == 64
                && artifact
                    .sha256
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
            "invalid artifact digest in backup"
        );
        let body = super::artifacts::read_verified(
            &source.join("artifacts").join(&artifact.sha256),
            &artifact,
        )?;
        let path = folder.join(&artifact.sha256);
        fs::write(&path, body)?;
        File::open(path)?.sync_all()?;
        count += 1;
    }
    File::open(folder)?.sync_all()?;
    Ok(count)
}

impl Store {
    pub(crate) fn backup(&self, out: &Path) -> Result<Value> {
        make_private(out)?;
        snapshot(&self.db, &out.join("runtime.db"))?;
        let copy =
            Connection::open_with_flags(out.join("runtime.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let count = copy_artifacts(&copy, self.root(), out)?;
        let manifest = out.join(MANIFEST);
        fs::write(
            &manifest,
            serde_json::to_vec(&json!({"version":1,"artifact_blobs":count}))?,
        )?;
        File::open(manifest)?.sync_all()?;
        File::open(out)?.sync_all()?;
        Ok(json!({"state":"backed_up","artifact_blobs":count,"path":out}))
    }

    pub(crate) fn restore(from: &Path, destination: &Path) -> Result<Value> {
        let source = private_directory(from)?;
        let manifest: Value = serde_json::from_slice(&fs::read(source.join(MANIFEST))?)?;
        ensure!(manifest["version"] == 1, "unsupported backup version");
        let db = Connection::open_with_flags(
            source.join("runtime.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        ensure!(
            db.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))? == "ok",
            "backup failed SQLite validation"
        );
        make_private(destination)?;
        let marker = destination.join(QUARANTINE);
        let guard = File::create(&marker)?;
        guard.sync_all()?;
        File::open(destination)?.sync_all()?;
        let count = copy_artifacts(&db, &source, destination)?;
        ensure!(
            manifest["artifact_blobs"] == count,
            "backup artifact count differs from manifest"
        );
        snapshot(&db, &destination.join("runtime.db"))?;
        File::open(destination)?.sync_all()?;
        Ok(json!({"state":"restore_quarantine","artifact_blobs":count,"path":destination}))
    }

    pub fn is_quarantined(&self) -> bool {
        self.root.join(QUARANTINE).symlink_metadata().is_ok()
    }
}
