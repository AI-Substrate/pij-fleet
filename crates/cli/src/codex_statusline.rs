//! The Codex status line: a stdio MCP server Codex starts once per session
//! (`pij-rs statusline codex`, docs/how/codex-statusline.md).
//!
//! Codex's custom footer (`tui_extensions_statusline`) reads one MCP resource
//! about once a second, passing the displayed thread's state in
//! `_meta["com.openai/codex-statusline-state"]`, and shows the UI tree it
//! returns in place of its built-in footer. So this line carries Codex's own
//! essentials too (folder, branch, model, context) beside the pij seat.
//!
//! Everything here is pure: the stdio loop and the daemon calls live in
//! `main.rs`. The pij segment follows the Copilot line's rules (F198): only
//! this session's own seat is ever named.

use pij_core::double_seat::CONVERSATION_LIVE_CODE;
use pij_core::model::ProcIdentity;
use pij_harnesses::codex_setup::{
    CODEX_STATUSLINE_DOUBLE_MARK, CODEX_STATUSLINE_MODEL_MARK, CODEX_STATUSLINE_SEAT_MARK,
    CODEX_STATUSLINE_SERVER, CODEX_STATUSLINE_TOOL, CODEX_STATUSLINE_URI,
};
use serde_json::{Value, json};
use std::time::Duration;

use crate::statusline::{seat_proc, whoami_fields};

/// The pij segment for one render.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pij {
    /// Not in tmux: no segment, as on the Claude line.
    None,
    /// This session's own seat, its role when it has one, and held FYIs.
    Seat {
        /// The seat id.
        id: String,
        /// Its role, when it holds one.
        role: Option<String>,
        /// FYIs held for it.
        fyis: u64,
    },
    /// A second copy of a live seat's conversation (plan 174).
    Double(String),
    /// A spawned seat the binder has not bound yet.
    Registering,
    /// The pane has no seat.
    Unregistered,
    /// The pane's seat belongs to another process (F198); never named.
    PaneHeld,
    /// The daemon did not answer.
    DaemonDown,
}

/// The pij segment from the daemon's `whoami --pane` answer (`None` outside
/// tmux). `spawned` is the seat id a `pij-rs spawn` launch carries
/// (`PIJ_SESSION_ID`): until its binder binds, the pane names no seat of this
/// process, and the line says it is registering instead.
#[must_use]
pub fn pij_state(
    raw: Option<&str>,
    owns: &dyn Fn(ProcIdentity) -> bool,
    spawned: Option<&str>,
) -> Pij {
    let Some(raw) = raw else {
        return Pij::None;
    };
    let value: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    if raw.contains(&format!("\"code\":\"{CONVERSATION_LIVE_CODE}\"")) {
        let details = &value["details"];
        return Pij::Double(format!(
            "{} in {}",
            details["seat"].as_str().unwrap_or("?"),
            details["pane"].as_str().unwrap_or("no pane")
        ));
    }
    match value["ok"].as_bool() {
        Some(true) => {
            let (id, fyis) = whoami_fields(raw).unwrap_or_default();
            if seat_proc(raw).is_some_and(owns) {
                Pij::Seat {
                    id,
                    role: value["data"]["role"].as_str().map(str::to_string),
                    fyis: fyis.parse().unwrap_or(0),
                }
            } else if spawned == Some(id.as_str()) && value["data"]["proc"].is_null() {
                Pij::Registering
            } else {
                Pij::PaneHeld
            }
        }
        // Only the daemon declining (no seat on this pane) means no seat. An
        // adapter, auth or version failure means the daemon wasn't reached or
        // couldn't be trusted, so it reads as down (review of #373).
        Some(false) if matches!(value["error"].as_str(), Some("refused" | "not_found")) => {
            if spawned.is_some() {
                Pij::Registering
            } else {
                Pij::Unregistered
            }
        }
        Some(false) | None => Pij::DaemonDown,
    }
}

