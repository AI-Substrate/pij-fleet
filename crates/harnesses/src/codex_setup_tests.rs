use std::cell::RefCell;
use std::rc::Rc;

use super::*;

fn edit_keys(plan: &ConfigPlan) -> Vec<&str> {
    plan.edits
        .iter()
        .map(|edit| edit.key_path.as_str())
        .collect()
}

#[test]
fn an_empty_config_gets_all_three_status_line_settings() {
    let plan = plan_codex_config(None);
    assert_eq!(
        edit_keys(&plan),
        [
            "features.tui_extensions_statusline",
            "mcp_servers.pij-statusline",
            "tui.status_line_provider"
        ]
    );
    assert!(plan.left_alone.is_empty() && plan.error.is_none());
}

#[test]
fn an_installed_config_needs_nothing() {
    let config = r#"
model = "m"
[features]
daemon_auto_start = false
tui_extensions_statusline = true
[mcp_servers.pij-statusline]
command = "pij-rs"
args = ["statusline", "codex"]
env_vars = ["TMUX_PANE", "PIJ_SESSION_ID", "PIJ_SPAWN_ID", "PIJ_RS_STATE_DIR", "PIJ_RS_ADDR"]
[tui.status_line_provider]
server = "pij-statusline"
tool = "pij_statusline"
"#;
    assert_eq!(plan_codex_config(Some(config)), ConfigPlan::default());
}

#[test]
fn a_users_own_choices_are_reported_and_never_replaced() {
    let config = r#"
[features]
tui_extensions_statusline = false
[tui]
status_line_provider = "default"
"#;
    let plan = plan_codex_config(Some(config));
    assert_eq!(edit_keys(&plan), ["mcp_servers.pij-statusline"]);
    assert_eq!(plan.left_alone.len(), 2, "{:?}", plan.left_alone);
}

#[test]
fn a_stale_pij_server_is_replaced_whole() {
    let config = "[mcp_servers.pij-statusline]\ncommand = \"/old/pij-rs\"\n";
    assert_eq!(
        edit_keys(&plan_codex_config(Some(config)))[1],
        "mcp_servers.pij-statusline"
    );
}

#[test]
fn malformed_toml_is_refused_with_no_edits() {
    let plan = plan_codex_config(Some("[features\n"));
    assert!(plan.edits.is_empty());
    assert!(plan.error.is_some());
}

fn hook(command: &str, trust: &str) -> ListedHook {
    ListedHook {
        key: format!("/h/hooks.json:session_start:0:{command}"),
        event: "sessionStart".to_string(),
        command: Some(command.to_string()),
        current_hash: format!("sha256:{command}"),
        trust: trust.to_string(),
    }
}

#[test]
fn only_pijs_own_hook_is_trusted() {
    let listed = [
        hook("/x/foreign.sh", "untrusted"),
        hook("/s/codex-session-start-pij.sh", "untrusted"),
    ];
    let own = own_hook(&listed, "/s/codex-session-start-pij.sh").expect("own hook");
    let edit = plan_trust(own).expect("untrusted needs an edit");
    assert_eq!(
        edit.value,
        json!({"/h/hooks.json:session_start:0:/s/codex-session-start-pij.sh":
            {"trusted_hash": "sha256:/s/codex-session-start-pij.sh"}})
    );
    assert_eq!(edit.merge, "upsert");
    assert!(plan_trust(&hook("/s/codex-session-start-pij.sh", "trusted")).is_none());
}

#[test]
fn recorded_trust_must_still_be_in_the_config_for_the_hooks_current_key() {
    let marker = "/h/hooks.json:session_start:0:0\nsha256:a\n";
    let config = "[hooks.state.\"/h/hooks.json:session_start:0:0\"]\ntrusted_hash = \"sha256:a\"\n";
    let here = Some((0, 0));
    assert!(trust_recorded(Some(config), Some(marker), here));
    assert!(!trust_recorded(
        Some(&config.replace("sha256:a", "sha256:b")),
        Some(marker),
        here
    ));
    assert!(!trust_recorded(Some(config), None, here));
    assert!(!trust_recorded(None, Some(marker), here));
    assert!(
        !trust_recorded(Some(config), Some(marker), Some((1, 0))),
        "a group inserted before pij's moves its key"
    );
    assert!(!trust_recorded(Some(config), Some(marker), None));
}

