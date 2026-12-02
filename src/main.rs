mod mcp;
mod web;

use apm::{
    config::{load_dotenv, AppConfig},
    events::EventBus,
    Store,
};
use axum::{
    extract::{ConnectInfo, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use mcp::ApmServer;
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use std::{
    env,
    error::Error,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
};
use web::{ClientIp, IsSecureRequest, WebState};

#[derive(Clone)]
struct NetworkGuard {
    require_tls: bool,
    trust_proxy: bool,
    allowed_ips: Option<apm::config::IpAllowlist>,
}

async fn network_guard(
    State(guard): State<NetworkGuard>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    let is_health = path == "/healthz";
    let client_ip = resolve_client_ip(request.headers(), peer.ip(), guard.trust_proxy);
    let is_secure = is_tls_request(request.headers(), guard.trust_proxy);

    if !is_health {
        if let Some(ref allowlist) = guard.allowed_ips {
            if !allowlist.allows(client_ip) {
                return (
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({
                        "error": "access denied for this IP address"
                    })),
                )
                    .into_response();
            }
        }
        if guard.require_tls && !is_secure {
            let hint = if guard.trust_proxy {
                "TLS/HTTPS is required for all UI and MCP connections"
            } else {
                "TLS/HTTPS is required; serve behind a TLS reverse proxy and set APM_TRUST_PROXY=true"
            };
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "error": hint })),
            )
                .into_response();
        }
    }

    request.extensions_mut().insert(ClientIp(client_ip));
    request.extensions_mut().insert(IsSecureRequest(is_secure));

    let mut response = next.run(request).await;
    if guard.require_tls || is_secure {
        response.headers_mut().insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static("max-age=31536000; includeSubDomains"),
        );
    }
    response
}

#[derive(Clone)]
struct McpAuth {
    store: Arc<Mutex<Store>>,
    required: bool,
}

/// Require a valid `Authorization: Bearer` MCP token unless `APM_MCP_AUTH=false`.
async fn mcp_auth_guard(State(auth): State<McpAuth>, request: Request, next: Next) -> Response {
    if !auth.required {
        return next.run(request).await;
    }
    let Some(token) = bearer_token(request.headers()) else {
        return mcp_unauthorized();
    };
    let store = auth.store.clone();
    let result = tokio::task::spawn_blocking(move || {
        let store = store
            .lock()
            .map_err(|_| "database lock poisoned".to_owned())?;
        store
            .authenticate_mcp_token(&token)
            .map_err(|e| e.to_string())
    })
    .await;
    match result {
        Ok(Ok(true)) => next.run(request).await,
        Ok(Ok(false)) => mcp_unauthorized(),
        Ok(Err(error)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": error })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "token check failed" })),
        )
            .into_response(),
    }
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    Some(token.trim().to_owned())
}

fn mcp_unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        Json(serde_json::json!({
            "error": "a valid MCP bearer token is required"
        })),
    )
        .into_response()
}

/// Reject browser-initiated cross-origin requests on the MCP endpoint.
async fn mcp_origin_guard(request: Request, next: Next) -> Response {
    if request.headers().contains_key(header::ORIGIN) {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "browser Origin headers are not permitted on /mcp"
            })),
        )
            .into_response();
    }
    next.run(request).await
}

async fn healthz() -> impl IntoResponse {
    Json(serde_json::json!({ "status": "ok" }))
}

fn resolve_client_ip(headers: &HeaderMap, peer: IpAddr, trust_proxy: bool) -> IpAddr {
    if !trust_proxy {
        return peer;
    }
    if let Some(real_ip) = headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<IpAddr>().ok())
    {
        return real_ip;
    }
    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        if let Some(ip) = xff
            .split(',')
            .rev()
            .find_map(|part| part.trim().parse::<IpAddr>().ok())
        {
            return ip;
        }
    }
    peer
}

