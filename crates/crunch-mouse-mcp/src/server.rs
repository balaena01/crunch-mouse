use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;

use crunch_mouse_runtime::{MouseRuntime, PlatformBackend, QueuedContext};
use serde_json::{json, Value};

use crate::tools::{call_queued_tool_with_context, tool_definitions};

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Handles a single JSON-RPC 2.0 request object and returns an optional response object
/// (`None` for notifications that carry no `id`).
pub fn handle_jsonrpc_message<B: PlatformBackend>(
    runtime: &MouseRuntime<B>,
    msg: &Value,
) -> Option<Value> {
    handle_queued_message(runtime, msg, None)
}

pub(crate) fn handle_queued_message<B: PlatformBackend>(
    runtime: &MouseRuntime<B>,
    msg: &Value,
    generation: Option<(u64, u64)>,
) -> Option<Value> {
    handle_queued_message_with_context(runtime, msg, generation.map(QueuedContext::unchecked)).0
}

pub(crate) fn handle_queued_message_with_context<B: PlatformBackend>(
    runtime: &MouseRuntime<B>,
    msg: &Value,
    ctx: Option<QueuedContext>,
) -> (Option<Value>, Option<u64>) {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str);

    let Some(method) = method else {
        return (
            id.map(|req_id| jsonrpc_error(req_id, -32600, "Invalid Request: missing method")),
            None,
        );
    };

    // Notifications (no id) never return a JSON-RPC response.
    let Some(req_id) = id else {
        return (None, None);
    };
    let params = msg.get("params").cloned().unwrap_or(Value::Null);

    let mut acquired_owner_gen = None;
    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {
                "tools": { "listChanged": false }
            },
            "serverInfo": {
                "name": "crunch-mouse",
                "version": env!("CARGO_PKG_VERSION")
            }
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({
            "tools": tool_definitions()
        })),
        "tools/call" => {
            let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
                return (
                    Some(jsonrpc_error(
                        req_id,
                        -32602,
                        "Invalid params: missing tool name",
                    )),
                    None,
                );
            };
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let (val, gen) = call_queued_tool_with_context(runtime, tool_name, &args, ctx);
            acquired_owner_gen = gen;
            Ok(val)
        }
        other => Err((-32601, format!("Method not found: {other}"))),
    };

    let response = Some(match result {
        Ok(res) => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": res
        }),
        Err((code, message)) => jsonrpc_error(req_id, code, &message),
    });
    (response, acquired_owner_gen)
}

pub(crate) fn jsonrpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

/// Runs the MCP JSON-RPC 2.0 server over any `BufRead` / `Write` pair (stdio or in-memory test streams).
///
/// Tracks every `agent_id` created/used during this stdio session and automatically invokes
/// `runtime.cleanup_agent(..., "mcp_stdio_disconnect")` on EOF or disconnect so no locks,
/// cursors, or held mouse/key states ever leak (FR-019).
pub fn serve_stdio<B: PlatformBackend, R: BufRead, W: Write>(
    runtime: &MouseRuntime<B>,
    mut reader: R,
    mut writer: W,
) -> std::io::Result<()> {
    let mut session_agents: HashSet<String> = HashSet::new();
    let mut line = String::new();
    let io_res = loop {
        line.clear();
        let n = match reader.read_line(&mut line) {
            Ok(n) => n,
            Err(e) => break Err(e),
        };
        if n == 0 {
            break Ok(()); // EOF -> client disconnected
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(trimmed) {
            Ok(msg) => {
                if msg.get("method").and_then(Value::as_str) == Some("tools/call") {
                    if let Some(aid) = msg
                        .get("params")
                        .and_then(|p| p.get("arguments"))
                        .and_then(|a| a.get("agent_id"))
                        .and_then(Value::as_str)
                    {
                        session_agents.insert(aid.to_string());
                    }
                }
                handle_jsonrpc_message(runtime, &msg)
            }
            Err(err) => Some(jsonrpc_error(
                Value::Null,
                -32700,
                &format!("Parse error: {err}"),
            )),
        };
        if let Some(resp) = response {
            if let Err(e) = writeln!(writer, "{resp}").and_then(|()| writer.flush()) {
                break Err(e);
            }
        }
    };

    // Abnormal-exit / disconnect resource cleanup (FR-019).
    for agent_id in session_agents {
        runtime.cleanup_agent(&agent_id, "mcp_stdio_disconnect");
    }

    io_res
}

/// Loopback-only (`127.0.0.1`) HTTP JSON-RPC 2.0 listener with mandatory Bearer auth (FR-028).
///
/// Never binds `0.0.0.0` or external interfaces.
pub fn spawn_loopback_http<B: PlatformBackend>(
    runtime: Arc<MouseRuntime<B>>,
    port: u16,
    bearer_token: String,
) -> std::io::Result<SocketAddr> {
    if bearer_token.trim().is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "loopback HTTP server requires a non-empty bearer token (FR-028)",
        ));
    }
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let listener = TcpListener::bind(addr)?;
    let local_addr = listener.local_addr()?;

    thread::Builder::new()
        .name("crunch-mouse-http".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let rt = Arc::clone(&runtime);
                let tok = bearer_token.clone();
                let _ = thread::spawn(move || {
                    let _ = handle_http_connection(stream, &rt, &tok);
                });
            }
        })?;

    Ok(local_addr)
}

fn handle_http_connection<B: PlatformBackend>(
    mut stream: TcpStream,
    runtime: &MouseRuntime<B>,
    expected_token: &str,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let mut content_length: usize = 0;
    let mut auth_header: Option<String> = None;

    loop {
        let mut header = String::new();
        let n = reader.read_line(&mut header)?;
        if n == 0 || header == "\r\n" || header == "\n" {
            break;
        }
        if let Some((k, v)) = header.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            } else if key == "authorization" {
                auth_header = Some(val.to_string());
            }
        }
    }

    // Strict Bearer token check (constant-time equality, FR-028).
    let expected = format!("Bearer {expected_token}");
    let authed = auth_header
        .as_deref()
        .is_some_and(|got| constant_time_eq(got.as_bytes(), expected.as_bytes()));
    if !authed {
        write_http_response(
            &mut stream,
            "401 Unauthorized",
            &json!({ "error": "unauthorized: valid Bearer token required" }).to_string(),
        )?;
        return Ok(());
    }

    if !request_line.starts_with("POST ") {
        write_http_response(
            &mut stream,
            "405 Method Not Allowed",
            &json!({ "error": "only POST JSON-RPC 2.0 is supported" }).to_string(),
        )?;
        return Ok(());
    }

    if content_length > 4 * 1024 * 1024 {
        write_http_response(
            &mut stream,
            "413 Payload Too Large",
            &json!({ "error": "payload exceeds 4 MiB limit" }).to_string(),
        )?;
        return Ok(());
    }

    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body)?;

    let resp_val = match serde_json::from_slice::<Value>(&body) {
        Ok(msg) => handle_jsonrpc_message(runtime, &msg).unwrap_or_else(|| json!({ "ok": true })),
        Err(err) => jsonrpc_error(Value::Null, -32700, &format!("Parse error: {err}")),
    };
    write_http_response(&mut stream, "200 OK", &resp_val.to_string())
}

fn write_http_response(stream: &mut TcpStream, status: &str, body: &str) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    stream.flush()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
