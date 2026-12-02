//! Embedded Web UI and authenticated JSON/SSE API.

use apm::{events::EventBus, normalize_project_path, Store};
use axum::{
    extract::{DefaultBodyLimit, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{get, post},
    Extension, Json, Router,
};
use futures_util::stream::{self, Stream};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    convert::Infallible,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const SESSION_COOKIE_NAME: &str = "apm_session";
const SESSION_TTL_SECS: i64 = 7 * 24 * 60 * 60;
const LOGIN_WINDOW: Duration = Duration::from_secs(5 * 60);
const MAX_LOGIN_ATTEMPTS: usize = 10;
const MAX_API_BODY_BYTES: usize = 11 * 1024 * 1024;

const INDEX_HTML: &str = include_str!("assets/index.html");
const STYLE_CSS: &str = include_str!("assets/style.css");
const APP_JS: &str = include_str!("assets/app.js");

/// Resolved client IP attached by the outer network middleware.
#[derive(Clone, Copy, Debug)]
pub struct ClientIp(pub IpAddr);

/// Whether the incoming request arrived over TLS (via trusted reverse proxy).
#[derive(Clone, Copy, Debug)]
pub struct IsSecureRequest(pub bool);

#[derive(Clone)]
pub struct WebState {
    pub store: Arc<Mutex<Store>>,
    pub events: EventBus,
    pub require_tls: bool,
    pub trust_proxy: bool,
    pub allow_agent_list_projects: bool,
    pub ip_allowlist_enabled: bool,
    pub mcp_auth_required: bool,
    rate_limiter: Arc<Mutex<HashMap<IpAddr, Vec<Instant>>>>,
}

impl WebState {
    pub fn new(
        store: Arc<Mutex<Store>>,
        events: EventBus,
        require_tls: bool,
        trust_proxy: bool,
        allow_agent_list_projects: bool,
        ip_allowlist_enabled: bool,
        mcp_auth_required: bool,
    ) -> Self {
        Self {
            store,
            events,
            require_tls,
            trust_proxy,
            allow_agent_list_projects,
            ip_allowlist_enabled,
            mcp_auth_required,
            rate_limiter: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn is_rate_limited(&self, ip: IpAddr) -> bool {
        let mut map = match self.rate_limiter.lock() {
            Ok(map) => map,
            Err(_) => return false,
        };
        let now = Instant::now();
        let entry = map.entry(ip).or_default();
        entry.retain(|ts| now.duration_since(*ts) < LOGIN_WINDOW);
        entry.len() >= MAX_LOGIN_ATTEMPTS
    }

    fn record_login_failure(&self, ip: IpAddr) {
        if let Ok(mut map) = self.rate_limiter.lock() {
            let now = Instant::now();
            let entry = map.entry(ip).or_default();
            entry.retain(|ts| now.duration_since(*ts) < LOGIN_WINDOW);
            entry.push(now);
            // Bound memory in case of distributed attempts.
            if map.len() > 4096 {
                map.retain(|_, v| {
                    v.retain(|ts| now.duration_since(*ts) < LOGIN_WINDOW);
                    !v.is_empty()
                });
            }
        }
    }

    fn clear_login_failures(&self, ip: IpAddr) {
        if let Ok(mut map) = self.rate_limiter.lock() {
            map.remove(&ip);
        }
    }
}

/// Build the Web UI router (only mounted when `APM_WEB_UI=true`).
pub fn router(state: WebState) -> Router {
    Router::new()
        .route("/", get(index_html))
        .route("/assets/style.css", get(style_css))
        .route("/assets/app.js", get(app_js))
        .route("/api/auth/status", get(auth_status))
        .route("/api/auth/setup", post(auth_setup))
        .route("/api/auth/login", post(auth_login))
        .route("/api/auth/logout", post(auth_logout))
        .route("/api/auth/password", post(auth_change_password))
        .route("/api/snapshot", get(get_snapshot))
        .route(
            "/api/mcp/tokens",
            get(list_mcp_tokens).post(create_mcp_token),
        )
        .route("/api/mcp/tokens/revoke", post(revoke_mcp_token))
        .route("/api/events", get(sse_events))
        .route("/api/projects/archive", post(project_archive))
        .route("/api/projects/unarchive", post(project_unarchive))
        .route("/api/projects/soft-delete", post(project_soft_delete))
        .route("/api/projects/restore", post(project_restore))
        .route("/api/projects/hard-delete", post(project_hard_delete))
        .route("/api/projects/commit-policy", post(project_commit_policy))
        .route("/api/tasks/release", post(task_release))
        .route("/api/export", post(export_projects))
        .route("/api/import", post(import_projects))
        .layer(DefaultBodyLimit::max(MAX_API_BODY_BYTES))
        .with_state(state)
}

#[derive(Serialize)]
struct ApiError {
    error: String,
}

fn error_response(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(ApiError {
            error: message.into(),
        }),
    )
        .into_response()
}

fn apply_security_headers(response: &mut Response, is_html: bool) {
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    if is_html {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(
                "default-src 'self'; style-src 'self'; script-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'self'",
            ),
        );
    }
}

async fn index_html() -> Response {
    let mut response = (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        INDEX_HTML,
    )
        .into_response();
    apply_security_headers(&mut response, true);
    response
}

async fn style_css() -> Response {
    let mut response = (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=300"),
        ],
        STYLE_CSS,
    )
        .into_response();
    apply_security_headers(&mut response, false);
    response
}