fn is_tls_request(headers: &HeaderMap, trust_proxy: bool) -> bool {
    if !trust_proxy {
        return false;
    }
    if let Some(proto) = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
    {
        if proto
            .split(',')
            .next_back()
            .map(str::trim)
            .is_some_and(|p| p.eq_ignore_ascii_case("https"))
        {
            return true;
        }
    }
    if let Some(ssl) = headers.get("x-forwarded-ssl").and_then(|v| v.to_str().ok()) {
        if ssl.trim().eq_ignore_ascii_case("on") {
            return true;
        }
    }
    if let Some(forwarded) = headers.get(header::FORWARDED).and_then(|v| v.to_str().ok()) {
        if forwarded
            .split(',')
            .next_back()
            .into_iter()
            .flat_map(|hop| hop.split(';'))
            .any(|param| {
                param.trim().split_once('=').is_some_and(|(k, v)| {
                    k.trim().eq_ignore_ascii_case("proto")
                        && v.trim().trim_matches('"').eq_ignore_ascii_case("https")
                })
            })
        {
            return true;
        }
    }
    false
}

fn resolve_db_arg(explicit: Option<&str>, config: &AppConfig) -> String {
    explicit
        .map(str::to_owned)
        .unwrap_or_else(|| config.db_path.to_string_lossy().into_owned())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            eprintln!("failed to listen for Ctrl-C signal: {error}");
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                eprintln!("failed to listen for SIGTERM signal: {error}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

fn print_usage() {
    eprintln!(
        "Usage:
  apm [serve]                                      Start the APM server using .env / environment variables
  apm healthcheck                                  Check local /healthz endpoint (used by Docker HEALTHCHECK)
  apm reset-admin [DATABASE_PATH]                  Reset the Web UI admin account and clear all sessions
  apm export-all [DATABASE_PATH]                   Export all non-deleted projects as JSON
  apm export-project PROJECT_PATH [DATABASE_PATH]  Export one project as JSON
  apm import FILE [DATABASE_PATH]                  Import projects from a JSON file
  apm archive PROJECT_PATH [DATABASE_PATH]         Archive a project
  apm unarchive PROJECT_PATH [DATABASE_PATH]       Restore an archived project
  apm soft-delete PROJECT_PATH [DATABASE_PATH]     Move a project to Trash
  apm restore PROJECT_PATH [DATABASE_PATH]         Restore a project from Trash
  apm hard-delete PROJECT_PATH [DATABASE_PATH]     Permanently delete a project
  apm release-task TASK_ID [DATABASE_PATH]         Force-release a claimed task
  apm set-commit-policy PROJECT_PATH (required|optional) [DATABASE_PATH]
  apm token-create NAME [DATABASE_PATH]            Create an MCP bearer token (printed once)
  apm token-list [DATABASE_PATH]                   List MCP bearer tokens
  apm token-revoke TOKEN_ID [DATABASE_PATH]        Revoke an MCP bearer token"
    );
}

fn print_token_created(store: &Store, name: &str) -> Result<(), Box<dyn Error>> {
    let (token, secret) = store.create_mcp_token(name)?;
    eprintln!(
        "Created MCP token {} (id {}). It will not be shown again:",
        token.name, token.id
    );
    println!("{secret}");
    Ok(())
}

fn print_token_list(store: &Store) -> Result<(), Box<dyn Error>> {
    let tokens = store.mcp_tokens()?;
    if tokens.is_empty() {
        println!("No MCP tokens. Create one with `apm token-create NAME`.");
        return Ok(());
    }
    println!(
        "{:<6} {:<24} {:<14} {:<22} LAST USED",
        "ID", "NAME", "PREFIX", "CREATED"
    );
    for token in tokens {
        println!(
            "{:<6} {:<24} {:<14} {:<22} {}",
            token.id,
            token.name,
            format!("{}…", token.prefix),
            token.created_at,
            token.last_used_at.as_deref().unwrap_or("never"),
        );
    }
    Ok(())
}

fn store_is_empty_of_tokens(store: &Mutex<Store>) -> bool {
    store
        .lock()
        .ok()
        .and_then(|store| store.mcp_token_count().ok())
        .is_some_and(|count| count == 0)
}

fn parse_token_id(value: &str) -> Result<i64, Box<dyn Error>> {
    value
        .parse::<i64>()
        .map_err(|_| "token id must be a number (see `apm token-list`)".into())
}

fn run_healthcheck(port: u16) -> Result<(), Box<dyn Error>> {
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, TcpStream},
        time::Duration,
    };
    let mut stream = TcpStream::connect_timeout(
        &SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
        Duration::from_secs(3),
    )?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    write!(
        stream,
        "GET /healthz HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )?;
    let mut buf = [0u8; 64];
    let n = stream.read(&mut buf)?;
    let head = std::str::from_utf8(&buf[..n]).unwrap_or("");
    if head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200") {
        Ok(())
    } else {
        Err(format!("healthcheck failed: {head}").into())
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let env_file = env::var("APM_ENV_FILE").unwrap_or_else(|_| ".env".to_owned());
    load_dotenv(&env_file)?;
    let config = AppConfig::from_env()?;

    let args: Vec<String> = env::args().skip(1).collect();
    match args.as_slice() {
        [flag] if matches!(flag.as_str(), "-h" | "--help" | "help") => {
            print_usage();
            return Ok(());
        }
        [cmd] if cmd == "healthcheck" => {
            run_healthcheck(config.port)?;
            return Ok(());
        }
        [cmd] if cmd == "reset-admin" => {
            let db = resolve_db_arg(None, &config);
            Store::open(&db)?.reset_admin()?;
            println!("Admin account and active sessions cleared for {db}. Visit the Web UI to create a new admin account.");
            return Ok(());
        }
        [cmd, db] if cmd == "reset-admin" => {
            Store::open(db)?.reset_admin()?;
            println!("Admin account and active sessions cleared for {db}. Visit the Web UI to create a new admin account.");
            return Ok(());
        }
        [cmd] if cmd == "export-all" => {
            let db = resolve_db_arg(None, &config);
            println!("{}", Store::open(&db)?.export_projects(None)?);
            return Ok(());
        }
        [cmd, db] if cmd == "export-all" => {
            println!("{}", Store::open(db)?.export_projects(None)?);
            return Ok(());
        }
        [cmd, project] if cmd == "export-project" => {
            let db = resolve_db_arg(None, &config);
            println!("{}", Store::open(&db)?.export_projects(Some(project))?);
            return Ok(());
        }
        [cmd, project, db] if cmd == "export-project" => {
            println!("{}", Store::open(db)?.export_projects(Some(project))?);
            return Ok(());
        }
        [cmd, file] if cmd == "import" => {
            let db = resolve_db_arg(None, &config);
            let document = std::fs::read_to_string(file)?;
            let imported = Store::open(&db)?.import_projects(&document)?;
            println!("Imported {} project(s).", imported.len());
            return Ok(());
        }
        [cmd, file, db] if cmd == "import" => {
            let document = std::fs::read_to_string(file)?;
            let imported = Store::open(db)?.import_projects(&document)?;
            println!("Imported {} project(s).", imported.len());
            return Ok(());
        }
        [cmd, project] if cmd == "archive" => {
            let db = resolve_db_arg(None, &config);
            Store::open(&db)?.archive(project)?;
            return Ok(());
        }
        [cmd, project, db] if cmd == "archive" => {
            Store::open(db)?.archive(project)?;
            return Ok(());
        }
        [cmd, project] if cmd == "unarchive" => {
            let db = resolve_db_arg(None, &config);
            Store::open(&db)?.unarchive(project)?;
            return Ok(());
        }
        [cmd, project, db] if cmd == "unarchive" => {
            Store::open(db)?.unarchive(project)?;
            return Ok(());
        }
        [cmd, project] if cmd == "soft-delete" => {
            let db = resolve_db_arg(None, &config);
            Store::open(&db)?.soft_delete_project(project)?;
            return Ok(());
        }
        [cmd, project, db] if cmd == "soft-delete" => {
            Store::open(db)?.soft_delete_project(project)?;
            return Ok(());
        }
        [cmd, project] if cmd == "restore" => {
            let db = resolve_db_arg(None, &config);
            Store::open(&db)?.restore_project(project)?;
            return Ok(());
        }
        [cmd, project, db] if cmd == "restore" => {
            Store::open(db)?.restore_project(project)?;
            return Ok(());
        }
        [cmd, project] if cmd == "hard-delete" => {
            let db = resolve_db_arg(None, &config);
            Store::open(&db)?.hard_delete_project(project)?;
            return Ok(());
        }
        [cmd, project, db] if cmd == "hard-delete" => {
            Store::open(db)?.hard_delete_project(project)?;
            return Ok(());
        }
        [cmd, task] if cmd == "release-task" => {
            let db = resolve_db_arg(None, &config);
            Store::open(&db)?.force_release_task(task)?;
            return Ok(());
        }
        [cmd, task, db] if cmd == "release-task" => {
            Store::open(db)?.force_release_task(task)?;
            return Ok(());
        }
        [cmd, project, policy] if cmd == "set-commit-policy" => {
            let required = parse_commit_policy(policy)?;
            let db = resolve_db_arg(None, &config);
            Store::open(&db)?.set_commit_requirement(project, required)?;
            return Ok(());
        }
        [cmd, project, policy, db] if cmd == "set-commit-policy" => {
            let required = parse_commit_policy(policy)?;
            Store::open(db)?.set_commit_requirement(project, required)?;
            return Ok(());
        }
        [cmd, name] if cmd == "token-create" => {
            let db = resolve_db_arg(None, &config);
            print_token_created(&Store::open(&db)?, name)?;
            return Ok(());
        }
        [cmd, name, db] if cmd == "token-create" => {
            print_token_created(&Store::open(db)?, name)?;
            return Ok(());
        }
        [cmd] if cmd == "token-list" => {
            let db = resolve_db_arg(None, &config);
            print_token_list(&Store::open(&db)?)?;
            return Ok(());
        }
        [cmd, db] if cmd == "token-list" => {
            print_token_list(&Store::open(db)?)?;
            return Ok(());
        }
        [cmd, id] if cmd == "token-revoke" => {
            let db = resolve_db_arg(None, &config);
            Store::open(&db)?.revoke_mcp_token(parse_token_id(id)?)?;
            return Ok(());
        }
        [cmd, id, db] if cmd == "token-revoke" => {
            Store::open(db)?.revoke_mcp_token(parse_token_id(id)?)?;
            return Ok(());
        }
        [] => {}
        [cmd] if cmd == "serve" => {}
        _ => {
            print_usage();
            return Err("invalid command or arguments".into());
        }
    }

    let store = Arc::new(Mutex::new(Store::open(&config.db_path)?));
    let events = EventBus::new();

    let mcp_server = ApmServer::new(
        store.clone(),
        events.clone(),
        config.allow_agent_list_projects,
    );
    let mut mcp_http_config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(11 * 1024 * 1024);
    mcp_http_config = if config.allowed_hosts.is_empty() {
        mcp_http_config.disable_allowed_hosts()
    } else {
        mcp_http_config.with_allowed_hosts(config.allowed_hosts.clone())
    };
    let mcp_service = StreamableHttpService::new(
        move || Ok(mcp_server.clone()),
        LocalSessionManager::default().into(),
        mcp_http_config,
    );
    let mcp_auth = McpAuth {
        store: store.clone(),
        required: config.mcp_auth,
    };
    let mcp_router = Router::new()
        .route_service("/mcp", mcp_service)
        .route_layer(middleware::from_fn_with_state(mcp_auth, mcp_auth_guard))
        .layer(middleware::from_fn(mcp_origin_guard));

    let mut app = Router::new()
        .route("/healthz", get(healthz))
        .merge(mcp_router);

    if config.web_ui {
        let web_state = WebState::new(
            store.clone(),
            events.clone(),
            config.require_tls,
            config.trust_proxy,
            config.allow_agent_list_projects,
            config.allowed_ips.is_some(),
            config.mcp_auth,
        );
        app = app.merge(web::router(web_state));
    }

    let guard = NetworkGuard {
        require_tls: config.require_tls,
        trust_proxy: config.trust_proxy,
        allowed_ips: config.allowed_ips.clone(),
    };
    let app = app.layer(middleware::from_fn_with_state(guard, network_guard));

    let addr = SocketAddr::new(config.bind, config.port);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    eprintln!(
        "APM server listening on http://{addr} (mcp=/mcp, mcp_auth={}, web_ui={}, require_tls={}, trust_proxy={}, list_projects={}, ip_allowlist={})",
        config.mcp_auth,
        config.web_ui,
        config.require_tls,
        config.trust_proxy,
        config.allow_agent_list_projects,
        config.allowed_ips.is_some()
    );
    if config.mcp_auth && store_is_empty_of_tokens(&store) {
        let how = if config.web_ui {
            "Create one in the Web UI (MCP endpoint dialog) or run `apm token-create NAME`."
        } else {
            "Run `apm token-create NAME` (in Docker: `docker exec apm apm token-create NAME`)."
        };
        eprintln!("No MCP tokens exist yet, so agents cannot connect. {how}");
    }
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    Ok(())
}

fn parse_commit_policy(value: &str) -> Result<bool, Box<dyn Error>> {
    match value {
        "required" => Ok(true),
        "optional" => Ok(false),
        _ => Err("commit policy must be required or optional".into()),
    }
}
