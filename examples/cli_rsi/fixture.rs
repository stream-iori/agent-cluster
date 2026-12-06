use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::Command;

use anyhow::{Result, ensure};

use super::output;

pub(super) const CLI: &str = include_str!("../fixtures/cli-rsi/demo-cli");
const FIXTURE: [(&str, &str); 3] = [
    ("demo-cli", CLI),
    ("help.txt", include_str!("../fixtures/cli-rsi/help.txt")),
    ("prompt.md", include_str!("../fixtures/cli-rsi/prompt.md")),
];

pub(super) fn seed_fixture(repo: &Path) -> Result<String> {
    fs::create_dir_all(repo)?;
    ensure!(
        repo.canonicalize()? == repo,
        "fixture repository must be inside the demo directory"
    );
    for (name, source) in FIXTURE {
        let path = repo.join(name);
        match OpenOptions::new().create_new(true).write(true).open(&path) {
            Ok(mut file) => file.write_all(source.as_bytes())?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                ensure!(
                    fs::symlink_metadata(&path)?.file_type().is_file()
                        && fs::read(&path)? == source.as_bytes(),
                    "fixture file {name} was changed"
                );
            }
            Err(error) => return Err(error.into()),
        }
    }

    let git_dir = repo.join(".git");
    match fs::symlink_metadata(&git_dir) {
        Ok(metadata) => ensure!(
            metadata.file_type().is_dir(),
            "invalid fixture Git directory"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            output(git(repo).args(["init", "--quiet", "--template="]))?;
        }
        Err(error) => return Err(error.into()),
    }
    if !git(repo)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()?
        .status
        .success()
    {
        output(git(repo).args(["add", "-f", "--", "demo-cli", "help.txt", "prompt.md"]))?;
        output(git(repo).args([
            "commit",
            "--quiet",
            "--no-gpg-sign",
            "-m",
            "Seed the CLI fixture",
        ]))?;
    }
    let head = String::from_utf8(output(git(repo).args(["rev-parse", "HEAD"]))?)?;
    for (name, source) in FIXTURE {
        let entry = format!("HEAD:{name}");
        ensure!(
            output(git(repo).args(["show", &entry]))? == source.as_bytes(),
            "fixture baseline differs for {name}"
        );
    }
    Ok(head.trim().to_owned())
}

fn git(repository: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .args([
            "-c",
            "user.name=Agent Cluster Demo",
            "-c",
            "user.email=demo@example.invalid",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-C",
        ])
        .arg(repository)
        .env("GIT_TERMINAL_PROMPT", "0");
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
