//! Managing several servers from one dashboard.
//!
//! Every server runs a full Aegis. One of them is the hub: it keeps the
//! registry of the others, and the dashboard on it can switch between them.
//! The hub reaches a server with a *hub key* (an API token of scope `hub`
//! created on that server by its owner). A request for another server goes
//! to `/api/v1/servers/{server}/...`; the hub checks the signed-in user's
//! role, then forwards the request, naming the user and their role, and the
//! server records who did it.

use crate::assistant::require_owner;
use crate::auth::{required_role, Principal, HUB_CSRF};
use crate::dto::ErrorBody;
use crate::fleet_client::{self, FleetError, Node};
use crate::{ApiError, ApiJson, ApiResult, AppState};
use aegis_auth::{Role, ServerGrant, ServerRecord};
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::Duration;
use utoipa::ToSchema;

/// The id the dashboard uses for the server it is served from.
pub const LOCAL: &str = "local";

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct NodeInfoDto {
    /// This server's name.
    pub name: String,
    pub version: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ServerDto {
    /// `local` for the server you are on.
    pub id: String,
    pub name: String,
    pub url: Option<String>,
    /// Pinned certificate fingerprint, if any.
    pub pin: Option<String>,
    pub local: bool,
    /// online, offline or error.
    pub status: String,
    pub version: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AddServerRequest {
    pub name: String,
    /// Where the server's Aegis answers, e.g. `https://vps2.example.com`.
    pub url: String,
    /// A hub key: an API token with scope `hub`, created on that server.
    pub key: String,
    /// SHA-256 fingerprint of its certificate, for a self-signed https server.
    pub pin: Option<String>,
}

fn local_name() -> String {
    std::env::var("AEGIS_SERVER_NAME")
        .ok()
        .filter(|n| !n.trim().is_empty())
        .or_else(|| {
            std::env::var("HOSTNAME")
                .ok()
                .filter(|n| !n.trim().is_empty())
        })
        .or_else(|| {
            std::env::var("COMPUTERNAME")
                .ok()
                .filter(|n| !n.trim().is_empty())
        })
        .unwrap_or_else(|| "this server".into())
}

#[utoipa::path(get, path = "/api/v1/system/fleet", tag = "servers",
    responses((status = 200, description = "Used by a hub to check this server", body = NodeInfoDto)))]
pub(crate) async fn node_info(State(st): State<AppState>) -> Json<NodeInfoDto> {
    Json(NodeInfoDto {
        name: local_name(),
        version: st.version.clone(),
    })
}

fn request_for(
    method: &str,
    path_and_query: &str,
    key: &str,
    actor: &str,
    role: Role,
    apps: Option<&[String]>,
    body: Body,
) -> Result<Request<Body>, ApiError> {
    Request::builder()
        .header(
            "x-aegis-apps",
            apps.map_or_else(|| "*".to_string(), |ids| ids.join(",")),
        )
        .method(method)
        .uri(path_and_query)
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .header("x-aegis-actor", actor)
        .header("x-aegis-role", role.as_str())
        .header("x-csrf-token", HUB_CSRF)
        .body(body)
        .map_err(ApiError::internal)
}

fn fleet_error(e: FleetError) -> ApiError {
    ApiError::new(StatusCode::BAD_GATEWAY, "server_unreachable", e.to_string())
}

/// What a server answers to `GET /system/fleet`, or why it doesn't.
async fn probe(
    rec_url: &str,
    pin: Option<&str>,
    key: &str,
    actor: &str,
) -> Result<NodeInfoDto, ApiError> {
    let node = Node::parse(rec_url, pin).map_err(fleet_error)?;
    let req = request_for(
        "GET",
        "/api/v1/system/fleet",
        key,
        actor,
        Role::Admin,
        None,
        Body::empty(),
    )?;
    let res = fleet_client::send(&node, req).await.map_err(fleet_error)?;
    let status = res.status();
    let bytes = http_body_util::BodyExt::collect(res.into_body())
        .await
        .map_err(|e| fleet_error(FleetError::Unreachable(e.to_string())))?
        .to_bytes();
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "server_refused",
            "The server refused the key. Create an API token with scope \"hub\" on that server and paste it here",
        ));
    }
    if !status.is_success() {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "server_error",
            format!("The server answered {status}; is it running Aegis 1.0 or newer?"),
        ));
    }
    serde_json::from_slice(&bytes).map_err(|_| {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "server_error",
            "That address doesn't look like an Aegis server",
        )
    })
}

