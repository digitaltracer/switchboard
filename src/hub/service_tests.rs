use std::time::Duration;

use serde_json::json;
use tokio::task::JoinHandle;

use super::*;
use crate::proto::WorktreeLocation;
use crate::proto::auth::hash_token;
use crate::proto::{Outcome, PROTOCOL_VERSION, Req, Resp};

const T0: i64 = 1_700_000_000_000;

fn config() -> HubConfig {
    config_with("")
}

fn config_with(extra: &str) -> HubConfig {
    let vps = hash_token("vps-token");
    let mac = hash_token("mac-token");
    HubConfig::parse(&format!(
        r#"
        public_url = "https://hub.example.com"
        listen = "127.0.0.1:0"
        database = "/var/lib/switchboard/hub.db"
        [auth]
        passphrase_hash = "$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA"
        [[machines]]
        id = "vps"
        token_hash = "{vps}"
        [[machines]]
        id = "mac"
        token_hash = "{mac}"
        [[projects]]
        id = "switchboard"
        aliases = ["sb"]
        description = "this repo"
        repos = {{ vps = "/srv/switchboard", mac = "/Users/me/switchboard" }}
        deny_patterns = ["rm -rf /"]
        [[projects]]
        id = "maconly"
        description = "only on the mac"
        repos = {{ mac = "/Users/me/maconly" }}
        default_agent = "codex"
        {extra}
        "#
    ))
    .unwrap()
}

struct Rig {
    svc: Arc<SessionService>,
    clock: Clock,
    bot: Caller,
}

async fn rig_with(store: Store) -> Rig {
    rig_cfg(config(), store)
}

fn rig_cfg(cfg: HubConfig, store: Store) -> Rig {
    let clock = Clock::manual(T0);
    Rig {
        svc: SessionService::new(cfg, store, clock.clone()),
        clock,
        bot: Caller::new("mcp:test"),
    }
}

async fn rig() -> Rig {
    rig_with(Store::open_in_memory().await.unwrap()).await
}

struct FakeRunner {
    svc: Arc<SessionService>,
    machine: String,
    generation: u64,
    outbound: mpsc::Receiver<Frame>,
}

fn owned(session_id: &str, status: &str) -> OwnedSession {
    OwnedSession {
        session_id: session_id.into(),
        workspace_id: "w2".into(),
        pane_id: Some("w2:p1".into()),
        agent_status: status.into(),
        hook_failed: false,
    }
}

async fn connect(
    svc: &Arc<SessionService>,
    machine: &str,
    sessions: Vec<OwnedSession>,
) -> FakeRunner {
    connect_with(svc, machine, sessions, vec![]).await
}

async fn connect_with(
    svc: &Arc<SessionService>,
    machine: &str,
    sessions: Vec<OwnedSession>,
    mut capabilities: Vec<String>,
) -> FakeRunner {
    capabilities.push(CAP_PLACE.into());
    connect_only(svc, machine, sessions, capabilities).await
}

/// A runner with exactly these capabilities.
async fn connect_only(
    svc: &Arc<SessionService>,
    machine: &str,
    sessions: Vec<OwnedSession>,
    capabilities: Vec<String>,
) -> FakeRunner {
    let hello = Hello {
        machine_id: machine.into(),
        protocol_version: PROTOCOL_VERSION,
        runner_version: "test".into(),
        herdr_version: Some("0.9.1".into()),
        sessions,
        capabilities,
    };
    let (generation, outbound) = svc.runner_connected(machine, hello).await;
    FakeRunner {
        svc: svc.clone(),
        machine: machine.into(),
        generation,
        outbound,
    }
}

impl FakeRunner {
    async fn req(&mut self) -> Req {
        match tokio::time::timeout(Duration::from_secs(5), self.outbound.recv())
            .await
            .expect("a request reaches the runner")
            .expect("connection open")
        {
            Frame::Req(r) => r,
            other => panic!("unexpected {other:?}"),
        }
    }

    async fn no_req(&mut self) {
        let got = tokio::time::timeout(Duration::from_millis(100), self.outbound.recv()).await;
        assert!(got.is_err(), "unexpected frame {got:?}");
    }

    async fn reply(&self, id: u64, outcome: Outcome) {
        self.svc
            .runner_frame(
                &self.machine,
                self.generation,
                Frame::Resp(Resp { id, outcome }),
            )
            .await;
    }

    async fn ok(&self, id: u64, v: Value) {
        self.reply(id, Outcome::Ok(v)).await;
    }

    async fn event(&self, ev: Event) {
        self.svc
            .runner_frame(&self.machine, self.generation, Frame::Event(ev))
            .await;
    }

    async fn drop_conn(&self) {
        self.svc
            .runner_disconnected(&self.machine, self.generation)
            .await;
    }

    /// Answers the next request, which must be a start, as the real runner would.
    async fn accept_start(&mut self) -> String {
        let req = self.req().await;
        let Op::StartSession {
            session_id, branch, ..
        } = req.op
        else {
            panic!("expected a start, got {:?}", req.op);
        };
        self.ok(
            req.id,
            json!({"session_id": session_id, "branch": Some(branch).filter(|b| !b.is_empty()), "worktree_path": "/wt/x",
                   "workspace_id": "w2", "pane_id": "w2:p1"}),
        )
        .await;
        session_id
    }
}

fn start_req(machine: &str, prompt: &str, request_id: Option<&str>) -> StartRequest {
    StartRequest {
        project_id: "switchboard".into(),
        prompt: prompt.into(),
        machine_id: Some(machine.into()),
        agent: None,
        notify: true,
        request_id: request_id.map(str::to_owned),
        backend: None,
        space_id: None,
        place: StartPlace::Project,
    }
}

fn spawn_start(r: &Rig, req: StartRequest) -> JoinHandle<Result<StartResult, HubError>> {
    let (svc, bot) = (r.svc.clone(), r.bot.clone());
    tokio::spawn(async move { svc.start(&bot, req).await })
}

async fn started(r: &Rig, runner: &mut FakeRunner, req: StartRequest) -> StartResult {
    let task = spawn_start(r, req);
    runner.accept_start().await;
    task.await.unwrap().unwrap()
}

async fn approval_requested(
    runner: &FakeRunner,
    session_id: &str,
    approval_id: &str,
    input: Value,
) {
    runner
        .event(Event::ApprovalRequested {
            session_id: session_id.into(),
            approval_id: approval_id.into(),
            tool_name: "Bash".into(),
            tool_input: input,
            deadline_ms: 280_000,
        })
        .await;
}

/// A running session with a fresh prompt, so the dedupe window never matches.
async fn running(r: &Rig, runner: &mut FakeRunner) -> String {
    let prompt = format!("do it {}", random_id());
    started(r, runner, start_req(&runner.machine.clone(), &prompt, None))
        .await
        .session_id
}

// Routing and validation.

#[tokio::test]
async fn a_start_named_in_its_prompt_keeps_the_name_and_sends_the_rest() {
    let r = rig().await;
    let mut mac = connect(&r.svc, "mac", vec![]).await;
    let task = spawn_start(
        &r,
        start_req("mac", "fix the login test and name it auth-fix", None),
    );
    let req = mac.req().await;
    let Op::StartSession { prompt, .. } = &req.op else {
        panic!("{:?}", req.op);
    };
    assert_eq!(prompt, "fix the login test");
    mac.ok(req.id, json!({"workspace_id": "w2", "pane_id": "w2:p1"}))
        .await;
    let started = task.await.unwrap().unwrap();
    assert_eq!(started.name.as_deref(), Some("auth-fix"));
    let live = r.svc.live().await.unwrap();
    let hits = route::match_target("auth-fix", &live);
    assert_eq!(hits.len(), 1, "`use auth-fix` finds it");
    assert_eq!(hits[0].label(), "auth-fix");
}

#[tokio::test]
async fn start_goes_to_the_requested_machine_and_is_recorded_before_the_runner_is_asked() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let mut mac = connect(&r.svc, "mac", vec![]).await;
    let task = spawn_start(&r, start_req("mac", "fix the bug", Some("rq-1")));
    let req = mac.req().await;
    let Op::StartSession {
        session_id,
        repo_path,
        deny_patterns,
        agent,
        ..
    } = &req.op
    else {
        panic!("{:?}", req.op);
    };
    assert_eq!(repo_path, "/Users/me/switchboard");
    assert_eq!(deny_patterns, &["rm -rf /".to_string()]);
    assert_eq!(*agent, Agent::Claude);
    let op = r.svc.store().get_operation("rq-1").await.unwrap().unwrap();
    assert_eq!(op.state, OpState::Pending);
    assert_eq!(op.session_id.as_deref(), Some(session_id.as_str()));
    let s = r
        .svc
        .store()
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (s.machine_id.as_str(), s.lifecycle),
        ("mac", Lifecycle::Starting)
    );
    vps.no_req().await;

    mac.ok(
        req.id,
        json!({"branch": format!("sb/{session_id}"), "workspace_id": "w2", "pane_id": "w2:p1"}),
    )
    .await;
    let out = task.await.unwrap().unwrap();
    assert_eq!(out.outcome, StartOutcome::Started);
    assert_eq!(out.machine_id, "mac");
    let s = r
        .svc
        .get(&out.session_id, None, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(s.lifecycle, Lifecycle::Running);
    assert_eq!(s.agent_name, Some(agent_name(&out.session_id)));
    let op = r.svc.store().get_operation("rq-1").await.unwrap().unwrap();
    assert_eq!(op.state, OpState::Done);
}

#[tokio::test]
async fn unknown_ids_and_offline_machines_fail_fast() {
    let r = rig().await;
    let mut req = start_req("vps", "x", None);
    req.project_id = "nope".into();
    assert_eq!(
        r.svc.start(&r.bot, req).await.unwrap_err().code(),
        "unknown_project"
    );
    let req = start_req("pi", "x", None);
    assert_eq!(
        r.svc.start(&r.bot, req).await.unwrap_err().code(),
        "unknown_machine"
    );
    let mut req = start_req("vps", "x", None);
    req.project_id = "maconly".into();
    assert_eq!(
        r.svc.start(&r.bot, req).await.unwrap_err().code(),
        "project_not_on_machine"
    );
    // The mac is configured but its runner is not connected: no record, no waiting.
    let err = r
        .svc
        .start(&r.bot, start_req("mac", "x", Some("rq-off")))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "machine_offline");
    assert!(
        r.svc
            .store()
            .get_operation("rq-off")
            .await
            .unwrap()
            .is_none()
    );
    assert!(r.svc.list().await.unwrap().is_empty());
    let mut req = start_req("vps", "  ", None);
    req.project_id = "sb".into();
    assert_eq!(
        r.svc.start(&r.bot, req).await.unwrap_err().code(),
        "bad_request"
    );
}

#[tokio::test]
async fn aliases_resolve_to_the_project_and_the_default_machine_is_vps() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let mut req = start_req("vps", "x", None);
    req.project_id = "sb".into();
    req.machine_id = None;
    let out = started(&r, &mut vps, req).await;
    assert_eq!(
        (out.project_id.as_str(), out.machine_id.as_str()),
        ("switchboard", "vps")
    );
}

// Idempotency.

#[tokio::test]
async fn retried_request_id_returns_the_same_session_and_reuse_is_rejected() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let first = started(&r, &mut vps, start_req("vps", "task", Some("rq-1"))).await;
    // Past the dedupe window, so only the request id can match.
    r.clock.advance(Duration::from_secs(120));
    let again = r
        .svc
        .start(&r.bot, start_req("vps", "task", Some("rq-1")))
        .await
        .unwrap();
    assert_eq!(again.session_id, first.session_id);
    assert_eq!(again.outcome, StartOutcome::Replayed);
    vps.no_req().await;
    let err = r
        .svc
        .start(&r.bot, start_req("vps", "another task", Some("rq-1")))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "request_id_reused");
}

#[tokio::test]
async fn retry_while_the_first_start_is_in_flight_does_not_start_twice() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let first = spawn_start(&r, start_req("vps", "task", Some("rq-1")));
    let req = vps.req().await;
    let err = r
        .svc
        .start(&r.bot, start_req("vps", "task", Some("rq-1")))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "outcome_unknown");
    vps.no_req().await;
    vps.ok(req.id, json!({})).await;
    first.await.unwrap().unwrap();
}

#[tokio::test]
async fn start_dedupe_is_scoped_by_project_machine_agent_and_prompt_for_60_seconds() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let mut mac = connect(&r.svc, "mac", vec![]).await;
    let first = started(&r, &mut vps, start_req("vps", "task", None)).await;

    r.clock.advance(Duration::from_secs(59));
    let dup = r
        .svc
        .start(&r.bot, start_req("vps", "task", Some("rq-dup")))
        .await
        .unwrap();
    assert_eq!(
        (dup.session_id.as_str(), dup.outcome),
        (first.session_id.as_str(), StartOutcome::Deduplicated)
    );
    vps.no_req().await;
    // The deduplicated answer is recorded under the request id too.
    let replay = r
        .svc
        .start(&r.bot, start_req("vps", "task", Some("rq-dup")))
        .await
        .unwrap();
    assert_eq!(replay.session_id, first.session_id);

    let other_prompt = started(&r, &mut vps, start_req("vps", "task 2", None)).await;
    assert_ne!(other_prompt.session_id, first.session_id);
    let other_machine = started(&r, &mut mac, start_req("mac", "task", None)).await;
    assert_ne!(other_machine.session_id, first.session_id);
    let mut codex = start_req("vps", "task", None);
    codex.agent = Some(Agent::Codex);
    let other_agent = started(&r, &mut vps, codex).await;
    assert_ne!(other_agent.session_id, first.session_id);

    r.clock.advance(Duration::from_secs(2));
    let later = started(&r, &mut vps, start_req("vps", "task", None)).await;
    assert_ne!(later.session_id, first.session_id);
}

#[tokio::test]
async fn a_failed_start_is_not_deduplicated_and_its_failure_is_replayed() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let task = spawn_start(&r, start_req("vps", "task", Some("rq-1")));
    let req = vps.req().await;
    vps.reply(
        req.id,
        Outcome::Err(ProtoError::new(
            ErrorCode::HooksUntrusted,
            "no SessionStart",
        )),
    )
    .await;
    let err = task.await.unwrap().unwrap_err();
    assert_eq!(err.code(), "hooks_untrusted");
    let err = r
        .svc
        .start(&r.bot, start_req("vps", "task", Some("rq-1")))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "hooks_untrusted");
    let retry = started(&r, &mut vps, start_req("vps", "task", None)).await;
    assert_eq!(retry.outcome, StartOutcome::Started);
}

