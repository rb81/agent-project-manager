use apm::Store;
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::Duration,
};
use tempfile::tempdir;

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_server(db: &Path, extra_env: &[(&str, &str)]) -> (Server, u16) {
    let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_apm"));
    cmd.env_clear()
        .env("APM_BIND", "127.0.0.1")
        .env("APM_PORT", port.to_string())
        .env("APM_DB_PATH", db)
        .env("APM_ENV_FILE", db.with_extension("nonexistent.env"))
        .stdout(Stdio::null());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    let mut server = Server(cmd.spawn().unwrap());
    for _ in 0..100 {
        if TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok() {
            return (server, port);
        }
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "server exited early"
        );
        thread::sleep(Duration::from_millis(20));
    }
    panic!("server did not start");
}

fn http_req(
    port: u16,
    method: &str,
    path: &str,
    host: &str,
    extra_headers: &str,
    body: &str,
) -> (u16, String, String) {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Length: {}\r\n{extra_headers}\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (headers, raw_body) = response.split_once("\r\n\r\n").unwrap();
    let status = headers
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u16>()
        .unwrap();
    let mut body_out = raw_body.to_owned();
    if headers
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        let mut decoded = Vec::new();
        let mut cursor = raw_body;
        loop {
            let (size, rem) = cursor.split_once("\r\n").unwrap();
            let len = usize::from_str_radix(size.split(';').next().unwrap(), 16).unwrap();
            if len == 0 {
                break;
            }
            decoded.extend_from_slice(&rem.as_bytes()[..len]);
            cursor = &rem[len + 2..];
        }
        body_out = String::from_utf8(decoded).unwrap();
    }
    (status, headers.to_owned(), body_out)
}

fn extract_cookie(headers: &str) -> Option<String> {
    headers.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        if k.eq_ignore_ascii_case("set-cookie") {
            Some(v.trim().split(';').next()?.to_owned())
        } else {
            None
        }
    })
}

#[test]
fn web_ui_is_disabled_by_default() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("apm.db");
    let (_server, port) = start_server(&db, &[]);

    let (status, _, _) = http_req(port, "GET", "/", "apm.example.com", "", "");
    assert_eq!(status, 404);
    let (api_status, _, _) = http_req(port, "GET", "/api/auth/status", "apm.example.com", "", "");
    assert_eq!(api_status, 404);
    let (health, _, _) = http_req(port, "GET", "/healthz", "apm.example.com", "", "");
    assert_eq!(health, 200);
}

