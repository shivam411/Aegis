//! HTTP/JSON API for the Aegis control plane, with Server-Sent Events for
//! live events and logs. Every handler is a thin adapter over
//! [`aegis_control::ControlPlane`], the same layer the gRPC API uses.
//!
//! Every `/api/v1` route except `POST /api/v1/auth/login` requires a signed-in
//! user (session cookie + CSRF header for changes) or an API token. GitHub
//! webhooks under `/hooks` are authenticated by their HMAC signature.

mod access;
mod api;
mod appconfig;
mod assistant;
mod auth;
mod backup;
mod docker;
mod domains;
pub mod dto;
mod fleet;
mod fleet_client;
mod groups;
mod guard;
mod jobs;
mod metrics;
mod resources;
mod rules;
mod server;
mod sites;
mod sources;
pub mod static_site;
pub mod storage;
pub mod tls;
mod ui;
pub mod update;
mod updates;
mod users;

use aegis_auth::{AuthStore, LoginThrottle};
use aegis_control::{ControlError, ControlPlane};
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, FromRequest, Request};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post, put};
use axum::{Json, Router};
use dto::*;
use std::collections::VecDeque;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;
use utoipa::openapi::security::{ApiKey, ApiKeyValue, HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::{Modify, OpenApi};

pub use auth::Principal;

/// Deployment-specific HTTP settings (from `[web]` in the daemon config).
#[derive(Debug, Clone)]
pub struct WebSettings {
    /// Public hostnames accepted in the Host header, besides loopback names.
    pub allowed_hosts: Vec<String>,
    /// Clients connect over HTTPS (TLS here or at a reverse proxy):
    /// cookies get `Secure` and responses get HSTS.
    pub https: bool,
    /// Trust `X-Forwarded-For` from a loopback peer (the local proxy).
    pub trust_proxy: bool,
    /// How often open event/log streams re-check their credential.
    pub stream_auth_recheck: std::time::Duration,
}

impl Default for WebSettings {
    fn default() -> Self {
        Self {
            allowed_hosts: Vec::new(),
            https: false,
            trust_proxy: false,
            stream_auth_recheck: std::time::Duration::from_secs(15),
        }
    }
}

/// Shared state for all handlers.
#[derive(Clone)]
pub struct AppState {
    pub control: ControlPlane,
    pub auth: AuthStore,
    pub limiter: Arc<LoginThrottle>,
    pub settings: Arc<WebSettings>,
    pub version: String,
    /// Flips to `true` on daemon shutdown so long-lived streams end.
    pub shutdown: watch::Receiver<bool>,
    /// Recently seen webhook delivery ids, to ignore redeliveries.
    pub deliveries: Arc<Mutex<VecDeque<String>>>,
    /// Update checks and self-update (`None`: not offered).
    pub updates: Option<Arc<aegis_update::UpdateManager>>,
}

impl AppState {
    pub fn new(
        control: ControlPlane,
        auth: AuthStore,
        settings: WebSettings,
        version: String,
        shutdown: watch::Receiver<bool>,
    ) -> Self {
        Self {
            control,
            auth,
            limiter: Arc::new(LoginThrottle::default()),
            settings: Arc::new(settings),
            version,
            shutdown,
            deliveries: Arc::new(Mutex::new(VecDeque::new())),
            updates: None,
        }
    }

    /// Offers update status and self-update through the API.
    pub fn with_updates(mut self, updates: Arc<aegis_update::UpdateManager>) -> Self {
        self.updates = Some(updates);
        self
    }
}

// ----------------------------------------------------------------------
// Errors
// ----------------------------------------------------------------------

/// An error rendered as `{"error": {"code": ..., "message": ...}}`.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn code(&self) -> &str {
        self.code
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", message)
    }

    pub(crate) fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_argument", message)
    }

    pub(crate) fn unauthenticated(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthenticated", message)
    }

    pub(crate) fn internal(error: impl std::fmt::Display) -> Self {
        tracing::error!(error = %error, "Internal error in HTTP handler");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Internal error; see the daemon log",
        )
    }
}

impl From<ControlError> for ApiError {
    fn from(e: ControlError) -> Self {
        match e {
            ControlError::NotFound(m) => Self::new(StatusCode::NOT_FOUND, "not_found", m),
            ControlError::InvalidArgument(m) => Self::bad_request(m),
            ControlError::FailedPrecondition(m) => {
                Self::new(StatusCode::CONFLICT, "failed_precondition", m)
            }
            ControlError::NeedsConfirmation(m) => {
                Self::new(StatusCode::CONFLICT, "confirmation_required", m)
            }
            ControlError::Internal(e) => Self::internal(e),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorBody {
                error: ErrorDetail {
                    code: self.code.to_string(),
                    message: self.message,
                },
            }),
        )
            .into_response()
    }
}

