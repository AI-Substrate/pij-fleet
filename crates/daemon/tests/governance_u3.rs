//! Governance HTTP contracts and atomic failure boundaries on a real fresh store.

use std::net::SocketAddr;

use serde_json::{Value, json};

#[path = "support/governance_http.rs"]
mod governance_http;
use governance_http::{case, contracts, daemon, post};

#[tokio::test]
async fn project_rename_requires_designated_prime_and_reserves_the_old_slug() {
    let fixtures = contracts();
    let (addr, server, _fresh) = daemon(&fixtures).await;
    let mut request = case(&fixtures, "project-create")["request"].clone();
    let created: Value = post(addr, "/v1/project", &request)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(created["ok"], true, "{created}");
    request["argv"] = json!([
        "project",
        "rename",
        "governance-port",
        "reroll",
        "--why",
        "rename"
    ]);
    let no_prime: Value = post(addr, "/v1/project", &request)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(no_prime["details"]["code"], "E-RS-OWNERSHIP", "{no_prime}");
    request["argv"] = json!(["project", "set", "governance-port", "--prime", "pij-parent"]);
    let set: Value = post(addr, "/v1/project", &request)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(set["ok"], true, "{set}");
    request["argv"] = json!([
        "project",
        "rename",
        "governance-port",
        "reroll",
        "--why",
        "rename"
    ]);
    let outsider = fixtures["fixture_context"]["outsider"].as_str().unwrap();
    let pane = fixtures["fixture_context"]["panes"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(_, id)| id.as_str() == Some(outsider))
        .unwrap()
        .0;
    let mut forged = request.clone();
    forged["caller"]["TMUX_PANE"] = json!(pane);
    let denied: Value = post(addr, "/v1/project", &forged)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(denied["details"]["code"], "E-RS-OWNERSHIP", "{denied}");
    let renamed: Value = post(addr, "/v1/project", &request)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(renamed["ok"], true, "{renamed}");
    assert_eq!(renamed["data"]["project"], "reroll");
    request["argv"] = json!(["project", "show", "governance-port"]);
    let old: Value = post(addr, "/v1/project", &request)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(old["details"]["code"], "E-RS-PROJECT-RENAMED", "{old}");
    request["argv"] = json!(["project", "create", "governance-port"]);
    let reuse: Value = post(addr, "/v1/project", &request)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(reuse["details"]["code"], "E-RS-PROJECT-RENAMED", "{reuse}");
    server.abort();
}

#[tokio::test]
async fn renamed_project_spine_keeps_old_slug_events_visible() {
    let fixtures = contracts();
    let (addr, server, fresh) = daemon(&fixtures).await;
    let create = case(&fixtures, "project-create")["request"].clone();
    let created: Value = post(addr, "/v1/project", &create)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(created["ok"], true, "{created}");
    let mut append = case(&fixtures, "spine-append")["request"].clone();
    append["argv"] = json!([
        "spine",
        "append",
        "--kind",
        "test.old",
        "--project",
        "governance-port"
    ]);
    let appended: Value = post(addr, "/v1/spine", &append).await.json().await.unwrap();
    assert_eq!(appended["ok"], true, "{appended}");
    let task: Value = post(addr, "/v1/task", &case(&fixtures, "task-set")["request"])
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(task["ok"], true, "{task}");
    let mut set_prime = create.clone();
    set_prime["argv"] = json!(["project", "set", "governance-port", "--prime", "pij-parent"]);
    let set: Value = post(addr, "/v1/project", &set_prime)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(set["ok"], true, "{set}");
    let pool = pij_store::open(&fresh.path()).await.unwrap();
    let store = pij_store::SqliteOrchestration::new(pool);
    store
        .rename_project(
            "governance-port",
            "reroll",
            "rename",
            &"pij-parent".into(),
            5,
        )
        .await
        .unwrap();
    let mut read = case(&fixtures, "spine-events")["request"].clone();
    read["argv"] = json!(["spine", "events", "--project", "reroll"]);
    let history: Value = post(addr, "/v1/spine", &read).await.json().await.unwrap();
    assert_eq!(history["ok"], true, "{history}");
    let events = history["data"]["events"].as_array().unwrap();
    assert!(
        events.iter().any(|event| event["kind"] == "test.old"),
        "{history}"
    );
    assert!(
        events
            .iter()
            .any(|event| event["kind"] == "project-created"),
        "{history}"
    );
    let node: Value = post(addr, "/v1/node", &case(&fixtures, "node-show")["request"])
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        node["data"]["node"]["assignments"][0]["project"], "reroll",
        "{node}"
    );
    let fleet = pij_store::fleet::read_seats(std::path::Path::new(&fresh.path()))
        .await
        .unwrap();
    assert_eq!(
        fleet.prime_projects.get("pij-parent"),
        Some(&vec!["reroll".into()])
    );
    read["argv"] = json!(["spine", "events", "--project", "governance-port"]);
    let old: Value = post(addr, "/v1/spine", &read).await.json().await.unwrap();
    assert_eq!(old["details"]["code"], "E-RS-PROJECT-RENAMED", "{old}");
    server.abort();
}

