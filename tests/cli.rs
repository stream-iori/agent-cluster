use std::fs::{self, DirBuilder};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinHandle;
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

const HELP: &str = "Original help.\n";
const PROMPT: &str = "Original prompt.\n";
const FIRST_HELP: &str = "First change.\n";
const FIRST_PROMPT: &str = "Prompt from task A.\n";
const FOLLOW_UP_HELP: &str = "First change.\nFollow-up example.\n";

#[derive(Clone, Copy)]
enum Reply {
    First,
    FollowUp,
    Invalid,
    ForeignCompletion,
    Disconnect,
}

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    state: PathBuf,
    base: String,
    socket: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        // Keep test-owned worktrees available for inspection.
        let root = tempfile::Builder::new()
            .prefix("agent-cluster-test.")
            .tempdir_in("/tmp")
            .unwrap()
            .keep()
            .canonicalize()
            .unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let repo = root.join("repo");
        let state = root.join("state");
        fs::create_dir(&repo).unwrap();
        DirBuilder::new().mode(0o700).create(&state).unwrap();
        git(&repo, &["init", "--quiet", "--template="]);
        fs::write(repo.join("help.txt"), HELP).unwrap();
        fs::write(repo.join("prompt.md"), PROMPT).unwrap();
        git(&repo, &["add", "-f", "--", "help.txt", "prompt.md"]);
        git(
            &repo,
            &["commit", "--quiet", "--no-gpg-sign", "-m", "fixture"],
        );
        let base = git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();
        let socket = root.join("app.sock");
        Self {
            root,
            repo,
            state,
            base,
            socket,
        }
    }

    fn spec(&self, key: &str) -> Value {
        json!({
            "idempotency_key": key, "goal": "Update the test fixture", "repo": self.repo,
            "base_commit": self.base,
        })
    }

    fn serve(&self, replies: Vec<Reply>) -> JoinHandle<()> {
        let listener = UnixListener::bind(&self.socket).unwrap();
        tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(15), async {
                for (index, reply) in replies.into_iter().enumerate() {
                    let (stream, _) = listener.accept().await.unwrap();
                    serve_connection(accept_async(stream).await.unwrap(), index, reply).await;
                }
            })
            .await
            .expect("test App Server did not finish");
        })
    }

    async fn run(&self, spec: &Value) -> Output {
        let path = self.root.join("spec.json");
        fs::write(&path, serde_json::to_vec(spec).unwrap()).unwrap();
        self.command()
            .args(["task", "run", "--timeout-seconds", "4", "--socket"])
            .arg(&self.socket)
            .arg("--spec")
            .arg(path)
            .output()
            .await
            .unwrap()
    }

    async fn cli(&self, args: &[&str]) -> Output {
        self.command().args(args).output().await.unwrap()
    }

    fn command(&self) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_agent-cluster"));
        command.arg("--state").arg(&self.state);
        command
    }

    fn worktree(&self, task: &str) -> PathBuf {
        self.state.join("worktrees").join(task)
    }
}

#[tokio::test]
async fn captures_a_task_and_inherits_the_exact_version_in_a_second_worktree() {
    let fixture = Fixture::new();
    let server = fixture.serve(vec![Reply::First, Reply::FollowUp]);
    let spec = fixture.spec("a");
    let first = json_output(fixture.run(&spec).await);
    let first_id = text(&first, "task_id");
    assert_eq!(first["status"], "completed", "{first}");

    let mut conflict = spec.clone();
    conflict["goal"] = json!("A different request");
    let conflict = fixture.run(&conflict).await;
    assert!(!conflict.status.success());
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("different spec"));

    let registered = json_output(fixture.cli(&["task", "artifacts", first_id]).await);
    let patch_id = artifact_id(&registered, "change_set");
    let help_id = artifact_id(&registered, "help_text");
    assert_eq!(
        fixture.cli(&["artifact", "read", help_id]).await.stdout,
        FIRST_HELP.as_bytes()
    );
    let evaluation = fixture.root.join("report.json");
    fs::write(&evaluation, r#"{"reason":"evaluation hint"}"#).unwrap();
    let register = [
        "artifact",
        "register",
        "--task",
        first_id,
        "--kind",
        "evaluation",
        "--file",
        evaluation.to_str().unwrap(),
    ];
    let report = json_output(fixture.cli(&register).await);
    assert_eq!(report, json_output(fixture.cli(&register).await));

    let mut invalid = fixture.spec("incompatible");
    git(
        &fixture.repo,
        &[
            "commit",
            "--quiet",
            "--allow-empty",
            "--no-gpg-sign",
            "-m",
            "different base",
        ],
    );
    invalid["base_commit"] = json!(git(&fixture.repo, &["rev-parse", "HEAD"]).trim());
    invalid["input_changeset"] = json!(patch_id);
    let rejected = json_output(fixture.run(&invalid).await);
    assert_eq!(rejected["status"], "failed");
    assert!(text(&rejected, "reason").contains("same repository and base commit"));

    let mut follow_up = fixture.spec("b");
    follow_up["input_changeset"] = json!(patch_id);
    follow_up["evaluation"] = json!(report["artifact_id"]);
    let second = json_output(fixture.run(&follow_up).await);
    server.await.unwrap();
    let second_id = text(&second, "task_id");
    assert_eq!(second["status"], "completed", "{second}");
    assert_ne!(first["thread_id"], second["thread_id"]);
    assert_ne!(first["turn_id"], second["turn_id"]);
    assert_eq!(first, json_output(fixture.run(&spec).await));
    assert_eq!(
        second,
        json_output(fixture.cli(&["task", "status", second_id]).await)
    );
    assert_eq!(
        fs::read_to_string(fixture.worktree(first_id).join("help.txt")).unwrap(),
        FIRST_HELP
    );
    assert_eq!(
        fs::read_to_string(fixture.worktree(second_id).join("help.txt")).unwrap(),
        FOLLOW_UP_HELP
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("help.txt")).unwrap(),
        HELP
    );
}

