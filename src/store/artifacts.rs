use std::fs::{DirBuilder, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;
use tempfile::NamedTempFile;

use crate::contracts::sha256;

use super::Store;

#[derive(Debug, Serialize)]
pub struct Artifact {
    pub artifact_id: String,
    pub task_id: String,
    pub kind: String,
    pub sha256: String,
    pub size_bytes: u64,
}

impl Store {
    pub fn register_evaluation(&mut self, task_id: &str, body: &[u8]) -> Result<Artifact> {
        let evaluation: serde_json::Value =
            serde_json::from_slice(body).context("evaluation must be valid JSON")?;
        ensure!(evaluation.is_object(), "evaluation must be a JSON object");
        ensure!(
            self.task(task_id)?.view.status == "completed",
            "evaluation requires a completed task"
        );
        let artifact = self.stage_artifact(task_id, "evaluation", body)?;
        index_artifact(&self.db, &artifact)?;
        Ok(artifact)
    }

    pub fn artifacts(&self, task_id: &str) -> Result<Vec<Artifact>> {
        self.task(task_id)?;
        let mut query = self.db.prepare(
            "SELECT artifact_id, task_id, kind, sha256, size_bytes FROM artifacts
             WHERE task_id = ?1 ORDER BY kind, artifact_id",
        )?;
        Ok(query
            .query_map([task_id], artifact)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn artifact(&self, artifact_id: &str) -> Result<Artifact> {
        self.db
            .query_row(
                "SELECT artifact_id, task_id, kind, sha256, size_bytes FROM artifacts
                 WHERE artifact_id = ?1",
                [artifact_id],
                artifact,
            )
            .optional()?
            .with_context(|| format!("artifact {artifact_id} was not found"))
    }

    pub fn read_artifact(&self, artifact_id: &str) -> Result<Vec<u8>> {
        let artifact = self.artifact(artifact_id)?;
        read_verified(
            &self.root.join("artifacts").join(&artifact.sha256),
            &artifact,
        )
    }

    pub(super) fn stage_artifact(
        &self,
        task_id: &str,
        kind: &str,
        body: &[u8],
    ) -> Result<Artifact> {
        let digest = sha256(body);
        let artifact = Artifact {
            artifact_id: sha256(format!("{task_id}\n{kind}\n{digest}").as_bytes()),
            task_id: task_id.to_owned(),
            kind: kind.to_owned(),
            sha256: digest,
            size_bytes: body.len() as u64,
        };
        let directory = self.root.join("artifacts");
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)?;
        let path = directory.join(&artifact.sha256);
        let mut file = NamedTempFile::new_in(&directory)?;
        file.write_all(body)?;
        file.as_file().sync_all()?;
        if let Err(error) = file.persist_noclobber(&path) {
            if error.error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error.into());
            }
            read_verified(&path, &artifact)?;
        }
        File::open(directory)?.sync_all()?;
        File::open(&self.root)?.sync_all()?;
        Ok(artifact)
    }
}

fn artifact(row: &Row<'_>) -> rusqlite::Result<Artifact> {
    Ok(Artifact {
        artifact_id: row.get(0)?,
        task_id: row.get(1)?,
        kind: row.get(2)?,
        sha256: row.get(3)?,
        size_bytes: row.get(4)?,
    })
}

pub(super) fn index_artifact(db: &Connection, artifact: &Artifact) -> Result<()> {
    db.execute(
        "INSERT INTO artifacts (artifact_id, task_id, kind, sha256, size_bytes)
         VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(artifact_id) DO NOTHING",
        params![
            artifact.artifact_id,
            artifact.task_id,
            artifact.kind,
            artifact.sha256,
            artifact.size_bytes
        ],
    )?;
    Ok(())
}

fn read_verified(path: &Path, artifact: &Artifact) -> Result<Vec<u8>> {
    let file = File::open(path)
        .with_context(|| format!("artifact {} is unavailable", artifact.artifact_id))?;
    let mut bytes = Vec::new();
    file.take(artifact.size_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == artifact.size_bytes && sha256(&bytes) == artifact.sha256,
        "artifact {} failed verification",
        artifact.artifact_id
    );
    Ok(bytes)
}
