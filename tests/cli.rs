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
    RepoOutOfScope,
    ApprovalDisconnect(bool),
    ThreadCreationLost,
    Choices,
    Selected,
    Interactive,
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
    send(
        &mut socket,
        json!({"id": initialize["id"], "result": {"codexHome": "/tmp"}}),
    )
    .await;
    receive(&mut socket, "initialized").await;
    let thread = receive(&mut socket, "thread/start").await;
    if matches!(reply, Reply::ThreadCreationLost) {
        return;
    }
    if matches!(reply, Reply::RepoOutOfScope) {
        let cwd = thread["params"]["cwd"].as_str().unwrap();
        send(&mut socket,json!({"id":thread["id"],"result":{"cwd":cwd,"thread":{"id":"scope-thread"},"approvalPolicy":"never",
            "sandbox":{"type":"workspaceWrite","networkAccess":false,"excludeSlashTmp":true,"excludeTmpdirEnvVar":true,"writableRoots":[cwd]}}})).await;
        let request = receive(&mut socket, "turn/start").await;
        fs::write(
            Path::new(cwd).join("unexpected.rs"),
            "outside write list
",
        )
        .unwrap();
        send(&mut socket, turn_result(&request, "scope-turn")).await;
        send(&mut socket,json!({"method":"item/completed","params":{"threadId":"scope-thread","turnId":"scope-turn",
            "item":{"type":"fileChange","id":"touch","status":"completed"}}})).await;
        send(&mut socket, terminal("scope-thread", "scope-turn")).await;
        return;
    }
    assert_eq!(thread["params"]["approvalPolicy"], "never");
    assert_eq!(thread["params"]["sandbox"], "read-only");
    let thread_id = format!("thread-{index}");
    let turn_id = format!("turn-{index}");
    send(&mut socket, json!({
        "id": thread["id"], "result": {
            "thread": {"id": thread_id}, "sandbox": {"type": "readOnly", "networkAccess": false},
            "approvalPolicy": "never", "model": "test-model"
        }
    })).await;
    let request = receive(&mut socket, "turn/start").await;
    assert_eq!(request["params"]["threadId"], thread_id);
    assert_eq!(request["params"]["sandboxPolicy"]["type"], "readOnly");
    assert_eq!(
        request["params"]["outputSchema"]["additionalProperties"],
        false
    );

    if let Reply::ApprovalDisconnect(observed) = reply {
        send(&mut socket, turn_result(&request, &turn_id)).await;
        if observed {
            send(
                &mut socket,
                json!({"id":12,"method":"item/commandExecution/requestApproval","params":{
                    "threadId":thread_id,"turnId":turn_id,"itemId":"shell"
                }}),
            )
            .await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        return;
    }
    let payload = match reply {
        Reply::Choices => {
            json!({"question":"Which format?","options":[{"id":"json","label":"JSON"},{"id":"text","label":"Plain text"}]})
        }
        Reply::Selected => {
            assert!(
                request["params"]["input"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("selected_choice")
            );
            assert!(
                request["params"]["input"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("Plain text")
            );
            json!({"help_text":FIRST_HELP,"prompt_text":FIRST_PROMPT})
        }
        Reply::Interactive | Reply::First => {
            json!({"help_text": FIRST_HELP, "prompt_text": FIRST_PROMPT})
        }
        Reply::FollowUp => {
            let input = request["params"]["input"][0]["text"].as_str().unwrap();
            assert!(input.contains(FIRST_HELP.trim()));
            assert!(input.contains(FIRST_PROMPT.trim()));
            assert!(input.contains("evaluation hint"));
            json!({"help_text": FOLLOW_UP_HELP, "prompt_text": FIRST_PROMPT})
        }
        Reply::Invalid => json!({"help_text": FIRST_HELP, "path": "../other"}),
        Reply::Disconnect => return,
        Reply::ThreadCreationLost | Reply::ApprovalDisconnect(_) | Reply::RepoOutOfScope => {
            unreachable!()
        }
        Reply::ForeignCompletion => {
            send(&mut socket, turn_result(&request, &turn_id)).await;
            send(&mut socket, terminal(&thread_id, "some-other-turn")).await;
            return;
        }
    };
    if matches!(reply, Reply::Interactive) {
        assert_eq!(request["params"]["collaborationMode"]["mode"], "plan");
        send(
            &mut socket,
            json!({"id":"choice","method":"item/tool/requestUserInput","params":{
            "threadId":thread_id,"turnId":turn_id,"itemId":"question","isBlocking":true,
            "questions":[{"id":"format","options":[{"label":"JSON"}]}]}}),
        )
        .await;
        send(&mut socket, turn_result(&request, &turn_id)).await;
        let steer = receive(&mut socket, "turn/steer").await;
        assert_eq!(steer["params"]["expectedTurnId"], turn_id);
        assert_eq!(
            steer["params"]["input"][0]["text"],
            "Keep the original baseline."
        );
        send(
            &mut socket,
            json!({"id":steer["id"],"result":{"turnId":turn_id}}),
        )
        .await;
        assert_eq!(
            read(&mut socket).await,
            json!({"id":"choice","result":{"answers":{"format":{"answers":["JSON"]}}}})
        );
        send(&mut socket,json!({"method":"serverRequest/resolved","params":{"threadId":thread_id,"requestId":"choice"}})).await;
        send(&mut socket,json!({"id":42,"method":"item/commandExecution/requestApproval","params":{
            "threadId":thread_id,"turnId":turn_id,"itemId":"shell","availableDecisions":["accept","cancel"]
        }})).await;
        assert_eq!(
            read(&mut socket).await,
            json!({"id":42,"result":{"decision":"cancel"}})
        );
        send(&mut socket,json!({"method":"serverRequest/resolved","params":{"threadId":thread_id,"requestId":42}})).await;
    } else {
        send(&mut socket, json!({
        "id": request["id"], "method": "item/tool/requestUserInput", "params": {"threadId": thread_id},
    })).await;
        let denied = read(&mut socket).await;
        assert_eq!(denied["id"], request["id"]);
        assert!(denied["error"].is_object());
    }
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
    if !matches!(reply, Reply::Interactive) {
        send(&mut socket, turn_result(&request, &turn_id)).await;
    }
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

#[derive(Clone, Copy)]
enum RecoveryReply {
    Completed,
    ResumeRace,
    CompletedDuringSubscribe,
    Legacy,
    PagedOutput,
    MissingOutput,
    WrongTurn,
    HistoryError,
    PendingHuman,
}

#[tokio::test]
async fn recovers_terminal_history_or_events_without_sending_a_new_turn() {
    for reply in [
        RecoveryReply::Completed,
        RecoveryReply::ResumeRace,
        RecoveryReply::Legacy,
        RecoveryReply::PagedOutput,
    ] {
        assert_recovers_original_turn(reply).await;
    }
}

#[tokio::test]
async fn recovers_a_turn_completed_during_subscription_from_history() {
    assert_recovers_original_turn(RecoveryReply::CompletedDuringSubscribe).await;
}

async fn assert_recovers_original_turn(reply: RecoveryReply) {
    let fixture = Fixture::new();
    let server = serve_recovery(&fixture, reply);
    let original = json_output(fixture.run(&fixture.spec("recover")).await);
    assert_eq!(original["status"], "running");
    let id = text(&original, "task_id");
    let recovered = recover_task(&fixture, id).await;
    server.await.unwrap();
    assert_eq!(recovered["status"], "completed", "{recovered}");
    assert_eq!(recovered["turn_id"], original["turn_id"]);
    assert_eq!(recovered["thread_id"], original["thread_id"]);
    let artifacts = json_output(fixture.cli(&["task", "artifacts", id]).await);
    assert_eq!(artifacts.as_array().unwrap().len(), 3);
    assert_eq!(recovered, recover_task(&fixture, id).await);
    assert_eq!(
        artifacts,
        json_output(fixture.cli(&["task", "artifacts", id]).await)
    );
    assert_eq!(
        fs::read_to_string(fixture.worktree(id).join("help.txt")).unwrap(),
        FIRST_HELP
    );
}

#[tokio::test]
async fn retains_occupancy_when_recovery_lacks_evidence_or_needs_a_decision() {
    for (reply, attention) in [
        (RecoveryReply::MissingOutput, "settlement_pending"),
        (RecoveryReply::WrongTurn, "recovery_required"),
        (RecoveryReply::HistoryError, "recovery_required"),
        (RecoveryReply::PendingHuman, "waiting_user_decision"),
    ] {
        let fixture = Fixture::new();
        let server = serve_recovery(&fixture, reply);
        let original = json_output(fixture.run(&fixture.spec("recover")).await);
        let id = text(&original, "task_id");
        let recovered = recover_task(&fixture, id).await;
        server.await.unwrap();
        assert_eq!(recovered["status"], "running");
        assert_eq!(recovered["attention"], json!([attention]));
        assert_worktree_unchanged(&fixture, &recovered).await;
        assert!(!fixture.run(&fixture.spec("other")).await.status.success());
    }
}

#[tokio::test]
async fn legacy_records_remain_readable_without_reconstructing_a_recovery_context() {
    let fixture = Fixture::new();
    let server = fixture.serve(vec![Reply::ForeignCompletion]);
    let original = json_output(fixture.run(&fixture.spec("legacy")).await);
    server.await.unwrap();
    let db = rusqlite::Connection::open(fixture.state.join("runtime.db")).unwrap();
    db.execute("DROP TABLE task_recovery", []).unwrap();
    let id = text(&original, "task_id");
    assert_eq!(
        json_output(fixture.cli(&["task", "status", id]).await),
        original
    );
    assert_eq!(
        json_output(fixture.cli(&["task", "artifacts", id]).await),
        json!([])
    );
    assert_eq!(
        recover_task(&fixture, id).await["attention"],
        json!(["recovery_required"])
    );
}

async fn recover_task(fixture: &Fixture, id: &str) -> Value {
    json_output(
        fixture
            .cli(&[
                "task",
                "recover",
                id,
                "--timeout-seconds",
                "4",
                "--socket",
                fixture.socket.to_str().unwrap(),
            ])
            .await,
    )
}

fn serve_recovery(fixture: &Fixture, reply: RecoveryReply) -> JoinHandle<()> {
    let listener = UnixListener::bind(&fixture.socket).unwrap();
    let worktrees = fixture.state.join("worktrees");
    tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(15), async {
            let (first, _) = listener.accept().await.unwrap();
            serve_connection(
                accept_async(first).await.unwrap(),
                0,
                Reply::ForeignCompletion,
            )
            .await;
            let workspace = fs::read_dir(worktrees)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let (second, _) = listener.accept().await.unwrap();
            serve_recovery_connection(accept_async(second).await.unwrap(), &workspace, reply).await;
        })
        .await
        .unwrap();
    })
}