// Connection loss during a start, and reconciliation.

#[tokio::test]
async fn drop_mid_start_is_outcome_unknown_and_the_hello_reconciles_it() {
    let r = rig().await;
    let mut mac = connect(&r.svc, "mac", vec![]).await;
    let task = spawn_start(&r, start_req("mac", "task", Some("rq-1")));
    let req = mac.req().await;
    let Op::StartSession { session_id, .. } = req.op else {
        panic!()
    };
    mac.drop_conn().await;
    let err = task.await.unwrap().unwrap_err();
    let HubError::OutcomeUnknown {
        operation_id,
        session_id: sid,
    } = &err
    else {
        panic!("{err:?}");
    };
    assert_eq!(
        (operation_id.as_str(), sid.as_deref()),
        ("rq-1", Some(session_id.as_str()))
    );
    assert_eq!(
        r.svc
            .start(&r.bot, start_req("mac", "other", None))
            .await
            .unwrap_err()
            .code(),
        "machine_offline"
    );
    assert_eq!(
        r.svc
            .start(&r.bot, start_req("mac", "task", Some("rq-1")))
            .await
            .unwrap_err()
            .code(),
        "outcome_unknown"
    );

    // The runner finished the start anyway; its hello says so.
    let mut mac = connect(&r.svc, "mac", vec![owned(&session_id, "working")]).await;
    let s = r.svc.get(&session_id, None, Duration::ZERO).await.unwrap();
    assert_eq!(
        (s.lifecycle, s.agent_status.as_str()),
        (Lifecycle::Running, "working")
    );
    let replay = r
        .svc
        .start(&r.bot, start_req("mac", "task", Some("rq-1")))
        .await
        .unwrap();
    assert_eq!(replay.session_id, session_id);
    let next = started(&r, &mut mac, start_req("mac", "other", None)).await;
    assert_ne!(next.session_id, session_id);
    mac.no_req().await;
}

#[tokio::test]
async fn a_start_missing_from_the_hello_blocks_new_starts_until_settled() {
    let r = rig().await;
    let mut mac = connect(&r.svc, "mac", vec![]).await;
    let task = spawn_start(&r, start_req("mac", "task", Some("rq-1")));
    let req = mac.req().await;
    let Op::StartSession { session_id, .. } = req.op else {
        panic!()
    };
    mac.drop_conn().await;
    task.await.unwrap().unwrap_err();

    let mut mac = connect(&r.svc, "mac", vec![]).await;
    assert_eq!(
        r.svc
            .start(&r.bot, start_req("mac", "other", None))
            .await
            .unwrap_err()
            .code(),
        "reconciling"
    );
    // Too early to call it failed: the runner may still be creating the worktree.
    let svc = r.svc.clone();
    let check = tokio::spawn(async move { svc.recheck("mac").await });
    let list = mac.req().await;
    assert_eq!(list.op, Op::ListSessions);
    mac.ok(list.id, json!([])).await;
    check.await.unwrap().unwrap();
    assert_eq!(r.svc.readiness("mac"), Readiness::Ready);
    assert_eq!(
        r.svc
            .start(&r.bot, start_req("mac", "other", None))
            .await
            .unwrap_err()
            .code(),
        "reconciling"
    );

    r.clock.advance(START_TIMEOUT);
    let svc = r.svc.clone();
    let check = tokio::spawn(async move { svc.recheck("mac").await });
    let list = mac.req().await;
    mac.ok(list.id, json!([])).await;
    check.await.unwrap().unwrap();
    let s = r.svc.get(&session_id, None, Duration::ZERO).await.unwrap();
    assert_eq!(s.lifecycle, Lifecycle::Failed);
    let err = r
        .svc
        .start(&r.bot, start_req("mac", "task", Some("rq-1")))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "start_failed");
    started(&r, &mut mac, start_req("mac", "other", None)).await;
}

#[tokio::test]
async fn the_runners_own_audit_settles_an_unresolved_start() {
    let r = rig().await;
    let mut mac = connect(&r.svc, "mac", vec![]).await;
    let task = spawn_start(&r, start_req("mac", "task", Some("rq-1")));
    let Op::StartSession { session_id, .. } = mac.req().await.op else {
        panic!()
    };
    mac.drop_conn().await;
    task.await.unwrap().unwrap_err();
    let mac = connect(&r.svc, "mac", vec![]).await;
    mac.event(Event::Audit {
        session_id: session_id.clone(),
        kind: "prompt".into(),
        detail: json!({"initial": true}),
    })
    .await;
    let s = r.svc.get(&session_id, None, Duration::ZERO).await.unwrap();
    assert_eq!(s.lifecycle, Lifecycle::Running);
    let replay = r
        .svc
        .start(&r.bot, start_req("mac", "task", Some("rq-1")))
        .await
        .unwrap();
    assert_eq!(replay.session_id, session_id);
}

#[tokio::test]
async fn hello_settles_running_and_stopping_sessions_the_runner_no_longer_has() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let a = running(&r, &mut vps).await;
    let b = running(&r, &mut vps).await;
    let svc = r.svc.clone();
    let bot = r.bot.clone();
    let b2 = b.clone();
    let stop = tokio::spawn(async move { svc.stop(&bot, &b2, false).await });
    vps.req().await;
    vps.drop_conn().await;
    assert_eq!(stop.await.unwrap().unwrap_err().code(), "outcome_unknown");
    connect(&r.svc, "vps", vec![]).await;
    let a = r.svc.get(&a, None, Duration::ZERO).await.unwrap();
    assert_eq!(a.lifecycle, Lifecycle::Exited);
    let b = r.svc.get(&b, None, Duration::ZERO).await.unwrap();
    assert_eq!(b.lifecycle, Lifecycle::Stopped);
}

#[tokio::test]
async fn stale_generation_replies_and_events_are_ignored() {
    let r = rig().await;
    let mut old = connect(&r.svc, "vps", vec![]).await;
    let sid = running(&r, &mut old).await;
    let svc = r.svc.clone();
    let s2 = sid.clone();
    let prompt = tokio::spawn(async move { svc.read_history(&s2, 10).await });
    let req = old.req().await;
    let new = connect(&r.svc, "vps", vec![owned(&sid, "idle")]).await;
    // The old connection's reply is dropped; the read already failed when the new one attached.
    old.ok(req.id, json!({"text": "stale"})).await;
    assert_eq!(prompt.await.unwrap().unwrap_err().code(), "machine_offline");
    old.event(Event::AgentStatus {
        session_id: sid.clone(),
        agent_status: "blocked".into(),
        revision: 0,
    })
    .await;
    assert_eq!(
        r.svc
            .get(&sid, None, Duration::ZERO)
            .await
            .unwrap()
            .agent_status,
        "idle"
    );
    // Losing the old connection doesn't take the machine offline.
    old.drop_conn().await;
    assert_eq!(r.svc.readiness("vps"), Readiness::Ready);
    new.event(Event::AgentStatus {
        session_id: sid.clone(),
        agent_status: "blocked".into(),
        revision: 0,
    })
    .await;
    assert_eq!(
        r.svc
            .get(&sid, None, Duration::ZERO)
            .await
            .unwrap()
            .agent_status,
        "blocked"
    );
}

#[tokio::test]
async fn a_runner_cannot_touch_another_machines_sessions() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let mut mac = connect(&r.svc, "mac", vec![]).await;
    let sid = running(&r, &mut vps).await;
    mac.event(Event::AgentStatus {
        session_id: sid.clone(),
        agent_status: "done".into(),
        revision: 0,
    })
    .await;
    mac.event(Event::SessionExited {
        session_id: sid.clone(),
    })
    .await;
    approval_requested(&mac, &sid, "a1", json!({"command": "ls"})).await;
    let s = r.svc.get(&sid, None, Duration::ZERO).await.unwrap();
    assert_eq!(
        (s.lifecycle, s.agent_status.as_str()),
        (Lifecycle::Running, "unknown")
    );
    assert!(s.pending_approvals.is_empty());
    let deny = mac.req().await;
    assert!(matches!(deny.op, Op::Decide { allow: false, .. }));
}

// Approvals.

async fn with_approval(r: &Rig) -> (FakeRunner, String) {
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let sid = running(r, &mut vps).await;
    approval_requested(&vps, &sid, "a1", json!({"command": "touch x"})).await;
    (vps, sid)
}

async fn decide(r: &Rig, sid: &str, allow: bool) -> JoinHandle<Result<DecideResult, HubError>> {
    let (svc, bot, sid) = (r.svc.clone(), r.bot.clone(), sid.to_owned());
    tokio::spawn(async move { svc.decide(&bot, &sid, "a1", allow, None).await })
}

#[tokio::test]
async fn approve_then_replay_returns_the_recorded_outcome_without_resending() {
    let r = rig().await;
    let (mut vps, sid) = with_approval(&r).await;
    let s = r.svc.get(&sid, None, Duration::ZERO).await.unwrap();
    assert_eq!(s.pending_approvals.len(), 1);
    assert_eq!(
        s.pending_approvals[0].tool_input,
        json!({"command": "touch x"})
    );
    assert_eq!(s.pending_approvals[0].deadline, T0 + 280_000 - 5_000);

    let task = decide(&r, &sid, true).await;
    let req = vps.req().await;
    assert_eq!(
        req.op,
        Op::Decide {
            session_id: sid.clone(),
            approval_id: "a1".into(),
            allow: true,
            choices: vec![],
        }
    );
    vps.ok(req.id, json!({"applied": true})).await;
    let first = task.await.unwrap().unwrap();
    assert_eq!(
        (first.outcome, first.delivery, first.replayed),
        (Decision::Allow, Some(Delivery::Delivered), false)
    );

    let replay = r.svc.decide(&r.bot, &sid, "a1", false, None).await.unwrap();
    assert_eq!((replay.outcome, replay.replayed), (Decision::Allow, true));
    vps.no_req().await;
}

#[tokio::test]
async fn transcript_waits_are_capped_and_approvals_decide_while_eight_are_held() {
    let r = rig().await;
    let (mut vps, sid) = with_approval(&r).await;
    let mut waits = Vec::new();
    for _ in 0..8 {
        let svc = r.svc.clone();
        waits.push(tokio::spawn(async move {
            svc.agent_transcript("vps", "mono1/claude", Some(10), None, Some(60_000))
                .await
        }));
    }
    let mut held = Vec::new();
    for _ in 0..8 {
        let req = vps.req().await;
        assert_eq!(
            req.op,
            Op::Transcript {
                agent: "mono1/claude".into(),
                after: Some(10),
                before: None,
                wait_ms: Some(20_000),
            },
            "capped at 20 s"
        );
        held.push(req.id);
    }

    let task = decide(&r, &sid, true).await;
    let req = vps.req().await;
    assert!(
        matches!(req.op, Op::Decide { allow: true, .. }),
        "{:?}",
        req.op
    );
    vps.ok(req.id, json!({"applied": true})).await;
    assert_eq!(task.await.unwrap().unwrap().outcome, Decision::Allow);

    for id in held {
        vps.ok(id, json!({"items": [], "start": 10, "end": 10}))
            .await;
    }
    for w in waits {
        assert!(w.await.unwrap().unwrap().items.is_empty());
    }
}

#[tokio::test]
async fn a_burst_of_approvals_is_announced_one_at_a_time() {
    let r = rig().await;
    let mut events = r.svc.subscribe();
    let (mut vps, sid) = with_approval(&r).await;
    approval_requested(&vps, &sid, "a2", json!({"command": "ls"})).await;
    approval_requested(&vps, &sid, "a3", json!({"command": "pwd"})).await;
    let mut announced = || {
        let mut ids = vec![];
        while let Ok(e) = events.try_recv() {
            if let HubEvent::ApprovalRequested { approval, .. } = e {
                ids.push(approval.id);
            }
        }
        ids
    };
    assert_eq!(announced(), ["a1"], "the rest wait while a1 is open");

    let task = decide(&r, &sid, true).await;
    let req = vps.req().await;
    vps.ok(req.id, json!({"applied": true})).await;
    task.await.unwrap().unwrap();
    assert_eq!(announced(), ["a2"], "answering a1 announces the next");
    let s = r.svc.get(&sid, None, Duration::ZERO).await.unwrap();
    assert_eq!(
        s.pending_approvals.len(),
        2,
        "every request is still listed in the app"
    );
}

#[tokio::test]
async fn deny_is_delivered_and_recorded() {
    let r = rig().await;
    let (mut vps, sid) = with_approval(&r).await;
    let task = decide(&r, &sid, false).await;
    let req = vps.req().await;
    assert!(matches!(req.op, Op::Decide { allow: false, .. }));
    vps.ok(req.id, json!({})).await;
    let out = task.await.unwrap().unwrap();
    assert_eq!(out.outcome, Decision::Deny);
}

#[tokio::test]
async fn unanswered_approval_is_denied_at_its_deadline_and_the_runner_told() {
    let r = rig().await;
    let (mut vps, sid) = with_approval(&r).await;
    r.clock.advance(Duration::from_millis(274_999));
    assert_eq!(r.svc.sweep().await.unwrap(), 0);
    r.clock.advance(Duration::from_millis(1));
    assert_eq!(r.svc.sweep().await.unwrap(), 1);
    let a = r.svc.store().get_approval("a1").await.unwrap().unwrap();
    assert_eq!(
        (a.outcome, a.reason.as_deref()),
        (Some(Decision::Deny), Some("expired"))
    );
    let req = vps.req().await;
    assert!(matches!(req.op, Op::Decide { allow: false, .. }));
    // A late approve gets the recorded deny.
    let late = r.svc.decide(&r.bot, &sid, "a1", true, None).await.unwrap();
    assert_eq!((late.outcome, late.replayed), (Decision::Deny, true));
}

#[tokio::test]
async fn a_sweep_with_nothing_due_takes_no_write_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let r = rig_with(Store::open(&path).await.unwrap()).await;
    let (_vps, _) = with_approval(&r).await;
    // Another writer holds the lock; a sweep that tried to write would wait out the busy timeout.
    let other = tokio_rusqlite::rusqlite::Connection::open(&path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let start = std::time::Instant::now();
    assert_eq!(r.svc.sweep().await.unwrap(), 0);
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );
    other.execute_batch("ROLLBACK").unwrap();
    drop(other);
    r.clock.advance(Duration::from_millis(275_000));
    assert_eq!(
        r.svc.sweep().await.unwrap(),
        1,
        "a due approval is still denied"
    );
}

