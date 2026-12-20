//! Static sites: upload HTML (or a .zip / .tar.gz of a site) and a domain.

use crate::dto::{ErrorBody, ProjectDto};
use crate::{ApiError, ApiResult, AppState};
use aegis_auth::Visibility;
use aegis_control::{SiteUpload, MAX_UPLOAD_BYTES};
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

/// The biggest request body the upload routes accept.
pub(crate) const BODY_LIMIT: usize = MAX_UPLOAD_BYTES + 1024 * 1024;

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SiteQuery {
    /// The site's name (new sites).
    pub name: Option<String>,
    /// The domain to serve it on (new sites), such as `www.example.com`.
    pub domain: Option<String>,
    /// The file's name, such as `site.zip`, `site.tar.gz` or `index.html`; its ending says
    /// what the body is.
    pub filename: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SiteResponse {
    pub project: ProjectDto,
    pub deployment_id: String,
}

#[utoipa::path(post, path = "/api/v1/sites", tag = "sites", params(SiteQuery),
    request_body(content = Vec<u8>, content_type = "application/octet-stream",
        description = "The file itself: an .html page, or a .zip or .tar.gz of the whole site (index.html at the top)"),
    responses((status = 201, description = "Created and deploying", body = SiteResponse),
              (status = 400, body = ErrorBody)))]
pub(crate) async fn create_site(
    State(st): State<AppState>,
    Query(q): Query<SiteQuery>,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<SiteResponse>)> {
    let name = q
        .name
        .filter(|n| !n.trim().is_empty())
        .ok_or_else(|| ApiError::bad_request("Give the site a name (?name=)"))?;
    let (project, deployment) = st
        .control
        .publish_site(SiteUpload {
            project: None,
            name,
            domain: q.domain,
            file_name: q.filename,
            bytes: body.to_vec(),
        })
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(SiteResponse {
            project: crate::api::project_view(&st, &project.id)?,
            deployment_id: deployment.to_string(),
        }),
    ))
}

#[utoipa::path(put, path = "/api/v1/sites/{project}", tag = "sites", params(("project" = String, Path, description = "The site (project id or name)"), SiteQuery),
    request_body(content = Vec<u8>, content_type = "application/octet-stream",
        description = "The new version of the site"),
    responses((status = 200, description = "Deploying the new version", body = SiteResponse),
              (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
pub(crate) async fn update_site(
    State(st): State<AppState>,
    Extension(vis): Extension<Visibility>,
    Path(key): Path<String>,
    Query(q): Query<SiteQuery>,
    body: Bytes,
) -> ApiResult<Json<SiteResponse>> {
    let existing = st.control.resolve_project(&key)?;
    if vis.hides(&existing.id.to_string()) {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            "Unknown project",
        ));
    }
    let (project, deployment) = st
        .control
        .publish_site(SiteUpload {
            project: Some(existing.id),
            name: existing.name.clone(),
            domain: None,
            file_name: q.filename,
            bytes: body.to_vec(),
        })
        .await?;
    Ok(Json(SiteResponse {
        project: crate::api::project_view(&st, &project.id)?,
        deployment_id: deployment.to_string(),
    }))
}