async fn app_js() -> Response {
    let mut response = (
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "public, max-age=300"),
        ],
        APP_JS,
    )
        .into_response();
    apply_security_headers(&mut response, false);
    response
}

fn extract_session_cookie(headers: &HeaderMap) -> Option<String> {
    for value in headers.get_all(header::COOKIE) {
        let Ok(raw) = value.to_str() else { continue };
        for pair in raw.split(';') {
            let trimmed = pair.trim();
            if let Some(token) = trimmed.strip_prefix(&format!("{SESSION_COOKIE_NAME}=")) {
                let token = token.trim();
                if !token.is_empty() {
                    return Some(token.to_owned());
                }
            }
        }
    }
    None
}

fn build_session_cookie(token: &str, secure: bool, clear: bool) -> HeaderValue {
    let secure_attr = if secure { "; Secure" } else { "" };
    let raw = if clear {
        format!("{SESSION_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0{secure_attr}")
    } else {
        format!(
            "{SESSION_COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={SESSION_TTL_SECS}{secure_attr}"
        )
    };
    HeaderValue::from_str(&raw).expect("valid cookie header")
}

/// Validate same-origin CSRF protections on mutating API calls.
fn verify_csrf(headers: &HeaderMap, trust_proxy: bool) -> Result<(), Response> {
    let marker = headers
        .get("x-apm-request")
        .and_then(|v| v.to_str().ok())
        .map(str::trim);
    if marker != Some("1") {
        return Err(error_response(
            StatusCode::FORBIDDEN,
            "missing required request header",
        ));
    }
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        let expected_host = if trust_proxy {
            headers
                .get("x-forwarded-host")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.split(',').next())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .or_else(|| headers.get(header::HOST).and_then(|v| v.to_str().ok()))
        } else {
            headers.get(header::HOST).and_then(|v| v.to_str().ok())
        };
        let origin_host = origin
            .strip_prefix("https://")
            .or_else(|| origin.strip_prefix("http://"))
            .map(|rest| rest.split('/').next().unwrap_or(rest));
        match (origin_host, expected_host) {
            (Some(o), Some(h)) if o.eq_ignore_ascii_case(h) => {}
            _ => {
                return Err(error_response(
                    StatusCode::FORBIDDEN,
                    "cross-origin request rejected",
                ))
            }
        }
    }
    Ok(())
}