#[tokio::test]
async fn deciding_an_expired_approval_before_the_sweep_denies_it() {
    let r = rig().await;
    let (mut vps, sid) = with_approval(&r).await;
    r.clock.advance(Duration::from_secs(276));
    let task = decide(&r, &sid, true).await;
    let req = vps.req().await;
    assert!(
        matches!(req.op, Op::Decide { allow: false, .. }),
        "an expired allow is sent as a deny"
    );
    vps.ok(req.id, json!({})).await;
    let out = task.await.unwrap().unwrap();
    assert_eq!(
        (out.outcome, out.reason.as_deref()),
        (Decision::Deny, Some("expired"))
    );
}

#[tokio::test]
async fn runner_loss_denies_pending_approvals_and_redelivers_on_reconnect() {
    let r = rig().await;
    let (vps, sid) = with_approval(&r).await;
    vps.drop_conn().await;
    let a = r.svc.store().get_approval("a1").await.unwrap().unwrap();
    assert_eq!(
        (a.outcome, a.reason.as_deref()),
        (Some(Decision::Deny), Some("runner_lost"))
    );
    let late = r.svc.decide(&r.bot, &sid, "a1", true, None).await.unwrap();
    assert_eq!((late.outcome, late.replayed), (Decision::Deny, true));

    let mut vps = connect(&r.svc, "vps", vec![owned(&sid, "blocked")]).await;
    let req = vps.req().await;
    assert_eq!(
        req.op,
        Op::Decide {
            session_id: sid.clone(),
            approval_id: "a1".into(),
            allow: false,
            choices: vec![],
        }
    );
    vps.ok(req.id, json!({})).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let a = r.svc.store().get_approval("a1").await.unwrap().unwrap();
    assert_eq!(a.delivery, Some(Delivery::Delivered));
}

#[tokio::test]
async fn hub_restart_denies_pending_approvals_and_marks_starts_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let r = rig_with(Store::open(&path).await.unwrap()).await;
    let (mut vps, sid) = with_approval(&r).await;
    let _task = spawn_start(&r, start_req("vps", "second", Some("rq-2")));
    let Op::StartSession {
        session_id: second, ..
    } = vps.req().await.op
    else {
        panic!()
    };
    drop(r);

    let r = rig_with(Store::open(&path).await.unwrap()).await;
    r.svc.recover().await.unwrap();
    let a = r.svc.store().get_approval("a1").await.unwrap().unwrap();
    assert_eq!(
        (a.outcome, a.reason.as_deref()),
        (Some(Decision::Deny), Some("hub_restart"))
    );
    let op = r.svc.store().get_operation("rq-2").await.unwrap().unwrap();
    assert_eq!(op.state, OpState::OutcomeUnknown);
    // The runner reconnects to the new hub, still holding the approval and the finished start.
    let mut vps = connect(
        &r.svc,
        "vps",
        vec![owned(&sid, "blocked"), owned(&second, "working")],
    )
    .await;
    let req = vps.req().await;
    assert!(matches!(req.op, Op::Decide { allow: false, .. }));
    let replay = r
        .svc
        .start(&r.bot, start_req("vps", "second", Some("rq-2")))
        .await
        .unwrap();
    assert_eq!(replay.session_id, second);
    let audit = r.svc.audit_log(Some(&sid), 50).await.unwrap();
    assert!(
        audit
            .iter()
            .any(|e| e.kind == "approval_denied" && e.detail["reason"] == "hub_restart")
    );
}

#[tokio::test]
async fn an_allow_recorded_before_a_hub_crash_is_reported_as_unknown_delivery() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let r = rig_with(Store::open(&path).await.unwrap()).await;
    let (mut vps, sid) = with_approval(&r).await;
    let _task = decide(&r, &sid, true).await;
    vps.req().await;
    drop(r);

    let r = rig_with(Store::open(&path).await.unwrap()).await;
    r.svc.recover().await.unwrap();
    let a = r.svc.store().get_approval("a1").await.unwrap().unwrap();
    assert_eq!(
        (a.outcome, a.delivery),
        (Some(Decision::Allow), Some(Delivery::Unknown))
    );
}

#[tokio::test]
async fn an_allow_the_runner_had_already_closed_is_recorded_as_deny() {
    let r = rig().await;
    let (mut vps, sid) = with_approval(&r).await;
    let task = decide(&r, &sid, true).await;
    let req = vps.req().await;
    vps.reply(
        req.id,
        Outcome::Err(ProtoError::new(
            ErrorCode::NotFound,
            "approval a1 is not pending",
        )),
    )
    .await;
    let out = task.await.unwrap().unwrap();
    assert_eq!(
        (out.outcome, out.reason.as_deref(), out.delivery),
        (
            Decision::Deny,
            Some("not_delivered"),
            Some(Delivery::NotDelivered)
        )
    );
    let replay = r.svc.decide(&r.bot, &sid, "a1", true, None).await.unwrap();
    assert_eq!(replay.outcome, Decision::Deny);
}

#[tokio::test]
async fn an_allow_lost_with_the_connection_is_reported_as_unknown_delivery() {
    let r = rig().await;
    let (mut vps, sid) = with_approval(&r).await;
    let task = decide(&r, &sid, true).await;
    vps.req().await;
    vps.drop_conn().await;
    let out = task.await.unwrap().unwrap();
    assert_eq!(
        (out.outcome, out.delivery),
        (Decision::Allow, Some(Delivery::Unknown))
    );
}

#[tokio::test]
async fn approvals_the_runner_closes_are_denied() {
    let r = rig().await;
    let (vps, sid) = with_approval(&r).await;
    vps.event(Event::ApprovalClosed {
        session_id: sid.clone(),
        approval_id: "a1".into(),
        reason: "hook_helper_gone".into(),
    })
    .await;
    let out = r.svc.decide(&r.bot, &sid, "a1", true, None).await.unwrap();
    assert_eq!(
        (out.outcome, out.reason.as_deref(), out.replayed),
        (Decision::Deny, Some("hook_helper_gone"), true)
    );
}

#[tokio::test]
async fn decide_rejects_unknown_and_mismatched_approval_ids() {
    let r = rig().await;
    let (mut vps, sid) = with_approval(&r).await;
    let other = running(&r, &mut vps).await;
    let err = r
        .svc
        .decide(&r.bot, &sid, "zzz", true, None)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "unknown_approval");
    let err = r
        .svc
        .decide(&r.bot, &other, "a1", true, None)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "unknown_approval");
    let err = r
        .svc
        .decide(&r.bot, "nope", "a1", true, None)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "unknown_session");
}

#[tokio::test]
async fn decide_request_id_replays_and_rejects_reuse() {
    let r = rig().await;
    let (mut vps, sid) = with_approval(&r).await;
    let (svc, bot, s2) = (r.svc.clone(), r.bot.clone(), sid.clone());
    let task = tokio::spawn(async move { svc.decide(&bot, &s2, "a1", false, Some("rq-d")).await });
    let req = vps.req().await;
    vps.ok(req.id, json!({})).await;
    task.await.unwrap().unwrap();
    let replay = r
        .svc
        .decide(&r.bot, &sid, "a1", false, Some("rq-d"))
        .await
        .unwrap();
    assert!(replay.replayed);
    let err = r
        .svc
        .decide(&r.bot, &sid, "a1", true, Some("rq-d"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "request_id_reused");
}

#[tokio::test]
async fn stop_and_exit_deny_pending_approvals() {
    let r = rig().await;
    let (mut vps, sid) = with_approval(&r).await;
    let (svc, bot, s2) = (r.svc.clone(), r.bot.clone(), sid.clone());
    let stop = tokio::spawn(async move { svc.stop(&bot, &s2, true).await });
    let req = vps.req().await;
    assert_eq!(
        req.op,
        Op::Stop {
            session_id: sid.clone(),
            remove_worktree_if_clean: true
        }
    );
    let a = r.svc.store().get_approval("a1").await.unwrap().unwrap();
    assert_eq!(
        (a.outcome, a.reason.as_deref()),
        (Some(Decision::Deny), Some("stopped"))
    );
    vps.ok(
        req.id,
        json!({"worktree_removed": false, "kept_because": "dirty"}),
    )
    .await;
    let out = stop.await.unwrap().unwrap();
    assert_eq!(out.kept_because.as_deref(), Some("dirty"));
    assert!(
        r.svc
            .stop(&r.bot, &sid, false)
            .await
            .unwrap()
            .already_stopped
    );

    let other = running(&r, &mut vps).await;
    approval_requested(&vps, &other, "a2", json!({})).await;
    vps.event(Event::SessionExited {
        session_id: other.clone(),
    })
    .await;
    let a = r.svc.store().get_approval("a2").await.unwrap().unwrap();
    assert_eq!(a.reason.as_deref(), Some("session_exited"));
    assert_eq!(
        r.svc
            .get(&other, None, Duration::ZERO)
            .await
            .unwrap()
            .lifecycle,
        Lifecycle::Exited
    );
}

#[tokio::test]
async fn delete_denies_approvals_and_leaves_the_list_but_not_the_record() {
    let r = rig().await;
    let (mut vps, sid) = with_approval(&r).await;
    let record = r.svc.store().get_session(&sid).await.unwrap().unwrap();
    let (svc, bot, s2) = (r.svc.clone(), r.bot.clone(), sid.clone());
    let delete = tokio::spawn(async move { svc.delete(&bot, &s2).await });
    let req = vps.req().await;
    let Op::Delete {
        session_id,
        herdr_session,
        repo_path,
        worktree_path,
        branch,
    } = req.op.clone()
    else {
        panic!("expected a delete, got {:?}", req.op);
    };
    assert_eq!(session_id, sid);
    assert_eq!(
        (herdr_session, worktree_path, branch),
        (record.herdr_session, None, None),
        "it worked in the project's folder, which isn't the runner's to remove"
    );
    assert_eq!(record.worktree_path.as_deref(), Some("/wt/x"));
    assert!(
        repo_path.is_some(),
        "the runner needs the repo to check the worktree"
    );
    let a = r.svc.store().get_approval("a1").await.unwrap().unwrap();
    assert_eq!(
        (a.outcome, a.reason.as_deref()),
        (Some(Decision::Deny), Some("deleted"))
    );
    vps.ok(
        req.id,
        json!({"worktree_removed": false, "kept_because": "unmerged", "herdr_session_deleted": true}),
    )
    .await;
    let out = delete.await.unwrap().unwrap();
    assert_eq!(out.kept_because.as_deref(), Some("unmerged"));
    assert_eq!(out.branch, record.branch);

    let s = r.svc.get(&sid, None, Duration::ZERO).await.unwrap();
    assert_eq!(s.lifecycle, Lifecycle::Deleted);
    assert!(
        r.svc.list().await.unwrap().iter().all(|s| s.id != sid),
        "not listed"
    );
    // Again: answered from the record, with no runner call.
    assert!(r.svc.delete(&r.bot, &sid).await.unwrap().already_deleted);
}

#[tokio::test]
async fn a_stopped_session_can_be_deleted() {
    let r = rig().await;
    let (mut vps, sid) = with_approval(&r).await;
    let (svc, bot, s2) = (r.svc.clone(), r.bot.clone(), sid.clone());
    let stop = tokio::spawn(async move { svc.stop(&bot, &s2, false).await });
    let req = vps.req().await;
    vps.ok(req.id, json!({"worktree_removed": false})).await;
    stop.await.unwrap().unwrap();

    let (svc, bot, s2) = (r.svc.clone(), r.bot.clone(), sid.clone());
    let delete = tokio::spawn(async move { svc.delete(&bot, &s2).await });
    let req = vps.req().await;
    assert!(matches!(req.op, Op::Delete { .. }));
    assert_eq!(
        r.svc
            .get(&sid, None, Duration::ZERO)
            .await
            .unwrap()
            .lifecycle,
        Lifecycle::Stopped,
        "a stopped session isn't marked stopping again"
    );
    vps.ok(
        req.id,
        json!({"worktree_removed": true, "herdr_session_deleted": true}),
    )
    .await;
    assert!(delete.await.unwrap().unwrap().worktree_removed);
    assert_eq!(
        r.svc
            .get(&sid, None, Duration::ZERO)
            .await
            .unwrap()
            .lifecycle,
        Lifecycle::Deleted
    );
}

// Prompts and reads.

#[tokio::test]
async fn prompt_requires_a_running_session_and_replays_by_request_id() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let sid = running(&r, &mut vps).await;
    let (svc, bot, s2) = (r.svc.clone(), r.bot.clone(), sid.clone());
    let task = tokio::spawn(async move { svc.prompt(&bot, &s2, "next step", Some("rq-p")).await });
    let req = vps.req().await;
    assert_eq!(
        req.op,
        Op::Prompt {
            session_id: sid.clone(),
            text: "next step".into(),
            images: vec![],
        }
    );
    vps.ok(req.id, json!({"agent_status": "working"})).await;
    task.await.unwrap().unwrap();
    let replay = r
        .svc
        .prompt(&r.bot, &sid, "next step", Some("rq-p"))
        .await
        .unwrap();
    assert_eq!(replay.agent_status.as_deref(), Some("working"));
    vps.no_req().await;

    let (svc, bot, s2) = (r.svc.clone(), r.bot.clone(), sid.clone());
    let task = tokio::spawn(async move { svc.prompt(&bot, &s2, "again", Some("rq-q")).await });
    vps.req().await;
    vps.drop_conn().await;
    assert_eq!(task.await.unwrap().unwrap_err().code(), "outcome_unknown");
    assert_eq!(
        r.svc
            .prompt(&r.bot, &sid, "again", Some("rq-q"))
            .await
            .unwrap_err()
            .code(),
        "outcome_unknown",
        "a prompt that may have been delivered is never resent"
    );
    assert_eq!(
        r.svc
            .prompt(&r.bot, &sid, "x", None)
            .await
            .unwrap_err()
            .code(),
        "machine_offline"
    );
}

