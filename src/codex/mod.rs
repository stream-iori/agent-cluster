mod models;
mod recovery;

pub(crate) use models::ModelCatalog;
mod rpc;
mod turn;

pub(crate) use self::rpc::PendingRequest;

pub(crate) use self::turn::{FileChange, FileChangeKind, TurnEvent, TurnMessage, TurnSnapshot};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use self::rpc::RpcConnection;

pub struct Codex {
    rpc: RpcConnection,
    pub codex_home: Option<PathBuf>,
    pub user_agent: Option<String>,
    pub platform_os: Option<String>,
}

pub struct Thread {
    pub id: String,
    pub policy_confirmed: bool,
    pub(crate) model: Option<String>,
    pub(crate) reasoning_effort: Option<String>,
    pub(crate) service_tier: Option<String>,
}

pub struct StartedTurn {
    pub id: String,
    buffered: Vec<Value>,
}

pub(crate) struct ThreadOptions<'a> {
    pub writer: bool,
    pub interactive: bool,
    pub model: Option<&'a str>,
    pub reasoning_effort: Option<&'a str>,
    pub service_tier: Option<&'a str>,
    pub roles: Option<Value>,
}

pub(crate) struct TurnOptions {
    pub writer: bool,
    pub interactive: bool,
    pub output_schema: Option<Value>,
    pub reasoning_effort: Option<String>,
}

pub struct CompletedTurn {
    pub status: String,
    pub output: Option<String>,
    pub error: Option<String>,
    pub writer_quiet: bool,
}

impl Codex {
    pub async fn connect(path: &Path, interactive: bool) -> Result<Self> {
        let mut rpc = RpcConnection::open(path).await?;
        let mut initialize = json!({"clientInfo": {"name": "agent_cluster", "title": "Agent Cluster", "version": env!("CARGO_PKG_VERSION")}});
        if interactive {
            initialize["capabilities"] = json!({"experimentalApi":true});
        }
        let request = rpc.request("initialize", initialize).await?;
        let (identity, _) = rpc
            .response(request, |_| false)
            .await
            .context("initialize App Server")?;
        rpc.send(json!({"method": "initialized", "params": {}}))
            .await?;
        Ok(Self {
            rpc,
            user_agent: identity["userAgent"].as_str().map(str::to_owned),
            platform_os: identity["platformOs"].as_str().map(str::to_owned),
            codex_home: identity
                .get("codexHome")
                .and_then(Value::as_str)
                .filter(|home| !home.is_empty())
                .map(PathBuf::from),
        })
    }

    pub async fn create_thread(
        &mut self,
        cwd: &Path,
        options: ThreadOptions<'_>,
    ) -> Result<Thread> {
        let ThreadOptions {
            writer,
            interactive,
            model,
            reasoning_effort,
            service_tier,
            roles,
        } = options;
        let mut params = json!({"cwd": cwd, "sandbox": if writer {"workspace-write"} else {"read-only"}, "approvalPolicy": approval_policy(writer, interactive)});
        if writer {
            params["config"]["sandbox_workspace_write"] = json!({"exclude_tmpdir_env_var":true,"exclude_slash_tmp":true,"network_access":false});
        }
        if let Some(model) = model {
            params["model"] = json!(model);
        }
        if let Some(tier) = service_tier {
            params["serviceTier"] = json!(tier);
        }
        if let Some(effort) = reasoning_effort {
            params["config"]["model_reasoning_effort"] = json!(effort);
        }
        if let Some(roles) = roles {
            params["config"]["agents"] = roles;
        }
        let request = self.rpc.request("thread/start", params).await?;
        let (result, _) = self
            .rpc
            .response(request, |_| false)
            .await
            .context("create Codex thread")?;
        Ok(Thread {
            id: required_id(&result, "/thread/id")?,
            model: result["model"].as_str().map(str::to_owned),
            reasoning_effort: result["reasoningEffort"].as_str().map(str::to_owned),
            service_tier: result["serviceTier"].as_str().map(str::to_owned),
            policy_confirmed: confirms_policy(&result, cwd, writer, interactive)
                && result
                    .pointer("/thread/status/type")
                    .and_then(Value::as_str)
                    != Some("active"),
        })
    }

    pub async fn start_turn(
        &mut self,
        thread: &Thread,
        cwd: &Path,
        prompt: &str,
        message_id: &str,
        options: TurnOptions,
    ) -> Result<StartedTurn> {
        let TurnOptions {
            writer,
            interactive,
            output_schema,
            reasoning_effort,
        } = options;
        let thread_id = &thread.id;
        if interactive {
            self.rpc.interactive(thread_id);
        }
        let sandbox = if writer {
            json!({"type":"workspaceWrite","writableRoots":[cwd],"excludeSlashTmp":true,"excludeTmpdirEnvVar":true,"networkAccess":false})
        } else {
            json!({"type":"readOnly","networkAccess":false})
        };
        let mut params = json!({"threadId":thread_id,"cwd":cwd,"input":[{"type":"text","text":prompt}],
            "approvalPolicy":approval_policy(writer,interactive),"sandboxPolicy":sandbox,"clientUserMessageId":message_id});
        if let Some(schema) = output_schema {
            params["outputSchema"] = schema;
        }
        if let Some(effort) = &reasoning_effort {
            params["effort"] = json!(effort);
        }
        if !writer && interactive {
            params["collaborationMode"] = json!({"mode":"plan","settings":{"model":thread.model.as_deref().context("thread did not report a model")?}});
        }
        if !writer
            && interactive
            && let Some(effort) = reasoning_effort
        {
            params["collaborationMode"]["settings"]["reasoning_effort"] = json!(effort);
        }
        let request = self.rpc.request("turn/start", params).await?;
        let (result, buffered) = self
            .rpc
            .response(request, |message| {
                rpc::turn_notification(message, thread_id)
            })
            .await
            .context("start Codex turn")?;
        Ok(StartedTurn {
            id: required_id(&result, "/turn/id")?,
            buffered,
        })
    }
}

fn required_id(value: &Value, pointer: &str) -> Result<String> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .with_context(|| format!("missing App Server identity {pointer}"))
}

fn approval_policy(writer: bool, interactive: bool) -> &'static str {
    if writer && interactive {
        "on-request"
    } else {
        "never"
    }
}

fn confirms_policy(result: &Value, cwd: &Path, writer: bool, interactive: bool) -> bool {
    let sandbox = &result["sandbox"];
    result["approvalPolicy"] == approval_policy(writer, interactive)
        && sandbox["networkAccess"] == false
        && if writer {
            result["cwd"].as_str().map(Path::new) == Some(cwd)
                && sandbox["type"] == "workspaceWrite"
                && sandbox["excludeSlashTmp"] == true
                && sandbox["excludeTmpdirEnvVar"] == true
                && sandbox["writableRoots"].as_array().is_some_and(|roots| {
                    roots
                        .iter()
                        .all(|root| root.as_str().map(Path::new) == Some(cwd))
                })
        } else {
            sandbox["type"] == "readOnly"
        }
}
