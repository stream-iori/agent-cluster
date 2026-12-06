mod repository;
pub(crate) use repository::RepoSnapshot;

use std::fs::{self, DirBuilder, File};
use std::io::{Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, ensure};
use tempfile::NamedTempFile;

use crate::contracts::{FileEdits, HELP_FILE, MAX_TEXT_BYTES, PROMPT_FILE, Settlement};

pub struct Workspace {
    pub repo: PathBuf,
    pub path: PathBuf,
    base_commit: String,
}

impl Workspace {
    pub fn prepare(
        state: &Path,
        task_id: &str,
        repo: &Path,
        base_commit: &str,
        inherited_patch: Option<&[u8]>,
        legacy: bool,
    ) -> Result<Self> {
        let repo = repository_root(repo)?;
        let commit = git(
            &repo,
            &[
                "rev-parse",
                "--verify",
                &format!("{base_commit}^{{commit}}"),
            ],
        )
        .context("verify task base commit")?;
        ensure!(
            commit.trim() == base_commit,
            "base_commit is not the commit ID"
        );

        let worktrees = state.join("worktrees");
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&worktrees)?;
        ensure!(
            worktrees.canonicalize()? == worktrees,
            "worktrees directory must be inside the state directory"
        );
        let workspace = Self {
            path: worktrees.join(task_id),
            repo,
            base_commit: base_commit.to_owned(),
        };
        let path = workspace
            .path
            .to_str()
            .context("worktree path must be UTF-8")?;
        git(
            &workspace.repo,
            &["worktree", "add", "--detach", path, base_commit],
        )
        .context("create detached worktree")?;
        if legacy {
            workspace.read_files()?;
        }
        if let Some(patch) = inherited_patch.filter(|patch| !patch.is_empty()) {
            workspace.apply_inherited_patch(patch)?;
        }
        if legacy {
            workspace.read_files()?;
        }
        Ok(workspace)
    }

    pub fn existing(state: &Path, task_id: &str, repo: PathBuf, base_commit: &str) -> Self {
        Self {
            repo,
            path: state.join("worktrees").join(task_id),
            base_commit: base_commit.to_owned(),
        }
    }

    pub fn read_files(&self) -> Result<FileEdits> {
        self.check_changes()?;
        let files = FileEdits {
            help_text: read_text(&self.path.join(HELP_FILE))?,
            prompt_text: read_text(&self.path.join(PROMPT_FILE))?,
        };
        files.validate()?;
        Ok(files)
    }

    pub fn settle(&self, settlement: &Settlement) -> Result<Vec<u8>> {
        let current = self.read_files()?;
        ensure!(
            !settlement.writer || current == settlement.edits,
            "Writer files changed after capture"
        );
        ensure!(
            (current.help_text == settlement.before.help_text
                || current.help_text == settlement.edits.help_text)
                && (current.prompt_text == settlement.before.prompt_text
                    || current.prompt_text == settlement.edits.prompt_text),
            "worktree contents changed after Codex returned; leaving the worktree in place"
        );

        if current.help_text != settlement.edits.help_text {
            replace_text(&self.path.join(HELP_FILE), &settlement.edits.help_text)?;
        }
        if current.prompt_text != settlement.edits.prompt_text {
            replace_text(&self.path.join(PROMPT_FILE), &settlement.edits.prompt_text)?;
        }
        File::open(&self.path)?.sync_all()?;
        ensure!(
            self.read_files()? == settlement.edits,
            "worktree changed while capturing artifacts"
        );
        let patch = self.patch()?;
        ensure!(
            !patch.is_empty(),
            "the task did not produce a change from its Git base"
        );
        Ok(patch)
    }

    fn apply_inherited_patch(&self, patch: &[u8]) -> Result<()> {
        git_apply(&self.path, patch, true).context("input ChangeSet does not apply to the base")?;
        git_apply(&self.path, patch, false).context("materialize input ChangeSet")?;
        Ok(())
    }

    fn check_changes(&self) -> Result<()> {
        ensure!(
            self.path.canonicalize()? == self.path,
            "worktree path changed"
        );
        ensure!(
            repository_root(&self.path)? == self.path,
            "worktree identity changed"
        );
        ensure!(
            git(&self.path, &["rev-parse", "HEAD"])?.trim() == self.base_commit,
            "worktree HEAD moved away from its base commit"
        );
        let status = git_bytes(
            &self.path,
            &[
                "status",
                "--porcelain=v1",
                "-z",
                "--no-renames",
                "--untracked-files=all",
                "--ignored=matching",
            ],
        )?;
        for entry in status
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
        {
            ensure!(
                entry == b" M help.txt" || entry == b" M prompt.md",
                "unexpected worktree change: {}",
                String::from_utf8_lossy(entry)
            );
        }
        ensure!(
            git_bytes(
                &self.path,
                &["diff", "--summary", "HEAD", "--", HELP_FILE, PROMPT_FILE]
            )?
            .is_empty(),
            "the task must preserve file types and modes"
        );
        Ok(())
    }

    fn patch(&self) -> Result<Vec<u8>> {
        git_bytes(
            &self.path,
            &[
                "diff",
                "--binary",
                "--full-index",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "HEAD",
                "--",
                HELP_FILE,
                PROMPT_FILE,
            ],
        )
    }
}