pub(crate) type ApiResult<T> = Result<T, ApiError>;

/// `Json<T>` whose rejections use the API error format.
pub struct ApiJson<T>(pub T);

#[axum::async_trait]
impl<S, T> FromRequest<S> for ApiJson<T>
where
    Json<T>: FromRequest<S, Rejection = JsonRejection>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(ApiError::bad_request(rejection.body_text())),
        }
    }
}

pub(crate) fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.trim().is_empty())
}

// ----------------------------------------------------------------------
// OpenAPI, router, server
// ----------------------------------------------------------------------

struct SecuritySchemes;

impl Modify for SecuritySchemes {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "token",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .description(Some("API token created with POST /api/v1/tokens"))
                    .build(),
            ),
        );
        components.add_security_scheme(
            "session",
            SecurityScheme::ApiKey(ApiKey::Cookie(ApiKeyValue::with_description(
                "aegis_session",
                "Session cookie from POST /api/v1/auth/login. Requests that change state also need the X-CSRF-Token header.",
            ))),
        );
    }
}

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Aegis HTTP API",
        version = "1",
        description = "Control Aegis deployments over HTTP. Authenticate with a session (POST /api/v1/auth/login; send X-CSRF-Token on changes) or an API token (Authorization: Bearer). Requests that change state must send `Content-Type: application/json`."
    ),
    modifiers(&SecuritySchemes),
    security(("session" = []), ("token" = [])),
    paths(
        api::status, api::list_projects, api::create_project, api::get_project,
        api::delete_project, api::change_source, api::deploy,
        jobs::list_jobs, jobs::create_job, jobs::update_job, jobs::delete_job, jobs::run_job,
        jobs::list_job_runs, storage::storage, storage::cleanup, storage::set_auto,
        docker::list_containers, docker::container_logs,
        api::rollback, api::verify_project, api::set_schedule, api::list_releases, api::list_deployments,
        api::get_deployment, api::list_processes, api::process_action, api::get_logs,
        api::stream_logs, api::list_events, api::stream_events, api::host,
        api::update_settings, api::detect, api::deployment_log, api::deployment_events,
        resources::capabilities, resources::get_resources, resources::set_resources,
        resources::project_metrics, resources::host_metrics, resources::stream_metrics,
        auth::login, auth::logout, auth::session_info, auth::change_password,
        auth::list_tokens, auth::create_token, auth::revoke_token,
        users::list_users, users::create_user, users::update_user, users::delete_user,
        access::hide_project, access::unhide_project, access::unlock_project, access::lock_project,
        auth::rotate_webhook_secret, auth::github_webhook,
        domains::list_domains, domains::map_domain, domains::unmap_domain, domains::proxy_status,
        appconfig::list_secrets, appconfig::set_secret, appconfig::delete_secret,
        appconfig::env_overview, appconfig::preview_env_import, appconfig::import_env,
        appconfig::preview_settings, appconfig::webhook_status, appconfig::test_webhook,
        sources::get_deploy_key, sources::create_deploy_key, sources::delete_deploy_key,
        sources::test_deploy_key, sources::check_access, sources::scan_info, sources::scan,
        sources::import,
        groups::list_groups, groups::create_group, groups::get_group, groups::update_group,
        groups::delete_group, groups::set_members, groups::add_member, groups::update_member,
        groups::remove_member, groups::deploy_group, groups::rollback_group,
        groups::list_group_deployments, groups::webhook_status, groups::rotate_webhook_secret,
        groups::test_webhook, groups::github_group_webhook,
        updates::project_updates, updates::check_project_updates, updates::group_updates,
        updates::check_group_updates,
        backup::list_backups, backup::create_backup, backup::download_backup,
        backup::delete_backup,
        update::update_status, update::check_update, update::apply_update,
        metrics::prometheus_status, metrics::set_prometheus, metrics::grafana_dashboard,
        assistant::assistant_status, assistant::set_assistant, assistant::install_assistant,
        assistant::set_assistant_credential, assistant::ask_assistant,
        server::server_summary, server::delete_server,
        fleet::node_info, fleet::list_servers, fleet::add_server, fleet::remove_server,
        fleet::get_grants, fleet::set_grants,
        rules::my_sessions, rules::end_session, rules::end_other_sessions,
        rules::get_rules, rules::set_rules,
        sites::create_site, sites::update_site
    ),
    components(schemas(
        StatusDto, ProjectDto, ScheduleDto, ProcessDto, InstanceDto, StandbyDto, ReleaseDto,
        DeploymentDto, EventDto,
        LogLineDto, LogsDto, CreateProjectRequest, DeployRequest, DeployAccepted,
        RollbackRequest, RollbackResult, VerifyRequest, LiveCheckDto,
        storage::StorageDto, storage::StorageCategoryDto, storage::AppStorageDto, storage::CleanupDto, storage::CleanupRequest, storage::AutoCleanupRequest, docker::ContainerDto, docker::ContainersDto, docker::ContainerLogLineDto, jobs::JobDto, jobs::JobRunDto, jobs::CreateJobRequest, jobs::UpdateJobRequest, ScheduleRequest, ErrorBody, ErrorDetail,
        ChangeSourceRequest, DeletedProjectDto,
        LoginRequest, SessionDto, ChangePasswordRequest, CreateTokenRequest, TokenDto,
        NewTokenDto, users::UserDto, users::CreateUserRequest, users::UpdateUserRequest,
        access::HideRequest, access::UnlockRequest,
        WebhookSecretDto, WebhookResult, ProjectSettingsDto, DetectRequest,
        DetectedDto, HostDto, BuildLogDto, ResourceLimitsDto, SetResourcesRequest, SampleDto,
        PointDto, MetricsDto, ResourceCapabilitiesDto, DockerStatusDto, ProjectResourcesDto,
        domains::DomainDto, domains::CertStatusDto, domains::MapDomainRequest,
        domains::ProxyRouteDto, domains::ProxyStatusDto,
        SecretDto, EnvOverviewDto, EnvFileStatusDto, EnvSourceDto, EnvImportPreviewRequest,
        EnvImportCandidateDto, EnvImportPreviewDto, EnvImportRequest, EnvImportResult,
        SetSecretRequest, SecretSaved, DiffLineDto, ConfigPreviewDto, WebhookDeliveryDto,
        WebhookStatusDto, backup::BackupDto, backup::CreateBackupRequest,
        update::UpdateStatusDto, update::LatestReleaseDto, update::LastUpdateDto,
        update::ApplyUpdateRequest, metrics::PrometheusDto, metrics::SetPrometheusRequest, assistant::AssistantDto, assistant::SetAssistantRequest, assistant::AssistantCredentialRequest, assistant::AssistantChatRequest, assistant::AssistantReplyDto, server::ServerSummaryDto, server::DeleteServerRequest, server::DeletedServerDto, fleet::NodeInfoDto, fleet::ServerDto, fleet::AddServerRequest, fleet::GrantDto, fleet::GrantsRequest, rules::RulesDto, rules::DeviceDto, sites::SiteResponse, sources::DeployKeyDto, sources::CreateDeployKeyRequest,
        sources::AccessCheckDto, sources::CheckAccessRequest, sources::ScanInfoDto,
        sources::ScanRequest, sources::ScanWarningDto, sources::StartHintDto,
        sources::ScanCandidateDto, sources::ScanResultDto, sources::ImportAppRequest,
        sources::ImportRequest, sources::ImportedAppDto, sources::ImportResultDto,
        ProjectGroupDto, groups::GroupDto, groups::GroupMemberDto, groups::GroupMemberRunDto,
        groups::GroupDeploymentDto, groups::MemberRequest, groups::GroupRequest,
        groups::MembersRequest, groups::AddMemberRequest, groups::UpdateMemberRequest,
        groups::GroupDeployRequest, groups::GroupDeployAccepted, groups::MemberRollbackDto,
        groups::GroupRollbackDto, groups::GroupWebhookStatusDto,
        updates::CommitDto, updates::UpdatesDto, updates::UpdateSummaryDto,
        updates::GroupUpdatesDto
    )),
    tags(
        (name = "auth"), (name = "servers"), (name = "sites"), (name = "users"), (name = "access"), (name = "system"), (name = "projects"), (name = "deployments"),
        (name = "processes"), (name = "events"), (name = "webhooks"), (name = "resources"),
        (name = "domains"), (name = "secrets"), (name = "backups"), (name = "sources"),
        (name = "groups"), (name = "jobs"), (name = "docker")
    )
)]
pub struct ApiDoc;