async fn serve_recovery_connection(
    mut socket: WebSocketStream<UnixStream>,
    workspace: &Path,
    reply: RecoveryReply,
) {
    let initialize = receive(&mut socket, "initialize").await;
    send(
        &mut socket,
        json!({"id": initialize["id"], "result": {"codexHome": "/tmp"}}),
    )
    .await;
    receive(&mut socket, "initialized").await;
    let read_thread = receive(&mut socket, "thread/read").await;
    assert_eq!(read_thread["params"]["threadId"], "thread-0");
    let active = matches!(
        reply,
        RecoveryReply::PendingHuman | RecoveryReply::CompletedDuringSubscribe
    );
    let mut thread = json!({"id": "thread-0", "cwd": workspace, "ephemeral": false,
        "status": {"type": if active { "active" } else { "idle" }}});
    send(
        &mut socket,
        json!({"id": read_thread["id"], "result": {"thread": thread}}),
    )
    .await;
    let list = receive(&mut socket, "thread/turns/list").await;
    let answer = json!({"id": "answer", "type": "agentMessage", "phase": "final_answer",
        "text": json!({"help_text": FIRST_HELP, "prompt_text": FIRST_PROMPT}).to_string()});
    let running_turn = json!({"id": "turn-0", "status": "inProgress", "items": []});
    let completed_turn = json!({"id": "turn-0", "status": "completed", "items": [answer]});
    match reply {
        RecoveryReply::ResumeRace
        | RecoveryReply::PendingHuman
        | RecoveryReply::CompletedDuringSubscribe => {
            send(
                &mut socket,
                json!({"id": list["id"], "result": {"data": [running_turn]}}),
            )
            .await;
            if matches!(reply, RecoveryReply::ResumeRace) {
                let refreshed = receive(&mut socket, "thread/read").await;
                thread["status"]["type"] = json!("active");
                send(
                    &mut socket,
                    json!({"id": refreshed["id"], "result": {"thread": thread}}),
                )
                .await;
                let refreshed = receive(&mut socket, "thread/turns/list").await;
                send(
                    &mut socket,
                    json!({"id": refreshed["id"], "result": {"data": [running_turn]}}),
                )
                .await;
            }
            let resume = receive(&mut socket, "thread/resume").await;
            assert_eq!(resume["params"]["threadId"], "thread-0");
            if matches!(reply, RecoveryReply::PendingHuman) {
                send(
                    &mut socket,
                    json!({"id": "pending", "method": "item/tool/requestUserInput",
                    "params": {"threadId":"thread-0", "turnId":"turn-0"}}),
                )
                .await;
                assert!(
                    socket
                        .next()
                        .await
                        .is_none_or(|message| !message.is_ok_and(|frame| frame.is_text()))
                );
                return;
            }
            if matches!(reply, RecoveryReply::ResumeRace) {
                let item = json!({"method":"item/completed", "params":{"threadId":"thread-0", "turnId":"turn-0", "item":answer}});
                send(&mut socket, item.clone()).await;
                send(&mut socket, item).await;
                send(&mut socket, terminal("thread-0", "turn-0")).await;
            }
            send(&mut socket, json!({"id": resume["id"], "result": {
                "thread": thread, "approvalPolicy": "never", "sandbox": {"type":"readOnly", "networkAccess":false}
            }})).await;
            let recheck = receive(&mut socket, "thread/turns/list").await;
            let snapshot = if matches!(reply, RecoveryReply::CompletedDuringSubscribe) {
                completed_turn
            } else {
                running_turn
            };
            send(
                &mut socket,
                json!({"id": recheck["id"], "result": {"data": [snapshot]}}),
            )
            .await;
        }
        RecoveryReply::Completed => {
            send(&mut socket, json!({"id": list["id"], "result": {"data": [{"id":"foreign","status":"completed"}], "nextCursor":"older"}})).await;
            let next = receive(&mut socket, "thread/turns/list").await;
            assert_eq!(next["params"]["cursor"], "older");
            send(
                &mut socket,
                json!({"id": next["id"], "result": {"data": [completed_turn]}}),
            )
            .await;
        }
        RecoveryReply::Legacy => {
            send(&mut socket, json!({"id": list["id"], "error": {"code": -32603, "message":"list_turns is not supported yet"}})).await;
            let legacy = receive(&mut socket, "thread/read").await;
            assert_eq!(legacy["params"]["includeTurns"], true);
            thread["turns"] = json!([completed_turn]);
            send(
                &mut socket,
                json!({"id": legacy["id"], "result": {"thread": thread}}),
            )
            .await;
        }
        RecoveryReply::MissingOutput | RecoveryReply::PagedOutput => {
            send(
                &mut socket,
                json!({"id": list["id"], "result": {
                    "data":[{"id":"turn-0","status":"completed","items":[]}]
                }}),
            )
            .await;
            let items = receive(&mut socket, "thread/items/list").await;
            assert_eq!(items["params"]["turnId"], "turn-0");
            if matches!(reply, RecoveryReply::PagedOutput) {
                send(
                    &mut socket,
                    json!({"id": items["id"], "result":{
                        "data":[{"turnId":"foreign","item":answer}], "nextCursor":"more-items"
                    }}),
                )
                .await;
                let next = receive(&mut socket, "thread/items/list").await;
                assert_eq!(next["params"]["cursor"], "more-items");
                send(
                    &mut socket,
                    json!({"id": next["id"], "result":{
                        "data":[{"turnId":"turn-0","item":answer}]
                    }}),
                )
                .await;
                return;
            }
            send(
                &mut socket,
                json!({"id": items["id"], "result":{"data":[{"turnId":"foreign", "item":answer}]}}),
            )
            .await;
        }
        RecoveryReply::WrongTurn => {
            send(&mut socket, json!({"id": list["id"], "result":{"data":[{"id":"foreign","status":"completed","items":[answer]}]}})).await;
        }
        RecoveryReply::HistoryError => {
            send(&mut socket, json!({"id": list["id"], "error":{"code": -32603, "message":"history unavailable"}})).await;
        }
    }
}

