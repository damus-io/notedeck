use crate::backend::session_info::parse_session_info;
use crate::backend::shared::{self, SessionCommand, SessionHandle};
use crate::backend::task_tracker::TaskTracker;
use crate::backend::tool_summary::{
    extract_response_content, format_tool_summary, tool_description,
};
use crate::backend::traits::{AiBackend, ResponseStream};
use crate::backend::wait_tracker::WaitTracker;
use crate::file_update::FileUpdate;
use crate::messages::{
    denial_marker_for_model, denial_message_for_model, permission_reply_message,
    turn_exit_message_for_model, CliState, CompactionInfo, DaveApiResponse, PermissionResponse,
    RateLimitInfo, RateLimitStatus, RateLimitWindow, RateLimitWindowKind, RunningTool,
    SubagentInfo, SubagentProgress, TaskUsage, TranscriptKind,
};
use crate::tools::Tool;
use crate::Message;
use claude_agent_sdk_rs::{
    ClaudeAgentOptions, ClaudeClient, ContentBlock, Message as ClaudeMessage, PermissionMode,
    PermissionResult, PermissionResultAllow, PermissionResultDeny, ResultMessage, ToolResultBlock,
    ToolResultContent, ToolUseBlock, UserContentBlock, UserMessage,
};
use dashmap::DashMap;
use futures::future::BoxFuture;
use futures::StreamExt;
use notedeck::Waker;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc as tokio_mpsc;
use tokio::sync::oneshot;
use tokio::time::Instant;

/// Build a list of `UserContentBlock`s from image attachments and optional prompt text.
/// Images are placed first, then the text block (if non-empty).
fn build_content_blocks(
    images: &[crate::messages::ImageAttachment],
    prompt: &str,
) -> Vec<UserContentBlock> {
    use base64::Engine as _;
    let mut blocks: Vec<UserContentBlock> = images
        .iter()
        .filter_map(|img| {
            let b64 = base64::engine::general_purpose::STANDARD.encode(&img.bytes);
            match UserContentBlock::image_base64(&img.mime_type, &b64) {
                Ok(block) => Some(block),
                Err(err) => {
                    tracing::warn!("Skipping invalid image attachment: {}", err);
                    None
                }
            }
        })
        .collect();
    if !prompt.is_empty() {
        blocks.push(UserContentBlock::text(prompt));
    }
    blocks
}

/// Convert a ToolResultContent to a serde_json::Value for use with tool summary formatting
fn tool_result_content_to_value(content: &Option<ToolResultContent>) -> serde_json::Value {
    match content {
        Some(ToolResultContent::Text(s)) => serde_json::Value::String(s.clone()),
        Some(ToolResultContent::Blocks(blocks)) => serde_json::Value::Array(blocks.to_vec()),
        None => serde_json::Value::Null,
    }
}

/// Tool results are nested in `extra["message"]["content"]` because the SDK's
/// `UserMessage.content` field doesn't capture the inner message's content array.
pub(super) fn parse_user_content_blocks(user_msg: &UserMessage) -> Vec<ContentBlock> {
    user_msg
        .extra
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| serde_json::from_value::<ContentBlock>(v.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Whether a tool spawns a subagent. Claude Code renamed its `Task` tool to
/// `Agent`; both names still appear depending on the CLI version, and missing
/// either one silently drops that version's subagents.
fn is_subagent_tool(name: &str) -> bool {
    matches!(name, "Task" | "Agent")
}

/// Whether a tool_use requests background execution (`run_in_background: true`).
fn is_background_task(input: &serde_json::Value) -> bool {
    input
        .get("run_in_background")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// A Task/Agent tool result split at its `agentId:` trailer line.
#[derive(Debug, PartialEq, Eq)]
struct AgentIdTrailer<'a> {
    /// The subagent's id, what `SendMessage` addresses.
    agent_id: &'a str,
    /// The result with the trailer line taken out, for display.
    body: String,
}

/// Find the `agentId: <id> (…)` line the CLI appends to a Task/Agent tool
/// result (both a foreground hand-back and a background launch), and split it
/// off. `None` when there is no such line or its id is empty or not
/// alphanumeric; the caller then shows the text as it is.
fn split_agent_id(text: &str) -> Option<AgentIdTrailer<'_>> {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let Some(rest) = line.strip_prefix("agentId: ") else {
            continue;
        };
        let agent_id = rest.split_whitespace().next().unwrap_or("");
        if agent_id.is_empty() || !agent_id.chars().all(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        let body = format!("{}{}", &text[..start], &text[offset..]);
        return Some(AgentIdTrailer {
            agent_id,
            body: body.trim_end().to_string(),
        });
    }
    None
}

/// Send each text and thinking block of a subagent's forwarded assistant
/// message to its transcript, keyed by the message's `parent_tool_use_id`
/// (the launching Task/Agent tool_use id, which keys the subagent's row).
fn send_subagent_blocks(
    task_id: &str,
    content: &[ContentBlock],
    response_tx: &mpsc::Sender<DaveApiResponse>,
    waker: &Waker,
) {
    for block in content {
        let (kind, text) = match block {
            ContentBlock::Text(t) => (TranscriptKind::Text, &t.text),
            ContentBlock::Thinking(t) => (TranscriptKind::Thinking, &t.thinking),
            _ => continue,
        };
        if text.is_empty() {
            continue;
        }
        let _ = response_tx.send(DaveApiResponse::SubagentText {
            task_id: task_id.to_string(),
            kind,
            text: text.clone(),
        });
        waker.wake();
    }
}

/// A tool call the CLI has made and not yet returned a result for.
#[derive(Debug, Clone)]
pub(crate) struct PendingTool {
    pub(crate) name: String,
    pub(crate) input: serde_json::Value,
    /// The subagent (its launching tool_use id) that made the call, or `None`
    /// for the session's own call.
    pub(crate) parent: Option<String>,
}

/// The subagent whose pending call a `can_use_tool` request is for.
///
/// The CLI's request names the tool and its input but not the tool_use, so it
/// is matched against the calls still waiting on a result. A session's own
/// identical call in flight at once would make that ambiguous; the first
/// subagent match wins, which at worst shows the prompt in that subagent.
fn permission_subagent(
    pending_tools: &HashMap<String, PendingTool>,
    tool_name: &str,
    tool_input: &serde_json::Value,
) -> Option<String> {
    pending_tools
        .values()
        .find(|tool| tool.parent.is_some() && tool.name == tool_name && tool.input == *tool_input)
        .and_then(|tool| tool.parent.clone())
}

/// Process a single tool result: complete any in-flight subagent, fold the
/// harness task list into the sidebar, and forward the result to the UI.
///
/// `parent_override` is the message's `parent_tool_use_id` when set — a
/// subagent-internal result attributes to that (root) subagent regardless of
/// the foreground `subagent_stack`.
fn handle_tool_result(
    tool_result: &ToolResultBlock,
    parent_override: Option<&str>,
    pending_tools: &mut HashMap<String, PendingTool>,
    subagent_stack: &mut Vec<String>,
    task_tracker: &mut TaskTracker,
    response_tx: &mpsc::Sender<DaveApiResponse>,
    waker: &Waker,
) {
    let tool_use_id = &tool_result.tool_use_id;
    let Some(PendingTool {
        name: tool_name,
        input: tool_input,
        ..
    }) = pending_tools.remove(tool_use_id)
    else {
        return;
    };
    let result_value = tool_result_content_to_value(&tool_result.content);

    if is_subagent_tool(&tool_name) {
        handle_subagent_result(
            tool_use_id,
            &tool_input,
            &result_value,
            subagent_stack,
            response_tx,
            waker,
        );
    }

    // Fold TaskCreate/TaskUpdate into the task list sidebar (the id is
    // assigned in the result, so this has to happen at result time).
    if let Some(todos) = task_tracker.handle_tool(&tool_name, &tool_input, &result_value) {
        let _ = response_tx.send(DaveApiResponse::TodoUpdate(todos));
        waker.wake();
    }

    let file_update = FileUpdate::from_tool_call(&tool_name, &tool_input);
    shared::send_tool_result(
        &tool_name,
        &tool_input,
        &result_value,
        file_update,
        parent_override,
        subagent_stack,
        Some(tool_use_id),
        tool_result.is_error == Some(true),
        response_tx,
        waker,
    );
}

/// A Task/Agent tool result: name the subagent from its `agentId` trailer,
/// and complete it unless the result only confirms a background launch.
fn handle_subagent_result(
    tool_use_id: &str,
    tool_input: &serde_json::Value,
    result_value: &serde_json::Value,
    subagent_stack: &mut Vec<String>,
    response_tx: &mpsc::Sender<DaveApiResponse>,
    waker: &Waker,
) {
    let text = extract_response_content(result_value);
    // Both a hand-back and a background launch carry the trailer; take the id
    // before `complete_subagent` truncates the text, and keep the trailer out
    // of what is shown.
    let trailer = text.as_deref().and_then(split_agent_id);
    if let Some(trailer) = &trailer {
        let _ = response_tx.send(DaveApiResponse::SubagentIdentified {
            task_id: tool_use_id.to_string(),
            agent_id: trailer.agent_id.to_string(),
        });
        waker.wake();
    }

    // A foreground Task/Agent completion ends the current subagent. A background
    // subagent's launch produces an immediate tool result ("Async agent
    // launched successfully") that is NOT completion — it completes later via
    // `task_notification`, so skip it here.
    if is_background_task(tool_input) {
        return;
    }
    let result_text = match (trailer, text.as_deref()) {
        (Some(trailer), _) => trailer.body,
        (None, Some(text)) => text.to_string(),
        (None, None) => "completed".to_string(),
    };
    shared::complete_subagent(
        tool_use_id,
        &result_text,
        subagent_stack,
        response_tx,
        waker,
    );
}

/// Handle a `system` / `task_started` message: a background task began.
///
/// Only `local_agent` tasks (background subagents) get a sidebar entry — a
/// background `local_bash` still renders as an ordinary Bash tool result in
/// chat. A subagent resumed by `SendMessage` starts one too, keyed by that
/// call; the session folds it into the subagent's row by its `agentId`
/// (`ChatSession::resume_subagent`). The entry is keyed by the originating `tool_use_id`, which matches
/// both the `parent_tool_use_id` on the subagent's internal messages and the
/// `tool_use_id` on its eventual `task_notification`.
fn handle_task_started(
    data: &serde_json::Value,
    pending_tools: &HashMap<String, PendingTool>,
    response_tx: &mpsc::Sender<DaveApiResponse>,
    waker: &Waker,
) {
    if data.get("task_type").and_then(|v| v.as_str()) != Some("local_agent") {
        return;
    }
    let Some(tool_use_id) = data.get("tool_use_id").and_then(|v| v.as_str()) else {
        return;
    };

    // `task_started` carries a description but not the subagent type; recover
    // the type from the originating Task tool_use input still in `pending_tools`
    // (it's removed only when its launch tool result lands).
    let spawn_input = pending_tools.get(tool_use_id).map(|tool| &tool.input);
    let description = data
        .get("description")
        .and_then(|v| v.as_str())
        .or_else(|| spawn_input.and_then(|i| i.get("description").and_then(|v| v.as_str())))
        .unwrap_or("background task")
        .to_string();
    let subagent_type = spawn_input
        .and_then(|i| i.get("subagent_type").and_then(|v| v.as_str()))
        .unwrap_or("agent")
        .to_string();

    let subagent_info = SubagentInfo {
        background: true,
        // A subagent task's id is its `agentId`, which is how a resume by
        // `SendMessage` is told apart from a new subagent.
        agent_id: data
            .get("task_id")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        ..SubagentInfo::running(tool_use_id, description, subagent_type)
    };
    let _ = response_tx.send(DaveApiResponse::SubagentSpawned(subagent_info));
    waker.wake();
}

/// Forward a task's `usage` and `last_tool_name` from a `task_progress` or
/// `task_notification` as [`DaveApiResponse::SubagentProgress`], keyed by the
/// launching `tool_use_id` like the subagent's chat row. Sends nothing for a
/// message without both; one for a task that isn't a subagent (a Bash command,
/// a workflow) matches no row and is never shown.
fn send_subagent_progress(
    data: &serde_json::Value,
    response_tx: &mpsc::Sender<DaveApiResponse>,
    waker: &Waker,
) {
    let Some(tool_use_id) = data.get("tool_use_id").and_then(|v| v.as_str()) else {
        return;
    };
    let Some(usage) = data.get("usage") else {
        return;
    };
    let field = |name| usage.get(name).and_then(serde_json::Value::as_u64);
    let progress = SubagentProgress {
        task_id: tool_use_id.to_string(),
        usage: TaskUsage {
            total_tokens: field("total_tokens").unwrap_or(0),
            tool_uses: field("tool_uses").unwrap_or(0),
            duration_ms: field("duration_ms").unwrap_or(0),
        },
        last_tool_name: data
            .get("last_tool_name")
            .and_then(|v| v.as_str())
            .map(str::to_string),
    };
    let _ = response_tx.send(DaveApiResponse::SubagentProgress(progress));
    waker.wake();
}

