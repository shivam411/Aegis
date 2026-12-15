//! "Delete server" over HTTP: what it would remove (for the warning), and
//! the deletion itself. Only the owner, signed in, can use either; API
//! tokens never can.

use crate::assistant::require_owner;
use crate::auth::Principal;
use crate::dto::ErrorBody;
use crate::{ApiError, ApiJson, ApiResult, AppState};
use axum::extract::State;
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// What the owner must type before the server is deleted.
const PHRASE: &str = "delete server";

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ServerSummaryDto {
    /// Every app's name; all of them are deleted.
    pub apps: Vec<String>,
    /// How many of them are running now.
    pub running: usize,
    pub groups: usize,
    /// Domains that stop being served.
    pub domains: usize,
    pub jobs: usize,
    pub secrets: usize,
    /// The text `confirm` must equal.
    pub confirm_phrase: String,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteServerRequest {
    /// Must be `delete server`.
    pub confirm: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct DeletedServerDto {
    pub apps: usize,
    pub groups: usize,
}

#[utoipa::path(get, path = "/api/v1/system/server", tag = "system",
    responses((status = 200, body = ServerSummaryDto),
              (status = 403, description = "Not the owner", body = ErrorBody)))]
pub(crate) async fn server_summary(
    State(st): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> ApiResult<Json<ServerSummaryDto>> {
    require_owner(&st, &principal).await?;
    let s = st.control.server_summary().await?;
    Ok(Json(ServerSummaryDto {
        apps: s.apps,
        running: s.running,
        groups: s.groups,
        domains: s.domains,
        jobs: s.jobs,
        secrets: s.secrets,
        confirm_phrase: PHRASE.into(),
    }))
}

#[utoipa::path(post, path = "/api/v1/system/server/delete", tag = "system",
    request_body = DeleteServerRequest,
    responses((status = 200, description = "Every app and group is gone", body = DeletedServerDto),
              (status = 400, description = "The confirmation text is wrong", body = ErrorBody),
              (status = 403, description = "Not the owner", body = ErrorBody),
              (status = 409, description = "A deployment is running, or an app could not be deleted", body = ErrorBody)))]
pub(crate) async fn delete_server(
    State(st): State<AppState>,
    Extension(principal): Extension<Principal>,
    ApiJson(req): ApiJson<DeleteServerRequest>,
) -> ApiResult<Json<DeletedServerDto>> {
    require_owner(&st, &principal).await?;
    if req.confirm.trim() != PHRASE {
        return Err(ApiError::bad_request(format!(
            "Type \"{PHRASE}\" to confirm"
        )));
    }
    let done = st.control.delete_server().await?;
    Ok(Json(DeletedServerDto {
        apps: done.apps,
        groups: done.groups,
    }))
}
