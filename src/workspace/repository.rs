use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::contracts::{MAX_PATCH_BYTES, sha256, validate_repo_path};

use super::{Workspace, checked_git, git, git_bytes, git_command, repository_root};

pub(crate) type RepoSnapshot = BTreeMap<String, Option<FileVersion>>;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct FileVersion {
    sha256: String,
    mode: u32,
}

impl Workspace {
    fn repo_identity(&self) -> Result<()> {
        ensure!(
            self.path.canonicalize()? == self.path
                && repository_root(&self.path)? == self.path
                && self.registered()?
                && git(&self.path, &["rev-parse", "HEAD"])?.trim() == self.base_commit,
            "repository worktree identity or base changed"
        );
        Ok(())
    }

    fn repo_text(&self, path: &str, limit: usize) -> Result<Option<(Vec<u8>, u32)>> {
        validate_repo_path(path)?;
        let file = self.path.join(path);
        let mut ancestor = self.path.clone();
        for part in path.split('/') {
            ancestor.push(part);
            if let Ok(meta) = ancestor.symlink_metadata() {
                ensure!(
                    !meta.file_type().is_symlink(),
                    "symlink in repository path {path:?}"
                );
            }
        }
        match file.symlink_metadata() {
            Ok(meta) => {
                ensure!(
                    meta.is_file() && meta.len() <= limit as u64,
                    "unsupported file type or size for {path:?}"
                );
                let mut data = Vec::new();
                fs::File::open(&file)?
                    .take(limit as u64 + 1)
                    .read_to_end(&mut data)?;
                ensure!(
                    data.len() <= limit && !data.contains(&0) && std::str::from_utf8(&data).is_ok(),
                    "file {path:?} must be bounded UTF-8 text"
                );
                Ok(Some((
                    data,
                    if meta.permissions().mode() & 0o100 != 0 {
                        0o100755
                    } else {
                        0o100644
                    },
                )))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub fn repo_context(
        &self,
        paths: impl IntoIterator<Item = String>,
    ) -> Result<BTreeMap<String, Option<String>>> {
        let mut remaining = 64 * 1024;
        let mut files = BTreeMap::new();
        for path in paths {
            if files.contains_key(&path) {
                continue;
            }
            let content = self.repo_text(&path, remaining)?.map(|(bytes, _)| bytes);
            if let Some(bytes) = &content {
                remaining -= bytes.len();
            }
            files.insert(path, content.map(String::from_utf8).transpose()?);
        }
        Ok(files)
    }

    pub fn repo_snapshot(&self) -> Result<RepoSnapshot> {
        self.repo_identity()?;
        let output = git_bytes(
            &self.path,
            &[
                "status",
                "--porcelain=v1",
                "-z",
                "--no-renames",
                "--untracked-files=all",
                "--ignored=matching",
                "--ignore-submodules=none",
            ],
        )?;
        let mut snapshot = BTreeMap::new();
        let mut remaining = MAX_PATCH_BYTES;
        for entry in output
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
        {
            let state = entry.get(..3).context("invalid Git status")?;
            ensure!(
                matches!(state, b" M " | b" D " | b"?? "),
                "unsupported index, ignored file or worktree change"
            );
            let path = std::str::from_utf8(&entry[3..])?;
            let version = if let Some((bytes, mode)) = self.repo_text(path, remaining)? {
                remaining -= bytes.len();
                Some(FileVersion {
                    sha256: sha256(&bytes),
                    mode,
                })
            } else {
                None
            };
            ensure!(snapshot.len() < 128, "too many changes in worktree");
            snapshot.insert(path.to_owned(), version);
        }
        Ok(snapshot)
    }

    pub fn repo_patch(&self, snapshot: &RepoSnapshot) -> Result<Vec<u8>> {
        let index = tempfile::tempdir()?;
        let index = index.path().join("index");
        let indexed = || {
            let mut command = git_command(&self.path);
            command.env("GIT_INDEX_FILE", &index);
            command
        };
        checked_git(
            "read-tree",
            indexed().args(["read-tree", &self.base_commit]).output()?,
        )?;
        let mut remaining = MAX_PATCH_BYTES;
        for (path, version) in snapshot {
            let object = git_command(&self.path)
                .args(["cat-file", "-s", &format!("{}:{path}", self.base_commit)])
                .output()?;
            if object.status.success() {
                let size = String::from_utf8(object.stdout)?.trim().parse::<usize>()?;
                remaining = remaining
                    .checked_sub(size)
                    .context("original files exceed patch capture limit")?;
            }
            if let Some(version) = version {
                let (content, mode) = self
                    .repo_text(path, MAX_PATCH_BYTES)?
                    .context("file disappeared")?;
                ensure!(
                    sha256(&content) == version.sha256 && mode == version.mode,
                    "file changed during capture"
                );
                let mut child = git_command(&self.path)
                    .args(["hash-object", "-w", "--stdin", "--no-filters"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()?;
                let written = child
                    .stdin
                    .take()
                    .context("Git stdin unavailable")?
                    .write_all(&content);
                let object =
                    String::from_utf8(checked_git("hash-object", child.wait_with_output()?)?)?;
                written?;
                checked_git(
                    "update-index",
                    indexed()
                        .args([
                            "update-index",
                            "--add",
                            "--cacheinfo",
                            &format!("{mode:o}"),
                            object.trim(),
                            path,
                        ])
                        .output()?,
                )?;
            } else {
                checked_git(
                    "update-index",
                    indexed()
                        .args(["update-index", "--force-remove", "--", path])
                        .output()?,
                )?;
            }
        }
        let patch = checked_git(
            "diff",
            indexed()
                .args([
                    "diff",
                    "--cached",
                    "--binary",
                    "--full-index",
                    "--no-renames",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    &self.base_commit,
                ])
                .output()?,
        )?;
        ensure!(
            patch.len() <= MAX_PATCH_BYTES && self.repo_snapshot()? == *snapshot,
            "patch exceeds its size limit or files changed during capture"
        );
        Ok(patch)
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;

    #[test]
    fn cumulative_patch_keeps_inherited_changes_and_handles_additions_and_deletions() {
        let root = tempfile::tempdir().unwrap().keep().canonicalize().unwrap();
        let repo = root.join("repo");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "--template="]).unwrap();
        fs::write(repo.join("old.rs"), "obsolete\n").unwrap();
        fs::write(repo.join("main.rs"), "original\n").unwrap();
        git(&repo, &["add", "--", "old.rs", "main.rs"]).unwrap();
        git(
            &repo,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "base",
            ],
        )
        .unwrap();
        let base = git(&repo, &["rev-parse", "HEAD"]).unwrap();
        let a = Workspace::prepare(&root, "a", &repo, base.trim(), None, false).unwrap();
        fs::remove_file(a.path.join("old.rs")).unwrap();
        fs::write(a.path.join("new.rs"), "added\n").unwrap();
        let patch = a.repo_patch(&a.repo_snapshot().unwrap()).unwrap();
        let b = Workspace::prepare(&root, "b", &repo, base.trim(), Some(&patch), false).unwrap();
        assert_eq!(a.repo_snapshot().unwrap(), b.repo_snapshot().unwrap());
        fs::write(b.path.join("main.rs"), "changed\n").unwrap();
        let patch = b.repo_patch(&b.repo_snapshot().unwrap()).unwrap();
        let c = Workspace::prepare(&root, "c", &repo, base.trim(), Some(&patch), false).unwrap();
        assert_eq!(b.repo_snapshot().unwrap(), c.repo_snapshot().unwrap());
        assert!(!c.path.join("old.rs").exists());
        assert_eq!(
            fs::read_to_string(c.path.join("new.rs")).unwrap(),
            "added\n"
        );
        assert_eq!(
            fs::read_to_string(repo.join("main.rs")).unwrap(),
            "original\n"
        );
    }
}