/// Handle a `system` / `task_notification` message: a background task finished.
///
/// Completes (or fails) the subagent entry keyed by `tool_use_id`. This is the
/// authoritative completion for a background subagent — its launch tool result
/// only confirmed the task started.
fn handle_task_notification(
    data: &serde_json::Value,
    response_tx: &mpsc::Sender<DaveApiResponse>,
    waker: &Waker,
) {
    let Some(tool_use_id) = data.get("tool_use_id").and_then(|v| v.as_str()) else {
        return;
    };
    let status = data.get("status").and_then(|v| v.as_str());
    let summary = data
        .get("summary")
        .and_then(|v| v.as_str())
        .unwrap_or("completed")
        .to_string();

    let response = if status == Some("completed") {
        DaveApiResponse::SubagentCompleted {
            task_id: tool_use_id.to_string(),
            result: summary,
        }
    } else {
        DaveApiResponse::SubagentFailed {
            task_id: tool_use_id.to_string(),
            error: summary,
        }
    };
    let _ = response_tx.send(response);
    waker.wake();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelledTurnMessageAction {
    Ignore,
    FinishTurn,
    /// Not part of the turn (account state), so handled as usual.
    Handle,
}

/// Decide how to handle a Claude stream message after the user has cancelled the turn.
fn cancelled_turn_message_action(message: &ClaudeMessage) -> CancelledTurnMessageAction {
    match message {
        ClaudeMessage::Result(_) => CancelledTurnMessageAction::FinishTurn,
        // The account's rate-limit windows, which moved whether or not the
        // user wants the rest of this turn.
        ClaudeMessage::RateLimitEvent(_) => CancelledTurnMessageAction::Handle,
        // These variants are still part of the cancelled turn and must not
        // leak into chat after the user exits the tool call.
        ClaudeMessage::Assistant(_)
        | ClaudeMessage::System(_)
        | ClaudeMessage::StreamEvent(_)
        | ClaudeMessage::User(_)
        | ClaudeMessage::ToolProgress(_)
        | ClaudeMessage::ControlCancelRequest(_) => CancelledTurnMessageAction::Ignore,
    }
}

/// The chat error a turn's `Result` should show, if any.
///
/// A user who stops a turn (the Stop button, or exiting a tool call) ends it
/// on purpose, and the CLI reports that turn as `is_error` with no result
/// text. That is the user's intent, not a failure, so it shows nothing. A
/// real error with no text names its subtype rather than an opaque
/// "Unknown error".
fn result_error(result_msg: &ResultMessage, stopped_by_user: bool) -> Option<String> {
    if !result_msg.is_error || stopped_by_user {
        return None;
    }
    Some(
        result_msg
            .result
            .clone()
            .unwrap_or_else(|| format!("Claude Code ended the turn ({})", result_msg.subtype)),
    )
}

/// Handle a single message from the continuous Claude stream.
///
/// This runs for every message the CLI emits, whether it belongs to a
/// user-initiated turn or a spontaneous wake-up turn (a `run_in_background`
/// task completing). On a `Result` it emits `QueryComplete`, which is the
/// explicit turn boundary the UI keys off (the session channel stays open).
/// `stopped_by_user` says the user stopped the turn this message belongs to,
/// so its closing `Result` is not reported as an error (see [`result_error`]).
/// The model the CLI names on an assistant message it wrote itself rather
/// than the model: the output of a slash command it ran in print mode.
const SYNTHETIC_MODEL: &str = "<synthetic>";

/// Whether `msg` is a slash command's output (see [`SYNTHETIC_MODEL`]). It
/// arrives whole, with no stream deltas and zero usage, so it is neither the
/// assistant's reply nor a context-window reading.
fn is_command_reply(msg: &claude_agent_sdk_rs::AssistantMessage) -> bool {
    msg.parent_tool_use_id.is_none() && msg.message.model.as_deref() == Some(SYNTHETIC_MODEL)
}

/// The text blocks of an assistant message, joined by blank lines.
fn assistant_text(msg: &claude_agent_sdk_rs::AssistantMessage) -> String {
    let mut text = String::new();
    for block in &msg.message.content {
        let ContentBlock::Text(block) = block else {
            continue;
        };
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(block.text.trim());
    }
    text
}

fn handle_stream_message(
    message: ClaudeMessage,
    response_tx: &mpsc::Sender<DaveApiResponse>,
    waker: &Waker,
    pending_tools: &mut HashMap<String, PendingTool>,
    subagent_stack: &mut Vec<String>,
    task_tracker: &mut TaskTracker,
    stopped_by_user: bool,
) {
    match message {
        ClaudeMessage::Assistant(assistant_msg) if is_command_reply(&assistant_msg) => {
            let text = assistant_text(&assistant_msg);
            if !text.is_empty() {
                let _ = response_tx.send(DaveApiResponse::CommandReply(text));
                waker.wake();
            }
        }
        ClaudeMessage::Assistant(assistant_msg) => {
            // A subagent's own message (forwarded with its parent's tool_use
            // id): its prose and thinking belong to its transcript, and its
            // usage is the subagent's context window, not this session's.
            let subagent_parent = assistant_msg.parent_tool_use_id.as_deref();
            if let Some(task_id) = subagent_parent {
                send_subagent_blocks(task_id, &assistant_msg.message.content, response_tx, waker);
            }

            // Emit a per-turn UsageUpdate so the context bar
            // reflects the current context window state.
            // input_tokens alone is wrong when caching is active —
            // actual context = input + cache_creation + cache_read.
            if let Some(usage) = assistant_msg
                .message
                .usage
                .as_ref()
                .filter(|_| subagent_parent.is_none())
            {
                let extract = |key: &str| usage.get(key).and_then(|v| v.as_u64()).unwrap_or(0);
                let usage_info = crate::messages::UsageInfo {
                    input_tokens: extract("input_tokens"),
                    cache_creation_input_tokens: extract("cache_creation_input_tokens"),
                    cache_read_input_tokens: extract("cache_read_input_tokens"),
                    output_tokens: extract("output_tokens"),
                    ..Default::default()
                };
                let _ = response_tx.send(DaveApiResponse::UsageUpdate(usage_info));
                waker.wake();
            }

            for block in &assistant_msg.message.content {
                if let ContentBlock::ToolUse(ToolUseBlock { id, name, input }) = block {
                    pending_tools.insert(
                        id.clone(),
                        PendingTool {
                            name: name.clone(),
                            input: input.clone(),
                            // The same attribution `send_tool_result` gives
                            // the result: the forwarded parent, else the
                            // foreground subagent running.
                            parent: assistant_msg
                                .parent_tool_use_id
                                .clone()
                                .or_else(|| subagent_stack.last().cloned()),
                        },
                    );

                    // Emit SubagentSpawned for foreground Task/Agent tool calls. A
                    // background subagent (`run_in_background`) is spawned from
                    // its `task_started` system message instead — it outlives
                    // this turn and completes on a wake-up, so it must not join
                    // the foreground `subagent_stack` nor complete on its launch
                    // tool result.
                    if is_subagent_tool(name) && !is_background_task(input) {
                        let description = input
                            .get("description")
                            .and_then(|v| v.as_str())
                            .unwrap_or("task")
                            .to_string();
                        let subagent_type = input
                            .get("subagent_type")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown")
                            .to_string();

                        subagent_stack.push(id.clone());
                        let subagent_info =
                            SubagentInfo::running(id.clone(), description, subagent_type);
                        let _ = response_tx.send(DaveApiResponse::SubagentSpawned(subagent_info));
                        waker.wake();
                    }

                    // Emit TodoUpdate for TodoWrite tool calls
                    if name == "TodoWrite" {
                        let _ = response_tx.send(DaveApiResponse::TodoUpdate(input.clone()));
                        waker.wake();
                    }

                    // Emit an in-flight "running" row for a generic foreground
                    // tool so the user sees which tool is executing before its
                    // result lands. Task/Agent/TodoWrite already surface their own
                    // rows, and a subagent-internal tool (a set
                    // `parent_tool_use_id`, or a non-empty foreground
                    // `subagent_stack`) folds into its subagent instead of chat.
                    // This foreground test MUST match `send_tool_result`'s
                    // `parent_task_id` rule so every emitted running row is
                    // guaranteed a foreground result that resolves it in place.
                    let is_foreground =
                        assistant_msg.parent_tool_use_id.is_none() && subagent_stack.is_empty();
                    if !is_subagent_tool(name) && name != "TodoWrite" && is_foreground {
                        let summary = format_tool_summary(name, input, &serde_json::Value::Null);
                        let _ = response_tx.send(DaveApiResponse::ToolRunning(RunningTool {
                            description: tool_description(name, input),
                            ..RunningTool::new(id.clone(), name.clone(), summary)
                        }));
                        waker.wake();
                    }
                }
            }
        }
        // A subagent's partial deltas are not the parent's text. Its whole
        // blocks arrive as forwarded assistant messages (above), so the
        // deltas are dropped rather than routed twice.
        ClaudeMessage::StreamEvent(event) if event.parent_tool_use_id.is_some() => {}
        ClaudeMessage::StreamEvent(event) => {
            if let Some(event_type) = event.event.get("type").and_then(|v| v.as_str()) {
                if event_type == "content_block_delta" {
                    if let Some(text) = event
                        .event
                        .get("delta")
                        .and_then(|d| d.get("text"))
                        .and_then(|t| t.as_str())
                    {
                        if response_tx
                            .send(DaveApiResponse::Token(text.to_string()))
                            .is_err()
                        {
                            tracing::error!("Failed to send token to UI");
                        }
                        waker.wake();
                    }
                }
            }
        }
        ClaudeMessage::Result(result_msg) => {
            if let Some(error_text) = result_error(&result_msg, stopped_by_user) {
                let _ = response_tx.send(DaveApiResponse::Failed(error_text));
            }

            // Extract usage metrics
            tracing::debug!(
                "ResultMessage usage: {:?}, total_cost_usd: {:?}, num_turns: {}",
                result_msg.usage,
                result_msg.total_cost_usd,
                result_msg.num_turns
            );
            let usage_info = result_msg
                .usage
                .as_ref()
                .map(|u| {
                    let extract = |key: &str| u.get(key).and_then(|v| v.as_u64()).unwrap_or(0);
                    crate::messages::UsageInfo {
                        input_tokens: extract("input_tokens"),
                        cache_creation_input_tokens: extract("cache_creation_input_tokens"),
                        cache_read_input_tokens: extract("cache_read_input_tokens"),
                        output_tokens: extract("output_tokens"),
                        cost_usd: result_msg.total_cost_usd,
                        num_turns: result_msg.num_turns,
                    }
                })
                .unwrap_or_else(|| crate::messages::UsageInfo {
                    cost_usd: result_msg.total_cost_usd,
                    num_turns: result_msg.num_turns,
                    ..Default::default()
                });
            let _ = response_tx.send(DaveApiResponse::QueryComplete(usage_info));
        }
        ClaudeMessage::User(user_msg) => {
            // A subagent's internal tool results carry `parent_tool_use_id` =
            // the originating (root) Task tool_use id, which is the key of its
            // sidebar entry. Route by it so background-subagent output folds
            // into the right entry even though it arrives on a wake-up turn with
            // no foreground `subagent_stack` context.
            let parent_override = user_msg.parent_tool_use_id.as_deref();
            for block in parse_user_content_blocks(&user_msg) {
                if let ContentBlock::ToolResult(tool_result) = block {
                    handle_tool_result(
                        &tool_result,
                        parent_override,
                        pending_tools,
                        subagent_stack,
                        task_tracker,
                        response_tx,
                        waker,
                    );
                }
            }
        }
        ClaudeMessage::System(system_msg) => {
            // Handle system init message - extract session info
            if system_msg.subtype == "init" {
                let session_info = parse_session_info(&system_msg);
                let _ = response_tx.send(DaveApiResponse::SessionInfo(session_info));
                waker.wake();
            } else if system_msg.subtype == "status" {
                // Handle status messages (compaction start/end)
                let status = system_msg.data.get("status").and_then(|v| v.as_str());
                if status == Some("compacting") {
                    let _ = response_tx.send(DaveApiResponse::CompactionStarted);
                    waker.wake();
                }
                // status: null means compaction finished (handled by compact_boundary)
            } else if system_msg.subtype == "compact_boundary" {
                // Compaction completed - extract token savings info
                tracing::debug!("compact_boundary data: {:?}", system_msg.data);
                let pre_tokens = system_msg
                    .data
                    .get("pre_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let info = CompactionInfo { pre_tokens };
                let _ = response_tx.send(DaveApiResponse::CompactionComplete(info));
                waker.wake();
            } else if system_msg.subtype == "task_started" {
                handle_task_started(&system_msg.data, pending_tools, response_tx, waker);
            } else if system_msg.subtype == "task_progress" {
                send_subagent_progress(&system_msg.data, response_tx, waker);
            } else if system_msg.subtype == "task_notification" {
                send_subagent_progress(&system_msg.data, response_tx, waker);
                handle_task_notification(&system_msg.data, response_tx, waker);
            } else {
                tracing::debug!("Received system message subtype: {}", system_msg.subtype);
            }
        }
        ClaudeMessage::ToolProgress(progress) => {
            // Incremental progress from a long-running tool, emitted before its
            // final `tool_result`. There's no in-flight progress UI yet (that's
            // tracked separately), so just log it rather than dropping the
            // stream on an unknown variant.
            tracing::debug!(
                "tool_progress for tool_use_id={:?} parent={:?}",
                progress.tool_use_id,
                progress.parent_tool_use_id,
            );
        }
        ClaudeMessage::RateLimitEvent(event) => {
            let info = rate_limit_info(&event.rate_limit_info);
            let _ = response_tx.send(DaveApiResponse::RateLimit(info));
            waker.wake();
        }
        ClaudeMessage::ControlCancelRequest(_) => {
            // Ignore internal control messages
        }
    }
}

/// The account's rate-limit state from a `rate_limit_event`'s info, in the
/// backend-neutral shape the inspector keeps. A window type or status this
/// version doesn't know is dropped (an unknown status reads as allowed).
fn rate_limit_info(info: &claude_agent_sdk_rs::RateLimitInfo) -> RateLimitInfo {
    use claude_agent_sdk_rs::RateLimitStatus as Wire;
    let windows = info.unified_windows.as_ref();
    let window = |pick: fn(&claude_agent_sdk_rs::RateLimitWindows) -> Option<_>| {
        windows
            .and_then(pick)
            .map(|w: claude_agent_sdk_rs::RateLimitWindow| RateLimitWindow {
                utilization: w.utilization,
                resets_at: w.resets_at.max(0) as u64,
            })
    };
    RateLimitInfo {
        status: match info.status {
            Wire::AllowedWarning => RateLimitStatus::AllowedWarning,
            Wire::Rejected => RateLimitStatus::Rejected,
            Wire::Allowed | Wire::Unknown => RateLimitStatus::Allowed,
        },
        limiting: info
            .rate_limit_type
            .as_deref()
            .and_then(RateLimitWindowKind::from_wire),
        utilization: info.utilization,
        resets_at: info.resets_at.map(|t| t.max(0) as u64),
        five_hour: window(|w| w.five_hour),
        seven_day: window(|w| w.seven_day),
        seven_day_overage_included: window(|w| w.seven_day_overage_included),
    }
}

/// How a user's denial reply reached the model.
///
/// A denial's `PermissionResultDeny.message` is surfaced to the model as the
/// tool call's *error* — the same channel that carries `No such file or
/// directory`. Text arriving there cannot prove who wrote it: an injection can
/// print any wrapper the real code prints. So the user's words go somewhere the
/// transport itself vouches for them (a real user turn) and the tool result is
/// left with a marker that asserts nothing.
enum ReplyDelivery {
    /// The user typed nothing. Nothing to deliver; the marker stands alone.
    NoReply,
    /// The reply went out as its own user turn. The tool result carries no user
    /// prose at all — the preferred shape.
    SentAsUserTurn,
    /// The user turn could not be written. Fall back to embedding their words
    /// in the tool result behind the attribution framing: weaker provenance,
    /// but better than dropping what they said.
    Undeliverable,
}

/// Deliver a user's denial reply as a real user turn in the conversation.
///
/// This is the same mechanism the allow-with-message path uses — the SDK writes
/// a `{"type":"user",...}` line to the CLI, indistinguishable on the wire from
/// the user typing it — which is exactly why it fixes the provenance problem
/// that framing alone cannot.
async fn deliver_denial_reply(
    client: &ClaudeClient,
    session_id: &str,
    reason: &str,
) -> ReplyDelivery {
    // Canned placeholders ("User denied", "Denied by remote") are synthesized
    // when the user typed nothing. Sending one as a user turn would put words
    // in their mouth.
    let Some(text) = permission_reply_message(Some(reason)) else {
        return ReplyDelivery::NoReply;
    };

    match client
        .query_with_content_and_session(vec![UserContentBlock::text(text.as_str())], session_id)
        .await
    {
        Ok(()) => ReplyDelivery::SentAsUserTurn,
        Err(err) => {
            tracing::error!("Failed to deliver denial reply as a user turn: {}", err);
            ReplyDelivery::Undeliverable
        }
    }
}

/// Build the SDK denial for a user's deny decision, given how their reply was
/// delivered.
///
/// Split out from [`handle_permission_request`] so the provenance contract is
/// testable without a live SDK client.
fn user_denial(reason: &str, delivery: ReplyDelivery) -> PermissionResultDeny {
    let message = match delivery {
        ReplyDelivery::NoReply => denial_marker_for_model(false).to_string(),
        ReplyDelivery::SentAsUserTurn => denial_marker_for_model(true).to_string(),
        ReplyDelivery::Undeliverable => denial_message_for_model(Some(reason)),
    };
    PermissionResultDeny {
        message,
        interrupt: false,
    }
}

/// Build the SDK denial for a tool call the user exited, which also cancels the
/// turn.
///
/// Unlike a plain deny this cannot hand the reply to a user turn:
/// [`cancelled_turn_message_action`] suppresses every stream message after a
/// cancel until the turn's `Result`, so an injected turn would be swallowed —
/// or worse, start a turn that then gets suppressed. The user's words stay in
/// the tool result behind the attribution framing, which is the weaker
/// provenance but the only one available on this path.
fn user_turn_exit(reason: &str) -> PermissionResultDeny {
    PermissionResultDeny {
        message: turn_exit_message_for_model(Some(reason)),
        interrupt: true,
    }
}

/// Handle a permission request forwarded from the `can_use_tool` callback.
///
/// Forwards the request to the UI and relays the user's decision back to the
/// SDK. If the user exits the tool (Cancel) or the channel closes, the current
/// turn is cancelled: `*cancel_current_turn` is set and the client is
/// interrupted so the in-flight turn stops cleanly.
async fn handle_permission_request(
    perm_req: PermissionRequestInternal,
    subagent: Option<String>,
    client: &ClaudeClient,
    session_id: &str,
    response_tx: &mpsc::Sender<DaveApiResponse>,
    waker: &Waker,
    cancel_current_turn: &mut bool,
) {
    if shared::should_auto_accept(&perm_req.tool_name, &perm_req.tool_input) {
        let _ = perm_req
            .response_tx
            .send(PermissionResult::Allow(PermissionResultAllow::default()));
        return;
    }

    let ui_resp_rx = match shared::forward_subagent_permission_to_ui(
        &perm_req.tool_name,
        perm_req.tool_input.clone(),
        subagent,
        response_tx,
        waker,
    ) {
        Some(rx) => rx,
        None => {
            let _ = perm_req
                .response_tx
                .send(PermissionResult::Deny(PermissionResultDeny {
                    message: "UI channel closed".to_string(),
                    interrupt: true,
                }));
            return;
        }
    };

    // Wait for the UI response. Permission requests should remain pending until
    // the user explicitly answers or the channel closes.
    let tool_name = perm_req.tool_name.clone();
    let (result, should_cancel_turn) = match ui_resp_rx.await {
        Ok(PermissionResponse::Allow { message }) => {
            if let Some(msg) = &message {
                tracing::debug!("User allowed tool {} with message: {}", tool_name, msg);
                // Inject user message into conversation so AI sees it
                if let Err(err) = client
                    .query_with_content_and_session(
                        vec![UserContentBlock::text(msg.as_str())],
                        session_id,
                    )
                    .await
                {
                    tracing::error!("Failed to inject user message: {}", err);
                    (
                        PermissionResult::Deny(PermissionResultDeny {
                            message: "The user approved this tool with a condition, but the condition could not be delivered. Deny to prevent unconditional execution. Ask the user to try again.".to_string(),
                            interrupt: false,
                        }),
                        false,
                    )
                } else {
                    (
                        PermissionResult::Allow(PermissionResultAllow::default()),
                        false,
                    )
                }
            } else {
                tracing::debug!("User allowed tool: {}", tool_name);
                (
                    PermissionResult::Allow(PermissionResultAllow::default()),
                    false,
                )
            }
        }
        Ok(PermissionResponse::Deny { reason }) => {
            tracing::debug!("User denied tool {}: {}", tool_name, reason);
            // Send the user's words as a real user turn *before* answering the
            // permission request, so the model reads them where human input
            // belongs rather than in the tool's error field.
            let delivery = deliver_denial_reply(client, session_id, &reason).await;
            (
                PermissionResult::Deny(user_denial(&reason, delivery)),
                false,
            )
        }
        Ok(PermissionResponse::Cancel { reason }) => {
            tracing::debug!(
                "User exited tool {} and cancelled the turn: {}",
                tool_name,
                reason
            );
            (PermissionResult::Deny(user_turn_exit(&reason)), true)
        }
        Err(_) => {
            tracing::error!("Permission response channel closed");
            (
                PermissionResult::Deny(PermissionResultDeny {
                    message: "Permission request cancelled".to_string(),
                    interrupt: true,
                }),
                true,
            )
        }
    };
    let _ = perm_req.response_tx.send(result);
    if should_cancel_turn {
        *cancel_current_turn = true;
        if let Err(err) = client.interrupt().await {
            tracing::error!(
                "Failed to interrupt Claude session {} after tool exit: {}",
                session_id,
                err
            );
        }
    }
}

pub struct ClaudeBackend {
    /// Registry of active sessions (using dashmap for lock-free access)
    sessions: DashMap<String, SessionHandle>,
}

impl Default for ClaudeBackend {
    fn default() -> Self {
        Self {
            sessions: DashMap::new(),
        }
    }
}

impl ClaudeBackend {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Permission request forwarded from the callback to the actor
struct PermissionRequestInternal {
    tool_name: String,
    tool_input: serde_json::Value,
    response_tx: oneshot::Sender<PermissionResult>,
}

/// How long a session's Claude CLI may sit idle before its actor stops it.
///
/// Each CLI is a node process holding hundreds of MB, and a session keeps its
/// actor until the session is deleted, so a long `/autowork` chain leaves dozens
/// of finished sessions' CLIs resident. Stopping an idle one is free to undo:
/// the next query reconnects with `--resume` (see [`session_actor`]).
const IDLE_REAP_AFTER: Duration = Duration::from_secs(60 * 60);

/// Decides when a session's Claude CLI has been idle long enough to stop.
///
/// The CLI is only stopped between turns with nothing waiting to resume the
/// session: a `run_in_background` task or a cron lives inside the CLI process
/// and would die with it, and an armed wake-up holds it until it is due. A
/// pending permission prompt needs no tracking here — the actor awaits
/// the user's answer inline, so it is not waiting on the idle timer meanwhile.
struct IdleTracker {
    /// The last command or CLI message the session saw.
    last_activity: Instant,
    /// A turn (user-initiated or a background-task wake-up) has started and
    /// its `Result` has not arrived yet.
    turn_active: bool,
    /// What will resume the session between turns (see [`WaitTracker`]).
    waits: WaitTracker,
}

impl IdleTracker {
    fn new(now: Instant) -> Self {
        Self {
            last_activity: now,
            turn_active: false,
            waits: WaitTracker::default(),
        }
    }

    /// Something happened that isn't a turn starting (a permission answer, a
    /// mode change, an interrupt).
    fn touch(&mut self, now: Instant) {
        self.last_activity = now;
    }

    /// A query was handed to the CLI, so a turn is underway until its `Result`.
    fn turn_started(&mut self, now: Instant) {
        self.last_activity = now;
        self.turn_active = true;
    }

    /// Account for one message from the CLI. Returns whether it started a
    /// wake-up turn: one no query of ours began.
    fn on_message(&mut self, now: Instant, message: &ClaudeMessage) -> bool {
        self.last_activity = now;
        let now_unix = crate::session::now_unix();
        self.waits.on_message(now, now_unix, message);
        match message {
            ClaudeMessage::Result(_) => self.turn_active = false,
            // Turn content. A wake-up turn starts with no command from us, so
            // its first message is what marks it underway.
            ClaudeMessage::Assistant(_)
            | ClaudeMessage::User(_)
            | ClaudeMessage::StreamEvent(_)
                if !self.turn_active =>
            {
                self.turn_active = true;
                self.waits.wakeup_turn_started(now_unix);
                return true;
            }
            _ => {}
        }
        false
    }

    /// The CLI is gone, and with it any turn or background task it was
    /// running. Returns whether that cut off work in flight.
    fn cli_lost(&mut self, now: Instant) -> bool {
        let work_lost = self.turn_active || self.waits.waiting_on().background_tasks > 0;
        self.last_activity = now;
        self.turn_active = false;
        self.waits.clear();
        work_lost
    }

    /// When the CLI may be stopped, or `None` while work is outstanding. An
    /// armed wake-up pushes the window out to an idle stretch after it is due.
    fn deadline(&self) -> Option<Instant> {
        if self.turn_active || self.waits.holds_cli() {
            return None;
        }
        let from = match self.waits.wakeup_at() {
            Some(at) => at.max(self.last_activity),
            None => self.last_activity,
        };
        Some(from + IDLE_REAP_AFTER)
    }
}

/// Session state that must outlive any one CLI connection, since an idle CLI
/// is stopped and a fresh one resumed in its place.
struct ActorState {
    /// Refreshed from each Query/Compact command so wake-up turns (which
    /// carry no command) can still request repaints.
    waker: Waker,
    /// `pending_tools`/`subagent_stack` must outlive a single turn: a
    /// `run_in_background` task's tool_use lands in one turn while its
    /// tool_result / completion lands in a later wake-up turn, so attribution
    /// needs them to survive across turns.
    pending_tools: HashMap<String, PendingTool>,
    subagent_stack: Vec<String>,
    /// Tracks the harness task list across turns. `TaskCreate`/`TaskUpdate`
    /// are incremental, so this must outlive the per-query loop.
    task_tracker: TaskTracker,
    /// Set when the user exits a tool call; suppresses the rest of that turn's
    /// messages until its `Result`, then clears at the turn boundary.
    cancel_current_turn: bool,
    /// Set when the user stops the running turn (Stop, or a tool exit); tells
    /// the turn's closing `Result` not to surface as an error. Cleared at that
    /// `Result` and by the next user turn.
    stopped_by_user: bool,
    idle: IdleTracker,
    /// The mode the next CLI starts in: the spawn-time mode, then whatever the
    /// user last switched to, so a resumed CLI keeps the mode the UI shows.
    permission_mode: PermissionMode,
    /// The Claude CLI session to `--resume` when (re)connecting: the one the
    /// session was restored from, then whatever the CLI's `init` reports.
    cli_session_id: Option<String>,
    /// The model the next CLI starts with: the spawn-time model, then the one
    /// the latest query carried. A `/model` switches the running CLI by
    /// itself; this keeps the switch when an idle stop restarts the CLI.
    model: Option<String>,
    /// The CLI process state last sent to the UI, so it is resent only when
    /// it changes.
    cli_state_sent: Option<CliState>,
}

impl ActorState {
    /// A session's state before its first CLI starts.
    fn new(
        waker: Waker,
        permission_mode: PermissionMode,
        cli_session_id: Option<String>,
        model: Option<String>,
    ) -> Self {
        Self {
            waker,
            pending_tools: HashMap::new(),
            subagent_stack: Vec::new(),
            task_tracker: TaskTracker::new(),
            cancel_current_turn: false,
            stopped_by_user: false,
            idle: IdleTracker::new(Instant::now()),
            permission_mode,
            cli_session_id,
            model,
            cli_state_sent: None,
        }
    }

    /// Take the model a query carries as the one the next CLI starts with.
    fn note_query_model(&mut self, cmd: &SessionCommand) {
        if let SessionCommand::Query {
            model: Some(model), ..
        } = cmd
        {
            self.model = Some(model.clone());
        }
    }

    /// Note what a CLI message says about the session before it is handled,
    /// and tell the UI when a wake-up turn starts or what the session waits
    /// on changes. Both go out ahead of the message's own content.
    fn observe(&mut self, message: &ClaudeMessage, response_tx: &mpsc::Sender<DaveApiResponse>) {
        if self.idle.on_message(Instant::now(), message) {
            let _ = response_tx.send(DaveApiResponse::WakeupTurnStarted);
            self.waker.wake();
        }
        self.report_waits(response_tx);
        if let ClaudeMessage::System(system_msg) = message {
            if system_msg.subtype == "init" {
                if let Some(id) = &system_msg.session_id {
                    self.cli_session_id = Some(id.clone());
                }
            }
        }
    }

    /// Tell the UI whether a CLI is running and when the idle reaper will
    /// stop it, if that changed since last sent.
    ///
    /// The deadline is an [`Instant`]; it goes out as Unix seconds, and a
    /// move of a second or two is the two clocks being read a moment apart,
    /// not news.
    fn report_cli_state(&mut self, connected: bool, response_tx: &mpsc::Sender<DaveApiResponse>) {
        let reap_at = if connected {
            self.idle.deadline().map(|deadline| {
                crate::session::now_unix()
                    + deadline.saturating_duration_since(Instant::now()).as_secs()
            })
        } else {
            None
        };
        let state = CliState { connected, reap_at };
        if self
            .cli_state_sent
            .is_some_and(|sent| cli_state_unchanged(sent, state))
        {
            return;
        }
        self.cli_state_sent = Some(state);
        let _ = response_tx.send(DaveApiResponse::CliState(state));
        self.waker.wake();
    }

    /// Send what the session waits on, and the entries behind it, if either
    /// changed since last sent.
    fn report_waits(&mut self, response_tx: &mpsc::Sender<DaveApiResponse>) {
        let waiting_on = self.idle.waits.take_change();
        let entries = self.idle.waits.take_entries_change();
        if waiting_on.is_none() && entries.is_none() {
            return;
        }
        if let Some(waiting_on) = waiting_on {
            let _ = response_tx.send(DaveApiResponse::WaitingOn(waiting_on));
        }
        if let Some(entries) = entries {
            let _ = response_tx.send(DaveApiResponse::BackgroundWork(entries));
        }
        self.waker.wake();
    }
}

/// Whether `new` says nothing `sent` didn't: the same connection, and a reap
/// time within a couple of seconds of it.
fn cli_state_unchanged(sent: CliState, new: CliState) -> bool {
    sent.connected == new.connected
        && match (sent.reap_at, new.reap_at) {
            (Some(a), Some(b)) => a.abs_diff(b) <= 2,
            (a, b) => a == b,
        }
}

/// Why [`run_connected`] stopped driving its CLI.
enum ConnectedExit {
    /// The session was shut down, or the backend dropped its handle.
    Shutdown,
    /// The CLI's output ended: it exited, or the SDK stopped reading it.
    StreamClosed {
        /// The SDK's error just before the end, if the stream did not end
        /// cleanly (an unreadable or over-long line, a read error).
        error: Option<String>,
    },
    /// Nothing happened for [`IDLE_REAP_AFTER`]; the CLI can be stopped.
    Idle,
}

/// Sleep until `deadline`, or forever when there is none.
async fn sleep_until_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// The largest single line of Claude CLI output (one JSON message) a session
/// accepts.
///
/// The SDK's 10 MB default is too small for real tool results. An image Read
/// carries its base64 twice on one line (~1.3 MB for a 500 KB screenshot, so
/// a full-size image is over 10 MB), and a PDF Read can be larger still. The
/// cap is there to bound memory against a runaway line, not to trim
/// legitimate output. A line over it ends the CLI's stream, which the actor
/// reports as a lost turn (see [`report_lost_cli`]).
const MAX_CLI_LINE_BYTES: usize = 128 * 1024 * 1024;

/// The Claude CLI options a session's every connection starts from, before
/// the per-session cwd/model/env and per-connection resume id and mode.
///
/// `max_buffer_size` limits each line the CLI writes (see
/// [`MAX_CLI_LINE_BYTES`]). Before the SDK made it per-line it was a lifetime
/// total, and a session went silent for good after 10 MB of output
/// (headway:dave/code-hollow-spy).
fn session_base_options(
    can_use_tool: claude_agent_sdk_rs::CanUseToolCallback,
) -> ClaudeAgentOptions {
    // A stderr callback to prevent the subprocess from blocking
    let stderr_callback = Arc::new(|msg: String| {
        tracing::trace!("Claude CLI stderr: {}", msg);
    });

    let mut options = ClaudeAgentOptions::builder()
        .stderr_callback(stderr_callback)
        .can_use_tool(can_use_tool)
        .include_partial_messages(true)
        .max_buffer_size(MAX_CLI_LINE_BYTES)
        .build();
    // A subagent's own text and thinking arrive as whole assistant messages
    // tagged with its `parent_tool_use_id`, so they can fill its transcript
    // (see `send_subagent_blocks`) rather than vanish.
    options
        .extra_args
        .insert(FORWARD_SUBAGENT_TEXT_FLAG.to_string(), None);
    // Lets `m d` switch a running CLI into bypassPermissions. Without it the
    // CLI refuses the switch (`bypass_not_launched`) unless it was started in
    // that mode. It starts nothing in bypass by itself: the mode is still
    // whatever the session sets.
    options
        .extra_args
        .insert(ALLOW_BYPASS_FLAG.to_string(), None);
    // notedeck's own `ANTHROPIC_API_KEY` is for Dave's chat backend. Inherited,
    // it would put the CLI on API-key auth instead of the user's claude.ai login,
    // which also drops their claude.ai connectors. The CLI reads empty as unset,
    // and a `session_env` or profile value, layered on later, still wins.
    options
        .env
        .insert("ANTHROPIC_API_KEY".to_string(), String::new());
    options
}

/// The CLI flag that forwards subagent text and thinking blocks.
const FORWARD_SUBAGENT_TEXT_FLAG: &str = "forward-subagent-text";

/// The CLI flag that lets a running session be switched into
/// bypassPermissions.
const ALLOW_BYPASS_FLAG: &str = "allow-dangerously-skip-permissions";

/// Session actor task that owns the session's Claude CLI.
///
/// The CLI is started lazily by the first Query or Compact, stopped after
/// [`IDLE_REAP_AFTER`] of inactivity, and started again — resuming the same
/// CLI session — by the next one. The actor itself, and with it the UI's
/// response channel, lives until the session is shut down, so stopping an
/// idle CLI is invisible to the UI.
#[allow(clippy::too_many_arguments)]
async fn session_actor(
    session_id: String,
    session_env: BTreeMap<String, String>,
    cwd: Option<PathBuf>,
    resume_session_id: Option<String>,
    model: Option<String>,
    // The permission mode the CLI subprocess starts in. Mirrors the session's UI
    // mode at spawn time so a session shown as `Auto` actually runs the CLI in
    // `Auto` — not `Default` until the user cycles the mode.
    permission_mode: PermissionMode,
    mut command_rx: tokio_mpsc::Receiver<SessionCommand>,
    // The session-lifetime UI channel. Created once when the actor is spawned and
    // used for every turn — user-initiated AND spontaneous wake-up turns — so
    // background-task completions reach the UI even between user queries.
    response_tx: mpsc::Sender<DaveApiResponse>,
    // Fallback egui context; refreshed from each Query/Compact command so
    // wake-up turns (which carry no command) can still request repaints.
    initial_waker: Waker,
) {
    // Permission channel - the callback sends to perm_tx, actor receives on perm_rx
    let (perm_tx, mut perm_rx) = tokio_mpsc::channel::<PermissionRequestInternal>(16);

    // Create the can_use_tool callback that forwards to our permission channel
    let can_use_tool: Arc<
        dyn Fn(
                String,
                serde_json::Value,
                claude_agent_sdk_rs::ToolPermissionContext,
            ) -> BoxFuture<'static, PermissionResult>
            + Send
            + Sync,
    > = Arc::new({
        let perm_tx = perm_tx.clone();
        move |tool_name: String,
              tool_input: serde_json::Value,
              _context: claude_agent_sdk_rs::ToolPermissionContext| {
            let perm_tx = perm_tx.clone();
            Box::pin(async move {
                let (resp_tx, resp_rx) = oneshot::channel();
                if perm_tx
                    .send(PermissionRequestInternal {
                        tool_name: tool_name.clone(),
                        tool_input,
                        response_tx: resp_tx,
                    })
                    .await
                    .is_err()
                {
                    return PermissionResult::Deny(PermissionResultDeny {
                        message: "Session actor channel closed".to_string(),
                        interrupt: true,
                    });
                }
                // Wait for response from session actor (which forwards from UI)
                match resp_rx.await {
                    Ok(result) => result,
                    Err(_) => PermissionResult::Deny(PermissionResultDeny {
                        message: "Permission response cancelled".to_string(),
                        interrupt: true,
                    }),
                }
            })
        }
    });

    // The options every connection shares; the resume id and permission mode
    // are filled in per connection from `ActorState`.
    let mut base_options = session_base_options(can_use_tool);
    base_options.cwd = cwd;
    // Export the session env (the configured `session_env` plus this session's
    // agentium identity; see `shared::session_env`) into the spawned CLI.
    base_options.env.extend(session_env);

    let mut state = ActorState::new(initial_waker, permission_mode, resume_session_id, model);

    serve_session(
        &session_id,
        &base_options,
        &mut command_rx,
        &mut perm_rx,
        &response_tx,
        &mut state,
    )
    .await;
    tracing::debug!("Session {} actor exited", session_id);
}

/// Run the session's CLI connections until the session shuts down.
///
/// A CLI is started (resuming the session's CLI session, if it has one) for
/// the first Query or Compact, and stopped when it goes idle or its output
/// ends. Either way the session goes dormant until the next command, which
/// starts a fresh CLI.
async fn serve_session(
    session_id: &str,
    base_options: &ClaudeAgentOptions,
    command_rx: &mut tokio_mpsc::Receiver<SessionCommand>,
    perm_rx: &mut tokio_mpsc::Receiver<PermissionRequestInternal>,
    response_tx: &mpsc::Sender<DaveApiResponse>,
    state: &mut ActorState,
) {
    // No CLI runs until there is something for it to do.
    while let Some(wake_cmd) = wait_dormant(command_rx, state).await {
        state.note_query_model(&wake_cmd);
        let mut options = base_options.clone();
        options.resume = state.cli_session_id.clone();
        options.model = state.model.clone();
        options.permission_mode = Some(state.permission_mode);
        if let Some(resume_id) = &options.resume {
            tracing::info!(
                "Session {} will resume Claude session: {}",
                session_id,
                resume_id
            );
        }

        let mut client = ClaudeClient::new(options);
        if let Err(err) = client.connect().await {
            tracing::error!("Session {} failed to connect: {}", session_id, err);
            // Report the failure for the command that needed the CLI, then stay
            // dormant so the next one retries.
            let _ = response_tx.send(DaveApiResponse::Failed(format!(
                "Failed to connect to Claude: {}",
                err
            )));
            state.waker.wake();
            continue;
        }
        tracing::debug!("Session {} connected successfully", session_id);
        // The CLI's command and model lists, for the slash-command popup.
        if let Some(info) = client.get_server_info() {
            let _ = response_tx.send(DaveApiResponse::ServerInfo(info));
            state.waker.wake();
        }

        let exit = run_connected(
            &client,
            wake_cmd,
            session_id,
            command_rx,
            perm_rx,
            response_tx,
            state,
        )
        .await;

        if let Err(err) = client.disconnect().await {
            tracing::warn!("Error disconnecting session {}: {}", session_id, err);
        }
        state.report_cli_state(false, response_tx);

        match exit {
            ConnectedExit::Idle => {
                // Only a wake-up that never fired can be left; it will not
                // now, with its CLI stopped.
                state.idle.waits.clear();
                state.report_waits(response_tx);
                tracing::info!(
                    "Session {} idle for {:?}, stopped its Claude CLI",
                    session_id,
                    IDLE_REAP_AFTER
                );
            }
            ConnectedExit::StreamClosed { error } => {
                report_lost_cli(session_id, error, response_tx, state);
            }
            ConnectedExit::Shutdown => break,
        }
    }
}

/// Account for a CLI whose output ended, and end any turn it cut off.
///
/// The session stays up and goes dormant: the next message starts a fresh CLI
/// that `--resume`s the same CLI session, as after an idle stop. A lost turn is
/// reported rather than retried. The CLI's own transcript has whatever it
/// finished, the user sees why the turn stopped, and nothing re-prompts the
/// model on its own (which could loop on whatever killed the stream).
fn report_lost_cli(
    session_id: &str,
    error: Option<String>,
    response_tx: &mpsc::Sender<DaveApiResponse>,
    state: &mut ActorState,
) {
    let work_lost = state.idle.cli_lost(Instant::now());
    state.report_waits(response_tx);
    state.cancel_current_turn = false;
    state.stopped_by_user = false;
    // Tool and subagent attribution died with the CLI's turn.
    state.pending_tools.clear();
    state.subagent_stack.clear();

    let reason = error.unwrap_or_else(|| "the Claude CLI exited".to_string());
    if !work_lost {
        tracing::info!(
            "Session {} lost its Claude CLI between turns ({}); the next query resumes it",
            session_id,
            reason
        );
        return;
    }

    tracing::error!(
        "Session {} lost its Claude CLI mid-turn: {}",
        session_id,
        reason
    );
    let _ = response_tx.send(DaveApiResponse::Failed(format!(
        "Lost the connection to Claude mid-turn: {reason}. Send a message to resume the session."
    )));
    // The turn's Result will never come, so end the turn here.
    let _ = response_tx.send(DaveApiResponse::QueryComplete(
        crate::messages::UsageInfo::default(),
    ));
    state.waker.wake();
}

/// Wait, with no CLI running, for a command that needs one.
///
/// Returns the Query or Compact that should start the CLI, or `None` once the
/// session shuts down. Mode changes are recorded for the next CLI to start
/// in; an interrupt or a task stop has nothing to stop, since background
/// tasks die with their CLI.
async fn wait_dormant(
    command_rx: &mut tokio_mpsc::Receiver<SessionCommand>,
    state: &mut ActorState,
) -> Option<SessionCommand> {
    while let Some(cmd) = command_rx.recv().await {
        match cmd {
            SessionCommand::Query { .. } | SessionCommand::Compact { .. } => return Some(cmd),
            SessionCommand::SetPermissionMode { mode, waker } => {
                state.permission_mode = mode;
                waker.wake();
            }
            SessionCommand::Interrupt { waker } | SessionCommand::StopTask { waker, .. } => {
                waker.wake()
            }
            SessionCommand::Shutdown => return None,
        }
    }
    None
}

/// Drive one connected CLI until the session shuts down, the CLI exits, or it
/// has sat idle for [`IDLE_REAP_AFTER`].
///
/// `wake_cmd` is the command that started this CLI; it is handled first.
async fn run_connected(
    client: &ClaudeClient,
    wake_cmd: SessionCommand,
    session_id: &str,
    command_rx: &mut tokio_mpsc::Receiver<SessionCommand>,
    perm_rx: &mut tokio_mpsc::Receiver<PermissionRequestInternal>,
    response_tx: &mpsc::Sender<DaveApiResponse>,
    state: &mut ActorState,
) -> ConnectedExit {
    // Pump the CLI message stream continuously, not just while servicing a
    // Query. This is the non-breaking `receive_messages()` variant, held for the
    // whole connection, so spontaneous wake-up turns (a background task
    // completing) flow through the same handler as user-initiated turns. All
    // client calls below are `&self` (query_with_content_and_session /
    // interrupt / set_permission_mode) so they coexist with this borrow; the
    // caller's `disconnect` (&mut) runs once this returns and the stream drops.
    let mut message_stream = client.receive_messages();
    // The latest stream error, kept until a message reads fine. When the SDK
    // stops reading the CLI it yields the reason and then ends the stream.
    let mut last_error: Option<String> = None;

    if let Some(exit) = handle_command(wake_cmd, client, session_id, response_tx, state).await {
        return exit;
    }

    loop {
        let idle_deadline = state.idle.deadline();
        state.report_cli_state(true, response_tx);
        tokio::select! {
            biased;

            // Commands from the UI / backend.
            cmd = command_rx.recv() => {
                let Some(cmd) = cmd else {
                    // Command channel closed — the backend dropped the handle.
                    return ConnectedExit::Shutdown;
                };
                if let Some(exit) = handle_command(cmd, client, session_id, response_tx, state).await {
                    return exit;
                }
            }

            // Permission requests (they block the SDK until answered).
            Some(perm_req) = perm_rx.recv() => {
                let subagent = permission_subagent(
                    &state.pending_tools,
                    &perm_req.tool_name,
                    &perm_req.tool_input,
                );
                handle_permission_request(
                    perm_req,
                    subagent,
                    client,
                    session_id,
                    response_tx,
                    &state.waker,
                    &mut state.cancel_current_turn,
                )
                .await;
                state.idle.touch(Instant::now());
            }

            // The continuous CLI message stream.
            msg = message_stream.next() => {
                let Some(result) = msg else {
                    // Stream closed: the CLI exited, or the SDK stopped reading
                    // it. Nothing more will arrive from this CLI.
                    return ConnectedExit::StreamClosed { error: last_error };
                };
                let message = match result {
                    Ok(message) => {
                        last_error = None;
                        message
                    }
                    Err(err) => {
                        // Non-fatal unless the stream ends right after it:
                        // unknown message types fail to deserialize but the
                        // stream continues.
                        tracing::warn!("Claude stream message skipped: {}", err);
                        last_error = Some(err.to_string());
                        continue;
                    }
                };
                state.observe(&message, response_tx);

                // While a turn is cancelled, drop its remaining messages until
                // the Result, which we still handle (to emit completion) before
                // clearing the flag at the turn boundary.
                if state.cancel_current_turn {
                    match cancelled_turn_message_action(&message) {
                        CancelledTurnMessageAction::Ignore => {
                            tracing::debug!(
                                "Suppressing Claude message after cancelled turn: {:?}",
                                std::mem::discriminant(&message)
                            );
                            continue;
                        }
                        CancelledTurnMessageAction::FinishTurn => {
                            state.cancel_current_turn = false;
                            state.stopped_by_user = true;
                        }
                        CancelledTurnMessageAction::Handle => {}
                    }
                }

                let is_result = matches!(message, ClaudeMessage::Result(_));
                handle_stream_message(
                    message,
                    response_tx,
                    &state.waker,
                    &mut state.pending_tools,
                    &mut state.subagent_stack,
                    &mut state.task_tracker,
                    state.stopped_by_user,
                );
                if is_result {
                    state.stopped_by_user = false;
                }
            }

            // Nothing in flight and nothing heard for the idle window.
            _ = sleep_until_deadline(idle_deadline) => {
                return ConnectedExit::Idle;
            }
        }
    }
}

/// Handle one command against a connected CLI. Returns an exit when the
/// command ends the session.
async fn handle_command(
    cmd: SessionCommand,
    client: &ClaudeClient,
    session_id: &str,
    response_tx: &mpsc::Sender<DaveApiResponse>,
    state: &mut ActorState,
) -> Option<ConnectedExit> {
    state.note_query_model(&cmd);
    match cmd {
        SessionCommand::Query {
            prompt,
            images,
            waker: query_waker,
            ..
        } => {
            // A fresh user turn: refresh waker and clear any leftover
            // cancellation from a previous turn.
            state.waker = query_waker;
            state.cancel_current_turn = false;
            state.stopped_by_user = false;
            let blocks = build_content_blocks(&images, &prompt);
            match client
                .query_with_content_and_session(blocks, session_id)
                .await
            {
                Ok(()) => state.idle.turn_started(Instant::now()),
                Err(err) => {
                    tracing::error!("Session {} query error: {}", session_id, err);
                    let _ = response_tx.send(DaveApiResponse::Failed(err.to_string()));
                }
            }
        }
        SessionCommand::Interrupt {
            waker: interrupt_waker,
        } => {
            tracing::debug!("Session {} received interrupt", session_id);
            state.stopped_by_user = true;
            state.idle.touch(Instant::now());
            if let Err(err) = client.interrupt().await {
                tracing::error!("Failed to send interrupt: {}", err);
            }
            // The stream ends naturally with a Result; the CLI
            // preserves session history.
            interrupt_waker.wake();
        }
        SessionCommand::SetPermissionMode {
            mode,
            waker: mode_waker,
        } => {
            tracing::debug!(
                "Session {} setting permission mode to {:?}",
                session_id,
                mode
            );
            state.permission_mode = mode;
            state.idle.touch(Instant::now());
            if let Err(err) = client.set_permission_mode(mode).await {
                tracing::error!("Failed to set permission mode: {}", err);
            }
            mode_waker.wake();
        }
        SessionCommand::StopTask {
            task_id,
            waker: stop_waker,
        } => {
            tracing::debug!("Session {} stopping task {}", session_id, task_id);
            state.idle.touch(Instant::now());
            // A refusal (the task already ended, or a CLI too old to know
            // stop_task) leaves the task as it was: the inspector keeps
            // showing it until the CLI says it ended.
            if let Err(err) = client.stop_task(&task_id).await {
                tracing::warn!("Failed to stop task {}: {}", task_id, err);
            }
            stop_waker.wake();
        }
        SessionCommand::Compact {
            waker: compact_waker,
            ..
        } => {
            // Claude compaction is driven by sending `/compact` as a
            // query on the persistent channel (see compact_session).
            state.waker = compact_waker;
            match client
                .query_with_content_and_session(
                    vec![UserContentBlock::text("/compact")],
                    session_id,
                )
                .await
            {
                Ok(()) => state.idle.turn_started(Instant::now()),
                Err(err) => {
                    tracing::error!("Session {} compact error: {}", session_id, err);
                    let _ = response_tx.send(DaveApiResponse::Failed(err.to_string()));
                }
            }
        }
        SessionCommand::Shutdown => {
            tracing::debug!("Session actor {} shutting down", session_id);
            return Some(ConnectedExit::Shutdown);
        }
    }
    None
}

impl AiBackend for ClaudeBackend {
    fn stream_request(
        &self,
        messages: Vec<Message>,
        _tools: Arc<HashMap<String, Tool>>,
        model: Option<String>,
        _user_id: String,
        session_id: String,
        session_env: BTreeMap<String, String>,
        cwd: Option<PathBuf>,
        resume_session_id: Option<String>,
        permission_mode: PermissionMode,
        waker: Waker,
    ) -> ResponseStream {
        let shared::UserTurn { prompt, images } =
            shared::prepare_prompt_and_images(&messages, &resume_session_id);
        tracing::debug!(
            "Sending request to Claude Code: session={}, resumed={}, prompt length: {}, preview: {:?}",
            session_id,
            resume_session_id.is_some(),
            prompt.len(),
            &prompt[..notedeck::abbrev::floor_char_boundary(&prompt, prompt.len().min(100))]
        );
        // Get or create the session actor. The UI response channel is created
        // ONCE, when the actor is first spawned, and lives for the whole session
        // — the actor forwards both user-initiated and spontaneous wake-up turns
        // on it. On subsequent turns the caller keeps its existing receiver, so
        // `created_rx` stays None and we don't hand back a second one.
        let mut created_rx: Option<mpsc::Receiver<DaveApiResponse>> = None;
        let command_tx = {
            let entry = self.sessions.entry(session_id.clone());
            let handle = entry.or_insert_with(|| {
                let (command_tx, command_rx) = tokio_mpsc::channel(16);
                let (response_tx, response_rx) = mpsc::channel();
                created_rx = Some(response_rx);

                // Spawn session actor with cwd, optional resume session ID, model,
                // and the session-lifetime response channel + initial waker.
                let session_id_clone = session_id.clone();
                let cwd_clone = cwd.clone();
                let resume_session_id_clone = resume_session_id.clone();
                let model_clone = model.clone();
                let waker_clone = waker.clone();
                tokio::spawn(async move {
                    session_actor(
                        session_id_clone,
                        session_env,
                        cwd_clone,
                        resume_session_id_clone,
                        model_clone,
                        permission_mode,
                        command_rx,
                        response_tx,
                        waker_clone,
                    )
                    .await;
                });

                SessionHandle { command_tx }
            });
            handle.command_tx.clone()
        };

        // Spawn a task to send the query command. Claude's actor owns the
        // persistent response channel, so the command carries none.
        let handle = tokio::spawn(async move {
            if let Err(err) = command_tx
                .send(SessionCommand::Query {
                    prompt,
                    images,
                    model,
                    response_tx: None,
                    waker,
                })
                .await
            {
                tracing::error!("Failed to send query command to session actor: {}", err);
            }
        });

        ResponseStream {
            rx: created_rx,
            task: Some(handle),
        }
    }

    fn cleanup_session(&self, session_id: String) {
        if let Some((_, handle)) = self.sessions.remove(&session_id) {
            tokio::spawn(async move {
                if let Err(err) = handle.command_tx.send(SessionCommand::Shutdown).await {
                    tracing::warn!("Failed to send shutdown command: {}", err);
                }
            });
        }
    }

    fn interrupt_session(&self, session_id: String, waker: Waker) {
        if let Some(handle) = self.sessions.get(&session_id) {
            let command_tx = handle.command_tx.clone();
            tokio::spawn(async move {
                if let Err(err) = command_tx.send(SessionCommand::Interrupt { waker }).await {
                    tracing::warn!("Failed to send interrupt command: {}", err);
                }
            });
        }
    }

    fn set_permission_mode(&self, session_id: String, mode: PermissionMode, waker: Waker) {
        if let Some(handle) = self.sessions.get(&session_id) {
            let command_tx = handle.command_tx.clone();
            tokio::spawn(async move {
                if let Err(err) = command_tx
                    .send(SessionCommand::SetPermissionMode { mode, waker })
                    .await
                {
                    tracing::warn!("Failed to send set_permission_mode command: {}", err);
                }
            });
        } else {
            tracing::debug!(
                "Session {} not active, permission mode will apply on next query",
                session_id
            );
        }
    }

    fn stop_task(&self, session_id: String, task_id: String, waker: Waker) {
        let Some(handle) = self.sessions.get(&session_id) else {
            return;
        };
        let command_tx = handle.command_tx.clone();
        tokio::spawn(async move {
            if let Err(err) = command_tx
                .send(SessionCommand::StopTask { task_id, waker })
                .await
            {
                tracing::warn!("Failed to send stop_task command: {}", err);
            }
        });
    }

    fn compact_session(
        &self,
        session_id: String,
        waker: Waker,
    ) -> Option<mpsc::Receiver<DaveApiResponse>> {
        let handle = self.sessions.get(&session_id)?;
        let command_tx = handle.command_tx.clone();
        // Compaction responses flow on the session's persistent channel (already
        // installed by the caller), so send `/compact` as a query with no
        // response channel and return None — the caller keeps its receiver.
        tokio::spawn(async move {
            if let Err(err) = command_tx
                .send(SessionCommand::Query {
                    prompt: "/compact".to_string(),
                    images: vec![],
                    model: None,
                    response_tx: None,
                    waker,
                })
                .await
            {
                tracing::warn!("Failed to send compact query to claude session: {}", err);
            }
        });
        None
    }

    fn persistent_stream(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::CountingWaker;
    use crate::messages::SubagentStatus;

    /// Number of 1 MiB tool results the fake CLI below emits for one query:
    /// past the SDK's 10 MB default, like a session that has read a handful
    /// of screenshots (each image Read is a ~1.3 MB stdout line).
    const FAKE_CLI_BIG_RESULTS: usize = 12;

    /// A stand-in `claude` that answers the SDK's initialize handshake, then
    /// answers the first query with [`FAKE_CLI_BIG_RESULTS`] 1 MiB tool
    /// results and a `result`, and stays up until stdin closes.
    #[cfg(unix)]
    const FAKE_CLI: &str = r#"#!/bin/sh
case "$*" in *--version*) echo "2.1.288 (Claude Code)"; exit 0 ;; esac
read -r init
id=$(printf '%s' "$init" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s"}}\n' "$id"
read -r query
pad=$(head -c 1048576 /dev/zero | tr '\0' a)
i=0
while [ "$i" -lt "$BIG_RESULTS" ]; do
  printf '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_%s","content":"%s"}]}}\n' "$i" "$pad"
  i=$((i + 1))
done
printf '{"type":"result","subtype":"success","duration_ms":1,"duration_api_ms":1,"is_error":false,"num_turns":1,"session_id":"fake"}\n'
cat > /dev/null
"#;

    /// Regression for a session freezing mid-batch (agentium:good-slot-service,
    /// headway:dave/code-hollow-spy): three parallel screenshot Reads, and the
    /// third result never arrived while the agent worked on unseen.
    ///
    /// The SDK used to count every stdout line against one lifetime total and
    /// stop reading once it passed `max_buffer_size`, so the session's 10th
    /// MiB was the last thing Dave ever read: the later tool results and the
    /// `Result` never came and this timed out. The SDK's limit is per line
    /// now; driving a CLI with [`session_base_options`] — what every session
    /// connects with — must still deliver all of it.
    #[cfg(unix)]
    #[tokio::test]
    async fn session_keeps_reading_past_ten_megabytes_of_cli_output() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let cli = dir.path().join("claude");
        std::fs::write(&cli, FAKE_CLI).expect("write fake cli");
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake cli");

        let allow_all: claude_agent_sdk_rs::CanUseToolCallback = Arc::new(|_, _, _| {
            Box::pin(async {
                PermissionResult::Allow(PermissionResultAllow {
                    updated_input: None,
                    updated_permissions: None,
                })
            })
        });
        let mut options = session_base_options(allow_all);
        options.cli_path = Some(cli);
        options.skip_version_check = true;
        options
            .env
            .insert("BIG_RESULTS".to_string(), FAKE_CLI_BIG_RESULTS.to_string());

        let mut client = ClaudeClient::new(options);
        client.connect().await.expect("connect to fake cli");
        client
            .query_with_content_and_session(vec![UserContentBlock::text("go")], "default")
            .await
            .expect("send query");

        let mut tool_results = 0;
        let mut messages = client.receive_messages();
        let finished = tokio::time::timeout(Duration::from_secs(20), async {
            while let Some(message) = messages.next().await {
                match message.expect("parse cli message") {
                    ClaudeMessage::User(_) => tool_results += 1,
                    ClaudeMessage::Result(_) => return true,
                    _ => {}
                }
            }
            false
        })
        .await;
        drop(messages);
        // Only a CLI whose output was read can be shut down cleanly. When the
        // reader has died, the fake blocks writing to a full stdout pipe and
        // `disconnect` would wait on it forever; dropping the client instead
        // kills it.
        if finished == Ok(true) {
            client.disconnect().await.expect("disconnect fake cli");
        }

        assert_eq!(
            finished,
            Ok(true),
            "the turn's Result never arrived; read {tool_results} of \
             {FAKE_CLI_BIG_RESULTS} tool results before the stream went quiet"
        );
        assert_eq!(tool_results, FAKE_CLI_BIG_RESULTS);
    }

    /// A stand-in `claude` whose first run breaks its output stream: after the
    /// query it reports its CLI session, writes a line that is not UTF-8 and
    /// then hangs without exiting, even once stdin closes (like a CLI blocked
    /// on a stdout nobody reads). Run with `--resume fake-session` it answers
    /// the query with a `result` and waits for stdin to close.
    #[cfg(unix)]
    const FAKE_CLI_BREAKS_ITS_STREAM: &str = r#"#!/bin/sh
case "$*" in *--version*) echo "2.1.288 (Claude Code)"; exit 0 ;; esac
read -r init
id=$(printf '%s' "$init" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s"}}\n' "$id"
read -r query
case "$*" in
  *"--resume fake-session"*)
    printf '{"type":"result","subtype":"success","duration_ms":1,"duration_api_ms":1,"is_error":false,"num_turns":1,"session_id":"fake-session"}\n'
    cat > /dev/null
    ;;
  *)
    printf '{"type":"system","subtype":"init","session_id":"fake-session"}\n'
    printf '\377\376\n'
    exec sleep 3600
    ;;
esac
"#;

    /// A short description of `responses` for assertion messages
    /// (`DaveApiResponse` is not `Debug`).
    fn describe(responses: &[DaveApiResponse]) -> Vec<String> {
        responses
            .iter()
            .map(|r| match r {
                DaveApiResponse::Failed(err) => format!("Failed({err})"),
                DaveApiResponse::QueryComplete(_) => "QueryComplete".to_string(),
                DaveApiResponse::WaitingOn(w) => format!("WaitingOn({})", w.background_tasks),
                DaveApiResponse::WakeupTurnStarted => "WakeupTurnStarted".to_string(),
                _ => "other".to_string(),
            })
            .collect()
    }

    /// Wait for the session to send a response matching `want`, failing after
    /// a minute. Returns every response seen up to and including the match.
    async fn responses_until(
        rx: &mpsc::Receiver<DaveApiResponse>,
        want: impl Fn(&DaveApiResponse) -> bool,
    ) -> Vec<DaveApiResponse> {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut seen = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(response) => {
                    let done = want(&response);
                    seen.push(response);
                    if done {
                        return seen;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {
                    assert!(
                        Instant::now() < deadline,
                        "the session went silent; responses so far: {:?}",
                        describe(&seen)
                    );
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    panic!(
                        "the session actor exited; responses so far: {:?}",
                        describe(&seen)
                    )
                }
            }
        }
    }

    /// A query for the session, as the backend sends it.
    fn query(waker: &Waker) -> SessionCommand {
        SessionCommand::Query {
            prompt: "go".to_string(),
            images: vec![],
            model: None,
            response_tx: None,
            waker: waker.clone(),
        }
    }

    /// When the SDK stops reading a CLI mid-turn, the session must say so and
    /// end the turn, not hang. It used to wait forever: the SDK left the
    /// message stream open with nothing feeding it, so no error, no `Result`,
    /// and the idle reaper never fired on a turn still in flight. Then the
    /// next message must bring the session back by resuming the CLI session.
    #[cfg(unix)]
    #[tokio::test]
    async fn session_reports_a_dead_cli_stream_and_resumes_on_the_next_query() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let cli = dir.path().join("claude");
        std::fs::write(&cli, FAKE_CLI_BREAKS_ITS_STREAM).expect("write fake cli");
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake cli");

        let allow_all: claude_agent_sdk_rs::CanUseToolCallback = Arc::new(|_, _, _| {
            Box::pin(async {
                PermissionResult::Allow(PermissionResultAllow {
                    updated_input: None,
                    updated_permissions: None,
                })
            })
        });
        let mut options = session_base_options(allow_all);
        options.cli_path = Some(cli);
        options.skip_version_check = true;

        let waker = CountingWaker::new();
        let (command_tx, mut command_rx) = tokio_mpsc::channel(4);
        let (_perm_tx, mut perm_rx) = tokio_mpsc::channel(4);
        let (response_tx, response_rx) = mpsc::channel();
        let mut state = ActorState::new(waker.waker().clone(), PermissionMode::Default, None, None);
        let session = tokio::spawn(async move {
            serve_session(
                "dave-session",
                &options,
                &mut command_rx,
                &mut perm_rx,
                &response_tx,
                &mut state,
            )
            .await;
        });

        command_tx.send(query(waker.waker())).await.unwrap();
        let first_turn = responses_until(&response_rx, |r| {
            matches!(r, DaveApiResponse::QueryComplete(_))
        })
        .await;
        let failure = first_turn.iter().find_map(|r| match r {
            DaveApiResponse::Failed(err) => Some(err.as_str()),
            _ => None,
        });
        let failure =
            failure.unwrap_or_else(|| panic!("no error reported: {:?}", describe(&first_turn)));
        assert!(
            failure.contains("UTF-8"),
            "the error should say why the stream ended: {failure}"
        );

        // The broken CLI is stopped and a new one resumes `fake-session`.
        command_tx.send(query(waker.waker())).await.unwrap();
        let second_turn = responses_until(&response_rx, |r| {
            matches!(r, DaveApiResponse::QueryComplete(_))
        })
        .await;
        assert!(
            !second_turn
                .iter()
                .any(|r| matches!(r, DaveApiResponse::Failed(_))),
            "the resumed CLI answers normally: {:?}",
            describe(&second_turn)
        );

        command_tx.send(SessionCommand::Shutdown).await.unwrap();
        tokio::time::timeout(Duration::from_secs(30), session)
            .await
            .expect("the session shuts down")
            .unwrap();
    }

    /// A stand-in `claude` whose turn launches a background Bash task and
    /// ends, then, a moment later, reports the task done and runs the
    /// wake-up turn its notification starts.
    #[cfg(unix)]
    const FAKE_CLI_BACKGROUND_TASK: &str = r#"#!/bin/sh
case "$*" in *--version*) echo "2.1.288 (Claude Code)"; exit 0 ;; esac
read -r init
id=$(printf '%s' "$init" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s"}}\n' "$id"
read -r query
result='{"type":"result","subtype":"success","duration_ms":1,"duration_api_ms":1,"is_error":false,"num_turns":1,"session_id":"fake"}'
printf '{"type":"system","subtype":"task_started","task_type":"local_bash","tool_use_id":"toolu_bg"}\n'
printf '{"type":"assistant","message":{"content":[{"type":"text","text":"watching"}]}}\n'
printf '%s\n' "$result"
sleep 0.2
printf '{"type":"system","subtype":"task_notification","tool_use_id":"toolu_bg","status":"completed"}\n'
printf '{"type":"assistant","message":{"content":[{"type":"text","text":"it fired"}]}}\n'
printf '%s\n' "$result"
cat > /dev/null
"#;

    /// The actor tells the UI what a session is parked on and when the thing
    /// it is parked on wakes it: the background task's count goes out before
    /// the launching turn's `QueryComplete`, and its notification clears it
    /// and marks the wake-up turn before that turn's content.
    #[cfg(unix)]
    #[tokio::test]
    async fn background_task_reports_waiting_then_the_wakeup_turn() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let cli = dir.path().join("claude");
        std::fs::write(&cli, FAKE_CLI_BACKGROUND_TASK).expect("write fake cli");
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake cli");

        let allow_all: claude_agent_sdk_rs::CanUseToolCallback = Arc::new(|_, _, _| {
            Box::pin(async {
                PermissionResult::Allow(PermissionResultAllow {
                    updated_input: None,
                    updated_permissions: None,
                })
            })
        });
        let mut options = session_base_options(allow_all);
        options.cli_path = Some(cli);
        options.skip_version_check = true;

        let waker = CountingWaker::new();
        let (command_tx, mut command_rx) = tokio_mpsc::channel(4);
        let (_perm_tx, mut perm_rx) = tokio_mpsc::channel(4);
        let (response_tx, response_rx) = mpsc::channel();
        let mut state = ActorState::new(waker.waker().clone(), PermissionMode::Default, None, None);
        let session = tokio::spawn(async move {
            serve_session(
                "dave-session",
                &options,
                &mut command_rx,
                &mut perm_rx,
                &response_tx,
                &mut state,
            )
            .await;
        });

        command_tx.send(query(waker.waker())).await.unwrap();
        let is_complete = |r: &DaveApiResponse| matches!(r, DaveApiResponse::QueryComplete(_));
        let mut seen = responses_until(&response_rx, is_complete).await;
        seen.extend(responses_until(&response_rx, is_complete).await);
        let lifecycle: Vec<String> = describe(&seen)
            .into_iter()
            .filter(|d| d != "other")
            .collect();
        assert_eq!(
            lifecycle,
            [
                "WaitingOn(1)",
                "QueryComplete",
                "WaitingOn(0)",
                "WakeupTurnStarted",
                "QueryComplete",
            ]
        );

        command_tx.send(SessionCommand::Shutdown).await.unwrap();
        tokio::time::timeout(Duration::from_secs(30), session)
            .await
            .expect("the session shuts down")
            .unwrap();
    }

    /// A stand-in `claude` whose turn launches background task `b1` and
    /// ends. It then waits for a `stop_task` control request: one naming
    /// `b1` is acknowledged and the task reported stopped; anything else is
    /// refused.
    #[cfg(unix)]
    const FAKE_CLI_STOP_TASK: &str = r#"#!/bin/sh
