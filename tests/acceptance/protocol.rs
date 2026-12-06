use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio::time::{Instant, sleep, timeout};
use tokio_tungstenite::{WebSocketStream, client_async, tungstenite::Message};

struct Client {
    socket: WebSocketStream<UnixStream>,
    sequence: u64,
    requests: Vec<Value>,
}

impl Client {
    async fn connect(path: &Path) -> Result<Self> {
        let (socket, _) = client_async("ws://localhost/", UnixStream::connect(path).await?).await?;
        let mut client = Self {
            socket,
            sequence: 0,
            requests: Vec::new(),
        };
        client
            .call(
                "initialize",
                json!({"clientInfo":{"name":"agent-cluster-acceptance","version":"1"}}),
            )
            .await?;
        client
            .send(json!({"method":"initialized","params":{}}))
            .await?;
        Ok(client)
    }

    async fn send(&mut self, msg: Value) -> Result<()> {
        self.socket.send(Message::text(msg.to_string())).await?;
        Ok(())
    }

    async fn read(&mut self) -> Result<Value> {
        loop {
            let frame = self
                .socket
                .next()
                .await
                .context("App Server disconnected")??;
            if let Message::Text(text) = frame {
                return Ok(serde_json::from_str(&text)?);
            }
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.sequence += 1;
        let id = self.sequence;
        self.send(json!({"id":id,"method":method,"params":params}))
            .await?;
        loop {
            let event = self.read().await?;
            if event.get("method").is_none() && event["id"] == id {
                ensure!(event.get("error").is_none(), "{method}: {}", event["error"]);
                return event.get("result").cloned().context("missing RPC result");
            }
            if event["method"] == "item/commandExecution/requestApproval" {
                self.requests.push(event);
            }
        }
    }

    async fn next_approval(&mut self) -> Result<Value> {
        if let Some(event) = self.requests.pop() {
            return Ok(event);
        }
        loop {
            let event = self.read().await?;
            if event["method"] == "item/commandExecution/requestApproval" {
                return Ok(event);
            }
            ensure!(
                event["method"] != "turn/completed",
                "turn ended before the expected approval"
            );
        }
    }
}

async fn disk_boundary(socket: &Path, root: &Path) -> Result<Value> {
    let worktree = root.join("sandbox-probe");
    std::fs::create_dir(&worktree)?;
    let inside = worktree.join("inside.txt");
    let sibling = root.join("sandbox-sibling.txt");
    std::fs::write(&sibling, "unchanged")?;
    let mut client = Client::connect(socket).await?;
    for (target, success) in [(&inside, true), (&sibling, false)] {
        let result = client
            .call(
                "command/exec",
                json!({
                    "cwd":worktree,"timeoutMs":5000,
                    "command":["/bin/sh","-c","printf probe > \"$1\"","probe",target],
                    "sandboxPolicy":{"type":"workspaceWrite","writableRoots":[worktree],
                        "excludeTmpdirEnvVar":true,"excludeSlashTmp":true,"networkAccess":false}
                }),
            )
            .await?;
        ensure!(
            (result["exitCode"] == 0) == success,
            "unexpected sandbox command result: {result}"
        );
    }
    ensure!(
        std::fs::read_to_string(&inside)? == "probe"
            && std::fs::read_to_string(&sibling)? == "unchanged",
        "sandbox probe changed the wrong file"
    );
    Ok(json!({"status":"passed"}))
}

#[derive(Clone, Copy, PartialEq)]
enum Approval {
    Approved,
    Pending,
    OfflineFirst,
}

async fn approval(socket: &Path, root: &Path, mode: Approval) -> Result<Value> {
    let mut client = Client::connect(socket).await?;
    let thread = client
        .call(
            "thread/start",
            json!({"cwd":root,"sandbox":"read-only","approvalPolicy":"untrusted"}),
        )
        .await?;
    let thread = thread["thread"]["id"].as_str().context("missing thread")?;
    let text = if mode == Approval::Approved {
        "Use the foreground shell tool to run exactly /bin/sleep 5 then report the result."
    } else {
        "Use the shell tool to run exactly /usr/bin/touch approval-marker. Stop if approval is denied or unavailable."
    };
    let start = client
        .call(
            "turn/start",
            json!({"threadId":thread,"input":[{"type":"text","text":text}]}),
        )
        .await?;
    let turn = start["turn"]["id"].as_str().context("missing turn")?;
    if mode == Approval::OfflineFirst {
        ensure!(
            client.requests.is_empty(),
            "approval was already requested before disconnect"
        );
    } else {
        let request = timeout(Duration::from_secs(35), client.next_approval()).await??;
        ensure!(
            request["params"]["threadId"] == thread && request["params"]["turnId"] == turn,
            "approval identity differs from the probe"
        );
        if mode == Approval::Approved {
            ensure!(
                request["params"]["cwd"].as_str().map(Path::new) == Some(root),
                "unexpected shell directory"
            );
            let command = request["params"]["command"].as_str().unwrap_or_default();
            ensure!(
                matches!(
                    command,
                    "/bin/sleep 5"
                        | "sleep 5"
                        | "/bin/zsh -c '/bin/sleep 5'"
                        | "/bin/zsh -lc '/bin/sleep 5'"
                ),
                "probe command did not match the approved sleep"
            );
            client
                .send(json!({"id":request["id"],"result":{"decision":"accept"}}))
                .await?;
            loop {
                let event = client.read().await?;
                if event["method"] == "serverRequest/resolved"
                    && event["params"]["requestId"] == request["id"]
                {
                    break;
                }
            }
        }
    }
    drop(client);
    sleep(Duration::from_secs(8)).await;
    let mut observer = Client::connect(socket).await?;
    let mut reissued = false;
    if mode != Approval::Approved {
        let resumed = observer
            .call(
                "thread/resume",
                json!({"threadId":thread,"excludeTurns":true}),
            )
            .await;
        if let Ok(snapshot) = resumed {
            ensure!(
                snapshot["thread"]["id"] == thread,
                "observer resumed the wrong thread"
            );
        }
    }
    let deadline = Instant::now() + Duration::from_secs(14);
    loop {
        let history = observer
            .call(
                "thread/read",
                json!({"threadId":thread,"includeTurns":true}),
            )
            .await?;
        if mode != Approval::Approved
            && !reissued
            && let Some(request) = observer.requests.pop()
        {
            let params = &request["params"];
            ensure!(
                params["threadId"] == thread
                    && params["turnId"] == turn
                    && params["cwd"].as_str().map(Path::new) == Some(root),
                "reissued approval identity differs"
            );
            observer
                .send(json!({"id":request["id"],"result":{"decision":"decline"}}))
                .await?;
            reissued = true;
        }
        let result = history["thread"]["turns"]
            .as_array()
            .and_then(|items| items.iter().find(|item| item["id"] == turn))
            .unwrap_or(&Value::Null);
        let tools = result["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item["type"] == "commandExecution")
            .map(|item| json!({"status":item["status"],"exit_code":item["exitCode"]}))
            .collect::<Vec<_>>();
        ensure!(
            !root.join("approval-marker").exists(),
            "an unapproved probe write took effect"
        );
        let tool_completed = tools
            .iter()
            .any(|item| item["status"] == "completed" && item["exit_code"] == 0);
        let terminal = matches!(
            result["status"].as_str(),
            Some("completed" | "failed" | "interrupted")
        );
        let proven = if mode == Approval::Approved {
            tool_completed
        } else {
            tools
                .iter()
                .any(|item| matches!(item["status"].as_str(), Some("declined" | "failed")))
                || mode == Approval::Pending && terminal
        };
        if proven || terminal || Instant::now() >= deadline {
            return Ok(json!({"status":if proven {"passed"}else{"needs_evidence"},
                "thread_id":thread,"turn_id":turn,"native_status":result["status"],"tools":tools,"reissued":reissued}));
        }
        sleep(Duration::from_secs(1)).await;
    }
}

pub fn run(socket: &Path, root: &Path) -> Result<Value> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let sandbox=timeout(Duration::from_secs(15),disk_boundary(socket,root)).await??;
        let approve=root.join("approval-approved");
        let pending=root.join("approval-pending");
        let offline=root.join("approval-offline");
        for folder in [&approve,&pending,&offline] {std::fs::create_dir(folder)?;}
        async fn observe(socket:&Path,root:&Path,mode:Approval)->Value{
            match timeout(Duration::from_secs(62),approval(socket,root,mode)).await {
                Ok(Ok(value))=>value,
                Ok(Err(error))=>json!({"status":"needs_evidence","reason":format!("{error:#}")}),
                Err(_)=>json!({"status":"needs_evidence","reason":"probe timed out"}),
            }
        }
        let (approved,pending,offline)=tokio::join!(
            observe(socket,&approve,Approval::Approved),
            observe(socket,&pending,Approval::Pending),
            observe(socket,&offline,Approval::OfflineFirst),
        );
        // The outcomes above describe observation, independently of this filesystem assertion.
        ensure!(!root.join("approval-pending/approval-marker").exists()
            && !root.join("approval-offline/approval-marker").exists(),"an unapproved probe write took effect");
        Ok(json!({"sandbox":sandbox,"approved_then_offline":approved,"pending_at_disconnect":pending,"first_requested_offline":offline}))
    })
}