#[tokio::test]
async fn get_waits_for_a_newer_revision() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let sid = running(&r, &mut vps).await;
    let rev = r
        .svc
        .get(&sid, None, Duration::ZERO)
        .await
        .unwrap()
        .revision;
    let unchanged = r
        .svc
        .get(&sid, Some(rev), Duration::from_millis(50))
        .await
        .unwrap();
    assert_eq!(unchanged.revision, rev);
    let (svc, s2) = (r.svc.clone(), sid.clone());
    let waiter = tokio::spawn(async move { svc.get(&s2, Some(rev), Duration::from_secs(5)).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    vps.event(Event::AgentStatus {
        session_id: sid.clone(),
        agent_status: "blocked".into(),
        revision: 0,
    })
    .await;
    let got = waiter.await.unwrap().unwrap();
    assert!(got.revision > rev);
    assert_eq!(got.agent_status, "blocked");
}

// Audit.

#[tokio::test]
async fn audit_records_prompts_decisions_and_runner_events_with_secrets_redacted() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let first = started(
        &r,
        &mut vps,
        start_req("vps", "deploy with API_KEY=abc123", None),
    )
    .await;
    let sid = first.session_id;
    approval_requested(
        &vps,
        &sid,
        "a1",
        json!({"command": "curl -H 'Authorization: Bearer abcdefghijkl' x", "password": "pw"}),
    )
    .await;
    let task = decide(&r, &sid, false).await;
    let req = vps.req().await;
    vps.ok(req.id, json!({})).await;
    task.await.unwrap().unwrap();
    vps.event(Event::HookFailed {
        session_id: sid.clone(),
        reason: "unrecognised".into(),
        screen_excerpt: Some("export TOKEN=xyz".into()),
    })
    .await;

    let log = r.svc.audit_log(Some(&sid), 50).await.unwrap();
    let text = serde_json::to_string(&log.iter().map(|e| &e.detail).collect::<Vec<_>>()).unwrap();
    for secret in ["abc123", "abcdefghijkl", "\"pw\"", "xyz"] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
    let kinds: Vec<&str> = log.iter().map(|e| e.kind.as_str()).collect();
    for kind in [
        "session_start",
        "approval_requested",
        "decision",
        "hook_failed",
    ] {
        assert!(kinds.contains(&kind), "{kind} missing from {kinds:?}");
    }
    let start = log.iter().find(|e| e.kind == "session_start").unwrap();
    assert_eq!(start.actor, "mcp:test");
    assert_eq!(start.detail["prompt"], "deploy with API_KEY=[redacted]");
    let requested = log.iter().find(|e| e.kind == "approval_requested").unwrap();
    assert_eq!(requested.actor, "runner:vps");
    // Only the masked input is stored, and that is what a bot decides on.
    let stored = r.svc.store().get_approval("a1").await.unwrap().unwrap();
    assert_eq!(stored.tool_input["password"], "[redacted]");
    assert!(
        r.svc
            .get(&sid, None, Duration::ZERO)
            .await
            .unwrap()
            .hook_failed
    );
}

// Notifications.

#[tokio::test]
async fn notify_state_is_shared_and_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let r = rig_with(Store::open(&path).await.unwrap()).await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let mut quiet = start_req("vps", "quiet", None);
    quiet.notify = false;
    let quiet = started(&r, &mut vps, quiet).await;
    assert!(quiet.muted);
    let loud = started(&r, &mut vps, start_req("vps", "loud", None)).await;
    let view = r
        .svc
        .get(&loud.session_id, None, Duration::ZERO)
        .await
        .unwrap();
    assert!(view.notifies);

    let n = r.svc.notify(&r.bot, &loud.session_id, true).await.unwrap();
    assert!(n.muted && !n.notifies);
    let n = r.svc.notify(&r.bot, &loud.session_id, false).await.unwrap();
    assert!(!n.muted && n.notifies);

    let wa = Caller::new("whatsapp");
    let loud_agent = loud.agent_name.clone().unwrap();
    let state = r.svc.set_agent_muted(&wa, &loud_agent, true).await.unwrap();
    assert!(state.muted.contains(&loud_agent));
    assert!(
        r.svc
            .get(&loud.session_id, None, Duration::ZERO)
            .await
            .unwrap()
            .muted,
        "a WhatsApp mute shows up for bots"
    );
    r.svc
        .set_agent_muted(&wa, &loud_agent, false)
        .await
        .unwrap();
    r.svc
        .set_agent_watched(&wa, "switchboard-impl", true)
        .await
        .unwrap();
    r.svc.set_agent_muted(&wa, "reviewer", true).await.unwrap();
    let state = r.svc.set_mute_all(&wa, true).await.unwrap();
    assert!(state.mute_all);
    assert!(
        !state.notifies(&loud_agent),
        "mute all covers every session"
    );
    let n = r.svc.notify(&r.bot, &loud.session_id, false).await.unwrap();
    assert!(!n.muted && n.mute_all && !n.notifies);
    drop(r);

    let r = rig_with(Store::open(&path).await.unwrap()).await;
    let state = r.svc.notify_state().await.unwrap();
    assert!(state.mute_all);
    assert!(state.watched.contains("switchboard-impl"));
    assert!(state.muted.contains(quiet.agent_name.as_ref().unwrap()));
    assert!(state.muted.contains("reviewer"));
    assert!(!state.muted.contains(&loud_agent));
}

#[tokio::test]
async fn the_bridge_watch_file_is_imported_once() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let s = started(&r, &mut vps, start_req("vps", "x", None)).await;
    let name = s.agent_name.clone().unwrap();
    let mut file = WatchState::default();
    file.watched.insert("switchboard-impl".into());
    file.muted.insert(name.clone());
    file.muted.insert("other".into());
    let wa = Caller::new("whatsapp");
    assert!(r.svc.import_watch_state(&wa, &file).await.unwrap());
    assert!(
        r.svc
            .get(&s.session_id, None, Duration::ZERO)
            .await
            .unwrap()
            .muted
    );
    let state = r.svc.notify_state().await.unwrap();
    assert!(state.watched.contains("switchboard-impl") && state.muted.contains("other"));
    file.mute_all = true;
    assert!(!r.svc.import_watch_state(&wa, &file).await.unwrap());
    assert!(!r.svc.notify_state().await.unwrap().mute_all);
}

#[tokio::test]
async fn machines_and_projects_are_listed() {
    let r = rig().await;
    let _vps = connect(&r.svc, "vps", vec![]).await;
    let machines = r.svc.machines();
    let vps = machines.iter().find(|m| m.id == "vps").unwrap();
    assert!(vps.connected && vps.readiness == Readiness::Ready);
    assert_eq!(
        vps.runner.as_ref().unwrap().herdr_version.as_deref(),
        Some("0.9.1")
    );
    assert!(!machines.iter().find(|m| m.id == "mac").unwrap().connected);
    let projects = r.svc.projects();
    let sb = projects.iter().find(|p| p.id == "switchboard").unwrap();
    assert_eq!(sb.machines, ["mac", "vps"]);
}

// Masking: nothing that leaves the hub, or is stored by it, carries a secret.

const TOKEN: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";

fn bytes_contain(path: &std::path::Path, needle: &str) -> bool {
    std::fs::read(path)
        .map(|b| b.windows(needle.len()).any(|w| w == needle.as_bytes()))
        .unwrap_or(false)
}

#[tokio::test]
async fn a_token_in_a_command_or_terminal_output_never_reaches_callers_or_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let r = rig_with(Store::open(&path).await.unwrap()).await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let sid = running(&r, &mut vps).await;

    approval_requested(
        &vps,
        &sid,
        "a1",
        json!({"command": format!("curl -H 'Authorization: Bearer {TOKEN}' https://api"),
               "env": {"GITHUB_TOKEN": TOKEN}}),
    )
    .await;
    vps.event(Event::HookFailed {
        session_id: sid.clone(),
        reason: "unrecognised".into(),
        screen_excerpt: Some(format!("$ export GITHUB_TOKEN={TOKEN}")),
    })
    .await;
    let view =
        serde_json::to_string(&r.svc.get(&sid, None, Duration::ZERO).await.unwrap()).unwrap();
    assert!(!view.contains(TOKEN), "{view}");
    assert!(view.contains("Bearer [redacted]"), "{view}");

    let (svc, s2) = (r.svc.clone(), sid.clone());
    let read = tokio::spawn(async move { svc.read_history(&s2, 20).await });
    let req = vps.req().await;
    vps.ok(
        req.id,
        json!({"text": format!("$ echo {TOKEN}\n{TOKEN}\n")}),
    )
    .await;
    let tail = read.await.unwrap().unwrap();
    assert!(!tail.text.contains(TOKEN), "{}", tail.text);

    let (svc, bot, s2) = (r.svc.clone(), r.bot.clone(), sid.clone());
    let prompt = tokio::spawn(async move { svc.prompt(&bot, &s2, "go on", None).await });
    let req = vps.req().await;
    let screen = format!("agent is blocked; screen: export API_KEY={TOKEN}");
    vps.reply(
        req.id,
        Outcome::Err(ProtoError::new(ErrorCode::AgentBlocked, screen)),
    )
    .await;
    let err = prompt.await.unwrap().unwrap_err().to_string();
    assert!(!err.contains(TOKEN), "{err}");

    let (svc, bot, s2) = (r.svc.clone(), r.bot.clone(), sid.clone());
    let decide = tokio::spawn(async move { svc.decide(&bot, &s2, "a1", false, None).await });
    let req = vps.req().await;
    vps.ok(req.id, json!({})).await;
    let out = serde_json::to_string(&decide.await.unwrap().unwrap()).unwrap();
    assert!(!out.contains(TOKEN));
    let audit = serde_json::to_string(
        &r.svc
            .audit_log(None, 500)
            .await
            .unwrap()
            .iter()
            .map(|e| &e.detail)
            .collect::<Vec<_>>(),
    )
    .unwrap();
    assert!(!audit.contains(TOKEN), "{audit}");

    drop(r);
    for file in ["hub.db", "hub.db-wal"] {
        assert!(
            !bytes_contain(&dir.path().join(file), TOKEN),
            "token stored in {file}"
        );
    }
}

// App groundwork: approval rights, the list long-poll, the screen read, the outbox.

#[tokio::test]
async fn each_front_door_needs_its_right_to_approve_but_any_may_deny() {
    let cfg = config_with("[approve]\nwhatsapp = false\nxai = false\nchatgpt = false\n");
    let r = rig_cfg(cfg, Store::open_in_memory().await.unwrap());
    let (mut vps, sid) = with_approval(&r).await;
    for caller in [
        Caller::whatsapp(),
        Caller::xai(),
        Caller::chatgpt("client-1"),
        Caller::app("d1"),
    ] {
        let err = r
            .svc
            .decide(&caller, &sid, "a1", true, None)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "approve_not_allowed", "{caller:?}");
    }
    let err = r
        .svc
        .decide_number(&Caller::whatsapp(), 1, true)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "approve_not_allowed");
    vps.no_req().await;
    let s = r.svc.get(&sid, None, Duration::ZERO).await.unwrap();
    assert_eq!(s.pending_approvals.len(), 1, "a refusal records nothing");

    let (svc, sid2) = (r.svc.clone(), sid.clone());
    let task =
        tokio::spawn(async move { svc.decide(&Caller::xai(), &sid2, "a1", false, None).await });
    let req = vps.req().await;
    assert!(matches!(req.op, Op::Decide { allow: false, .. }));
    vps.ok(req.id, json!({})).await;
    assert_eq!(task.await.unwrap().unwrap().outcome, Decision::Deny);
    let audit = r.svc.audit_log(Some(&sid), 50).await.unwrap();
    assert!(
        audit
            .iter()
            .any(|e| e.kind == "decision" && e.actor == "mcp:xai")
    );
}

#[tokio::test]
async fn bots_and_whatsapp_keep_the_right_by_default_and_unsigned_app_approvals_are_refused() {
    let r = rig().await;
    let (mut vps, sid) = with_approval(&r).await;
    let err = r
        .svc
        .decide(&Caller::app("d1"), &sid, "a1", true, None)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "approve_not_allowed");
    let (svc, sid2) = (r.svc.clone(), sid.clone());
    let task =
        tokio::spawn(async move { svc.decide(&Caller::xai(), &sid2, "a1", true, None).await });
    let req = vps.req().await;
    assert!(matches!(req.op, Op::Decide { allow: true, .. }));
    vps.ok(req.id, json!({})).await;
    assert_eq!(task.await.unwrap().unwrap().outcome, Decision::Allow);
    for caller in [Caller::whatsapp(), Caller::chatgpt("c")] {
        assert!(r.svc.may_approve(&caller), "{caller:?}");
    }
}

#[tokio::test]
async fn the_session_list_long_polls_on_one_revision_and_misses_no_change() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let sid = running(&r, &mut vps).await;
    let first = r.svc.list_wait(None, Duration::ZERO).await.unwrap();
    assert_eq!(first.sessions.len(), 1);
    let same = r
        .svc
        .list_wait(Some(first.revision), Duration::from_millis(50))
        .await
        .unwrap();
    assert_eq!(same.revision, first.revision, "nothing changed");

    // A poller that only ever asks for "newer than what I have" ends on the last status.
    let svc = r.svc.clone();
    let poller = tokio::spawn(async move {
        let mut rev = first.revision;
        let mut seen = String::new();
        while seen != "status-49" {
            let l = svc
                .list_wait(Some(rev), Duration::from_secs(5))
                .await
                .unwrap();
            assert!(l.revision >= rev);
            rev = l.revision;
            seen = l.sessions[0].agent_status.clone();
        }
        rev
    });
    for i in 0..50 {
        vps.event(Event::AgentStatus {
            session_id: sid.clone(),
            agent_status: format!("status-{i}"),
            revision: 0,
        })
        .await;
    }
    let rev = tokio::time::timeout(Duration::from_secs(10), poller)
        .await
        .expect("the poller sees the last change")
        .unwrap();
    // The list is read just after its revision, so it may already hold a newer change: seen twice, never missed.
    assert!(rev <= r.store_revision().await);

    // A list-wide change with no session row, mute-all, also moves the list on.
    let before = r.store_revision().await;
    r.svc.set_mute_all(&r.bot, true).await.unwrap();
    let l = r
        .svc
        .list_wait(Some(before), Duration::from_secs(1))
        .await
        .unwrap();
    assert!(l.revision > before);
    assert!(!l.sessions[0].notifies);
}

impl Rig {
    async fn store_revision(&self) -> i64 {
        self.svc.store().revision().await.unwrap()
    }
}