async fn check_authenticated(state: &WebState, headers: &HeaderMap) -> Result<bool, Response> {
    let Some(token) = extract_session_cookie(headers) else {
        return Ok(false);
    };
    let store = state.store.clone();
    let result = tokio::task::spawn_blocking(move || {
        let store = store
            .lock()
            .map_err(|_| "database lock poisoned".to_owned())?;
        store.validate_session(&token).map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| error_response(StatusCode::INTERNAL_SERVER_ERROR, "session task failed"))?;
    result.map_err(|msg| error_response(StatusCode::INTERNAL_SERVER_ERROR, msg))
}

async fn require_authenticated(state: &WebState, headers: &HeaderMap) -> Result<(), Response> {
    if !check_authenticated(state, headers).await? {
        return Err(error_response(
            StatusCode::UNAUTHORIZED,
            "authentication required",
        ));
    }
    Ok(())
}

#[derive(Serialize)]
struct AuthStatusResponse {
    setup_required: bool,
    authenticated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server: Option<ServerRuntimeInfo>,
}

#[derive(Serialize)]
struct ServerRuntimeInfo {
    require_tls: bool,
    trust_proxy: bool,
    allow_agent_list_projects: bool,
    ip_allowlist_enabled: bool,
    mcp_auth_required: bool,
}

async fn auth_status(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let token = extract_session_cookie(&headers);
    let store = state.store.clone();
    let result = tokio::task::spawn_blocking(move || {
        let store = store
            .lock()
            .map_err(|_| "database lock poisoned".to_owned())?;
        let has_admin = store.has_admin().map_err(|e| e.to_string())?;
        let authenticated = match token {
            Some(ref t) if has_admin => store.validate_session(t).map_err(|e| e.to_string())?,
            _ => false,
        };
        let username = if authenticated {
            store.admin_username().map_err(|e| e.to_string())?
        } else {
            None
        };
        Ok::<_, String>((has_admin, authenticated, username))
    })
    .await;

    let (has_admin, authenticated, username) = match result {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(err)) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
        Err(_) => {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "auth check failed");
        }
    };

    let server = authenticated.then_some(ServerRuntimeInfo {
        require_tls: state.require_tls,
        trust_proxy: state.trust_proxy,
        allow_agent_list_projects: state.allow_agent_list_projects,
        ip_allowlist_enabled: state.ip_allowlist_enabled,
        mcp_auth_required: state.mcp_auth_required,
    });

    Json(AuthStatusResponse {
        setup_required: !has_admin,
        authenticated,
        username,
        server,
    })
    .into_response()
}

#[derive(Deserialize)]
struct CredentialsInput {
    username: String,
    password: String,
}

async fn auth_setup(
    State(state): State<WebState>,
    Extension(IsSecureRequest(is_secure)): Extension<IsSecureRequest>,
    headers: HeaderMap,
    Json(input): Json<CredentialsInput>,
) -> Response {
    if let Err(resp) = verify_csrf(&headers, state.trust_proxy) {
        return resp;
    }
    let store = state.store.clone();
    let username = input.username.trim().to_owned();
    let password = input.password;
    let result = tokio::task::spawn_blocking(move || {
        let mut store = store.lock().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "database lock poisoned".to_owned(),
            )
        })?;
        if store
            .has_admin()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        {
            return Err((
                StatusCode::CONFLICT,
                "admin account is already configured".to_owned(),
            ));
        }
        store
            .setup_admin(&username, &password)
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
        let token = store
            .create_session(SESSION_TTL_SECS)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok::<_, (StatusCode, String)>((username, token))
    })
    .await;

    let (username, token) = match result {
        Ok(Ok(v)) => v,
        Ok(Err((status, msg))) => return error_response(status, msg),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "setup task failed"),
    };

    let mut response = Json(serde_json::json!({ "username": username })).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        build_session_cookie(&token, is_secure || state.require_tls, false),
    );
    response
}