#[tokio::test]
async fn rejects_invalid_structured_output_before_writing_files() {
    let fixture = Fixture::new();
    let server = fixture.serve(vec![Reply::Invalid]);
    let status = json_output(fixture.run(&fixture.spec("invalid")).await);
    server.await.unwrap();
    assert_eq!(status["status"], "failed");
    assert_eq!(status["native_status"], "completed");
    assert!(text(&status, "reason").contains("Invalid Codex output"));
    assert_worktree_unchanged(&fixture, &status).await;
}

#[tokio::test]
async fn keeps_dispatch_unknown_after_a_lost_acknowledgement() {
    let fixture = Fixture::new();
    let server = fixture.serve(vec![Reply::Disconnect]);
    let spec = fixture.spec("lost-ack");
    let status = json_output(fixture.run(&spec).await);
    server.await.unwrap();
    assert_eq!(status["status"], "assigned");
    assert_eq!(status["attention"], json!(["delivery_unknown"]));
    assert!(status["turn_id"].is_null());
    assert_eq!(status, json_output(fixture.run(&spec).await));
    let next = fixture.run(&fixture.spec("b")).await;
    assert!(!next.status.success());
    assert!(String::from_utf8_lossy(&next.stderr).contains("unsettled"));
    assert_worktree_unchanged(&fixture, &status).await;
}

#[tokio::test]
async fn cannot_settle_using_a_completion_for_another_turn() {
    let fixture = Fixture::new();
    let server = fixture.serve(vec![Reply::ForeignCompletion]);
    let spec = fixture.spec("foreign-turn");
    let status = json_output(fixture.run(&spec).await);
    server.await.unwrap();
    assert_eq!(status["status"], "running");
    assert_eq!(status["attention"], json!(["execution_unknown"]));
    assert_eq!(status["turn_id"], "turn-0");
    assert!(status["native_status"].is_null());
    assert_worktree_unchanged(&fixture, &status).await;
}