pub fn repository_root(path: &Path) -> Result<PathBuf> {
    let path = path.canonicalize().context("resolve repository path")?;
    let top = git(&path, &["rev-parse", "--show-toplevel"])?;
    let root = Path::new(top.trim_end_matches(['\r', '\n'])).canonicalize()?;
    ensure!(root == path, "use the repository root as repo");
    Ok(root)
}

fn read_text(path: &Path) -> Result<String> {
    let metadata =
        fs::symlink_metadata(path).with_context(|| format!("inspect {}", path.display()))?;
    ensure!(
        metadata.file_type().is_file(),
        "{} must be a regular file",
        path.display()
    );
    ensure!(
        metadata.len() <= MAX_TEXT_BYTES as u64,
        "{} exceeds the size limit",
        path.display()
    );
    let mut text = String::new();
    File::open(path)?
        .take((MAX_TEXT_BYTES + 1) as u64)
        .read_to_string(&mut text)?;
    Ok(text)
}

fn replace_text(path: &Path, text: &str) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.file_type().is_file(),
        "{} must be a regular file",
        path.display()
    );
    let mut file = NamedTempFile::new_in(path.parent().context("worktree file has no parent")?)?;
    file.as_file().set_permissions(metadata.permissions())?;
    file.write_all(text.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

fn git_command(directory: &Path) -> Command {
    let mut command = Command::new("git");
    command.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.fileMode=true",
        "-c",
        "submodule.recurse=false",
        "-C",
    ]);
    command.arg(directory).env("GIT_TERMINAL_PROMPT", "0");
    for variable in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        command.env_remove(variable);
    }
    command
}

fn git(directory: &Path, arguments: &[&str]) -> Result<String> {
    String::from_utf8(git_bytes(directory, arguments)?).context("expected UTF-8 Git output")
}

fn git_bytes(directory: &Path, arguments: &[&str]) -> Result<Vec<u8>> {
    let output = git_command(directory).args(arguments).output()?;
    checked_git(arguments[0], output)
}

fn git_apply(directory: &Path, patch: &[u8], check: bool) -> Result<()> {
    let mut command = git_command(directory);
    command.args(["apply", "--whitespace=nowarn"]);
    if check {
        command.arg("--check");
    }
    let mut child = command
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let sent = child
        .stdin
        .take()
        .context("Git patch stdin unavailable")?
        .write_all(patch);
    checked_git("apply", child.wait_with_output()?)?;
    Ok(sent?)
}

