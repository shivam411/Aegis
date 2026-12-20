mod self_update;
mod service;

use aegis_api::aegis::aegis_daemon_server::AegisDaemonServer;
use aegis_auth::{AuthConfig, AuthStore, Role, TokenScope, ADMIN_USER};
use aegis_config::Config;
use aegis_control::{backup, ControlPlane, ControlSettings};
use aegis_event_store::EventStore;
use aegis_plugins::PluginManager;
use aegis_process::ProcessSupervisor;
use async_trait::async_trait;
use service::{DaemonService, DAEMON_VERSION};
use sqlx::sqlite::SqlitePoolOptions;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tonic::transport::Server;

// A Demo System Plugin that implements the dynamic Plugin trait
struct DemoPlugin;

#[async_trait]
impl aegis_plugins::Plugin for DemoPlugin {
    fn name(&self) -> &str {
        "demo-system-plugin"
    }

    async fn on_init(&self) -> Result<(), anyhow::Error> {
        tracing::info!("DemoPlugin: System plugin initialized!");
        Ok(())
    }

    async fn on_event(&self, event: &aegis_types::Event) -> Result<(), anyhow::Error> {
        tracing::debug!(
            event_id = %event.id,
            event_type = %event.event_type,
            "DemoPlugin: Received operational event"
        );
        Ok(())
    }
}

/// Creates the admin account on first start and tells the operator where
/// its password is. Once the password has been changed, the file is removed.
async fn prepare_admin_account(config: &Config, auth: &AuthStore) -> Result<(), anyhow::Error> {
    let path = initial_password_path(config);
    if let Some(password) = auth.bootstrap_admin().await? {
        write_secret_file(&path, &password)?;
        tracing::warn!(
            path = %path.display(),
            "Created the '{}' account. Its password is in this file (readable only by the daemon's user). \
             Sign in and change it, or run `aegis-daemon admin reset-password`.",
            ADMIN_USER
        );
    } else if let Ok(content) = std::fs::read_to_string(&path) {
        if !auth.verify_login(ADMIN_USER, content.trim()).await? {
            let _ = std::fs::remove_file(&path);
            tracing::info!(path = %path.display(), "Initial admin password was changed; removed the file");
        }
    }
    Ok(())
}

/// Applies a `ScheduleConfigured` (or `ProjectDeleted`) event to the scheduler.
fn apply_schedule(scheduler: &aegis_scheduler::SchedulerEngine, event: &aegis_types::Event) {
    let Ok(payload) = serde_json::from_str::<serde_json::Value>(&event.payload_json) else {
        return;
    };
    let Some(project_id) = payload["project_id"]
        .as_str()
        .and_then(|s| s.parse::<aegis_types::ProjectId>().ok())
    else {
        return;
    };
    // A deleted app's daily deploy goes with it.
    if event.event_type == "ProjectDeleted" {
        scheduler.remove_schedule(&project_id);
        return;
    }
    let hour = payload["hour"].as_u64().unwrap_or(0) as u32;
    let minute = payload["minute"].as_u64().unwrap_or(0) as u32;
    let branch = payload["branch"].as_str().unwrap_or("main").to_string();
    scheduler.schedule_daily_deploy(project_id, hour, minute, branch);
}

/// Resolves on Ctrl-C or SIGTERM (what systemd and `kill` send).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

const USAGE: &str = "Usage:
  aegis-daemon [run]                     Start the daemon
  aegis-daemon check-config              Validate the configuration and exit
  aegis-daemon static-serve [--root DIR]  Serve DIR (default: site) on $PORT; how uploaded static sites run
  aegis-daemon admin reset-password [--user NAME] [--stdin]
                                         Set a new password (random, or read from stdin) for
                                         NAME (default: admin) and sign out their sessions
  aegis-daemon admin clear-access --user NAME
                                         Remove a user's IP allow list and sign-in limit
                                         (for when they locked themselves out)
  aegis-daemon admin create-user --name NAME [--role viewer|deployer|admin] [--stdin]
                                         Create a user (default role: viewer) with a random
                                         password, or one read from stdin
  aegis-daemon admin set-role --name NAME --role viewer|deployer|admin
                                         Change a user's role (e.g. to regain an admin)
  aegis-daemon admin list-users          List users and their roles
  aegis-daemon admin unhide-app --project ID
                                         Remove an app's hide password (e.g. a lost one);
                                         ID is the project id shown by `aegis list`
  aegis-daemon admin create-token --name NAME [--scope read|deploy]
                                         Create an API token for automation
  aegis-daemon admin backup [--no-releases] [--out PATH]
                                         Back up the database, secrets key, certificates and
                                         releases (safe while the daemon runs); prints the path
  aegis-daemon admin restore ARCHIVE [--force]
                                         Restore a backup. The daemon must be stopped.
                                         --force restores a backup made by another Aegis version
  aegis-daemon self-update [--check] [--version TAG] [--force] [--restart-unit UNIT] [--allow-unsigned] [--no-backup]
                                         Download the latest (or TAG) release from GitHub, verify
                                         its signature (release key) and SHA256SUMS and replace this
                                         binary (and aegis-cli/aegis-tui next to it), keeping
                                         <binary>.previous. A backup (without releases, as from
                                         the dashboard) is taken just before the binaries are
                                         replaced; --no-backup skips it. Run it as the binaries'
                                         owner (root for install.sh --server). --force allows reinstalls,
                                         downgrades, pre-releases and major-version jumps.
                                         --restart-unit restarts that systemd unit afterwards.
                                         --allow-unsigned installs a release without a valid-key
                                         signature check (unsigned release, or a build without a
                                         release key); SHA-256 is still checked. Not recommended

The configuration is read from $AEGIS_CONFIG; when it is unset, from /etc/aegis/aegis.toml
(install.sh --server) if that exists, else from ./aegis.toml (defaults when missing).";

/// The configuration in the working directory (development setups).
const LOCAL_CONFIG: &str = "aegis.toml";
/// Where `install.sh --server` writes the configuration.
pub(crate) const SYSTEM_CONFIG: &str = "/etc/aegis/aegis.toml";