#[tokio::test]
async fn the_list_revision_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let r = rig_with(Store::open(&path).await.unwrap()).await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    running(&r, &mut vps).await;
    let before = r
        .svc
        .list_wait(None, Duration::ZERO)
        .await
        .unwrap()
        .revision;
    drop(vps);
    drop(r);
    let r = rig_with(Store::open(&path).await.unwrap()).await;
    let after = r
        .svc
        .list_wait(None, Duration::ZERO)
        .await
        .unwrap()
        .revision;
    assert!(
        after >= before,
        "a client's old revision is never ahead of the hub"
    );
}

#[tokio::test]
async fn the_screen_read_forwards_to_the_runners_visible_read_and_is_masked() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let sid = running(&r, &mut vps).await;
    let (svc, s2) = (r.svc.clone(), sid.clone());
    let task = tokio::spawn(async move { svc.read_screen(&s2, false).await });
    let req = vps.req().await;
    assert_eq!(
        req.op,
        Op::ReadAgent {
            agent: agent_name(&sid),
            lines: 0,
            visible: true,
            ansi: false,
        }
    );
    vps.ok(
        req.id,
        json!({"text": "Run curl -H 'Authorization: Bearer abcdefghijklmnop'?", "untrusted": true}),
    )
    .await;
    let screen = task.await.unwrap().unwrap();
    assert!(screen.untrusted);
    assert!(!screen.text.contains("abcdefghijklmnop"), "{}", screen.text);
    assert_eq!(
        r.svc.read_screen("nope", false).await.unwrap_err().code(),
        "unknown_session"
    );
}

#[tokio::test]
async fn an_ended_sessions_agent_is_not_read_but_its_changes_are() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let sid = running(&r, &mut vps).await;
    vps.event(Event::SessionExited {
        session_id: sid.clone(),
    })
    .await;
    assert_eq!(
        r.svc.read_screen(&sid, false).await.unwrap_err().code(),
        "session_not_running"
    );
    assert_eq!(
        r.svc.read_history(&sid, 50).await.unwrap_err().code(),
        "session_not_running"
    );
    assert_eq!(
        r.svc
            .transcript(&sid, Some(3), None, Some(10_000))
            .await
            .unwrap_err()
            .code(),
        "session_not_running"
    );
    assert_eq!(
        r.svc.session_skills(&sid).await.unwrap_err().code(),
        "session_not_running"
    );
    vps.no_req().await;
    let (svc, s2) = (r.svc.clone(), sid.clone());
    let task = tokio::spawn(async move { svc.changes(&s2).await });
    let req = vps.req().await;
    assert!(matches!(req.op, Op::Changes { .. }));
    vps.ok(req.id, json!({"files": [], "truncated": false}))
        .await;
    assert!(task.await.unwrap().unwrap().files.is_empty());
}

#[tokio::test]
async fn a_screens_colours_come_through_only_when_masking_left_it_alone() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let sid = running(&r, &mut vps).await;
    let read = |text: &str, ansi: &str| {
        let (svc, s2) = (r.svc.clone(), sid.clone());
        let reply = json!({"text": text, "ansi": ansi, "untrusted": true});
        async move {
            let task = tokio::spawn(async move { svc.read_screen(&s2, true).await });
            (task, reply)
        }
    };

    let (task, reply) = read(
        "❯ push both\n  Pushed",
        "\x1b[48;2;55;55;55m❯ push both\x1b[0m   \n  \x1b[2mPushed\x1b[0m",
    )
    .await;
    let req = vps.req().await;
    assert!(
        matches!(req.op, Op::ReadAgent { ansi: true, .. }),
        "{:?}",
        req.op
    );
    vps.ok(req.id, reply).await;
    let screen = task.await.unwrap().unwrap();
    assert!(screen.ansi.unwrap().contains("48;2;55;55;55"));

    // The colour codes split the token, so only the plain text was masked: no colours.
    let (task, reply) = read(
        "found ghp_abcdefghijklmnopqrstuvwxyz0123456789 in the log",
        "found ghp_abcdefghij\x1b[1mklmnopqrstuvwxyz0123456789\x1b[0m in the log",
    )
    .await;
    let req = vps.req().await;
    vps.ok(req.id, reply).await;
    let screen = task.await.unwrap().unwrap();
    assert!(!screen.text.contains("klmnop"), "{}", screen.text);
    assert_eq!(screen.ansi, None);
}

#[test]
fn colours_must_be_colour_codes_only_and_match_the_text() {
    assert_eq!(
        screen_colours("a\nb", Some("\x1b[31ma\x1b[0m  \nb\n")).as_deref(),
        Some("\x1b[31ma\x1b[0m  \nb\n")
    );
    assert_eq!(
        screen_colours("a", Some("\x1b[2Ja")),
        None,
        "cursor control"
    );
    assert_eq!(
        screen_colours("a", Some("\x1b]0;title\x07a")),
        None,
        "a title"
    );
    assert_eq!(screen_colours("a", Some("b")), None);
    assert_eq!(screen_colours("a", None), None);
}

#[tokio::test]
async fn screen_reads_are_capped() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let sid = running(&r, &mut vps).await;
    let mut tasks = Vec::new();
    for _ in 0..MAX_SCREEN_READS {
        let (svc, s2) = (r.svc.clone(), sid.clone());
        tasks.push(tokio::spawn(
            async move { svc.read_screen(&s2, false).await },
        ));
    }
    let mut reqs = Vec::new();
    for _ in 0..MAX_SCREEN_READS {
        reqs.push(vps.req().await);
    }
    assert_eq!(
        r.svc.read_screen(&sid, false).await.unwrap_err().code(),
        "busy"
    );
    for req in reqs {
        vps.ok(req.id, json!({"text": "x"})).await;
    }
    for t in tasks {
        t.await.unwrap().unwrap();
    }
    let (svc, s2) = (r.svc.clone(), sid.clone());
    let again = tokio::spawn(async move { svc.read_screen(&s2, false).await });
    let req = vps.req().await;
    vps.ok(req.id, json!({"text": "y"})).await;
    assert_eq!(again.await.unwrap().unwrap().text, "y");
}

#[tokio::test]
async fn app_screen_reads_of_sessions_and_agents_share_the_cap_and_whatsapps_stay_outside() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let sid = running(&r, &mut vps).await;
    let mut tasks = Vec::new();
    for n in 0..=MAX_SCREEN_READS {
        let (svc, s2) = (r.svc.clone(), sid.clone());
        tasks.push(tokio::spawn(async move {
            if n % 2 == 0 {
                svc.read_screen(&s2, false).await
            } else {
                svc.read_agent_screen("vps", "reviewer", true).await
            }
        }));
    }
    let mut reqs = Vec::new();
    for _ in 0..MAX_SCREEN_READS {
        reqs.push(vps.req().await);
    }
    while !tasks.iter().any(|t| t.is_finished()) {
        tokio::task::yield_now().await;
    }

    // WhatsApp's blocked notice reads the screen while the apps hold every permit.
    let svc = r.svc.clone();
    let whatsapp = tokio::spawn(async move { svc.read_agent("vps", "reviewer").await });
    let req = vps.req().await;
    assert!(
        matches!(req.op, Op::ReadAgent { visible: true, .. }),
        "{:?}",
        req.op
    );
    vps.ok(req.id, json!({"text": "Allow edit?"})).await;
    assert_eq!(whatsapp.await.unwrap().unwrap().text, "Allow edit?");

    for req in reqs {
        vps.ok(req.id, json!({"text": "x"})).await;
    }
    let mut busy = 0;
    for t in tasks {
        match t.await.unwrap() {
            Ok(_) => {}
            Err(e) => {
                assert_eq!(e.code(), "busy");
                busy += 1;
            }
        }
    }
    assert_eq!(busy, 1);
}

#[tokio::test]
async fn the_start_records_the_runners_starting_commit() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let task = spawn_start(&r, start_req("vps", "with a commit", None));
    let req = vps.req().await;
    let Op::StartSession {
        session_id, branch, ..
    } = req.op
    else {
        panic!("expected a start");
    };
    let sha = "0123456789abcdef0123456789abcdef01234567";
    vps.ok(
        req.id,
        json!({"session_id": session_id, "branch": Some(branch).filter(|b| !b.is_empty()), "worktree_path": "/wt/x",
               "workspace_id": "w2", "pane_id": "w2:p1", "start_commit": sha}),
    )
    .await;
    task.await.unwrap().unwrap();
    let s = r.svc.get(&session_id, None, Duration::ZERO).await.unwrap();
    assert_eq!(s.start_commit.as_deref(), Some(sha));
    let older = running(&r, &mut vps).await;
    let s = r.svc.get(&older, None, Duration::ZERO).await.unwrap();
    assert_eq!(
        s.start_commit, None,
        "a runner that sends none leaves it empty"
    );
}

async fn outbox(r: &Rig) -> Vec<(crate::store::OutboxKind, String)> {
    r.svc
        .store()
        .outbox_after(0, 100)
        .await
        .unwrap()
        .into_iter()
        .map(|e| (e.kind, e.dedupe_key))
        .collect()
}

#[tokio::test]
async fn approvals_and_finished_turns_are_queued_once_unless_muted() {
    use crate::store::OutboxKind::{Approval, Finished};
    let r = rig().await;
    let (vps, sid) = with_approval(&r).await;
    approval_requested(&vps, &sid, "a1", json!({"command": "touch x"})).await;
    assert_eq!(outbox(&r).await, [(Approval, "approval:a1".to_owned())]);

    let status = |s: &str| Event::AgentStatus {
        session_id: sid.clone(),
        agent_status: s.into(),
        revision: 0,
    };
    vps.event(status("idle")).await;
    assert_eq!(
        outbox(&r).await.len(),
        1,
        "unknown to idle is not a finished turn"
    );
    vps.event(status("working")).await;
    vps.event(status("idle")).await;
    vps.event(status("done")).await;
    let queued = outbox(&r).await;
    assert_eq!(queued.len(), 2, "{queued:?}");
    assert_eq!(queued[1].0, Finished);

    r.svc.notify(&r.bot, &sid, true).await.unwrap();
    vps.event(status("working")).await;
    vps.event(status("idle")).await;
    approval_requested(&vps, &sid, "a2", json!({"command": "ls"})).await;
    assert_eq!(outbox(&r).await.len(), 2, "a muted session queues nothing");

    r.svc.notify(&r.bot, &sid, false).await.unwrap();
    r.svc.set_mute_all(&r.bot, true).await.unwrap();
    approval_requested(&vps, &sid, "a3", json!({"command": "ls"})).await;
    assert_eq!(outbox(&r).await.len(), 2, "mute-all queues nothing");
    r.svc.set_mute_all(&r.bot, false).await.unwrap();
    vps.event(Event::SessionExited {
        session_id: sid.clone(),
    })
    .await;
    assert_eq!(
        outbox(&r).await.last().unwrap().0,
        Finished,
        "an exit is a finish"
    );
}

// Signed app approvals.

mod signed {
    use super::*;
    use crate::auth::device::tests::{Phone, paired};
    use crate::auth::device::{CHALLENGE_TTL, Devices, MESSAGE_VERSION, approval_message};

    struct App {
        d: Devices,
        hub: String,
    }

    async fn app(r: &Rig) -> App {
        let d = Devices::new(r.svc.store().clone(), r.clock.clone());
        let hub = d.hub_id().await.unwrap();
        App { d, hub }
    }

    impl App {
        /// A challenge for `approval`, signed by `signer` as `device` deciding `decision`.
        async fn signed(
            &self,
            device: &str,
            signer: &Phone,
            approval: &str,
            decision: &str,
        ) -> (String, String) {
            let ch = self.d.approval_challenge(device, approval).await.unwrap();
            let msg = approval_message(
                &self.hub,
                device,
                approval,
                decision,
                &ch.nonce,
                ch.expires_at,
            );
            (ch.nonce, signer.approval.sign(&msg))
        }

        async fn proof(
            &self,
            device: &str,
            approval: &str,
            nonce: &str,
            sig: &str,
        ) -> Result<ApprovalProof, String> {
            let dev = self.d.device(device).await.unwrap().unwrap();
            self.d
                .verify_approval(&dev, approval, nonce, sig, MESSAGE_VERSION)
                .await
                .map_err(|e| e.code().to_owned())
        }
    }

    fn spawn_signed(
        r: &Rig,
        device: &str,
        sid: &str,
        proof: ApprovalProof,
    ) -> JoinHandle<Result<DecideResult, HubError>> {
        let (svc, caller, sid) = (r.svc.clone(), Caller::app(device), sid.to_owned());
        tokio::spawn(async move {
            svc.decide_signed(&caller, &sid, "a1", proof, &[], None)
                .await
        })
    }

    #[tokio::test]
    async fn a_signed_approve_reaches_the_runner_and_is_audited_as_the_device() {
        let r = rig().await;
        let a = app(&r).await;
        let phone = Phone::new();
        let dev = paired(&a.d, &phone).await;
        let (mut vps, sid) = with_approval(&r).await;
        let (nonce, sig) = a.signed(&dev, &phone, "a1", "allow").await;
        let proof = a.proof(&dev, "a1", &nonce, &sig).await.unwrap();
        let task = spawn_signed(&r, &dev, &sid, proof.clone());
        let req = vps.req().await;
        assert!(matches!(req.op, Op::Decide { allow: true, .. }));
        vps.ok(req.id, json!({})).await;
        assert_eq!(task.await.unwrap().unwrap().outcome, Decision::Allow);
        let audit = r.svc.audit_log(Some(&sid), 50).await.unwrap();
        assert!(
            audit
                .iter()
                .any(|e| e.kind == "decision" && e.actor == format!("app:{dev}"))
        );

        // The same nonce again: used.
        let again = r
            .svc
            .decide_signed(&Caller::app(&dev), &sid, "a1", proof, &[], None)
            .await;
        assert_eq!(again.unwrap_err().code(), "invalid_challenge");
        assert_eq!(
            a.proof(&dev, "a1", &nonce, &sig).await.unwrap_err(),
            "invalid_challenge"
        );
    }

