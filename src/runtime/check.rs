use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use crate::{codex::Codex, config::Config, store::Store};

pub(crate) async fn run(state: &Path, path: &Path, project: &str) -> Value {
    let mut checks = Vec::new();
    let config = match Config::load(path) {
        Ok(config) => {
            checks.push(ok("configuration", json!(path)));
            config
        }
        Err(error) => return report(project, vec![failed("configuration", error)]),
    };
    let selected = config.projects.get(project);
    checks.push(if let Some(project)=selected {
        ok("project",json!({"repositories":project.repositories,"workers":project.workers.iter().map(|(name,policy)|
            json!({"id":name,"writer":policy.writer,"writer_paths":policy.writer_paths})).collect::<Vec<_>>() }))
    }else{failed("project",anyhow::anyhow!("unknown project"))});
    let parent = match state_location(state) {
        Ok(location) => {
            checks.push(ok("state_directory", json!(location)));
            Some(location)
        }
        Err(error) => {
            checks.push(failed("state_directory", error));
            None
        }
    };
    let backend = tokio::time::timeout(Duration::from_secs(5), async {
        let socket = super::private_socket(&config.app_server.socket_path)?;
        let client = Codex::connect(&socket, false).await?;
        let home = client
            .codex_home
            .as_deref()
            .context("App Server did not report its history home")?;
        if state.join("runtime.db").is_file() {
            let store = Store::open_read_only(state)?;
            ensure!(!store.is_quarantined(), "restored state is quarantined");
            if let Some(expected) = store.backend_home(&config.app_server.history_namespace)? {
                ensure!(
                    expected == home,
                    "App Server history home differs from the recorded namespace"
                );
            }
        }
        Ok::<_, anyhow::Error>(client)
    })
    .await;
    let history = match backend {
        Ok(Ok(client)) => {
            checks.push(ok(
                "app_server",
                json!({"user_agent":client.user_agent,"platform_os":client.platform_os,
                "namespace":config.app_server.history_namespace,"history_home":client.codex_home}),
            ));
            client.codex_home
        }
        Ok(Err(error)) => {
            checks.push(failed("app_server", error));
            None
        }
        Err(error) => {
            checks.push(failed("app_server", error.into()));
            None
        }
    };
    if let Some(parent) = parent {
        let result = (|| {
            let minimum = config.runtime.min_settlement_free_bytes;
            let state_bytes = super::capacity::available_bytes(&parent)?;
            let history_bytes = history
                .as_deref()
                .map(super::capacity::available_bytes)
                .transpose()?;
            ensure!(
                state_bytes >= minimum && history_bytes.is_none_or(|size| size >= minimum),
                "space is below reserve of {minimum} bytes"
            );
            Ok::<_, anyhow::Error>(
                json!({"state_available_bytes":state_bytes,"history_available_bytes":history_bytes,"minimum_bytes":minimum}),
            )
        })();
        checks.push(match result {
            Ok(value) => ok("capacity", value),
            Err(error) => failed("capacity", error),
        });
    }
    report(project, checks)
}

fn state_location(state: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(state)?;
    let location = match absolute.symlink_metadata() {
        Ok(meta) => {
            ensure!(
                meta.is_dir() && meta.permissions().mode() & 0o077 == 0,
                "state directory must be a private directory (0700)"
            );
            absolute
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => absolute
            .ancestors()
            .skip(1)
            .find(|path| path.is_dir())
            .context("state directory has no existing parent")?
            .to_owned(),
        Err(error) => return Err(error.into()),
    };
    let canonical = location.canonicalize()?;
    let raw = std::ffi::CString::new(canonical.as_os_str().as_bytes())?;
    // access only queries whether this user can enter and write to the existing directory.
    if unsafe { libc::access(raw.as_ptr(), libc::W_OK | libc::X_OK) } != 0 {
        return Err(std::io::Error::last_os_error()).context("state directory is not writable");
    }
    Ok(canonical)
}

fn ok(code: &str, data: Value) -> Value {
    json!({"code":code,"status":"passed","data":data})
}
fn failed(code: &str, error: anyhow::Error) -> Value {
    json!({"code":code,"status":"failed","reason":format!("{error:#}")})
}
fn report(project: &str, checks: Vec<Value>) -> Value {
    json!({"version":1,"runtime_version":env!("CARGO_PKG_VERSION"),"project_id":project,
        "ok":checks.iter().all(|check|check["status"]=="passed"),"checks":checks})
}