/// The configuration file to read: `$AEGIS_CONFIG` when set, else
/// `/etc/aegis/aegis.toml` when it exists (a server install, whatever the
/// working directory: a stale `./aegis.toml` must not pick another
/// database), else `./aegis.toml` (built-in defaults when missing). Also
/// returns a warning when the server's file wins over a `./aegis.toml` that
/// has a `[daemon]` section.
fn resolve_config_path(
    env: Option<String>,
    local: &Path,
    system: &Path,
) -> (String, Option<String>) {
    if let Some(path) = env.filter(|p| !p.trim().is_empty()) {
        return (path, None);
    }
    if system.is_file() {
        let shadowed = std::fs::read_to_string(local)
            .is_ok_and(|text| text.lines().any(|l| l.trim() == "[daemon]"));
        let warning = shadowed.then(|| {
            format!(
                "warning: using {} (the server's configuration); {} in the current directory also has a [daemon] section and is ignored. Set AEGIS_CONFIG to choose a file explicitly.",
                system.display(),
                local.display()
            )
        });
        return (system.display().to_string(), warning);
    }
    (local.display().to_string(), None)
}

/// Where the first-boot admin password is written (mode 0600).
fn initial_password_path(config: &Config) -> PathBuf {
    config
        .daemon
        .resolved_data_dir()
        .join("initial-admin-password")
}

fn write_secret_file(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    // `mode` only applies when creating; fix up a pre-existing file too.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(content.as_bytes())?;
    file.write_all(b"\n")
}

#[tokio::main]
async fn main() {
    // Report startup errors as a message, not as Debug output with a backtrace.
    if let Err(e) = run().await {
        eprintln!("aegis-daemon: {:#}", e);
        std::process::exit(1);
    }
}

async fn run() -> Result<(), anyhow::Error> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    // Before the configuration: self-update runs a new binary's --version to
    // check that it works, whatever the configuration holds.
    if let ["-V" | "--version"] = args.as_slice() {
        println!("aegis-daemon {}", DAEMON_VERSION);
        return Ok(());
    }
    // An uploaded static site: needs no configuration, only a folder and $PORT.
    if let ["static-serve", flags @ ..] = args.as_slice() {
        let root = match flags {
            ["--root", dir] => *dir,
            [] => "site",
            _ => anyhow::bail!("Usage: aegis-daemon static-serve [--root DIR]"),
        };
        let port: u16 = std::env::var("PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .ok_or_else(|| anyhow::anyhow!("PORT is not set"))?;
        return aegis_web::static_site::serve(root.into(), port).await;
    }
    // 1. Load config. The daemon must not create aegis.toml itself: `aegis init`
    // owns that file, and a pre-existing daemon-only file made init skip writing
    // the [project] section, so every deploy got a fresh random project ID.
    let (config_path, warning) = resolve_config_path(
        std::env::var("AEGIS_CONFIG").ok(),
        Path::new(LOCAL_CONFIG),
        Path::new(SYSTEM_CONFIG),
    );
    if let Some(warning) = warning {
        eprintln!("aegis-daemon: {}", warning);
    }
    let config = Config::load(&config_path)?;
    validate_config(&config)?;

    match args.as_slice() {
        [] | ["run"] => {
            if run_daemon(config, &config_path).await? == Exit::Restart {
                self_update::restart_self();
            }
            Ok(())
        }
        ["check-config"] => {
            println!(
                "Configuration OK ({}). HTTP API: {}. Proxy: {}. Update checks: {}",
                config_path,
                describe_web(&config),
                describe_proxy(&config),
                if config.update.check { "on" } else { "off" }
            );
            Ok(())
        }
        ["admin", rest @ ..] => admin(&config, rest).await,
        ["self-update", rest @ ..] => self_update::command(&config, &config_path, rest).await,
        ["-h" | "--help" | "help"] => {
            println!("{}", USAGE);
            Ok(())
        }
        _ => anyhow::bail!("Unknown arguments {:?}\n\n{}", args, USAGE),
    }
}

fn resource_mode(config: &aegis_config::ResourcesConfig) -> aegis_resources::Mode {
    if config.cgroups == "off" {
        return aegis_resources::Mode::Off;
    }
    match &config.cgroup_root {
        Some(root) => aegis_resources::Mode::V2At(root.clone()),
        None => aegis_resources::Mode::Auto,
    }
}

/// Refuses configurations that would expose the daemon unsafely.
fn validate_config(config: &Config) -> Result<(), anyhow::Error> {
    config.daemon.validate()?;
    config.resources.validate()?;
    config.notifications.validate()?;
    if config.web.enabled {
        config.web.validate()?;
    }
    config.proxy.validate(&config.web, &config.daemon)?;
    config.backup.validate()?;
    config.update.validate()?;
    config.apps.validate()?;
    config.git.validate()?;
    aegis_update::api_base_override()?;
    Ok(())
}

fn describe_proxy(config: &Config) -> String {
    let proxy = &config.proxy;
    if !proxy.enabled {
        return "disabled".into();
    }
    let mut text = format!(
        "http://{}:{} and https://{}:{}",
        proxy.host, proxy.http_port, proxy.host, proxy.https_port
    );
    if proxy.acme.enabled {
        text.push_str(&format!(
            ", ACME via {}",
            proxy.acme.resolved_directory_url()
        ));
    }
    if let Some(domain) = &proxy.dashboard.domain {
        text.push_str(&format!(", dashboard on {}", domain));
    }
    if !proxy.trusted_proxies.is_empty() {
        text.push_str(&format!(
            ", trusting forwarded headers from {}",
            proxy.trusted_proxies.join(", ")
        ));
    }
    text
}

/// The dashboard served through the proxy on its own domain, if configured.
fn dashboard_route(config: &Config) -> Option<(String, aegis_ingress::DomainRoute)> {
    let dash = &config.proxy.dashboard;
    let domain = aegis_ingress::normalize_domain(dash.domain.as_deref()?).ok()?;
    let tls = if dash.tls == "files" {
        aegis_ingress::TlsMode::Files
    } else {
        aegis_ingress::TlsMode::Acme
    };
    Some((
        domain,
        aegis_ingress::DomainRoute {
            target: aegis_ingress::Target::Dashboard,
            tls,
            cert_path: dash.cert_path.clone(),
            key_path: dash.key_path.clone(),
        },
    ))
}

/// Binds the proxy's listeners. Ports below 1024 need root or
/// CAP_NET_BIND_SERVICE (the systemd unit from install.sh grants it).
async fn bind_proxy(
    config: &Config,
) -> Result<(tokio::net::TcpListener, tokio::net::TcpListener), anyhow::Error> {
    let bind = |port: u16| async move {
        tokio::net::TcpListener::bind((config.proxy.host.as_str(), port))
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "Cannot listen on {}:{} for the proxy: {}{}",
                    config.proxy.host,
                    port,
                    e,
                    if port < 1024 {
                        " (ports below 1024 need root or CAP_NET_BIND_SERVICE)"
                    } else {
                        ""
                    }
                )
            })
    };
    Ok((
        bind(config.proxy.http_port).await?,
        bind(config.proxy.https_port).await?,
    ))
}