    #[tokio::test]
    async fn wrong_device_wrong_decision_expired_and_old_versions_are_refused() {
        let r = rig().await;
        let a = app(&r).await;
        let (phone, other) = (Phone::new(), Phone::new());
        let dev = paired(&a.d, &phone).await;
        let other_dev = paired(&a.d, &other).await;
        let (_vps, _sid) = with_approval(&r).await;

        // Another device's key over this device's challenge.
        let (nonce, sig) = a.signed(&dev, &other, "a1", "allow").await;
        assert_eq!(
            a.proof(&dev, "a1", &nonce, &sig).await.unwrap_err(),
            "bad_signature"
        );
        // This device's challenge presented as another device.
        let (nonce, sig) = a.signed(&dev, &phone, "a1", "allow").await;
        assert_eq!(
            a.proof(&other_dev, "a1", &nonce, &sig).await.unwrap_err(),
            "invalid_challenge"
        );
        // A signature over "deny" used to approve.
        let (nonce, sig) = a.signed(&dev, &phone, "a1", "deny").await;
        assert_eq!(
            a.proof(&dev, "a1", &nonce, &sig).await.unwrap_err(),
            "bad_signature"
        );
        // A challenge for one approval used for another.
        let (nonce, sig) = a.signed(&dev, &phone, "a1", "allow").await;
        assert_eq!(
            a.proof(&dev, "a2", &nonce, &sig).await.unwrap_err(),
            "invalid_challenge"
        );
        // An old message version.
        let d = a.d.device(&dev).await.unwrap().unwrap();
        let old =
            a.d.verify_approval(&d, "a1", &nonce, &sig, 0)
                .await
                .unwrap_err();
        assert_eq!(old.code(), "unsupported_version");
        // An expired challenge.
        r.clock.advance(CHALLENGE_TTL);
        assert_eq!(
            a.proof(&dev, "a1", &nonce, &sig).await.unwrap_err(),
            "invalid_challenge"
        );
        let s = r.svc.get(&_sid, None, Duration::ZERO).await.unwrap();
        assert_eq!(s.pending_approvals.len(), 1, "nothing was decided");
    }

    #[tokio::test]
    async fn a_device_revoked_after_signing_records_nothing() {
        let r = rig().await;
        let a = app(&r).await;
        let phone = Phone::new();
        let dev = paired(&a.d, &phone).await;
        let (mut vps, sid) = with_approval(&r).await;
        let (nonce, sig) = a.signed(&dev, &phone, "a1", "allow").await;
        let proof = a.proof(&dev, "a1", &nonce, &sig).await.unwrap();
        assert!(a.d.revoke(&dev, "admin").await.unwrap());
        let err = r
            .svc
            .decide_signed(&Caller::app(&dev), &sid, "a1", proof, &[], Some("rq-1"))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "invalid_challenge");
        vps.no_req().await;
        let s = r.svc.get(&sid, None, Duration::ZERO).await.unwrap();
        assert_eq!(s.pending_approvals.len(), 1);
        assert!(
            r.svc.store().get_operation("rq-1").await.unwrap().is_none(),
            "no operation left behind"
        );
        let ch = r.svc.store().challenge(&nonce).await.unwrap().unwrap();
        assert_eq!(
            ch.used_at, None,
            "the nonce and the decision commit together or not at all"
        );
    }

    #[tokio::test]
    async fn one_proof_decides_once_even_when_sent_twice_at_the_same_time() {
        let r = rig().await;
        let a = app(&r).await;
        let phone = Phone::new();
        let dev = paired(&a.d, &phone).await;
        let (mut vps, sid) = with_approval(&r).await;
        let (nonce, sig) = a.signed(&dev, &phone, "a1", "allow").await;
        let proof = a.proof(&dev, "a1", &nonce, &sig).await.unwrap();
        let t1 = spawn_signed(&r, &dev, &sid, proof.clone());
        let t2 = spawn_signed(&r, &dev, &sid, proof);
        let req = vps.req().await;
        vps.ok(req.id, json!({})).await;
        let results = [t1.await.unwrap(), t2.await.unwrap()];
        let ok = results.iter().filter(|r| r.is_ok()).count();
        assert_eq!(ok, 1, "{results:?}");
        vps.no_req().await;
    }

    #[tokio::test]
    async fn two_devices_deciding_at_once_record_one_outcome() {
        let r = rig().await;
        let a = app(&r).await;
        let (p1, p2) = (Phone::new(), Phone::new());
        let (d1, d2) = (paired(&a.d, &p1).await, paired(&a.d, &p2).await);
        let (mut vps, sid) = with_approval(&r).await;
        let (nonce, sig) = a.signed(&d1, &p1, "a1", "allow").await;
        let proof = a.proof(&d1, "a1", &nonce, &sig).await.unwrap();
        let approve = spawn_signed(&r, &d1, &sid, proof);
        let (svc, sid2, c2) = (r.svc.clone(), sid.clone(), Caller::app(&d2));
        let deny = tokio::spawn(async move { svc.decide(&c2, &sid2, "a1", false, None).await });
        let req = vps.req().await;
        let sent_allow = matches!(req.op, Op::Decide { allow: true, .. });
        vps.ok(req.id, json!({})).await;
        let (x, y) = (
            approve.await.unwrap().unwrap(),
            deny.await.unwrap().unwrap(),
        );
        assert_eq!(x.outcome, y.outcome, "both see the one recorded outcome");
        assert!(x.replayed ^ y.replayed, "exactly one was the replay");
        assert_eq!(x.outcome == Decision::Allow, sent_allow);
        vps.no_req().await;
    }

    #[tokio::test]
    async fn the_app_right_can_be_turned_off_but_a_stolen_token_can_still_only_deny() {
        let cfg = config_with("[approve]\napp = false\n");
        let r = rig_cfg(cfg, Store::open_in_memory().await.unwrap());
        let a = app(&r).await;
        let phone = Phone::new();
        let dev = paired(&a.d, &phone).await;
        let (mut vps, sid) = with_approval(&r).await;
        let (nonce, sig) = a.signed(&dev, &phone, "a1", "allow").await;
        let proof = a.proof(&dev, "a1", &nonce, &sig).await.unwrap();
        let err = r
            .svc
            .decide_signed(&Caller::app(&dev), &sid, "a1", proof.clone(), &[], None)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "approve_not_allowed");
        let err = r
            .svc
            .decide_signed(&Caller::xai(), &sid, "a1", proof, &[], None)
            .await
            .unwrap_err();
        assert_eq!(
            err.code(),
            "approve_not_allowed",
            "only the app door takes signed approvals"
        );
        let (svc, sid2, c) = (r.svc.clone(), sid.clone(), Caller::app(&dev));
        let deny = tokio::spawn(async move { svc.decide(&c, &sid2, "a1", false, None).await });
        let req = vps.req().await;
        vps.ok(req.id, json!({})).await;
        assert_eq!(deny.await.unwrap().unwrap().outcome, Decision::Deny);
    }
}

fn answer_req(option: &str, request_id: Option<&str>) -> AnswerRequest {
    AnswerRequest {
        machine_id: "vps".into(),
        agent: "work/cx".into(),
        occurrence: "occ1".into(),
        option: option.into(),
        label_sha256: "ab".repeat(32),
        request_id: request_id.map(str::to_owned),
    }
}

fn spawn_answer(
    r: &Rig,
    caller: Caller,
    req: AnswerRequest,
    proof: Option<AnswerProof>,
) -> JoinHandle<Result<AnswerResult, HubError>> {
    let svc = r.svc.clone();
    tokio::spawn(async move { svc.answer(&caller, &req, proof).await })
}

#[tokio::test]
async fn an_answer_without_the_approve_right_may_only_deny() {
    let cfg = config_with("[approve]\nxai = false\n");
    let r = rig_cfg(cfg, Store::open_in_memory().await.unwrap());
    let mut vps = connect(&r.svc, "vps", vec![]).await;

    let task = spawn_answer(&r, Caller::xai(), answer_req("yes", None), None);
    let req = vps.req().await;
    assert!(matches!(
        req.op,
        Op::Answer {
            deny_only: true,
            ..
        }
    ));
    vps.reply(
        req.id,
        Outcome::Err(ProtoError::new(
            ErrorCode::ApproveNotAllowed,
            "not the deny",
        )),
    )
    .await;
    assert_eq!(
        task.await.unwrap().unwrap_err().code(),
        "approve_not_allowed"
    );

    // The app's deny needs no signature; its approve without one is deny-only too.
    let task = spawn_answer(&r, Caller::app("d1"), answer_req("no", None), None);
    let req = vps.req().await;
    let Op::Answer {
        agent,
        occurrence,
        option,
        deny_only,
        ..
    } = &req.op
    else {
        panic!("{:?}", req.op);
    };
    assert_eq!(
        (
            agent.as_str(),
            occurrence.as_str(),
            option.as_str(),
            *deny_only
        ),
        ("work/cx", "occ1", "no", true)
    );
    vps.ok(req.id, json!({ "answered": true })).await;
    assert_eq!(task.await.unwrap().unwrap().outcome, "answered");

    let task = spawn_answer(&r, Caller::new("admin"), answer_req("yes", None), None);
    let req = vps.req().await;
    assert!(matches!(
        req.op,
        Op::Answer {
            deny_only: false,
            ..
        }
    ));
    vps.ok(req.id, json!({ "answered": true })).await;
    task.await.unwrap().unwrap();
    let audit = r.svc.audit_log(None, 50).await.unwrap();
    assert_eq!(
        audit.iter().filter(|e| e.kind == "dialog_answer").count(),
        3
    );
}

#[tokio::test]
async fn an_answer_replays_its_recorded_outcome_and_sends_nothing_again() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let task = spawn_answer(
        &r,
        Caller::new("admin"),
        answer_req("yes", Some("r1")),
        None,
    );
    let req = vps.req().await;
    vps.ok(req.id, json!({ "answered": true })).await;
    let first = task.await.unwrap().unwrap();
    assert!(!first.replayed);

    let again = r
        .svc
        .answer(&Caller::new("admin"), &answer_req("yes", Some("r1")), None)
        .await
        .unwrap();
    assert!(again.replayed);
    assert_eq!(again.operation_id, first.operation_id);
    vps.no_req().await;
    let err = r
        .svc
        .answer(&Caller::new("admin"), &answer_req("no", Some("r1")), None)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "request_id_reused");
}

#[tokio::test]
async fn a_lost_answer_is_outcome_unknown_and_never_resent() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let task = spawn_answer(
        &r,
        Caller::new("admin"),
        answer_req("yes", Some("r2")),
        None,
    );
    let req = vps.req().await;
    vps.reply(
        req.id,
        Outcome::Err(ProtoError::new(ErrorCode::OutcomeUnknown, "lost")),
    )
    .await;
    assert_eq!(task.await.unwrap().unwrap_err().code(), "outcome_unknown");
    let err = r
        .svc
        .answer(&Caller::new("admin"), &answer_req("yes", Some("r2")), None)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "outcome_unknown");
    vps.no_req().await;
}

#[tokio::test]
async fn a_signed_answer_with_a_bad_challenge_sends_nothing() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let proof = AnswerProof {
        device_id: "d1".into(),
        nonce: "never-issued".into(),
        occurrence: "occ1".into(),
    };
    let err = r
        .svc
        .answer(
            &Caller::app("d1"),
            &answer_req("yes", Some("r3")),
            Some(proof.clone()),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "invalid_challenge");
    vps.no_req().await;
    // A proof from any other door is refused outright.
    let err = r
        .svc
        .answer(&Caller::xai(), &answer_req("yes", None), Some(proof))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "approve_not_allowed");
}

#[tokio::test]
async fn a_question_is_allowed_with_valid_choices_and_a_plan_with_its_one_option() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    let sid = running(&r, &mut vps).await;
    let question = json!({"questions": [{"question": "Size?", "multiSelect": false,
        "options": [{"label": "Small"}, {"label": "Large"}]}]});
    vps.event(Event::ApprovalRequested {
        session_id: sid.clone(),
        approval_id: "q1".into(),
        tool_name: "AskUserQuestion".into(),
        tool_input: question,
        deadline_ms: 280_000,
    })
    .await;
    for bad in [
        vec![],
        vec!["0.2".to_string()],
        vec!["0.0".into(), "0.1".into()],
    ] {
        let err = r
            .svc
            .decide_choices(&r.bot, &sid, "q1", &bad, None)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "bad_request", "{bad:?}");
    }
    vps.no_req().await;
    let (svc, bot, sid2) = (r.svc.clone(), r.bot.clone(), sid.clone());
    let task = tokio::spawn(async move {
        svc.decide_choices(&bot, &sid2, "q1", &["0.1".into()], Some("rq-q"))
            .await
    });
    let req = vps.req().await;
    assert_eq!(
        req.op,
        Op::Decide {
            session_id: sid.clone(),
            approval_id: "q1".into(),
            allow: true,
            choices: vec!["0.1".into()],
        }
    );
    vps.ok(req.id, json!({"applied": true})).await;
    assert_eq!(task.await.unwrap().unwrap().outcome, Decision::Allow);
    let audit = r.svc.audit_log(Some(&sid), 50).await.unwrap();
    let d = audit.iter().find(|e| e.kind == "decision").unwrap();
    assert_eq!(d.detail["answers"], json!(["Large"]));

    vps.event(Event::ApprovalRequested {
        session_id: sid.clone(),
        approval_id: "p1".into(),
        tool_name: "ExitPlanMode".into(),
        tool_input: json!({"plan": "1. do it"}),
        deadline_ms: 280_000,
    })
    .await;
    let (svc, bot, sid2) = (r.svc.clone(), r.bot.clone(), sid.clone());
    let task = tokio::spawn(async move { svc.decide(&bot, &sid2, "p1", true, None).await });
    let req = vps.req().await;
    assert!(matches!(req.op, Op::Decide { allow: true, ref choices, .. } if choices.is_empty()));
    vps.ok(req.id, json!({"applied": true})).await;
    assert_eq!(task.await.unwrap().unwrap().outcome, Decision::Allow);
}

fn waiting_event(agent: &str, occurrence: &str, session_id: Option<&str>) -> Event {
    Event::Waiting {
        agent_name: agent.into(),
        occurrence: occurrence.into(),
        terminal_id: "term_1".into(),
        herdr_session: None,
        session_id: session_id.map(str::to_owned),
    }
}

