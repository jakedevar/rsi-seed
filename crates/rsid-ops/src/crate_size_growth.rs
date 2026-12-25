//! #4224: the rsid* family total is a metric, not a gate (#4221 ruling 3). A
//! daily sweep asks the installed crate-size guard (`crate-size --growth`,
//! which reads `git log` of the published pin on `origin/rolling`) whether the
//! family grew by more than its limit inside the window, and files one kaizen
//! Issue per project through `Store::file_crate_size_growth_issue`. A project
//! without the pin (any non-rsid project) prints nothing and is skipped.

use std::sync::Arc;
use std::time::Duration;

use crate::repo_guard_call::{GuardRun, installed_tool, run_guard};
use rsid_store::store::Store;
use rsid_store_dag::prelude::CrateSizeGrowthStore;
use uuid::Uuid;

const SWEEP_INTERVAL: Duration = Duration::from_secs(6 * 3600);
const GUARD_TIMEOUT: Duration = Duration::from_secs(60);

/// Issue text for a guard answer that reports a breach; `None` for anything else.
fn breach_body(stdout: &[u8]) -> Option<String> {
    let growth: serde_json::Value = serde_json::from_slice(stdout).ok()?;
    if growth["breach"] != true {
        return None;
    }
    Some(format!(
        "The rsid* family grew from {} to {} code lines (delta {:+}) since publication {} \
         (window 7 days, limit 10000). Per the #4221 ruling this is a reported metric, not a \
         gate: decide whether to extract a crate or accept the growth.\n\n\
         Source: `seed-repo-guard crate-size --growth origin/rolling` (git history of \
         tools/crate-size-baseline.json). Filed once per project by the daemon; closing it \
         is the answer.",
        growth["from"],
        growth["to"],
        growth["delta"].as_i64().unwrap_or_default(),
        growth["since"]
    ))
}

/// File the Issue when `stdout` reports a breach. Returns the display number
/// when this call created it.
fn file_if_breached(store: &Store, project_id: Uuid, stdout: &[u8]) -> Option<i64> {
    let body = breach_body(stdout)?;
    match store.file_crate_size_growth_issue(project_id, &body) {
        Ok((number, true)) => Some(number),
        Ok(_) => None,
        Err(error) => {
            tracing::warn!(%project_id, %error, "crate-size growth Issue deferred");
            None
        }
    }
}

async fn sweep(store: &Arc<rsid_core::store_lock::Mutex<Store>>) {
    let Some(exe) = installed_tool() else {
        return;
    };
    let projects = match store.lock().await.load_projects() {
        Ok(projects) => projects,
        Err(error) => {
            tracing::warn!(%error, "crate-size growth sweep cannot list projects");
            return;
        }
    };
    for project in projects {
        let Some(path) = project.path else {
            continue;
        };
        let (exe, env) = (
            exe.clone(),
            ["PATH", "HOME"].map(|k| {
                (
                    k.into(),
                    rsi_common::identity::env_var_os(k).unwrap_or_default(),
                )
            }),
        );
        let run = tokio::task::spawn_blocking(move || {
            run_guard(
                &exe,
                "crate-size",
                &["--growth", "origin/rolling"],
                &path,
                env,
                GUARD_TIMEOUT,
            )
        })
        .await;
        // A non-git directory or an older guard exits nonzero: quiet by design.
        let Ok(GuardRun::Exited {
            code: 0, stdout, ..
        }) = run
        else {
            continue;
        };
        let store = store.lock().await;
        if let Some(number) = file_if_breached(&store, project.id, &stdout) {
            tracing::warn!(project_id = %project.id, issue = number, "rsid* family grew past the crate-size window limit; Issue filed");
        }
    }
}

/// Sweep every [`SWEEP_INTERVAL`] (the first pass at boot).
pub async fn run_crate_size_growth_loop(store: Arc<rsid_core::store_lock::Mutex<Store>>) {
    let mut tick = tokio::time::interval(SWEEP_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        sweep(&store).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use rsi_common::types::Project;

    #[test]
    fn only_a_breach_files_one_issue_and_a_second_sweep_does_not_4224() {
        let store = Store::open_in_memory().unwrap();
        let now = Utc::now();
        let project = Project {
            id: Uuid::new_v4(),
            name: format!("crate-size-{}", Uuid::new_v4()),
            path: None,
            description: None,
            color: Project::DEFAULT_COLOR.to_string(),
            context_files: None,
            created_at: now,
            updated_at: now,
        };
        store.insert_project(&project).unwrap();
        let quiet = br#"{"from":1,"to":2,"delta":1,"since":"abc","breach":false}"#;
        assert_eq!(file_if_breached(&store, project.id, quiet), None);
        assert_eq!(file_if_breached(&store, project.id, b""), None);
        let breach = br#"{"from":1,"to":20000,"delta":19999,"since":"abc","breach":true}"#;
        let number = file_if_breached(&store, project.id, breach).expect("filed");
        assert!(number > 0);
        assert_eq!(file_if_breached(&store, project.id, breach), None);
    }
}