#[tokio::test]
async fn answers_an_early_request_once_and_preserves_worker_occupancy() {
    let fixture = Fixture::new();
    let server = fixture.serve(vec![Reply::Interactive]);
    let spec_file = fixture.root.join("interactive.json");
    let competing = fixture.root.join("competing.json");
    fs::write(&spec_file, fixture.spec("interactive").to_string()).unwrap();
    fs::write(&competing, fixture.spec("competing").to_string()).unwrap();
    let mut command = fixture.command();
    command
        .args([
            "task",
            "run",
            "--timeout-seconds",
            "12",
            "--interactive",
            "--socket",
        ])
        .arg(&fixture.socket)
        .arg("--spec")
        .arg(spec_file);
    let run = tokio::spawn(async move { command.output().await.unwrap() });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let (task, request) = loop {
        assert!(tokio::time::Instant::now() < deadline);
        if let Ok(db) = rusqlite::Connection::open_with_flags(
            fixture.state.join("runtime.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ) && let Ok(pair) =
            db.query_row("SELECT task_id,request_id FROM human_requests", [], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
        {
            break pair;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    };
    let rejected = fixture
        .command()
        .args(["task", "run", "--socket"])
        .arg(&fixture.socket)
        .arg("--spec")
        .arg(competing)
        .output()
        .await
        .unwrap();
    assert!(!rejected.status.success());
    let input = fixture.root.join("steer.txt");
    fs::write(&input, "Keep the original baseline.").unwrap();
    let invalid = [
        "task",
        "steer",
        &task,
        "--expected-turn-id",
        "old-turn",
        "--input-file",
        input.to_str().unwrap(),
        "--idempotency-key",
        "s",
    ];
    assert!(!fixture.cli(&invalid).await.status.success());
    let valid = [
        "task",
        "steer",
        &task,
        "--expected-turn-id",
        "turn-0",
        "--input-file",
        input.to_str().unwrap(),
        "--idempotency-key",
        "s",
    ];
    let submitted = json_output(fixture.cli(&valid).await);
    assert_eq!(submitted["state"], "queued");
    assert_eq!(
        json_output(fixture.cli(&valid).await)["action_id"],
        submitted["action_id"]
    );
    let answers = fixture.root.join("answers.json");
    fs::write(&answers, r#"{"format":{"answers":["JSON"]}}"#).unwrap();
    let args = [
        "input",
        "respond",
        &request,
        "--answers-file",
        answers.to_str().unwrap(),
    ];
    assert_eq!(json_output(fixture.cli(&args).await)["state"], "queued");
    assert!(!fixture.cli(&args).await.status.success());
    let approval = loop {
        assert!(tokio::time::Instant::now() < deadline);
        let approvals = json_output(fixture.cli(&["task", "approvals", &task]).await);
        if let Some(approval) = approvals.as_array().and_then(|items| items.first()) {
            break approval["request_id"].as_str().unwrap().to_owned();
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    };
    assert!(
        !fixture
            .cli(&["approval", "respond", &approval, "--decision", "accept"])
            .await
            .status
            .success()
    );
    assert_eq!(
        json_output(
            fixture
                .cli(&["approval", "respond", &approval, "--decision", "decline"])
                .await
        )["state"],
        "queued"
    );
    let result = json_output(run.await.unwrap());
    assert_eq!(result["status"], "completed");
    assert_eq!(result["turn_id"], "turn-0");
    assert_eq!(
        json_output(fixture.cli(&["task", "input-requests", &task]).await)[0]["state"],
        "sent_closed"
    );
    let detail = json_output(fixture.cli(&["task", "execution", &task]).await);
    assert_eq!(detail["steer_actions"][0]["state"], "acknowledged");
    server.await.unwrap();
}

#[tokio::test]
async fn resident_runtime_dispatches_offline_submissions_and_queries_them_by_project() {
    let fixture = Fixture::new();
    let conf = fixture.root.join("runtime.toml");
    let repo = json!(fixture.repo);
    let socket = json!(fixture.socket);
    fs::write(
        &conf,
        format!(
            r#"
[runtime]
max_active_executions=1
[app_server]
socket_path={socket}
history_namespace="test"
[projects.alpha]
repositories=[{repo}]
[projects.alpha.workers.default]
[projects.beta]
repositories=[{repo}]
[projects.beta.workers.default]
"#
        ),
    )
    .unwrap();
    let config = conf.to_str().unwrap();
    let path = fixture.root.join("queued.json");
    fs::write(&path, fixture.spec("shared-key").to_string()).unwrap();
    let spec = path.to_str().unwrap();
    let submit = |project| {
        [
            "task",
            "submit",
            "--config",
            config,
            "--project",
            project,
            "--spec",
            spec,
        ]
    };
    let first = json_output(fixture.cli(&submit("alpha")).await);
    let id = text(&first, "task_id");
    assert_eq!(first["status"], "queued");
    assert_eq!(
        json_output(fixture.cli(&submit("alpha")).await)["task_id"],
        id
    );
    let other = json_output(fixture.cli(&submit("beta")).await);
    assert_ne!(other["task_id"], id);
    assert_eq!(
        json_output(
            fixture
                .cli(&["task", "cancel", text(&other, "task_id")])
                .await
        )["status"],
        "canceled"
    );

    fs::write(&path, fixture.spec("next-key").to_string()).unwrap();
    let second = json_output(fixture.cli(&submit("alpha")).await);
    assert_eq!(second["status"], "queued");
    let page = json_output(
        fixture
            .cli(&[
                "task",
                "list",
                "--project",
                "alpha",
                "--query",
                "TEST FIXTURE",
                "--status",
                "queued",
                "--limit",
                "1",
            ])
            .await,
    );
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    let cursor = text(&page, "next_cursor");
    let next = json_output(
        fixture
            .cli(&[
                "task",
                "list",
                "--project",
                "alpha",
                "--query",
                "TEST FIXTURE",
                "--status",
                "queued",
                "--limit",
                "1",
                "--cursor",
                cursor,
            ])
            .await,
    );
    assert_ne!(next["items"][0]["task_id"], page["items"][0]["task_id"]);
    assert!(next["next_cursor"].is_null());
    assert!(
        !fixture
            .cli(&["task", "list", "--project", "beta", "--cursor", cursor])
            .await
            .status
            .success()
    );
    assert_eq!(
        json_output(
            fixture
                .cli(&["task", "cancel", text(&second, "task_id")])
                .await
        )["status"],
        "canceled"
    );

    let mut command = fixture.command();
    let mut service = command
        .args(["runtime", "serve", "--config", config])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        assert!(tokio::time::Instant::now() < deadline);
        let status = json_output(fixture.cli(&["task", "status", id]).await);
        if status["attention"] == json!(["backend_unavailable"]) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let server = fixture.serve(vec![Reply::First]);
    server.await.unwrap();
    loop {
        assert!(tokio::time::Instant::now() < deadline);
        let detail = json_output(fixture.cli(&["task", "execution", id]).await);
        if detail["task"]["status"] == "completed" {
            assert_eq!(detail["task"]["project_id"], "alpha");
            assert_eq!(detail["output_artifacts"].as_array().unwrap().len(), 3);
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    service.kill().await.unwrap();
}

#[tokio::test]
async fn choices_artifact_can_be_selected_by_a_follow_up_task() {
    let fixture = Fixture::new();
    let server = fixture.serve(vec![Reply::Choices, Reply::Selected]);
    let mut spec = fixture.spec("choices");
    spec["choices"] = json!(true);
    let a = json_output(fixture.run(&spec).await);
    assert_eq!(a["status"], "completed", "{a}");
    let a_id = text(&a, "task_id");
    let artifacts = json_output(fixture.cli(&["task", "artifacts", a_id]).await);
    let choice = artifact_id(&artifacts, "choices");
    let mut spec = fixture.spec("selected");
    spec["selected_choice"] = json!({"artifact_id":choice,"option_id":"text"});
    let b = json_output(fixture.run(&spec).await);
    assert_eq!(b["status"], "completed", "{b}");
    server.await.unwrap();
}

#[tokio::test]
async fn lost_dispatch_ack_is_recovered_by_client_id_and_old_snapshot_stays_frozen() {
    let fixture = Fixture::new();
    let server = fixture.serve(vec![Reply::Disconnect]);
    let original = json_output(fixture.run(&fixture.spec("lost-ack")).await);
    let id = text(&original, "task_id");
    assert!(original["turn_id"].is_null());
    server.await.unwrap();
    let backup = fixture.root.join("backup");
    assert_eq!(
        json_output(
            fixture
                .cli(&["runtime", "backup", "--out", backup.to_str().unwrap()])
                .await
        )["state"],
        "backed_up"
    );
    let db = rusqlite::Connection::open(fixture.state.join("runtime.db")).unwrap();
    let message: String = db
        .query_row(
            "SELECT client_message_id FROM dispatch_identities WHERE task_id=?1",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    fs::remove_file(&fixture.socket).unwrap();
    let listener = UnixListener::bind(&fixture.socket).unwrap();
    let workspace = fixture.worktree(id);
    let replay = tokio::spawn(async move {
        let (conn, _) = listener.accept().await.unwrap();
        let mut conn = accept_async(conn).await.unwrap();
        let init = receive(&mut conn, "initialize").await;
        send(
            &mut conn,
            json!({"id":init["id"],"result":{"codexHome":"/tmp"}}),
        )
        .await;
        receive(&mut conn, "initialized").await;
        let turn = json!({"id":"turn-0","status":"completed","items":[
            {"id":"input","type":"userMessage","clientId":message},
            {"id":"answer","type":"agentMessage","phase":"final_answer","text":json!({"help_text":FIRST_HELP,"prompt_text":FIRST_PROMPT}).to_string()}
        ]});
        let thread =
            json!({"id":"thread-0","cwd":workspace,"status":{"type":"idle"},"turns":[turn]});
        for _ in 0..2 {
            let req = receive(&mut conn, "thread/read").await;
            send(
                &mut conn,
                json!({"id":req["id"],"result":{"thread":thread}}),
            )
            .await;
        }
        let req = receive(&mut conn, "thread/turns/list").await;
        send(&mut conn, json!({"id":req["id"],"result":{"data":[turn]}})).await;
    });
    let recovered = recover_task(&fixture, id).await;
    assert_eq!(recovered["turn_id"], "turn-0");
    assert_eq!(recovered["status"], "completed");
    replay.await.unwrap();

    let restored = fixture.root.join("restored");
    let run = |args: &[&str]| {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_agent-cluster"));
        cmd.arg("--state").arg(&restored).args(args);
        cmd
    };
    assert_eq!(
        json_output(
            run(&["runtime", "restore", "--from", backup.to_str().unwrap()])
                .output()
                .await
                .unwrap()
        )["state"],
        "restore_quarantine"
    );
    let old = json_output(run(&["task", "status", id]).output().await.unwrap());
    assert!(old["turn_id"].is_null());
    assert!(
        old["attention"]
            .as_array()
            .unwrap()
            .contains(&json!("restore_quarantine"))
    );
    assert!(
        !run(&[
            "task",
            "recover",
            id,
            "--socket",
            fixture.socket.to_str().unwrap()
        ])
        .output()
        .await
        .unwrap()
        .status
        .success()
    );
    assert!(
        !run(&["task", "cancel", id])
            .output()
            .await
            .unwrap()
            .status
            .success()
    );
}

#[tokio::test]
async fn explicit_workspace_reclaim_retains_verified_change_set() {
    let fixture = Fixture::new();
    let server = fixture.serve(vec![Reply::First, Reply::FollowUp]);
    let first = json_output(fixture.run(&fixture.spec("retained")).await);
    let id = text(&first, "task_id");
    let artifacts = json_output(fixture.cli(&["task", "artifacts", id]).await);
    let patch = artifact_id(&artifacts, "change_set");
    let report = fixture.root.join("report.json");
    fs::write(&report, r#"{"reason":"evaluation hint"}"#).unwrap();
    let registered = json_output(
        fixture
            .cli(&[
                "artifact",
                "register",
                "--task",
                id,
                "--kind",
                "evaluation",
                "--file",
                report.to_str().unwrap(),
            ])
            .await,
    );
    assert!(
        !fixture
            .cli(&["workspace", "remove", "--task", id])
            .await
            .status
            .success()
    );
    fs::write(
        fixture.worktree(id).join("untracked.txt"),
        "external change",
    )
    .unwrap();
    assert!(
        !fixture
            .cli(&["workspace", "remove", "--task", id, "--confirm"])
            .await
            .status
            .success()
    );
    fs::remove_file(fixture.worktree(id).join("untracked.txt")).unwrap();
    let removed = json_output(
        fixture
            .cli(&["workspace", "remove", "--task", id, "--confirm"])
            .await,
    );
    assert_eq!(removed["exists"], false);
    assert_eq!(removed["git_registered"], false);
    assert!(removed["reclaimed_at_ms"].is_i64());
    let mut spec = fixture.spec("after-reclaim");
    spec["input_changeset"] = json!(patch);
    spec["evaluation"] = registered["artifact_id"].clone();
    assert_eq!(json_output(fixture.run(&spec).await)["status"], "completed");
    server.await.unwrap();
}

#[tokio::test]
async fn disk_reserve_blocks_dispatch_and_preserves_queued_cancel() {
    let fixture = Fixture::new();
    let conf = fixture.root.join("low-space.toml");
    fs::write(
        &conf,
        format!(
            r#"
[runtime]
max_active_executions=1
min_settlement_free_bytes=9223372036854775807
[app_server]
socket_path={}
history_namespace="test"
[projects.default]
repositories=[{}]
[projects.default.workers.default]
"#,
            json!(fixture.socket),
            json!(fixture.repo)
        ),
    )
    .unwrap();
    let config = conf.to_str().unwrap();
    let spec = fixture.root.join("disk-task.json");
    fs::write(&spec, fixture.spec("disk-task").to_string()).unwrap();
    let task = json_output(
        fixture
            .cli(&[
                "task",
                "submit",
                "--config",
                config,
                "--spec",
                spec.to_str().unwrap(),
            ])
            .await,
    );
    let id = text(&task, "task_id");
    let listener = UnixListener::bind(&fixture.socket).unwrap();
    let server = tokio::spawn(async move {
        let (conn, _) = listener.accept().await.unwrap();
        let mut conn = accept_async(conn).await.unwrap();
        let init = receive(&mut conn, "initialize").await;
        send(
            &mut conn,
            json!({"id":init["id"],"result":{"codexHome":"/tmp"}}),
        )
        .await;
        receive(&mut conn, "initialized").await;
        assert!(
            conn.next()
                .await
                .is_none_or(|item| !item.is_ok_and(|value| value.is_text()))
        );
    });
    let mut service = fixture
        .command()
        .args(["runtime", "serve", "--config", config])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(tokio::time::Instant::now() < deadline);
        let task = json_output(fixture.cli(&["task", "status", id]).await);
        if task["attention"] == json!(["disk_pressure"]) {
            assert_eq!(task["status"], "queued");
            assert!(task["thread_id"].is_null());
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let capacity = json_output(
        fixture
            .cli(&["runtime", "status", "--config", config])
            .await,
    );
    assert_eq!(capacity["disk_pressure"], true);
    assert_eq!(capacity["tasks"]["queued"], 1);
    assert_eq!(
        json_output(fixture.cli(&["task", "cancel", id]).await)["status"],
        "canceled"
    );
    server.await.unwrap();
    service.kill().await.unwrap();
}

#[tokio::test]
async fn can_abandon_isolated_preparation_before_dispatch() {
    let fixture = Fixture::new();
    let server = fixture.serve(vec![Reply::ThreadCreationLost, Reply::First]);
    let task = json_output(fixture.run(&fixture.spec("before-dispatch")).await);
    let id = text(&task, "task_id");
    assert_eq!(task["attention"], json!(["thread_creation_unknown"]));
    let abandoned = json_output(fixture.cli(&["task", "abandon-preparation", id]).await);
    assert_eq!(abandoned["reason_code"], "preparation_abandoned");
    assert!(fixture.worktree(id).exists());
    assert_eq!(
        json_output(fixture.run(&fixture.spec("next-after-abandon")).await)["status"],
        "completed"
    );
    server.await.unwrap();
}

#[tokio::test]
async fn recovery_requires_a_fresh_answer_to_an_approval_on_the_new_connection() {
    for observed in [true, false] {
        check_approval_after_recovery(observed).await;
    }
}

async fn check_approval_after_recovery(observed: bool) {
    let fixture = Fixture::new();
    let first = fixture.serve(vec![Reply::ApprovalDisconnect(observed)]);
    let mut spec = fixture.spec("approval-reconnect");
    spec["interactive"] = json!(true);
    let task = json_output(fixture.run(&spec).await);
    let id = text(&task, "task_id");
    first.await.unwrap();
    let old = json_output(fixture.cli(&["task", "approvals", id]).await);
    let previous = if observed {
        assert_eq!(old[0]["state"], "stale");
        Some(text(&old[0], "request_id"))
    } else {
        assert_eq!(old, json!([]));
        None
    };
    fs::remove_file(&fixture.socket).unwrap();
    let listener = UnixListener::bind(&fixture.socket).unwrap();
    let workspace = fixture.worktree(id);
    let resumed = tokio::spawn(async move {
        let (conn, _) = listener.accept().await.unwrap();
        let mut conn = accept_async(conn).await.unwrap();
        let init = receive(&mut conn, "initialize").await;
        send(
            &mut conn,
            json!({"id":init["id"],"result":{"codexHome":"/tmp"}}),
        )
        .await;
        receive(&mut conn, "initialized").await;
        let thread = json!({"id":"thread-0","cwd":workspace,"status":{"type":"active"}});
        let turn = json!({"id":"turn-0","status":"inProgress","items":[]});
        let inspect = receive(&mut conn, "thread/read").await;
        send(&mut conn,json!({"id":55,"method":"item/commandExecution/requestApproval",
            "params":{"threadId":"thread-0","turnId":"turn-0","itemId":"shell","availableDecisions":["decline"]}})).await;
        send(
            &mut conn,
            json!({"id":inspect["id"],"result":{"thread":thread}}),
        )
        .await;
        let list = receive(&mut conn, "thread/turns/list").await;
        send(&mut conn, json!({"id":list["id"],"result":{"data":[turn]}})).await;
        let resume = receive(&mut conn, "thread/resume").await;
        send(
            &mut conn,
            json!({"id":resume["id"],"result":{"thread":thread,"approvalPolicy":"never",
            "sandbox":{"type":"readOnly","networkAccess":false}}}),
        )
        .await;
        let list = receive(&mut conn, "thread/turns/list").await;
        send(&mut conn, json!({"id":list["id"],"result":{"data":[turn]}})).await;
        assert_eq!(
            read(&mut conn).await,
            json!({"id":55,"result":{"decision":"decline"}})
        );
        send(&mut conn,json!({"method":"serverRequest/resolved","params":{"threadId":"thread-0","requestId":55}})).await;
        let output = json!({"help_text":FIRST_HELP,"prompt_text":FIRST_PROMPT}).to_string();
        send(
            &mut conn,
            json!({"method":"item/completed","params":{"threadId":"thread-0","turnId":"turn-0",
            "item":{"id":"answer","type":"agentMessage","phase":"final_answer","text":output}}}),
        )
        .await;
        send(&mut conn, terminal("thread-0", "turn-0")).await;
    });
    let mut command = fixture.command();
    command.args([
        "task",
        "recover",
        id,
        "--socket",
        fixture.socket.to_str().unwrap(),
        "--timeout-seconds",
        "10",
    ]);
    let recover = tokio::spawn(async move { command.output().await.unwrap() });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let fresh = loop {
        assert!(tokio::time::Instant::now() < deadline);
        let approvals = json_output(fixture.cli(&["task", "approvals", id]).await);
        if let Some(request) = approvals
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["state"] == "pending")
        {
            break text(request, "request_id").to_owned();
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    };
    if let Some(previous) = previous {
        assert_ne!(fresh, previous);
        assert!(
            !fixture
                .cli(&["approval", "respond", previous, "--decision", "decline"])
                .await
                .status
                .success()
        );
    }
    assert_eq!(
        json_output(
            fixture
                .cli(&["approval", "respond", &fresh, "--decision", "decline"])
                .await
        )["state"],
        "queued"
    );
    assert_eq!(json_output(recover.await.unwrap())["status"], "completed");
    resumed.await.unwrap();
}

#[tokio::test]
async fn paused_worker_stays_queued_while_another_worker_completes() {
    let fixture = Fixture::new();
    let config = fixture.root.join("paused.toml");
    fs::write(
        &config,
        format!(
            r#"
[runtime]
max_active_executions=2
[app_server]
socket_path={}
history_namespace="pause"
[projects.default]
repositories=[{}]
[projects.default.workers.default]
[projects.default.workers.second]
"#,
            json!(fixture.socket),
            json!(fixture.repo)
        ),
    )
    .unwrap();
    let configuration = config.to_str().unwrap();
    let config_check = fixture
        .cli(&[
            "runtime",
            "check",
            "--config",
            configuration,
            "--project",
            "default",
        ])
        .await;
    assert!(!config_check.status.success());
    let decoded: Value = serde_json::from_slice(&config_check.stdout).unwrap();
    assert_eq!(decoded["ok"], false);
    assert!(
        decoded["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["code"] == "app_server" && x["status"] == "failed")
    );
    let a = fixture.root.join("a.json");
    let b = fixture.root.join("b.json");
    fs::write(&a, fixture.spec("a").to_string()).unwrap();
    fs::write(&b, fixture.spec("b").to_string()).unwrap();
    let a = json_output(
        fixture
            .cli(&[
                "task",
                "submit",
                "--config",
                configuration,
                "--spec",
                a.to_str().unwrap(),
            ])
            .await,
    );
    let b = json_output(
        fixture
            .cli(&[
                "task",
                "submit",
                "--config",
                configuration,
                "--spec",
                b.to_str().unwrap(),
                "--worker",
                "second",
            ])
            .await,
    );
    let aid = text(&a, "task_id");
    let bid = text(&b, "task_id");
    assert_eq!(
        json_output(
            fixture
                .cli(&["worker", "pause", "default", "--reason", "Review scope"])
                .await
        )["paused"],
        true
    );
    let server = fixture.serve(vec![Reply::First, Reply::First]);
    let mut service = fixture
        .command()
        .args(["runtime", "serve", "--config", configuration])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        assert!(tokio::time::Instant::now() < deadline);
        let status = json_output(fixture.cli(&["task", "status", bid]).await);
        if status["status"] == "completed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let paused = json_output(fixture.cli(&["task", "status", aid]).await);
    assert_eq!(paused["status"], "queued");
    assert_eq!(paused["attention"], json!(["worker_paused"]));
    assert_eq!(paused["reason"], "Review scope");
    assert_eq!(
        json_output(
            fixture
                .cli(&["worker", "resume", "default", "--reason", "Scope accepted"])
                .await
        )["paused"],
        false
    );
    server.await.unwrap();
    loop {
        assert!(tokio::time::Instant::now() < deadline);
        if json_output(fixture.cli(&["task", "status", aid]).await)["status"] == "completed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    service.kill().await.unwrap();
}

#[tokio::test]
async fn repository_writer_checks_scope_before_dispatch_and_before_capture() {
    let fixture = Fixture::new();
    let conf = fixture.root.join("scope.toml");
    fs::write(
        &conf,
        format!(
            r#"
[runtime]
max_active_executions=1
[app_server]
socket_path={}
history_namespace="scope"
[projects.default]
repositories=[{}]
[projects.default.workers.default]
writer=true
writer_paths=["tracked.rs"]
"#,
            json!(fixture.socket),
            json!(fixture.repo)
        ),
    )
    .unwrap();
    let file = fixture.root.join("scope.json");
    let mut spec = fixture.spec("scope");
    spec["mode"] = json!("repo_change");
    spec["writer"] = json!(true);
    spec["write_paths"] = json!(["not-authorized.rs"]);
    fs::write(&file, spec.to_string()).unwrap();
    let args = [
        "task",
        "submit",
        "--config",
        conf.to_str().unwrap(),
        "--spec",
        file.to_str().unwrap(),
    ];
    assert!(!fixture.cli(&args).await.status.success());
    spec["write_paths"] = json!(["tracked.rs"]);
    fs::write(&file, spec.to_string()).unwrap();
    let task = json_output(fixture.cli(&args).await);
    let id = text(&task, "task_id");
    let server = fixture.serve(vec![Reply::RepoOutOfScope]);
    let mut runtime = fixture
        .command()
        .args(["runtime", "serve", "--config", conf.to_str().unwrap()])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    server.await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(tokio::time::Instant::now() < deadline);
        let status = json_output(fixture.cli(&["task", "status", id]).await);
        if status["attention"] == json!(["workspace_changed"]) {
            assert!(status["reason"].as_str().unwrap().contains("unexpected.rs"));
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        json_output(fixture.cli(&["task", "artifacts", id]).await),
        json!([])
    );
    assert!(fixture.worktree(id).join("unexpected.rs").exists());
    assert!(!fixture.repo.join("unexpected.rs").exists());
    runtime.kill().await.unwrap();
}

#[tokio::test]
async fn upgrading_artifact_catalog_preserves_existing_steer_references() {
    let fixture = Fixture::new();
    let server = fixture.serve(vec![Reply::First]);
    let task = json_output(fixture.run(&fixture.spec("old-catalog")).await);
    server.await.unwrap();
    let id = text(&task, "task_id");
    let old = json_output(fixture.cli(&["task", "artifacts", id]).await);
    let artifact = artifact_id(&old, "help_text");
    let db = rusqlite::Connection::open(fixture.state.join("runtime.db")).unwrap();
    db.execute_batch("PRAGMA foreign_keys=OFF;
        CREATE TABLE previous_artifacts(
          artifact_id TEXT PRIMARY KEY, task_id TEXT REFERENCES tasks(task_id),
          kind TEXT CHECK(kind IN ('change_set','help_text','prompt_text','evaluation','choices','steer_input')),
          sha256 TEXT,size_bytes INTEGER);
        INSERT INTO previous_artifacts SELECT * FROM artifacts;
        DROP TABLE artifacts;
        ALTER TABLE previous_artifacts RENAME TO artifacts;").unwrap();
    db.execute(
        "INSERT INTO steer_actions VALUES ('old-steer',?1,'old-key','turn-0',?2,'acknowledged')",
        [id, artifact],
    )
    .unwrap();
    assert!(
        fixture
            .cli(&["worker", "register", "upgrade-probe"])
            .await
            .status
            .success()
    );
    assert_eq!(
        db.query_row(
            "SELECT artifact_id FROM steer_actions WHERE action_id='old-steer'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        artifact
    );
    assert!(
        !db.prepare("PRAGMA foreign_key_check")
            .unwrap()
            .exists([])
            .unwrap()
    );
    assert_eq!(
        fixture.cli(&["artifact", "read", artifact]).await.stdout,
        FIRST_HELP.as_bytes()
    );
}

#[tokio::test]
async fn configured_workers_send_distinct_model_settings_and_keep_their_execution_snapshot() {
    let fixture = Fixture::new();
    let conf = fixture.root.join("runtime.toml");
    let context_file = fixture.root.join("project.md");
    let instructions_file = fixture.root.join("worker.md");
    fs::write(&context_file, "Original project context").unwrap();
    fs::write(&instructions_file, "Original worker instructions").unwrap();
    fs::write(
        &conf,
        format!(
            r#"
[runtime]
max_active_executions=1
recovery_timeout_seconds=7
[app_server]
socket_path={}
history_namespace="profiles"
connect_timeout_seconds=3
[app_server.codex_defaults]
service_tier="default"
[projects.demo]
repositories=[{}]
context_file="project.md"
[projects.demo.workers.leader]
timeout_seconds=1
instructions_file="worker.md"
[projects.demo.workers.leader.codex]
model="leader-model"
reasoning_effort="high"
service_tier="priority"
[projects.demo.workers.leader.codex.subagents.scout]
description="Review independently"
model="worker-model"
reasoning_effort="low"
[projects.demo.workers.writer]
timeout_seconds=1
instructions_file="worker.md"
[projects.demo.workers.writer.codex]
model="worker-model"
reasoning_effort="low"
"#,
            json!(fixture.socket),
            json!(fixture.repo)
        ),
    )
    .unwrap();
    let config = conf.to_str().unwrap();
    let spec_file = fixture.root.join("spec.json");
    let mut ids = Vec::new();
    for (worker, interactive) in [("leader", true), ("writer", false)] {
        let mut spec = fixture.spec(worker);
        spec["interactive"] = json!(interactive);
        fs::write(&spec_file, spec.to_string()).unwrap();
        let submitted = json_output(
            fixture
                .cli(&[
                    "task",
                    "submit",
                    "--config",
                    config,
                    "--project",
                    "demo",
                    "--worker",
                    worker,
                    "--spec",
                    spec_file.to_str().unwrap(),
                ])
                .await,
        );
        ids.push(text(&submitted, "task_id").to_owned());
    }

    let listener = UnixListener::bind(&fixture.socket).unwrap();
    let server = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(12), async {
            for index in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = accept_async(stream).await.unwrap();
                let initialize = receive(&mut socket, "initialize").await;
                let leader = initialize["params"]["capabilities"]["experimentalApi"] == true;
                let (model, effort, tier) = if leader { ("leader-model", "high", "priority") } else { ("worker-model", "low", "default") };
                send(&mut socket, json!({"id":initialize["id"],"result":{"codexHome":"/tmp"}})).await;
                receive(&mut socket, "initialized").await;
                send_profile_catalog(&mut socket).await;
                let start = receive(&mut socket, "thread/start").await;
                assert_eq!(start["params"]["model"], model);
                assert_eq!(start["params"]["serviceTier"], tier);
                assert_eq!(start["params"]["config"]["model_reasoning_effort"], effort);
                if leader {
                    let role = &start["params"]["config"]["agents"]["scout"];
                    let role_file = Path::new(role["config_file"].as_str().unwrap());
                    let parsed: toml::Value = toml::from_str(&fs::read_to_string(role_file).unwrap()).unwrap();
                    assert_eq!(parsed["model"].as_str(), Some("worker-model"));
                    assert_eq!(parsed["model_reasoning_effort"].as_str(), Some("low"));
                    assert_eq!(role["description"], "Review independently");
                }
                let thread_id = format!("profile-thread-{index}");
                let turn_id = format!("profile-turn-{index}");
                send(&mut socket, json!({"id":start["id"],"result":{"thread":{"id":thread_id},
                    "model":model,"reasoningEffort":effort,"serviceTier":tier,"approvalPolicy":"never",
                    "sandbox":{"type":"readOnly","networkAccess":false}}})).await;
                let turn = receive(&mut socket, "turn/start").await;
                assert_eq!(turn["params"]["effort"], effort);
                let prompt = text(&turn["params"]["input"][0], "text");
                assert!(prompt.contains("Original project context"));
                assert!(prompt.contains("Original worker instructions"));
                if leader {
                    let settings = &turn["params"]["collaborationMode"]["settings"];
                    assert_eq!(settings["model"], model);
                    assert_eq!(settings["reasoning_effort"], effort);
                } else {
                    assert!(turn["params"]["collaborationMode"].is_null());
                }
                send(&mut socket, turn_result(&turn, &turn_id)).await;
                if index == 1 {
                    // Keep the connection open until the Worker observation deadline closes it.
                    if let Some(frame) = socket.next().await {
                        assert!(!frame.is_ok_and(|message| message.is_text()));
                    }
                    return;
                }
                let answer = json!({"help_text": FIRST_HELP, "prompt_text": FIRST_PROMPT}).to_string();
                send(&mut socket, json!({"method":"item/completed","params":{"threadId":thread_id,"turnId":turn_id,
                    "item":{"type":"agentMessage","id":"answer","phase":"final_answer","text":answer}}})).await;
                send(&mut socket, terminal(&thread_id, &turn_id)).await;
            }
        }).await.unwrap();
    });
    let mut runtime = fixture
        .command()
        .args(["runtime", "serve", "--config", config])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    server.await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let original_id = loop {
        let mut id = None;
        for candidate in &ids {
            let task = json_output(fixture.cli(&["task", "status", candidate]).await);
            if task["turn_id"] == "profile-turn-1" {
                assert_eq!(task["thread_id"], "profile-thread-1");
                id = Some(candidate);
                break;
            }
        }
        if let Some(id) = id {
            break id;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    let before = json_output(fixture.cli(&["task", "execution", original_id]).await);
    let original_policy = before["execution_policy"].clone();
    assert_eq!(original_policy["timeout_seconds"], 1);
    assert_eq!(original_policy["recovery_timeout_seconds"], 7);
    assert!(original_policy["project_context"]["sha256"].is_string());
    assert!(original_policy["worker_instructions"]["sha256"].is_string());
    assert!(!before.to_string().contains("Original worker instructions"));

    runtime.kill().await.unwrap();
    fs::write(&context_file, "Updated project context").unwrap();
    fs::write(&instructions_file, "Updated worker instructions").unwrap();
    let config_text = fs::read_to_string(&conf).unwrap();
    fs::write(
        &conf,
        config_text
            .replace("leader-model", "new-leader")
            .replace("worker-model", "new-worker")
            .replace("timeout_seconds=1", "timeout_seconds=8")
            .replace("recovery_timeout_seconds=7", "recovery_timeout_seconds=9"),
    )
    .unwrap();

    fs::remove_file(&fixture.socket).unwrap();
    let listener = UnixListener::bind(&fixture.socket).unwrap();
    let worktree = fixture.worktree(original_id);
    let recovery = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(10), async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = accept_async(stream).await.unwrap();
                let initialize = receive(&mut socket, "initialize").await;
                send(
                    &mut socket,
                    json!({"id":initialize["id"],"result":{"codexHome":"/tmp"}}),
                )
                .await;
                receive(&mut socket, "initialized").await;
                let thread = receive(&mut socket, "thread/read").await;
                assert_eq!(thread["params"]["threadId"], "profile-thread-1");
                send(
                    &mut socket,
                    json!({"id":thread["id"],"result":{"thread":{
                        "id":"profile-thread-1","cwd":worktree,"status":{"type":"idle"}
                    }}}),
                )
                .await;
                let snapshot = receive(&mut socket, "thread/turns/list").await;
                let answer =
                    json!({"help_text": FIRST_HELP, "prompt_text": FIRST_PROMPT}).to_string();
                send(&mut socket, json!({"id":snapshot["id"],"result":{"data":[{
                "id":"profile-turn-1","status":"completed","items":[
                    {"type":"agentMessage","id":"answer","phase":"final_answer","text":answer}
                ]
            }]}})).await;
                drop(socket);
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = accept_async(stream).await.unwrap();
                let initialize = receive(&mut socket, "initialize").await;
                send(&mut socket, json!({"id":initialize["id"],"result":{"codexHome":"/tmp"}})).await;
                receive(&mut socket, "initialized").await;
                let models = receive(&mut socket, "model/list").await;
                send(&mut socket, json!({"id":models["id"],"result":{"data":[
                    {"model":"new-worker","supportedReasoningEfforts":[{"reasoningEffort":"low"}]}
                ]}})).await;
                let thread = receive(&mut socket, "thread/start").await;
                assert_eq!(thread["params"]["model"], "new-worker");
                send(&mut socket, json!({"id":thread["id"],"result":{"thread":{"id":"new-thread"},
                    "model":"new-worker","reasoningEffort":"low","serviceTier":"default","approvalPolicy":"never",
                    "sandbox":{"type":"readOnly","networkAccess":false}}})).await;
                let turn = receive(&mut socket, "turn/start").await;
                let prompt = text(&turn["params"]["input"][0], "text");
                assert!(prompt.contains("Updated project context"));
                assert!(prompt.contains("Updated worker instructions"));
                send(&mut socket, turn_result(&turn, "new-turn")).await;
                send(&mut socket, json!({"method":"item/completed","params":{"threadId":"new-thread","turnId":"new-turn",
                    "item":{"type":"agentMessage","id":"answer","phase":"final_answer","text":answer}}})).await;
                send(&mut socket, terminal("new-thread", "new-turn")).await;
            })
            .await
            .unwrap()
    });
    let mut runtime = fixture
        .command()
        .args(["runtime", "serve", "--config", config])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    fs::write(&spec_file, fixture.spec("after-restart").to_string()).unwrap();
    let new_task = json_output(
        fixture
            .cli(&[
                "task",
                "submit",
                "--config",
                config,
                "--project",
                "demo",
                "--worker",
                "writer",
                "--spec",
                spec_file.to_str().unwrap(),
            ])
            .await,
    );
    let new_id = text(&new_task, "task_id");
    recovery.await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    for (id, model, effort) in [
        (&ids[0], "leader-model", "high"),
        (&ids[1], "worker-model", "low"),
    ] {
        loop {
            let detail = json_output(fixture.cli(&["task", "execution", id]).await);
            if detail["task"]["status"] == "completed" {
                assert_eq!(detail["codex_profile"]["requested"]["model"], model);
                if id == original_id {
                    assert_eq!(detail["task"]["turn_id"], "profile-turn-1");
                    assert_eq!(detail["execution_policy"], original_policy);
                }
                assert_eq!(
                    detail["codex_profile"]["thread_confirmed"]["reasoning_effort"],
                    effort
                );
                if model == "leader-model" {
                    assert!(detail["codex_profile"]["role_revisions"]["scout"].is_string());
                }
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "{detail}");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    loop {
        let detail = json_output(fixture.cli(&["task", "execution", new_id]).await);
        if detail["task"]["status"] == "completed" {
            let policy = &detail["execution_policy"];
            assert_eq!(policy["timeout_seconds"], 8);
            assert_eq!(policy["recovery_timeout_seconds"], 9);
            assert_ne!(
                policy["project_context"]["sha256"],
                original_policy["project_context"]["sha256"]
            );
            assert_ne!(
                policy["worker_instructions"]["sha256"],
                original_policy["worker_instructions"]["sha256"]
            );
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{detail}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    runtime.kill().await.unwrap();
}

async fn send_profile_catalog(socket: &mut WebSocketStream<UnixStream>) {
    let list = receive(socket, "model/list").await;
    send(socket, json!({"id":list["id"],"result":{"data":[
        {"model":"leader-model","isDefault":true,"supportedReasoningEfforts":[{"reasoningEffort":"high"}],"serviceTiers":[{"id":"priority"}]},
        {"model":"worker-model","supportedReasoningEfforts":[{"reasoningEffort":"low"}],"serviceTiers":[{"id":"priority"}]}
    ]}})).await;
}

#[tokio::test]
async fn preflight_rejects_an_unverified_role_tier_even_when_the_model_offers_it() {
    let fixture = Fixture::new();
    let conf = fixture.root.join("runtime.toml");
    fs::write(
        &conf,
        format!(
            r#"
[runtime]
max_active_executions=1
[app_server]
socket_path={}
history_namespace="profiles"
[projects.demo]
repositories=[{}]
[projects.demo.workers.leader.codex.subagents.scout]
description="Review independently"
model="worker-model"
service_tier="priority"
"#,
            json!(fixture.socket),
            json!(fixture.repo)
        ),
    )
    .unwrap();
    let listener = UnixListener::bind(&fixture.socket).unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        let initialize = receive(&mut socket, "initialize").await;
        send(&mut socket, json!({"id":initialize["id"],"result":{"codexHome":"/tmp","userAgent":"codex/0.174.0"}})).await;
        receive(&mut socket, "initialized").await;
        send_profile_catalog(&mut socket).await;
    });
    let output = fixture
        .cli(&[
            "runtime",
            "check",
            "--project",
            "demo",
            "--config",
            conf.to_str().unwrap(),
        ])
        .await;
    assert!(!output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let reason = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["code"] == "codex_profile")
        .unwrap()["reason"]
        .as_str()
        .unwrap();
    assert!(
        reason.contains("Worker leader")
            && reason.contains("subagent scout")
            && reason.contains("service_tier"),
        "{report}"
    );
    server.await.unwrap();
}

#[tokio::test]
async fn effective_config_is_available_before_connecting_to_codex() {
    let fixture = Fixture::new();
    let config = fixture.root.join("effective.toml");
    fs::write(
        &config,
        format!(
            r#"
[runtime]
max_active_executions = 2
timeout_seconds = 180
[app_server]
socket_path = {}
history_namespace = "effective"
[app_server.codex_defaults]
model = "inherited-model"
[projects.demo]
repositories = [{}]
[projects.demo.workers.default]
writer = false
[projects.demo.workers.default.codex]
model = "chosen-model"
[projects.demo.workers.other]
"#,
            json!(fixture.socket),
            json!(fixture.repo)
        ),
    )
    .unwrap();
    let output = fixture
        .cli(&[
            "runtime",
            "check",
            "--project",
            "demo",
            "--config",
            config.to_str().unwrap(),
        ])
        .await;
    assert!(!output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let effective = &report["effective_config"];
    assert_eq!(effective["activation"], "on_runtime_start");
    assert_eq!(
        effective["runtime"]["timeout_seconds"],
        json!({"value":180,"source":"runtime"})
    );
    assert_eq!(
        effective["runtime"]["min_settlement_free_bytes"]["source"],
        "built_in_default"
    );
    assert_eq!(
        effective["workers"]["default"]["writer"],
        json!({"value":false,"source":"worker"})
    );
    assert_eq!(
        effective["workers"]["default"]["codex"]["model"],
        json!({"value":"chosen-model","source":"worker"})
    );
    assert_eq!(
        effective["workers"]["other"]["codex"]["model"],
        json!({"value":"inherited-model","source":"app_server_defaults"})
    );
    assert_eq!(
        effective["workers"]["other"]["codex"]["service_tier"],
        json!({"value":null,"source":"codex_default"})
    );
    assert!(!fixture.state.join("runtime.db").exists());
}

#[tokio::test]
async fn tightened_worker_authorization_leaves_existing_task_queued() {
    let fixture = Fixture::new();
    let conf = fixture.root.join("policy.toml");
    let base = format!(
        r#"
[runtime]
max_active_executions = 1
[app_server]
socket_path = {}
history_namespace = "policy"
[projects.default]
repositories = [{}]
[projects.default.workers.default]
"#,
        json!(fixture.socket),
        json!(fixture.repo)
    );
    fs::write(&conf, &base).unwrap();
    let spec_file = fixture.root.join("interactive.json");
    let mut spec = fixture.spec("previous-policy");
    spec["interactive"] = json!(true);
    fs::write(&spec_file, spec.to_string()).unwrap();
    let config = conf.to_str().unwrap();
    let submit = [
        "task",
        "submit",
        "--config",
        config,
        "--spec",
        spec_file.to_str().unwrap(),
    ];
    let accepted = json_output(fixture.cli(&submit).await);
    let id = text(&accepted, "task_id");

    fs::write(
        &conf,
        format!("{base}\nallow_interactive = false\nallowed_task_modes = [\"cli_rsi\"]\n"),
    )
    .unwrap();
    spec["idempotency_key"] = json!("new-policy");
    fs::write(&spec_file, spec.to_string()).unwrap();
    let denied = fixture.cli(&submit).await;
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("does not allow interactive tasks"));

    let mut service = fixture
        .command()
        .args(["runtime", "serve", "--config", config])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status = json_output(fixture.cli(&["task", "status", id]).await);
        if status["attention"] == json!(["project_policy_changed"]) {
            assert_eq!(status["status"], "queued");
            assert!(status["thread_id"].is_null());
            assert!(!fixture.worktree(id).exists());
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{status}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    service.kill().await.unwrap();
}