#[tokio::test]
async fn a_waiting_agent_is_pushed_once_unless_a_hook_approval_already_was() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    vps.event(waiting_event("w/cx", "o1", None)).await;
    vps.event(waiting_event("w/cx", "o1", None)).await;
    let waiting: Vec<String> = outbox(&r)
        .await
        .into_iter()
        .filter(|(k, _)| *k == crate::store::OutboxKind::Waiting)
        .map(|(_, key)| key)
        .collect();
    assert_eq!(waiting.len(), 1);

    let sid = running(&r, &mut vps).await;
    approval_requested(&vps, &sid, "a1", json!({"command": "ls"})).await;
    vps.event(waiting_event("sb-x", "o2", Some(&sid))).await;
    let kinds: Vec<_> = outbox(&r).await.into_iter().map(|(k, _)| k).collect();
    assert_eq!(
        kinds
            .iter()
            .filter(|k| **k == crate::store::OutboxKind::Waiting)
            .count(),
        1,
        "the approval push covers it"
    );

    // An agent that moves on no longer waits.
    let id = waiting[0].trim_start_matches("waiting:").to_owned();
    vps.event(Event::NamedAgentStatus {
        agent_name: "w/cx".into(),
        agent_status: "working".into(),
    })
    .await;
    let a = r.svc.store().get_attention(&id).await.unwrap().unwrap();
    assert_eq!(a.resolution.as_deref(), Some("gone"));
}

#[tokio::test]
async fn an_old_waiting_push_says_whether_its_agent_is_still_the_one_that_asked() {
    let r = rig().await;
    let mut vps = connect(&r.svc, "vps", vec![]).await;
    vps.event(waiting_event("w/cx", "o1", None)).await;
    let id = outbox(&r)
        .await
        .into_iter()
        .find(|(k, _)| *k == crate::store::OutboxKind::Waiting)
        .map(|(_, key)| key.trim_start_matches("waiting:").to_owned())
        .unwrap();
    vps.event(Event::NamedAgentStatus {
        agent_name: "w/cx".into(),
        agent_status: "working".into(),
    })
    .await;
    // The runner's answer about whoever holds the name now, and what that says.
    let cases = [
        (
            Outcome::Ok(json!({"dialog": null, "occurrence": "o9", "terminal_id": "term_1"})),
            Some(true),
        ),
        (
            Outcome::Ok(json!({"dialog": null, "occurrence": "o9", "terminal_id": "term_2"})),
            Some(false),
        ),
        (
            Outcome::Err(ProtoError::new(ErrorCode::NotFound, "no agent")),
            Some(false),
        ),
        (
            Outcome::Ok(json!({"dialog": null, "occurrence": "o9"})),
            None,
        ),
    ];
    for (i, (reply, want)) in cases.into_iter().enumerate() {
        let (svc, id2) = (r.svc.clone(), id.clone());
        let task = tokio::spawn(async move { svc.attention(&id2).await });
        let req = vps.req().await;
        assert!(
            matches!(req.op, Op::Dialog { ref agent } if agent == "w/cx"),
            "case {i}"
        );
        vps.reply(req.id, reply).await;
        let a = task.await.unwrap().unwrap();
        assert_eq!((a.state.as_str(), a.same_agent), ("gone", want), "case {i}");
    }
}

// Where a session opens.

