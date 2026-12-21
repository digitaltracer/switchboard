use serde_json::json;
use tokio_rusqlite::rusqlite;

use super::*;

fn session(id: &str, created_at: i64) -> SessionRecord {
    SessionRecord {
        id: id.into(),
        project_id: "switchboard".into(),
        machine_id: "vps".into(),
        agent: "claude".into(),
        prompt_sha256: "p1".into(),
        branch: None,
        worktree_path: None,
        workspace_id: None,
        pane_id: None,
        lifecycle: Lifecycle::Starting,
        agent_status: "unknown".into(),
        revision: 0,
        created_at,
        updated_at: created_at,
        agent_name: Some(format!("sb-{id}")),
        muted: false,
        hook_failed: false,
        error: None,
        start_commit: None,
        herdr_session: None,
        name: None,
        space: None,
        space_id: None,
        in_place: false,
    }
}

fn approval(id: &str, deadline: i64) -> ApprovalRecord {
    ApprovalRecord {
        id: id.into(),
        session_id: "s1".into(),
        tool_name: "Bash".into(),
        tool_input: json!({"command": "ls"}),
        created_at: 0,
        deadline,
        outcome: None,
        reason: None,
        decided_at: None,
        delivery: None,
        number: None,
    }
}

async fn store_with_session() -> Store {
    let store = Store::open_in_memory().await.unwrap();
    store.insert_session(session("s1", 1_000)).await.unwrap();
    store
}

#[test]
fn migrations_are_numbered_contiguously() {
    for (i, (v, _)) in MIGRATIONS.iter().enumerate() {
        assert_eq!(*v as usize, i + 1);
    }
}

#[tokio::test]
async fn opens_file_db_in_wal_and_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sb.db");
    let store = Store::open(&path).await.unwrap();
    assert_eq!(
        store.schema_version().await.unwrap(),
        MIGRATIONS.len() as u32
    );
    store.insert_session(session("s1", 1)).await.unwrap();
    let mode: String = store
        .call(|c| Ok(c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?))
        .await
        .unwrap();
    assert_eq!(mode, "wal");
    drop(store);

    let store = Store::open(&path).await.unwrap();
    assert!(store.get_session("s1").await.unwrap().is_some());
    // Already current: no backup is taken.
    let backups = std::fs::read_dir(dir.path())
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".bak")
        })
        .count();
    assert_eq!(backups, 0);
}

#[test]
fn failed_migration_keeps_version_and_data_and_backs_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sb.db");
    let mut conn = rusqlite::Connection::open(&path).unwrap();
    let v1: &[(u32, &str)] = &[(1, "CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (7);")];
    assert_eq!(migrate::run_with(&mut conn, Some(&path), v1).unwrap(), 1);

    let broken: &[(u32, &str)] = &[v1[0], (2, "CREATE TABLE u (y INTEGER); THIS IS NOT SQL;")];
    let err = migrate::run_with(&mut conn, Some(&path), broken).unwrap_err();
    assert!(err.to_string().contains("migration 2"), "{err}");

    let version: u32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 1);
    let x: i64 = conn.query_row("SELECT x FROM t", [], |r| r.get(0)).unwrap();
    assert_eq!(x, 7);
    let u_exists: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = 'u'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(u_exists, 0, "partial migration must roll back");

    let backup = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().contains(".v1-"))
        .expect("backup written before migrating");
    let b = rusqlite::Connection::open(backup).unwrap();
    let x: i64 = b.query_row("SELECT x FROM t", [], |r| r.get(0)).unwrap();
    assert_eq!(x, 7);
}

#[test]
fn refuses_database_from_newer_binary() {
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.pragma_update(None, "user_version", 99).unwrap();
    let err = migrate::run(&mut conn, None).unwrap_err();
    assert!(err.to_string().contains("newer"), "{err}");
}