#[tokio::test]
async fn renamed_stream_ids_refuse_and_the_new_id_shows_its_fence() {
    let fixtures = contracts();
    let (addr, server, fresh) = daemon(&fixtures).await;
    let mut request = case(&fixtures, "project-create")["request"].clone();
    let created: Value = post(addr, "/v1/project", &request)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(created["ok"], true, "{created}");
    let store = pij_store::SqliteOrchestration::new(pij_store::open(&fresh.path()).await.unwrap());
    let plan = pij_core::orchestration::StreamPlan {
        project: "governance-port".into(),
        slug: "contracts".into(),
        ordinal: 139,
        branch: "s139/contracts".into(),
        worktree: "/tmp/example".into(),
        base_ref: "main".into(),
    };
    store
        .reserve_stream(&plan, &"pij-parent".into(), 1)
        .await
        .unwrap();
    store
        .set_fence(&pij_core::orchestration::Fence {
            id: "fence-test".into(),
            stream: "governance-port:contracts".into(),
            paths: vec!["crates/**".into()],
            shared: vec![],
            declared_by: "pij-parent".into(),
            declared_at: 1,
        })
        .await
        .unwrap();
    store
        .rename_project(
            "governance-port",
            "reroll",
            "rename",
            &"pij-parent".into(),
            2,
        )
        .await
        .unwrap();

    for (path, argv) in [
        (
            "/v1/stream",
            json!(["stream", "show", "governance-port:contracts"]),
        ),
        (
            "/v1/stream",
            json!(["stream", "close", "governance-port:contracts"]),
        ),
        (
            "/v1/fence",
            json!([
                "fence",
                "set",
                "governance-port:contracts",
                "--paths",
                "crates/**"
            ]),
        ),
        (
            "/v1/fence",
            json!(["fence", "show", "--stream", "governance-port:contracts"]),
        ),
    ] {
        request["argv"] = argv;
        let response: Value = post(addr, path, &request).await.json().await.unwrap();
        assert_eq!(
            response["details"]["code"], "E-RS-PROJECT-RENAMED",
            "{response}"
        );
        assert!(
            response["details"]["next"]
                .as_str()
                .unwrap()
                .contains("reroll:contracts"),
            "{response}"
        );
    }
    request["argv"] = json!(["fence", "show", "--stream", "reroll:contracts"]);
    let shown: Value = post(addr, "/v1/fence", &request)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(shown["data"]["fences"][0]["id"], "fence-test", "{shown}");
    request["argv"] = json!(["stream", "show", "other:missing"]);
    let missing: Value = post(addr, "/v1/stream", &request)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(missing["details"]["code"], "E-RS-NOT-FOUND", "{missing}");
    request["argv"] = json!(["fence", "show", "--stream", "other:missing"]);
    let empty: Value = post(addr, "/v1/fence", &request)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(empty["data"]["fences"], json!([]), "{empty}");
    server.abort();
}

#[tokio::test]
async fn u3_governance_refuses_unknown_flags_and_forged_actor_without_mutation() {
    let fixtures = contracts();
    let (addr, server, _fresh) = daemon(&fixtures).await;
    for extra in [
        vec!["--unknown", "discard-me"],
        vec!["--actor", "pij-outsider"],
    ] {
        let mut request = case(&fixtures, "project-create")["request"].clone();
        request["argv"]
            .as_array_mut()
            .expect("argv")
            .extend(extra.into_iter().map(Value::from));
        let response = post(addr, "/v1/project", &request).await;
        assert!(!response.status().is_success());
        let response: Value = response.json().await.expect("decodable refusal");
        assert_eq!(response["ok"], false);
        assert!(
            response["details"]["code"]
                .as_str()
                .expect("refusal code")
                .starts_with("E-RS-")
        );
    }
    let projects: Value = post(
        addr,
        "/v1/project",
        &case(&fixtures, "project-list")["request"],
    )
    .await
    .json()
    .await
    .expect("list");
    assert!(
        projects["data"]["projects"]
            .as_array()
            .expect("projects")
            .is_empty()
    );
    server.abort();
}

