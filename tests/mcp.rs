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

fn raw_request(
    port: u16,
    method: &str,
    path: &str,
    host: &str,
    extra_headers: &str,
    body: &str,
) -> String {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Length: {}\r\n{extra_headers}\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

fn mcp_request(port: u16, host: &str, extra_headers: &str, body: &str) -> String {
    raw_request(
        port,
        "POST",
        "/mcp",
        host,
        &format!(
            "Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n{extra_headers}"
        ),
        body,
    )
}

fn decode_http_body(response: &str) -> String {
    let (headers, mut body) = response.split_once("\r\n\r\n").unwrap();
    let mut decoded = Vec::new();
    if headers
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        loop {
            let (size, remaining) = body.split_once("\r\n").unwrap();
            let length = usize::from_str_radix(size.split(';').next().unwrap(), 16).unwrap();
            if length == 0 {
                break;
            }
            decoded.extend_from_slice(&remaining.as_bytes()[..length]);
            body = &remaining[length + 2..];
        }
    } else {
        decoded.extend_from_slice(body.as_bytes());
    }
    String::from_utf8(decoded).unwrap()
}

fn call_tool(port: u16, host: &str, extra_headers: &str, name: &str, arguments: Value) -> Value {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {"name": name, "arguments": arguments}
    });
    let response = mcp_request(port, host, extra_headers, &body.to_string());
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    serde_json::from_str(&decode_http_body(&response)).unwrap()
}

fn tool_text(response: &Value) -> &str {
    response["result"]["content"][0]["text"].as_str().unwrap()
}

#[test]
fn mcp_supports_custom_host_path_uid_soft_delete_and_portability() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("apm.db");
    let (_server, port) = start_server(&db, &[("APM_MCP_AUTH", "false")]);

    // Custom domain Host header (reverse proxy setup) works out of the box.
    let host = "apm.example.com";
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
    let init_resp = mcp_request(port, host, "", init);
    assert!(init_resp.starts_with("HTTP/1.1 200"), "{init_resp}");

    // Browser Origin header is rejected on /mcp.
    let origin_resp = mcp_request(port, host, "Origin: https://evil.example\r\n", init);
    assert!(origin_resp.starts_with("HTTP/1.1 403"), "{origin_resp}");

    // Lookup before creation returns explicit negative.
    let missing = call_tool(
        port,
        host,
        "",
        "get_project",
        json!({"project_path": "/workspace/demo"}),
    );
    let missing_json: Value = serde_json::from_str(tool_text(&missing)).unwrap();
    assert_eq!(missing_json["exists"], false);
    assert_eq!(missing_json["project_path"], "/workspace/demo");

    // Create project keyed by folder path and run lifecycle.
    let created = call_tool(
        port,
        host,
        "",
        "create_project",
        json!({
            "project_path": "/workspace/demo/",
            "name": "Demo",
            "brief": "Build demo service",
            "require_commit": false
        }),
    );
    let project_path: String = serde_json::from_str(tool_text(&created)).unwrap();
    assert_eq!(project_path, "/workspace/demo");

    // Lookup now returns full details.
    let found = call_tool(
        port,
        host,
        "",
        "get_project",
        json!({"project_path": "/workspace/demo"}),
    );
    let found_json: Value = serde_json::from_str(tool_text(&found)).unwrap();
    assert_eq!(found_json["exists"], true);
    assert_eq!(found_json["project"]["name"], "Demo");

    // Listing is enabled by default.
    let listed = call_tool(port, host, "", "list_projects", json!({}));
    let projects: Value = serde_json::from_str(tool_text(&listed)).unwrap();
    assert_eq!(projects.as_array().unwrap().len(), 1);

    // Brief approval, milestone, task, plan approval, claim, complete.
    call_tool(
        port,
        host,
        "",
        "record_brief_approval",
        json!({"project_path": "/workspace/demo"}),
    );
    let m_resp = call_tool(
        port,
        host,
        "",
        "add_milestone",
        json!({"project_path": "/workspace/demo", "name": "M1"}),
    );
    let m_id: String = serde_json::from_str(tool_text(&m_resp)).unwrap();
    let t_resp = call_tool(
        port,
        host,
        "",
        "add_task",
        json!({"milestone_id": m_id, "name": "T1", "requirements": "Tests pass"}),
    );
    let t_id: String = serde_json::from_str(tool_text(&t_resp)).unwrap();
    call_tool(
        port,
        host,
        "",
        "record_plan_approval",
        json!({"project_path": "/workspace/demo"}),
    );
    call_tool(
        port,
        host,
        "",
        "claim_task",
        json!({"task_id": t_id, "agent": "claude-code"}),
    );
    call_tool(
        port,
        host,
        "",
        "complete_task",
        json!({"task_id": t_id, "agent": "claude-code", "evidence": "cargo test ok"}),
    );
    call_tool(
        port,
        host,
        "",
        "complete_milestone",
        json!({"milestone_id": m_id}),
    );

    // Export, archive, unarchive, soft-delete.
    let exported = call_tool(
        port,
        host,
        "",
        "export_project",
        json!({"project_path": "/workspace/demo"}),
    );
    let export_doc = tool_text(&exported).to_owned();
    assert!(export_doc.contains("/workspace/demo"));

    call_tool(
        port,
        host,
        "",
        "archive_project",
        json!({"project_path": "/workspace/demo"}),
    );
    call_tool(
        port,
        host,
        "",
        "unarchive_project",
        json!({"project_path": "/workspace/demo"}),
    );
    call_tool(
        port,
        host,
        "",
        "delete_project",
        json!({"project_path": "/workspace/demo"}),
    );

    // After agent soft-delete, get_project returns exists: false, but data remains in DB Trash.
    let after_del = call_tool(
        port,
        host,
        "",
        "get_project",
        json!({"project_path": "/workspace/demo"}),
    );
    let after_del_json: Value = serde_json::from_str(tool_text(&after_del)).unwrap();
    assert_eq!(after_del_json["exists"], false);

    // Import into a clean path via MCP works.
    let mut doc: Value = serde_json::from_str(&export_doc).unwrap();
    doc["projects"][0]["path"] = "/workspace/demo-copy".into();
    // New UUIDs so IDs don't collide with soft-deleted original.
    let new_m = uuid::Uuid::new_v4().to_string();
    let new_t = uuid::Uuid::new_v4().to_string();
    doc["projects"][0]["milestones"][0]["id"] = new_m.into();
    doc["projects"][0]["milestones"][0]["tasks"][0]["id"] = new_t.into();
    let imp = call_tool(
        port,
        host,
        "",
        "import_projects",
        json!({"document": doc.to_string()}),
    );
    assert_ne!(imp["result"]["isError"], true, "{imp}");
    let imported_paths: Vec<String> = serde_json::from_str(tool_text(&imp)).unwrap();
    assert_eq!(imported_paths, vec!["/workspace/demo-copy"]);
}