case "$*" in *--version*) echo "2.1.288 (Claude Code)"; exit 0 ;; esac
read -r init
id=$(printf '%s' "$init" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s"}}\n' "$id"
read -r query
printf '{"type":"system","subtype":"task_started","task_id":"b1","task_type":"local_bash","tool_use_id":"toolu_bg","description":"watch the build"}\n'
printf '{"type":"result","subtype":"success","duration_ms":1,"duration_api_ms":1,"is_error":false,"num_turns":1,"session_id":"fake"}\n'
read -r req
id=$(printf '%s' "$req" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
case "$req" in
  *'"subtype":"stop_task","task_id":"b1"'*)
    printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s"}}\n' "$id"
    printf '{"type":"system","subtype":"task_notification","task_id":"b1","tool_use_id":"toolu_bg","status":"stopped"}\n'
    ;;
  *)
    printf '{"type":"control_response","response":{"subtype":"error","request_id":"%s","error":"not stop_task b1"}}\n' "$id"
    ;;
esac
cat > /dev/null
"#;

    /// Stopping a background task sends the CLI `stop_task` with its id,
    /// and the task leaves the session's background work, and its Waiting
    /// count, when the CLI reports it stopped.
    #[cfg(unix)]
    #[tokio::test]
    async fn stop_task_stops_a_background_task() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let cli = dir.path().join("claude");
        std::fs::write(&cli, FAKE_CLI_STOP_TASK).expect("write fake cli");
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake cli");

        let allow_all: claude_agent_sdk_rs::CanUseToolCallback = Arc::new(|_, _, _| {
            Box::pin(async {
                PermissionResult::Allow(PermissionResultAllow {
                    updated_input: None,
                    updated_permissions: None,
                })
            })
        });
        let mut options = session_base_options(allow_all);
        options.cli_path = Some(cli);
        options.skip_version_check = true;

        let waker = CountingWaker::new();
        let (command_tx, mut command_rx) = tokio_mpsc::channel(4);
        let (_perm_tx, mut perm_rx) = tokio_mpsc::channel(4);
        let (response_tx, response_rx) = mpsc::channel();
        let mut state = ActorState::new(waker.waker().clone(), PermissionMode::Default, None, None);
        let session = tokio::spawn(async move {
            serve_session(
                "dave-session",
                &options,
                &mut command_rx,
                &mut perm_rx,
                &response_tx,
                &mut state,
            )
            .await;
        });

        command_tx.send(query(waker.waker())).await.unwrap();
        let launched = responses_until(&response_rx, |r| {
            matches!(r, DaveApiResponse::QueryComplete(_))
        })
        .await;
        let ids = |r: &DaveApiResponse| match r {
            DaveApiResponse::BackgroundWork(entries) => {
                Some(entries.iter().map(|e| e.id.clone()).collect::<Vec<_>>())
            }
            _ => None,
        };
        assert_eq!(
            launched.iter().rev().find_map(ids),
            Some(vec!["b1".to_string()]),
            "the turn launched b1: {:?}",
            describe(&launched)
        );

        command_tx
            .send(SessionCommand::StopTask {
                task_id: "b1".to_string(),
                waker: waker.waker().clone(),
            })
            .await
            .unwrap();
        // WaitingOn goes out first, then the entries behind it.
        let stopped = responses_until(
            &response_rx,
            |r| matches!(r, DaveApiResponse::BackgroundWork(entries) if entries.is_empty()),
        )
        .await;
        assert!(
            stopped
                .iter()
                .any(|r| matches!(r, DaveApiResponse::WaitingOn(w) if w.background_tasks == 0)),
            "the Waiting count dropped b1: {:?}",
            describe(&stopped)
        );

        command_tx.send(SessionCommand::Shutdown).await.unwrap();
        tokio::time::timeout(Duration::from_secs(30), session)
            .await
            .expect("the session shuts down")
            .unwrap();
    }

    /// A stand-in `claude` that reports the account's rate-limit windows in
    /// the middle of a turn, in CLI 2.1.288's shape, then ends the turn.
    #[cfg(unix)]
    const FAKE_CLI_RATE_LIMIT: &str = r#"#!/bin/sh