#[tokio::test]
async fn operation_retry_returns_existing_record() {
    let store = Store::open_in_memory().await.unwrap();
    assert_eq!(
        store
            .begin_operation("r1", "session_start", "fp", 1)
            .await
            .unwrap(),
        Begin::Started
    );
    let result = json!({"session_id": "s1", "branch": "sb/s1"});
    store
        .finish_operation("r1", OpState::Done, Some("s1"), Some(&result), 2)
        .await
        .unwrap();

    let Begin::Existing(op) = store
        .begin_operation("r1", "session_start", "fp", 3)
        .await
        .unwrap()
    else {
        panic!("expected existing operation");
    };
    assert_eq!(op.state, OpState::Done);
    assert_eq!(op.session_id.as_deref(), Some("s1"));
    assert_eq!(op.result, Some(result));
}

#[tokio::test]
async fn operation_request_id_reuse_with_other_args_is_rejected() {
    let store = Store::open_in_memory().await.unwrap();
    store
        .begin_operation("r1", "session_start", "fp", 1)
        .await
        .unwrap();
    let err = store
        .begin_operation("r1", "session_start", "other", 2)
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::RequestIdReused(_)));
    let err = store
        .begin_operation("r1", "session_stop", "fp", 2)
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::RequestIdReused(_)));
}

#[tokio::test]
async fn pending_operation_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sb.db");
    let store = Store::open(&path).await.unwrap();
    store
        .begin_operation("r1", "session_start", "fp", 1)
        .await
        .unwrap();
    drop(store);
    let store = Store::open(&path).await.unwrap();
    let op = store.get_operation("r1").await.unwrap().unwrap();
    assert_eq!(op.state, OpState::Pending);
}

#[tokio::test]
async fn session_round_trip_and_updates() {
    let store = store_with_session().await;
    assert!(
        store
            .set_session_location("s1", "sb/s1", "/wt/s1", "w2", "w2:p1", 5)
            .await
            .unwrap()
    );
    assert!(
        store
            .set_session_status("s1", Lifecycle::Running, "working", 9, 6)
            .await
            .unwrap()
    );
    let s = store.get_session("s1").await.unwrap().unwrap();
    assert_eq!(s.lifecycle, Lifecycle::Running);
    assert_eq!(s.pane_id.as_deref(), Some("w2:p1"));
    assert_eq!((s.revision, s.updated_at), (9, 6));
    assert!(
        !store
            .set_session_status("nope", Lifecycle::Running, "idle", 0, 7)
            .await
            .unwrap()
    );
    assert_eq!(store.list_sessions().await.unwrap().len(), 1);
}

#[tokio::test]
async fn recent_start_dedupe_window() {
    let store = store_with_session().await;
    let hit = store
        .find_recent_start("switchboard", "vps", "claude", "p1", 1_000)
        .await
        .unwrap();
    assert_eq!(hit.unwrap().id, "s1");
    let outside = store
        .find_recent_start("switchboard", "vps", "claude", "p1", 1_001)
        .await
        .unwrap();
    assert!(outside.is_none());
    let other_machine = store
        .find_recent_start("switchboard", "mac", "claude", "p1", 0)
        .await
        .unwrap();
    assert!(other_machine.is_none());
}

#[tokio::test]
async fn approval_decides_once_and_replay_returns_recorded_outcome() {
    let store = store_with_session().await;
    store.create_approval(approval("a1", 100)).await.unwrap();
    assert_eq!(store.pending_approvals("s1").await.unwrap().len(), 1);

    let first = store
        .decide_approval("a1", Decision::Allow, None, 10)
        .await
        .unwrap();
    assert_eq!(first, DecideOutcome::Applied(Decision::Allow));
    let replay = store
        .decide_approval("a1", Decision::Deny, None, 11)
        .await
        .unwrap();
    assert_eq!(
        replay,
        DecideOutcome::AlreadyDecided {
            outcome: Decision::Allow,
            reason: None
        }
    );
    assert!(store.pending_approvals("s1").await.unwrap().is_empty());
    let a = store.get_approval("a1").await.unwrap().unwrap();
    assert_eq!(a.tool_input, json!({"command": "ls"}));
    assert_eq!(a.decided_at, Some(10));
}