#[tokio::test]
async fn u3_every_prime_unset_publishes_its_own_transition_not_an_old_null_record() {
    let fixtures = contracts();
    let (addr, server, _fresh) = daemon(&fixtures).await;
    let mut previous = 0;
    for id in ["prime-set", "prime-unset", "prime-set", "prime-unset"] {
        let response = post(addr, "/v1/orchestration", &case(&fixtures, id)["request"]).await;
        assert!(response.status().is_success(), "{id}");
        let response: Value = response.json().await.expect("envelope");
        let seq = response["data"]["seq"].as_u64().expect("new sequence");
        assert!(
            seq > previous,
            "new designation/unset may not reuse an older event sequence"
        );
        previous = seq;
    }
    server.abort();
}

#[tokio::test]
async fn u3_metadata_mutations_do_not_invent_a_parent_permission_policy() {
    let fixtures = contracts();
    let (addr, server, _fresh) = daemon(&fixtures).await;
    let outsider = fixtures["fixture_context"]["outsider"]
        .as_str()
        .expect("outsider");
    let pane = fixtures["fixture_context"]["panes"]
        .as_object()
        .expect("panes")
        .iter()
        .find(|(_, id)| id.as_str() == Some(outsider))
        .expect("outsider pane")
        .0;
    let mut request = case(&fixtures, "attest-plan")["request"].clone();
    request["caller"]["TMUX_PANE"] = json!(pane);
    let response = post(addr, "/v1/attest", &request).await;
    assert!(response.status().is_success());
    let response: Value = response.json().await.expect("attestation");
    assert_eq!(response["data"]["attestation"]["attested_by"], outsider);
    let node: Value = post(addr, "/v1/node", &case(&fixtures, "node-show")["request"])
        .await
        .json()
        .await
        .expect("node");
    assert_eq!(
        node["data"]["node"]["plan_id"],
        response["data"]["attestation"]["plan_id"]
    );
    server.abort();
}

#[tokio::test]
async fn u3_dispatch_hash_and_recipient_ack_are_checked_before_idempotent_replay() {
    let fixtures = contracts();
    let (addr, server, fresh) = daemon(&fixtures).await;
    let packet = std::path::PathBuf::from(fresh.path()).with_extension("packet.json");
    let bytes = serde_json::to_vec(&case(&fixtures, "attest-plan")).expect("fixture packet bytes");
    tokio::fs::write(&packet, &bytes).await.expect("packet");
    let mut request = case(&fixtures, "dispatch-create")["request"].clone();
    request["argv"][3] = json!(packet);
    let response = post(addr, "/v1/dispatch", &request).await;
    assert!(
        response.status().is_success(),
        "dispatch must use the existing durable delivery path"
    );
    let response: Value = response.json().await.expect("dispatch");
    let dispatch = &response["data"]["dispatch"];
    let digest = dispatch["packet_sha256"].as_str().expect("digest");
    assert_eq!(digest.len(), 64);
    assert_eq!(dispatch["msg_id"], dispatch["id"]);
    assert_ne!(
        dispatch["state"], "acked",
        "queue acceptance cannot invent a brief acknowledgement"
    );

    let mut ack = case(&fixtures, "dispatch-ack")["request"].clone();
    ack["argv"][1] = dispatch["id"].clone();
    ack["argv"][3] = json!("0".repeat(64));
    let wrong = post(addr, "/v1/ack", &ack).await;
    assert!(!wrong.status().is_success());
    let wrong: Value = wrong.json().await.expect("sha refusal");
    assert_eq!(
        wrong["details"]["code"],
        fixtures["refusals"]["packet_sha"]["response"]["details"]["code"]
    );
    ack["argv"][3] = json!(digest);
    let first: Value = post(addr, "/v1/ack", &ack).await.json().await.expect("ack");
    assert_eq!(first["ok"], true);
    let replay: Value = post(addr, "/v1/ack", &ack)
        .await
        .json()
        .await
        .expect("replay");
    assert_eq!(replay["data"]["seq"], first["data"]["seq"]);
    assert_eq!(
        replay["data"]["dispatch"]["ack"],
        first["data"]["dispatch"]["ack"]
    );
    ack["caller"] = case(&fixtures, "dispatch-create")["request"]["caller"].clone();
    let wrong_actor = post(addr, "/v1/ack", &ack).await;
    assert!(
        !wrong_actor.status().is_success(),
        "sender cannot replay recipient acknowledgement"
    );
    tokio::fs::remove_file(&packet)
        .await
        .expect("remove owned fixture packet");
    server.abort();
}