#[test]
fn web_ui_first_visit_setup_auth_csrf_actions_and_cli_recovery() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("apm.db");

    // Seed a project in the database.
    {
        let store = Store::open(&db).unwrap();
        let p = store
            .create_project("/workspace/web-demo", "Web Demo", "Demo brief", false)
            .unwrap();
        store.approve_brief(&p).unwrap();
        let m = store.add_milestone(&p, "M1").unwrap();
        let t = store.add_task(&m, "T1", "Done").unwrap();
        store.approve(&p).unwrap();
        store.claim_task(&t, "agent-x").unwrap();
    }

    let (_server, port) = start_server(&db, &[("APM_WEB_UI", "true")]);
    let host = "apm.example.com";

    // Index and assets are served.
    let (status, headers, html) = http_req(port, "GET", "/", host, "", "");
    assert_eq!(status, 200);
    assert!(html.contains("Agent Project Manager"));
    assert!(headers
        .to_ascii_lowercase()
        .contains("content-security-policy"));

    // First visit reports setup_required=true and hides server info.
    let (status, _, body) = http_req(port, "GET", "/api/auth/status", host, "", "");
    assert_eq!(status, 200);
    let status_json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(status_json["setup_required"], true);
    assert_eq!(status_json["authenticated"], false);
    assert!(status_json.get("server").is_none());

    // Unauthenticated snapshot is rejected.
    let (status, _, _) = http_req(port, "GET", "/api/snapshot", host, "", "");
    assert_eq!(status, 401);

    // Missing CSRF header is rejected.
    let (status, _, _) = http_req(
        port,
        "POST",
        "/api/auth/setup",
        host,
        "Content-Type: application/json\r\n",
        &json!({"username": "admin", "password": "strong-password-1"}).to_string(),
    );
    assert_eq!(status, 403);

    // Cross-origin CSRF attempt is rejected.
    let (status, _, _) = http_req(
        port,
        "POST",
        "/api/auth/setup",
        host,
        "Content-Type: application/json\r\nX-APM-Request: 1\r\nOrigin: https://evil.example\r\n",
        &json!({"username": "admin", "password": "strong-password-1"}).to_string(),
    );
    assert_eq!(status, 403);

    // Valid first-visit setup creates account and returns HttpOnly SameSite=Strict cookie.
    let (status, setup_headers, _) = http_req(
        port,
        "POST",
        "/api/auth/setup",
        host,
        "Content-Type: application/json\r\nX-APM-Request: 1\r\nOrigin: https://apm.example.com\r\n",
        &json!({"username": "admin", "password": "strong-password-1"}).to_string(),
    );
    assert_eq!(status, 200);
    assert!(setup_headers.contains("HttpOnly"));
    assert!(setup_headers.contains("SameSite=Strict"));
    let cookie = extract_cookie(&setup_headers).unwrap();

    // Second setup attempt is locked out.
    let (status, _, _) = http_req(
        port,
        "POST",
        "/api/auth/setup",
        host,
        "Content-Type: application/json\r\nX-APM-Request: 1\r\n",
        &json!({"username": "attacker", "password": "strong-password-2"}).to_string(),
    );
    assert_eq!(status, 409);

    // Authenticated snapshot returns our project.
    let auth_hdr = format!("Cookie: {cookie}\r\n");
    let (status, _, body) = http_req(port, "GET", "/api/snapshot", host, &auth_hdr, "");
    assert_eq!(status, 200);
    let snap: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(snap["projects"][0]["path"], "/workspace/web-demo");
    let task_id = snap["projects"][0]["milestones"][0]["tasks"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Force-release task claim, archive, unarchive, soft-delete, restore, hard-delete via Web UI API.
    let post_hdr =
        format!("Cookie: {cookie}\r\nContent-Type: application/json\r\nX-APM-Request: 1\r\n");
    let (status, _, _) = http_req(
        port,
        "POST",
        "/api/tasks/release",
        host,
        &post_hdr,
        &json!({"task_id": task_id}).to_string(),
    );
    assert_eq!(status, 200);

    let (status, _, _) = http_req(
        port,
        "POST",
        "/api/projects/archive",
        host,
        &post_hdr,
        &json!({"path": "/workspace/web-demo"}).to_string(),
    );
    assert_eq!(status, 200);

    let (status, _, _) = http_req(
        port,
        "POST",
        "/api/projects/unarchive",
        host,
        &post_hdr,
        &json!({"path": "/workspace/web-demo"}).to_string(),
    );
    assert_eq!(status, 200);

    let (status, _, export_doc) = http_req(
        port,
        "POST",
        "/api/export",
        host,
        &post_hdr,
        &json!({"path": "/workspace/web-demo"}).to_string(),
    );
    assert_eq!(status, 200);
    assert!(export_doc.contains("/workspace/web-demo"));

    let (status, _, _) = http_req(
        port,
        "POST",
        "/api/projects/soft-delete",
        host,
        &post_hdr,
        &json!({"path": "/workspace/web-demo"}).to_string(),
    );
    assert_eq!(status, 200);

    let (status, _, _) = http_req(
        port,
        "POST",
        "/api/projects/restore",
        host,
        &post_hdr,
        &json!({"path": "/workspace/web-demo"}).to_string(),
    );
    assert_eq!(status, 200);

    let (status, _, _) = http_req(
        port,
        "POST",
        "/api/projects/hard-delete",
        host,
        &post_hdr,
        &json!({"path": "/workspace/web-demo"}).to_string(),
    );
    assert_eq!(status, 200);

    // Import it back via Web UI API.
    let (status, _, _) = http_req(
        port,
        "POST",
        "/api/import",
        host,
        &post_hdr,
        &json!({"document": export_doc}).to_string(),
    );
    assert_eq!(status, 200);

    // CLI recovery command clears admin and sessions.
    let reset = Command::new(env!("CARGO_BIN_EXE_apm"))
        .args(["reset-admin", db.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(reset.status.success());

    let (status, _, body) = http_req(port, "GET", "/api/auth/status", host, &auth_hdr, "");
    assert_eq!(status, 200);
    let after_reset: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(after_reset["setup_required"], true);
    assert_eq!(after_reset["authenticated"], false);
}

#[test]
fn web_ui_manages_mcp_tokens_without_listing_secrets() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("apm.db");
    let (_server, port) = start_server(&db, &[("APM_WEB_UI", "true")]);
    let host = "apm.example.com";
    let origin = "Origin: https://apm.example.com\r\n";

    let (_, _, status_body) = http_req(port, "GET", "/api/auth/status", host, "", "");
    let status_json: Value = serde_json::from_str(&status_body).unwrap();
    assert_eq!(status_json["setup_required"], true);

    let (status, setup_headers, _) = http_req(
        port,
        "POST",
        "/api/auth/setup",
        host,
        &format!("Content-Type: application/json\r\nX-APM-Request: 1\r\n{origin}"),
        &json!({"username": "admin", "password": "strong-password-1"}).to_string(),
    );
    assert_eq!(status, 200);
    let cookie = extract_cookie(&setup_headers).unwrap();
    let auth_hdr = format!("Cookie: {cookie}\r\n");
    let post_hdr =
        format!("{auth_hdr}Content-Type: application/json\r\nX-APM-Request: 1\r\n{origin}");

    let (_, _, body) = http_req(port, "GET", "/api/auth/status", host, &auth_hdr, "");
    let status_json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(status_json["server"]["mcp_auth_required"], true);

    // Token management requires a session and the CSRF header.
    let create_body = json!({"name": "laptop agent"}).to_string();
    let (status, _, _) = http_req(port, "GET", "/api/mcp/tokens", host, "", "");
    assert_eq!(status, 401);
    let post_tokens =
        |headers: &str, body: &str| http_req(port, "POST", "/api/mcp/tokens", host, headers, body);
    let no_csrf = format!("Content-Type: application/json\r\n{origin}");
    let evil_origin = format!(
        "{auth_hdr}Content-Type: application/json\r\nX-APM-Request: 1\r\nOrigin: https://evil.example\r\n"
    );
    assert_eq!(post_tokens(&no_csrf, &create_body).0, 403);
    assert_eq!(post_tokens(&evil_origin, &create_body).0, 403);

    let (status, _, body) = post_tokens(&post_hdr, &create_body);
    assert_eq!(status, 200, "{body}");
    let created: Value = serde_json::from_str(&body).unwrap();
    let secret = created["secret"].as_str().unwrap().to_owned();
    let token_id = created["token"]["id"].as_i64().unwrap();
    assert!(secret.starts_with("apm_"));
    assert_eq!(created["token"]["name"], "laptop agent");

    // The listing shows the token but never the secret.
    let (status, _, body) = http_req(port, "GET", "/api/mcp/tokens", host, &auth_hdr, "");
    assert_eq!(status, 200);
    assert!(!body.contains(&secret));
    let listed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(listed["tokens"].as_array().unwrap().len(), 1);
    assert_eq!(listed["tokens"][0]["prefix"], &secret[..12]);
    assert!(listed["tokens"][0].get("secret").is_none());

    let (status, _, _) = http_req(
        port,
        "POST",
        "/api/mcp/tokens/revoke",
        host,
        &post_hdr,
        &json!({"id": token_id}).to_string(),
    );
    assert_eq!(status, 200);
    let (_, _, body) = http_req(port, "GET", "/api/mcp/tokens", host, &auth_hdr, "");
    let listed: Value = serde_json::from_str(&body).unwrap();
    assert!(listed["tokens"].as_array().unwrap().is_empty());
}

#[test]
fn web_ui_enforces_tls_and_sets_secure_cookie_when_required() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("apm.db");
    let (_server, port) = start_server(
        &db,
        &[
            ("APM_WEB_UI", "true"),
            ("APM_REQUIRE_TLS", "true"),
            ("APM_TRUST_PROXY", "true"),
        ],
    );
    let host = "apm.example.com";

    // Plain HTTP rejected on UI.
    let (status, _, _) = http_req(port, "GET", "/", host, "", "");
    assert_eq!(status, 403);

    // Proxied HTTPS allowed, sets Secure cookie and HSTS.
    let (status, headers, _) = http_req(
        port,
        "POST",
        "/api/auth/setup",
        host,
        "X-Forwarded-Proto: https\r\nContent-Type: application/json\r\nX-APM-Request: 1\r\n",
        &json!({"username": "admin", "password": "strong-password-1"}).to_string(),
    );
    assert_eq!(status, 200);
    assert!(headers.contains("; Secure"));
    assert!(headers
        .to_ascii_lowercase()
        .contains("strict-transport-security"));
}

