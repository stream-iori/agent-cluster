#[path = "acceptance/protocol.rs"]
mod protocol;

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_agent-cluster");

struct OwnedProcess(Child);
impl Drop for OwnedProcess {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn output(cmd: &mut Command) -> Result<Vec<u8>> {
    let result = cmd.output()?;
    ensure!(
        result.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(result.stdout)
}

fn git(repo: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(output(
        Command::new("git")
            .arg("-C")
            .arg(repo)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "user.name=Acceptance",
                "-c",
                "user.email=acceptance@example.invalid",
            ])
            .args(args),
    )?)?
    .trim()
    .to_owned())
}

fn seed(repo: &Path, files: &[(&str, &str)]) -> Result<String> {
    fs::create_dir(repo)?;
    git(repo, &["init", "-q", "--template="])?;
    for (path, body) in files {
        fs::write(repo.join(path), body)?;
    }
    git(repo, &["add", "-A"])?;
    git(repo, &["commit", "-qm", "Fixture"])?;
    git(repo, &["rev-parse", "HEAD"])
}

fn wait<T>(seconds: u64, mut check: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    let end = Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Some(value) = check()? {
            return Ok(value);
        }
        ensure!(Instant::now() < end, "acceptance observation timed out");
        std::thread::sleep(Duration::from_millis(250));
    }
}

struct Run {
    root: PathBuf,
    state: PathBuf,
    config: PathBuf,
    repo: PathBuf,
    base: String,
}

impl Run {
    fn cli(&self, args: &[&str]) -> Result<Value> {
        Ok(serde_json::from_slice(&output(
            Command::new(BIN).arg("--state").arg(&self.state).args(args),
        )?)?)
    }

    fn submit(&self, key: &str, worker: &str, input: Value) -> Result<Value> {
        let mut spec = json!({"idempotency_key":key,"repo":self.repo,"base_commit":self.base});
        spec.as_object_mut()
            .unwrap()
            .extend(input.as_object().unwrap().clone());
        let file = self.root.join(format!("{key}.json"));
        fs::write(&file, serde_json::to_vec(&spec)?)?;
        self.cli(&[
            "task",
            "submit",
            "--config",
            path(&self.config)?,
            "--project",
            "code",
            "--worker",
            worker,
            "--spec",
            path(&file)?,
        ])
    }

    fn completed(&self, task: &Value) -> Result<Value> {
        let id = field(task, "task_id")?;
        wait(100, || {
            let detail = self.cli(&["task", "execution", id])?;
            match detail["task"]["status"].as_str() {
                Some("completed") => Ok(Some(detail)),
                Some("failed" | "canceled") => anyhow::bail!("task did not complete: {detail}"),
                _ => {
                    ensure!(
                        !detail["task"]["attention"]
                            .as_array()
                            .is_some_and(|notices| notices.iter().any(|notice| matches!(
                                notice.as_str(),
                                Some("workspace_changed" | "writer_stop_unverified")
                            ))),
                        "task was held: {detail}"
                    );
                    Ok(None)
                }
            }
        })
    }
}

fn path(path: &Path) -> Result<&str> {
    path.to_str().context("non-UTF-8 acceptance path")
}
fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .with_context(|| format!("missing {key}: {value}"))
}
fn artifact<'a>(detail: &'a Value, kind: &str) -> Result<&'a str> {
    field(
        detail["output_artifacts"]
            .as_array()
            .context("missing artifacts")?
            .iter()
            .find(|item| item["kind"] == kind)
            .with_context(|| format!("missing artifact {kind}"))?,
        "artifact_id",
    )
}

