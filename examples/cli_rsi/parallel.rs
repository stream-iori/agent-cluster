use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{ADD_FORMAT, Demo, extension_version, run_json, write_json};

#[derive(Deserialize, Serialize)]
struct Run {
    version: u32,
    project: String,
    repo: PathBuf,
    base_commit: String,
    steps: Vec<Step>,
}

#[derive(Deserialize, Serialize)]
struct Step {
    worker: String,
    spec: Value,
    task_id: Option<String>,
    previous: Vec<String>,
}

pub(super) fn run(
    demo: &Demo,
    run_id: &str,
    workers: &[String],
    retry: Option<&str>,
) -> Result<()> {
    ensure!(
        workers.len() == 3
            && workers[0] != workers[1]
            && workers[0] != workers[2]
            && workers[1] != workers[2],
        "choose three distinct Workers"
    );
    let file = demo.directory.join("parallel.json");
    let mut run: Run = match fs::read(&file) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let repo = demo.repo_path();
            let base_commit = demo.base_commit()?;
            let goals = [
                ADD_FORMAT,
                "Return both original files exactly as supplied. Make no changes.",
                "First use request_user_input, wait, and ask me to choose JSON or Plain Text. Then add the choice as a help example.",
            ];
            let steps = workers.iter().zip(goals).enumerate().map(|(index,(worker,goal))| Step {
                worker: worker.clone(), task_id: None, previous: Vec::new(),
                spec: json!({"repo":repo,"base_commit":base_commit,"goal":goal,
                    "interactive": index==2,"idempotency_key":format!("cli-rsi/{run_id}/parallel/{index}/0")}),
            }).collect();
            let run = Run {
                version: extension_version(),
                project: demo.project.clone(),
                repo,
                base_commit,
                steps,
            };
            write_json(&demo.directory, "parallel.json", &run)?;
            run
        }
        Err(error) => return Err(error.into()),
    };
    ensure!(
        run.version == extension_version()
            && run.project == demo.project
            && run.repo == demo.repo_path()
            && run.steps.iter().map(|step| &step.worker).eq(workers),
        "parallel checkpoint does not match this invocation"
    );
    if let Some(id) = retry {
        let (index, step) = run
            .steps
            .iter_mut()
            .enumerate()
            .find(|(_, step)| {
                step.task_id.as_deref() == Some(id)
                    || step.previous.iter().any(|previous| previous == id)
            })
            .context("task does not belong to this parallel run")?;
        if step.task_id.as_deref() == Some(id) {
            ensure!(
                demo.status(id)?.status == "failed",
                "only a failed task can be retried"
            );
            step.previous.push(id.to_owned());
            step.spec["idempotency_key"] = json!(format!(
                "cli-rsi/{run_id}/parallel/{index}/{}",
                step.previous.len()
            ));
            step.spec["goal"] = json!(ADD_FORMAT);
            step.task_id = None;
            write_json(&demo.directory, "parallel.json", &run)?;
        }
    }

    let mut summary = Vec::new();
    for index in 0..run.steps.len() {
        let step = &mut run.steps[index];
        let task = if let Some(id) = &step.task_id {
            demo.status(id)?
        } else {
            let name = format!("parallel-{index}.json");
            write_json(&demo.directory, &name, &step.spec)?;
            let task = demo.submit_path(&demo.directory.join(name), &step.worker)?;
            step.task_id = Some(task.task_id.clone());
            write_json(&demo.directory, "parallel.json", &run)?;
            task
        };
        let artifacts: Vec<Value> =
            run_json(demo.command().args(["task", "artifacts", &task.task_id]))?;
        summary
            .push(json!({"task":task,"artifacts":artifacts,"previous":run.steps[index].previous}));
    }
    println!(
        "{}",
        json!({"run_id":run_id,"extension_version":run.version,"base_commit":run.base_commit,"steps":summary})
    );
    Ok(())
}
