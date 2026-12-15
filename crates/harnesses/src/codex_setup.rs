//! pij's footprint in Codex's own configuration: the status line and the
//! automatic seat (docs/how/codex-statusline.md).
//!
//! Three things are installed in the Codex home (`$CODEX_HOME`, else
//! `~/.codex`), each additively and never over a user's own choice:
//!
//! 1. `hooks.json` lists `<state dir>/codex-session-start-pij.sh` under
//!    `SessionStart`, so a hand-started Codex in tmux adopts its pane. pij
//!    edits this file itself, the way it edits Claude's `settings.json`.
//! 2. `config.toml` gets the status line: the `tui_extensions_statusline`
//!    feature, the `pij-statusline` MCP server (`pij-rs statusline codex`) and
//!    `tui.status_line_provider` naming it.
//! 3. Codex runs a user hook only once its hash is trusted in `config.toml`
//!    (`[hooks.state."<key>"] trusted_hash`). pij trusts exactly its own hook.
//!
//! `config.toml` is written by Codex's own config writer (`codex app-server`,
//! `config/batchWrite`), which keeps the rest of the file as it is; pij backs
//! the file up first. The key and hash a hook is trusted by come from Codex's
//! `hooks/list`, never computed here. `codex app-server` is launched only when
//! the files show something to do: a daemon boot with everything in place
//! launches nothing.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::claude_settings::{
    EnsurePlan, ensure_file, install_script, plan_claude_hook, shell_command, unix_millis,
};

/// The MCP server name the status line is registered under.
pub const CODEX_STATUSLINE_SERVER: &str = "pij-statusline";
/// The tool that advertises the status line entrypoint.
pub const CODEX_STATUSLINE_TOOL: &str = "pij_statusline";
/// The resource Codex reads for each footer render.
pub const CODEX_STATUSLINE_URI: &str = "ui://pij/statusline";
/// The marks pij's Codex status line draws and the composer parser reads
/// back: ONE definition, so the footer and its recognizer cannot drift (the
/// first pij footer was never recognized, so every delivery to a Codex seat
/// showing it was held `unrecognized`, 2026-12-15, pane %1711). The seat
/// segment starts with the seat mark (`⛓ <seat>`, `⛓ registering…`), or the
/// double mark for a second copy of a live conversation.
pub const CODEX_STATUSLINE_SEAT_MARK: &str = "⛓";
/// The pij segment shown for a second copy of a live conversation.
pub const CODEX_STATUSLINE_DOUBLE_MARK: &str = "⚠ double:";
/// The separator before `<model> <effort>`; the model is its first word.
pub const CODEX_STATUSLINE_MODEL_MARK: &str = "•";
/// The managed SessionStart hook script, under the daemon's hook dir.
pub const CODEX_SESSION_START_SCRIPT_NAME: &str = "codex-session-start-pij.sh";
const CODEX_SESSION_START_SCRIPT: &str =
    include_str!("../../../harness/scripts/codex-session-start-pij.sh");
/// Where the last trust pij saw is recorded: `<key>\n<hash>\n`.
const TRUST_MARKER_NAME: &str = "codex-hook-trust";
const FEATURE: &str = "tui_extensions_statusline";
/// Codex hands an MCP server only a fixed environment; these are the extra
/// names the status line reads (its pane, whether pij spawned it, and which
/// daemon to ask).
pub const CODEX_STATUSLINE_ENV_VARS: [&str; 5] = [
    "TMUX_PANE",
    "PIJ_SESSION_ID",
    "PIJ_SPAWN_ID",
    "PIJ_RS_STATE_DIR",
    "PIJ_RS_ADDR",
];
const APP_SERVER_TIMEOUT: Duration = Duration::from_secs(20);

/// One edit for Codex's config writer (`config/batchWrite`).
#[derive(Clone, Debug, PartialEq)]
pub struct ConfigEdit {
    /// Dotted key path, e.g. `tui.status_line_provider`.
    pub key_path: String,
    /// The JSON value Codex writes as TOML.
    pub value: Value,
    /// `replace` or `upsert`.
    pub merge: &'static str,
}

impl ConfigEdit {
    fn to_json(&self) -> Value {
        json!({"keyPath": self.key_path, "value": self.value, "mergeStrategy": self.merge})
    }
}