fn describe_web(config: &Config) -> String {
    if !config.web.enabled {
        return "disabled".into();
    }
    let scheme = if config.web.tls.enabled() {
        "https"
    } else {
        "http"
    };
    let mut text = format!("{}://{}:{}", scheme, config.web.host, config.web.port);
    if config.web.behind_proxy {
        text.push_str(" (behind a reverse proxy)");
    }
    if !config.web.allowed_hosts.is_empty() {
        text.push_str(&format!(", public hosts {:?}", config.web.allowed_hosts));
    }
    text
}

/// HTTP API settings. A dashboard domain on the proxy is added to the
/// allowed hosts, and the proxy (on loopback, terminating HTTPS) is trusted
/// for X-Forwarded-For.
fn web_settings(config: &Config) -> aegis_web::WebSettings {
    let mut settings = aegis_web::WebSettings {
        allowed_hosts: config.web.allowed_hosts.clone(),
        https: config.web.https(),
        trust_proxy: config.web.behind_proxy,
        ..Default::default()
    };
    if config.proxy.enabled {
        if let Some((domain, _)) = dashboard_route(config) {
            if !settings.allowed_hosts.contains(&domain) {
                settings.allowed_hosts.push(domain);
            }
            settings.https = true;
            settings.trust_proxy = true;
        }
    }
    settings
}

async fn open_database(config: &Config) -> Result<sqlx::SqlitePool, anyhow::Error> {
    let db_path = config.daemon.database_path.clone();
    if let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    // The database holds password hashes and webhook secrets: create it
    // private before SQLite opens it (SQLite gives journals the same mode).
    #[cfg(unix)]
    if !db_path.exists() {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&db_path)?;
    }
    let conn_str = format!("sqlite://{}?mode=rwc", db_path.to_string_lossy());
    tracing::info!(database = %conn_str, "Connecting to SQLite database");
    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect(&conn_str)
        .await?;
    EventStore::initialize_db(&pool).await?;
    // Also tighten databases created by older versions.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(pool)
}

fn auth_store(config: &Config, pool: sqlx::SqlitePool) -> Result<AuthStore, anyhow::Error> {
    AuthStore::new(
        pool,
        AuthConfig {
            session_idle: Duration::from_secs(config.web.session_idle_minutes * 60),
            session_absolute: Duration::from_secs(config.web.session_max_hours * 3600),
        },
    )
}

/// Local administration, authorized by access to the database file.
async fn admin(config: &Config, args: &[&str]) -> Result<(), anyhow::Error> {
    // Restoring replaces the database, so it must not open it first.
    if let ["restore", flags @ ..] = args {
        return admin_restore(config, flags);
    }
    let pool = open_database(config).await?;
    let auth = auth_store(config, pool.clone())?;
    let store = EventStore::new(pool);
    match args {
        ["reset-password", flags @ ..] => {
            let mut user = ADMIN_USER.to_string();
            let mut it = flags.iter();
            while let Some(flag) = it.next() {
                match *flag {
                    "--user" => {
                        user = it
                            .next()
                            .ok_or_else(|| anyhow::anyhow!("--user needs a name"))?
                            .to_string()
                    }
                    "--stdin" => {}
                    other => anyhow::bail!("Unknown flag {}\n\n{}", other, USAGE),
                }
            }
            if user != ADMIN_USER && !auth.user_exists(&user).await? {
                anyhow::bail!("No user named '{}'", user);
            }
            let stdin = flags.contains(&"--stdin");
            let password = new_password(stdin)?;
            auth.set_password(&user, &password).await?;
            store
                .append_event(
                    "PasswordReset",
                    serde_json::json!({"username": user, "actor": "local-admin"}),
                )
                .await?;
            if user == ADMIN_USER {
                let _ = std::fs::remove_file(initial_password_path(config));
            }
            if stdin {
                println!(
                    "Password for '{}' updated. Their sessions were signed out.",
                    user
                );
            } else {
                println!("New password for '{}': {}", user, password);
                println!("Their sessions were signed out.");
            }
            Ok(())
        }
        ["clear-access", "--user", name] => {
            if !auth.clear_user_rules(name).await? {
                anyhow::bail!("No user named '{}'", name);
            }
            store
                .append_event(
                    "UserAccessRulesCleared",
                    serde_json::json!({"username": name, "actor": "local-admin"}),
                )
                .await?;
            println!(
                "'{}' can sign in from any address again, with no session limit.",
                name
            );
            Ok(())
        }
        ["create-user", flags @ ..] => {
            let (name, role) = name_and_role(flags, Some(Role::Viewer))?;
            let stdin = flags.contains(&"--stdin");
            let password = new_password(stdin)?;
            let user = auth
                .create_user(&name, &password, role)
                .await?
                .map_err(|e| anyhow::anyhow!("{}", e))?;
            store
                .append_event(
                    "UserCreated",
                    serde_json::json!({"username": user.username, "role": role.as_str(),
                                       "actor": "local-admin"}),
                )
                .await?;
            if stdin {
                println!("Created '{}' ({}).", user.username, role.as_str());
            } else {
                println!(
                    "Created '{}' ({}). Password: {}",
                    user.username,
                    role.as_str(),
                    password
                );
            }
            Ok(())
        }
        ["set-role", flags @ ..] => {
            let (name, role) = name_and_role(flags, None)?;
            let before = auth
                .user(&name)
                .await?
                .ok_or_else(|| anyhow::anyhow!("No user named '{}'", name))?;
            auth.set_role(&name, role)
                .await?
                .map_err(|e| anyhow::anyhow!("{}", e))?;
            store
                .append_event(
                    "UserRoleChanged",
                    serde_json::json!({"username": name, "from": before.role.as_str(),
                                       "to": role.as_str(), "actor": "local-admin"}),
                )
                .await?;
            println!("'{}' is now {}.", name, role.as_str());
            Ok(())
        }
        ["unhide-app", "--project", id] => {
            // The way back when a hide password is lost; needs the project id
            // (`aegis list` shows it).
            id.parse::<aegis_types::ProjectId>()
                .map_err(|e| anyhow::anyhow!("Invalid project id: {}", e))?;
            auth.remove_app_lock(id).await?;
            store
                .append_event(
                    "AppUnhidden",
                    serde_json::json!({"project_id": id, "actor": "local-admin"}),
                )
                .await?;
            println!("App {} is no longer hidden.", id);
            Ok(())
        }
        ["list-users"] => {
            for user in auth.list_users().await? {
                println!(
                    "{:<24} {:<9} created {}",
                    user.username,
                    user.role.as_str(),
                    user.created_at
                );
            }
            Ok(())
        }
        ["create-token", flags @ ..] => {
            let mut name = None;
            let mut scope = TokenScope::Deploy;
            let mut it = flags.iter();
            while let Some(flag) = it.next() {
                match *flag {
                    "--name" => name = it.next().map(|s| s.to_string()),
                    "--scope" => {
                        scope = it
                            .next()
                            .and_then(|s| TokenScope::parse(s))
                            .ok_or_else(|| anyhow::anyhow!("--scope must be read or deploy"))?
                    }
                    other => anyhow::bail!("Unknown flag {}\n\n{}", other, USAGE),
                }
            }
            let name = name.ok_or_else(|| anyhow::anyhow!("--name is required"))?;
            let created = auth.create_token(&name, scope).await?;
            store
                .append_event(
                    "ApiTokenCreated",
                    serde_json::json!({"token_id": created.info.id, "name": name,
                                       "scope": scope.as_str(), "actor": "local-admin"}),
                )
                .await?;
            // Only the token on stdout, so scripts can capture it.
            println!("{}", created.token);
            Ok(())
        }
        ["backup", flags @ ..] => admin_backup(config, &store, flags).await,
        _ => anyhow::bail!("Unknown admin command\n\n{}", USAGE),
    }
}