#[tokio::test]
async fn approval_after_deadline_is_denied() {
    let store = store_with_session().await;
    store.create_approval(approval("a1", 100)).await.unwrap();
    let late = store
        .decide_approval("a1", Decision::Allow, None, 100)
        .await
        .unwrap();
    assert_eq!(late, DecideOutcome::Expired);
    let a = store.get_approval("a1").await.unwrap().unwrap();
    assert_eq!(a.outcome, Some(Decision::Deny));
    assert_eq!(a.reason.as_deref(), Some("expired"));
    assert_eq!(
        store
            .decide_approval("missing", Decision::Allow, None, 1)
            .await
            .unwrap(),
        DecideOutcome::NotFound
    );
}

#[tokio::test]
async fn expire_and_deny_pending_sweep_only_undecided() {
    let store = store_with_session().await;
    store.create_approval(approval("a1", 50)).await.unwrap();
    store.create_approval(approval("a2", 500)).await.unwrap();
    store.create_approval(approval("a3", 500)).await.unwrap();
    store
        .decide_approval("a3", Decision::Allow, None, 10)
        .await
        .unwrap();

    let expired = store.expire_approvals(60).await.unwrap();
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].id, "a1");
    let denied = store.deny_pending("s1", "runner_lost", 70).await.unwrap();
    assert_eq!(denied.len(), 1);
    assert_eq!(denied[0].id, "a2");
    let a2 = store.get_approval("a2").await.unwrap().unwrap();
    assert_eq!(
        (a2.outcome, a2.reason.as_deref()),
        (Some(Decision::Deny), Some("runner_lost"))
    );
    let a3 = store.get_approval("a3").await.unwrap().unwrap();
    assert_eq!(a3.outcome, Some(Decision::Allow));
}

#[tokio::test]
async fn a_burst_of_approvals_notifies_once_and_the_next_when_it_closes() {
    let store = store_with_session().await;
    let approval_ids = |store: Store| async move {
        let all = store.outbox_after(0, 100).await.unwrap();
        all.into_iter()
            .filter_map(|e| e.approval_id)
            .collect::<Vec<_>>()
    };
    let mut notified = vec![];
    for id in ["a1", "a2", "a3"] {
        notified.push(
            store
                .create_approval(approval(id, 1_000))
                .await
                .unwrap()
                .notify,
        );
    }
    assert_eq!(
        notified,
        [true, false, false],
        "only the oldest open one notifies"
    );
    assert_eq!(approval_ids(store.clone()).await, ["a1"]);

    // Closing a newer one while the oldest is still open notifies nothing.
    store
        .decide_approval("a3", Decision::Deny, None, 10)
        .await
        .unwrap();
    assert!(
        store
            .notify_next_approval("s1", 3, 10)
            .await
            .unwrap()
            .is_none()
    );
    // Closing the one that notified hands over to the next.
    store
        .decide_approval("a1", Decision::Allow, None, 20)
        .await
        .unwrap();
    let next = store
        .notify_next_approval("s1", 1, 20)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.id, "a2");
    assert_eq!(approval_ids(store.clone()).await, ["a1", "a2"]);
    store
        .decide_approval("a2", Decision::Allow, None, 30)
        .await
        .unwrap();
    assert!(
        store
            .notify_next_approval("s1", 2, 30)
            .await
            .unwrap()
            .is_none()
    );

    // With nothing open, the next request notifies at once.
    assert!(
        store
            .create_approval(approval("a4", 1_000))
            .await
            .unwrap()
            .notify
    );
}

#[tokio::test]
async fn approval_numbers_count_up_and_are_never_reused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let store = Store::open(&path).await.unwrap();
    store.insert_session(session("s1", 1_000)).await.unwrap();
    assert_eq!(
        store
            .create_approval(approval("a1", 100))
            .await
            .unwrap()
            .number,
        1
    );
    assert_eq!(
        store
            .create_approval(approval("a2", 100))
            .await
            .unwrap()
            .number,
        2
    );
    assert!(
        store.create_approval(approval("a2", 100)).await.is_err(),
        "same id twice"
    );
    store
        .decide_approval("a1", Decision::Deny, None, 10)
        .await
        .unwrap();
    drop(store);

    let store = Store::open(&path).await.unwrap();
    assert_eq!(
        store
            .create_approval(approval("a3", 100))
            .await
            .unwrap()
            .number,
        3
    );
    let one = store.get_approval_by_number(1).await.unwrap().unwrap();
    assert_eq!(
        (one.id.as_str(), one.number, one.outcome),
        ("a1", Some(1), Some(Decision::Deny))
    );
    assert!(store.get_approval_by_number(9).await.unwrap().is_none());
}