case "$*" in *--version*) echo "2.1.288 (Claude Code)"; exit 0 ;; esac
read -r init
id=$(printf '%s' "$init" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s"}}\n' "$id"
read -r query
printf '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","resetsAt":1791590400,"rateLimitType":"five_hour","utilization":0.82,"isUsingOverage":false,"unifiedWindows":{"five_hour":{"utilization":0.82,"resetsAt":1791590400},"seven_day":{"utilization":0.41,"resetsAt":1792022400}}},"uuid":"u-1","session_id":"fake"}\n'
printf '{"type":"result","subtype":"success","duration_ms":1,"duration_api_ms":1,"is_error":false,"num_turns":1,"session_id":"fake"}\n'
cat > /dev/null
"#;

    /// A `rate_limit_event` on the CLI's stream reaches the UI as
    /// [`DaveApiResponse::RateLimit`], typed, instead of failing to parse and
    /// being skipped.
    #[cfg(unix)]
    #[tokio::test]
    async fn rate_limit_event_reaches_the_ui() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let cli = dir.path().join("claude");
        std::fs::write(&cli, FAKE_CLI_RATE_LIMIT).expect("write fake cli");
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake cli");

        let allow_all: claude_agent_sdk_rs::CanUseToolCallback = Arc::new(|_, _, _| {
            Box::pin(async {
                PermissionResult::Allow(PermissionResultAllow {
                    updated_input: None,
                    updated_permissions: None,
                })
            })
        });
        let mut options = session_base_options(allow_all);
        options.cli_path = Some(cli);
        options.skip_version_check = true;

        let waker = CountingWaker::new();
        let (command_tx, mut command_rx) = tokio_mpsc::channel(4);
        let (_perm_tx, mut perm_rx) = tokio_mpsc::channel(4);
        let (response_tx, response_rx) = mpsc::channel();
        let mut state = ActorState::new(waker.waker().clone(), PermissionMode::Default, None, None);
        let session = tokio::spawn(async move {
            serve_session(
                "dave-session",
                &options,
                &mut command_rx,
                &mut perm_rx,
                &response_tx,
                &mut state,
            )
            .await;
        });

        command_tx.send(query(waker.waker())).await.unwrap();
        let seen = responses_until(&response_rx, |r| {
            matches!(r, DaveApiResponse::QueryComplete(_))
        })
        .await;
        let limits: Vec<RateLimitInfo> = seen
            .iter()
            .filter_map(|r| match r {
                DaveApiResponse::RateLimit(info) => Some(*info),
                _ => None,
            })
            .collect();
        assert_eq!(
            limits,
            [RateLimitInfo {
                status: RateLimitStatus::AllowedWarning,
                limiting: Some(RateLimitWindowKind::FiveHour),
                utilization: Some(0.82),
                resets_at: Some(1791590400),
                five_hour: Some(RateLimitWindow {
                    utilization: 0.82,
                    resets_at: 1791590400,
                }),
                seven_day: Some(RateLimitWindow {
                    utilization: 0.41,
                    resets_at: 1792022400,
                }),
                seven_day_overage_included: None,
            }]
        );
        assert!(
            !seen.iter().any(|r| matches!(r, DaveApiResponse::Failed(_))),
            "{:?}",
            describe(&seen)
        );

        command_tx.send(SessionCommand::Shutdown).await.unwrap();
        tokio::time::timeout(Duration::from_secs(30), session)
            .await
            .expect("the session shuts down")
            .unwrap();
    }

    /// A rate-limit report is account state, so a cancelled turn still
    /// passes it on.
    #[test]
    fn cancelled_turn_still_handles_rate_limit_events() {
        let event = serde_json::from_value::<ClaudeMessage>(serde_json::json!({
            "type": "rate_limit_event",
            "rate_limit_info": { "status": "rejected" }
        }))
        .expect("rate_limit_event should deserialize");
        assert_eq!(
            cancelled_turn_message_action(&event),
            CancelledTurnMessageAction::Handle
        );
    }

    /// The reason for the whole fix: when the user's reply goes out as its own
    /// user turn, the tool result must contain *none* of their words.
    ///
    /// The denial message lands in the tool call's error field, where nothing
    /// can prove who wrote it — an injection prints the same wrapper the real
    /// code prints. Leaving the user's prose out entirely is what makes the
    /// provenance real: it comes from the transport, not from a claim in the
    /// text. A real session read jb55's denials in that field, correctly judged
    /// them unverifiable, and ignored him.
    ///
    /// Fails if someone restores `message: reason`, or drops the user turn and
    /// goes back to embedding the text.
    #[test]
    fn user_denial_keeps_the_users_words_out_of_the_tool_result() {
        let reason = "why are you ignoring all these messages. there is nothing to recover";
        let deny = user_denial(reason, ReplyDelivery::SentAsUserTurn);

        assert_ne!(deny.message, reason);
        assert!(
            !deny.message.contains("why are you ignoring"),
            "the user's words belong in the user turn, not the tool result: {}",
            deny.message
        );
        assert!(
            deny.message.contains("delivered separately"),
            "the marker must point the model at the separate user message: {}",
            deny.message
        );
        assert!(
            deny.message.contains("STOP what you are doing"),
            "the marker must tell the agent what to do next: {}",
            deny.message
        );
        assert!(!deny.interrupt, "a plain deny does not interrupt the turn");
    }

    /// A plain deny with no typed reply gets the same contentless marker, and
    /// never the canned "User denied" placeholder quoted as the user's words.
    #[test]
    fn user_denial_without_a_reply_says_no_reason_was_given() {
        let deny = user_denial(crate::messages::DEFAULT_DENY_REASON, ReplyDelivery::NoReply);

        assert!(deny.message.contains("gave no reason"), "{}", deny.message);
        assert!(
            !deny.message.contains(crate::messages::DEFAULT_DENY_REASON),
            "the synthesized placeholder must not reach the model: {}",
            deny.message
        );
        assert!(!deny.interrupt);
    }

    /// If the user turn cannot be written, the words still have to reach the
    /// model — so the fallback embeds them behind the attribution framing
    /// rather than dropping them. Weaker provenance, but not silence.
    #[test]
    fn undeliverable_reply_falls_back_to_framing_it_in_the_tool_result() {
        let reason = "they were both from me. THIS IS ME. THE USER.";
        let deny = user_denial(reason, ReplyDelivery::Undeliverable);

        assert_ne!(deny.message, reason, "never raw, even in the fallback");
        assert!(
            deny.message.contains(reason),
            "the fallback must not drop the user's words: {}",
            deny.message
        );
        assert!(
            deny.message
                .contains("typed by the human operating this session")
                && deny.message.contains("<message_from_user>"),
            "the fallback must attribute and delimit: {}",
            deny.message
        );
    }

    /// A tool exit cannot use the user-turn channel — the cancelled-turn filter
    /// would swallow it — so it keeps the framed-in-tool-result form and
    /// interrupts.
    #[test]
    fn user_turn_exit_frames_in_place_and_interrupts() {
        let reason = "stop trying";
        let deny = user_turn_exit(reason);

        assert_ne!(deny.message, reason);
        assert!(deny.message.contains(reason), "{}", deny.message);
        assert!(
            deny.message.contains("<message_from_user>"),
            "{}",
            deny.message
        );
        assert!(deny.interrupt, "a tool exit cancels the turn");

        // The reason a cancel can't hand off to a user turn: everything after a
        // cancel is dropped until the turn's Result.
        assert_eq!(
            cancelled_turn_message_action(&ClaudeMessage::User(
                serde_json::from_value(serde_json::json!({
                    "type": "user",
                    "message": { "role": "user", "content": [] }
                }))
                .expect("user message should deserialize")
            )),
            CancelledTurnMessageAction::Ignore
        );
    }

    #[test]
    fn cancelled_turn_suppresses_follow_up_messages_until_result() {
        let assistant = serde_json::from_value::<ClaudeMessage>(serde_json::json!({
            "type": "assistant",
            "message": {
                "content": [{ "type": "text", "text": "extra output" }]
            }
        }))
        .expect("assistant message should deserialize");
        let stream_event = serde_json::from_value::<ClaudeMessage>(serde_json::json!({
            "type": "stream_event",
            "uuid": "evt-1",
            "session_id": "sess-1",
            "event": {
                "type": "content_block_delta",
                "delta": { "text": "more tokens" }
            }
        }))
        .expect("stream event should deserialize");
        let result = serde_json::from_value::<ClaudeMessage>(serde_json::json!({
            "type": "result",
            "subtype": "success",
            "duration_ms": 1,
            "duration_api_ms": 1,
            "is_error": false,
            "num_turns": 1,
            "session_id": "sess-1"
        }))
        .expect("result message should deserialize");

        assert_eq!(
            cancelled_turn_message_action(&assistant),
            CancelledTurnMessageAction::Ignore
        );
        assert_eq!(
            cancelled_turn_message_action(&stream_event),
            CancelledTurnMessageAction::Ignore
        );
        assert_eq!(
            cancelled_turn_message_action(&result),
            CancelledTurnMessageAction::FinishTurn
        );
    }

    #[test]
    fn task_started_local_agent_spawns_background_subagent() {
        let (tx, rx) = mpsc::channel();
        let waker = CountingWaker::new();

        // The originating Task tool_use is still pending (its launch result
        // hasn't landed), so the subagent type is recoverable from its input.
        let mut pending: HashMap<String, PendingTool> = HashMap::new();
        pending.insert(
            "toolu_root".to_string(),
            PendingTool {
                name: "Task".to_string(),
                input: serde_json::json!({ "subagent_type": "general-purpose", "run_in_background": true }),
                parent: None,
            },
        );

        let data = serde_json::json!({
            "task_id": "abc123",
            "tool_use_id": "toolu_root",
            "description": "do background work",
            "task_type": "local_agent",
        });
        handle_task_started(&data, &pending, &tx, waker.waker());

        assert_eq!(
            waker.wakes(),
            1,
            "a spawned subagent must repaint, or it never appears in the sidebar"
        );
        match rx.try_recv().expect("expected a spawn response") {
            DaveApiResponse::SubagentSpawned(info) => {
                // Keyed by tool_use_id so parent_tool_use_id + task_notification align.
                assert_eq!(info.task_id, "toolu_root");
                assert_eq!(info.subagent_type, "general-purpose");
                assert_eq!(info.description, "do background work");
                assert_eq!(info.status, SubagentStatus::Running);
                assert!(info.background);
                // The task id is the `agentId`, which tells a resume apart.
                assert_eq!(info.agent_id.as_deref(), Some("abc123"));
            }
            other => panic!(
                "expected SubagentSpawned, got {:?}",
                std::mem::discriminant(&other)
            ),
        }
    }

    #[test]
    fn task_started_local_bash_is_not_a_subagent() {
        let (tx, rx) = mpsc::channel();
        let waker = Waker::noop();
        let pending: HashMap<String, PendingTool> = HashMap::new();

        let data = serde_json::json!({
            "task_id": "b4dg5o2ra",
            "tool_use_id": "toolu_bash",
            "description": "sleep 6",
            "task_type": "local_bash",
        });
        handle_task_started(&data, &pending, &tx, &waker);

        assert!(
            rx.try_recv().is_err(),
            "a background shell must not create a subagent sidebar entry"
        );
    }

    #[test]
    fn task_notification_completes_and_fails_by_tool_use_id() {
        let (tx, rx) = mpsc::channel();
        let waker = CountingWaker::new();

        handle_task_notification(
            &serde_json::json!({
                "tool_use_id": "toolu_root",
                "status": "completed",
                "summary": "all done",
            }),
            &tx,
            waker.waker(),
        );
        match rx.try_recv().expect("expected a completion") {
            DaveApiResponse::SubagentCompleted { task_id, result } => {
                assert_eq!(task_id, "toolu_root");
                assert_eq!(result, "all done");
            }
            other => panic!(
                "expected SubagentCompleted, got {:?}",
                std::mem::discriminant(&other)
            ),
        }

        handle_task_notification(
            &serde_json::json!({
                "tool_use_id": "toolu_root",
                "status": "failed",
                "summary": "it broke",
            }),
            &tx,
            waker.waker(),
        );
        match rx.try_recv().expect("expected a failure") {
            DaveApiResponse::SubagentFailed { task_id, error } => {
                assert_eq!(task_id, "toolu_root");
                assert_eq!(error, "it broke");
            }
            other => panic!(
                "expected SubagentFailed, got {:?}",
                std::mem::discriminant(&other)
            ),
        }

        assert_eq!(
            waker.wakes(),
            2,
            "both notifications must repaint, or the entry stays running"
        );
    }

    /// A `task_progress` forwards its usage and last tool keyed by the
    /// launching tool_use id, the key of the subagent's chat row; one without
    /// usage sends nothing.
    #[test]
    fn task_progress_forwards_usage_by_tool_use_id() {
        let (tx, rx) = mpsc::channel();
        let waker = CountingWaker::new();

        send_subagent_progress(
            &serde_json::json!({
                "task_id": "a9f3",
                "tool_use_id": "toolu_root",
                "description": "Survey CLI schemas",
                "subagent_type": "Explore",
                "usage": { "total_tokens": 12400, "tool_uses": 7, "duration_ms": 61000 },
                "last_tool_name": "Grep",
            }),
            &tx,
            waker.waker(),
        );
        match rx.try_recv().expect("expected progress") {
            DaveApiResponse::SubagentProgress(progress) => {
                assert_eq!(
                    progress,
                    SubagentProgress {
                        task_id: "toolu_root".into(),
                        usage: TaskUsage {
                            total_tokens: 12_400,
                            tool_uses: 7,
                            duration_ms: 61_000,
                        },
                        last_tool_name: Some("Grep".into()),
                    }
                );
            }
            other => panic!(
                "expected SubagentProgress, got {:?}",
                std::mem::discriminant(&other)
            ),
        }
        assert_eq!(waker.wakes(), 1);

        send_subagent_progress(
            &serde_json::json!({ "tool_use_id": "toolu_root", "status": "completed" }),
            &tx,
            waker.waker(),
        );
        assert!(rx.try_recv().is_err(), "no usage, nothing to forward");
    }

    /// A `can_use_tool` request for a call a subagent made names that
    /// subagent; the session's own call with other input names none.
    #[test]
    fn a_subagents_permission_request_names_the_subagent() {
        let (tx, _rx) = mpsc::channel();
        let waker = Waker::noop();
        let mut pending: HashMap<String, PendingTool> = HashMap::new();
        let mut subagent_stack: Vec<String> = Vec::new();
        let mut task_tracker = TaskTracker::new();
        let assistant = serde_json::from_value::<ClaudeMessage>(serde_json::json!({
            "type": "assistant",
            "parent_tool_use_id": "toolu_root",
            "message": {
                "content": [{
                    "type": "tool_use",
                    "id": "toolu_bash",
                    "name": "Bash",
                    "input": { "command": "rm -rf build" }
                }]
            }
        }))
        .expect("assistant should deserialize");
        handle_stream_message(
            assistant,
            &tx,
            &waker,
            &mut pending,
            &mut subagent_stack,
            &mut task_tracker,
            false,
        );

        let input = serde_json::json!({ "command": "rm -rf build" });
        assert_eq!(
            permission_subagent(&pending, "Bash", &input).as_deref(),
            Some("toolu_root")
        );
        let other = serde_json::json!({ "command": "ls" });
        assert_eq!(permission_subagent(&pending, "Bash", &other), None);
    }

    #[test]
    fn subagent_internal_tool_result_routes_by_parent_tool_use_id() {
        let (tx, rx) = mpsc::channel();
        let waker = Waker::noop();
        let mut pending: HashMap<String, PendingTool> = HashMap::new();
        let mut subagent_stack: Vec<String> = Vec::new();
        let mut task_tracker = TaskTracker::new();

        // The subagent's internal Bash tool_use registers in pending_tools.
        let assistant = serde_json::from_value::<ClaudeMessage>(serde_json::json!({
            "type": "assistant",
            "parent_tool_use_id": "toolu_root",
            "message": {
                "content": [{
                    "type": "tool_use",
                    "id": "toolu_bash",
                    "name": "Bash",
                    "input": { "command": "echo hi" }
                }]
            }
        }))
        .expect("assistant should deserialize");
        handle_stream_message(
            assistant,
            &tx,
            &waker,
            &mut pending,
            &mut subagent_stack,
            &mut task_tracker,
            false,
        );

        // Its tool_result arrives with parent_tool_use_id = the root subagent.
        let user = serde_json::from_value::<ClaudeMessage>(serde_json::json!({
            "type": "user",
            "parent_tool_use_id": "toolu_root",
            "message": {
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu_bash",
                    "content": "hi"
                }]
            }
        }))
        .expect("user should deserialize");
        handle_stream_message(
            user,
            &tx,
            &waker,
            &mut pending,
            &mut subagent_stack,
            &mut task_tracker,
            false,
        );

        let routed = rx.try_iter().any(|resp| {
            matches!(
                resp,
                DaveApiResponse::ToolResult(tool)
                    if tool.parent_task_id.as_deref() == Some("toolu_root")
            )
        });
        assert!(
            routed,
            "tool result should attribute to the root subagent via parent_tool_use_id"
        );
    }

    /// The per-session state `run_stream` threads through
    /// `handle_stream_message`, so a test can feed it real CLI messages and
    /// read back exactly what the UI would receive.
    struct StreamHarness {
        tx: mpsc::Sender<DaveApiResponse>,
        rx: mpsc::Receiver<DaveApiResponse>,
        waker: Waker,
        pending_tools: HashMap<String, PendingTool>,
        subagent_stack: Vec<String>,
        task_tracker: TaskTracker,
        /// What `run_stream` would pass after the user stopped the turn.
        stopped_by_user: bool,
    }

    impl StreamHarness {
        fn new() -> Self {
            let (tx, rx) = mpsc::channel();
            Self {
                tx,
                rx,
                waker: Waker::noop(),
                pending_tools: HashMap::new(),
                subagent_stack: Vec::new(),
                task_tracker: TaskTracker::new(),
                stopped_by_user: false,
            }
        }

        /// Feed one message, in the wire shape the CLI emits it.
        fn feed(&mut self, message: serde_json::Value) {
            let message = serde_json::from_value::<ClaudeMessage>(message)
                .expect("message should deserialize");
            handle_stream_message(
                message,
                &self.tx,
                &self.waker,
                &mut self.pending_tools,
                &mut self.subagent_stack,
                &mut self.task_tracker,
                self.stopped_by_user,
            );
        }

        /// Drain the channel, keeping the tool results.
        fn tool_results(&self) -> Vec<crate::messages::ExecutedTool> {
            self.rx
                .try_iter()
                .filter_map(|r| match r {
                    DaveApiResponse::ToolResult(tool) => Some(tool),
                    _ => None,
                })
                .collect()
        }

        /// Drain the channel, keeping the in-flight running rows.
        fn running_tools(&self) -> Vec<crate::messages::RunningTool> {
            self.rx
                .try_iter()
                .filter_map(|r| match r {
                    DaveApiResponse::ToolRunning(running) => Some(running),
                    _ => None,
                })
                .collect()
        }
    }

    /// A foreground hand-back as the CLI writes it (captured from a real run).
    const HAND_BACK: &str = "[Subagent hand-back] The report follows:\n  hello from the subagent\nagentId: af234d4591821f8d0 (use SendMessage with to: 'af234d4591821f8d0', summary: '<5-10 word recap>' to continue this agent)\n<usage>subagent_tokens: 31383\ntool_uses: 0\nduration_ms: 979</usage>";

    #[test]
    fn agent_id_trailer_is_split_off() {
        let trailer = split_agent_id(HAND_BACK).expect("the hand-back names its agent");
        assert_eq!(trailer.agent_id, "af234d4591821f8d0");
        assert!(!trailer.body.contains("agentId"));
        assert!(trailer.body.contains("hello from the subagent"));
        assert!(trailer.body.ends_with("</usage>"), "lines after it stay");

        // A background launch puts it mid-text, with a different note after it.
        let launch = "Async agent launched successfully.\nagentId: af090205c8d6020aa (internal ID - do not mention to user.)\nThe agent is working in the background.";
        let trailer = split_agent_id(launch).unwrap();
        assert_eq!(trailer.agent_id, "af090205c8d6020aa");
        assert_eq!(
            trailer.body,
            "Async agent launched successfully.\nThe agent is working in the background."
        );
    }

    #[test]
    fn agent_id_trailer_absent_or_malformed_is_none() {
        assert_eq!(split_agent_id("just a report"), None);
        assert_eq!(split_agent_id("report\nagentId: \nmore"), None);
        assert_eq!(split_agent_id("report\nagentId: <id>"), None);
        assert_eq!(
            split_agent_id("the agentId: abc is quoted mid-line"),
            None,
            "only a line that starts with it is the trailer"
        );
    }

    /// A subagent's hand-back names it and completes it without the trailer.
    #[test]
    fn subagent_result_identifies_and_strips_the_trailer() {
        let mut harness = StreamHarness::new();
        harness.feed(serde_json::json!({
            "type": "assistant",
            "message": { "content": [
                tool_use("toolu_agent", "Agent", serde_json::json!({ "description": "hello", "prompt": "hi" })),
            ]},
        }));
        harness.feed(user_with(vec![tool_result("toolu_agent", HAND_BACK)]));

        let mut agent_id = None;
        let mut completed = None;
        for response in harness.rx.try_iter() {
            match response {
                DaveApiResponse::SubagentIdentified {
                    task_id,
                    agent_id: id,
                } => {
                    assert_eq!(task_id, "toolu_agent");
                    assert!(completed.is_none(), "named before it completes");
                    agent_id = Some(id);
                }
                DaveApiResponse::SubagentCompleted { task_id, result } => {
                    assert_eq!(task_id, "toolu_agent");
                    completed = Some(result);
                }
                _ => {}
            }
        }
        assert_eq!(agent_id.as_deref(), Some("af234d4591821f8d0"));
        let completed = completed.expect("a foreground hand-back completes");
        assert!(completed.contains("hello from the subagent"));
        assert!(!completed.contains("agentId"));
    }

    /// Forwarded subagent prose and thinking go to the subagent, never the
    /// parent's chat: whole blocks become `SubagentText`, its partial deltas
    /// are dropped, and its usage doesn't move the parent's context bar.
    #[test]
    fn subagent_text_routes_to_the_subagent_not_the_parent() {
        let mut harness = StreamHarness::new();
        harness.feed(serde_json::json!({
            "type": "stream_event",
            "uuid": "u1",
            "session_id": "s",
            "parent_tool_use_id": "toolu_agent",
            "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": "hel" } },
        }));
        harness.feed(serde_json::json!({
            "type": "assistant",
            "parent_tool_use_id": "toolu_agent",
            "message": {
                "content": [
                    { "type": "thinking", "thinking": "they want a greeting", "signature": "" },
                    { "type": "text", "text": "hello from the subagent" },
                ],
                "usage": { "input_tokens": 2, "output_tokens": 1 },
            },
        }));
        // The parent's own delta still streams.
        harness.feed(serde_json::json!({
            "type": "stream_event",
            "uuid": "u2",
            "session_id": "s",
            "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": "parent" } },
        }));

        let mut tokens = Vec::new();
        let mut blocks = Vec::new();
        for response in harness.rx.try_iter() {
            match response {
                DaveApiResponse::Token(t) => tokens.push(t),
                DaveApiResponse::SubagentText {
                    task_id,
                    kind,
                    text,
                } => {
                    assert_eq!(task_id, "toolu_agent");
                    blocks.push((kind, text));
                }
                DaveApiResponse::UsageUpdate(_) => panic!("subagent usage reached the parent"),
                _ => {}
            }
        }
        assert_eq!(
            tokens,
            ["parent"],
            "no subagent prose in the parent's stream"
        );
        assert_eq!(
            blocks,
            [
                (TranscriptKind::Thinking, "they want a greeting".to_string()),
                (TranscriptKind::Text, "hello from the subagent".to_string()),
            ]
        );
    }

    /// Every session's CLI is launched forwarding subagent text.
    #[test]
    fn session_cli_forwards_subagent_text() {
        let can_use_tool: claude_agent_sdk_rs::CanUseToolCallback =
            Arc::new(|_, _, _| Box::pin(async { unreachable!() }));
        let options = session_base_options(can_use_tool);
        assert_eq!(
            options.extra_args.get(FORWARD_SUBAGENT_TEXT_FLAG),
            Some(&None),
            "passed as a bare --forward-subagent-text"
        );
    }

    /// Every session's CLI may be switched into bypassPermissions while it
    /// runs, so `m d` reaches a live CLI and not only the next one.
    #[test]
    fn session_cli_allows_a_live_switch_to_bypass() {
        let can_use_tool: claude_agent_sdk_rs::CanUseToolCallback =
            Arc::new(|_, _, _| Box::pin(async { unreachable!() }));
        let options = session_base_options(can_use_tool);
        assert_eq!(
            options.extra_args.get(ALLOW_BYPASS_FLAG),
            Some(&None),
            "passed as a bare --allow-dangerously-skip-permissions"
        );
        assert_eq!(
            options.permission_mode, None,
            "the flag alone starts nothing in bypass"
        );
    }

    /// notedeck's own API key never reaches a session's CLI, so the CLI signs
    /// in with the claude.ai login; a configured key still gets through.
    #[test]
    fn session_cli_does_not_inherit_the_api_key() {
        let can_use_tool: claude_agent_sdk_rs::CanUseToolCallback =
            Arc::new(|_, _, _| Box::pin(async { unreachable!() }));
        let mut options = session_base_options(can_use_tool);
        assert_eq!(options.env["ANTHROPIC_API_KEY"], "");

        let configured = BTreeMap::from([(
            "ANTHROPIC_API_KEY".to_string(),
            "configured-key".to_string(),
        )]);
        options
            .env
            .extend(shared::session_env(None, &configured, None));
        assert_eq!(options.env["ANTHROPIC_API_KEY"], "configured-key");
    }

    fn tool_use(id: &str, name: &str, input: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "type": "tool_use", "id": id, "name": name, "input": input })
    }

    /// Tool results arrive on a `user` message, nested one level deeper than the
    /// SDK's own `content` field — see `parse_user_content_blocks`.
    fn user_with(blocks: Vec<serde_json::Value>) -> serde_json::Value {
        serde_json::json!({ "type": "user", "message": { "content": blocks } })
    }

    fn tool_result(tool_use_id: &str, content: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "tool_result",
            "tool_use_id": tool_use_id,
            "content": content,
            "is_error": false,
        })
    }

    #[test]
    fn tool_use_then_result_emits_an_executed_tool() {
        let mut harness = StreamHarness::new();

        harness.feed(serde_json::json!({
            "type": "assistant",
            "message": { "content": [
                tool_use("toolu_123", "Read", serde_json::json!({ "file_path": "/etc/hostname" })),
            ]},
        }));
        assert!(
            harness.pending_tools.contains_key("toolu_123"),
            "the tool_use is held until its result lands"
        );
        assert!(
            harness.tool_results().is_empty(),
            "nothing is shown to the user until the tool has actually run"
        );

        harness.feed(user_with(vec![tool_result(
            "toolu_123",
            "hostname content",
        )]));

        assert!(
            harness.pending_tools.is_empty(),
            "a correlated tool_use is dropped from the pending map"
        );
        let results = harness.tool_results();
        assert_eq!(results.len(), 1, "one result for one correlated tool_use");
        assert_eq!(results[0].tool_name, "Read");
        assert!(
            !results[0].summary.is_empty(),
            "the summary is what the chat row renders"
        );
        assert!(!results[0].is_error, "a call that worked is not a failure");
    }

    /// The CLI's `is_error` on a tool result is what marks a failed call; it
    /// reaches the executed row so a folded run can break the failure out.
    #[test]
    fn failed_tool_result_is_marked_an_error() {
        let mut harness = StreamHarness::new();
        harness.feed(serde_json::json!({
            "type": "assistant",
            "message": { "content": [
                tool_use("toolu_bad", "Bash", serde_json::json!({ "command": "false" })),
            ]},
        }));
        let mut failed = tool_result("toolu_bad", "Exit code 1");
        failed["is_error"] = serde_json::json!(true);
        harness.feed(user_with(vec![failed]));

        let results = harness.tool_results();
        assert_eq!(results.len(), 1);
        assert!(results[0].is_error, "the CLI reported the call as failed");
    }

    #[test]
    fn tool_result_without_a_matching_tool_use_emits_nothing() {
        let mut harness = StreamHarness::new();

        harness.feed(user_with(vec![tool_result(
            "toolu_unknown",
            "some content",
        )]));

        assert!(
            harness.tool_results().is_empty(),
            "an uncorrelated result has no tool name or input to render"
        );
    }

    #[test]
    fn tool_results_correlate_out_of_order() {
        let mut harness = StreamHarness::new();

        harness.feed(serde_json::json!({
            "type": "assistant",
            "message": { "content": [
                tool_use("toolu_1", "Read", serde_json::json!({ "file_path": "/a" })),
                tool_use("toolu_2", "Bash", serde_json::json!({ "command": "true" })),
                tool_use("toolu_3", "Grep", serde_json::json!({ "pattern": "x" })),
            ]},
        }));
        assert_eq!(harness.pending_tools.len(), 3);

        // The CLI is free to return results in any order.
        harness.feed(user_with(vec![tool_result("toolu_2", "bash output")]));
        harness.feed(user_with(vec![tool_result("toolu_1", "file body")]));
        harness.feed(user_with(vec![tool_result("toolu_3", "3 matches")]));

        assert!(harness.pending_tools.is_empty());
        let results = harness.tool_results();
        let names: Vec<&str> = results.iter().map(|r| r.tool_name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Bash", "Read", "Grep"],
            "each result is attributed to the tool_use it correlates with, \
             not to arrival order"
        );
        assert_eq!(
            results[0].output.as_deref(),
            Some("bash output"),
            "Bash output is kept verbatim for inline rendering"
        );
        assert_eq!(
            results[1].output, None,
            "a non-Bash tool is covered by its summary alone"
        );
    }

    #[test]
    fn foreground_tool_use_emits_a_running_row_before_its_result() {
        let mut harness = StreamHarness::new();

        harness.feed(serde_json::json!({
            "type": "assistant",
            "message": { "content": [
                tool_use("toolu_r", "Read", serde_json::json!({ "file_path": "/etc/hostname" })),
            ]},
        }));

        // The running row is emitted at call time, before any result, and
        // carries the tool name + a call-time summary derived from the input.
        let running = harness.running_tools();
        assert_eq!(running.len(), 1, "one running row for one foreground tool");
        assert_eq!(running[0].tool_name, "Read");
        assert_eq!(running[0].tool_use_id, "toolu_r");
        assert!(
            running[0].summary.contains("hostname"),
            "the running summary is derived from the tool input"
        );
        assert!(
            harness.tool_results().is_empty(),
            "no result until the tool actually runs"
        );

        // The result correlates to the same tool_use_id so the UI can resolve
        // the running row in place.
        harness.feed(user_with(vec![tool_result("toolu_r", "hostname content")]));
        let results = harness.tool_results();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].tool_use_id.as_deref(), Some("toolu_r"));
    }

    #[test]
    fn subagent_internal_tool_use_emits_no_running_row() {
        let mut harness = StreamHarness::new();

        // A subagent-internal tool_use carries a `parent_tool_use_id`; its
        // result folds into the subagent's own list, so it must not get a
        // top-level running row.
        harness.feed(serde_json::json!({
            "type": "assistant",
            "parent_tool_use_id": "toolu_root",
            "message": { "content": [
                tool_use("toolu_b", "Bash", serde_json::json!({ "command": "echo hi" })),
            ]},
        }));

        assert!(
            harness.running_tools().is_empty(),
            "a subagent-internal tool has no top-level running row"
        );
    }

    /// Newer Claude Code names its subagent tool `Agent` rather than `Task`.
    /// Both must spawn and complete a subagent, or that CLI version's subagents
    /// never reach the transcript or the wire.
    #[test]
    fn agent_tool_spawns_and_completes_a_subagent() {
        let mut harness = StreamHarness::new();

        harness.feed(serde_json::json!({
            "type": "assistant",
            "message": { "content": [
                tool_use("toolu_a", "Agent", serde_json::json!({
                    "description": "look around", "subagent_type": "Explore"
                })),
            ]},
        }));
        harness.feed(user_with(vec![tool_result("toolu_a", "all done")]));

        let lifecycle: Vec<String> = harness
            .rx
            .try_iter()
            .filter_map(|r| match r {
                DaveApiResponse::SubagentSpawned(info) => {
                    Some(format!("spawned {} {}", info.task_id, info.subagent_type))
                }
                DaveApiResponse::SubagentCompleted { task_id, result } => {
                    Some(format!("completed {task_id} {result}"))
                }
                DaveApiResponse::ToolRunning(running) => {
                    Some(format!("running {}", running.tool_name))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            lifecycle,
            vec!["spawned toolu_a Explore", "completed toolu_a all done"],
            "an Agent tool_use is a subagent, not a generic running tool"
        );
    }

    #[test]
    fn task_and_todowrite_emit_no_running_row() {
        let mut harness = StreamHarness::new();

        // Task already surfaces a subagent row and TodoWrite a task-list row, so
        // neither gets a generic running row.
        harness.feed(serde_json::json!({
            "type": "assistant",
            "message": { "content": [
                tool_use("toolu_t", "Task", serde_json::json!({
                    "description": "do work", "subagent_type": "general-purpose"
                })),
                tool_use("toolu_w", "TodoWrite", serde_json::json!({ "todos": [] })),
            ]},
        }));

        assert!(
            harness.running_tools().is_empty(),
            "Task/TodoWrite keep their dedicated rows, not a generic running row"
        );
    }

    /// The `Result` the CLI closes a stopped turn with: an error with no text.
    fn interrupted_result() -> serde_json::Value {
        serde_json::json!({
            "type": "result",
            "subtype": "error_during_execution",
            "duration_ms": 1200,
            "duration_api_ms": 900,
            "is_error": true,
            "num_turns": 1,
            "session_id": "s1"
        })
    }

    /// Stopping a turn is the user's intent, so its closing `Result` must not
    /// put an error in the chat, only end the turn.
    #[test]
    fn stopped_turn_result_is_not_an_error() {
        let mut harness = StreamHarness::new();
        harness.stopped_by_user = true;
        harness.feed(interrupted_result());

        let responses: Vec<_> = harness.rx.try_iter().collect();
        assert!(
            !responses
                .iter()
                .any(|r| matches!(r, DaveApiResponse::Failed(_))),
            "a stopped turn must not surface as an error"
        );
        assert!(
            responses
                .iter()
                .any(|r| matches!(r, DaveApiResponse::QueryComplete(_))),
            "the stopped turn still ends"
        );
    }

    /// An error the user didn't cause still shows, and without result text it
    /// names the subtype instead of "Unknown error".
    #[test]
    fn unstopped_error_result_names_its_subtype() {
        let mut harness = StreamHarness::new();
        harness.feed(interrupted_result());

        let failed: Vec<String> = harness
            .rx
            .try_iter()
            .filter_map(|r| match r {
                DaveApiResponse::Failed(err) => Some(err),
                _ => None,
            })
            .collect();
        assert_eq!(
            failed,
            vec!["Claude Code ended the turn (error_during_execution)".to_string()]
        );
    }

    /// One CLI message, in the wire shape the CLI emits it.
    fn wire(message: serde_json::Value) -> ClaudeMessage {
        serde_json::from_value(message).expect("message should deserialize")
    }

    fn assistant_text() -> ClaudeMessage {
        wire(serde_json::json!({
            "type": "assistant",
            "message": { "content": [{ "type": "text", "text": "working" }] }
        }))
    }

    fn turn_result() -> ClaudeMessage {
        wire(serde_json::json!({
            "type": "result",
            "subtype": "success",
            "duration_ms": 1,
            "duration_api_ms": 1,
            "is_error": false,
            "num_turns": 1,
            "session_id": "sess-1"
        }))
    }

    fn task_system(subtype: &str, tool_use_id: &str) -> ClaudeMessage {
        wire(serde_json::json!({
            "type": "system",
            "subtype": subtype,
            "task_type": "local_bash",
            "tool_use_id": tool_use_id,
            "status": "completed"
        }))
    }

    /// A turn in flight is never reaped, however long it runs; its `Result`
    /// opens the idle window, measured from the last thing the CLI said.
    #[test]
    fn idle_deadline_waits_for_the_turn_to_finish() {
        let t0 = Instant::now();
        let mut idle = IdleTracker::new(t0);
        assert_eq!(idle.deadline(), Some(t0 + IDLE_REAP_AFTER));

        idle.turn_started(t0);
        assert_eq!(idle.deadline(), None, "a sent query is a turn in flight");

        let t1 = t0 + Duration::from_secs(2 * 60 * 60);
        idle.on_message(t1, &assistant_text());
        assert_eq!(idle.deadline(), None, "a long turn is not idle");

        let t2 = t1 + Duration::from_secs(5);
        idle.on_message(t2, &turn_result());
        assert_eq!(idle.deadline(), Some(t2 + IDLE_REAP_AFTER));
    }

    /// A wake-up turn starts without a command from us; its first message
    /// must still hold the CLI open until its `Result`.
    #[test]
    fn idle_deadline_holds_for_a_spontaneous_wake_up_turn() {
        let t0 = Instant::now();
        let mut idle = IdleTracker::new(t0);
        idle.on_message(t0, &assistant_text());
        assert_eq!(idle.deadline(), None);
        idle.on_message(t0, &turn_result());
        assert!(idle.deadline().is_some());
    }

    /// The UI hears the CLI start and stop, with a reap time only while
    /// nothing holds the CLI open, and isn't told the same state twice.
    #[test]
    fn cli_state_is_reported_when_it_changes() {
        let (tx, rx) = mpsc::channel();
        let mut state = ActorState::new(Waker::noop().clone(), PermissionMode::Default, None, None);

        state.report_cli_state(true, &tx);
        state.report_cli_state(true, &tx);
        state.idle.turn_started(Instant::now());
        state.report_cli_state(true, &tx);
        state.report_cli_state(false, &tx);

        let sent: Vec<CliState> = rx
            .try_iter()
            .filter_map(|res| match res {
                DaveApiResponse::CliState(cli) => Some(cli),
                _ => None,
            })
            .collect();
        let idle_reap = crate::session::now_unix() + IDLE_REAP_AFTER.as_secs();
        assert_eq!(sent.len(), 3, "the repeat is not resent: {sent:?}");
        assert!(sent[0].connected);
        assert!(sent[0]
            .reap_at
            .is_some_and(|at| at.abs_diff(idle_reap) <= 2));
        assert_eq!(
            sent[1],
            CliState {
                connected: true,
                reap_at: None
            },
            "a turn in flight holds the CLI"
        );
        assert_eq!(sent[2], CliState::default());
    }

    /// A `run_in_background` task lives in the CLI process: stopping the CLI
    /// between turns would kill it, so the window stays shut until the task
    /// reports back.
    #[test]
    fn idle_deadline_waits_for_background_tasks() {
        let t0 = Instant::now();
        let mut idle = IdleTracker::new(t0);
        idle.turn_started(t0);
        idle.on_message(t0, &task_system("task_started", "toolu_bg"));
        idle.on_message(t0, &turn_result());
        assert_eq!(idle.deadline(), None, "background task still running");

        let t1 = t0 + Duration::from_secs(90 * 60);
        idle.on_message(t1, &task_system("task_notification", "toolu_bg"));
        assert_eq!(idle.deadline(), Some(t1 + IDLE_REAP_AFTER));
    }

    /// Any activity between turns pushes the window out.
    #[test]
    fn idle_deadline_moves_with_activity() {
        let t0 = Instant::now();
        let mut idle = IdleTracker::new(t0);
        let t1 = t0 + Duration::from_secs(30 * 60);
        idle.touch(t1);
        assert_eq!(idle.deadline(), Some(t1 + IDLE_REAP_AFTER));
    }
}