async fn auth_login(
    State(state): State<WebState>,
    Extension(ClientIp(client_ip)): Extension<ClientIp>,
    Extension(IsSecureRequest(is_secure)): Extension<IsSecureRequest>,
    headers: HeaderMap,
    Json(input): Json<CredentialsInput>,
) -> Response {
    if let Err(resp) = verify_csrf(&headers, state.trust_proxy) {
        return resp;
    }
    if state.is_rate_limited(client_ip) {
        return error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "too many failed login attempts; please wait a few minutes and try again",
        );
    }

    let store = state.store.clone();
    let username = input.username.trim().to_owned();
    let password = input.password;
    let result = tokio::task::spawn_blocking(move || {
        let store = store.lock().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "database lock poisoned".to_owned(),
            )
        })?;
        let ok = store
            .authenticate_admin(&username, &password)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if !ok {
            return Ok(None);
        }
        let token = store
            .create_session(SESSION_TTL_SECS)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(Some((username, token)))
    })
    .await;

    match result {
        Ok(Ok(Some((username, token)))) => {
            state.clear_login_failures(client_ip);
            let mut response = Json(serde_json::json!({ "username": username })).into_response();
            response.headers_mut().insert(
                header::SET_COOKIE,
                build_session_cookie(&token, is_secure || state.require_tls, false),
            );
            response
        }
        Ok(Ok(None)) => {
            state.record_login_failure(client_ip);
            error_response(StatusCode::UNAUTHORIZED, "invalid username or password")
        }
        Ok(Err((status, msg))) => error_response(status, msg),
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "login task failed"),
    }
}

async fn auth_logout(
    State(state): State<WebState>,
    Extension(IsSecureRequest(is_secure)): Extension<IsSecureRequest>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = verify_csrf(&headers, state.trust_proxy) {
        return resp;
    }
    if let Some(token) = extract_session_cookie(&headers) {
        let store = state.store.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(store) = store.lock() {
                let _ = store.delete_session(&token);
            }
        })
        .await;
    }
    let mut response = Json(serde_json::json!({ "ok": true })).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        build_session_cookie("", is_secure || state.require_tls, true),
    );
    response
}

#[derive(Deserialize)]
struct ChangePasswordInput {
    current_password: String,
    new_password: String,
}

async fn auth_change_password(
    State(state): State<WebState>,
    Extension(IsSecureRequest(is_secure)): Extension<IsSecureRequest>,
    headers: HeaderMap,
    Json(input): Json<ChangePasswordInput>,
) -> Response {
    if let Err(resp) = verify_csrf(&headers, state.trust_proxy) {
        return resp;
    }
    if let Err(resp) = require_authenticated(&state, &headers).await {
        return resp;
    }
    let store = state.store.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut store = store.lock().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "database lock poisoned".to_owned(),
            )
        })?;
        store
            .change_admin_password(&input.current_password, &input.new_password)
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
        let token = store
            .create_session(SESSION_TTL_SECS)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok::<_, (StatusCode, String)>(token)
    })
    .await;

    let token = match result {
        Ok(Ok(token)) => token,
        Ok(Err((status, msg))) => return error_response(status, msg),
        Err(_) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "password update task failed",
            )
        }
    };

    let mut response = Json(serde_json::json!({ "ok": true })).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        build_session_cookie(&token, is_secure || state.require_tls, false),
    );
    response
}

async fn get_snapshot(State(state): State<WebState>, headers: HeaderMap) -> Response {
    if let Err(resp) = require_authenticated(&state, &headers).await {
        return resp;
    }
    let store = state.store.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut store = store
            .lock()
            .map_err(|_| "database lock poisoned".to_owned())?;
        store.admin_snapshot().map_err(|e| e.to_string())
    })
    .await;

    match result {
        Ok(Ok(snapshot)) => Json(snapshot).into_response(),
        Ok(Err(err)) => error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "snapshot task failed"),
    }
}

async fn sse_events(State(state): State<WebState>, headers: HeaderMap) -> Response {
    if let Err(resp) = require_authenticated(&state, &headers).await {
        return resp;
    }
    let rx = state.events.subscribe();
    let stream = make_sse_stream(rx);
    let mut response = Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(20))
                .text("ping"),
        )
        .into_response();
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

