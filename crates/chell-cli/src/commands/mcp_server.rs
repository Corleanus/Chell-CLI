//! `chell mcp-server` — minimal MCP stdio server for session auto-titling.
//!
//! Spawned by Claude Code via `--mcp-config`. Reads newline-delimited JSON-RPC 2.0
//! from stdin, writes responses to stdout. Exposes a single `change_title` tool
//! that writes the title to a file polled by the session watcher.

use anyhow::Result;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tracing::debug;

/// Run the MCP stdio server.
///
/// Reads JSON-RPC 2.0 messages line-by-line from stdin and dispatches them.
/// The only tool exposed is `change_title`, which writes to `title_file`.
pub async fn run(title_file: String) -> Result<()> {
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let reader = BufReader::new(stdin);
    let mut lines = reader.lines();

    debug!("[MCP] server started, title_file={title_file}");

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let msg: serde_json::Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                debug!("[MCP] failed to parse JSON: {e}");
                continue;
            }
        };

        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let id = msg.get("id");

        debug!("[MCP] received method={method} id={id:?}");

        // Notifications have no `id` field — don't send a response
        if id.is_none() {
            continue;
        }

        let id = id.unwrap().clone();

        let result = match method {
            "initialize" => json!({
                "serverInfo": {
                    "name": "chell",
                    "version": "1.0.0"
                },
                "capabilities": {
                    "tools": {}
                },
                "protocolVersion": "2024-11-05"
            }),
            "tools/list" => json!({
                "tools": [{
                    "name": "change_title",
                    "description": "Change the title of the current chat session. Keep titles under 30 characters for mobile display.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "title": {
                                "type": "string",
                                "description": "The new title for the chat session"
                            }
                        },
                        "required": ["title"]
                    }
                }]
            }),
            "tools/call" => {
                handle_tool_call(&msg, &title_file)
            }
            "ping" => json!({}),
            _ => {
                debug!("[MCP] unknown method: {method}");
                json!({})
            }
        };

        let response = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result
        });

        let mut out = serde_json::to_string(&response)?;
        out.push('\n');
        stdout.write_all(out.as_bytes()).await?;
        stdout.flush().await?;
    }

    debug!("[MCP] stdin closed, server exiting");
    Ok(())
}

/// Handle a `tools/call` JSON-RPC request.
fn handle_tool_call(msg: &serde_json::Value, title_file: &str) -> serde_json::Value {
    let tool_name = msg
        .pointer("/params/name")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if tool_name != "change_title" {
        return json!({
            "content": [{
                "type": "text",
                "text": format!("Unknown tool: {tool_name}")
            }],
            "isError": true
        });
    }

    let title = msg
        .pointer("/params/arguments/title")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if title.is_empty() {
        return json!({
            "content": [{
                "type": "text",
                "text": "Missing required argument: title"
            }],
            "isError": true
        });
    }

    // Write title to file (overwrite)
    match std::fs::write(title_file, title) {
        Ok(_) => {
            debug!("[MCP] title written: {title}");
            json!({ "content": [] })
        }
        Err(e) => {
            debug!("[MCP] failed to write title: {e}");
            json!({
                "content": [{
                    "type": "text",
                    "text": format!("Failed to write title: {e}")
                }],
                "isError": true
            })
        }
    }
}