/// What `config.toml` needs for the status line.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConfigPlan {
    /// The edits to apply; empty when nothing is missing.
    pub edits: Vec<ConfigEdit>,
    /// A user setting pij found and left alone, with what it means.
    pub left_alone: Vec<String>,
    /// The file could not be read as TOML; nothing is written.
    pub error: Option<String>,
}

/// The `[mcp_servers.pij-statusline]` table pij registers.
#[must_use]
pub fn statusline_server() -> Value {
    json!({
        "command": "pij-rs",
        "args": ["statusline", "codex"],
        "env_vars": CODEX_STATUSLINE_ENV_VARS,
    })
}

fn provider() -> Value {
    json!({"server": CODEX_STATUSLINE_SERVER, "tool": CODEX_STATUSLINE_TOOL})
}

fn toml_to_json(value: &toml::Value) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

/// Plan the status line's three settings against `config.toml`'s text (absent
/// is an empty file). A feature the user turned off, or a provider of their
/// own, is reported and never replaced.
#[must_use]
pub fn plan_codex_config(existing: Option<&str>) -> ConfigPlan {
    let mut plan = ConfigPlan::default();
    let root: toml::Table = match existing.map(str::parse).transpose() {
        Ok(root) => root.unwrap_or_default(),
        Err(error) => {
            plan.error = Some(format!("config.toml is not valid TOML: {error}"));
            return plan;
        }
    };
    match root.get("features").and_then(|features| features.get(FEATURE)) {
        None => plan.edits.push(ConfigEdit {
            key_path: format!("features.{FEATURE}"),
            value: Value::Bool(true),
            merge: "replace",
        }),
        Some(toml::Value::Boolean(true)) => {}
        Some(other) => plan.left_alone.push(format!(
            "features.{FEATURE} = {other}: the user turned Codex's custom status line off, so the pij line stays off"
        )),
    }
    let server = root
        .get("mcp_servers")
        .and_then(|servers| servers.get(CODEX_STATUSLINE_SERVER))
        .map(toml_to_json);
    if server.as_ref() != Some(&statusline_server()) {
        plan.edits.push(ConfigEdit {
            key_path: format!("mcp_servers.{CODEX_STATUSLINE_SERVER}"),
            value: statusline_server(),
            merge: "replace",
        });
    }
    match root.get("tui").and_then(|tui| tui.get("status_line_provider")) {
        None => plan.edits.push(ConfigEdit {
            key_path: "tui.status_line_provider".to_string(),
            value: provider(),
            merge: "replace",
        }),
        Some(current) if toml_to_json(current) == provider() => {}
        Some(other) => plan.left_alone.push(format!(
            "tui.status_line_provider = {other}: the user chose another status line, so the pij line is not shown"
        )),
    }
    plan
}

/// One hook as Codex's `hooks/list` reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedHook {
    pub key: String,
    pub event: String,
    pub command: Option<String>,
    pub current_hash: String,
    pub trust: String,
}

impl ListedHook {
    fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            key: value.get("key")?.as_str()?.to_string(),
            event: value.get("eventName")?.as_str()?.to_string(),
            command: value
                .get("command")
                .and_then(Value::as_str)
                .map(str::to_string),
            current_hash: value.get("currentHash")?.as_str()?.to_string(),
            trust: value.get("trustStatus")?.as_str()?.to_string(),
        })
    }
}

/// pij's own SessionStart hook among `hooks`: the one running `command`.
#[must_use]
pub fn own_hook<'a>(hooks: &'a [ListedHook], command: &str) -> Option<&'a ListedHook> {
    hooks
        .iter()
        .find(|hook| hook.event == "sessionStart" && hook.command.as_deref() == Some(command))
}

/// The trust edit for pij's own hook, when Codex does not trust it yet. Only
/// that one key is written: no other hook's trust is ever touched.
#[must_use]
pub fn plan_trust(hook: &ListedHook) -> Option<ConfigEdit> {
    (hook.trust != "trusted").then(|| ConfigEdit {
        key_path: "hooks.state".to_string(),
        value: json!({ hook.key.clone(): {"trusted_hash": hook.current_hash} }),
        merge: "upsert",
    })
}