/// Review of #373: a user's SessionStart group inserted before pij's after
/// install moves pij's hook key; the next install must ask Codex and trust
/// the new key, though hooks.json and the status line need no change.
#[test]
fn a_group_inserted_before_pijs_is_trusted_again() {
    let dir = tempfile_dir("codex-moved");
    let home = dir.join("codex");
    let hook_dir = dir.join("pij-rs");
    std::fs::create_dir_all(&home).unwrap();
    let writes = Rc::new(RefCell::new(Vec::new()));
    let launches = Rc::new(RefCell::new(0));
    let mut connect = {
        let writes = Rc::clone(&writes);
        let launches = Rc::clone(&launches);
        move |home: &Path| -> Result<Box<dyn CodexConfigApi>, String> {
            *launches.borrow_mut() += 1;
            Ok(Box::new(FakeCodex {
                home: home.to_path_buf(),
                writes: Rc::clone(&writes),
            }))
        }
    };
    assert_eq!(ensure_codex(&home, &hook_dir, &mut connect).error, None);
    let installed = std::fs::read_to_string(home.join("hooks.json")).unwrap();
    let mut doc: Value = serde_json::from_str(&installed).unwrap();
    doc["hooks"]["SessionStart"].as_array_mut().unwrap().insert(
        0,
        json!({"hooks": [{"type": "command", "command": "/u/mine.sh"}]}),
    );
    std::fs::write(home.join("hooks.json"), doc.to_string()).unwrap();
    assert!(
        doctor_codex(&home, &hook_dir)
            .iter()
            .any(|row| row.item == "hook trust" && row.fix.is_some()),
        "doctor sees the moved hook as untrusted"
    );

    let again = ensure_codex(&home, &hook_dir, &mut connect);
    assert_eq!(again.error, None);
    assert!(again.launched_codex && !again.hooks_changed);
    assert_eq!(again.config_edits, ["hooks.state"]);
    assert_eq!(
        writes.borrow().last().unwrap()[0].value,
        json!({"hooks.json:session_start:1:0": {"trusted_hash": "sha256:h"}})
    );
    let third = ensure_codex(&home, &hook_dir, &mut connect);
    assert!(!third.launched_codex, "settled again");
    assert_eq!(*launches.borrow(), 2);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A fake Codex: lists whatever `hooks.json` names under SessionStart as one
/// untrusted hook, and applies writes to `config.toml` the way Codex would for
/// these keys (enough to make the next boot's check pass).
struct FakeCodex {
    home: PathBuf,
    writes: Rc<RefCell<Vec<Vec<ConfigEdit>>>>,
}

impl CodexConfigApi for FakeCodex {
    fn hooks(&mut self) -> Result<Vec<ListedHook>, String> {
        let text =
            std::fs::read_to_string(self.home.join("hooks.json")).map_err(|e| e.to_string())?;
        let doc: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let config = std::fs::read_to_string(self.home.join("config.toml")).unwrap_or_default();
        Ok(doc["hooks"]["SessionStart"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .flat_map(|(group, entry)| {
                let config = config.clone();
                entry["hooks"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .enumerate()
                    .map(move |(index, handler)| {
                        let key = format!("hooks.json:session_start:{group}:{index}");
                        let trusted = config.contains(&key);
                        ListedHook {
                            key,
                            event: "sessionStart".to_string(),
                            command: handler["command"].as_str().map(str::to_string),
                            current_hash: "sha256:h".to_string(),
                            trust: if trusted { "trusted" } else { "untrusted" }.to_string(),
                        }
                    })
            })
            .collect())
    }

    fn write(&mut self, edits: &[ConfigEdit]) -> Result<(), String> {
        self.writes.borrow_mut().push(edits.to_vec());
        let path = self.home.join("config.toml");
        let mut root: toml::Table = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .parse()
            .map_err(|e: toml::de::Error| e.to_string())?;
        for edit in edits {
            let value: toml::Value =
                serde_json::from_value(edit.value.clone()).map_err(|e| e.to_string())?;
            let mut parts: Vec<&str> = edit.key_path.split('.').collect();
            let last = parts.pop().expect("key");
            let mut table = &mut root;
            for part in parts {
                table = table
                    .entry(part)
                    .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                    .as_table_mut()
                    .expect("table");
            }
            match (edit.merge, table.get_mut(last), value) {
                ("upsert", Some(toml::Value::Table(existing)), toml::Value::Table(new)) => {
                    existing.extend(new);
                }
                (_, _, value) => {
                    table.insert(last.to_string(), value);
                }
            }
        }
        std::fs::write(&path, toml::to_string(&root).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())
    }
}

#[test]
fn install_is_additive_backed_up_and_idempotent() {
    let dir = tempfile_dir("codex-setup");
    let home = dir.join("codex");
    let hook_dir = dir.join("pij-rs");
    std::fs::create_dir_all(&home).unwrap();
    let user_config = "model = \"m\"\n[features]\ndaemon_auto_start = false\n";
    std::fs::write(home.join("config.toml"), user_config).unwrap();
    let foreign_hooks =
        r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"/u/mine.sh"}]}]}}"#;
    std::fs::write(home.join("hooks.json"), foreign_hooks).unwrap();

    let writes = Rc::new(RefCell::new(Vec::new()));
    let launches = Rc::new(RefCell::new(0));
    let mut connect = {
        let writes = Rc::clone(&writes);
        let launches = Rc::clone(&launches);
        move |home: &Path| -> Result<Box<dyn CodexConfigApi>, String> {
            *launches.borrow_mut() += 1;
            Ok(Box::new(FakeCodex {
                home: home.to_path_buf(),
                writes: Rc::clone(&writes),
            }))
        }
    };

    let first = ensure_codex(&home, &hook_dir, &mut connect);
    assert_eq!(first.error, None);
    assert!(first.hooks_changed && first.launched_codex);
    assert_eq!(
        first.config_edits,
        [
            "features.tui_extensions_statusline",
            "mcp_servers.pij-statusline",
            "tui.status_line_provider",
            "hooks.state"
        ]
    );
    assert_eq!(
        first.backups.len(),
        2,
        "hooks.json and config.toml backed up"
    );
    let backups: Vec<String> = first
        .backups
        .iter()
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect();
    assert!(backups.contains(&user_config.to_string()));
    assert!(backups.contains(&foreign_hooks.to_string()));
    let hooks = std::fs::read_to_string(home.join("hooks.json")).unwrap();
    assert!(hooks.contains("/u/mine.sh"), "foreign hook kept: {hooks}");
    assert!(hooks.contains(CODEX_SESSION_START_SCRIPT_NAME));
    let trust = &writes.borrow()[0][3];
    assert_eq!(
        trust.value,
        json!({"hooks.json:session_start:1:0": {"trusted_hash": "sha256:h"}}),
        "only pij's hook (the second group) is trusted"
    );
    let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(config.contains("daemon_auto_start = false"), "{config}");

    let second = ensure_codex(&home, &hook_dir, &mut connect);
    assert_eq!(second.error, None);
    assert!(!second.hooks_changed && !second.launched_codex);
    assert!(second.config_edits.is_empty() && second.backups.is_empty());
    assert_eq!(*launches.borrow(), 1, "a second boot launches nothing");
    assert!(
        doctor_codex(&home, &hook_dir)
            .iter()
            .all(|row| row.fix.is_none())
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_absent_codex_home_is_left_alone() {
    let dir = tempfile_dir("codex-absent");
    let mut connect = |_: &Path| -> Result<Box<dyn CodexConfigApi>, String> {
        panic!("no Codex home: nothing to launch")
    };
    let report = ensure_codex(&dir.join("none"), &dir.join("pij-rs"), &mut connect);
    assert!(!report.launched_codex && report.error.is_none());
    assert!(!dir.join("none").exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn doctor_names_what_is_missing_with_its_fix() {
    let dir = tempfile_dir("codex-doctor");
    let home = dir.join("codex");
    std::fs::create_dir_all(&home).unwrap();
    let rows = doctor_codex(&home, &dir.join("pij-rs"));
    let missing: Vec<_> = rows
        .iter()
        .filter(|row| row.fix.is_some())
        .map(|row| row.item)
        .collect();
    assert_eq!(
        missing,
        ["hook script", "hooks.json", "status line", "hook trust"]
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

fn tempfile_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pij-{name}-{}-{}",
        std::process::id(),
        unix_millis()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