#[test]
fn disabling_agent_project_listing_blocks_list_and_export_all_only() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("apm.db");
    let (_server, port) = start_server(
        &db,
        &[
            ("APM_MCP_AUTH", "false"),
            ("APM_ALLOW_AGENT_LIST_PROJECTS", "false"),
        ],
    );

    let host = "127.0.0.1";
    call_tool(
        port,
        host,
        "",
        "create_project",
        json!({"project_path": "/workspace/private", "name": "Private", "brief": "B"}),
    );

    let listed = call_tool(port, host, "", "list_projects", json!({}));
    assert_eq!(listed["result"]["isError"], true);

    let export_all = call_tool(port, host, "", "export_all_projects", json!({}));
    assert_eq!(export_all["result"]["isError"], true);

    // Direct path lookup and single-project export still work.
    let found = call_tool(
        port,
        host,
        "",
        "get_project",
        json!({"project_path": "/workspace/private"}),
    );
    let found_json: Value = serde_json::from_str(tool_text(&found)).unwrap();
    assert_eq!(found_json["exists"], true);
}

#[test]
fn mcp_requires_a_valid_bearer_token_unless_auth_is_disabled() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("apm.db");
    let store = apm::Store::open(&db).unwrap();
    let (token, secret) = store.create_mcp_token("test agent").unwrap();
    let (_server, port) = start_server(&db, &[]);

    let host = "apm.example.com";
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;

    let bearer = |value: &str| format!("Authorization: {value}\r\n");

    let missing = mcp_request(port, host, "", init);
    assert!(missing.starts_with("HTTP/1.1 401"), "{missing}");
    assert!(missing
        .to_ascii_lowercase()
        .contains("www-authenticate: bearer"));

    let wrong = mcp_request(port, host, &bearer("Bearer apm_0000"), init);
    assert!(wrong.starts_with("HTTP/1.1 401"), "{wrong}");

    let basic = mcp_request(port, host, &bearer(&format!("Basic {secret}")), init);
    assert!(basic.starts_with("HTTP/1.1 401"), "{basic}");

    let valid = mcp_request(port, host, &bearer(&format!("Bearer {secret}")), init);
    assert!(valid.starts_with("HTTP/1.1 200"), "{valid}");

    let lowercase = mcp_request(port, host, &bearer(&format!("bearer {secret}")), init);
    assert!(lowercase.starts_with("HTTP/1.1 200"), "{lowercase}");

    store.revoke_mcp_token(token.id).unwrap();
    let revoked = mcp_request(port, host, &bearer(&format!("Bearer {secret}")), init);
    assert!(revoked.starts_with("HTTP/1.1 401"), "{revoked}");
}

#[test]
fn tls_enforcement_and_ip_allowlist_apply_to_mcp() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("apm.db");
    let (_server, port) = start_server(
        &db,
        &[
            ("APM_MCP_AUTH", "false"),
            ("APM_REQUIRE_TLS", "true"),
            ("APM_TRUST_PROXY", "true"),
            ("APM_ALLOWED_IPS", "192.0.2.0/24"),
        ],
    );

    let host = "apm.example.com";
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;

    // Healthcheck still works locally.
    let health = raw_request(port, "GET", "/healthz", host, "", "");
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");

    // Disallowed IP is blocked.
    let blocked_ip = mcp_request(
        port,
        host,
        "X-Forwarded-Proto: https\r\nX-Real-IP: 198.51.100.5\r\n",
        init,
    );
    assert!(blocked_ip.starts_with("HTTP/1.1 403"), "{blocked_ip}");

    // Allowed IP without TLS is blocked.
    let no_tls = mcp_request(port, host, "X-Real-IP: 192.0.2.42\r\n", init);
    assert!(no_tls.starts_with("HTTP/1.1 403"), "{no_tls}");

    // Allowed IP with trusted proxy HTTPS succeeds and includes HSTS.
    let ok = mcp_request(
        port,
        host,
        "X-Forwarded-Proto: https\r\nX-Real-IP: 192.0.2.42\r\n",
        init,
    );
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
    assert!(ok
        .to_ascii_lowercase()
        .contains("strict-transport-security"));
}