/// Where `command` sits under `SessionStart` in `hooks.json`: its group and
/// its handler within the group, the two numbers that end Codex's hook key
/// (`<hooks.json>:session_start:<group>:<handler>`).
#[must_use]
pub fn own_hook_position(hooks: Option<&str>, command: &str) -> Option<(usize, usize)> {
    let doc: Value = serde_json::from_str(hooks?).ok()?;
    doc.get("hooks")?
        .get("SessionStart")?
        .as_array()?
        .iter()
        .enumerate()
        .find_map(|(group, entry)| {
            let handler = entry.get("hooks")?.as_array()?.iter().position(|handler| {
                handler.get("command").and_then(Value::as_str) == Some(command)
            })?;
            Some((group, handler))
        })
}

/// Whether `config.toml` still holds the trust pij last recorded in `marker`
/// (`<key>\n<hash>\n`), for the hook where it sits now (`position`, from
/// [`own_hook_position`]). A group inserted before pij's moves pij's key, so
/// the old key's trust no longer counts. A brake only: `false` makes the
/// installer ask Codex, it never trusts anything by itself.
#[must_use]
pub fn trust_recorded(
    config: Option<&str>,
    marker: Option<&str>,
    position: Option<(usize, usize)>,
) -> bool {
    let Some((key, hash)) = marker.and_then(|marker| {
        let mut lines = marker.lines();
        Some((lines.next()?, lines.next()?))
    }) else {
        return false;
    };
    let Some((group, handler)) = position else {
        return false;
    };
    if !key.ends_with(&format!(":session_start:{group}:{handler}")) {
        return false;
    }
    let Some(root) = config.and_then(|config| config.parse::<toml::Table>().ok()) else {
        return false;
    };
    root.get("hooks")
        .and_then(|hooks| hooks.get("state"))
        .and_then(|state| state.get(key))
        .and_then(|entry| entry.get("trusted_hash"))
        .and_then(toml::Value::as_str)
        == Some(hash)
}

/// Codex's config API, as the installer uses it. The real one is
/// [`AppServer`]; tests fake it.
pub trait CodexConfigApi {
    /// `hooks/list` for the Codex home.
    fn hooks(&mut self) -> Result<Vec<ListedHook>, String>;
    /// `config/batchWrite` to the user's `config.toml`.
    fn write(&mut self, edits: &[ConfigEdit]) -> Result<(), String>;
}

/// Starts Codex's config API for a Codex home.
pub type Connect<'a> = dyn FnMut(&Path) -> Result<Box<dyn CodexConfigApi>, String> + 'a;

/// What one Codex home ended up with.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CodexEnsureReport {
    pub home: PathBuf,
    /// `hooks.json` was rewritten.
    pub hooks_changed: bool,
    /// `config.toml` edits applied, by key path.
    pub config_edits: Vec<String>,
    /// Backups made before writing.
    pub backups: Vec<PathBuf>,
    /// User settings left alone, and why.
    pub left_alone: Vec<String>,
    /// `codex app-server` was started.
    pub launched_codex: bool,
    pub error: Option<String>,
}

/// Install the SessionStart script under `hook_dir`.
pub fn install_codex_session_start_script(hook_dir: &Path) -> std::io::Result<PathBuf> {
    install_script(
        hook_dir,
        CODEX_SESSION_START_SCRIPT_NAME,
        CODEX_SESSION_START_SCRIPT,
    )
}

/// Whether the installed SessionStart script carries this build's bytes.
#[must_use]
pub fn codex_script_is_current(hook_dir: &Path) -> bool {
    std::fs::read_to_string(hook_dir.join(CODEX_SESSION_START_SCRIPT_NAME))
        .ok()
        .as_deref()
        == Some(CODEX_SESSION_START_SCRIPT)
}

/// The `hooks.json` command for the script at `script`.
#[must_use]
pub fn hook_command(script: &Path) -> String {
    shell_command(script)
}

/// Plan `hooks.json` so it lists `command` once under `SessionStart`.
#[must_use]
pub fn plan_codex_hooks(existing: Option<&str>, command: &str) -> EnsurePlan {
    plan_claude_hook(
        existing,
        command,
        "SessionStart",
        CODEX_SESSION_START_SCRIPT_NAME,
    )
}