async fn openapi() -> Json<utoipa::openapi::OpenApi> {
    Json(ApiDoc::openapi())
}

async fn not_found() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_found", "No such endpoint")
}

async fn healthz() -> &'static str {
    "ok"
}

pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .route("/auth/login", post(auth::login))
        .route("/auth/logout", post(auth::logout))
        .route("/auth/session", get(auth::session_info))
        .route("/auth/password", post(auth::change_password))
        .route(
            "/sites",
            post(sites::create_site).layer(DefaultBodyLimit::max(sites::BODY_LIMIT)),
        )
        .route(
            "/sites/:project",
            put(sites::update_site).layer(DefaultBodyLimit::max(sites::BODY_LIMIT)),
        )
        .route("/auth/sessions", get(rules::my_sessions))
        .route("/auth/sessions/:id", delete(rules::end_session))
        .route("/auth/sessions/others", delete(rules::end_other_sessions))
        .route(
            "/users/:user/access",
            get(rules::get_rules).put(rules::set_rules),
        )
        .route("/tokens", get(auth::list_tokens).post(auth::create_token))
        .route("/tokens/:id", delete(auth::revoke_token))
        .route("/users", get(users::list_users).post(users::create_user))
        .route(
            "/users/:username",
            put(users::update_user).delete(users::delete_user),
        )
        .route("/status", get(api::status))
        .route("/host", get(api::host))
        .route(
            "/system/prometheus",
            get(metrics::prometheus_status).put(metrics::set_prometheus),
        )
        .route("/system/grafana-dashboard", get(metrics::grafana_dashboard))
        .route(
            "/system/assistant",
            get(assistant::assistant_status).put(assistant::set_assistant),
        )
        .route(
            "/system/assistant/install",
            post(assistant::install_assistant),
        )
        .route(
            "/system/assistant/credential",
            put(assistant::set_assistant_credential),
        )
        .route("/system/assistant/chat", post(assistant::ask_assistant))
        .route("/system/fleet", get(fleet::node_info))
        .route("/servers", get(fleet::list_servers).post(fleet::add_server))
        .route("/servers/:server", delete(fleet::remove_server))
        .route(
            "/users/:user/servers",
            get(fleet::get_grants).put(fleet::set_grants),
        )
        .route("/servers/:server/*rest", any(fleet::proxy))
        .route("/system/server", get(server::server_summary))
        .route("/system/server/delete", post(server::delete_server))
        .route("/system/storage", get(storage::storage))
        .route("/system/storage/cleanup", post(storage::cleanup))
        .route("/system/storage/auto", put(storage::set_auto))
        .route("/docker/containers", get(docker::list_containers))
        .route("/docker/containers/:id/logs", get(docker::container_logs))
        .route("/system/update", get(update::update_status))
        .route("/system/update/check", post(update::check_update))
        .route("/system/update/apply", post(update::apply_update))
        .route("/host/metrics", get(resources::host_metrics))
        .route("/resources", get(resources::capabilities))
        .route("/metrics/stream", get(resources::stream_metrics))
        .route(
            "/projects/:project/resources",
            get(resources::get_resources).put(resources::set_resources),
        )
        .route(
            "/projects/:project/metrics",
            get(resources::project_metrics),
        )
        .route("/detect", post(api::detect))
        .route(
            "/projects",
            get(api::list_projects).post(api::create_project),
        )
        .route(
            "/projects/:project",
            get(api::get_project).delete(api::delete_project),
        )
        .route(
            "/projects/:project/hide",
            put(access::hide_project).delete(access::unhide_project),
        )
        .route("/projects/:project/unlock", post(access::unlock_project))
        .route("/projects/:project/lock", post(access::lock_project))
        .route("/projects/:project/source", put(api::change_source))
        .route("/projects/:project/deploy", post(api::deploy))
        .route("/projects/:project/rollback", post(api::rollback))
        .route("/projects/:project/verify", post(api::verify_project))
        .route(
            "/projects/:project/jobs",
            get(jobs::list_jobs).post(jobs::create_job),
        )
        .route(
            "/projects/:project/jobs/:job",
            put(jobs::update_job).delete(jobs::delete_job),
        )
        .route("/projects/:project/jobs/:job/run", post(jobs::run_job))
        .route(
            "/projects/:project/jobs/:job/runs",
            get(jobs::list_job_runs),
        )
        .route("/projects/:project/schedule", put(api::set_schedule))
        .route("/projects/:project/settings", put(api::update_settings))
        .route(
            "/projects/:project/settings/preview",
            post(appconfig::preview_settings),
        )
        .route("/projects/:project/env", get(appconfig::env_overview))
        .route(
            "/projects/:project/env/import/preview",
            post(appconfig::preview_env_import),
        )
        .route("/projects/:project/env/import", post(appconfig::import_env))
        .route("/projects/:project/secrets", get(appconfig::list_secrets))
        .route(
            "/projects/:project/secrets/:name",
            put(appconfig::set_secret).delete(appconfig::delete_secret),
        )
        .route(
            "/projects/:project/webhook",
            get(appconfig::webhook_status).post(auth::rotate_webhook_secret),
        )
        .route(
            "/projects/:project/webhook/test",
            post(appconfig::test_webhook),
        )
        .route(
            "/projects/:project/deploy-key",
            get(sources::get_deploy_key)
                .post(sources::create_deploy_key)
                .delete(sources::delete_deploy_key),
        )
        .route(
            "/projects/:project/deploy-key/test",
            post(sources::test_deploy_key),
        )
        .route(
            "/groups",
            get(groups::list_groups).post(groups::create_group),
        )
        .route(
            "/groups/:group",
            get(groups::get_group)
                .put(groups::update_group)
                .delete(groups::delete_group),
        )
        .route(
            "/groups/:group/members",
            put(groups::set_members).post(groups::add_member),
        )
        .route(
            "/groups/:group/members/:project",
            put(groups::update_member).delete(groups::remove_member),
        )
        .route("/groups/:group/updates", get(updates::group_updates))
        .route(
            "/groups/:group/updates/check",
            post(updates::check_group_updates),
        )
        .route("/projects/:project/updates", get(updates::project_updates))
        .route(
            "/projects/:project/updates/check",
            post(updates::check_project_updates),
        )
        .route("/groups/:group/deploy", post(groups::deploy_group))
        .route("/groups/:group/rollback", post(groups::rollback_group))
        .route(
            "/groups/:group/deployments",
            get(groups::list_group_deployments),
        )
        .route(
            "/groups/:group/webhook",
            get(groups::webhook_status).post(groups::rotate_webhook_secret),
        )
        .route("/groups/:group/webhook/test", post(groups::test_webhook))
        .route("/apps/check-access", post(sources::check_access))
        .route("/apps/scan", get(sources::scan_info).post(sources::scan))
        .route("/apps/import", post(sources::import))
        .route("/projects/:project/releases", get(api::list_releases))
        .route(
            "/projects/:project/domains",
            get(domains::list_domains).post(domains::map_domain),
        )
        .route(
            "/projects/:project/domains/:domain",
            delete(domains::unmap_domain),
        )
        .route("/proxy", get(domains::proxy_status))
        .route("/deployments", get(api::list_deployments))
        .route("/deployments/:id", get(api::get_deployment))
        .route("/deployments/:id/log", get(api::deployment_log))
        .route("/deployments/:id/events", get(api::deployment_events))
        .route("/processes", get(api::list_processes))
        .route("/processes/:target/logs", get(api::get_logs))
        .route("/processes/:target/logs/stream", get(api::stream_logs))
        .route("/processes/:target/:action", post(api::process_action))
        .route("/events", get(api::list_events))
        .route("/events/stream", get(api::stream_events))
        .route(
            "/backups",
            get(backup::list_backups).post(backup::create_backup),
        )
        .route("/backups/:name", delete(backup::delete_backup))
        .route("/backups/:name/download", get(backup::download_backup))
        .route("/openapi.json", get(openapi))
        .fallback(not_found);
    let hooks = Router::new()
        .route("/github/:project", post(auth::github_webhook))
        .route("/github/groups/:group", post(groups::github_group_webhook))
        .layer(DefaultBodyLimit::max(5 * 1024 * 1024));
    Router::new()
        .route("/healthz", get(healthz))
        .route("/metrics", get(metrics::prometheus_metrics))
        .route("/", get(ui::index))
        .route("/assets/:file", get(ui::asset))
        .nest("/api/v1", api)
        .nest("/hooks", hooks)
        .fallback(not_found)
        // Layers run outermost-last-added: headers on every response
        // (including rejections), then Host/Origin/content-type checks,
        // then authentication.
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::require_auth,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            guard::guard,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            guard::security_headers,
        ))
        .with_state(state)
}

/// Serves the API over plain HTTP until `shutdown` resolves.
pub async fn serve(
    listener: tokio::net::TcpListener,
    state: AppState,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
}