#[tokio::test]
async fn approvals_require_known_session() {
    let store = Store::open_in_memory().await.unwrap();
    assert!(store.create_approval(approval("a1", 100)).await.is_err());
}

#[tokio::test]
async fn audit_append_and_filter() {
    let store = store_with_session().await;
    store
        .append_audit(1, "bot:dot", Some("s1"), "prompt", &json!({"text": "hi"}))
        .await
        .unwrap();
    store
        .append_audit(2, "admin", None, "registration_opened", &json!({}))
        .await
        .unwrap();
    let all = store.list_audit(None, 10).await.unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].kind, "registration_opened");
    let s1 = store.list_audit(Some("s1"), 10).await.unwrap();
    assert_eq!(s1.len(), 1);
    assert_eq!(s1[0].detail, json!({"text": "hi"}));
}

fn seen(session: &str, pane: &str, kind: &str, title: Option<&str>) -> SeenAgent {
    SeenAgent {
        herdr_session: Some(session.into()),
        pane_id: pane.into(),
        kind: Some(kind.into()),
        name: format!("{session}/{pane}"),
        title: title.map(Into::into),
        space: None,
    }
}

#[tokio::test]
async fn an_agent_that_ends_keeps_the_space_it_ran_in() {
    let store = Store::open_in_memory().await.unwrap();
    let in_space = |space: Option<&str>| SeenAgent {
        space: space.map(Into::into),
        ..seen("hc", "t7", "claude", None)
    };
    store
        .record_agents("mac", vec![in_space(Some("switchboard"))], 1_000)
        .await
        .unwrap();
    // A listing without a space keeps the one known; a new one replaces it.
    store
        .record_agents("mac", vec![in_space(None)], 2_000)
        .await
        .unwrap();
    store
        .record_agents("mac", vec![in_space(Some("udp-backend"))], 3_000)
        .await
        .unwrap();
    store.record_agents("mac", vec![], 4_000).await.unwrap();
    let ended = store.ended_agents(0).await.unwrap();
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].space.as_deref(), Some("udp-backend"));
    assert_eq!(ended[0].ended_at, Some(4_000));
}

#[tokio::test]
async fn agents_missing_from_a_listing_end_and_a_new_occupant_is_a_new_agent() {
    let store = Store::open_in_memory().await.unwrap();
    let a = seen("mono1", "w1:p1", "claude", Some("Fix the build"));
    let b = seen("mono1", "w1:p2", "codex", None);
    store
        .record_agents("mac", vec![a.clone(), b.clone()], 1_000)
        .await
        .unwrap();
    store
        .record_agents("mac", vec![seen("mono1", "w1:p1", "claude", None)], 2_000)
        .await
        .unwrap();
    let ended = store.ended_agents(0).await.unwrap();
    assert_eq!(ended.len(), 1);
    assert_eq!(
        (ended[0].pane_id.as_str(), ended[0].ended_at),
        ("w1:p2", Some(2_000))
    );

    // Another machine's listing leaves this one's agents alone.
    store.record_agents("vps", vec![], 3_000).await.unwrap();
    assert_eq!(store.ended_agents(0).await.unwrap().len(), 1);

    // Claude exits and Codex starts in the same pane: one ended, one new.
    store
        .record_agents("mac", vec![seen("mono1", "w1:p1", "codex", None)], 4_000)
        .await
        .unwrap();
    let ended = store.ended_agents(3_000).await.unwrap();
    assert_eq!(ended.len(), 1);
    assert_eq!(
        (
            ended[0].kind.as_deref(),
            ended[0].title.as_deref(),
            ended[0].first_seen
        ),
        (Some("claude"), Some("Fix the build"), 1_000),
        "a listing without a title keeps the last one"
    );

    // Ended agents are forgotten after a week.
    store
        .record_agents("mac", vec![], 4_000 + 8 * 24 * 60 * 60 * 1000)
        .await
        .unwrap();
    let left = store.ended_agents(0).await.unwrap();
    assert_eq!(left.len(), 1, "only the codex agent that just ended");
}