fn make_sse_stream(
    rx: tokio::sync::broadcast::Receiver<apm::events::UiEvent>,
) -> impl Stream<Item = Result<Event, Infallible>> {
    stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(event) => {
                    if let Ok(json) = serde_json::to_string(&event) {
                        return Some((Ok(Event::default().event("update").data(json)), rx));
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let sync = serde_json::json!({
                        "kind": "resync",
                        "project_path": null,
                        "title": "Workspace refreshed",
                        "detail": "Synced latest state",
                        "timestamp_ms": 0
                    });
                    return Some((
                        Ok(Event::default().event("update").data(sync.to_string())),
                        rx,
                    ));
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    })
}

#[derive(Deserialize)]
struct PathBody {
    path: String,
}

#[derive(Deserialize)]
struct OptionalPathBody {
    path: Option<String>,
}

#[derive(Deserialize)]
struct CommitPolicyBody {
    path: String,
    require_commit: bool,
}

#[derive(Deserialize)]
struct TaskReleaseBody {
    task_id: String,
}

#[derive(Deserialize)]
struct ImportBody {
    document: String,
}

async fn project_archive(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(body): Json<PathBody>,
) -> Response {
    run_admin_action(state, headers, move |store, events| {
        let path = normalize_project_path(&body.path)?;
        store.archive(&path)?;
        events.emit(
            "project_archived",
            Some(path.clone()),
            "Project archived",
            path,
        );
        Ok(serde_json::json!({ "ok": true }))
    })
    .await
}

async fn project_unarchive(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(body): Json<PathBody>,
) -> Response {
    run_admin_action(state, headers, move |store, events| {
        let path = normalize_project_path(&body.path)?;
        store.unarchive(&path)?;
        events.emit(
            "project_unarchived",
            Some(path.clone()),
            "Project restored",
            path,
        );
        Ok(serde_json::json!({ "ok": true }))
    })
    .await
}

async fn project_soft_delete(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(body): Json<PathBody>,
) -> Response {
    run_admin_action(state, headers, move |store, events| {
        let path = normalize_project_path(&body.path)?;
        store.soft_delete_project(&path)?;
        events.emit(
            "project_deleted",
            Some(path.clone()),
            "Project moved to Trash",
            path,
        );
        Ok(serde_json::json!({ "ok": true }))
    })
    .await
}

async fn project_restore(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(body): Json<PathBody>,
) -> Response {
    run_admin_action(state, headers, move |store, events| {
        let path = normalize_project_path(&body.path)?;
        store.restore_project(&path)?;
        events.emit(
            "project_restored",
            Some(path.clone()),
            "Project restored from Trash",
            path,
        );
        Ok(serde_json::json!({ "ok": true }))
    })
    .await
}

async fn project_hard_delete(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(body): Json<PathBody>,
) -> Response {
    run_admin_action(state, headers, move |store, events| {
        let path = normalize_project_path(&body.path)?;
        store.hard_delete_project(&path)?;
        events.emit(
            "project_hard_deleted",
            Some(path.clone()),
            "Project permanently deleted",
            path,
        );
        Ok(serde_json::json!({ "ok": true }))
    })
    .await
}

async fn project_commit_policy(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(body): Json<CommitPolicyBody>,
) -> Response {
    run_admin_action(state, headers, move |store, events| {
        let path = normalize_project_path(&body.path)?;
        store.set_commit_requirement(&path, body.require_commit)?;
        events.emit(
            "project_updated",
            Some(path),
            "Commit policy updated",
            if body.require_commit {
                "Commits required".to_owned()
            } else {
                "Commits optional".to_owned()
            },
        );
        Ok(serde_json::json!({ "ok": true }))
    })
    .await
}