/// The startup adopt (Jordan's ruling, 2026-12-15): Codex runs SessionStart
/// hooks only at the first turn, so a hand-started Codex would wait for a
/// prompt. This server is the one pij code Codex starts at launch, so it
/// adopts the pane itself, like Copilot's extension registering at load and
/// Claude's heal-adopting status line (plan 156). Attempts stop after the
/// first that succeeds, after [`STARTUP_ADOPT_TRIES`], or once the server is
/// [`STARTUP_ADOPT_WINDOW`] old: a render never adopts after that.
pub const STARTUP_ADOPT_TRIES: u32 = 5;
/// How long after this server starts an adopt may still be tried.
pub const STARTUP_ADOPT_WINDOW: Duration = Duration::from_secs(30);
/// The gap between attempts while Codex's thread lock is still appearing.
pub const STARTUP_ADOPT_GAP: Duration = Duration::from_secs(3);

/// Whether this render should try the startup adopt: only in tmux, never for
/// a seat `pij-rs spawn` launched (its binder binds it), only while the pane
/// has no seat at all (never over a held pane, a double, or a down daemon),
/// and only within the startup window and try budget.
#[must_use]
pub fn startup_adopt_due(
    pij: &Pij,
    in_tmux: bool,
    spawned: bool,
    tries: u32,
    since_start: Duration,
    since_last: Option<Duration>,
) -> bool {
    in_tmux
        && !spawned
        && *pij == Pij::Unregistered
        && tries < STARTUP_ADOPT_TRIES
        && since_start < STARTUP_ADOPT_WINDOW
        && since_last.is_none_or(|gap| gap >= STARTUP_ADOPT_GAP)
}

fn text(color: &str, content: impl Into<String>) -> Value {
    json!({"type": "text", "props": {"color": color}, "children": [content.into()]})
}

fn pij_node(pij: &Pij) -> Option<Value> {
    Some(match pij {
        Pij::None => return None,
        Pij::Seat { id, role, fyis } => {
            let mut label = format!("{CODEX_STATUSLINE_SEAT_MARK} {id}");
            if let Some(role) = role {
                label.push_str(&format!(" ({role})"));
            }
            let mut children = vec![text("blue", label)];
            if *fyis > 0 {
                children.push(text("yellow", format!(" ✉{fyis}")));
            }
            json!({"type": "text", "children": children})
        }
        Pij::Double(at) => text("red", format!("{CODEX_STATUSLINE_DOUBLE_MARK} {at}")),
        Pij::Registering => text(
            "yellow",
            format!("{CODEX_STATUSLINE_SEAT_MARK} registering…"),
        ),
        Pij::Unregistered => text(
            "status-metadata",
            format!("{CODEX_STATUSLINE_SEAT_MARK} unregistered"),
        ),
        Pij::PaneHeld => text(
            "status-metadata",
            format!("{CODEX_STATUSLINE_SEAT_MARK} unregistered (pane held)"),
        ),
        Pij::DaemonDown => text(
            "status-metadata",
            format!("{CODEX_STATUSLINE_SEAT_MARK} daemon down"),
        ),
    })
}

/// `1234` → `1.2k`, `123456` → `123k`, `1234567` → `1.2M` (the Claude line's).
fn tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{}.{}M", n / 1_000_000, (n % 1_000_000) / 100_000)
    } else if n >= 10_000 {
        format!("{}k", n / 1000)
    } else if n >= 1000 {
        format!("{}.{}k", n / 1000, (n % 1000) / 100)
    } else {
        n.to_string()
    }
}

