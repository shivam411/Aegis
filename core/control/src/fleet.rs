//! Keys that let this server (a hub) act on the servers it manages. They are
//! kept encrypted in the secrets store, never in the registry table.

use crate::{ControlError, ControlPlane, ControlResult};
use serde_json::json;

const NAME: &str = "HUB_KEY";

fn scope(server_id: &str) -> String {
    format!("fleet:{server_id}")
}

impl ControlPlane {
    pub async fn set_server_key(&self, server_id: &str, key: &str) -> ControlResult<()> {
        aegis_secrets::validate_value(key).map_err(ControlError::InvalidArgument)?;
        self.inner.secrets.set(&scope(server_id), NAME, key).await?;
        Ok(())
    }

    pub fn server_key(&self, server_id: &str) -> Option<String> {
        self.inner.secrets.env(&scope(server_id)).remove(NAME)
    }

    pub async fn remove_server_key(&self, server_id: &str) -> ControlResult<()> {
        self.inner.secrets.remove(&scope(server_id), NAME).await?;
        Ok(())
    }

    /// Records a fleet change (the key is never part of the event).
    pub async fn record_fleet(&self, event_type: &str, name: &str, url: &str) -> ControlResult<()> {
        self.record(event_type, json!({"server": name, "url": url}))
            .await?;
        Ok(())
    }
}