fn replace_flag(request: &mut Value, name: &str, value: Value) {
    let argv = request["argv"].as_array_mut().expect("argv");
    if let Some(index) = argv.iter().position(|arg| arg == name) {
        argv[index + 1] = value;
    } else {
        argv.extend([json!(name), value]);
    }
}

async fn grant_fixture_baton(addr: SocketAddr, fixtures: &Value) -> Value {
    let mut request = case(fixtures, "baton-request")["request"].clone();
    let argv = request["argv"].as_array_mut().expect("argv");
    let pin = argv
        .iter()
        .position(|arg| arg == "--pin")
        .expect("optional fixture pin");
    argv.drain(pin..pin + 2);
    let requested: Value = post(addr, "/v1/orchestration", &request)
        .await
        .json()
        .await
        .expect("request");
    assert_eq!(requested["ok"], true);
    let mut grant = case(fixtures, "baton-grant")["request"].clone();
    replace_flag(
        &mut grant,
        "--to",
        requested["data"]["request"]["id"].clone(),
    );
    let granted: Value = post(addr, "/v1/orchestration", &grant)
        .await
        .json()
        .await
        .expect("grant");
    assert_eq!(granted["ok"], true);
    granted["data"]["lease"].clone()
}

async fn destructive_rollback(id: &str) {
    let fixtures = contracts();
    let (addr, server, fresh) = daemon(&fixtures).await;
    let mut request = case(&fixtures, id)["request"].clone();
    if id == "prime-unset" {
        let response = post(
            addr,
            "/v1/orchestration",
            &case(&fixtures, "prime-set")["request"],
        )
        .await;
        assert!(response.status().is_success());
    } else {
        let response = post(
            addr,
            "/v1/orchestration",
            &case(&fixtures, "baton-define")["request"],
        )
        .await;
        assert!(response.status().is_success());
        let lease = grant_fixture_baton(addr, &fixtures).await;
        replace_flag(&mut request, "--lease-id", lease["lease_id"].clone());
    }
    let pool = pij_store::open(&fresh.path())
        .await
        .expect("same private database for fault injection");
    let store = pij_store::SqliteOrchestration::new(pool.clone());
    let baton = fixtures["fixture_context"]["records"]["baton"]["name"]
        .as_str()
        .expect("baton name");
    let lease_before = store.lease(baton).await.expect("lease before");
    let requests_before = store
        .list_baton_requests(baton)
        .await
        .expect("requests before");
    let prime_before = store.prime().await.expect("prime before");
    sqlx::query("CREATE TRIGGER u3_reject_publication BEFORE INSERT ON spine_events BEGIN SELECT RAISE(ABORT, 'injected event publication failure'); END")
        .execute(&pool).await.expect("install private fault");
    let response = post(addr, "/v1/orchestration", &request).await;
    assert!(
        response.status().is_server_error(),
        "{id}: injected event fault must be honest failure"
    );
    assert_eq!(
        store.lease(baton).await.expect("lease after"),
        lease_before,
        "{id}: row mutation rolled back"
    );
    assert_eq!(
        store
            .list_baton_requests(baton)
            .await
            .expect("requests after"),
        requests_before,
        "{id}: request lifecycle rolled back"
    );
    assert_eq!(
        store.prime().await.expect("prime after"),
        prime_before,
        "{id}: designation rolled back"
    );
    sqlx::query("DROP TRIGGER u3_reject_publication")
        .execute(&pool)
        .await
        .expect("remove private fault");
    let retried = post(addr, "/v1/orchestration", &request).await;
    assert!(
        retried.status().is_success(),
        "{id}: same transition remains available after rollback"
    );
    server.abort();
}

#[tokio::test]
async fn u3_baton_return_publication_failure_rolls_back_row_and_request() {
    destructive_rollback("baton-return").await;
}

#[tokio::test]
async fn u3_baton_reclaim_publication_failure_rolls_back_row_and_request() {
    destructive_rollback("baton-reclaim").await;
}

#[tokio::test]
async fn u3_prime_unset_publication_failure_preserves_designation() {
    destructive_rollback("prime-unset").await;
}