/// The footer for one Codex snapshot: context %, folder, branch, the pij
/// segment, model and reasoning, run state, tokens and the 5-hour limit.
#[must_use]
pub fn render(state: &Value, pij: &Pij, branch: Option<&str>) -> Value {
    let thread = &state["thread"];
    let context = &thread["usage"]["context"];
    let mut children = Vec::new();
    if let Some(pct) = context["used_percentage"].as_f64() {
        children.push(text("status-usage", format!("{}%", pct.round())));
    }
    let cwd = thread["workspace"]["cwd"].as_str().unwrap_or_default();
    let dir = cwd
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    if !dir.is_empty() {
        children.push(text("status-path", dir));
    }
    if let Some(branch) = branch.filter(|branch| !branch.is_empty()) {
        children.push(text("status-branch", format!("⎇ {branch}")));
    }
    children.extend(pij_node(pij));
    let model = &thread["model"];
    let mut model_label = model["display_name"]
        .as_str()
        .or_else(|| model["id"].as_str())
        .unwrap_or("?")
        .to_string();
    if let Some(level) = model["reasoning_level"].as_str() {
        model_label.push_str(&format!(" {level}"));
    }
    children.push(text("status-metadata", CODEX_STATUSLINE_MODEL_MARK));
    children.push(text("status-model", model_label));
    if let Some(run) = thread["agent"]["state"].as_str() {
        children.push(json!({"type": "italic", "children": [text("status-state", run)]}));
    }
    if let (Some(used), Some(size)) = (
        context["used_tokens"].as_u64(),
        context["context_window_size"].as_u64(),
    ) {
        children.push(text(
            "status-metadata",
            format!("{}/{}", tokens(used), tokens(size)),
        ));
    }
    let five_hour = state["account"]["rate_limits"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|limit| [&limit["primary_limit"], &limit["secondary_limit"]])
        .find(|window| window["window_minutes"].as_u64() == Some(300));
    if let Some(used) = five_hour.and_then(|window| window["used_percent"].as_f64()) {
        children.push(text("status-limit", format!("5h {}%", used.round())));
    }
    json!({"type": "row", "props": {"gap": 1, "rowGap": 0, "wrap": "wrap"}, "children": children})
}

fn tool() -> Value {
    json!({
        "name": CODEX_STATUSLINE_TOOL,
        "title": "pij",
        "description": "Display only: renders pij's seat in the Codex footer. Calling it does nothing.",
        "inputSchema": {"type": "object", "properties": {}},
        "_meta": {"openai/ui": {"entrypoints": [
            {"type": "statusline", "resourceUri": CODEX_STATUSLINE_URI}
        ]}},
    })
}

/// The JSON-RPC reply to one request line, or `None` for a notification.
/// `footer` renders a `resources/read` snapshot; it is never asked anything
/// else, and a read always answers with a tree, so Codex never stops the
/// reader over pij.
pub fn reply(line: &str, footer: &mut dyn FnMut(&Value) -> Value) -> Option<Value> {
    let Ok(request) = serde_json::from_str::<Value>(line) else {
        return Some(json!({"jsonrpc": "2.0", "id": null,
            "error": {"code": -32700, "message": "Parse error"}}));
    };
    let id = request.get("id")?.clone();
    let params = &request["params"];
    let result = match request["method"].as_str().unwrap_or_default() {
        "initialize" => json!({
            "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": {"tools": {}, "resources": {}},
            "serverInfo": {"name": CODEX_STATUSLINE_SERVER, "version": env!("CARGO_PKG_VERSION")},
        }),
        "ping" => json!({}),
        "tools/list" => json!({"tools": [tool()]}),
        "tools/call" => json!({"content": [{"type": "text",
            "text": "This tool only renders pij's Codex status line; it does nothing when called."}]}),
        "resources/list" => json!({"resources": [
            {"name": "pij status line", "uri": CODEX_STATUSLINE_URI, "mimeType": "application/json"}
        ]}),
        "resources/templates/list" => json!({"resourceTemplates": []}),
        "resources/read" if params["uri"] == CODEX_STATUSLINE_URI => {
            let tree = footer(&params["_meta"]["com.openai/codex-statusline-state"]);
            json!({"contents": [{
                "uri": CODEX_STATUSLINE_URI,
                "mimeType": "application/json",
                "text": tree.to_string(),
            }]})
        }
        "resources/read" => {
            return Some(json!({"jsonrpc": "2.0", "id": id,
                "error": {"code": -32602, "message": "Unknown resource URI"}}));
        }
        _ => {
            return Some(json!({"jsonrpc": "2.0", "id": id,
                "error": {"code": -32601, "message": "Method not found"}}));
        }
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

#[cfg(test)]
#[path = "codex_statusline_tests.rs"]
mod tests;
