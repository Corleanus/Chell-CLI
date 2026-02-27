//! Watches Claude Code's JSONL session transcript files for tool calls (TaskCreate,
//! TaskUpdate, TaskList, TodoWrite) and emits events for Live Activity updates.
//!
//! Claude writes structured JSONL to `~/.claude/projects/{path-hash}/{sessionId}.jsonl`.
//! This module polls those files for new lines and extracts task/todo state.

use chell_notifications::TodoItem;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;
use tracing::debug;

/// Events emitted by the session watcher.
#[derive(Debug, Clone)]
pub enum WatcherEvent {
    /// Claude's internal session ID was detected
    SessionIdDetected(String),
    /// Task/todo list was updated
    TodoUpdate(Vec<TodoItem>),
    /// Claude started thinking (new user message seen)
    ThinkingStarted,
    /// Claude stopped thinking (assistant response complete)
    ThinkingStopped,
    /// Session title detected from first user message
    TitleDetected(String),
}

/// Tracked task state (mirrors the TypeScript TrackedTask).
#[derive(Debug, Clone)]
struct TrackedTask {
    content: String,
    status: String,
    id: String,
}

/// Get the Claude config directory.
fn claude_config_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("CLAUDE_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    directories::BaseDirs::new()
        .map(|d| d.home_dir().join(".claude"))
        .expect("failed to determine home directory")
}

/// Get the project path hash (matches Claude's path normalization).
/// Replaces `[\/.:_]` with `-`.
fn project_path_hash(working_dir: &str) -> String {
    let resolved = std::fs::canonicalize(working_dir)
        .unwrap_or_else(|_| PathBuf::from(working_dir));
    let s = resolved.to_string_lossy().to_string();
    let mut result = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' | '/' | '.' | ':' | '_' => result.push('-'),
            _ => result.push(c),
        }
    }
    result
}

/// Get the Claude projects directory for a working directory.
fn claude_project_dir(working_dir: &str) -> PathBuf {
    let hash = project_path_hash(working_dir);
    claude_config_dir().join("projects").join(hash)
}