#[tokio::test]
async fn u3_old_http_return_cannot_release_a_reacquired_lease_even_for_same_holder() {
    let fixtures = contracts();
    let (addr, server, _fresh) = daemon(&fixtures).await;
    assert!(
        post(
            addr,
            "/v1/orchestration",
            &case(&fixtures, "baton-define")["request"]
        )
        .await
        .status()
        .is_success()
    );
    let first = grant_fixture_baton(addr, &fixtures).await;
    let mut request = case(&fixtures, "baton-return")["request"].clone();
    replace_flag(&mut request, "--lease-id", first["lease_id"].clone());
    assert!(
        post(addr, "/v1/orchestration", &request)
            .await
            .status()
            .is_success()
    );
    let second = grant_fixture_baton(addr, &fixtures).await;
    assert_ne!(first["lease_id"], second["lease_id"]);
    let stale: Value = post(addr, "/v1/orchestration", &request)
        .await
        .json()
        .await
        .expect("stale refusal");
    assert_eq!(stale["ok"], false);
    assert_eq!(stale["details"]["code"], "E-RS-LEASE-STALE");
    assert_eq!(stale["details"]["current_lease"], second["lease_id"]);
    let argv = request["argv"].as_array_mut().expect("argv");
    let token = argv
        .iter()
        .position(|arg| arg == "--lease-id")
        .expect("token");
    argv.drain(token..token + 2);
    let missing: Value = post(addr, "/v1/orchestration", &request)
        .await
        .json()
        .await
        .expect("missing token refusal");
    assert_eq!(missing["details"]["code"], "E-RS-LEASE-STALE");
    let shown: Value = post(
        addr,
        "/v1/orchestration",
        &case(&fixtures, "baton-show")["request"],
    )
    .await
    .json()
    .await
    .expect("show");
    assert_eq!(
        shown["data"]["lease"], second,
        "no stale/missing-token request may release the new lease"
    );
    server.abort();
}

/// F184: an authenticated request with no caller context is answered by
/// every listed read leaf, never refused for want of a caller. A write leaf,
/// and a read that claims an `--actor`, still refuse `E-RS-NO-CALLER`; a
/// request without the key is refused before any of it.
#[tokio::test]
async fn read_leaves_answer_a_callerless_request_and_writes_still_need_a_caller() {
    let fixtures = contracts();
    let (addr, server, _fresh) = daemon(&fixtures).await;
    let created = post(
        addr,
        "/v1/project",
        &case(&fixtures, "project-create")["request"],
    )
    .await;
    assert!(created.status().is_success());
    let created: Value = created.json().await.expect("created");
    let slug = created["data"]["project"]["slug"]
        .as_str()
        .expect("slug")
        .to_string();
    let callerless = |argv: Vec<&str>| json!({"argv": argv, "caller": {"cwd": "/work/project"}});
    let code = |answer: &Value| {
        answer["details"]["code"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };

    let reads: Vec<(&str, Vec<&str>)> = vec![
        ("/v1/project", vec!["project", "list"]),
        ("/v1/project", vec!["project", "show", &slug]),
        ("/v1/stream", vec!["stream", "list"]),
        ("/v1/stream", vec!["stream", "show", "no-such-stream"]),
        ("/v1/fence", vec!["fence", "show"]),
        ("/v1/node", vec!["node", "show", "pij-worker"]),
        ("/v1/spine", vec!["spine", "events", "--limit", "5"]),
        ("/v1/spine", vec!["spine", "render", "--limit", "5"]),
    ];
    for (path, argv) in reads {
        let answer: Value = post(addr, path, &callerless(argv.clone()))
            .await
            .json()
            .await
            .expect("decodable");
        assert_ne!(code(&answer), "E-RS-NO-CALLER", "{argv:?}: {answer}");
        if argv.contains(&"no-such-stream") {
            assert_eq!(code(&answer), "E-RS-NOT-FOUND", "{argv:?}: {answer}");
        } else {
            assert_eq!(answer["ok"], true, "{argv:?}: {answer}");
        }
    }
    let shown: Value = post(addr, "/v1/project", &callerless(vec!["project", "list"]))
        .await
        .json()
        .await
        .expect("list");
    assert_eq!(
        shown["data"]["projects"][0]["slug"],
        slug.as_str(),
        "{shown}"
    );

    for (path, argv) in [
        ("/v1/project", vec!["project", "create", "Callerless"]),
        (
            "/v1/spine",
            vec!["spine", "append", "--kind", "x.callerless"],
        ),
        (
            "/v1/project",
            vec!["project", "list", "--actor", "pij-parent"],
        ),
    ] {
        let response = post(addr, path, &callerless(argv.clone())).await;
        assert!(!response.status().is_success(), "{argv:?}");
        let answer: Value = response.json().await.expect("decodable refusal");
        assert_eq!(code(&answer), "E-RS-NO-CALLER", "{argv:?}: {answer}");
    }

    let unauthenticated = reqwest::Client::new()
        .post(format!("http://{addr}/v1/project"))
        .json(&callerless(vec!["project", "list"]))
        .send()
        .await
        .expect("HTTP request");
    assert_eq!(unauthenticated.status(), reqwest::StatusCode::UNAUTHORIZED);
    server.abort();
}