fn actor_name(principal: &Principal) -> String {
    match principal {
        Principal::User { username, .. } => username.clone(),
        Principal::Token { name, .. } => format!("token:{name}"),
    }
}

#[utoipa::path(get, path = "/api/v1/servers", tag = "servers",
    responses((status = 200, description = "This server first, then the ones it manages, with their health", body = [ServerDto])))]
pub(crate) async fn list_servers(
    State(st): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> ApiResult<Json<Vec<ServerDto>>> {
    let mut records = st.auth.list_servers().await.map_err(ApiError::internal)?;
    let is_admin = matches!(
        &principal,
        Principal::User {
            role: Role::Admin,
            ..
        }
    );
    if !is_admin {
        // Everyone else sees only the servers they were given, without addresses.
        let granted = match &principal {
            Principal::User { username, .. } => st
                .auth
                .server_grants(username)
                .await
                .map_err(ApiError::internal)?,
            Principal::Token { .. } => Vec::new(),
        };
        records.retain(|r| granted.iter().any(|g| g.server_id == r.id));
    }
    let actor = actor_name(&principal);
    let checks = records.iter().map(|rec| {
        let key = st.control.server_key(&rec.id);
        let actor = actor.clone();
        async move {
            let Some(key) = key else {
                return (
                    None,
                    Some("No key stored for this server".to_string()),
                    "error",
                );
            };
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                probe(&rec.url, rec.pin.as_deref(), &key, &actor),
            )
            .await;
            match result {
                Ok(Ok(info)) => (Some(info.version), None, "online"),
                Ok(Err(e)) if e.code() == "server_unreachable" => {
                    (None, Some(e.message().to_string()), "offline")
                }
                Ok(Err(e)) => (None, Some(e.message().to_string()), "error"),
                Err(_) => (
                    None,
                    Some("The server didn't answer in time".into()),
                    "offline",
                ),
            }
        }
    });
    let results = futures_util::future::join_all(checks).await;
    let mut out = vec![ServerDto {
        id: LOCAL.into(),
        name: local_name(),
        url: None,
        pin: None,
        local: true,
        status: "online".into(),
        version: Some(st.version.clone()),
        error: None,
    }];
    for (rec, (version, error, status)) in records.into_iter().zip(results) {
        out.push(ServerDto {
            id: rec.id,
            name: rec.name,
            url: is_admin.then_some(rec.url),
            pin: if is_admin { rec.pin } else { None },
            local: false,
            status: status.into(),
            version,
            error: if is_admin {
                error
            } else {
                error.map(|_| "Not reachable".into())
            },
        });
    }
    Ok(Json(out))
}

#[utoipa::path(post, path = "/api/v1/servers", tag = "servers",
    request_body = AddServerRequest,
    responses((status = 201, body = ServerDto),
              (status = 400, body = ErrorBody),
              (status = 502, description = "The server can't be reached or refused the key", body = ErrorBody)))]
pub(crate) async fn add_server(
    State(st): State<AppState>,
    Extension(principal): Extension<Principal>,
    ApiJson(req): ApiJson<AddServerRequest>,
) -> ApiResult<(StatusCode, Json<ServerDto>)> {
    require_owner(&st, &principal).await?;
    let key = req.key.trim();
    if key.is_empty() {
        return Err(ApiError::bad_request("Paste the hub key from that server"));
    }
    Node::parse(req.url.trim(), req.pin.as_deref())
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let info = probe(
        req.url.trim().trim_end_matches('/'),
        req.pin.as_deref(),
        key,
        &actor_name(&principal),
    )
    .await?;
    let rec = st
        .auth
        .add_server(&req.name, &req.url, req.pin.as_deref())
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    st.control.set_server_key(&rec.id, key).await?;
    st.control
        .record_fleet("ServerAdded", &rec.name, &rec.url)
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(ServerDto {
            id: rec.id,
            name: rec.name,
            url: Some(rec.url),
            pin: rec.pin,
            local: false,
            status: "online".into(),
            version: Some(info.version),
            error: None,
        }),
    ))
}

