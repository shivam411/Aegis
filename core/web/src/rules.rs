//! Per-user sign-in rules (IP allow list, number of addresses at once) and the
//! "signed-in devices" list.

use crate::auth::{audit, client_ip, cookie_value, Principal, SESSION_COOKIE};
use crate::dto::ErrorBody;
use crate::{ApiError, ApiJson, ApiResult, AppState};
use aegis_auth::AuthStore;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::net::SocketAddr;
use utoipa::ToSchema;

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RulesDto {
    /// IP addresses or CIDR ranges (such as `203.0.113.7` or `10.0.0.0/8`) the user may
    /// sign in from. Empty: from anywhere.
    pub allowed_ips: Vec<String>,
    /// At most this many different IP addresses signed in at once; a newer sign-in ends
    /// the sessions of the addresses used longest ago. Null: no limit.
    pub max_ips: Option<u32>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DeviceDto {
    pub id: String,
    pub ip: String,
    pub user_agent: String,
    pub created_at: i64,
    pub last_seen: i64,
    /// The session making this request.
    pub current: bool,
}

#[utoipa::path(get, path = "/api/v1/users/{user}/access", tag = "users",
    params(("user" = String, Path, description = "User name")),
    responses((status = 200, body = RulesDto), (status = 404, body = ErrorBody)))]
pub(crate) async fn get_rules(
    State(st): State<AppState>,
    Path(user): Path<String>,
) -> ApiResult<Json<RulesDto>> {
    if !st
        .auth
        .user_exists(&user)
        .await
        .map_err(ApiError::internal)?
    {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("No user '{user}'"),
        ));
    }
    let rules = st
        .auth
        .user_rules(&user)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(RulesDto {
        allowed_ips: rules.allowed_ips,
        max_ips: rules.max_ips,
    }))
}

#[utoipa::path(put, path = "/api/v1/users/{user}/access", tag = "users",
    params(("user" = String, Path, description = "User name")),
    request_body = RulesDto,
    responses((status = 200, body = RulesDto), (status = 400, body = ErrorBody)))]
pub(crate) async fn set_rules(
    State(st): State<AppState>,
    Extension(principal): Extension<Principal>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(user): Path<String>,
    ApiJson(req): ApiJson<RulesDto>,
) -> ApiResult<Json<RulesDto>> {
    // An admin must not lock themselves out with a list that leaves out the address they are using.
    if let Principal::User { username, .. } = &principal {
        if *username == user && !req.allowed_ips.is_empty() {
            let ip = client_ip(&st, peer.map(|c| c.0), &headers);
            let covered = ip.parse::<std::net::IpAddr>().is_ok_and(|addr| {
                req.allowed_ips
                    .iter()
                    .filter_map(|c| c.trim().parse::<aegis_types::net::IpCidr>().ok())
                    .any(|c| c.contains(addr))
            });
            if !covered {
                return Err(ApiError::bad_request(format!(
                    "That list leaves out {ip}, the address you are using now; you would be locked out. Add it first."
                )));
            }
        }
    }
    match st
        .auth
        .set_user_rules(&user, &req.allowed_ips, req.max_ips)
        .await
        .map_err(ApiError::internal)?
    {
        Ok(()) => {}
        Err(message) => return Err(ApiError::bad_request(message)),
    }
    audit(
        &st,
        principal.actor(),
        "UserAccessRulesChanged",
        json!({"username": user, "allowed_ips": req.allowed_ips, "max_ips": req.max_ips}),
    )
    .await;
    get_rules(State(st), Path(user)).await
}

fn me(principal: &Principal) -> Result<&str, ApiError> {
    match principal {
        Principal::User { username, .. } => Ok(username),
        Principal::Token { .. } => Err(ApiError::forbidden("This needs a signed-in user")),
    }
}

#[utoipa::path(get, path = "/api/v1/auth/sessions", tag = "auth",
    responses((status = 200, description = "Your open sessions", body = Vec<DeviceDto>)))]
pub(crate) async fn my_sessions(
    State(st): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Json<Vec<DeviceDto>>> {
    let user = me(&principal)?;
    let current = cookie_value(&headers, SESSION_COOKIE).map(|c| AuthStore::session_id(&c));
    let list = st
        .auth
        .list_sessions(user)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(
        list.into_iter()
            .map(|s| DeviceDto {
                current: current.as_deref() == Some(s.id.as_str()),
                id: s.id,
                ip: s.ip,
                user_agent: s.user_agent,
                created_at: s.created_at,
                last_seen: s.last_seen,
            })
            .collect(),
    ))
}

#[utoipa::path(delete, path = "/api/v1/auth/sessions/{id}", tag = "auth",
    params(("id" = String, Path, description = "A session id from the list")),
    responses((status = 204, description = "Signed out"), (status = 404, body = ErrorBody)))]
pub(crate) async fn end_session(
    State(st): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = me(&principal)?;
    if st
        .auth
        .revoke_session(user, &id)
        .await
        .map_err(ApiError::internal)?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            "No such session",
        ))
    }
}

#[utoipa::path(delete, path = "/api/v1/auth/sessions/others", tag = "auth",
    responses((status = 200, description = "How many other sessions were ended")))]
pub(crate) async fn end_other_sessions(
    State(st): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Json<serde_json::Value>> {
    let user = me(&principal)?;
    let keep = cookie_value(&headers, SESSION_COOKIE);
    let ended = st
        .auth
        .revoke_sessions(user, keep.as_deref())
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(json!({ "ended": ended })))
}
