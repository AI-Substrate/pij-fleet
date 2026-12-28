use super::*;
use pij_testkit::{fresh_dir, time::scaled};
use std::fs;

#[test]
fn first_trigger_wins_but_idle_never_fires() {
    let root = fresh_dir("plugin-config");
    let cfg = Config::read(&root, &root);
    let p = &cfg.plugin[HEALTH];
    let mut s = Status::default();
    assert!(!p.due(&s, i64::MAX));
    s.turns = 19;
    assert!(!p.due(&s, 1_799_999));
    assert!(p.due(&s, 1_800_000));
    s.turns = 20;
    assert!(p.due(&s, 1));
    fs::create_dir(root.join(".pij")).unwrap();
    fs::write(
        root.join("fyi-plugins.toml"),
        "[plugin.repo-health]\nevery_turns=3\nlargest=2",
    )
    .unwrap();
    let repo = root.join(".pij/fyi-plugins.toml");
    fs::write(&repo, "[plugin.repo-health]\nevery_turns=7").unwrap();
    let cfg = Config::read(&root, &root);
    let p = &cfg.plugin[HEALTH];
    assert_eq!(
        (p.every_turns, p.largest, p.every.as_deref()),
        (Some(7), Some(2), Some("30m"))
    );
    assert_eq!(p.sources["every_turns"], "repo");
    fs::write(repo, "[plugin.repo-health]\nevery='bad'").unwrap();
    let cfg = Config::read(&root, &root);
    assert_eq!(cfg.errors.len(), 1);
    assert_eq!(cfg.plugin[HEALTH].every_turns, Some(3));
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn silent_success_closes_the_group_even_when_a_child_holds_stdout() {
    let root = fresh_dir("plugin-silent");
    fs::write(root.join("silent"), "#!/bin/sh\n/bin/sleep 30 &\nexit 0\n").unwrap();
    let script = Script::load(&root, &["./silent".into()]).unwrap();
    assert_eq!(
        script
            .run(
                &root,
                &root,
                scaled(Duration::from_secs(2)),
                &Status::default()
            )
            .await
            .unwrap(),
        ""
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn command_and_script_are_bound_and_output_and_time_are_bounded() {
    let root = fresh_dir("plugin-approval");
    let path = root.join("report");
    let args = vec!["./report".into()];
    fs::write(&path, "#!/bin/sh\necho original").unwrap();
    let approved = Script::load(&root, &args).unwrap();
    assert_ne!(
        approved.digest,
        Script::load(&root, &["./report".into(), "extra".into()])
            .unwrap()
            .digest
    );
    fs::write(&path, "#!/bin/sh\n/bin/sleep 30").unwrap();
    let changed = Script::load(&root, &args).unwrap();
    assert_ne!(approved.digest, changed.digest);
    assert!(
        approved
            .run(
                &root,
                &root,
                scaled(Duration::from_secs(2)),
                &Status::default()
            )
            .await
            .unwrap()
            .contains("original")
    );
    assert_eq!(
        changed
            .run(
                &root,
                &root,
                scaled(Duration::from_millis(100)),
                &Status::default()
            )
            .await
            .unwrap_err(),
        "timed out"
    );
    fs::write(path, "#!/bin/sh\nprintf '%05000d' 0").unwrap();
    assert!(
        Script::load(&root, &args)
            .unwrap()
            .run(
                &root,
                &root,
                scaled(Duration::from_secs(2)),
                &Status::default()
            )
            .await
            .unwrap_err()
            .contains("4096")
    );
    fs::remove_dir_all(root).unwrap();
}