#[test]
#[ignore = "requires an authenticated Codex CLI and live App Server"]
fn disposable_live_acceptance() -> Result<()> {
    let root = tempfile::Builder::new()
        .prefix("ac-live-")
        .tempdir_in("/tmp")?
        .keep()
        .canonicalize()?;
    eprintln!("acceptance state: {}", root.display());
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
    let repo = root.join("code");
    let base = seed(
        &repo,
        &[
            ("output.rs", "pub const FORMAT: &str = \"text\";\n"),
            ("old.txt", "obsolete\n"),
            ("tests.txt", "checks: default format\n"),
        ],
    )?;
    let rsi_repo = root.join("rsi");
    seed(
        &rsi_repo,
        &[
            (
                "demo-cli",
                include_str!("../examples/fixtures/cli-rsi/demo-cli"),
            ),
            (
                "help.txt",
                include_str!("../examples/fixtures/cli-rsi/help.txt"),
            ),
            (
                "prompt.md",
                include_str!("../examples/fixtures/cli-rsi/prompt.md"),
            ),
        ],
    )?;
    let sock = root.join("app.sock");
    let config = root.join("runtime.toml");
    let state = root.join("state");
    fs::write(
        root.join("project.md"),
        "Use the repository's existing naming and formatting.",
    )?;
    fs::write(
        &config,
        format!(
            r#"
[runtime]
max_active_executions=3
recovery_timeout_seconds=120
[app_server]
socket_path={}
history_namespace="acceptance"
connect_timeout_seconds=5
[projects.code]
repositories=[{}]
context_file="project.md"
[projects.code.workers.left]
writer=true
writer_paths=["output.rs","old.txt","docs.txt"]
allowed_task_modes=["repo_change"]
allow_interactive=false
timeout_seconds=150
[projects.code.workers.left.codex]
service_tier="default"
[projects.code.workers.right]
writer=true
writer_paths=["tests.txt"]
[projects.code.workers.reviewer]
[projects.rsi]
repositories=[{}]
[projects.rsi.workers.default]
"#,
            json!(sock),
            json!(repo),
            json!(rsi_repo)
        ),
    )?;
    let app_log = File::create(root.join("app.log"))?;
    let _app = OwnedProcess(
        Command::new("codex")
            .args([
                "app-server",
                "--listen",
                &format!("unix://{}", sock.display()),
            ])
            .stdout(app_log.try_clone()?)
            .stderr(app_log)
            .spawn()?,
    );
    wait(10, || Ok(sock.exists().then_some(())))?;
    let run = Run {
        root: root.clone(),
        state: state.clone(),
        config: config.clone(),
        repo: repo.clone(),
        base,
    };
    let preflight = run.cli(&[
        "runtime",
        "check",
        "--config",
        path(&config)?,
        "--project",
        "code",
    ])?;
    ensure!(preflight["ok"] == true, "{preflight}");
    let effective = &preflight["effective_config"];
    ensure!(
        effective["workers"]["left"]["timeout_seconds"] == json!({"value":150,"source":"worker"})
            && effective["workers"]["left"]["allowed_task_modes"]["value"]
                == json!(["repo_change"])
            && effective["context_file"]["sha256"].is_string(),
        "missing Worker policy in preflight: {effective}"
    );
    let log = File::create(root.join("runtime.log"))?;
    let _runtime = OwnedProcess(
        Command::new(BIN)
            .arg("--state")
            .arg(&state)
            .args(["runtime", "serve", "--config", path(&config)?])
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()?,
    );
    let a=run.submit("left","left",json!({"mode":"repo_change","writer":true,"write_paths":["output.rs","old.txt","docs.txt"],
        "goal":"Use apply_patch only. Replace text with json in output.rs, remove old.txt, and create docs.txt containing JSON output."}))?;
    let b=run.submit("right","right",json!({"mode":"repo_change","writer":true,"write_paths":["tests.txt"],
        "goal":"Use apply_patch only. Append a line to tests.txt saying that JSON format is covered."}))?;
    wait(30, || {
        let status = run.cli(&["task", "status", field(&a, "task_id")?])?;
        Ok(status["turn_id"].as_str().map(str::to_owned))
    })?;
    run.cli(&[
        "worker",
        "pause",
        "left",
        "--project",
        "code",
        "--reason",
        "Observe current turn",
    ])?;
    let first = run.completed(&a)?;
    let second = run.completed(&b)?;
    let policy = &first["execution_policy"];
    ensure!(
        policy["timeout_seconds"] == 150
            && policy["recovery_timeout_seconds"] == 120
            && policy["connect_timeout_seconds"] == 5
            && policy["project_context"] == effective["context_file"],
        "missing saved policy from the real Writer dispatch: {policy}"
    );
    let profile = &first["codex_profile"];
    ensure!(
        profile["requested"]["service_tier"] == "default"
            && profile["thread_confirmed"]["model"].is_string(),
        "missing Codex settings from the real Writer dispatch: {profile}"
    );
    let started = |detail: &Value| detail["task"]["started_at_ms"].as_i64().unwrap_or(i64::MAX);
    let ended = |detail: &Value| detail["task"]["finished_at_ms"].as_i64().unwrap_or(0);
    ensure!(
        started(&first) < ended(&second) && started(&second) < ended(&first),
        "Writer runs did not overlap"
    );
    let patch = artifact(&first, "change_set")?;
    ensure!(
        artifact(&second, "change_set")? != patch,
        "the independent changes collided"
    );
    let review=run.submit("review","reviewer",json!({"mode":"repo_review","input_changeset":patch,
        "goal":"Review whether output.rs selects JSON and docs.txt documents it. Return a short report."}))?;
    let reviewed = run.completed(&review)?;
    run.cli(&[
        "worker",
        "resume",
        "left",
        "--project",
        "code",
        "--reason",
        "Continue reviewed work",
    ])?;
    let fixed=run.submit("fix","left",json!({"mode":"repo_change","writer":true,"input_changeset":patch,
        "review":artifact(&reviewed,"review")?,"write_paths":["docs.txt"],
        "goal":"Use apply_patch only. Append a line Usage: --format json to docs.txt, keeping all existing materialized changes."}))?;
    let final_change = run.completed(&fixed)?;
    let worktree = state.join("worktrees").join(field(&fixed, "task_id")?);
    ensure!(
        fs::read_to_string(worktree.join("output.rs"))?.contains("json")
            && !worktree.join("old.txt").exists()
            && fs::read_to_string(worktree.join("docs.txt"))?.contains("--format json"),
        "fix received the wrong version"
    );
    ensure!(
        fs::read_to_string(repo.join("output.rs"))?.contains("text"),
        "source checkout changed"
    );

    let rsi = std::env::var_os("AGENT_CLUSTER_RSI")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(BIN).with_file_name("examples").join("cli_rsi"));
    ensure!(
        rsi.is_file(),
        "build the RSI example with `just build` first"
    );
    let rsi: Value = serde_json::from_slice(&output(Command::new(rsi).args([
        "--runtime",
        BIN,
        "--state",
        path(&state)?,
        "--config",
        path(&config)?,
        "--project",
        "rsi",
        "--repo",
        path(&rsi_repo)?,
        "--run-id",
        "release",
    ]))?)?;
    ensure!(rsi["status"] == "passed", "RSI failed: {rsi}");

    let backup = root.join("backup");
    run.cli(&["runtime", "backup", "--out", path(&backup)?])?;
    let restored = root.join("restored");
    output(Command::new(BIN).arg("--state").arg(&restored).args([
        "runtime",
        "restore",
        "--from",
        path(&backup)?,
    ]))?;
    let denied = Command::new(BIN)
        .arg("--state")
        .arg(&restored)
        .args(["task", "cancel", field(&fixed, "task_id")?])
        .output()?;
    ensure!(!denied.status.success(), "restored state accepted mutation");
    let protocol = protocol::run(&sock, &root)?;
    let release_ready = [
        "approved_then_offline",
        "pending_at_disconnect",
        "first_requested_offline",
    ]
    .iter()
    .all(|key| protocol[key]["status"] == "passed");
    let report = json!({"runtime_version":env!("CARGO_PKG_VERSION"),
        "codex_version":String::from_utf8(output(Command::new("codex").arg("--version"))?)?.trim(),
        "preflight":preflight,"independent_tasks":[first,second],"review":reviewed,"fix":final_change,
        "rsi":rsi,"restore_quarantine":"passed","protocol":protocol,"release_ready":release_ready});
    fs::write(
        root.join("acceptance-report.json"),
        serde_json::to_vec_pretty(&report)?,
    )?;
    println!("report: {}", root.join("acceptance-report.json").display());
    Ok(())
}