async fn find(st: &AppState, key: &str) -> ApiResult<ServerRecord> {
    st.auth
        .get_server(key)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "not_found",
                format!("No server '{key}'"),
            )
        })
}

#[utoipa::path(delete, path = "/api/v1/servers/{server}", tag = "servers",
    params(("server" = String, Path, description = "Server id or name")),
    responses((status = 204, description = "Removed from this hub; the server itself is untouched"),
              (status = 404, body = ErrorBody)))]
pub(crate) async fn remove_server(
    State(st): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
) -> ApiResult<StatusCode> {
    require_owner(&st, &principal).await?;
    let rec = find(&st, &key).await?;
    st.auth
        .remove_server(&rec.id)
        .await
        .map_err(ApiError::internal)?;
    st.control.remove_server_key(&rec.id).await?;
    st.control
        .record_fleet("ServerRemoved", &rec.name, &rec.url)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Headers worth passing on to the server.
const FORWARD: [&str; 6] = [
    "content-type",
    "accept",
    "last-event-id",
    "if-none-match",
    "range",
    "x-aegis-delivery",
];

/// Anything under `/api/v1/servers/{server}/...`: the same API, on that server.
pub(crate) async fn proxy(
    State(st): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path((server, rest)): Path<(String, String)>,
    req: Request,
) -> Response {
    match forward(st, principal, server, rest, req).await {
        Ok(res) => res,
        Err(e) => e.into_response(),
    }
}

async fn forward(
    st: AppState,
    principal: Principal,
    server: String,
    rest: String,
    req: Request,
) -> Result<Response, ApiError> {
    let Principal::User { username, role, .. } = &principal else {
        return Err(ApiError::forbidden(
            "Other servers can only be reached by a signed-in user, not an API token",
        ));
    };
    if server == LOCAL {
        return Err(ApiError::bad_request(
            "This is the local server: leave out /servers/local to use it",
        ));
    }
    if rest.starts_with("servers") || rest.contains("..") {
        return Err(ApiError::bad_request("Not a valid path on a server"));
    }
    let inner = format!("/api/v1/{rest}");
    let rec = find(&st, &server).await?;
    // Admins can do everything everywhere; everyone else only what they were granted on this server.
    let (role, apps) = if *role == Role::Admin {
        (Role::Admin, None)
    } else {
        let grant = st
            .auth
            .server_grant(username, &rec.id)
            .await
            .map_err(ApiError::internal)?
            .ok_or_else(|| {
                ApiError::forbidden("You have no access to this server; ask an admin to grant it")
            })?;
        (grant.role, grant.apps)
    };
    let needed = required_role(req.method(), &inner);
    if role < needed {
        return Err(ApiError::forbidden(format!(
            "This needs the {} role on this server; you have {}",
            needed.as_str(),
            role.as_str()
        )));
    }
    let key = st.control.server_key(&rec.id).ok_or_else(|| {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "server_refused",
            "No key stored for this server; remove it and add it again",
        )
    })?;
    let node = Node::parse(&rec.url, rec.pin.as_deref()).map_err(fleet_error)?;

    let mutating = !matches!(req.method().as_str(), "GET" | "HEAD" | "OPTIONS");
    let method = req.method().as_str().to_string();
    let path_and_query = match req.uri().query() {
        Some(q) => format!("{inner}?{q}"),
        None => inner.clone(),
    };
    let (parts, body) = req.into_parts();
    let mut out = request_for(
        &method,
        &path_and_query,
        &key,
        username,
        role,
        apps.as_deref(),
        body,
    )?;
    for name in FORWARD {
        if let Some(v) = parts.headers.get(name) {
            out.headers_mut()
                .insert(HeaderName::from_static(name), v.clone());
        }
    }
    if mutating {
        st.control
            .record(
                "FleetRequest",
                json!({"server": rec.name, "method": method, "path": inner, "actor": username}),
            )
            .await?;
    }
    let res = fleet_client::send(&node, out).await.map_err(fleet_error)?;
    let (head, incoming) = res.into_parts();
    let mut response = Response::new(Body::new(incoming));
    *response.status_mut() = head.status;
    for (name, value) in &head.headers {
        let n = name.as_str();
        if matches!(
            n,
            "connection"
                | "transfer-encoding"
                | "keep-alive"
                | "upgrade"
                | "te"
                | "trailer"
                | "set-cookie"
                | "proxy-authenticate"
                | "proxy-authorization"
        ) {
            continue;
        }
        response.headers_mut().append(name.clone(), value.clone());
    }
    response.headers_mut().insert(
        "x-aegis-server",
        HeaderValue::from_str(&rec.name).unwrap_or(HeaderValue::from_static("")),
    );
    Ok(response)
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct GrantDto {
    /// A server id from `GET /servers`.
    pub server: String,
    /// viewer, deployer or admin: the user's role on that server.
    pub role: String,
    /// Project ids on that server the user may see; omit (or null) for every app.
    pub apps: Option<Vec<String>>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GrantsRequest {
    /// The full list; servers not listed are not accessible to the user.
    pub grants: Vec<GrantDto>,
}

#[utoipa::path(get, path = "/api/v1/users/{user}/servers", tag = "servers",
    params(("user" = String, Path, description = "User name")),
    responses((status = 200, description = "What the user may do on other servers", body = GrantsRequest),
              (status = 404, body = ErrorBody)))]