/// `admin backup`: the same archive as the dashboard's, made from the CLI.
/// VACUUM INTO gives a consistent snapshot even while the daemon runs.
async fn admin_backup(
    config: &Config,
    store: &EventStore,
    flags: &[&str],
) -> Result<(), anyhow::Error> {
    let mut include_releases = true;
    let mut out = None;
    let mut it = flags.iter();
    while let Some(flag) = it.next() {
        match *flag {
            "--no-releases" => include_releases = false,
            "--out" => {
                let path = it
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--out needs a path"))?;
                out = Some(PathBuf::from(path));
            }
            other => anyhow::bail!("Unknown flag {}\n\n{}", other, USAGE),
        }
    }
    let created = cli_backup(config, store, include_releases, out, "cli").await?;
    eprintln!(
        "Backup created ({} files, {} bytes{}).",
        created.file_count,
        created.size,
        if include_releases {
            ""
        } else {
            ", without releases"
        }
    );
    // Only the path on stdout, so scripts can capture it.
    println!("{}", created.path.display());
    Ok(())
}

pub(crate) struct CliBackup {
    pub path: PathBuf,
    pub size: u64,
    pub file_count: usize,
}

/// Makes a backup from the command line (`admin backup`, and the
/// pre-update backup of `self-update`), records it, and applies retention
/// to the backups directory. `trigger` goes into the events.
pub(crate) async fn cli_backup(
    config: &Config,
    store: &EventStore,
    include_releases: bool,
    out: Option<PathBuf>,
    trigger: &str,
) -> Result<CliBackup, anyhow::Error> {
    let data_dir = config.daemon.resolved_data_dir();
    let dir = backup::backups_dir(&data_dir);
    let path = match out {
        Some(path) => path,
        None => {
            backup::create_private_dir(&dir)?;
            dir.join(backup::new_backup_name(chrono::Utc::now()))
        }
    };
    let created = backup::create_backup_file(
        store.pool(),
        &data_dir,
        &path,
        include_releases,
        DAEMON_VERSION,
    )
    .await;
    let manifest = match created {
        Ok(manifest) => manifest,
        Err(e) => {
            store
                .append_event(
                    "BackupFailed",
                    serde_json::json!({"trigger": trigger, "include_releases": include_releases,
                                       "error": format!("{:#}", e), "actor": "local-admin"}),
                )
                .await?;
            return Err(e);
        }
    };
    // Run as root (sudo), the archive would be root's: give it (and the
    // directory, if this created it) to the data directory's owner, so the
    // daemon can list, download and rotate it.
    if path.parent() == Some(dir.as_path()) {
        give_to_data_dir_owner(&data_dir, &[&dir, &path]);
    }
    let size = std::fs::metadata(&path)?.len();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    store
        .append_event(
            "BackupCreated",
            serde_json::json!({"name": name, "size_bytes": size,
                               "includes_releases": include_releases,
                               "file_count": manifest.file_count(),
                               "trigger": trigger, "actor": "local-admin"}),
        )
        .await?;
    // Retention applies to the backups directory only.
    if path.parent() == Some(dir.as_path()) {
        for removed in backup::apply_retention(&dir, config.backup.keep)? {
            store
                .append_event(
                    "BackupDeleted",
                    serde_json::json!({"name": removed, "reason": "retention",
                                       "actor": "local-admin"}),
                )
                .await?;
        }
    }
    Ok(CliBackup {
        path,
        size,
        file_count: manifest.file_count(),
    })
}

/// Best effort: chown `paths` to the owner of `data_dir` (only root can,
/// and only root needs to).
#[cfg(unix)]
fn give_to_data_dir_owner(data_dir: &Path, paths: &[&Path]) {
    use std::os::unix::fs::MetadataExt;
    let Ok(owner) = std::fs::metadata(data_dir) else {
        return;
    };
    for path in paths {
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        if meta.uid() != owner.uid() || meta.gid() != owner.gid() {
            let _ = std::os::unix::fs::chown(path, Some(owner.uid()), Some(owner.gid()));
        }
    }
}

#[cfg(not(unix))]
fn give_to_data_dir_owner(_data_dir: &Path, _paths: &[&Path]) {}

/// `self-update`'s pre-update backup (without releases, like the
/// dashboard's): opens the database, which works while the daemon runs.
/// Returns the archive's file name, or `None` when there is no database
/// yet (nothing to back up).
pub(crate) async fn pre_update_backup(config: &Config) -> Result<Option<String>, anyhow::Error> {
    if !config.daemon.database_path.exists() {
        return Ok(None);
    }
    let pool = open_database(config).await?;
    let created = cli_backup(
        config,
        &EventStore::new(pool.clone()),
        false,
        None,
        "update",
    )
    .await;
    pool.close().await;
    // Run as root, SQLite may have created journal files the daemon's user
    // couldn't open afterwards.
    let db = config.daemon.database_path.display().to_string();
    let files: Vec<PathBuf> = ["", "-wal", "-shm", "-journal"]
        .iter()
        .map(|suffix| PathBuf::from(format!("{}{}", db, suffix)))
        .collect();
    give_to_data_dir_owner(
        &config.daemon.resolved_data_dir(),
        &files.iter().map(PathBuf::as_path).collect::<Vec<_>>(),
    );
    Ok(created?
        .path
        .file_name()
        .map(|n| n.to_string_lossy().to_string()))
}