#[test]
fn migration_8_keeps_outbox_deliveries_and_challenges() {
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    migrate::run_with(&mut conn, None, &MIGRATIONS[..7]).unwrap();
    conn.execute_batch(
        "INSERT INTO devices (id, name, auth_key, approval_key, fingerprint, state, created_at)
         VALUES ('d1', 'phone', 'a', 'b', 'f', 'active', 1);
         INSERT INTO outbox (id, dedupe_key, kind, session_id, approval_id, created_at)
         VALUES (5, 'approval:a1', 'approval', 's1', 'a1', 10);
         INSERT INTO outbox_deliveries (outbox_id, device_id, state, next_attempt_at)
         VALUES (5, 'd1', 'pending', 10);
         INSERT INTO challenges (nonce, device_id, purpose, approval_id, created_at, expires_at)
         VALUES ('n1', 'd1', 'approval', 'a1', 1, 2);",
    )
    .unwrap();
    assert_eq!(
        migrate::run_with(&mut conn, None, &MIGRATIONS[..8]).unwrap(),
        8
    );
    let row: (i64, String, String, Option<String>) = conn
        .query_row(
            "SELECT id, dedupe_key, kind, attention_id FROM outbox",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(row, (5, "approval:a1".into(), "approval".into(), None));
    let deliveries: i64 = conn
        .query_row(
            "SELECT count(*) FROM outbox_deliveries WHERE outbox_id = 5",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(deliveries, 1);
    let nonce: String = conn
        .query_row(
            "SELECT approval_id FROM challenges WHERE nonce = 'n1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(nonce, "a1");
    let broken: i64 = conn
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(broken, 0);
    let schema: String = conn
        .query_row(
            "SELECT group_concat(sql, ';') FROM sqlite_master WHERE tbl_name = 'outbox_deliveries'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(schema.contains("REFERENCES outbox (id)"), "{schema}");
    assert!(schema.contains("outbox_deliveries_due"), "{schema}");
    assert!(!schema.contains("_old"), "{schema}");
    conn.execute_batch(
        "INSERT INTO outbox (dedupe_key, kind, attention_id, created_at)
         VALUES ('waiting:x', 'waiting', 'x', 11);
         INSERT INTO challenges (nonce, device_id, purpose, approval_id, created_at, expires_at)
         VALUES ('n2', 'd1', 'answer', 'occ', 1, 2);",
    )
    .unwrap();
    let next: i64 = conn
        .query_row(
            "SELECT id FROM outbox WHERE dedupe_key = 'waiting:x'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(next, 6, "ids carry on after the copied rows");
    assert!(
        conn.execute(
            "INSERT INTO outbox (dedupe_key, kind, created_at) VALUES ('k', 'bogus', 1)",
            []
        )
        .is_err()
    );
}

fn waiting(id: &str, agent: &str, occurrence: &str, session: Option<&str>) -> AttentionRecord {
    AttentionRecord {
        id: id.into(),
        machine_id: "mac".into(),
        herdr_session: None,
        agent: agent.into(),
        terminal_id: "term_1".into(),
        session_id: session.map(str::to_owned),
        occurrence: occurrence.into(),
        created_at: 10,
        expires_at: 1_000,
        resolved_at: None,
        resolution: None,
    }
}

async fn waiting_keys(store: &Store) -> Vec<String> {
    store
        .outbox_after(0, 100)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == OutboxKind::Waiting)
        .map(|e| e.dedupe_key)
        .collect()
}

#[tokio::test]
async fn a_waiting_push_is_queued_once_per_occurrence() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, queued) = store
        .create_waiting(waiting("at1", "w/cx", "occ1", None))
        .await
        .unwrap();
    assert!(queued);
    let (again, queued) = store
        .create_waiting(waiting("at2", "w/cx", "occ1", None))
        .await
        .unwrap();
    assert_eq!(
        (again.id.as_str(), queued),
        ("at1", false),
        "the first one is kept"
    );
    store
        .create_waiting(waiting("at3", "w/cx", "occ2", None))
        .await
        .unwrap();
    assert_eq!(waiting_keys(&store).await, ["waiting:at1", "waiting:at3"]);
    let e = &store.outbox_after(0, 10).await.unwrap()[0];
    assert_eq!(e.attention_id.as_deref(), Some(a.id.as_str()));
}

#[tokio::test]
async fn a_waiting_push_follows_agent_session_and_global_mutes() {
    let store = Store::open_in_memory().await.unwrap();
    store
        .set_notify_agent("w/quiet", None, Some(true), 1)
        .await
        .unwrap();
    let (_, queued) = store
        .create_waiting(waiting("at1", "w/quiet", "occ1", None))
        .await
        .unwrap();
    assert!(!queued, "a muted agent");
    let mut s = session("s1", 1);
    s.muted = true;
    store.insert_session(s).await.unwrap();
    store
        .create_waiting(waiting("at2", "sb-s1", "occ2", Some("s1")))
        .await
        .unwrap();
    store.set_mute_all(true).await.unwrap();
    let (_, queued) = store
        .create_waiting(waiting("at3", "w/loud", "occ3", None))
        .await
        .unwrap();
    assert!(!queued, "mute-all");
    assert!(waiting_keys(&store).await.is_empty());
    store.set_mute_all(false).await.unwrap();
    store
        .create_waiting(waiting("at4", "w/loud", "occ4", None))
        .await
        .unwrap();
    assert_eq!(waiting_keys(&store).await, ["waiting:at4"]);
}

/// Rows changed on the store's connection so far.
async fn changes(store: &Store) -> u64 {
    store.call(|c| Ok(c.total_changes())).await.unwrap()
}

#[tokio::test]
async fn a_repeated_listing_writes_agent_rows_only_when_they_change_or_once_a_minute() {
    let store = Store::open_in_memory().await.unwrap();
    let a = seen("mono1", "w1:p1", "claude", Some("Fix the build"));
    let b = seen("mono1", "w1:p2", "codex", None);
    store
        .record_agents("mac", vec![a.clone(), b.clone()], 1_000)
        .await
        .unwrap();
    let before = changes(&store).await;
    store
        .record_agents("mac", vec![a.clone(), b.clone()], 31_000)
        .await
        .unwrap();
    assert_eq!(
        changes(&store).await,
        before,
        "same names and titles within a minute"
    );

    let renamed = SeenAgent {
        title: Some("Fix the tests".into()),
        ..a.clone()
    };
    store
        .record_agents("mac", vec![renamed.clone(), b.clone()], 32_000)
        .await
        .unwrap();
    assert_eq!(
        changes(&store).await,
        before + 1,
        "a new title is written at once"
    );

    let before = changes(&store).await;
    store
        .record_agents("mac", vec![renamed.clone(), b.clone()], 62_000)
        .await
        .unwrap();
    assert_eq!(
        changes(&store).await,
        before + 1,
        "the codex agent's last_seen is a minute old"
    );

    // A missing agent still ends at once.
    store
        .record_agents("mac", vec![renamed], 63_000)
        .await
        .unwrap();
    let ended = store.ended_agents(0).await.unwrap();
    assert_eq!(
        (ended.len(), ended[0].pane_id.as_str(), ended[0].ended_at),
        (1, "w1:p2", Some(63_000))
    );
}

#[tokio::test]
async fn the_next_deadline_is_the_earliest_undecided_one() {
    let store = store_with_session().await;
    assert_eq!(store.next_deadline().await.unwrap(), None);
    store.create_approval(approval("a1", 500)).await.unwrap();
    store.create_approval(approval("a2", 50)).await.unwrap();
    assert_eq!(store.next_deadline().await.unwrap(), Some(50));
    store
        .decide_approval("a2", Decision::Deny, None, 10)
        .await
        .unwrap();
    assert_eq!(store.next_deadline().await.unwrap(), Some(500));
}