/// Find the most recently modified JSONL file in a directory.
fn find_latest_jsonl(dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut latest: Option<(PathBuf, std::time::SystemTime)> = None;

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            if let Ok(meta) = path.metadata() {
                if let Ok(modified) = meta.modified() {
                    match &latest {
                        None => latest = Some((path, modified)),
                        Some((_, prev_time)) if modified > *prev_time => {
                            latest = Some((path, modified));
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    latest.map(|(p, _)| p)
}

/// Extract the session ID from a JSONL filename.
/// Claude session files are named `{sessionId}.jsonl`.
fn session_id_from_path(path: &Path) -> Option<String> {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
}

/// Start watching Claude's JSONL session files.
///
/// Polls the project directory every second for new/modified JSONL files,
/// reads new lines, and parses tool calls for task updates.
pub fn start_claude_watcher(
    working_dir: String,
    event_tx: mpsc::Sender<WatcherEvent>,
    mcp_title_file: Option<PathBuf>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let project_dir = claude_project_dir(&working_dir);
        debug!(
            "[WATCHER] watching Claude project dir: {}",
            project_dir.display()
        );

        let mut current_file: Option<PathBuf> = None;
        let mut byte_offset: u64 = 0;
        let mut session_id_sent = false;
        let mut tasks: HashMap<String, TrackedTask> = HashMap::new();
        let mut task_counter: usize = 0; // monotonic counter for TaskCreate IDs
        let mut is_thinking = false;
        let mut title_sent = false;
        let mut last_index_mtime: Option<std::time::SystemTime> = None;
        let mut last_mcp_title_mtime: Option<std::time::SystemTime> = None;

        // Buffer for partial lines that span reads
        let mut line_remainder = String::new();

        // Record files that existed before we started so we can skip stale data
        let pre_existing_file = find_latest_jsonl(&project_dir);
        let pre_existing_size = pre_existing_file.as_ref().and_then(|p| {
            std::fs::metadata(p).ok().map(|m| m.len())
        });

        // Wait a moment for Claude to start and create its session file
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;

        let sessions_index_path = project_dir.join("sessions-index.json");

        let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
        loop {
            interval.tick().await;

            // Check MCP title file for AI-generated titles (highest priority)
            if let Some(ref title_path) = mcp_title_file {
                if let Ok(meta) = std::fs::metadata(title_path) {
                    let mtime = meta.modified().ok();
                    if mtime != last_mcp_title_mtime {
                        last_mcp_title_mtime = mtime;
                        if let Ok(title) = std::fs::read_to_string(title_path) {
                            let title = title.trim().to_string();
                            if !title.is_empty() {
                                event_tx.send(WatcherEvent::TitleDetected(title.clone())).await.ok();
                                title_sent = true;
                                debug!("[WATCHER] MCP title: {title}");
                            }
                        }
                    }
                }
            }

            // Check sessions-index.json for AI-generated titles.
            // Claude Code stores session summaries here, not in the JSONL files.
            if let Some(sid) = current_file.as_ref().and_then(|f| session_id_from_path(f)) {
                if let Ok(meta) = std::fs::metadata(&sessions_index_path) {
                    let mtime = meta.modified().ok();
                    if mtime != last_index_mtime {
                        last_index_mtime = mtime;
                        if let Some(title) = read_session_summary(&sessions_index_path, &sid) {
                            if !title_sent || true {
                                // Always send — Claude may update the summary
                                event_tx.send(WatcherEvent::TitleDetected(title.clone())).await.ok();
                                title_sent = true;
                                debug!("[WATCHER] index title for {sid}: {title}");
                            }
                        }
                    }
                }
            }

            // Find the latest JSONL file
            let latest = match find_latest_jsonl(&project_dir) {
                Some(p) => p,
                None => continue,
            };

            // If the file changed, reset state
            if current_file.as_ref() != Some(&latest) {
                debug!("[WATCHER] new session file: {}", latest.display());
                current_file = Some(latest.clone());
                session_id_sent = false;
                title_sent = false;
                tasks.clear();
                task_counter = 0;
                line_remainder.clear();

                // If this is the same file that existed before we started,
                // skip to the end so we don't process stale data
                if pre_existing_file.as_ref() == Some(&latest) {
                    byte_offset = pre_existing_size.unwrap_or(0);
                    debug!("[WATCHER] skipping to offset {} for pre-existing file", byte_offset);
                } else {
                    byte_offset = 0;
                }

                // Emit session ID
                if let Some(sid) = session_id_from_path(&latest) {
                    if event_tx
                        .send(WatcherEvent::SessionIdDetected(sid))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    session_id_sent = true;
                }
            }

            let file_path = match &current_file {
                Some(p) => p.clone(),
                None => continue,
            };

            // Check file size
            let file_size = match std::fs::metadata(&file_path) {
                Ok(m) => m.len(),
                Err(_) => continue,
            };

            if file_size <= byte_offset {
                continue;
            }

            // Emit session ID on first read if not yet sent
            if !session_id_sent {
                if let Some(sid) = session_id_from_path(&file_path) {
                    event_tx
                        .send(WatcherEvent::SessionIdDetected(sid))
                        .await
                        .ok();
                    session_id_sent = true;
                }
            }

            // Read new bytes
            let new_bytes = match read_from_offset(&file_path, byte_offset) {
                Some(b) => b,
                None => continue,
            };

            let new_content = String::from_utf8_lossy(&new_bytes);

            // Prepend any leftover from last read
            let to_parse = if line_remainder.is_empty() {
                new_content.to_string()
            } else {
                let mut combined = std::mem::take(&mut line_remainder);
                combined.push_str(&new_content);
                combined
            };

            // Check if data ends with newline (complete lines) or not (partial last line)
            let ends_with_newline = to_parse.ends_with('\n');

            let lines: Vec<&str> = to_parse.lines().collect();
            let (complete_lines, partial) = if ends_with_newline || lines.is_empty() {
                (lines.as_slice(), None)
            } else {
                // Last line is partial — save it for next read
                let (complete, last) = lines.split_at(lines.len() - 1);
                (complete, last.first().copied())
            };

            if let Some(partial_line) = partial {
                line_remainder = partial_line.to_string();
                // Only advance byte_offset by the bytes we actually consumed (excluding partial)
                byte_offset = file_size - line_remainder.len() as u64;
            } else {
                line_remainder.clear();
                byte_offset = file_size;
            }

            // Parse complete lines
            let mut tasks_changed = false;

            for line in complete_lines {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }

                let json: serde_json::Value = match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(_) => continue,
                };

                let msg_type = json.get("type").and_then(|v| v.as_str()).unwrap_or("");

                match msg_type {
                    "user" => {
                        // Detect thinking start
                        if !is_thinking {
                            is_thinking = true;
                            event_tx.send(WatcherEvent::ThinkingStarted).await.ok();
                            debug!("[WATCHER] thinking started");
                        }

                        // Extract title from first user message text
                        if !title_sent {
                            if let Some(content) = json
                                .pointer("/message/content")
                                .and_then(|v| v.as_array())
                            {
                                for item in content {
                                    let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                                    if item_type == "text" {
                                        if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                                            let trimmed_text = text.trim();
                                            if !trimmed_text.is_empty() {
                                                // Truncate to ~60 chars for a clean title
                                                let title = if trimmed_text.len() > 60 {
                                                    let truncated = &trimmed_text[..60];
                                                    // Break at last word boundary
                                                    match truncated.rfind(' ') {
                                                        Some(pos) if pos > 20 => format!("{}...", &truncated[..pos]),
                                                        _ => format!("{}...", truncated),
                                                    }
                                                } else {
                                                    trimmed_text.to_string()
                                                };
                                                event_tx.send(WatcherEvent::TitleDetected(title.clone())).await.ok();
                                                title_sent = true;
                                                debug!("[WATCHER] title detected: {title}");
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        // Parse TaskList tool_results in user messages
                        if let Some(content) = json
                            .pointer("/message/content")
                            .and_then(|v| v.as_array())
                        {
                            for item in content {
                                let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                                if item_type != "tool_result" {
                                    continue;
                                }
                                // TaskList results come as text like:
                                // "#1 [completed] Task subject\n#2 [in_progress] Task 2"
                                let result_text = item
                                    .get("content")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");

                                if result_text.starts_with('#') && result_text.contains('[') {
                                    // Parse TaskList output format
                                    tasks.clear();
                                    task_counter = 0;
                                    for tl_line in result_text.lines() {
                                        if let Some(parsed) = parse_task_list_line(tl_line) {
                                            let key = format!("task-{}", parsed.0);
                                            task_counter = task_counter.max(parsed.0);
                                            tasks.insert(
                                                key.clone(),
                                                TrackedTask {
                                                    content: parsed.2,
                                                    status: parsed.1,
                                                    id: key,
                                                },
                                            );
                                        }
                                    }
                                    tasks_changed = true;
                                }
                            }
                        }
                    }
                    "assistant" => {
                        // Thinking stopped when we get an assistant response
                        if is_thinking {
                            is_thinking = false;
                            event_tx.send(WatcherEvent::ThinkingStopped).await.ok();
                            debug!("[WATCHER] thinking stopped");
                        }

                        // Process tool calls in assistant messages
                        if let Some(content) = json
                            .pointer("/message/content")
                            .and_then(|v| v.as_array())
                        {
                            for item in content {
                                let tool_type =
                                    item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                                if tool_type != "tool_use" {
                                    continue;
                                }
                                let tool_name =
                                    item.get("name").and_then(|v| v.as_str()).unwrap_or("");

                                match tool_name {
                                    "TodoWrite" => {
                                        if let Some(todos) =
                                            item.pointer("/input/todos").and_then(|v| v.as_array())
                                        {
                                            tasks.clear();
                                            task_counter = 0;
                                            for (i, todo) in todos.iter().enumerate() {
                                                let id = todo
                                                    .get("id")
                                                    .and_then(|v| v.as_str())
                                                    .map(|s| s.to_string())
                                                    .unwrap_or_else(|| format!("todo-{i}"));
                                                let content_str = todo
                                                    .get("content")
                                                    .and_then(|v| v.as_str())
                                                    .unwrap_or("")
                                                    .to_string();
                                                let status = todo
                                                    .get("status")
                                                    .and_then(|v| v.as_str())
                                                    .unwrap_or("pending")
                                                    .to_string();
                                                tasks.insert(
                                                    id.clone(),
                                                    TrackedTask {
                                                        content: content_str,
                                                        status,
                                                        id,
                                                    },
                                                );
                                            }
                                            tasks_changed = true;
                                        }
                                    }
                                    "TaskCreate" => {
                                        if let Some(input) = item.get("input") {
                                            task_counter += 1;
                                            let temp_id = format!("task-{}", task_counter);
                                            let subject = input
                                                .get("subject")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("Task")
                                                .to_string();
                                            tasks.insert(
                                                temp_id.clone(),
                                                TrackedTask {
                                                    content: subject,
                                                    status: "pending".to_string(),
                                                    id: temp_id,
                                                },
                                            );
                                            tasks_changed = true;
                                            debug!(
                                                "[WATCHER] TaskCreate: task-{} (total: {})",
                                                task_counter,
                                                tasks.len()
                                            );
                                        }
                                    }
                                    "TaskUpdate" => {
                                        if let Some(input) = item.get("input") {
                                            let task_id = input
                                                .get("taskId")
                                                .and_then(|v| v.as_str())
                                                .map(|s| format!("task-{s}"))
                                                .unwrap_or_default();
                                            if let Some(task) = tasks.get_mut(&task_id) {
                                                if let Some(status) = input
                                                    .get("status")
                                                    .and_then(|v| v.as_str())
                                                {
                                                    task.status = status.to_string();
                                                }
                                                if let Some(subject) = input
                                                    .get("subject")
                                                    .and_then(|v| v.as_str())
                                                {
                                                    task.content = subject.to_string();
                                                }
                                                tasks_changed = true;
                                                debug!(
                                                    "[WATCHER] TaskUpdate: {} -> {}",
                                                    task_id,
                                                    task.status
                                                );
                                            } else if !task_id.is_empty() {
                                                // If we missed TaskCreate (resume, watcher restart, etc.),
                                                // still materialize the task from TaskUpdate so todo/live activity
                                                // updates continue working.
                                                let status = input
                                                    .get("status")
                                                    .and_then(|v| v.as_str())
                                                    .unwrap_or("pending")
                                                    .to_string();
                                                let subject = input
                                                    .get("subject")
                                                    .and_then(|v| v.as_str())
                                                    .unwrap_or("Task")
                                                    .to_string();
                                                tasks.insert(
                                                    task_id.clone(),
                                                    TrackedTask {
                                                        content: subject,
                                                        status,
                                                        id: task_id.clone(),
                                                    },
                                                );
                                                tasks_changed = true;
                                                debug!(
                                                    "[WATCHER] TaskUpdate created missing task: {}",
                                                    task_id
                                                );
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    "summary" => {
                        // Claude writes summary messages with the session title:
                        // {"type":"summary","summary":"Title Text","leafUuid":"..."}
                        if let Some(summary) = json.get("summary").and_then(|v| v.as_str()) {
                            let text = summary.trim();
                            if !text.is_empty() {
                                event_tx.send(WatcherEvent::TitleDetected(text.to_string())).await.ok();
                                title_sent = true;
                                debug!("[WATCHER] summary title: {text}");
                            }
                        }
                    }
                    // Ignore progress, system, file-history-snapshot
                    _ => {}
                }

            }

            if tasks_changed {
                let todos: Vec<TodoItem> = tasks
                    .values()
                    .map(|t| TodoItem {
                        content: t.content.clone(),
                        status: t.status.clone(),
                        id: t.id.clone(),
                    })
                    .collect();
                let completed = todos.iter().filter(|t| t.status == "completed").count();
                debug!(
                    "[WATCHER] task update: {} tasks ({} completed)",
                    todos.len(),
                    completed
                );
                event_tx.send(WatcherEvent::TodoUpdate(todos)).await.ok();
            }
        }
    })
}

/// Parse a TaskList result line like `#1 [completed] Task subject`.
/// Returns (id_number, status, subject).
fn parse_task_list_line(line: &str) -> Option<(usize, String, String)> {
    let trimmed = line.trim();
    if !trimmed.starts_with('#') {
        return None;
    }

    // Format: "#1 [status] subject" or "#1 [status] (blocked) subject"
    let after_hash = &trimmed[1..];
    let space_pos = after_hash.find(' ')?;
    let id: usize = after_hash[..space_pos].parse().ok()?;

    let rest = &after_hash[space_pos + 1..];
    let bracket_open = rest.find('[')?;
    let bracket_close = rest.find(']')?;
    if bracket_close <= bracket_open {
        return None;
    }

    let status = rest[bracket_open + 1..bracket_close].to_string();
    let subject = rest[bracket_close + 1..].trim().to_string();

    Some((id, status, subject))
}

/// Read the AI-generated summary for a session from `sessions-index.json`.
///
/// Claude Code stores session metadata in this file with structure:
/// `{ "version": 1, "entries": [{ "sessionId": "...", "summary": "...", ... }] }`
fn read_session_summary(index_path: &Path, session_id: &str) -> Option<String> {
    let content = std::fs::read_to_string(index_path).ok()?;
    let json: serde_json::Value = serde_json::from_str(&content).ok()?;
    let entries = json.get("entries")?.as_array()?;
    for entry in entries {
        if entry.get("sessionId")?.as_str()? == session_id {
            let summary = entry.get("summary")?.as_str()?;
            if !summary.is_empty() {
                return Some(summary.to_string());
            }
        }
    }
    None
}

/// Read bytes from a file starting at the given offset.
fn read_from_offset(path: &Path, offset: u64) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    Some(buf)
}