#[tokio::test]
async fn a_chosen_backend_reaches_only_a_runner_that_can_take_it() {
    let r = rig().await;
    let mut mac = connect(&r.svc, "mac", vec![]).await;
    let req = StartRequest {
        backend: Some(StartBackend::Hc),
        ..start_req("mac", "fix the bug", Some("rq-b1"))
    };
    let e = r.svc.start(&r.bot, req).await.unwrap_err();
    assert!(
        matches!(e, HubError::BackendUnsupported(ref m) if m == "mac"),
        "{e:?}"
    );
    assert_eq!(e.code(), "backend_unavailable");
    mac.no_req().await;
    assert!(r.svc.list().await.unwrap().is_empty(), "nothing recorded");
    assert!(r.svc.start_options("mac").await.unwrap().is_none());

    let r = rig().await;
    let mut mac = connect_with(&r.svc, "mac", vec![], vec![CAP_START_BACKEND.into()]).await;
    let task = spawn_start(
        &r,
        StartRequest {
            backend: Some(StartBackend::Herdr),
            ..start_req("mac", "fix the bug", None)
        },
    );
    let req = mac.req().await;
    let Op::StartSession { backend, .. } = &req.op else {
        panic!("{:?}", req.op);
    };
    assert_eq!(*backend, Some(StartBackend::Herdr));
    mac.ok(req.id, json!({"workspace_id": "w2", "pane_id": "w2:p1"}))
        .await;
    task.await.unwrap().unwrap();

    // No choice is the old op, whatever the runner can do.
    let task = spawn_start(&r, start_req("mac", "another bug", None));
    let req = mac.req().await;
    assert!(
        matches!(req.op, Op::StartSession { backend: None, .. }),
        "{:?}",
        req.op
    );
    mac.ok(req.id, json!({"workspace_id": "w3", "pane_id": "w3:p1"}))
        .await;
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn start_options_ask_the_machines_runner() {
    let r = rig().await;
    assert!(matches!(
        r.svc.start_options("mac").await,
        Err(HubError::MachineOffline(_))
    ));
    assert!(matches!(
        r.svc.start_options("nowhere").await,
        Err(HubError::UnknownMachine(_))
    ));
    let mut mac = connect_with(&r.svc, "mac", vec![], vec![CAP_START_BACKEND.into()]).await;
    let svc = r.svc.clone();
    let ask = tokio::spawn(async move { svc.start_options("mac").await });
    let req = mac.req().await;
    assert_eq!(req.op, Op::StartOptions);
    mac.ok(
        req.id,
        json!({"default": "herdr", "backends": [
            {"backend": "hc", "available": false, "reason": "not_answering"},
            {"backend": "herdr", "available": true}]}),
    )
    .await;
    let o = ask.await.unwrap().unwrap().unwrap();
    assert_eq!(o.default, StartBackend::Herdr);
    assert_eq!(o.backends[0].reason.as_deref(), Some("not_answering"));
}

#[tokio::test]
async fn a_sessions_space_comes_from_its_agent_in_the_listing() {
    let r = rig().await;
    let mut mac = connect(&r.svc, "mac", vec![]).await;
    let id = running(&r, &mut mac).await;
    let before = r.svc.get(&id, None, Duration::ZERO).await.unwrap();
    assert_eq!(before.space, None);
    let list = |space: &str, session: &str| {
        json!([{"name": "sb-x", "pane_id": "t3", "kind": "claude", "agent_status": "working",
                "session_id": session, "herdr_session": "hc", "space": space,
                "space_id": format!("sp-{space}")}])
    };
    for (space, session) in [
        ("kraft", id.as_str()),
        ("kraft", id.as_str()),
        ("elsewhere", "not-mine"),
    ] {
        let svc = r.svc.clone();
        let ask = tokio::spawn(async move { svc.herdr_agents().await });
        let req = mac.req().await;
        assert_eq!(req.op, Op::Agents);
        mac.ok(req.id, list(space, session)).await;
        assert!(
            ask.await.unwrap().unwrap().is_empty(),
            "a session's agent isn't listed"
        );
    }
    let after = r.svc.get(&id, None, Duration::ZERO).await.unwrap();
    assert_eq!(after.space.as_deref(), Some("kraft"));
    assert_eq!(after.space_id.as_deref(), Some("sp-kraft"));
    assert_eq!(
        after.updated_at, before.updated_at,
        "seeing it changes nothing else"
    );
    assert!(after.revision > before.revision, "the phone hears of it");
}

// Renames, and a start into a space the owner already has.

fn managing() -> Vec<String> {
    vec![CAP_START_BACKEND.into(), CAP_MANAGE.into()]
}

#[tokio::test]
async fn a_start_into_a_space_goes_to_the_herdr_app_on_a_runner_that_can() {
    let into = |space: &str, rid: Option<&str>| StartRequest {
        space_id: Some(space.into()),
        ..start_req("mac", "fix the bug", rid)
    };
    let r = rig().await;
    let mut mac = connect_with(&r.svc, "mac", vec![], vec![CAP_START_BACKEND.into()]).await;
    let e = r.svc.start(&r.bot, into("sp1", None)).await.unwrap_err();
    assert_eq!(e.code(), "runner_too_old", "{e:?}");
    mac.no_req().await;
    assert!(r.svc.list().await.unwrap().is_empty(), "nothing recorded");

    let r = rig().await;
    let mut mac = connect_with(&r.svc, "mac", vec![], managing()).await;
    let in_a_terminal = StartRequest {
        backend: Some(StartBackend::Herdr),
        ..into("sp1", None)
    };
    for bad in [in_a_terminal, into("vps/sp1", None), into(" ", None)] {
        let e = r.svc.start(&r.bot, bad).await.unwrap_err();
        assert_eq!(e.code(), "bad_request", "{e:?}");
    }
    mac.no_req().await;

    let task = spawn_start(&r, into("sp1", Some("rq-s1")));
    let req = mac.req().await;
    let Op::StartSession { backend, space, .. } = &req.op else {
        panic!("{:?}", req.op);
    };
    assert_eq!(*backend, Some(StartBackend::Hc), "a space means the app");
    assert_eq!(space.as_deref(), Some("sp1"));
    mac.ok(req.id, json!({"workspace_id": "sp1", "pane_id": "t4"}))
        .await;
    let sid = task.await.unwrap().unwrap().session_id;
    let audit = r.svc.audit_log(Some(&sid), 50).await.unwrap();
    let start = audit.iter().find(|a| a.kind == "session_start").unwrap();
    assert_eq!(start.detail["space_id"], "sp1");

    // The same request id for another space is another call, not a replay.
    let e = r
        .svc
        .start(&r.bot, into("sp2", Some("rq-s1")))
        .await
        .unwrap_err();
    assert_eq!(e.code(), "request_id_reused", "{e:?}");
    // A space the runner no longer finds fails the start, and the session with it.
    let task = spawn_start(
        &r,
        StartRequest {
            space_id: Some("sp9".into()),
            ..start_req("mac", "another bug", None)
        },
    );
    let req = mac.req().await;
    mac.reply(
        req.id,
        Outcome::Err(ProtoError::new(ErrorCode::NotFound, "that space is gone")),
    )
    .await;
    assert_eq!(task.await.unwrap().unwrap_err().code(), "not_found");
}

#[tokio::test]
async fn a_session_is_renamed_in_the_hub_even_with_its_machine_offline() {
    let r = rig().await;
    let mut mac = connect(&r.svc, "mac", vec![]).await;
    let (a, b) = (running(&r, &mut mac).await, running(&r, &mut mac).await);
    mac.drop_conn().await;
    let before = r.svc.get(&a, None, Duration::ZERO).await.unwrap();

    for bad in ["", "   ", "two\nlines", "a/b", &"x".repeat(41)] {
        let e = r.svc.rename_session(&r.bot, &a, bad).await.unwrap_err();
        assert_eq!(e.code(), "bad_request", "{bad:?}: {e:?}");
    }
    let e = r.svc.rename_session(&r.bot, "nope", "x").await.unwrap_err();
    assert_eq!(e.code(), "unknown_session");

    let got = r
        .svc
        .rename_session(&r.bot, &a, "  login fix  ")
        .await
        .unwrap();
    assert_eq!(got.name.as_deref(), Some("login fix"));
    assert!(got.revision > before.revision, "the phone hears of it");
    assert_eq!(got.updated_at, before.updated_at);
    let audit = r.svc.audit_log(Some(&a), 50).await.unwrap();
    let entry = audit.iter().find(|e| e.kind == "session_rename").unwrap();
    assert_eq!(entry.actor, "mcp:test");
    assert_eq!(entry.detail["name"], "login fix");

    // Another session can't take the name this one shows, whatever the capitals.
    let e = r
        .svc
        .rename_session(&r.bot, &b, "Login Fix")
        .await
        .unwrap_err();
    assert_eq!(e.code(), "name_taken", "{e:?}");
    // Its own name again is fine.
    r.svc.rename_session(&r.bot, &a, "login fix").await.unwrap();

    // A name that looks like a secret is masked before it is stored or audited.
    let secret = "sk-ant-abcdefghijklmnopqrstuv";
    let got = r.svc.rename_session(&r.bot, &b, secret).await.unwrap();
    assert!(
        !got.name.as_deref().unwrap().contains("abcdefgh"),
        "{got:?}"
    );
    let audit = r.svc.audit_log(Some(&b), 50).await.unwrap();
    assert!(!format!("{audit:?}").contains("abcdefgh"));
}

#[tokio::test]
async fn a_herdr_app_sessions_tab_follows_its_new_name() {
    let r = rig().await;
    let mut mac = connect_with(&r.svc, "mac", vec![], managing()).await;
    let task = spawn_start(&r, start_req("mac", "fix the bug", None));
    let req = mac.req().await;
    mac.ok(
        req.id,
        json!({"workspace_id": "sp1", "pane_id": "t4", "herdr_session": "hc"}),
    )
    .await;
    let sid = task.await.unwrap().unwrap().session_id;

    let (svc, bot, id) = (r.svc.clone(), r.bot.clone(), sid.clone());
    let rename = tokio::spawn(async move { svc.rename_session(&bot, &id, "login fix").await });
    // The listing behind the clash check, then the tab.
    let req = mac.req().await;
    assert_eq!(req.op, Op::Agents);
    mac.ok(req.id, json!([])).await;
    let req = mac.req().await;
    assert_eq!(
        req.op,
        Op::RenameSessionTab {
            session_id: sid.clone(),
            name: "login fix".into()
        }
    );
    // The Mac's tab failing to follow doesn't undo the hub's name.
    mac.reply(
        req.id,
        Outcome::Err(ProtoError::new(ErrorCode::Busy, "the layout kept changing")),
    )
    .await;
    let got = rename.await.unwrap().unwrap();
    assert_eq!(got.name.as_deref(), Some("login fix"));
}

#[tokio::test]
async fn an_agent_is_renamed_where_it_runs_and_its_watch_follows() {
    let r = rig().await;
    let e = r
        .svc
        .rename_agent(&r.bot, "mac", "main/old", "new", None)
        .await
        .unwrap_err();
    assert!(matches!(e, HubError::MachineOffline(_)), "{e:?}");
    let e = r
        .svc
        .rename_agent(&r.bot, "nowhere", "main/old", "new", None)
        .await
        .unwrap_err();
    assert!(matches!(e, HubError::UnknownMachine(_)), "{e:?}");

    let mut old = connect(&r.svc, "vps", vec![]).await;
    let e = r
        .svc
        .rename_agent(&r.bot, "vps", "main/old", "new", None)
        .await
        .unwrap_err();
    assert_eq!(e.code(), "runner_too_old", "{e:?}");
    old.no_req().await;

    let mut mac = connect_with(&r.svc, "mac", vec![], managing()).await;
    r.svc
        .set_agent_watched(&r.bot, "main/old", true)
        .await
        .unwrap();
    r.svc
        .set_agent_muted(&r.bot, "main/old", true)
        .await
        .unwrap();
    let (svc, bot) = (r.svc.clone(), r.bot.clone());
    let rename = tokio::spawn(async move {
        svc.rename_agent(&bot, "mac", "main/old", " reviewer ", Some("rq-r1"))
            .await
    });
    let req = mac.req().await;
    assert_eq!(
        req.op,
        Op::RenameAgent {
            agent: "main/old".into(),
            name: "reviewer".into()
        }
    );
    mac.ok(req.id, json!({"name": "main/reviewer"})).await;
    assert_eq!(rename.await.unwrap().unwrap(), "main/reviewer");
    let agents = r.svc.store().notify_settings().await.unwrap().agents;
    assert_eq!(agents.len(), 1, "{agents:?}");
    assert_eq!(agents[0].name, "main/reviewer");
    assert!(agents[0].watched && agents[0].muted);
    let audit = r.svc.audit_log(None, 50).await.unwrap();
    let entry = audit.iter().find(|e| e.kind == "agent_rename").unwrap();
    assert_eq!(entry.detail["agent"], "main/old");
    assert_eq!(entry.detail["name"], "reviewer");

    // A retry with the same id gets the recorded answer and reaches no runner.
    let again = r
        .svc
        .rename_agent(&r.bot, "mac", "main/old", "reviewer", Some("rq-r1"))
        .await
        .unwrap();
    assert_eq!(again, "main/reviewer");
    mac.no_req().await;

    // The runner's refusals come back as they are, and are recorded for a retry.
    let (svc, bot) = (r.svc.clone(), r.bot.clone());
    let rename = tokio::spawn(async move {
        svc.rename_agent(&bot, "mac", "main/reviewer", "tester", Some("rq-r2"))
            .await
    });
    let req = mac.req().await;
    mac.reply(
        req.id,
        Outcome::Err(ProtoError::new(ErrorCode::NameTaken, "tester is in use")),
    )
    .await;
    assert_eq!(rename.await.unwrap().unwrap_err().code(), "name_taken");
    let e = r
        .svc
        .rename_agent(&r.bot, "mac", "main/reviewer", "tester", Some("rq-r2"))
        .await
        .unwrap_err();
    assert_eq!(e.code(), "name_taken");
    mac.no_req().await;

    // A session's agent is renamed through the session.
    let sid = running(&r, &mut mac).await;
    let agent = agent_name(&sid);
    let e = r
        .svc
        .rename_agent(&r.bot, "mac", &agent, "x", None)
        .await
        .unwrap_err();
    assert_eq!(e.code(), "bad_request", "{e:?}");
    mac.no_req().await;
}

#[tokio::test]
async fn an_agent_is_closed_only_by_a_runner_that_can_and_never_a_session() {
    let r = rig().await;
    let e = r
        .svc
        .close_agent(&r.bot, "nowhere", "hc/t5", None)
        .await
        .unwrap_err();
    assert!(matches!(e, HubError::UnknownMachine(_)), "{e:?}");
    let e = r
        .svc
        .close_agent(&r.bot, "mac", "hc/t5", None)
        .await
        .unwrap_err();
    assert!(matches!(e, HubError::MachineOffline(_)), "{e:?}");
    let mut old = connect_with(&r.svc, "vps", vec![], managing()).await;
    let e = r
        .svc
        .close_agent(&r.bot, "vps", "hc/t5", None)
        .await
        .unwrap_err();
    assert_eq!(e.code(), "runner_too_old", "{e:?}");
    old.no_req().await;

    let mut mac = connect_with(
        &r.svc,
        "mac",
        vec![],
        vec![crate::proto::CAP_HC.into(), CAP_CLOSE.into()],
    )
    .await;
    let (svc, bot) = (r.svc.clone(), r.bot.clone());
    let close =
        tokio::spawn(async move { svc.close_agent(&bot, "mac", "hc/t5", Some("rq-c1")).await });
    let req = mac.req().await;
    assert_eq!(
        req.op,
        Op::CloseAgent {
            agent: "hc/t5".into()
        }
    );
    mac.ok(req.id, json!({"closed": true})).await;
    close.await.unwrap().unwrap();
    let audit = r.svc.audit_log(None, 50).await.unwrap();
    let entry = audit.iter().find(|e| e.kind == "agent_close").unwrap();
    assert_eq!(entry.detail["agent"], "hc/t5");
    assert_eq!(entry.detail["machine_id"], "mac");

    // A retry with the same id gets the recorded answer and reaches no runner.
    r.svc
        .close_agent(&r.bot, "mac", "hc/t5", Some("rq-c1"))
        .await
        .unwrap();
    mac.no_req().await;

    // The runner's refusal comes back as it is, and is recorded for a retry.
    let (svc, bot) = (r.svc.clone(), r.bot.clone());
    let close =
        tokio::spawn(async move { svc.close_agent(&bot, "mac", "hc/t6", Some("rq-c2")).await });
    let req = mac.req().await;
    mac.reply(
        req.id,
        Outcome::Err(ProtoError::new(ErrorCode::NotFound, "no agent hc/t6")),
    )
    .await;
    assert_eq!(close.await.unwrap().unwrap_err().code(), "not_found");
    let e = r
        .svc
        .close_agent(&r.bot, "mac", "hc/t6", Some("rq-c2"))
        .await
        .unwrap_err();
    assert_eq!(e.code(), "not_found");
    mac.no_req().await;

    // A session's agent is stopped through the session.
    let sid = running(&r, &mut mac).await;
    let e = r
        .svc
        .close_agent(&r.bot, "mac", &agent_name(&sid), None)
        .await
        .unwrap_err();
    assert_eq!(e.code(), "bad_request", "{e:?}");
    mac.no_req().await;
}

#[tokio::test]
async fn a_space_is_renamed_by_its_id_on_its_machine() {
    let r = rig().await;
    let mut mac = connect_with(&r.svc, "mac", vec![], managing()).await;
    for (space, name) in [("", "x"), ("vps/sp1", "x"), ("sp1", " "), ("sp1", "a/b")] {
        let e = r
            .svc
            .rename_space(&r.bot, "mac", Some("hc"), space, name, None)
            .await
            .unwrap_err();
        assert_eq!(e.code(), "bad_request", "{space:?} {name:?}: {e:?}");
    }
    mac.no_req().await;

    let (svc, bot) = (r.svc.clone(), r.bot.clone());
    let rename = tokio::spawn(async move {
        svc.rename_space(&bot, "mac", Some("hc"), "sp1", "billing", None)
            .await
    });
    let req = mac.req().await;
    assert_eq!(
        req.op,
        Op::RenameSpace {
            herdr_session: Some("hc".into()),
            space_id: "sp1".into(),
            name: "billing".into()
        }
    );
    mac.ok(req.id, json!({"name": "billing"})).await;
    assert_eq!(rename.await.unwrap().unwrap(), "billing");
    let audit = r.svc.audit_log(None, 50).await.unwrap();
    let entry = audit.iter().find(|e| e.kind == "space_rename").unwrap();
    assert_eq!(entry.detail["space_id"], "sp1");
    assert_eq!(entry.detail["name"], "billing");

    // A reply that never comes is "outcome unknown", not a silent success.
    let (svc, bot) = (r.svc.clone(), r.bot.clone());
    let rename = tokio::spawn(async move {
        svc.rename_space(&bot, "mac", None, "w2", "kraft", Some("rq-sp"))
            .await
    });
    let _unanswered = mac.req().await;
    mac.drop_conn().await;
    let e = rename.await.unwrap().unwrap_err();
    assert_eq!(e.code(), "outcome_unknown", "{e:?}");
}

#[test]
fn a_diff_is_masked_line_by_line_and_a_private_key_whole() {
    let line = |kind: &str, text: &str| DiffLine {
        kind: kind.into(),
        old: None,
        new: Some(1),
        text: text.into(),
    };
    let mut d = FileDiff {
        path: "src/a.rs".into(),
        binary: false,
        size: None,
        added: None,
        deleted: None,
        hunk_count: 1,
        hunks: vec![DiffHunk {
            header: "@@ -1 +1 @@".into(),
            old_start: 1,
            new_start: 1,
            lines: vec![
                line("+", "const API_KEY = \"sk-ant-abcdefghijklmnopqrstuv\";"),
                line("+", "-----BEGIN OPENSSH PRIVATE KEY-----"),
                line("+", "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAAB"),
                line("+", "-----END OPENSSH PRIVATE KEY-----"),
                line(" ", "fn main() {}"),
            ],
            cut: false,
        }],
        next: None,
        withheld: false,
    };
    d.mask();
    let texts: Vec<_> = d.hunks[0].lines.iter().map(|l| l.text.as_str()).collect();
    assert!(!texts[0].contains("sk-ant"), "{}", texts[0]);
    assert_eq!(&texts[1..4], ["[redacted private key]"; 3]);
    assert_eq!(texts[4], "fn main() {}");
    for p in [
        ".env",
        "config/.env.local",
        "deploy/server.pem",
        "id_ed25519",
        "AuthKey_ABC.p8",
        ".netrc",
    ] {
        assert!(secret_file(p), "{p}");
    }
    for p in ["src/env.rs", "README.md", "keys.ts", "docs/pem.md"] {
        assert!(!secret_file(p), "{p}");
    }
}

// Which folder a session works in.

fn placed(place: StartPlace, prompt: &str) -> StartRequest {
    StartRequest {
        place,
        ..start_req("mac", prompt, None)
    }
}

#[tokio::test]
async fn a_worktree_is_made_only_when_asked_for() {
    let r = rig().await;
    let mut mac = connect(&r.svc, "mac", vec![]).await;
    let cases = [
        (StartPlace::Project, Place::Folder { folder: None }, None),
        (
            StartPlace::Folder("~/work/app-fix".into()),
            Place::Folder {
                folder: Some("~/work/app-fix".into()),
            },
            None,
        ),
        (
            StartPlace::Worktree("fix-retry".into()),
            Place::Worktree {
                name: "fix-retry".into(),
                location: WorktreeLocation::Herdr,
            },
            Some("fix-retry"),
        ),
    ];
    r.svc
        .set_worktree_location(&r.bot, WorktreeLocation::Herdr)
        .await
        .unwrap();
    for (i, (ask, want, branch)) in cases.into_iter().enumerate() {
        let task = spawn_start(&r, placed(ask, &format!("bug {i}")));
        let req = mac.req().await;
        let Op::StartSession {
            place, branch: b, ..
        } = &req.op
        else {
            panic!("{:?}", req.op);
        };
        assert_eq!(place.as_ref(), Some(&want));
        assert_eq!(b, branch.unwrap_or_default());
        mac.ok(
            req.id,
            json!({"workspace_id": "w2", "pane_id": "w2:p1", "branch": branch,
                   "worktree_path": "/Users/me/work/x"}),
        )
        .await;
        let id = task.await.unwrap().unwrap().session_id;
        let s = r.svc.get(&id, None, Duration::ZERO).await.unwrap();
        assert_eq!(
            (s.branch.as_deref(), s.in_place),
            (branch, branch.is_none())
        );

        // The runner is told a folder to remove only when it made it.
        let (svc, bot) = (r.svc.clone(), r.bot.clone());
        let del = tokio::spawn(async move { svc.delete(&bot, &id).await });
        let req = mac.req().await;
        let Op::Delete { worktree_path, .. } = &req.op else {
            panic!("{:?}", req.op);
        };
        assert_eq!(worktree_path.is_some(), branch.is_some());
        mac.ok(req.id, json!({"worktree_removed": false})).await;
        del.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn a_runner_too_old_to_be_told_the_folder_starts_nothing() {
    let r = rig().await;
    let mut mac = connect_only(&r.svc, "mac", vec![], managing()).await;
    let e = r
        .svc
        .start(&r.bot, start_req("mac", "x", None))
        .await
        .unwrap_err();
    assert_eq!(e.code(), "runner_too_old");
    assert!(r.svc.project_places("mac").await.unwrap().is_none());
    assert!(r.svc.spaces().await.is_empty());
    mac.no_req().await;
    assert!(r.svc.list().await.unwrap().is_empty());
}

#[tokio::test]
async fn bad_folders_and_names_never_reach_the_runner() {
    let r = rig().await;
    let mut mac = connect(&r.svc, "mac", vec![]).await;
    for place in [
        StartPlace::Folder("work".into()),
        StartPlace::Folder("~/../x".into()),
        StartPlace::Worktree("a/b".into()),
        StartPlace::Worktree(String::new()),
    ] {
        let e = r.svc.start(&r.bot, placed(place, "x")).await.unwrap_err();
        assert_eq!(e.code(), "bad_request");
    }
    let inside = WorktreeLocation::Folder { path: "wt".into() };
    let e = r
        .svc
        .set_worktree_location(&r.bot, inside)
        .await
        .unwrap_err();
    assert_eq!(e.code(), "bad_request");
    assert_eq!(
        r.svc.worktree_location().await.unwrap(),
        WorktreeLocation::Sibling
    );
    mac.no_req().await;
}

#[tokio::test]
async fn spaces_name_the_project_each_folder_belongs_to() {
    let r = rig().await;
    let mut mac = connect(&r.svc, "mac", vec![]).await;
    let svc = r.svc.clone();
    let ask = tokio::spawn(async move { svc.spaces().await });
    let req = mac.req().await;
    let Op::Spaces { repos } = &req.op else {
        panic!("{:?}", req.op);
    };
    assert!(repos.contains(&"/Users/me/switchboard".to_string()));
    mac.ok(
        req.id,
        json!([{"space_id": "sp1", "name": "quiet", "folders": [
            {"path": "~/switchboard-fix", "repo": "/Users/me/switchboard"}, {"path": "~/notes"}]}]),
    )
    .await;
    let got = ask.await.unwrap();
    assert_eq!(
        (got[0].machine_id.as_str(), got[0].name.as_str()),
        ("mac", "quiet")
    );
    let projects: Vec<_> = got[0]
        .folders
        .iter()
        .map(|f| f.project_id.as_deref())
        .collect();
    assert_eq!(projects, [Some("switchboard"), None]);
}
