use std::ffi::CString;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::{config::Config, store::Store};

pub(super) fn available_bytes(path: &Path) -> Result<u64> {
    let raw = CString::new(path.as_os_str().as_bytes())?;
    let mut info = MaybeUninit::<libc::statvfs>::uninit();
    // statvfs writes the entire result on success and does not retain either pointer.
    if unsafe { libc::statvfs(raw.as_ptr(), info.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("sample free space for {}", path.display()));
    }
    // The successful call above initialized the structure.
    let info = unsafe { info.assume_init() };
    Ok(
        u64::try_from(u128::from(info.f_bavail).saturating_mul(u128::from(info.f_frsize)))
            .unwrap_or(u64::MAX),
    )
}

fn managed_space(store: &Store) -> Result<[u64; 3]> {
    let state = available_bytes(store.root())?;
    let sample = |name| {
        let path = store.root().join(name);
        match path.symlink_metadata() {
            Ok(_) => available_bytes(&path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(state),
            Err(error) => Err(error.into()),
        }
    };
    Ok([state, sample("worktrees")?, sample("artifacts")?])
}

pub(super) fn check(store: &Store, history: Option<&Path>, minimum: u64) -> Result<bool> {
    Ok(managed_space(store)?
        .into_iter()
        .all(|free| free >= minimum)
        && history
            .map(available_bytes)
            .transpose()?
            .is_none_or(|free| free >= minimum))
}

pub(crate) fn status(store: &Store, config: &Config) -> Result<Value> {
    let history = store.backend_home(&config.app_server.history_namespace)?;
    let [state, worktrees, artifacts] = managed_space(store)?;
    let history_sample = history.as_deref().map(available_bytes).transpose();
    let history_free = history_sample.as_ref().ok().and_then(|value| *value);
    let sampling_error = history_sample
        .as_ref()
        .err()
        .map(|error| format!("{error:#}"));
    let minimum = config.runtime.min_settlement_free_bytes();
    let pressure = [state, worktrees, artifacts]
        .into_iter()
        .any(|free| free < minimum)
        || history_free.is_some_and(|free| free < minimum);
    Ok(
        json!({"tasks":store.capacity_counts()?,"max_active_executions":config.runtime.max_active_executions,
        "state_available_bytes":state,"worktrees_available_bytes":worktrees,"artifacts_available_bytes":artifacts,
        "history_available_bytes":history_free,"history_sampling_error":sampling_error,
        "min_settlement_free_bytes":minimum,"disk_pressure":pressure,
        "restore_quarantine":store.is_quarantined()}),
    )
}