/// Is something listening on `host:port`? (A running daemon, most likely.)
fn port_in_use(host: &str, port: u16) -> Option<SocketAddr> {
    use std::net::ToSocketAddrs;
    (host, port)
        .to_socket_addrs()
        .ok()?
        .find(|addr| std::net::TcpStream::connect_timeout(addr, Duration::from_millis(500)).is_ok())
}

/// `admin restore`: offline only. Refuses while a daemon runs (it holds the
/// data directory lock, and its ports answer), then verifies and restores.
fn admin_restore(config: &Config, flags: &[&str]) -> Result<(), anyhow::Error> {
    let mut archive = None;
    let mut force = false;
    for flag in flags {
        match *flag {
            "--force" => force = true,
            other if other.starts_with("--") => {
                anyhow::bail!("Unknown flag {}\n\n{}", other, USAGE)
            }
            path if archive.is_none() => archive = Some(PathBuf::from(path)),
            other => anyhow::bail!("Unexpected argument {}\n\n{}", other, USAGE),
        }
    }
    let archive = archive.ok_or_else(|| anyhow::anyhow!("Which backup?\n\n{}", USAGE))?;
    if !archive.is_file() {
        anyhow::bail!("{} is not a file", archive.display());
    }
    let report = restore_offline(config, &archive, force)?;
    let m = &report.manifest;
    println!(
        "Restored the backup from {} (Aegis {}, {} files{}).",
        m.created_at,
        m.aegis_version,
        m.file_count(),
        if m.includes_releases {
            ""
        } else {
            ", without releases"
        }
    );
    println!("Restored: {}", report.restored.join(", "));
    println!(
        "The previous files are in {}; delete it once the daemon runs fine.",
        report.moved_aside.display()
    );
    println!("Start the daemon again (e.g. `sudo systemctl start aegis`).");
    Ok(())
}

fn restore_offline(
    config: &Config,
    archive: &Path,
    force: bool,
) -> Result<backup::RestoreReport, anyhow::Error> {
    let data_dir = config.daemon.resolved_data_dir();
    // Held for the whole restore, so the daemon can't start halfway through.
    let _lock = backup::DataDirLock::acquire(&data_dir)
        .map_err(|e| anyhow::anyhow!("{}. Stop it first (e.g. `sudo systemctl stop aegis`).", e))?;
    let mut ports = vec![(config.daemon.host.as_str(), config.daemon.port)];
    if config.web.enabled {
        ports.push((config.web.host.as_str(), config.web.port));
    }
    for (host, port) in ports {
        if let Some(addr) = port_in_use(host, port) {
            anyhow::bail!(
                "Something is listening on {} (a daemon port). Stop the daemon before restoring \
                 (e.g. `sudo systemctl stop aegis`).",
                addr
            );
        }
    }
    backup::restore(
        archive,
        &backup::RestoreTarget {
            data_dir,
            database_path: config.daemon.database_path.clone(),
        },
        &backup::RestoreOptions {
            force,
            aegis_version: DAEMON_VERSION.to_string(),
            latest_schema_version: EventStore::latest_schema_version(),
        },
    )
}

/// A password from stdin, or a random one.
fn new_password(stdin: bool) -> Result<String, anyhow::Error> {
    if stdin {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_string());
    }
    let mut bytes = [0u8; 18];
    use rand_core::RngCore;
    rand_core::OsRng.fill_bytes(&mut bytes);
    Ok(bytes.iter().map(|b| format!("{:02x}", b)).collect())
}

/// Parses `--name NAME --role ROLE` (ignoring `--stdin`).
fn name_and_role(
    flags: &[&str],
    default_role: Option<Role>,
) -> Result<(String, Role), anyhow::Error> {
    let mut name = None;
    let mut role = default_role;
    let mut it = flags.iter();
    while let Some(flag) = it.next() {
        match *flag {
            "--name" => name = it.next().map(|s| s.to_string()),
            "--role" => {
                role =
                    Some(it.next().and_then(|s| Role::parse(s)).ok_or_else(|| {
                        anyhow::anyhow!("--role must be viewer, deployer or admin")
                    })?)
            }
            "--stdin" => {}
            other => anyhow::bail!("Unknown flag {}\n\n{}", other, USAGE),
        }
    }
    let name = name.ok_or_else(|| anyhow::anyhow!("--name is required"))?;
    let role = role.ok_or_else(|| anyhow::anyhow!("--role is required"))?;
    Ok((name, role))
}

/// How `run_daemon` ended.
#[derive(Debug, PartialEq, Eq)]
enum Exit {
    Stopped,
    /// A new binary was installed; start it.
    Restart,
}