fn checked_git(operation: &str, output: Output) -> Result<Vec<u8>> {
    ensure!(
        output.status.success(),
        "git {operation} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

impl Workspace {
    fn registered(&self) -> Result<bool> {
        let listing = git_bytes(&self.repo, &["worktree", "list", "--porcelain", "-z"])?;
        let path = self.path.to_str().context("worktree path must be UTF-8")?;
        Ok(listing
            .split(|byte| *byte == 0)
            .any(|entry| entry.strip_prefix(b"worktree ") == Some(path.as_bytes())))
    }

    fn absent(&self) -> Result<bool> {
        match self.path.symlink_metadata() {
            Ok(_) => Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error.into()),
        }
    }

    fn verify_capture(&self, patch: &[u8], legacy: bool) -> Result<()> {
        ensure!(
            self.registered()? && self.path != self.repo,
            "directory is not the registered task worktree"
        );
        let current = if legacy {
            self.check_changes()?;
            self.patch()?
        } else {
            self.repo_patch(&self.repo_snapshot()?)?
        };
        ensure!(
            current == patch,
            "worktree no longer matches the registered ChangeSet"
        );
        Ok(())
    }

    fn remove_captured(&self, patch: &[u8], legacy: bool) -> Result<()> {
        self.verify_capture(patch, legacy)?;
        git(
            &self.repo,
            &[
                "worktree",
                "remove",
                "--force",
                "--",
                self.path.to_str().context("invalid worktree path")?,
            ],
        )?;
        ensure!(
            self.absent()? && !self.registered()?,
            "Git worktree removal could not be verified"
        );
        Ok(())
    }
}

pub(crate) fn inspect_task(store: &crate::store::Store, id: &str) -> Result<serde_json::Value> {
    let task = store.task(id)?;
    let path = store.root().join("worktrees").join(id);
    let (requested, removed) = store.reclaim_state(id)?;
    let registered = if let Some(repo) = task.repo {
        Workspace::existing(store.root(), id, repo, &task.base_commit)
            .registered()
            .ok()
    } else {
        None
    };
    let artifact = store
        .artifacts(id)?
        .into_iter()
        .find(|a| a.kind == "change_set")
        .map(|a| a.artifact_id);
    Ok(
        serde_json::json!({"task_id":id,"path":path,"exists":path.symlink_metadata().is_ok(),"git_registered":registered,
        "task_status":task.view.status,"change_set":artifact,"reclaim_requested_at_ms":requested,"reclaimed_at_ms":removed}),
    )
}

pub(crate) fn reclaim_task(
    store: &crate::store::Store,
    id: &str,
    confirm: bool,
) -> Result<serde_json::Value> {
    ensure!(confirm, "workspace removal requires --confirm");
    let task = store.task(id)?;
    ensure!(
        task.view.status == "completed" && task.view.finished_at_ms.is_some(),
        "workspace is not eligible for reclamation"
    );
    let workspace = Workspace::existing(
        store.root(),
        id,
        task.repo.context("no recorded repository")?,
        &task.base_commit,
    );
    let parent = workspace.path.parent().context("invalid worktree path")?;
    ensure!(parent.canonicalize()? == parent, "worktree parent changed");
    ensure!(id.parse::<uuid::Uuid>().is_ok(), "invalid managed task ID");
    let _lease = store
        .try_lock_runner(&format!("reclaim-{id}"))?
        .context("workspace reclamation is in progress")?;
    let (requested, removed) = store.reclaim_state(id)?;
    if removed.is_some() {
        ensure!(
            workspace.absent()? && !workspace.registered()?,
            "reclaimed path is present again"
        );
        return inspect_task(store, id);
    }
    if requested.is_some() && workspace.absent()? && !workspace.registered()? {
        store.finish_reclaim(id)?;
        return inspect_task(store, id);
    }
    let artifact = store
        .artifacts(id)?
        .into_iter()
        .find(|a| a.kind == "change_set")
        .context("a verified ChangeSet is required for reclamation")?;
    let patch = store.read_artifact(&artifact.artifact_id)?;
    let legacy = store.stored_spec(id)?.mode.legacy();
    workspace.verify_capture(&patch, legacy)?;
    store.request_reclaim(id)?;
    workspace.remove_captured(&patch, legacy)?;
    store.finish_reclaim(id)?;
    inspect_task(store, id)
}