#[tokio::test]
async fn retries_local_settlement_without_replaying_the_codex_turn() {
    let fixture = Fixture::new();
    let blocked = fixture.state.join("artifacts");
    fs::write(&blocked, "block artifact directory creation").unwrap();
    let server = fixture.serve(vec![Reply::First]);
    let spec = fixture.spec("storage-failure");
    let stalled = json_output(fixture.run(&spec).await);
    server.await.unwrap();
    let id = text(&stalled, "task_id");
    assert_eq!(stalled["status"], "running");
    assert_eq!(stalled["attention"], json!(["settlement_pending"]));
    assert_eq!(stalled["native_status"], "completed");
    assert_eq!(
        json_output(fixture.cli(&["task", "artifacts", id]).await),
        json!([])
    );

    fs::rename(blocked, fixture.state.join("artifact-blocker")).unwrap();
    let resumed = json_output(fixture.run(&spec).await);
    assert_eq!(resumed["status"], "completed", "{resumed}");
    assert_eq!(resumed["task_id"], stalled["task_id"]);
    assert_eq!(resumed["turn_id"], stalled["turn_id"]);
    assert_eq!(
        json_output(fixture.cli(&["task", "artifacts", id]).await)
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

async fn assert_worktree_unchanged(fixture: &Fixture, status: &Value) {
    let task_id = text(status, "task_id");
    assert_eq!(
        fs::read_to_string(fixture.worktree(task_id).join("help.txt")).unwrap(),
        HELP
    );
    assert_eq!(
        json_output(fixture.cli(&["task", "artifacts", task_id]).await),
        json!([])
    );
}

async fn serve_connection(mut socket: WebSocketStream<UnixStream>, index: usize, reply: Reply) {
    let initialize = receive(&mut socket, "initialize").await;
    send(&mut socket, json!({"id": initialize["id"], "result": {}})).await;
    receive(&mut socket, "initialized").await;
    let thread = receive(&mut socket, "thread/start").await;
    assert_eq!(thread["params"]["approvalPolicy"], "never");
    assert_eq!(thread["params"]["sandbox"], "read-only");
    let thread_id = format!("thread-{index}");
    let turn_id = format!("turn-{index}");
    send(&mut socket, json!({
        "id": thread["id"], "result": {
            "thread": {"id": thread_id}, "sandbox": {"type": "readOnly", "networkAccess": false},
            "approvalPolicy": "never"
        }
    })).await;
    let request = receive(&mut socket, "turn/start").await;
    assert_eq!(request["params"]["threadId"], thread_id);
    assert_eq!(request["params"]["sandboxPolicy"]["type"], "readOnly");
    assert_eq!(
        request["params"]["outputSchema"]["additionalProperties"],
        false
    );

    let payload = match reply {
        Reply::First => json!({"help_text": FIRST_HELP, "prompt_text": FIRST_PROMPT}),
        Reply::FollowUp => {
            let input = request["params"]["input"][0]["text"].as_str().unwrap();
            assert!(input.contains(FIRST_HELP.trim()));
            assert!(input.contains(FIRST_PROMPT.trim()));
            assert!(input.contains("evaluation hint"));
            json!({"help_text": FOLLOW_UP_HELP, "prompt_text": FIRST_PROMPT})
        }
        Reply::Invalid => json!({"help_text": FIRST_HELP, "path": "../other"}),
        Reply::Disconnect => return,
        Reply::ForeignCompletion => {
            send(&mut socket, turn_result(&request, &turn_id)).await;
            send(&mut socket, terminal(&thread_id, "some-other-turn")).await;
            return;
        }
    };
    send(&mut socket, json!({
        "id": request["id"], "method": "item/tool/requestUserInput", "params": {"threadId": thread_id},
    })).await;
    let denied = read(&mut socket).await;
    assert_eq!(denied["id"], request["id"]);
    assert!(denied["error"].is_object());
    send(&mut socket, terminal(&thread_id, "some-other-turn")).await;
    let item = json!({
        "method": "item/completed", "params": {
            "threadId": thread_id, "turnId": turn_id,
            "item": {"id": "answer", "type": "agentMessage", "phase": "final_answer", "text": payload.to_string()}
        }
    });
    send(&mut socket, item.clone()).await;
    send(&mut socket, item).await;
    send(&mut socket, terminal(&thread_id, &turn_id)).await;
    send(&mut socket, turn_result(&request, &turn_id)).await;
}

fn turn_result(request: &Value, turn_id: &str) -> Value {
    json!({"id": request["id"], "result": {"turn": {"id": turn_id, "status": "inProgress"}}})
}

fn terminal(thread_id: &str, turn_id: &str) -> Value {
    json!({
        "method": "turn/completed",
        "params": {"threadId": thread_id, "turn": {"id": turn_id, "status": "completed", "items": []}},
    })
}

async fn receive(socket: &mut WebSocketStream<UnixStream>, method: &str) -> Value {
    let value = read(socket).await;
    assert_eq!(value["method"], method);
    value
}

async fn read(socket: &mut WebSocketStream<UnixStream>) -> Value {
    let message = socket.next().await.unwrap().unwrap().into_text().unwrap();
    serde_json::from_str(&message).unwrap()
}

async fn send(socket: &mut WebSocketStream<UnixStream>, value: Value) {
    socket.send(Message::text(value.to_string())).await.unwrap();
}

fn git(directory: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "core.hooksPath=/dev/null",
            "-C",
        ])
        .arg(directory)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn json_output(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn artifact_id<'a>(artifacts: &'a Value, kind: &str) -> &'a str {
    let entry = artifacts
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["kind"] == kind)
        .unwrap();
    text(entry, "artifact_id")
}

fn text<'a>(value: &'a Value, name: &str) -> &'a str {
    value[name].as_str().unwrap()
}