async fn run_daemon(config: Config, config_path: &str) -> Result<Exit, anyhow::Error> {
    // 2. Initialize logs
    aegis_logs::init_logging(&config.daemon.log_level);
    tracing::info!("Aegis Daemon v{} starting up...", DAEMON_VERSION);

    // One daemon per data directory. The lock also keeps offline restores
    // (`admin restore`) out while the daemon runs.
    let data_dir = config.daemon.resolved_data_dir();
    let _data_dir_lock = backup::DataDirLock::acquire(&data_dir)?;

    // 3. Connect to Database
    let pool = open_database(&config).await?;
    let auth = auth_store(&config, pool.clone())?;
    let event_store = EventStore::new(pool);

    // 4. Control plane: rebuilds state from history and runs deployments.
    let mut settings = ControlSettings::new(data_dir.clone());
    settings.max_retained_versions = config.daemon.max_retained_versions;
    settings.max_parallel_deployments = config.daemon.max_parallel_deployments.max(1);
    settings.resources = resource_mode(&config.resources);
    settings.sample_interval = Duration::from_secs(config.resources.sample_interval_secs);
    settings.metrics_retention = Duration::from_secs(config.resources.retention_days * 86400);
    settings.backup = backup::BackupSettings {
        keep: config.backup.keep,
        include_releases: config.backup.include_releases,
        aegis_version: DAEMON_VERSION.to_string(),
    };
    for dir in &config.apps.env_file_dirs {
        if !dir.is_dir() {
            tracing::warn!(dir = %dir.display(), "apps.env_file_dirs: not a directory; no env file can be read from it");
        }
    }
    settings.env_file_dirs = config.apps.env_file_dirs.clone();
    for dir in &config.apps.import_dirs {
        if !dir.is_dir() {
            tracing::warn!(dir = %dir.display(), "apps.import_dirs: not a directory; nothing can be scanned there");
        }
    }
    settings.import_dirs = config.apps.import_dirs.clone();
    settings.update_check_interval = config.apps.update_check_interval();
    if let Some(file) = &config.git.known_hosts_file {
        if let Err(e) = std::fs::metadata(file) {
            tracing::warn!(file = %file.display(), error = %e, "git.known_hosts_file can't be read; clones with a deploy key will fail until it can");
        }
    }
    settings.known_hosts_file = config.git.known_hosts_file.clone();
    let control = ControlPlane::new(event_store.clone(), ProcessSupervisor::new(), settings)
        .await
        .map_err(|e| anyhow::anyhow!("{}", e))?;

    // 5. Plugins, including notifications.
    let mut plugin_manager = PluginManager::new();
    plugin_manager.register(Arc::new(DemoPlugin));
    if let Some(url) = &config.notifications.slack_webhook_url {
        let names = control.clone();
        plugin_manager.register(Arc::new(aegis_notifications::SlackPlugin::with_names(
            url.clone(),
            Arc::new(move |id: &str| {
                id.parse()
                    .ok()
                    .and_then(|id| names.projection().get_project(&id))
                    .map(|p| p.name)
            }),
        )));
    }
    plugin_manager.initialize_all().await?;
    plugin_manager.start_event_loop(event_store.subscribe());
    let plugin_manager = Arc::new(plugin_manager);
    control.start();
    let caps = control.resource_capabilities();
    tracing::info!(
        backend = caps.backend.as_str(),
        cpu = caps.cpu,
        memory = caps.memory,
        reason = caps.reason.as_deref().unwrap_or(""),
        "Resource limits"
    );
    tracing::info!(data_dir = %data_dir.display(), "Control plane ready");

    // Update checks (GitHub releases) and self-update.
    let updates = aegis_update::UpdateManager::new(
        self_update::settings(&config, config_path),
        Arc::new(aegis_web::update::ControlUpdateHooks(control.clone())),
    );
    updates.on_boot().await;
    updates.spawn_periodic();
    let mut restart_rx = updates.restart_requested();
    if config.backup.enabled {
        let schedule = match config.backup.daily_time() {
            Some((hour, minute)) => backup::BackupSchedule::DailyAt(hour, minute),
            None => backup::BackupSchedule::Every(Duration::from_secs(
                config.backup.interval_hours * 3600,
            )),
        };
        tracing::info!(
            ?schedule,
            keep = config.backup.keep,
            "Scheduled backups enabled"
        );
        control.spawn_backup_scheduler(schedule);
    }

    // 6. Scheduler: restore persisted schedules, then follow new ones.
    let scheduler = Arc::new(aegis_scheduler::SchedulerEngine::new());
    for event in event_store.get_events().await? {
        if matches!(
            event.event_type.as_str(),
            "ScheduleConfigured" | "ProjectDeleted"
        ) {
            apply_schedule(&scheduler, &event);
        }
    }
    let mut schedule_rx = event_store.subscribe();
    let scheduler_for_events = scheduler.clone();
    tokio::spawn(async move {
        loop {
            match schedule_rx.recv().await {
                Ok(event)
                    if matches!(
                        event.event_type.as_str(),
                        "ScheduleConfigured" | "ProjectDeleted"
                    ) =>
                {
                    apply_schedule(&scheduler_for_events, &event)
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    // Scheduled deployments are published on their own bus; persist them so
    // the control plane picks them up like any other queued deployment.
    let sched_bus = aegis_event_bus::EventBus::new();
    let mut sched_rx = sched_bus.subscribe();
    let control_for_sched = control.clone();
    tokio::spawn(async move {
        while let Ok(event) = sched_rx.recv().await {
            let payload = serde_json::from_str(&event.payload_json).unwrap_or_default();
            if let Err(e) = control_for_sched.record(&event.event_type, payload).await {
                tracing::error!(error = %e, "Failed to record scheduled deployment");
            }
        }
    });
    scheduler.start_scheduler_loop(sched_bus);

    // 7. Reverse proxy: routes are rebuilt from recorded domains and ports
    // before the apps come back, so recovered apps are reachable at once.
    let (proxy_shutdown, proxy_shutdown_rx) = tokio::sync::watch::channel(false);
    let mut proxy_tasks = Vec::new();
    if config.proxy.enabled {
        let (http, https) = bind_proxy(&config).await?;
        let mut ingress_config = aegis_ingress::IngressConfig::new(data_dir.join("certs"));
        ingress_config.host = config.proxy.host.clone();
        ingress_config.http_port = config.proxy.http_port;
        ingress_config.https_port = config.proxy.https_port;
        ingress_config.upstream_timeout =
            std::time::Duration::from_secs(config.proxy.response_timeout_secs);
        ingress_config.connect_timeout =
            std::time::Duration::from_secs(config.proxy.connect_timeout_secs);
        ingress_config.trusted_proxies = config.proxy.trusted_proxy_ranges()?;
        let exposed = config.proxy.non_loopback_trusted_proxies();
        if !exposed.is_empty() {
            tracing::warn!(
                ranges = %exposed.join(", "),
                "proxy.trusted_proxies includes non-loopback addresses; anyone who can connect \
                 to the proxy from them can set X-Forwarded-Proto and X-Forwarded-Host"
            );
        }
        if config.proxy.acme.enabled {
            ingress_config.acme = Some(aegis_ingress::AcmeSettings {
                email: config.proxy.acme.email.clone(),
                directory_url: config.proxy.acme.resolved_directory_url(),
            });
        }
        let ingress = aegis_ingress::Ingress::new(ingress_config);
        if let Some((domain, route)) = dashboard_route(&config) {
            ingress.set_dashboard(&domain, route, config.web.port);
        }
        control.set_ingress(ingress.clone());
        let stop = |rx: &tokio::sync::watch::Receiver<bool>| {
            let mut rx = rx.clone();
            async move {
                let _ = rx.wait_for(|stopping| *stopping).await;
            }
        };
        proxy_tasks.push(tokio::spawn(
            ingress.clone().serve_http(http, stop(&proxy_shutdown_rx)),
        ));
        proxy_tasks.push(tokio::spawn(
            ingress.clone().serve_https(https, stop(&proxy_shutdown_rx)),
        ));
        let maintenance = ingress.clone();
        let maintenance_stop = stop(&proxy_shutdown_rx);
        tokio::spawn(async move { maintenance.run_maintenance(maintenance_stop).await });
        tracing::info!(proxy = %describe_proxy(&config), "Reverse proxy listening");
    }

    // 8. Bring back the apps that were running before the daemon stopped.
    let restored = control.recover().await;
    tracing::info!(restored, "Recovered app processes");

    // 9. HTTP API (optional; authenticated; public only with TLS)
    let (web_shutdown, web_shutdown_rx) = tokio::sync::watch::channel(false);
    let mut web_url = None;
    let web_task = if config.web.enabled {
        prepare_admin_account(&config, &auth).await?;
        let listener = tokio::net::TcpListener::bind((config.web.host.as_str(), config.web.port))
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "Cannot listen on {}:{} for the HTTP API: {}",
                    config.web.host,
                    config.web.port,
                    e
                )
            })?;
        let local = listener.local_addr()?;
        let scheme = if config.web.tls.enabled() {
            "https"
        } else {
            "http"
        };
        let url = format!("{}://{}", scheme, local);
        tracing::info!(url = %url, "HTTP API listening");
        web_url = Some(url);

        // Expired sessions are rejected on use; this just keeps the table small.
        let purge_auth = auth.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(3600));
            loop {
                tick.tick().await;
                if let Err(e) = purge_auth.purge_expired_sessions().await {
                    tracing::warn!(error = %e, "Failed to purge expired sessions");
                }
            }
        });

        let state = aegis_web::AppState::new(
            control.clone(),
            auth.clone(),
            web_settings(&config),
            DAEMON_VERSION.to_string(),
            web_shutdown_rx.clone(),
        )
        .with_updates(updates.clone());
        aegis_web::storage::spawn_storage_janitor(state.clone());
        let mut stop = web_shutdown_rx;
        let shutdown = async move {
            let _ = stop.wait_for(|stopping| *stopping).await;
        };
        Some(
            match (&config.web.tls.cert_path, &config.web.tls.key_path) {
                (Some(cert), Some(key)) => {
                    let tls = aegis_web::tls::server_config(
                        cert.clone(),
                        key.clone(),
                        Duration::from_secs(60),
                    )?;
                    tokio::spawn(aegis_web::tls::serve_tls(listener, state, tls, shutdown))
                }
                _ => tokio::spawn(aegis_web::serve(listener, state, shutdown)),
            },
        )
    } else {
        None
    };

    // 10. gRPC server
    // Loopback only (enforced by DaemonConfig::validate): it is unauthenticated.
    let addr: SocketAddr =
        tokio::net::lookup_host((config.daemon.host.as_str(), config.daemon.port))
            .await?
            .next()
            .ok_or_else(|| anyhow::anyhow!("Cannot resolve daemon.host {}", config.daemon.host))?;
    tracing::info!(grpc_bind = %addr, "Starting gRPC service server");
    let service = DaemonService {
        control: control.clone(),
        plugin_manager,
        web_url,
    };
    let mut exit = Exit::Stopped;
    Server::builder()
        .add_service(AegisDaemonServer::new(service))
        .serve_with_shutdown(addr, async {
            tokio::select! {
                _ = shutdown_signal() => {
                    tracing::info!("Received shutdown signal. Gracefully shutting down Aegis Daemon...");
                }
                _ = restart_rx.wait_for(|restart| *restart) => {
                    tracing::info!("Update installed. Shutting down to start the new version...");
                    exit = Exit::Restart;
                }
            }
        })
        .await?;

    // 11. Stop the HTTP API (ends open event/log streams), then the apps;
    // apps are restarted on the next boot.
    let _ = web_shutdown.send(true);
    let _ = proxy_shutdown.send(true);
    for task in proxy_tasks {
        let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
    }
    if let Some(task) = web_task {
        match tokio::time::timeout(Duration::from_secs(10), task).await {
            Ok(Ok(Err(e))) => tracing::warn!(error = %e, "HTTP API stopped with an error"),
            Err(_) => tracing::warn!("HTTP API did not stop within 5s"),
            _ => {}
        }
    }
    control.shutdown().await;
    tracing::info!("Aegis Daemon stopped");
    Ok(exit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aegis_api::aegis::aegis_daemon_server::AegisDaemon;
    use aegis_api::aegis::{
        DeployRequest, EmitEventRequest, ListProjectsRequest, RegisterProjectRequest,
        StatusRequest, StreamEventsRequest,
    };
    use tokio_stream::StreamExt;
    use tonic::Request;

    async fn create_test_service(data_dir: &std::path::Path) -> DaemonService {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        EventStore::initialize_db(&pool).await.unwrap();
        let event_store = EventStore::new(pool);

        let mut plugin_manager = PluginManager::new();
        plugin_manager.register(Arc::new(DemoPlugin));

        let mut settings = ControlSettings::new(data_dir.to_path_buf());
        // Keep background samples (and their alerts) out of these tests.
        settings.sample_interval = Duration::from_secs(3600);
        let control = ControlPlane::new(event_store, ProcessSupervisor::new(), settings)
            .await
            .unwrap();
        control.start();
        DaemonService {
            control,
            plugin_manager: Arc::new(plugin_manager),
            web_url: None,
        }
    }

    #[tokio::test]
    async fn test_daemon_service_grpc_handlers() {
        let dir = tempfile::TempDir::new().unwrap();
        let service = create_test_service(dir.path()).await;

        // 1. Test get_status
        let status_res = service
            .get_status(Request::new(StatusRequest {}))
            .await
            .unwrap()
            .into_inner();
        assert!(status_res.initialized);
        assert_eq!(status_res.event_count, 0);
        assert_eq!(status_res.loaded_plugins, vec!["demo-system-plugin"]);
        assert_eq!(status_res.version, DAEMON_VERSION);

        // 2. Test emit_event invalid json
        let invalid_req = Request::new(EmitEventRequest {
            event_type: "TestEvent".to_string(),
            payload_json: "{ bad }".to_string(),
        });
        assert!(service.emit_event(invalid_req).await.is_err());

        // 3. Test emit_event valid
        let valid_req = Request::new(EmitEventRequest {
            event_type: "TestEvent".to_string(),
            payload_json: r#"{"foo":"bar"}"#.to_string(),
        });
        let emit_res = service.emit_event(valid_req).await.unwrap().into_inner();
        assert!(emit_res.success);
        assert!(!emit_res.event_id.is_empty());

        // 4. Verify event count updated
        let status_res2 = service
            .get_status(Request::new(StatusRequest {}))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(status_res2.event_count, 1);

        // 5. Test stream_events
        let mut stream = service
            .stream_events(Request::new(StreamEventsRequest {}))
            .await
            .unwrap()
            .into_inner();
        let emit_req = Request::new(EmitEventRequest {
            event_type: "StreamedEvent".to_string(),
            payload_json: r#"{"num":42}"#.to_string(),
        });
        service.emit_event(emit_req).await.unwrap();
        let streamed_msg = stream.next().await.unwrap().unwrap();
        assert_eq!(streamed_msg.event_type, "StreamedEvent");
        assert!(streamed_msg.payload_json.contains("42"));
    }

    #[tokio::test]
    async fn self_update_takes_a_pre_update_backup() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = Config::default();
        config.daemon.database_path = dir.path().join("aegis.db");
        config.daemon.data_dir = Some(dir.path().join("data"));
        let data_dir = config.daemon.resolved_data_dir();
        // No database yet: nothing to back up, and no database is created.
        assert_eq!(pre_update_backup(&config).await.unwrap(), None);
        assert!(!config.daemon.database_path.exists());

        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(data_dir.join("secrets.key"), [7u8; 32]).unwrap();
        let pool = open_database(&config).await.unwrap();
        pool.close().await;
        let name = pre_update_backup(&config).await.unwrap().unwrap();
        let backups = backup::list_backups(&backup::backups_dir(&data_dir)).unwrap();
        assert_eq!(backups.len(), 1);
        assert_eq!(backups[0].name, name);
        assert!(!backups[0].includes_releases);
        // Recorded like the dashboard's pre-update backup.
        let pool = open_database(&config).await.unwrap();
        let events = EventStore::new(pool.clone()).get_events().await.unwrap();
        let created = events
            .iter()
            .find(|e| e.event_type == "BackupCreated")
            .unwrap();
        assert!(created.payload_json.contains("\"trigger\":\"update\""));
        pool.close().await;
        // Private, whoever runs it (root's archive is then given to the
        // data directory's owner).
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let dir = backup::backups_dir(&data_dir);
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&dir.join(&name)), 0o600);
            let owner = std::fs::metadata(&data_dir).unwrap().uid();
            assert_eq!(std::fs::metadata(dir.join(&name)).unwrap().uid(), owner);
        }
    }

    #[test]
    fn config_lookup_order() {
        let dir = tempfile::TempDir::new().unwrap();
        let system = dir.path().join("etc-aegis.toml");
        let local = dir.path().join("aegis.toml");
        let env = |s: &str| Some(s.to_string());
        let path = |p: &Path| p.display().to_string();
        // AEGIS_CONFIG wins, silently.
        std::fs::write(&system, "[daemon]\n").unwrap();
        std::fs::write(&local, "[daemon]\nport = 1\n").unwrap();
        assert_eq!(
            resolve_config_path(env("/srv/a.toml"), &local, &system),
            ("/srv/a.toml".to_string(), None)
        );
        // The server's configuration wins over a stale ./aegis.toml with a
        // [daemon] section, with a warning naming both.
        let (chosen, warning) = resolve_config_path(None, &local, &system);
        assert_eq!(chosen, path(&system));
        let warning = warning.unwrap();
        assert!(warning.contains(&path(&system)), "{warning}");
        assert!(warning.contains(&path(&local)), "{warning}");
        assert!(warning.contains("ignored"), "{warning}");
        assert_eq!(
            resolve_config_path(env(" "), &local, &system).0,
            path(&system)
        );
        // A project's aegis.toml (no [daemon]) is no reason to warn.
        std::fs::write(&local, "[project]\nname = \"x\"\n").unwrap();
        assert_eq!(
            resolve_config_path(None, &local, &system),
            (path(&system), None)
        );
        // Development (no server configuration): ./aegis.toml, present or
        // not (defaults when missing).
        std::fs::remove_file(&system).unwrap();
        assert_eq!(
            resolve_config_path(None, &local, &system),
            (path(&local), None)
        );
        std::fs::remove_file(&local).unwrap();
        assert_eq!(
            resolve_config_path(None, &local, &system),
            (path(&local), None)
        );
    }

    #[tokio::test]
    async fn admin_backup_and_offline_restore() {
        let dir = tempfile::TempDir::new().unwrap();
        let free_port = || {
            std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port()
        };
        let mut config = Config::default();
        config.daemon.database_path = dir.path().join("db").join("aegis.db");
        config.daemon.data_dir = Some(dir.path().join("data"));
        config.daemon.port = free_port();
        let data_dir = config.daemon.resolved_data_dir();
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(data_dir.join("secrets.key"), [7u8; 32]).unwrap();

        let pool = open_database(&config).await.unwrap();
        let store = EventStore::new(pool.clone());
        store
            .append_event("Before", serde_json::json!({}))
            .await
            .unwrap();
        admin_backup(&config, &store, &["--no-releases"])
            .await
            .unwrap();
        let backups = backup::list_backups(&backup::backups_dir(&data_dir)).unwrap();
        assert_eq!(backups.len(), 1);
        assert!(!backups[0].includes_releases);
        let archive = backups[0].path.clone();
        store
            .append_event("After", serde_json::json!({}))
            .await
            .unwrap();
        drop(store);
        pool.close().await;
        std::fs::write(data_dir.join("secrets.key"), [9u8; 32]).unwrap();

        // Refused while a daemon holds the data directory...
        let lock = backup::DataDirLock::acquire(&data_dir).unwrap();
        let err = restore_offline(&config, &archive, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Stop it first"), "{err}");
        drop(lock);
        // ...or its port answers.
        let listener = std::net::TcpListener::bind(("127.0.0.1", config.daemon.port)).unwrap();
        let err = restore_offline(&config, &archive, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("listening"), "{err}");
        drop(listener);

        let report = restore_offline(&config, &archive, false).unwrap();
        assert!(report.moved_aside.join("aegis.db").exists());
        assert_eq!(
            std::fs::read(data_dir.join("secrets.key")).unwrap(),
            [7u8; 32]
        );
        let pool = open_database(&config).await.unwrap();
        let types: Vec<String> = EventStore::new(pool.clone())
            .get_events()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.event_type)
            .collect();
        assert_eq!(types, vec!["Before"]);
        pool.close().await;
    }

    #[tokio::test]
    async fn test_register_and_deploy_validation() {
        let dir = tempfile::TempDir::new().unwrap();
        let service = create_test_service(dir.path()).await;

        let project = service
            .register_project(Request::new(RegisterProjectRequest {
                name: "api".into(),
                source_dir: dir.path().to_string_lossy().to_string(),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(project.name, "api");

        let listed = service
            .list_projects(Request::new(ListProjectsRequest {}))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(listed.projects.len(), 1);

        // Unknown projects and unsupported strategies map to proper status codes.
        let err = service
            .deploy(Request::new(DeployRequest {
                project: "nope".into(),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
        let err = service
            .deploy(Request::new(DeployRequest {
                project: "api".into(),
                strategy: "BlueGreen".into(),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }
}