/// Install pij's Codex footprint in `home`, launching Codex's config API
/// through `connect` only when something is missing. A home that does not
/// exist (Codex never ran) is left alone.
pub fn ensure_codex(home: &Path, hook_dir: &Path, connect: &mut Connect<'_>) -> CodexEnsureReport {
    let mut report = CodexEnsureReport {
        home: home.to_path_buf(),
        ..CodexEnsureReport::default()
    };
    if !home.is_dir() {
        return report;
    }
    let script = match install_codex_session_start_script(hook_dir) {
        Ok(script) => script,
        Err(error) => {
            report.error = Some(format!("could not install the Codex hook script: {error}"));
            return report;
        }
    };
    let command = hook_command(&script);
    let hooks = ensure_file(home, "hooks.json", &command, |existing| {
        plan_codex_hooks(existing, &command)
    });
    if let Some(error) = hooks.error {
        report.error = Some(error);
        return report;
    }
    report.hooks_changed = hooks.changed;
    report.backups.extend(hooks.backup);

    let config_path = home.join("config.toml");
    let config = std::fs::read_to_string(&config_path).ok();
    let plan = plan_codex_config(config.as_deref());
    report.left_alone = plan.left_alone;
    if let Some(error) = plan.error {
        report.error = Some(error);
        return report;
    }
    let marker_path = hook_dir.join(TRUST_MARKER_NAME);
    let marker = std::fs::read_to_string(&marker_path).ok();
    let hooks_text = std::fs::read_to_string(home.join("hooks.json")).ok();
    let position = own_hook_position(hooks_text.as_deref(), &command);
    if plan.edits.is_empty()
        && !hooks.changed
        && trust_recorded(config.as_deref(), marker.as_deref(), position)
    {
        return report;
    }

    report.launched_codex = true;
    let mut api = match connect(home) {
        Ok(api) => api,
        Err(error) => {
            report.error = Some(error);
            return report;
        }
    };
    let mut edits = plan.edits;
    let listed = match api.hooks() {
        Ok(listed) => listed,
        Err(error) => {
            report.error = Some(error);
            return report;
        }
    };
    let Some(own) = own_hook(&listed, &command).cloned() else {
        report.error = Some(format!(
            "Codex does not list the pij SessionStart hook `{command}` from {}",
            home.join("hooks.json").display()
        ));
        return report;
    };
    edits.extend(plan_trust(&own));
    if !edits.is_empty() {
        if config.is_some() {
            let backup = home.join(format!("config.toml.bak-pij-{}", unix_millis()));
            if let Err(error) = std::fs::copy(&config_path, &backup) {
                report.error = Some(format!(
                    "could not back up {} to {}: {error}",
                    config_path.display(),
                    backup.display()
                ));
                return report;
            }
            report.backups.push(backup);
        }
        if let Err(error) = api.write(&edits) {
            report.error = Some(error);
            return report;
        }
        report.config_edits = edits.iter().map(|edit| edit.key_path.clone()).collect();
    }
    let _ = std::fs::write(&marker_path, format!("{}\n{}\n", own.key, own.current_hash));
    report
}

/// Read-only state of pij's Codex footprint, for `pij-rs doctor codex`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct CodexDoctorRow {
    pub item: &'static str,
    pub status: String,
    pub fix: Option<String>,
}

/// Inspect without writing or launching anything.
#[must_use]
pub fn doctor_codex(home: &Path, hook_dir: &Path) -> Vec<CodexDoctorRow> {
    const FIX: &str = "run: pij-rs codex-setup (or just bounce-rs)";
    let row = |item, status: &str, ok: bool| CodexDoctorRow {
        item,
        status: status.to_string(),
        fix: (!ok).then(|| FIX.to_string()),
    };
    if !home.is_dir() {
        return vec![CodexDoctorRow {
            item: "codex home",
            status: format!("{} absent (Codex never ran here)", home.display()),
            fix: None,
        }];
    }
    let mut rows = Vec::new();
    let script = hook_dir.join(CODEX_SESSION_START_SCRIPT_NAME);
    rows.push(if !script.is_file() {
        row("hook script", "missing", false)
    } else if codex_script_is_current(hook_dir) {
        row("hook script", "current", true)
    } else {
        row("hook script", "stale", false)
    });
    let command = hook_command(&script);
    let hooks = std::fs::read_to_string(home.join("hooks.json")).ok();
    rows.push(match plan_codex_hooks(hooks.as_deref(), &command) {
        EnsurePlan::NoChange { .. } => row("hooks.json", "SessionStart hook installed", true),
        EnsurePlan::Write { .. } => row("hooks.json", "SessionStart hook missing or stale", false),
        EnsurePlan::Refuse { error } => CodexDoctorRow {
            item: "hooks.json",
            status: error,
            fix: Some("fix hooks.json by hand; pij will not rewrite it".to_string()),
        },
    });
    let config = std::fs::read_to_string(home.join("config.toml")).ok();
    let plan = plan_codex_config(config.as_deref());
    rows.push(match (&plan.error, plan.edits.is_empty()) {
        (Some(error), _) => CodexDoctorRow {
            item: "status line",
            status: error.clone(),
            fix: Some("fix config.toml by hand; pij will not rewrite it".to_string()),
        },
        (None, true) if plan.left_alone.is_empty() => row("status line", "installed", true),
        (None, true) => CodexDoctorRow {
            item: "status line",
            status: plan.left_alone.join("; "),
            fix: None,
        },
        (None, false) => {
            let missing: Vec<_> = plan
                .edits
                .iter()
                .map(|edit| edit.key_path.as_str())
                .collect();
            row(
                "status line",
                &format!("missing {}", missing.join(", ")),
                false,
            )
        }
    });
    let marker = std::fs::read_to_string(hook_dir.join(TRUST_MARKER_NAME)).ok();
    let position = own_hook_position(hooks.as_deref(), &command);
    rows.push(
        if trust_recorded(config.as_deref(), marker.as_deref(), position) {
            row("hook trust", "trusted", true)
        } else {
            row(
                "hook trust",
                "not trusted (Codex will not run the hook)",
                false,
            )
        },
    );
    rows
}