pub(crate) async fn get_grants(
    State(st): State<AppState>,
    Path(user): Path<String>,
) -> ApiResult<Json<GrantsRequest>> {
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
    let grants = st
        .auth
        .server_grants(&user)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(GrantsRequest {
        grants: grants
            .into_iter()
            .map(|g| GrantDto {
                server: g.server_id,
                role: g.role.as_str().into(),
                apps: g.apps,
            })
            .collect(),
    }))
}

#[utoipa::path(put, path = "/api/v1/users/{user}/servers", tag = "servers",
    params(("user" = String, Path, description = "User name")),
    request_body = GrantsRequest,
    responses((status = 200, body = GrantsRequest),
              (status = 400, body = ErrorBody),
              (status = 404, body = ErrorBody)))]
pub(crate) async fn set_grants(
    State(st): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(user): Path<String>,
    ApiJson(req): ApiJson<GrantsRequest>,
) -> ApiResult<Json<GrantsRequest>> {
    let servers = st.auth.list_servers().await.map_err(ApiError::internal)?;
    let mut grants = Vec::new();
    for g in &req.grants {
        let rec = servers
            .iter()
            .find(|s| s.id == g.server || s.name == g.server)
            .ok_or_else(|| ApiError::bad_request(format!("No server '{}'", g.server)))?;
        let role = Role::parse(&g.role)
            .ok_or_else(|| ApiError::bad_request("role must be viewer, deployer or admin"))?;
        if grants.iter().any(|x: &ServerGrant| x.server_id == rec.id) {
            return Err(ApiError::bad_request(format!(
                "'{}' is listed twice",
                rec.name
            )));
        }
        grants.push(ServerGrant {
            server_id: rec.id.clone(),
            role,
            apps: g.apps.clone(),
        });
    }
    if !st
        .auth
        .set_server_grants(&user, &grants)
        .await
        .map_err(ApiError::internal)?
    {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("No user '{user}'"),
        ));
    }
    st.control
        .record(
            "UserServerAccessChanged",
            json!({"user": user, "servers": grants.len(), "actor": actor_name(&principal)}),
        )
        .await?;
    get_grants(State(st), Path(user)).await
}
