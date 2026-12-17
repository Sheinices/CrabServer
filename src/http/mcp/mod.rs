//! Stateless Streamable HTTP. No per-client session or background SSE task.
mod episode;
mod tools;

use axum::{
    Json,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiError, App, Result, decode};

const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];

#[derive(Deserialize)]
struct Message {
    jsonrpc: String,
    method: String,
    id: Option<Value>,
    #[serde(default)]
    params: Value,
}

fn error(id: Value, code: i32, message: &str) -> Response {
    Json(json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message}
    }))
    .into_response()
}

pub async fn handle(State(app): State<App>, headers: HeaderMap, body: Bytes) -> Result<Response> {
    if let Some(version) = headers.get("mcp-protocol-version")
        && !version.to_str().is_ok_and(|v| VERSIONS.contains(&v))
    {
        return Err(ApiError::bad("unsupported MCP protocol version"));
    }
    let request: Message = match decode(&body) {
        Ok(msg) => msg,
        Err(_) => {
            return Ok(error(
                Value::Null,
                -32600,
                "Expected a JSON-RPC 2.0 request",
            ));
        }
    };
    if request.jsonrpc != "2.0" {
        return Ok(error(Value::Null, -32600, "Expected JSON-RPC 2.0"));
    }
    let Some(id) = request.id else {
        return Ok(StatusCode::ACCEPTED.into_response());
    };
    if !(id.is_string() || id.is_i64() || id.is_u64()) {
        return Ok(error(
            Value::Null,
            -32600,
            "Expected a string or integer id",
        ));
    }
    let params = request.params;
    let result = match request.method.as_str() {
        "initialize" => {
            let version = params["protocolVersion"]
                .as_str()
                .filter(|value| VERSIONS.contains(value))
                .unwrap_or(VERSIONS[0]);
            json!({
                "protocolVersion": version,
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": "CrabServer", "version": env!("CARGO_PKG_VERSION")}
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools": tools::list()}),
        "tools/call" => {
            let Some(name) = params["name"].as_str() else {
                return Ok(error(id, -32602, "Expected a tool name"));
            };
            let Some(tool) = tools::find(name) else {
                return Ok(error(
                    id,
                    -32602,
                    "Unknown tool. Use tools/list for available tools.",
                ));
            };
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let args = match tool.arguments(arguments) {
                Ok(args) => args,
                Err(reason) => return Ok(error(id, -32602, &reason.to_string())),
            };
            match tools::execute(&app, &app.media_base(&headers), name, args).await {
                Ok(data) => json!({
                    "content": [{"type": "text", "text": data.to_string()}],
                    "structuredContent": data,
                    "isError": false
                }),
                Err(reason) => json!({
                    "content": [{"type": "text", "text": reason.to_string()}],
                    "isError": true
                }),
            }
        }
        _ => return Ok(error(id, -32601, "Method not found")),
    };
    Ok(Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response())
}