/// Codex's config API over `codex app-server`'s stdio JSON-RPC: one process,
/// started for one install and stopped (by its own pid) when dropped.
pub struct AppServer {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: u64,
    home: PathBuf,
}

impl AppServer {
    /// Start `codex app-server` for `home` and complete its handshake.
    pub fn connect(home: &Path) -> Result<Self, String> {
        // At most once per daemon boot, and only when the files show drift.
        pij_core::spawns::record("codex.app-server-config");
        // Codex lives wherever the user installed it: resolved through PATH
        // and launched by the path found, never by a bare name (plan 182).
        let mut child = pij_core::program::launch("codex", |program| {
            Command::new(program)
                .arg("app-server")
                .env("CODEX_HOME", home)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
        })
        .map_err(|error| format!("could not start `codex app-server`: {error}"))?;
        let stdin = child.stdin.take().ok_or("codex app-server has no stdin")?;
        let stdout = child
            .stdout
            .take()
            .ok_or("codex app-server has no stdout")?;
        let (sender, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut server = Self {
            child,
            stdin,
            lines,
            next_id: 0,
            home: home.to_path_buf(),
        };
        server.request(
            "initialize",
            json!({"clientInfo": {"name": "pij", "version": env!("CARGO_PKG_VERSION")}}),
        )?;
        server.send(&json!({"jsonrpc": "2.0", "method": "initialized"}))?;
        Ok(server)
    }

    fn send(&mut self, message: &Value) -> Result<(), String> {
        writeln!(self.stdin, "{message}")
            .and_then(|()| self.stdin.flush())
            .map_err(|error| format!("codex app-server stopped reading: {error}"))
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let deadline = Instant::now() + APP_SERVER_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = match self.lines.recv_timeout(left) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => {
                    return Err(format!("codex app-server did not answer {method} in time"));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(format!("codex app-server exited before answering {method}"));
                }
            };
            let Ok(reply) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if reply.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = reply.get("error") {
                return Err(format!("codex app-server refused {method}: {error}"));
            }
            return Ok(reply.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}

impl CodexConfigApi for AppServer {
    fn hooks(&mut self) -> Result<Vec<ListedHook>, String> {
        let home = self.home.display().to_string();
        let result = self.request("hooks/list", json!({"cwds": [home]}))?;
        Ok(result
            .get("data")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.get("hooks").and_then(Value::as_array))
            .flatten()
            .filter_map(ListedHook::from_json)
            .collect())
    }

    fn write(&mut self, edits: &[ConfigEdit]) -> Result<(), String> {
        let edits: Vec<Value> = edits.iter().map(ConfigEdit::to_json).collect();
        let result = self.request(
            "config/batchWrite",
            json!({"edits": edits, "reloadUserConfig": false}),
        )?;
        match result.get("status").and_then(Value::as_str) {
            Some("ok" | "okOverridden") => Ok(()),
            other => Err(format!("codex config/batchWrite answered {other:?}")),
        }
    }
}

impl Drop for AppServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
#[path = "codex_setup_tests.rs"]
mod tests;
