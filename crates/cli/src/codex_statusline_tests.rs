use super::*;

const PROC: &str = r#""proc":{"pid":41,"proc_start":20261215111504}"#;

fn ok(extra: &str) -> String {
    format!(
        r#"{{"ok":true,"command":"pij whoami","v":2,"data":{{"id":"pij-calm-otter","harness":"codex",{PROC},"role":null,"pending_fyis":0{extra}}}}}"#
    )
}

fn mine(_: ProcIdentity) -> bool {
    true
}

fn theirs(_: ProcIdentity) -> bool {
    false
}

#[test]
fn this_sessions_own_seat_is_named_with_role_and_fyis() {
    let raw = ok("")
        .replace(r#""role":null"#, r#""role":"reviewer""#)
        .replace(r#""pending_fyis":0"#, r#""pending_fyis":3"#);
    assert_eq!(
        pij_state(Some(&raw), &mine, None),
        Pij::Seat {
            id: "pij-calm-otter".to_string(),
            role: Some("reviewer".to_string()),
            fyis: 3
        }
    );
}

#[test]
fn another_processes_seat_is_never_named() {
    assert_eq!(pij_state(Some(&ok("")), &theirs, None), Pij::PaneHeld);
}

#[test]
fn a_spawned_seat_registers_until_bound() {
    let refused = r#"{"ok":false,"command":"pij whoami","v":2,"error":"refused"}"#;
    assert_eq!(
        pij_state(Some(refused), &theirs, Some("pij-calm-otter")),
        Pij::Registering
    );
    let pending = ok("").replace(PROC, r#""proc":null"#);
    assert_eq!(
        pij_state(Some(&pending), &theirs, Some("pij-calm-otter")),
        Pij::Registering
    );
    assert_eq!(pij_state(Some(refused), &theirs, None), Pij::Unregistered);
}

#[test]
fn a_second_copy_of_a_live_conversation_says_double() {
    let raw = format!(
        r#"{{"ok":false,"error":"refused","code":"{CONVERSATION_LIVE_CODE}","details":{{"seat":"pij-calm-otter","pane":"%7"}}}}"#
    );
    assert_eq!(
        pij_state(Some(&raw), &mine, None),
        Pij::Double("pij-calm-otter in %7".to_string())
    );
}

/// Review of #373: the status line's own client answers a daemon it can't
/// reach (no key, connection refused, a bad address) with an adapter refusal
/// envelope, not bare text. That is a down daemon, never "unregistered", and
/// so never a reason to adopt.
#[test]
fn an_unreached_daemon_is_down_never_unregistered() {
    let unreached = crate::render(
        &crate::setup_refusal::<Value>(
            "pij whoami",
            pij_core::error::PijError::Adapter {
                adapter: "transport".to_string(),
                message: "connection refused".to_string(),
            },
        ),
        true,
    );
    assert!(unreached.contains("\"ok\":false"), "{unreached}");
    for spawned in [None, Some("pij-calm-otter")] {
        let pij = pij_state(Some(&unreached), &mine, spawned);
        assert_eq!(pij, Pij::DaemonDown, "{spawned:?}");
        assert!(!startup_adopt_due(
            &pij,
            true,
            false,
            0,
            Duration::ZERO,
            None
        ));
    }
    for kind in ["auth", "skew", "adapter"] {
        let raw = format!(r#"{{"ok":false,"command":"pij whoami","v":2,"error":"{kind}"}}"#);
        assert_eq!(
            pij_state(Some(&raw), &mine, None),
            Pij::DaemonDown,
            "{kind}"
        );
    }
    let absent = r#"{"ok":false,"command":"pij whoami","v":2,"error":"not_found"}"#;
    assert_eq!(pij_state(Some(absent), &mine, None), Pij::Unregistered);
}

#[test]
fn no_pane_no_segment_and_no_answer_is_daemon_down() {
    assert_eq!(pij_state(None, &mine, None), Pij::None);
    assert_eq!(
        pij_state(Some("pij-rs: connection refused"), &mine, None),
        Pij::DaemonDown
    );
}

fn leaves(tree: &Value, out: &mut Vec<String>) {
    match tree {
        Value::String(text) => out.push(text.clone()),
        Value::Array(items) => items.iter().for_each(|item| leaves(item, out)),
        Value::Object(map) => {
            if let Some(children) = map.get("children") {
                leaves(children, out);
            }
        }
        _ => {}
    }
}

fn rendered(tree: &Value) -> String {
    let mut out = Vec::new();
    leaves(tree, &mut out);
    out.join("|")
}

#[test]
fn the_footer_carries_codex_essentials_beside_the_seat() {
    let state = json!({
        "account": {"rate_limits": [{"primary_limit": {"used_percent": 12.4, "window_minutes": 300}}]},
        "thread": {
            "agent": {"state": "working"},
            "model": {"display_name": "GPT-X", "reasoning_level": "high"},
            "workspace": {"cwd": "/w/pij"},
            "usage": {"context": {"used_percentage": 41.6, "used_tokens": 104_000, "context_window_size": 258_000}}
        }
    });
    let pij = Pij::Seat {
        id: "pij-calm-otter".to_string(),
        role: None,
        fyis: 2,
    };
    assert_eq!(
        rendered(&render(&state, &pij, Some("main"))),
        "42%|pij|⎇ main|⛓ pij-calm-otter| ✉2|•|GPT-X high|working|104k/258k|5h 12%"
    );
    assert_eq!(
        rendered(&render(&json!({}), &Pij::None, None)),
        "•|?",
        "a bare snapshot still renders"
    );
}

#[test]
fn the_server_advertises_one_statusline_entrypoint_and_reads_it() {
    let mut seen = Vec::new();
    let mut footer = |state: &Value| {
        seen.push(state.clone());
        json!("footer")
    };
    let list = reply(
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        &mut footer,
    )
    .unwrap();
    assert_eq!(
        list["result"]["tools"][0]["_meta"]["openai/ui"]["entrypoints"],
        json!([{"type": "statusline", "resourceUri": CODEX_STATUSLINE_URI}])
    );
    let read = reply(
        &json!({"jsonrpc": "2.0", "id": 2, "method": "resources/read", "params": {
            "uri": CODEX_STATUSLINE_URI,
            "_meta": {"com.openai/codex-statusline-state": {"thread": {"id": "t"}}}
        }})
        .to_string(),
        &mut footer,
    )
    .unwrap();
    assert_eq!(
        read["result"]["contents"],
        json!([{"uri": CODEX_STATUSLINE_URI, "mimeType": "application/json", "text": "\"footer\""}])
    );
    assert!(
        reply(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            &mut footer
        )
        .is_none()
    );
    let unknown = reply(r#"{"jsonrpc":"2.0","id":3,"method":"nope"}"#, &mut footer).unwrap();
    assert_eq!(unknown["error"]["code"], -32601);
    assert_eq!(seen, [json!({"thread": {"id": "t"}})]);
}

#[test]
fn the_startup_adopt_fires_only_for_an_unseated_hand_started_pane_early_on() {
    let early = Duration::from_secs(1);
    let due = |pij: &Pij, tmux, spawned, tries, start, last| {
        startup_adopt_due(pij, tmux, spawned, tries, start, last)
    };
    assert!(due(&Pij::Unregistered, true, false, 0, early, None));
    assert!(due(
        &Pij::Unregistered,
        true,
        false,
        1,
        early,
        Some(STARTUP_ADOPT_GAP)
    ));
    let seat = Pij::Seat {
        id: "pij-calm-otter".to_string(),
        role: None,
        fyis: 0,
    };
    for pij in [
        seat,
        Pij::PaneHeld,
        Pij::Double("x in %1".to_string()),
        Pij::DaemonDown,
        Pij::Registering,
        Pij::None,
    ] {
        assert!(!due(&pij, true, false, 0, early, None), "{pij:?}");
    }
    assert!(
        !due(&Pij::Unregistered, false, false, 0, early, None),
        "outside tmux"
    );
    assert!(
        !due(&Pij::Unregistered, true, true, 0, early, None),
        "a spawned seat"
    );
    assert!(!due(
        &Pij::Unregistered,
        true,
        false,
        STARTUP_ADOPT_TRIES,
        early,
        None
    ));
    assert!(!due(
        &Pij::Unregistered,
        true,
        false,
        0,
        STARTUP_ADOPT_WINDOW,
        None
    ));
    assert!(!due(
        &Pij::Unregistered,
        true,
        false,
        1,
        early,
        Some(Duration::from_millis(500))
    ));
}

/// The line Codex draws for a tree: a row's children one space apart (its
/// `gap: 1`), a text node's own children run together.
fn terminal_line(tree: &Value) -> String {
    tree["children"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|node| {
            let mut out = Vec::new();
            leaves(node, &mut out);
            out.concat()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The renderer and the daemon's composer recognizer share one shape: every
/// pij segment this server draws reads back as a Codex footer with its model
/// (2026-12-15, pane %1711: the first pij footer was never recognized, so
/// every delivery to the seat was held `unrecognized`).
#[test]
fn every_rendered_footer_is_recognized_by_the_composer_parser() {
    let state = json!({
        "thread": {
            "agent": {"state": "ready"},
            "model": {"display_name": "GPT-6.3-Astra", "reasoning_level": "high"},
            "workspace": {"cwd": "/w/hack"}
        }
    });
    let seat = Pij::Seat {
        id: "pij-advisory-bobcat".to_string(),
        role: None,
        fyis: 0,
    };
    let live = terminal_line(&render(&state, &seat, Some("main")));
    assert_eq!(
        live, "hack ⎇ main ⛓ pij-advisory-bobcat • GPT-6.3-Astra high ready",
        "the line recorded live from pane %1711"
    );
    for pij in [
        seat,
        Pij::Seat {
            id: "pij-calm-otter".to_string(),
            role: Some("reviewer".to_string()),
            fyis: 2,
        },
        Pij::Double("pij-calm-otter in %7".to_string()),
        Pij::Registering,
        Pij::Unregistered,
        Pij::PaneHeld,
        Pij::DaemonDown,
    ] {
        let line = format!("  {}", terminal_line(&render(&state, &pij, Some("main"))));
        let parsed = pij_harnesses::parse_codex_footer(&line);
        assert_eq!(
            parsed.map(|footer| footer.model),
            Some("GPT-6.3-Astra"),
            "{pij:?}: {line:?}"
        );
    }
}