async fn task_release(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(body): Json<TaskReleaseBody>,
) -> Response {
    run_admin_action(state, headers, move |store, events| {
        let info = store.force_release_task(&body.task_id)?;
        events.emit(
            "task_released",
            Some(info.project_path),
            format!("{}: claim released", info.project_name),
            info.item_name,
        );
        Ok(serde_json::json!({ "ok": true }))
    })
    .await
}

#[derive(Deserialize)]
struct McpTokenCreateBody {
    name: String,
}

#[derive(Deserialize)]
struct McpTokenRevokeBody {
    id: i64,
}

async fn list_mcp_tokens(State(state): State<WebState>, headers: HeaderMap) -> Response {
    if let Err(resp) = require_authenticated(&state, &headers).await {
        return resp;
    }
    let store = state.store.clone();
    let result = tokio::task::spawn_blocking(move || {
        let store = store
            .lock()
            .map_err(|_| "database lock poisoned".to_owned())?;
        store.mcp_tokens().map_err(|e| e.to_string())
    })
    .await;

    match result {
        Ok(Ok(tokens)) => Json(serde_json::json!({ "tokens": tokens })).into_response(),
        Ok(Err(err)) => error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "token task failed"),
    }
}

async fn create_mcp_token(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(body): Json<McpTokenCreateBody>,
) -> Response {
    run_admin_action(state, headers, move |store, _events| {
        let (token, secret) = store.create_mcp_token(&body.name)?;
        Ok(serde_json::json!({ "token": token, "secret": secret }))
    })
    .await
}

async fn revoke_mcp_token(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(body): Json<McpTokenRevokeBody>,
) -> Response {
    run_admin_action(state, headers, move |store, _events| {
        store.revoke_mcp_token(body.id)?;
        Ok(serde_json::json!({ "ok": true }))
    })
    .await
}

async fn export_projects(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(body): Json<OptionalPathBody>,
) -> Response {
    if let Err(resp) = verify_csrf(&headers, state.trust_proxy) {
        return resp;
    }
    if let Err(resp) = require_authenticated(&state, &headers).await {
        return resp;
    }
    let store = state.store.clone();
    let is_single = body.path.is_some();
    let result = tokio::task::spawn_blocking(move || {
        let mut store = store
            .lock()
            .map_err(|_| "database lock poisoned".to_owned())?;
        store
            .export_projects(body.path.as_deref())
            .map_err(|e| e.to_string())
    })
    .await;

    match result {
        Ok(Ok(document)) => {
            let filename = if is_single {
                "apm-project.json"
            } else {
                "apm-projects.json"
            };
            (
                [
                    (header::CONTENT_TYPE, "application/json; charset=utf-8"),
                    (
                        header::CONTENT_DISPOSITION,
                        &format!("attachment; filename=\"{filename}\""),
                    ),
                ],
                document,
            )
                .into_response()
        }
        Ok(Err(err)) => error_response(StatusCode::BAD_REQUEST, err),
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "export task failed"),
    }
}

async fn import_projects(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(body): Json<ImportBody>,
) -> Response {
    run_admin_action(state, headers, move |store, events| {
        let imported = store.import_projects(&body.document)?;
        events.emit(
            "projects_imported",
            imported.first().cloned(),
            "Projects imported",
            format!("Imported {} project(s)", imported.len()),
        );
        Ok(serde_json::json!({ "imported": imported }))
    })
    .await
}

async fn run_admin_action<F>(state: WebState, headers: HeaderMap, operation: F) -> Response
where
    F: FnOnce(&mut Store, &EventBus) -> apm::Result<serde_json::Value> + Send + 'static,
{
    if let Err(resp) = verify_csrf(&headers, state.trust_proxy) {
        return resp;
    }
    if let Err(resp) = require_authenticated(&state, &headers).await {
        return resp;
    }
    let store = state.store.clone();
    let events = state.events.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut store = store.lock().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "database lock poisoned".to_owned(),
            )
        })?;
        operation(&mut store, &events).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))
    })
    .await;

    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, msg))) => error_response(status, msg),
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "action task failed"),
    }
}