#[test]
fn sse_events_stream_delivers_live_mcp_notifications() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("apm.db");
    let (_, agent_secret) = Store::open(&db)
        .unwrap()
        .create_mcp_token("sse test agent")
        .unwrap();
    let (_server, port) = start_server(&db, &[("APM_WEB_UI", "true")]);
    let host = "apm.example.com";

    // Create admin session.
    let (status, headers, _) = http_req(
        port,
        "POST",
        "/api/auth/setup",
        host,
        "Content-Type: application/json\r\nX-APM-Request: 1\r\n",
        &json!({"username": "admin", "password": "strong-password-1"}).to_string(),
    );
    assert_eq!(status, 200);
    let cookie = extract_cookie(&headers).unwrap();

    // Open SSE stream in a background thread.
    let sse_handle = thread::spawn(move || {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(
            stream,
            "GET /api/events HTTP/1.1\r\nHost: {host}\r\nCookie: {cookie}\r\nAccept: text/event-stream\r\n\r\n"
        )
        .unwrap();
        let mut collected = String::new();
        let mut buf = [0u8; 1024];
        for _ in 0..20 {
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                break;
            }
            collected.push_str(&String::from_utf8_lossy(&buf[..n]));
            if collected.contains("project_created") {
                break;
            }
        }
        collected
    });

    // Wait briefly for SSE subscription to attach, then create a project via /mcp.
    thread::sleep(Duration::from_millis(150));
    let mcp_body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "create_project",
            "arguments": {
                "project_path": "/workspace/live-sse",
                "name": "Live SSE",
                "brief": "Test live stream"
            }
        }
    });
    let (status, _, _) = http_req(
        port,
        "POST",
        "/mcp",
        host,
        &format!(
            "Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\nAuthorization: Bearer {agent_secret}\r\n"
        ),
        &mcp_body.to_string(),
    );
    assert_eq!(status, 200);

    let sse_data = sse_handle.join().unwrap();
    assert!(sse_data.contains("text/event-stream"), "{sse_data}");
    assert!(sse_data.contains("x-accel-buffering: no"), "{sse_data}");
    assert!(sse_data.contains("project_created"), "{sse_data}");
    assert!(sse_data.contains("/workspace/live-sse"), "{sse_data}");

    // Also verify built-in healthcheck subcommand works against the live server.
    let hc = Command::new(env!("CARGO_BIN_EXE_apm"))
        .arg("healthcheck")
        .env("APM_PORT", port.to_string())
        .env("APM_ENV_FILE", db.with_extension("nonexistent.env"))
        .output()
        .unwrap();
    assert!(
        hc.status.success(),
        "{:?}",
        String::from_utf8_lossy(&hc.stderr)
    );
}
