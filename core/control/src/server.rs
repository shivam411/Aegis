//! "Delete server": removes every app and group from this Aegis server so it
//! starts over empty. Accounts, API tokens, server settings, the audit log
//! and backups are kept, so you can still sign in and restore a backup.

use crate::{ControlError, ControlPlane, ControlResult};
use serde::Serialize;
use serde_json::json;

/// What deleting the server would remove, for the warning shown first.
#[derive(Debug, Clone, Serialize)]
pub struct ServerSummary {
    /// Every app's name.
    pub apps: Vec<String>,
    /// How many of them are running now.
    pub running: usize,
    pub groups: usize,
    /// Domains that stop being served.
    pub domains: usize,
    pub jobs: usize,
    pub secrets: usize,
}

/// What was removed.
#[derive(Debug, Clone, Serialize)]
pub struct DeletedServer {
    pub apps: usize,
    pub groups: usize,
}

impl ControlPlane {
    pub async fn server_summary(&self) -> ControlResult<ServerSummary> {
        let mut summary = ServerSummary {
            apps: Vec::new(),
            running: 0,
            groups: self.list_groups().len(),
            domains: 0,
            jobs: 0,
            secrets: 0,
        };
        for view in self.list_projects() {
            let project = &view.project;
            summary.apps.push(project.name.clone());
            summary.domains += project.domains.len();
            summary.secrets += self.list_secrets(&project.id).len();
            summary.jobs += self
                .list_jobs(project.id)
                .await
                .map_or(0, |jobs| jobs.len());
            if view
                .process
                .as_ref()
                .is_some_and(|p| matches!(p.status.as_str(), "Running" | "Backoff"))
            {
                summary.running += 1;
            }
        }
        summary.apps.sort();
        Ok(summary)
    }

    /// Deletes every group, then every app (its processes, domains, secrets,
    /// jobs, releases and logs). Refused while any deployment is queued or
    /// running, so nothing is deleted halfway through a release.
    pub async fn delete_server(&self) -> ControlResult<DeletedServer> {
        if let Some(d) = self
            .list_deployments(None)
            .into_iter()
            .find(|d| matches!(d.status.as_str(), "Queued" | "InProgress"))
        {
            return Err(ControlError::FailedPrecondition(format!(
                "A deployment is {} ({}); wait until it has finished before deleting the server",
                if d.status == "Queued" {
                    "queued"
                } else {
                    "running"
                },
                d.id
            )));
        }
        let groups = self.list_groups();
        for group in &groups {
            self.delete_group(&group.id).await?;
        }
        let mut deleted = 0;
        let mut failed = Vec::new();
        for view in self.list_projects() {
            let name = view.project.name.clone();
            match self.delete_project(view.project.id, false).await {
                Ok(_) => deleted += 1,
                Err(e) => failed.push(format!("{name}: {e}")),
            }
        }
        self.record(
            "ServerDeleted",
            json!({"apps": deleted, "groups": groups.len()}),
        )
        .await?;
        if !failed.is_empty() {
            return Err(ControlError::FailedPrecondition(format!(
                "Deleted {deleted} app{}; {} could not be deleted: {}",
                if deleted == 1 { "" } else { "s" },
                failed.len(),
                failed.join("; ")
            )));
        }
        Ok(DeletedServer {
            apps: deleted,
            groups: groups.len(),
        })
    }
}
