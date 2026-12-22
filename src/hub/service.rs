//! The session service: lifecycle, routing, idempotency, reconciliation, approvals and the
//! notification mute state. Step 7's MCP tools and the WhatsApp bridge call this typed API.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::route::{self, Live, Reuse, Route, Target};
use super::runners::{Readiness, RunnerInfo, Runners};
use crate::agents::claude::answers;
use crate::cli::Agent;
use crate::config::{HubConfig, ProjectConfig};
use crate::proto::{
    AgentActivity, AgentPromptOutcome, AgentSummary, CAP_ACTIVITY, CAP_CLOSE, CAP_DIFF, CAP_MANAGE,
    CAP_PLACE, CAP_START_BACKEND, DialogView, ErrorCode, Event, Frame, Hello, Op, OwnedSession,
    Place, ProtoError, SkillInfo, StartBackend, StartOptions, TranscriptPage,
};
use crate::redact::{redact, redact_as, redact_str};
use crate::runner::random_id;
use crate::runner::sessions::agent_name;
use crate::store::ShipButton;
use crate::store::{
    AnswerProof, ApprovalProof, ApprovalRecord, AttentionRecord, Begin, DecideOutcome, Decision,
    Delivery, Lifecycle, NewOperation, OpState, Operation, SeenAgent, SeenAgentRecord,
    SessionPatch, SessionRecord, Store, StoreError,
};
use crate::whatsapp::watchlist::WatchState;

/// Where a start goes when neither the caller nor `hub.toml` names a machine.
pub const DEFAULT_MACHINE: &str = "vps";
/// Longest a runner start can take: worktree, agent launch, liveness, readiness and the prompt.
pub const START_TIMEOUT: Duration = Duration::from_secs(240);
/// The runner waits up to 2 s for the core's hello.
const START_OPTIONS_TIMEOUT: Duration = Duration::from_secs(5);
pub const CALL_TIMEOUT: Duration = Duration::from_secs(30);
pub const STOP_TIMEOUT: Duration = Duration::from_secs(90);
pub const DEDUPE_WINDOW: Duration = Duration::from_secs(60);
/// The hub expires an approval this long before the runner would, so a decision never races it.
pub const DEADLINE_MARGIN: Duration = Duration::from_secs(5);
pub const MAX_WAIT: Duration = Duration::from_secs(25);
/// The longest a transcript read waits for its log to grow, well inside `CALL_TIMEOUT`.
pub const MAX_TRANSCRIPT_WAIT: Duration = Duration::from_secs(20);
pub const MAX_READ_LINES: u32 = 500;
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(1);
/// How long the agent list waits for a machine's activity before going on without it.
pub const ACTIVITY_TIMEOUT: Duration = Duration::from_secs(3);
const AGENT_WATCH_INTERVAL: Duration = Duration::from_secs(15);
/// How far back the app is shown agents that ended.
const ENDED_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;
/// Visible-screen reads in flight at once, across every caller.
pub const MAX_SCREEN_READS: usize = 4;
const RECHECK_RETRY: Duration = Duration::from_secs(10);
/// How long a `waiting` push's attention can be opened; as long as a push is worth sending.
pub const ATTENTION_TTL: Duration = crate::push::STALE_AFTER;

const KIND_START: &str = "session_start";
const KIND_PROMPT: &str = "session_prompt";
const KIND_DECIDE: &str = "session_decide";
const KIND_STOP: &str = "session_stop";
const KIND_DELETE: &str = "session_delete";
const KIND_ANSWER: &str = "session_answer";
const KIND_RENAME_AGENT: &str = "agent_rename";
const KIND_RENAME_SPACE: &str = "space_rename";
const KIND_CLOSE_AGENT: &str = "agent_close";

/// Unix milliseconds; manual in tests so deadlines are exact.
#[derive(Clone)]
pub enum Clock {
    System,
    Manual(Arc<AtomicI64>),
}

impl Clock {
    pub fn manual(start_ms: i64) -> Self {
        Clock::Manual(Arc::new(AtomicI64::new(start_ms)))
    }

    pub fn now_ms(&self) -> i64 {
        match self {
            Clock::System => SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64),
            Clock::Manual(ms) => ms.load(Ordering::SeqCst),
        }
    }

    pub fn advance(&self, by: Duration) {
        if let Clock::Manual(ms) = self {
            ms.fetch_add(by.as_millis() as i64, Ordering::SeqCst);
        }
    }
}

/// The front door a caller came through; each has its own right to approve in `hub.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Door {
    /// In-process callers: tests and admin commands. Never a network front door.
    Internal,
    WhatsApp,
    Xai,
    ChatGpt,
    App,
}

impl Door {
    pub fn as_str(self) -> &'static str {
        match self {
            Door::Internal => "internal",
            Door::WhatsApp => "whatsapp",
            Door::Xai => "xai",
            Door::ChatGpt => "chatgpt",
            Door::App => "app",
        }
    }
}

/// Who is calling: the actor for the audit log, and the door that decides its rights.
#[derive(Debug, Clone)]
pub struct Caller {
    pub actor: String,
    pub door: Door,
}

impl Caller {
    /// An in-process caller with every right; front doors use their own constructor.
    pub fn new(actor: impl Into<String>) -> Self {
        Self {
            actor: actor.into(),
            door: Door::Internal,
        }
    }

    pub fn whatsapp() -> Self {
        Self {
            actor: "whatsapp".into(),
            door: Door::WhatsApp,
        }
    }

    pub fn xai() -> Self {
        Self {
            actor: "mcp:xai".into(),
            door: Door::Xai,
        }
    }

    pub fn chatgpt(client_id: &str) -> Self {
        Self {
            actor: format!("mcp:{client_id}"),
            door: Door::ChatGpt,
        }
    }

    pub fn app(device_id: &str) -> Self {
        Self {
            actor: format!("app:{device_id}"),
            door: Door::App,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HubError {
    #[error("unknown project {0:?}")]
    UnknownProject(String),
    #[error("unknown machine {0:?}")]
    UnknownMachine(String),
    #[error("project {project:?} has no repo on machine {machine:?}")]
    ProjectNotOnMachine { project: String, machine: String },
    #[error("machine {0:?} is offline")]
    MachineOffline(String),
    #[error("machine {0:?} is reconciling after a reconnect; retry shortly")]
    Reconciling(String),
    /// The start chose where to open, and this machine's runner can't be told.
    #[error(
        "machine {0:?} can't choose where a session opens; update its runner, or start without choosing"
    )]
    BackendUnsupported(String),
    /// Renaming, or starting into a space, needs a runner that can.
    #[error("machine {0:?}'s runner is too old for this; update it")]
    RunnerTooOld(String),
    /// Another session, agent or space already goes by the name.
    #[error("{0}")]
    NameTaken(String),
    #[error("unknown session {0:?}")]
    UnknownSession(String),
    #[error("unknown approval {0:?} for this session")]
    UnknownApproval(String),
    /// The caller's front door may deny but not approve.
    #[error("approving is not allowed from {0}")]
    ApproveNotAllowed(&'static str),
    #[error("session {id:?} is {lifecycle:?}")]
    NotRunning { id: String, lifecycle: Lifecycle },
    #[error("bad request: {0}")]
    BadRequest(String),
    /// The owner hasn't turned pictures on, or the caller isn't a paired phone.
    #[error("pictures from agents are off; turn them on in the app's Settings")]
    ImagesOff,
    #[error("too many screen reads in flight; retry shortly")]
    Busy,
    /// A signed approval's challenge was unknown, used, expired or for another device or approval.
    #[error("the approval challenge is invalid, used or expired")]
    InvalidChallenge,
    #[error("request id {0:?} was already used for a different call")]
    RequestIdReused(String),
    #[error("unknown attention {0:?}")]
    UnknownAttention(String),
    /// The change may or may not have happened; the session reconciles when its runner is back.
    #[error("outcome unknown for operation {operation_id:?}")]
    OutcomeUnknown {
        operation_id: String,
        session_id: Option<String>,
    },
    #[error("runner: {0}")]
    Runner(ProtoError),
    /// A retried request id whose recorded outcome was a failure.
    #[error("{code}: {message}")]
    Recorded { code: String, message: String },
    #[error("store: {0}")]
    Store(StoreError),
}

impl HubError {
    pub fn code(&self) -> String {
        match self {
            HubError::UnknownProject(_) => "unknown_project".into(),
            HubError::UnknownMachine(_) => "unknown_machine".into(),
            HubError::ProjectNotOnMachine { .. } => "project_not_on_machine".into(),
            HubError::MachineOffline(_) => "machine_offline".into(),
            HubError::Reconciling(_) => "reconciling".into(),
            HubError::BackendUnsupported(_) => "backend_unavailable".into(),
            HubError::RunnerTooOld(_) => "runner_too_old".into(),
            HubError::NameTaken(_) => "name_taken".into(),
            HubError::UnknownSession(_) => "unknown_session".into(),
            HubError::UnknownApproval(_) => "unknown_approval".into(),
            HubError::ApproveNotAllowed(_) => "approve_not_allowed".into(),
            HubError::NotRunning { .. } => "session_not_running".into(),
            HubError::BadRequest(_) => "bad_request".into(),
            HubError::ImagesOff => "images_off".into(),
            HubError::Busy => "busy".into(),
            HubError::InvalidChallenge => "invalid_challenge".into(),
            HubError::RequestIdReused(_) => "request_id_reused".into(),
            HubError::UnknownAttention(_) => "unknown_attention".into(),
            HubError::OutcomeUnknown { .. } => "outcome_unknown".into(),
            HubError::Runner(e) => code_str(e.code),
            HubError::Recorded { code, .. } => code.clone(),
            HubError::Store(_) => "internal".into(),
        }
    }
}

impl From<StoreError> for HubError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::RequestIdReused(id) => HubError::RequestIdReused(id),
            other => HubError::Store(other),
        }
    }
}

fn code_str(code: ErrorCode) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into())
}

fn error_json(code: &str, message: &str) -> Value {
    json!({ "error": { "code": code, "message": message } })
}

fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

fn fingerprint(args: &Value) -> String {
    sha256_hex(&args.to_string())
}

/// An agent's dialog as `Op::Dialog` returns it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct AgentDialog {
    pub dialog: Option<DialogView>,
    pub occurrence: String,
    /// Herdr says the agent is waiting on its owner; false from runners older than this field.
    #[serde(default)]
    pub blocked: bool,
    /// The process behind the name now, as a `waiting` event names it; none from older runners.
    #[serde(default)]
    pub terminal_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AttentionView {
    /// `open`, `answered`, `gone` or `expired`.
    pub state: String,
    pub record: AttentionRecord,
    /// The dialog, while open.
    pub dialog: Option<DialogView>,
    /// Whether the agent now under its name is the one that asked: false once it ended or another
    /// took the name, none when that can't be told (machine offline, an older runner).
    pub same_agent: Option<bool>,
}

/// One option of the dialog on an agent's screen, as the runner listed it.
#[derive(Debug, Clone)]
pub struct AnswerRequest {
    pub machine_id: String,
    pub agent: String,
    pub occurrence: String,
    pub option: String,
    /// SHA-256 hex of the option's masked label.
    pub label_sha256: String,
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnswerResult {
    /// `answered`: the runner saw the dialog close after its Enter.
    pub outcome: String,
    pub operation_id: String,
    #[serde(default)]
    pub replayed: bool,
    /// What the screen shows after the answer, such as a group's next question. Not recorded:
    /// a replay has none.
    #[serde(skip)]
    pub next: Option<DialogView>,
}

#[derive(Debug, Clone)]
pub struct StartRequest {
    /// Exact project id or alias from the allowlist.
    pub project_id: String,
    pub prompt: String,
    /// Defaults to `hub.toml`'s `default_machine`, else `vps`. Never rerouted.
    pub machine_id: Option<String>,
    /// Defaults to the project's agent.
    pub agent: Option<Agent>,
    pub notify: bool,
    pub request_id: Option<String>,
    /// Where it opens on the machine; none leaves it to the runner's `new_sessions`.
    pub backend: Option<StartBackend>,
    /// A Herdr app space, by the id a listing gave, for its tab to open in instead of a new
    /// space. It implies the Herdr app.
    pub space_id: Option<String>,
    pub place: StartPlace,
}

/// Which folder a new session works in. A worktree is made only when one is asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum StartPlace {
    /// The project's own folder.
    #[default]
    Project,
    /// Another checkout of the project, as `spaces` lists it.
    Folder(String),
    /// A new worktree by this name, where the owner's setting puts it.
    Worktree(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartOutcome {
    Started,
    /// Same project, machine, agent and prompt within the dedupe window.
    Deduplicated,
    /// A retried request id.
    Replayed,
    /// The runner's reply was lost; its own list of sessions showed the start happened.
    Reconciled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StartResult {
    pub session_id: String,
    pub project_id: String,
    pub machine_id: String,
    pub agent: String,
    pub agent_name: Option<String>,
    /// The branch of the worktree made for it; none when it works in a folder that was there.
    pub branch: Option<String>,
    pub muted: bool,
    pub outcome: StartOutcome,
    pub operation_id: String,
    /// The owner's name for the session; absent in results recorded before names existed.
    #[serde(default)]
    pub name: Option<String>,
}

impl StartResult {
    fn of(s: &SessionRecord, outcome: StartOutcome, operation_id: &str) -> Self {
        Self {
            session_id: s.id.clone(),
            project_id: s.project_id.clone(),
            machine_id: s.machine_id.clone(),
            agent: s.agent.clone(),
            agent_name: s.agent_name.clone(),
            branch: s.branch.clone(),
            muted: s.muted,
            outcome,
            operation_id: operation_id.to_owned(),
            name: s.name.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProjectView {
    pub id: String,
    pub aliases: Vec<String>,
    pub description: String,
    pub default_agent: Agent,
    pub machines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MachineView {
    pub id: String,
    pub connected: bool,
    pub readiness: Readiness,
    pub runner: Option<RunnerInfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ApprovalView {
    pub id: String,
    /// Short number for chat replies such as `approve 7`.
    pub number: Option<i64>,
    pub tool_name: String,
    pub tool_input: Value,
    pub created_at: i64,
    pub deadline: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionView {
    pub id: String,
    pub project_id: String,
    pub machine_id: String,
    pub machine: Readiness,
    pub agent: String,
    pub agent_name: Option<String>,
    pub branch: Option<String>,
    pub worktree_path: Option<String>,
    pub lifecycle: Lifecycle,
    pub agent_status: String,
    pub hook_failed: bool,
    pub error: Option<String>,
    pub revision: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub muted: bool,
    /// False when muted, or when mute-all is on.
    pub notifies: bool,
    pub pending_approvals: Vec<ApprovalView>,
    /// The commit the worktree started from; none for sessions from before it was kept.
    pub start_commit: Option<String>,
    /// The Herdr session it runs in: `herdr session attach <name>` opens it.
    pub herdr_session: Option<String>,
    /// The owner's name for it, given when it was started.
    pub name: Option<String>,
    /// The space its agent was last seen in. Untrusted text.
    pub space: Option<String>,
    /// That space's id on its machine.
    pub space_id: Option<String>,
    /// `worktree_path` was there before it, so nothing removes it.
    pub in_place: bool,
}

/// Every session, newest first, at one list revision.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionList {
    pub revision: i64,
    pub sessions: Vec<SessionView>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PromptResult {
    pub session_id: String,
    pub agent_status: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecideResult {
    pub session_id: String,
    pub approval_id: String,
    /// The recorded outcome: an allow that never reached the runner is a deny.
    pub outcome: Decision,
    pub reason: Option<String>,
    /// `unknown` with an allow means the tool may have run.
    pub delivery: Option<Delivery>,
    /// The approval was already decided; nothing was sent again.
    pub replayed: bool,
}

impl DecideResult {
    fn of(a: &ApprovalRecord, replayed: bool) -> Self {
        Self {
            session_id: a.session_id.clone(),
            approval_id: a.id.clone(),
            outcome: a.outcome.unwrap_or(Decision::Deny),
            reason: a.reason.clone(),
            delivery: a.delivery,
            replayed,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StopResult {
    pub session_id: String,
    pub worktree_removed: bool,
    pub kept_because: Option<String>,
    pub branch: Option<String>,
    pub already_stopped: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeleteResult {
    pub session_id: String,
    pub worktree_removed: bool,
    /// Why the worktree was kept: uncommitted or unmerged work, or a failed removal.
    pub kept_because: Option<String>,
    pub branch: Option<String>,
    pub already_deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReadResult {
    pub text: String,
    pub revision: Option<u64>,
    pub truncated: bool,
    /// Terminal output is the agent's, not Switchboard's.
    pub untrusted: bool,
    /// The screen with its colours as ANSI SGR codes, only when it shows exactly `text`: masking
    /// that changed anything drops the colours.
    pub ansi: Option<String>,
}

/// A runner's screen read, already masked by the runner link.
fn screen_result(v: &Value) -> ReadResult {
    let text = v
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    ReadResult {
        ansi: screen_colours(&text, v.get("ansi").and_then(Value::as_str)),
        text,
        revision: None,
        truncated: false,
        untrusted: true,
    }
}

/// `ansi` from a runner's screen read, if it holds only colour codes and, without them, is the
/// masked `text` line for line. A secret split by colour codes could escape masking otherwise.
pub fn screen_colours(text: &str, ansi: Option<&str>) -> Option<String> {
    static SGR: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\x1b\[[0-9;]*m").expect("valid regex"));
    let ansi = ansi?;
    let plain = SGR.replace_all(ansi, "");
    if plain.contains('\x1b') {
        return None;
    }
    let lines = |t: &str| -> Vec<String> {
        t.trim_end()
            .lines()
            .map(|l| l.trim_end().to_owned())
            .collect()
    };
    (lines(&plain) == lines(text)).then(|| ansi.to_owned())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChangedFile {
    pub path: String,
    /// Lines added and deleted; none for a binary or new untracked file.
    pub added: Option<u64>,
    pub deleted: Option<u64>,
    #[serde(default)]
    pub binary: bool,
    /// Bytes, for a binary file still in the worktree.
    #[serde(default)]
    pub size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffLine {
    /// `" "`, `"+"` or `"-"`.
    pub kind: String,
    pub old: Option<u32>,
    pub new: Option<u32>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub header: String,
    pub old_start: u32,
    pub new_start: u32,
    pub lines: Vec<DiffLine>,
    /// The hunk was longer than a page and is cut short.
    #[serde(default)]
    pub cut: bool,
}

/// One changed file's diff, a page of hunks, masked.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileDiff {
    pub path: String,
    pub binary: bool,
    pub size: Option<u64>,
    #[serde(default)]
    pub added: Option<u64>,
    #[serde(default)]
    pub deleted: Option<u64>,
    pub hunk_count: u32,
    pub hunks: Vec<DiffHunk>,
    /// The first hunk of the next page.
    pub next: Option<u32>,
    /// The file is the kind that holds secrets, so its content isn't shown.
    #[serde(default)]
    pub withheld: bool,
}

impl FileDiff {
    fn withheld(path: &str) -> Self {
        Self {
            path: redact_str(path),
            binary: false,
            size: None,
            added: None,
            deleted: None,
            hunk_count: 0,
            hunks: vec![],
            next: None,
            withheld: true,
        }
    }

    /// Masks every line; a private key's lines between its BEGIN and END are masked whole, since
    /// one line alone doesn't look like a secret.
    pub fn mask(&mut self) {
        self.path = redact_str(&self.path);
        for h in &mut self.hunks {
            h.header = redact_str(&h.header);
            let mut in_key = false;
            for l in &mut h.lines {
                let key_line = l.text.contains("PRIVATE KEY-----");
                let begins = key_line && l.text.contains("-----BEGIN");
                let ends = key_line && l.text.contains("-----END");
                l.text = if in_key || begins {
                    "[redacted private key]".into()
                } else {
                    redact_str(&l.text)
                };
                in_key = (in_key || begins) && !ends;
            }
        }
    }
}

pub const MAX_SHIP_BUTTONS: usize = 12;

/// A skill or command name as agents list them: `pr`, `code-review`, `plugin:skill`.
pub fn valid_skill_name(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && s.len() <= 64
        && chars.all(|c| c.is_ascii_alphanumeric() || ":_.-".contains(c))
}

/// Files whose whole content is a secret, by name: env files, keys and credential stores.
pub fn secret_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    ["id_rsa", "id_ed25519", "id_ecdsa", ".env"]
        .iter()
        .any(|p| name.starts_with(p))
        || [
            ".netrc",
            ".pgpass",
            "credentials",
            "credentials.json",
            ".npmrc",
            ".pypirc",
        ]
        .contains(&name.as_str())
        || [".pem", ".key", ".p8", ".p12", ".pfx", ".keystore", ".jks"]
            .iter()
            .any(|ext| name.ends_with(ext))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChangesResult {
    pub files: Vec<ChangedFile>,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NotifyResult {
    pub session_id: String,
    pub agent_name: Option<String>,
    pub muted: bool,
    pub mute_all: bool,
    pub notifies: bool,
}

/// What the hub tells its front doors as it happens. Lagging receivers miss events.
#[derive(Debug, Clone, PartialEq)]
pub enum HubEvent {
    /// A named agent's status on a machine, from every sighting the runner reports.
    AgentStatus {
        machine_id: String,
        agent_name: String,
        agent_status: String,
    },
    /// A new permission request; the input is masked.
    ApprovalRequested {
        session_id: String,
        approval: ApprovalView,
    },
}

pub struct SessionService {
    cfg: Arc<HubConfig>,
    store: Store,
    pub(crate) runners: Runners,
    clock: Clock,
    changes: watch::Sender<u64>,
    events: broadcast::Sender<HubEvent>,
    shutdown: watch::Sender<bool>,
    start_lock: tokio::sync::Mutex<()>,
    /// Per machine, starts whose outcome is unknown; that machine takes no new start until they resolve.
    unresolved: Mutex<HashMap<String, HashSet<String>>>,
    screen_reads: tokio::sync::Semaphore,
    /// Each agent's last state, for "while you were away"; `away::state_of` says which.
    agent_states: Mutex<HashMap<(String, String), String>>,
    /// The lock-screen board's memory, and the last board built.
    board: tokio::sync::Mutex<(crate::live::Tracker, Option<crate::live::Board>)>,
}

/// A board younger than this is reused rather than rebuilt.
const BOARD_FRESH_SECS: i64 = 3;

impl SessionService {
    pub fn new(cfg: HubConfig, store: Store, clock: Clock) -> Arc<Self> {
        Arc::new(Self {
            cfg: Arc::new(cfg),
            store,
            runners: Runners::default(),
            clock,
            changes: watch::channel(0).0,
            events: broadcast::channel(1024).0,
            shutdown: watch::channel(false).0,
            start_lock: tokio::sync::Mutex::new(()),
            unresolved: Mutex::default(),
            screen_reads: tokio::sync::Semaphore::new(MAX_SCREEN_READS),
            board: tokio::sync::Mutex::default(),
            agent_states: Mutex::default(),
        })
    }

    pub fn config(&self) -> &HubConfig {
        &self.cfg
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn now(&self) -> i64 {
        self.clock.now_ms()
    }

    pub fn clock(&self) -> &Clock {
        &self.clock
    }

    pub fn readiness(&self, machine: &str) -> Readiness {
        self.runners.readiness(machine)
    }

    /// Ticks whenever sessions, approvals or attention change.
    pub fn watch_changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<HubEvent> {
        self.events.subscribe()
    }

    /// The machine a start goes to when the caller names none: as configured, else the hub's own.
    pub fn default_machine(&self) -> &str {
        self.cfg
            .default_machine
            .as_deref()
            .or(self.cfg.local_machine().map(|(id, _)| id))
            .unwrap_or(DEFAULT_MACHINE)
    }

    pub fn shutdown_signal(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    pub fn begin_shutdown(&self) {
        self.shutdown.send_replace(true);
    }

    fn changed(&self) {
        self.changes.send_modify(|v| *v += 1);
    }

    /// A change the session list shows that touches no session row.
    async fn list_changed(&self) {
        if let Err(e) = self.store.bump_revision().await {
            tracing::warn!(error = %e, "recording a list change");
        }
        self.changed();
    }

    /// Whether this caller may approve, as opposed to deny. App approvals go through `decide_signed`.
    fn may_approve(&self, caller: &Caller) -> bool {
        let rights = &self.cfg.approve;
        match caller.door {
            Door::Internal => true,
            Door::WhatsApp => rights.whatsapp,
            Door::Xai => rights.xai,
            Door::ChatGpt => rights.chatgpt,
            Door::App => false,
        }
    }

    async fn audit(
        &self,
        actor: &str,
        session_id: Option<&str>,
        kind: &str,
        detail: Value,
    ) -> Result<(), HubError> {
        self.store
            .append_audit(self.now(), actor, session_id, kind, &redact(&detail))
            .await?;
        Ok(())
    }

    async fn patch(
        &self,
        id: &str,
        patch: SessionPatch,
    ) -> Result<Option<SessionRecord>, HubError> {
        let s = self.store.update_session(id, patch, self.now()).await?;
        self.changed();
        Ok(s)
    }

    async fn session(&self, id: &str) -> Result<SessionRecord, HubError> {
        self.store
            .get_session(id)
            .await?
            .ok_or_else(|| HubError::UnknownSession(id.to_owned()))
    }

    /// A session whose agent may still be there to read; an ended one is refused without
    /// asking its runner, so phones stop polling it.
    async fn live_session(&self, id: &str) -> Result<SessionRecord, HubError> {
        let s = self.session(id).await?;
        match s.lifecycle {
            Lifecycle::Starting | Lifecycle::Running | Lifecycle::Stopping => Ok(s),
            lifecycle => Err(HubError::NotRunning {
                id: s.id,
                lifecycle,
            }),
        }
    }

    /// A session that belongs to `machine`; events never touch another machine's sessions.
    async fn owned_by(&self, machine: &str, id: &str) -> Result<Option<SessionRecord>, HubError> {
        Ok(self
            .store
            .get_session(id)
            .await?
            .filter(|s| s.machine_id == machine))
    }

    fn resolve_project(&self, id: &str) -> Result<&ProjectConfig, HubError> {
        self.cfg
            .projects
            .iter()
            .find(|p| p.id == id || p.aliases.iter().any(|a| a == id))
            .ok_or_else(|| HubError::UnknownProject(id.to_owned()))
    }

    fn is_unresolved(&self, machine: &str) -> bool {
        self.unresolved
            .lock()
            .unwrap()
            .get(machine)
            .is_some_and(|s| !s.is_empty())
    }

    fn set_unresolved(&self, machine: &str, session_id: &str, unresolved: bool) {
        let mut map = self.unresolved.lock().unwrap();
        let set = map.entry(machine.to_owned()).or_default();
        if unresolved {
            set.insert(session_id.to_owned());
        } else {
            set.remove(session_id);
        }
    }

    fn unresolved_on(&self, machine: &str) -> Vec<String> {
        self.unresolved
            .lock()
            .unwrap()
            .get(machine)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    // Idempotency.

    /// The recorded outcome of a retried request id, if there is one.
    async fn replayed(
        &self,
        request_id: Option<&str>,
        kind: &str,
        fingerprint: &str,
    ) -> Result<Option<Value>, HubError> {
        let Some(rid) = request_id else {
            return Ok(None);
        };
        match self.store.get_operation(rid).await? {
            None => Ok(None),
            Some(op) if op.kind != kind || op.fingerprint != fingerprint => {
                Err(HubError::RequestIdReused(rid.to_owned()))
            }
            Some(op) => replay(op).map(Some),
        }
    }

    /// Records the operation before any runner call. `Err(value)` is a concurrent retry's outcome.
    async fn begin(
        &self,
        request_id: Option<&str>,
        kind: &str,
        fingerprint: &str,
        session_id: Option<&str>,
    ) -> Result<Result<String, Value>, HubError> {
        let op = NewOperation {
            request_id: request_id
                .map(str::to_owned)
                .unwrap_or_else(|| format!("op-{}", random_id())),
            kind: kind.to_owned(),
            fingerprint: fingerprint.to_owned(),
            session_id: session_id.map(str::to_owned),
        };
        let id = op.request_id.clone();
        match self.store.begin_session_operation(op, self.now()).await? {
            Begin::Started => Ok(Ok(id)),
            Begin::Existing(op) => replay(op).map(Err),
        }
    }

    async fn finish(
        &self,
        op_id: &str,
        state: OpState,
        session_id: Option<&str>,
        result: &Value,
    ) -> Result<(), HubError> {
        self.store
            .finish_operation(op_id, state, session_id, Some(result), self.now())
            .await?;
        Ok(())
    }

    /// Records a failed runner call. Never sent: the record is dropped and the machine is offline.
    async fn settle_err(
        &self,
        op_id: &str,
        session_id: Option<&str>,
        machine: &str,
        e: ProtoError,
    ) -> HubError {
        let recorded = match e.code {
            ErrorCode::OutcomeUnknown => {
                let result = json!({ "operation_id": op_id, "session_id": session_id });
                self.finish(op_id, OpState::OutcomeUnknown, session_id, &result)
                    .await
                    .map(|()| HubError::OutcomeUnknown {
                        operation_id: op_id.to_owned(),
                        session_id: session_id.map(str::to_owned),
                    })
            }
            ErrorCode::RunnerDisconnected => self
                .store
                .delete_operation(op_id)
                .await
                .map(|()| HubError::MachineOffline(machine.to_owned()))
                .map_err(HubError::from),
            code => {
                let result = error_json(&code_str(code), &e.message);
                self.finish(op_id, OpState::Failed, session_id, &result)
                    .await
                    .map(|()| HubError::Runner(e))
            }
        };
        recorded.unwrap_or_else(|err| err)
    }

    // Startup and listing.

    /// After a hub start nothing is in flight: open operations become unknown, approvals are denied.
    pub async fn recover(&self) -> Result<(), HubError> {
        let now = self.now();
        let unknown = self.store.mark_pending_unknown(now).await?;
        let denied = self.store.deny_all_pending("hub_restart", now).await?;
        for a in &denied {
            self.audit_denied("hub", a).await?;
        }
        for a in self.store.mark_unconfirmed_allows_unknown().await? {
            self.audit(
                "hub",
                Some(&a.session_id),
                "approval_delivery_unknown",
                json!({ "approval_id": a.id, "tool_name": a.tool_name }),
            )
            .await?;
        }
        for s in self.store.list_sessions().await? {
            if s.lifecycle == Lifecycle::Starting {
                self.set_unresolved(&s.machine_id, &s.id, true);
            }
        }
        tracing::info!(unknown, denied = denied.len(), "hub state recovered");
        Ok(())
    }

    pub fn projects(&self) -> Vec<ProjectView> {
        self.cfg
            .projects
            .iter()
            .map(|p| ProjectView {
                id: p.id.clone(),
                aliases: p.aliases.clone(),
                description: p.description.clone(),
                default_agent: p.default_agent,
                machines: p.repos.keys().cloned().collect(),
            })
            .collect()
    }

    pub fn machines(&self) -> Vec<MachineView> {
        self.cfg
            .machines
            .iter()
            .map(|m| {
                let readiness = self.runners.readiness(&m.id);
                MachineView {
                    id: m.id.clone(),
                    connected: readiness != Readiness::Offline,
                    readiness,
                    runner: self.runners.info(&m.id),
                }
            })
            .collect()
    }

    /// Where a new session on `machine` would open, and what the phone may choose. None from a
    /// runner too old to say.
    pub async fn start_options(&self, machine: &str) -> Result<Option<StartOptions>, HubError> {
        if self.cfg.machine(machine).is_none() {
            return Err(HubError::UnknownMachine(machine.into()));
        }
        if self.runners.readiness(machine) == Readiness::Offline {
            return Err(HubError::MachineOffline(machine.into()));
        }
        if !self.runners.can(machine, CAP_START_BACKEND) {
            return Ok(None);
        }
        let v = self
            .runners
            .call(machine, Op::StartOptions, START_OPTIONS_TIMEOUT)
            .await
            .map_err(HubError::Runner)?;
        serde_json::from_value(v)
            .map(Some)
            .map_err(|e| HubError::Runner(ProtoError::new(ErrorCode::Internal, e.to_string())))
    }

    // Start.

    pub async fn start(
        self: &Arc<Self>,
        caller: &Caller,
        req: StartRequest,
    ) -> Result<StartResult, HubError> {
        let project = self.resolve_project(&req.project_id)?.clone();
        let machine = req
            .machine_id
            .clone()
            .unwrap_or_else(|| self.default_machine().to_owned());
        if self.cfg.machine(&machine).is_none() {
            return Err(HubError::UnknownMachine(machine));
        }
        let repo = project
            .repos
            .get(&machine)
            .ok_or_else(|| HubError::ProjectNotOnMachine {
                project: project.id.clone(),
                machine: machine.clone(),
            })?
            .clone();
        let (name, prompt) = route::parse_name(&req.prompt);
        let name = name.map(|n| crate::redact::redact_str(&n));
        if prompt.trim().is_empty() {
            return Err(HubError::BadRequest("prompt is empty".into()));
        }
        let agent = req.agent.unwrap_or(project.default_agent);
        let space = req.space_id.as_deref().map(str::trim);
        if space.is_some_and(|s| s.is_empty() || s.len() > 80 || s.contains('/')) {
            return Err(HubError::BadRequest("not a space on that machine".into()));
        }
        let backend = match (space, req.backend) {
            (Some(_), Some(StartBackend::Herdr)) => {
                return Err(HubError::BadRequest(
                    "a session can only join a space in the Herdr app".into(),
                ));
            }
            (Some(_), _) => Some(StartBackend::Hc),
            (None, b) => b,
        };
        let prompt_sha256 = sha256_hex(&prompt);
        let mut fp_args = json!({
            "project": project.id, "machine": machine, "agent": agent.as_str(),
            "prompt_sha256": prompt_sha256, "notify": req.notify,
        });
        if let Some(b) = req.backend {
            fp_args["backend"] = json!(b.as_str());
        }
        if let Some(s) = space {
            fp_args["space"] = json!(s);
        }
        let place = match &req.place {
            StartPlace::Project => Place::Folder { folder: None },
            StartPlace::Folder(f) => {
                crate::runner::places::check_folder(f).map_err(HubError::BadRequest)?;
                fp_args["folder"] = json!(f);
                Place::Folder {
                    folder: Some(f.clone()),
                }
            }
            StartPlace::Worktree(name) => {
                crate::runner::places::check_name(name).map_err(HubError::BadRequest)?;
                fp_args["worktree"] = json!(name);
                Place::Worktree {
                    name: name.clone(),
                    location: self.worktree_location().await?,
                }
            }
        };
        let branch = match &place {
            Place::Folder { .. } => None,
            Place::Worktree { name, .. } => Some(name.clone()),
        };
        let fp = fingerprint(&fp_args);
        let rid = req.request_id.as_deref();
        if let Some(v) = self.replayed(rid, KIND_START, &fp).await? {
            return self.replay_start(v).await;
        }
        match self.runners.readiness(&machine) {
            Readiness::Offline => return Err(HubError::MachineOffline(machine)),
            Readiness::Reconciling => return Err(HubError::Reconciling(machine)),
            Readiness::Ready if self.is_unresolved(&machine) => {
                return Err(HubError::Reconciling(machine));
            }
            Readiness::Ready => {}
        }
        if backend.is_some() && !self.runners.can(&machine, CAP_START_BACKEND) {
            return Err(HubError::BackendUnsupported(machine));
        }
        if space.is_some() && !self.runners.can(&machine, CAP_MANAGE) {
            return Err(HubError::RunnerTooOld(machine));
        }
        // An older runner would make a worktree nobody asked for.
        if !self.runners.can(&machine, CAP_PLACE) {
            return Err(HubError::RunnerTooOld(machine));
        }

        let guard = self.start_lock.lock().await;
        let now = self.now();
        let since = now - DEDUPE_WINDOW.as_millis() as i64;
        if let Some(existing) = self
            .store
            .find_recent_start(&project.id, &machine, agent.as_str(), &prompt_sha256, since)
            .await?
        {
            let op_id = match self.begin(rid, KIND_START, &fp, Some(&existing.id)).await? {
                Ok(id) => id,
                Err(v) => return self.replay_start(v).await,
            };
            let result = StartResult::of(&existing, StartOutcome::Deduplicated, &op_id);
            let v = serde_json::to_value(&result).expect("serializes");
            self.finish(&op_id, OpState::Done, Some(&existing.id), &v)
                .await?;
            return Ok(result);
        }

        let session_id = random_id()[..12].to_owned();
        let record = SessionRecord {
            id: session_id.clone(),
            project_id: project.id.clone(),
            machine_id: machine.clone(),
            agent: agent.as_str().to_owned(),
            prompt_sha256,
            in_place: branch.is_none(),
            branch,
            worktree_path: None,
            workspace_id: None,
            pane_id: None,
            lifecycle: Lifecycle::Starting,
            agent_status: "unknown".into(),
            revision: 0,
            created_at: now,
            updated_at: now,
            agent_name: Some(agent_name(&session_id)),
            muted: !req.notify,
            hook_failed: false,
            error: None,
            start_commit: None,
            herdr_session: None,
            name,
            space: None,
            space_id: None,
        };
        let op_id = rid
            .map(str::to_owned)
            .unwrap_or_else(|| format!("op-{}", random_id()));
        let op = NewOperation {
            request_id: op_id.clone(),
            kind: KIND_START.into(),
            fingerprint: fp,
            session_id: Some(session_id.clone()),
        };
        if let Begin::Existing(op) = self.store.begin_start(op, record.clone(), now).await? {
            return self.replay_start(replay(op)?).await;
        }
        drop(guard);
        self.changed();
        self.audit(
            &caller.actor,
            Some(&session_id),
            "session_start",
            json!({
                "project_id": project.id, "machine_id": machine, "agent": agent.as_str(),
                "branch": record.branch, "notify": req.notify, "prompt": prompt,
                "backend": backend.map(StartBackend::as_str),
                "space_id": space,
                "place": place,
                "name": record.name,
                "operation_id": op_id,
            }),
        )
        .await?;

        let op = Op::StartSession {
            session_id: session_id.clone(),
            project_id: project.id.clone(),
            repo_path: repo.to_string_lossy().into_owned(),
            branch: record.branch.clone().unwrap_or_default(),
            agent,
            prompt: prompt.clone(),
            deny_patterns: project.deny_patterns.clone(),
            backend,
            space: space.map(str::to_owned),
            place: Some(place),
        };
        match self.runners.call(&machine, op, START_TIMEOUT).await {
            Ok(v) => {
                let str_field = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
                let s = self
                    .patch(
                        &session_id,
                        SessionPatch {
                            lifecycle: Some(Lifecycle::Running),
                            branch: str_field("branch"),
                            worktree_path: str_field("worktree_path"),
                            workspace_id: str_field("workspace_id"),
                            pane_id: str_field("pane_id"),
                            start_commit: str_field("start_commit"),
                            herdr_session: str_field("herdr_session"),
                            ..Default::default()
                        },
                    )
                    .await?
                    .unwrap_or(record);
                let result = StartResult::of(&s, StartOutcome::Started, &op_id);
                let v = serde_json::to_value(&result).expect("serializes");
                self.finish(&op_id, OpState::Done, Some(&session_id), &v)
                    .await?;
                self.set_unresolved(&machine, &session_id, false);
                Ok(result)
            }
            Err(e) if e.code == ErrorCode::OutcomeUnknown => {
                // A reconnect may already have reconciled it.
                if let Some(op) = self.store.get_operation(&op_id).await?
                    && matches!(op.state, OpState::Done | OpState::Failed)
                {
                    return self.replay_start(replay(op)?).await;
                }
                self.set_unresolved(&machine, &session_id, true);
                let still_starting = self
                    .store
                    .get_session(&session_id)
                    .await?
                    .is_some_and(|s| s.lifecycle == Lifecycle::Starting);
                if !still_starting {
                    self.set_unresolved(&machine, &session_id, false);
                }
                self.audit(
                    "hub",
                    Some(&session_id),
                    "start_outcome_unknown",
                    json!({ "operation_id": op_id, "message": e.message }),
                )
                .await?;
                Err(self
                    .settle_err(&op_id, Some(&session_id), &machine, e)
                    .await)
            }
            Err(e) => {
                let message = e.message.clone();
                self.patch(
                    &session_id,
                    SessionPatch {
                        lifecycle: Some(Lifecycle::Failed),
                        error: Some(format!("{}: {message}", code_str(e.code))),
                        ..Default::default()
                    },
                )
                .await?;
                // Never sent: the operation record is dropped so a retry can start afresh.
                Err(self
                    .settle_err(&op_id, Some(&session_id), &machine, e)
                    .await)
            }
        }
    }

    async fn replay_start(&self, v: Value) -> Result<StartResult, HubError> {
        let mut result: StartResult = serde_json::from_value(v)
            .map_err(|e| HubError::BadRequest(format!("recorded start is unreadable: {e}")))?;
        result.outcome = StartOutcome::Replayed;
        Ok(result)
    }

    // Prompts, reads and dialog answers.

    pub async fn prompt(
        self: &Arc<Self>,
        caller: &Caller,
        session_id: &str,
        text: &str,
        request_id: Option<&str>,
    ) -> Result<PromptResult, HubError> {
        self.prompt_with(caller, session_id, text, &[], request_id)
            .await
    }

    /// As `prompt`, with pictures `put_image` kept on the session's machine.
    pub async fn prompt_with(
        self: &Arc<Self>,
        caller: &Caller,
        session_id: &str,
        text: &str,
        images: &[String],
        request_id: Option<&str>,
    ) -> Result<PromptResult, HubError> {
        let mut args = json!({ "session_id": session_id, "text": text });
        if !images.is_empty() {
            args["images"] = json!(images);
        }
        let fp = fingerprint(&args);
        if let Some(v) = self.replayed(request_id, KIND_PROMPT, &fp).await? {
            return from_recorded(v);
        }
        let s = self.session(session_id).await?;
        if s.lifecycle != Lifecycle::Running {
            return Err(HubError::NotRunning {
                id: s.id,
                lifecycle: s.lifecycle,
            });
        }
        if text.trim().is_empty() {
            return Err(HubError::BadRequest("prompt is empty".into()));
        }
        self.can_take(&s.machine_id, images)?;
        let op_id = match self
            .begin(request_id, KIND_PROMPT, &fp, Some(session_id))
            .await?
        {
            Ok(id) => id,
            Err(v) => return from_recorded(v),
        };
        self.audit(
            &caller.actor,
            Some(session_id),
            "prompt",
            json!({ "text": text, "images": images.len(), "operation_id": op_id }),
        )
        .await?;
        let op = Op::Prompt {
            session_id: session_id.to_owned(),
            text: text.to_owned(),
            images: images.to_vec(),
        };
        let v = match self.runners.call(&s.machine_id, op, CALL_TIMEOUT).await {
            Ok(v) => v,
            Err(e) => {
                return Err(self
                    .settle_err(&op_id, Some(session_id), &s.machine_id, e)
                    .await);
            }
        };
        let agent_status = v
            .get("agent_status")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(status) = &agent_status {
            self.patch(
                session_id,
                SessionPatch {
                    agent_status: Some(status.clone()),
                    ..Default::default()
                },
            )
            .await?;
        }
        let result = PromptResult {
            session_id: session_id.to_owned(),
            agent_status,
        };
        let v = serde_json::to_value(&result).expect("serializes");
        self.finish(&op_id, OpState::Done, Some(session_id), &v)
            .await?;
        Ok(result)
    }

    /// The last `lines` of the agent's terminal, ANSI stripped by Herdr. Untrusted text. Reading
    /// past the screen scrolls a full-screen agent, so this is only for reads a person asks for.
    pub async fn read_history(&self, session_id: &str, lines: u32) -> Result<ReadResult, HubError> {
        let s = self.live_session(session_id).await?;
        let op = Op::Read {
            session_id: session_id.to_owned(),
            lines: lines.min(MAX_READ_LINES),
        };
        let v = self
            .runners
            .call(&s.machine_id, op, CALL_TIMEOUT)
            .await
            .map_err(|e| runner_error(&s.machine_id, e))?;
        Ok(ReadResult {
            text: v
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            revision: v.get("revision").and_then(Value::as_u64),
            truncated: v.get("truncated").and_then(Value::as_bool).unwrap_or(false),
            untrusted: true,
            ansi: None,
        })
    }

    /// Files the session changed since it started, with masked paths.
    pub async fn changes(&self, session_id: &str) -> Result<ChangesResult, HubError> {
        let s = self.session(session_id).await?;
        let op = Op::Changes {
            session_id: session_id.to_owned(),
        };
        let v = self
            .runners
            .call(&s.machine_id, op, CALL_TIMEOUT)
            .await
            .map_err(|e| runner_error(&s.machine_id, e))?;
        let mut r: ChangesResult = serde_json::from_value(v)
            .map_err(|e| HubError::BadRequest(format!("runner changes: {e}")))?;
        for f in &mut r.files {
            f.path = redact_str(&f.path);
        }
        Ok(r)
    }

    /// Every scope's ship buttons: `*` for all projects, then projects with their own list.
    pub async fn ship_buttons(&self) -> Result<Vec<(String, Vec<ShipButton>)>, HubError> {
        Ok(self.store.ship_buttons().await?)
    }

    /// Replaces one scope's ship buttons; an empty list removes a project's own list, so it
    /// shows the one for all projects again.
    pub async fn set_ship_buttons(
        &self,
        caller: &Caller,
        scope: &str,
        buttons: Vec<ShipButton>,
    ) -> Result<(), HubError> {
        if scope != "*" && !self.cfg.projects.iter().any(|p| p.id == scope) {
            return Err(HubError::BadRequest(format!("unknown project {scope}")));
        }
        if buttons.len() > MAX_SHIP_BUTTONS {
            return Err(HubError::BadRequest(format!(
                "at most {MAX_SHIP_BUTTONS} ship buttons"
            )));
        }
        let mut seen = HashSet::new();
        let mut clean = Vec::new();
        for b in buttons {
            let skill = b.skill.trim();
            // Claude Code's skills go by `/name`, Codex's by `$name`; a bare name is a `/` one.
            let skill = if skill.starts_with(['/', '$']) {
                skill.to_owned()
            } else {
                format!("/{skill}")
            };
            let label = b.label.trim().to_owned();
            if !valid_skill_name(&skill[1..]) {
                return Err(HubError::BadRequest(format!(
                    "{skill:?} is not a skill name"
                )));
            }
            if label.is_empty() || label.chars().count() > 40 || label.chars().any(char::is_control)
            {
                return Err(HubError::BadRequest(
                    "a label is 1 to 40 characters on one line".into(),
                ));
            }
            if seen.insert(skill.clone()) {
                clean.push(ShipButton {
                    skill,
                    label,
                    after_pr: b.after_pr,
                });
            }
        }
        let detail =
            json!({ "scope": scope, "skills": clean.iter().map(|b| &b.skill).collect::<Vec<_>>() });
        self.store.set_ship_buttons(scope, clean).await?;
        self.audit(&caller.actor, None, "ship_buttons_set", detail)
            .await
    }

    /// A page of one changed file's diff, masked. Read-only; sessions Switchboard started only.
    pub async fn diff(
        &self,
        session_id: &str,
        path: &str,
        from: u32,
    ) -> Result<FileDiff, HubError> {
        let s = self.session(session_id).await?;
        if secret_file(path) {
            return Ok(FileDiff::withheld(path));
        }
        if !self.runners.can(&s.machine_id, CAP_DIFF) {
            return Err(HubError::BadRequest(
                "this machine's runner is too old to show diffs; update Switchboard there".into(),
            ));
        }
        let op = Op::Diff {
            session_id: session_id.to_owned(),
            path: path.to_owned(),
            from,
        };
        let v = self
            .runners
            .call(&s.machine_id, op, CALL_TIMEOUT)
            .await
            .map_err(|e| runner_error(&s.machine_id, e))?;
        let mut d: FileDiff = serde_json::from_value(v)
            .map_err(|e| HubError::BadRequest(format!("runner diff: {e}")))?;
        d.mask();
        Ok(d)
    }

    /// A page of the session's conversation, from its agent's own log. Untrusted text, masked.
    /// With `after` and `wait_ms`, the runner first waits for the log to grow past `after`.
    pub async fn transcript(
        &self,
        session_id: &str,
        after: Option<u64>,
        before: Option<u64>,
        wait_ms: Option<u64>,
    ) -> Result<TranscriptPage, HubError> {
        let s = self.live_session(session_id).await?;
        let agent = s
            .agent_name
            .ok_or_else(|| HubError::BadRequest("this session has no agent name".into()))?;
        self.transcript_of(&s.machine_id, &agent, after, before, wait_ms)
            .await
    }

    /// The skills and commands the session's agent can run.
    pub async fn session_skills(&self, session_id: &str) -> Result<Vec<SkillInfo>, HubError> {
        let s = self.live_session(session_id).await?;
        let agent = s
            .agent_name
            .ok_or_else(|| HubError::BadRequest("this session has no agent name".into()))?;
        self.skills_of(&s.machine_id, &agent).await
    }

    /// The skills and commands an agent Switchboard didn't start can run.
    pub async fn agent_skills(
        &self,
        machine: &str,
        agent: &str,
    ) -> Result<Vec<SkillInfo>, HubError> {
        self.known_machine(machine)?;
        self.skills_of(machine, agent).await
    }

    async fn skills_of(&self, machine: &str, agent: &str) -> Result<Vec<SkillInfo>, HubError> {
        let op = Op::Skills {
            agent: agent.to_owned(),
        };
        let v = self
            .runners
            .call(machine, op, CALL_TIMEOUT)
            .await
            .map_err(|e| runner_error(machine, e))?;
        serde_json::from_value(v.get("skills").cloned().unwrap_or_default())
            .map_err(|e| HubError::BadRequest(format!("runner skills: {e}")))
    }

    /// As `transcript`, for an agent Switchboard didn't start.
    pub async fn agent_transcript(
        &self,
        machine: &str,
        agent: &str,
        after: Option<u64>,
        before: Option<u64>,
        wait_ms: Option<u64>,
    ) -> Result<TranscriptPage, HubError> {
        self.known_machine(machine)?;
        self.transcript_of(machine, agent, after, before, wait_ms)
            .await
    }

    async fn transcript_of(
        &self,
        machine: &str,
        agent: &str,
        after: Option<u64>,
        before: Option<u64>,
        wait_ms: Option<u64>,
    ) -> Result<TranscriptPage, HubError> {
        let op = Op::Transcript {
            agent: agent.to_owned(),
            after,
            before,
            wait_ms: wait_ms.map(|ms| ms.min(MAX_TRANSCRIPT_WAIT.as_millis() as u64)),
        };
        let v = self
            .runners
            .call(machine, op, CALL_TIMEOUT)
            .await
            .map_err(|e| runner_error(machine, e))?;
        let page: TranscriptPage = serde_json::from_value(v)
            .map_err(|e| HubError::BadRequest(format!("runner transcript: {e}")))?;
        Ok(redact_as(page))
    }

    /// The session agent's visible screen, which shows any dialog, and with `colours` the same
    /// screen with its colours. Untrusted text.
    pub async fn read_screen(
        &self,
        session_id: &str,
        colours: bool,
    ) -> Result<ReadResult, HubError> {
        let s = self.live_session(session_id).await?;
        let agent = s
            .agent_name
            .ok_or_else(|| HubError::BadRequest("this session has no agent name".into()))?;
        let Ok(_permit) = self.screen_reads.try_acquire() else {
            return Err(HubError::Busy);
        };
        let op = Op::ReadAgent {
            agent,
            lines: 0,
            visible: true,
            ansi: colours,
        };
        let v = self
            .runners
            .call(&s.machine_id, op, CALL_TIMEOUT)
            .await
            .map_err(|e| runner_error(&s.machine_id, e))?;
        Ok(screen_result(&v))
    }

    /// Answers the dialog on an agent's screen with one of its listed options, by keys. Like
    /// `decide`: any option but the deny needs the approve right (an app approve its device's
    /// signature), a request id replays the recorded outcome, and it is audited. The runner
    /// checks the option against a fresh read, and an answer that may have been sent is never
    /// retried.
    pub async fn answer(
        self: &Arc<Self>,
        caller: &Caller,
        req: &AnswerRequest,
        proof: Option<AnswerProof>,
    ) -> Result<AnswerResult, HubError> {
        self.known_machine(&req.machine_id)?;
        let approve = match &proof {
            Some(_) if caller.door != Door::App || !self.cfg.approve.app => {
                return Err(HubError::ApproveNotAllowed(caller.door.as_str()));
            }
            Some(_) => true,
            None => caller.door != Door::App && self.may_approve(caller),
        };
        let fp = fingerprint(&json!({
            "machine_id": req.machine_id, "agent": req.agent, "occurrence": req.occurrence,
            "option": req.option, "label_sha256": req.label_sha256,
        }));
        let rid = req.request_id.as_deref();
        if let Some(v) = self.replayed(rid, KIND_ANSWER, &fp).await? {
            let mut r: AnswerResult = from_recorded(v)?;
            r.replayed = true;
            return Ok(r);
        }
        let session_id = self
            .store
            .get_session_by_agent_name(&req.agent)
            .await?
            .filter(|s| s.machine_id == req.machine_id)
            .map(|s| s.id);
        let sid = session_id.as_deref();
        let op_id = match self.begin(rid, KIND_ANSWER, &fp, sid).await? {
            Ok(id) => id,
            Err(v) => {
                let mut r: AnswerResult = from_recorded(v)?;
                r.replayed = true;
                return Ok(r);
            }
        };
        if let Some(p) = proof
            && !self.store.use_answer_challenge(p, self.now()).await?
        {
            // Nothing was sent, so a retry with a fresh challenge may use the same request id.
            self.store.delete_operation(&op_id).await?;
            return Err(HubError::InvalidChallenge);
        }
        let detail = json!({
            "machine_id": req.machine_id, "agent": redact_str(&req.agent),
            "occurrence": req.occurrence, "option": req.option, "deny_only": !approve,
            "operation_id": op_id,
        });
        self.audit(&caller.actor, sid, "dialog_answer", detail.clone())
            .await?;
        let op = Op::Answer {
            agent: req.agent.clone(),
            occurrence: req.occurrence.clone(),
            option: req.option.clone(),
            label_sha256: req.label_sha256.clone(),
            deny_only: !approve,
        };
        let reply = match self.runners.call(&req.machine_id, op, CALL_TIMEOUT).await {
            Ok(v) => v,
            Err(e) => {
                let refused = e.code == ErrorCode::ApproveNotAllowed;
                let err = self.settle_err(&op_id, sid, &req.machine_id, e).await;
                return Err(if refused {
                    HubError::ApproveNotAllowed(caller.door.as_str())
                } else {
                    err
                });
            }
        };
        self.store
            .resolve_attention(
                &req.machine_id,
                &req.agent,
                Some(&req.occurrence),
                "answered",
                self.now(),
            )
            .await?;
        self.audit("hub", sid, "dialog_answered", detail).await?;
        let mut result = AnswerResult {
            outcome: "answered".into(),
            operation_id: op_id.clone(),
            replayed: false,
            next: None,
        };
        let v = serde_json::to_value(&result).expect("serializes");
        self.finish(&op_id, OpState::Done, sid, &v).await?;
        result.next = shown(&reply);
        Ok(result)
    }

    /// Shows the previous question of a group again on an agent's screen. It submits nothing, so
    /// it needs neither a signature nor the approve right; the runner checks it against a fresh
    /// read, and a repeat finds a different occurrence and does nothing.
    pub async fn dialog_back(
        &self,
        caller: &Caller,
        machine: &str,
        agent: &str,
        occurrence: &str,
    ) -> Result<Option<DialogView>, HubError> {
        self.known_machine(machine)?;
        let op = Op::Back {
            agent: agent.to_owned(),
            occurrence: occurrence.to_owned(),
        };
        let result = self.runners.call(machine, op, CALL_TIMEOUT).await;
        let outcome = match &result {
            Ok(_) => "moved".to_owned(),
            Err(e) => format!("{:?}", e.code),
        };
        let detail = json!({
            "machine_id": machine, "agent": redact_str(agent), "occurrence": occurrence,
            "outcome": outcome,
        });
        self.audit(&caller.actor, None, "dialog_back", detail)
            .await?;
        result
            .map(|reply| shown(&reply))
            .map_err(|e| runner_error(machine, e))
    }

    /// The dialog on an agent's screen, masked, and the occurrence the screen shows. It shares
    /// the apps' screen-read limit.
    pub async fn agent_dialog(&self, machine: &str, agent: &str) -> Result<AgentDialog, HubError> {
        self.known_machine(machine)?;
        let Ok(_permit) = self.screen_reads.try_acquire() else {
            return Err(HubError::Busy);
        };
        let op = Op::Dialog {
            agent: agent.to_owned(),
        };
        let v = self
            .runners
            .call(machine, op, CALL_TIMEOUT)
            .await
            .map_err(|e| runner_error(machine, e))?;
        let mut d: AgentDialog = serde_json::from_value(v)
            .map_err(|e| HubError::BadRequest(format!("runner dialog: {e}")))?;
        if let Some(view) = &mut d.dialog {
            remask(view);
        }
        Ok(d)
    }

    /// What a `waiting` push names, if it still shows: open only while unexpired and the
    /// agent's screen shows the same occurrence, so it never leads to a replacement agent.
    pub async fn attention(&self, id: &str) -> Result<AttentionView, HubError> {
        let a = self
            .store
            .get_attention(id)
            .await?
            .ok_or_else(|| HubError::UnknownAttention(id.to_owned()))?;
        let settle = |state: String, a: AttentionRecord, same_agent| AttentionView {
            state,
            record: a,
            dialog: None,
            same_agent,
        };
        if let Some(r) = a.resolution.clone() {
            let same = self.same_agent(&a).await;
            return Ok(settle(r, a, same));
        }
        if self.now() >= a.expires_at {
            self.resolve_one(&a, "expired").await?;
            let same = self.same_agent(&a).await;
            return Ok(settle("expired".into(), a, same));
        }
        let current = self.agent_dialog(&a.machine_id, &a.agent).await?;
        if current.occurrence != a.occurrence {
            self.resolve_one(&a, "gone").await?;
            let same = current.terminal_id.map(|t| t == a.terminal_id);
            return Ok(settle("gone".into(), a, same));
        }
        Ok(AttentionView {
            state: "open".into(),
            record: a,
            dialog: current.dialog,
            same_agent: Some(true),
        })
    }

    /// Whether the agent now under a waiting push's name is the process that asked.
    async fn same_agent(&self, a: &AttentionRecord) -> Option<bool> {
        match self.agent_dialog(&a.machine_id, &a.agent).await {
            Ok(d) => d.terminal_id.map(|t| t == a.terminal_id),
            Err(HubError::Runner(e)) if e.code == ErrorCode::NotFound => Some(false),
            Err(_) => None,
        }
    }

    async fn resolve_one(&self, a: &AttentionRecord, resolution: &str) -> Result<(), HubError> {
        self.store
            .resolve_attention(
                &a.machine_id,
                &a.agent,
                Some(&a.occurrence),
                resolution,
                self.now(),
            )
            .await?;
        Ok(())
    }

    // Any named agent, reached through its machine's runner. Agents Switchboard didn't create
    // have no hooks, so they never get approvals.

    fn known_machine(&self, machine: &str) -> Result<(), HubError> {
        match self.cfg.machine(machine) {
            Some(_) => Ok(()),
            None => Err(HubError::UnknownMachine(machine.to_owned())),
        }
    }

    /// Every named agent on `machine`, each with its session id if it is a Switchboard session.
    pub async fn agents(&self, machine: &str) -> Result<Vec<AgentSummary>, HubError> {
        self.known_machine(machine)?;
        let v = self
            .runners
            .call(machine, Op::Agents, CALL_TIMEOUT)
            .await
            .map_err(|e| runner_error(machine, e))?;
        serde_json::from_value(v)
            .map_err(|e| HubError::BadRequest(format!("runner agent list: {e}")))
    }

    /// A named agent's visible screen, which shows any dialog. Untrusted text.
    pub async fn read_agent(&self, machine: &str, agent: &str) -> Result<ReadResult, HubError> {
        self.read_agent_op(machine, agent, 0, true, false).await
    }

    /// A named agent's last `lines`. Untrusted text. As with `read_history`, only for reads a
    /// person asks for.
    pub async fn read_agent_history(
        &self,
        machine: &str,
        agent: &str,
        lines: u32,
    ) -> Result<ReadResult, HubError> {
        self.read_agent_op(machine, agent, lines, false, false)
            .await
    }

    /// A named agent's visible screen for the apps. It shares the screen-read limit, which
    /// WhatsApp's reads stay outside.
    pub async fn read_agent_screen(
        &self,
        machine: &str,
        agent: &str,
        colours: bool,
    ) -> Result<ReadResult, HubError> {
        self.known_machine(machine)?;
        let Ok(_permit) = self.screen_reads.try_acquire() else {
            return Err(HubError::Busy);
        };
        self.read_agent_op(machine, agent, 0, true, colours).await
    }

    /// With `colours`, the visible screen comes with its colours too.
    async fn read_agent_op(
        &self,
        machine: &str,
        agent: &str,
        lines: u32,
        visible: bool,
        colours: bool,
    ) -> Result<ReadResult, HubError> {
        self.known_machine(machine)?;
        let op = Op::ReadAgent {
            agent: agent.to_owned(),
            lines: lines.min(MAX_READ_LINES),
            visible,
            ansi: visible && colours,
        };
        let v = self
            .runners
            .call(machine, op, CALL_TIMEOUT)
            .await
            .map_err(|e| runner_error(machine, e))?;
        Ok(screen_result(&v))
    }

    /// Prompts an agent Switchboard didn't create; Herdr refuses while it sits at a dialog.
    pub async fn prompt_agent(
        &self,
        caller: &Caller,
        machine: &str,
        agent: &str,
        text: &str,
    ) -> Result<AgentPromptOutcome, HubError> {
        self.prompt_agent_with(caller, machine, agent, text, &[])
            .await
    }

    /// As `prompt_agent`, with pictures `put_image` kept on its machine.
    pub async fn prompt_agent_with(
        &self,
        caller: &Caller,
        machine: &str,
        agent: &str,
        text: &str,
        images: &[String],
    ) -> Result<AgentPromptOutcome, HubError> {
        self.known_machine(machine)?;
        if text.trim().is_empty() {
            return Err(HubError::BadRequest("prompt is empty".into()));
        }
        self.can_take(machine, images)?;
        self.audit(
            &caller.actor,
            None,
            "agent_prompt",
            json!({ "machine_id": machine, "agent": agent, "text": text, "images": images.len() }),
        )
        .await?;
        let op = Op::PromptAgent {
            agent: agent.to_owned(),
            text: text.to_owned(),
            images: images.to_vec(),
        };
        let v = self
            .runners
            .call(machine, op, CALL_TIMEOUT)
            .await
            .map_err(|e| runner_error(machine, e))?;
        serde_json::from_value(v).map_err(|e| HubError::BadRequest(format!("runner prompt: {e}")))
    }

    // Renames the owner asks for.

    /// Gives a session the owner's name for it, as "name it x" does at the start. It is the
    /// hub's own label, so it works whatever its machine is doing; in the Herdr app the
    /// session's tab is then renamed to match, on a best effort.
    pub async fn rename_session(
        self: &Arc<Self>,
        caller: &Caller,
        session_id: &str,
        name: &str,
    ) -> Result<SessionView, HubError> {
        let name = clean_name(name)?;
        let s = self.session(session_id).await?;
        if s.lifecycle == Lifecycle::Deleted {
            return Err(HubError::UnknownSession(s.id));
        }
        // Against what the lists show: other sessions' labels and other agents' names.
        let wanted = route::norm(&name);
        let taken = self.live().await?.into_iter().any(|l| {
            !matches!(&l.target, Target::Session { id, .. } if *id == s.id)
                && route::norm(l.target.label()) == wanted
        });
        if taken {
            return Err(HubError::NameTaken(format!(
                "something else already answers to {name:?}"
            )));
        }
        let renamed = self
            .store
            .rename_session(&s.id, &name)
            .await?
            .ok_or_else(|| HubError::UnknownSession(s.id.clone()))?;
        self.changed();
        self.audit(
            &caller.actor,
            Some(&s.id),
            "session_rename",
            json!({ "name": name, "was": s.name }),
        )
        .await?;
        let on_core = s.herdr_session.as_deref() == Some(crate::proto::CORE_SERVER);
        if on_core
            && s.lifecycle == Lifecycle::Running
            && self.runners.can(&s.machine_id, CAP_MANAGE)
        {
            let op = Op::RenameSessionTab {
                session_id: s.id.clone(),
                name: name.clone(),
            };
            // The hub's name stands whether or not the Mac's tab follows.
            if let Err(e) = self.runners.call(&s.machine_id, op, CALL_TIMEOUT).await {
                tracing::info!(session = %s.id, error = %e, "renaming the session's tab");
            }
        }
        self.view(renamed).await
    }

    /// Renames an agent Switchboard didn't start, where it runs: `agent.rename` in a Herdr
    /// terminal, its tab's name in the Herdr app. Its watch and mute settings follow. Returns
    /// its name as now listed.
    pub async fn rename_agent(
        &self,
        caller: &Caller,
        machine: &str,
        agent: &str,
        name: &str,
        request_id: Option<&str>,
    ) -> Result<String, HubError> {
        self.known_machine(machine)?;
        let name = clean_name(name)?;
        let fp = fingerprint(&json!({ "machine": machine, "agent": agent, "name": name }));
        if let Some(v) = self.replayed(request_id, KIND_RENAME_AGENT, &fp).await? {
            return renamed_to(v);
        }
        if self.store.get_session_by_agent_name(agent).await?.is_some() {
            return Err(HubError::BadRequest(format!(
                "{agent} is a Switchboard session; rename the session"
            )));
        }
        self.can_manage(machine)?;
        let op_id = match self.begin(request_id, KIND_RENAME_AGENT, &fp, None).await? {
            Ok(id) => id,
            Err(v) => return renamed_to(v),
        };
        self.audit(
            &caller.actor,
            None,
            "agent_rename",
            json!({ "machine_id": machine, "agent": agent, "name": name, "operation_id": op_id }),
        )
        .await?;
        let op = Op::RenameAgent {
            agent: agent.to_owned(),
            name: name.clone(),
        };
        let v = match self.runners.call(machine, op, CALL_TIMEOUT).await {
            Ok(v) => v,
            Err(e) => return Err(self.settle_err(&op_id, None, machine, e).await),
        };
        let listed = renamed_to(v.clone())?;
        if let Err(e) = self
            .store
            .rename_notify_agent(agent, &listed, self.now())
            .await
        {
            tracing::warn!(agent, error = %e, "moving a renamed agent's watch settings");
        }
        {
            let mut states = self.agent_states.lock().unwrap();
            if let Some(state) = states.remove(&(machine.to_owned(), agent.to_owned())) {
                states.insert((machine.to_owned(), listed.clone()), state);
            }
        }
        self.finish(&op_id, OpState::Done, None, &v).await?;
        self.list_changed().await;
        Ok(listed)
    }

    /// Closes an agent Switchboard didn't start, in the Herdr app: its terminal ends and its pane
    /// closes. Worktrees and branches are left alone. A Switchboard session is stopped instead.
    pub async fn close_agent(
        &self,
        caller: &Caller,
        machine: &str,
        agent: &str,
        request_id: Option<&str>,
    ) -> Result<(), HubError> {
        self.known_machine(machine)?;
        let fp = fingerprint(&json!({ "machine": machine, "agent": agent }));
        if let Some(v) = self.replayed(request_id, KIND_CLOSE_AGENT, &fp).await? {
            return closed(v);
        }
        if self.store.get_session_by_agent_name(agent).await?.is_some() {
            return Err(HubError::BadRequest(format!(
                "{agent} is a Switchboard session; stop the session"
            )));
        }
        if self.runners.readiness(machine) == Readiness::Offline {
            return Err(HubError::MachineOffline(machine.to_owned()));
        }
        if !self.runners.can(machine, CAP_CLOSE) {
            return Err(HubError::RunnerTooOld(machine.to_owned()));
        }
        let op_id = match self.begin(request_id, KIND_CLOSE_AGENT, &fp, None).await? {
            Ok(id) => id,
            Err(v) => return closed(v),
        };
        self.audit(
            &caller.actor,
            None,
            "agent_close",
            json!({ "machine_id": machine, "agent": agent, "operation_id": op_id }),
        )
        .await?;
        let op = Op::CloseAgent {
            agent: agent.to_owned(),
        };
        let v = match self.runners.call(machine, op, CALL_TIMEOUT).await {
            Ok(v) => v,
            Err(e) => return Err(self.settle_err(&op_id, None, machine, e).await),
        };
        self.finish(&op_id, OpState::Done, None, &v).await?;
        self.list_changed().await;
        Ok(())
    }

    /// Renames a Herdr app space or a Herdr workspace, by the id a listing gave.
    pub async fn rename_space(
        &self,
        caller: &Caller,
        machine: &str,
        herdr_session: Option<&str>,
        space_id: &str,
        name: &str,
        request_id: Option<&str>,
    ) -> Result<String, HubError> {
        self.known_machine(machine)?;
        let name = clean_name(name)?;
        if space_id.is_empty() || space_id.len() > 80 || space_id.contains('/') {
            return Err(HubError::BadRequest("not a space on that machine".into()));
        }
        let fp = fingerprint(&json!({
            "machine": machine, "herdr_session": herdr_session, "space": space_id, "name": name,
        }));
        if let Some(v) = self.replayed(request_id, KIND_RENAME_SPACE, &fp).await? {
            return renamed_to(v);
        }
        self.can_manage(machine)?;
        let op_id = match self.begin(request_id, KIND_RENAME_SPACE, &fp, None).await? {
            Ok(id) => id,
            Err(v) => return renamed_to(v),
        };
        self.audit(
            &caller.actor,
            None,
            "space_rename",
            json!({
                "machine_id": machine, "herdr_session": herdr_session, "space_id": space_id,
                "name": name, "operation_id": op_id,
            }),
        )
        .await?;
        let op = Op::RenameSpace {
            herdr_session: herdr_session.map(str::to_owned),
            space_id: space_id.to_owned(),
            name,
        };
        let v = match self.runners.call(machine, op, CALL_TIMEOUT).await {
            Ok(v) => v,
            Err(e) => return Err(self.settle_err(&op_id, None, machine, e).await),
        };
        let listed = renamed_to(v.clone())?;
        self.finish(&op_id, OpState::Done, None, &v).await?;
        self.list_changed().await;
        Ok(listed)
    }

    /// A rename on `machine` needs it connected, with a runner that knows how.
    fn can_manage(&self, machine: &str) -> Result<(), HubError> {
        if self.runners.readiness(machine) == Readiness::Offline {
            return Err(HubError::MachineOffline(machine.to_owned()));
        }
        if !self.runners.can(machine, CAP_MANAGE) {
            return Err(HubError::RunnerTooOld(machine.to_owned()));
        }
        Ok(())
    }

    // Routing, shared by every front door.

    /// Sessions that are starting or running, then named agents Switchboard didn't create.
    pub async fn live(&self) -> Result<Vec<Live>, HubError> {
        let sessions = self.list().await?;
        let projects = self.projects();
        let mut out = Vec::new();
        let mut session_agents = HashSet::new();
        for s in sessions
            .into_iter()
            .filter(|s| matches!(s.lifecycle, Lifecycle::Starting | Lifecycle::Running))
        {
            let label = route::label(&s.project_id, &s.id, s.name.as_deref());
            let mut names = vec![
                route::norm(&s.id),
                route::norm(&label),
                route::norm(&s.project_id),
            ];
            names.extend(s.branch.iter().chain(&s.agent_name).map(|n| route::norm(n)));
            if let Some(p) = projects.iter().find(|p| p.id == s.project_id) {
                names.extend(p.aliases.iter().map(|a| route::norm(a)));
            }
            session_agents.extend(s.agent_name.clone());
            out.push(Live {
                target: Target::Session {
                    id: s.id.clone(),
                    label,
                    machine: s.machine_id.clone(),
                    agent: s.agent_name.clone(),
                },
                names,
                status: s.agent_status.clone(),
                detail: match s.branch {
                    Some(b) => format!("{} · {b}", s.project_id),
                    None => s.project_id,
                },
                approvals: s
                    .pending_approvals
                    .iter()
                    .map(|a| (a.number.unwrap_or_default(), a.tool_name.clone()))
                    .collect(),
            });
        }
        // Unnamed agents are left to the app, which reaches them by pane.
        out.extend(
            self.outside_agents(&session_agents)
                .await
                .into_iter()
                .filter(|(_, a)| a.named())
                .map(|(machine, a)| Live {
                    target: Target::Agent {
                        machine,
                        name: a.name.clone(),
                    },
                    names: vec![route::norm(&a.name)],
                    status: a.agent_status,
                    detail: "not started by Switchboard".into(),
                    approvals: vec![],
                }),
        );
        Ok(out)
    }

    /// Agents on every connected machine that aren't one of `session_agents`, with their
    /// machine. Each listing is recorded so agents that end can still be shown; a machine that
    /// can't be listed is skipped.
    pub async fn outside_agents(
        &self,
        session_agents: &HashSet<String>,
    ) -> Vec<(String, AgentSummary)> {
        let mut out = Vec::new();
        for m in self.machines().into_iter().filter(|m| m.connected) {
            match self.agents(&m.id).await {
                Ok(agents) => {
                    self.record_session_spaces(&m.id, &agents).await;
                    self.note_states(&m.id, &agents).await;
                    let agents: Vec<_> = agents
                        .into_iter()
                        .filter(|a| a.session_id.is_none() && !session_agents.contains(&a.name))
                        .collect();
                    let seen = agents
                        .iter()
                        .map(|a| SeenAgent {
                            herdr_session: a.herdr_session.clone(),
                            pane_id: a.pane_id.clone(),
                            kind: a.kind.clone(),
                            name: a.name.clone(),
                            title: a.title.clone(),
                            space: a.space.clone(),
                        })
                        .collect();
                    if let Err(e) = self.store.record_agents(&m.id, seen, self.now()).await {
                        tracing::warn!(machine = %m.id, error = %e, "recording agents");
                    }
                    out.extend(agents.into_iter().map(|a| (m.id.clone(), a)));
                }
                Err(e) => tracing::warn!(machine = %m.id, error = %e, "listing agents"),
            }
        }
        out
    }

    /// Keeps each listed session agent's space on its session, so the phone can file it there.
    async fn record_session_spaces(&self, machine: &str, agents: &[AgentSummary]) {
        let mut changed = false;
        for a in agents {
            let (Some(id), Some(space)) = (&a.session_id, &a.space) else {
                continue;
            };
            match self
                .store
                .set_session_space(machine, id, &redact_str(space), a.space_id.as_deref())
                .await
            {
                Ok(c) => changed |= c,
                Err(e) => tracing::warn!(session = %id, error = %e, "recording a session's space"),
            }
        }
        if changed {
            self.changed();
        }
    }

    /// Every agent's last line on the connected machines whose runner advertises activity,
    /// asked in parallel, with the machines that answered. An older runner is never asked, since
    /// it can't decode the op and would never reply.
    pub async fn activity(&self) -> (Vec<(String, AgentActivity)>, Vec<String>) {
        let machines: Vec<String> = self
            .machines()
            .into_iter()
            .filter(|m| m.connected && self.runners.can(&m.id, CAP_ACTIVITY))
            .map(|m| m.id)
            .collect();
        let calls = machines.into_iter().map(|m| async move {
            let call = self.runners.call(&m, Op::Activity, ACTIVITY_TIMEOUT);
            match tokio::time::timeout(ACTIVITY_TIMEOUT, call).await {
                Ok(Ok(v)) => match serde_json::from_value::<Vec<AgentActivity>>(v) {
                    Ok(list) => Some((m, list)),
                    Err(e) => {
                        tracing::warn!(machine = %m, error = %e, "runner activity");
                        None
                    }
                },
                Ok(Err(e)) => {
                    tracing::debug!(machine = %m, error = %e, "runner activity");
                    None
                }
                Err(_) => {
                    tracing::debug!(machine = %m, "runner activity timed out");
                    None
                }
            }
        });
        let mut entries = Vec::new();
        let mut answered = Vec::new();
        for (m, list) in futures_util::future::join_all(calls)
            .await
            .into_iter()
            .flatten()
        {
            entries.extend(list.into_iter().map(|a| (m.clone(), a)));
            answered.push(m);
        }
        (entries, answered)
    }

    /// Every agent on the connected machines as the lock-screen board needs it, names masked. A
    /// session's undecided approval and a recorded dialog both count as needing the owner.
    pub async fn live_inputs(&self) -> Result<Vec<crate::live::Seen>, HubError> {
        let now = self.now();
        let mut asked: HashMap<(String, String), i64> = HashMap::new();
        let sessions = self.list().await?;
        // A session goes by its label, as the app shows it.
        let labels: HashMap<String, String> = sessions
            .iter()
            .map(|s| {
                (
                    s.id.clone(),
                    route::label(&s.project_id, &s.id, s.name.as_deref()),
                )
            })
            .collect();
        for s in sessions {
            let (Some(agent), Some(first)) = (
                s.agent_name.clone(),
                s.pending_approvals.iter().map(|a| a.created_at).min(),
            ) else {
                continue;
            };
            asked.insert((s.machine_id.clone(), agent), first);
        }
        for (machine, agent, at) in self.store.open_attention(now).await? {
            let e = asked.entry((machine, agent)).or_insert(at);
            *e = (*e).min(at);
        }
        let mut out = Vec::new();
        for m in self.machines().into_iter().filter(|m| m.connected) {
            let agents = match self.agents(&m.id).await {
                Ok(a) => a,
                Err(e) => {
                    tracing::debug!(machine = %m.id, error = %e, "listing agents for the board");
                    continue;
                }
            };
            out.extend(agents.into_iter().map(|a| {
                crate::live::Seen {
                    needs_you_since: asked
                        .get(&(m.id.clone(), a.name.clone()))
                        .map(|ms| ms / 1000),
                    label: redact_str(
                        &a.session_id
                            .as_ref()
                            .and_then(|id| labels.get(id).cloned())
                            .unwrap_or_else(|| {
                                crate::live::agent_label(
                                    &a.name,
                                    a.title.as_deref(),
                                    a.kind.as_deref(),
                                )
                            }),
                    ),
                    machine: m.id.clone(),
                    name: redact_str(&a.name),
                    space: a.space.as_deref().map(redact_str),
                    status: a.agent_status,
                    error: a.error,
                }
            }));
        }
        Ok(out)
    }

    /// The lock-screen board, masked: built at most every few seconds however many ask.
    pub async fn board(&self) -> Result<crate::live::Board, HubError> {
        let mut g = self.board.lock().await;
        let now = self.now() / 1000;
        if let Some(b) = g.1.as_ref().filter(|b| now - b.at < BOARD_FRESH_SECS) {
            return Ok(b.clone());
        }
        let inputs = self.live_inputs().await?;
        let b = g.0.observe(now, &inputs);
        g.1 = Some(b.clone());
        Ok(b)
    }

    /// Agents Switchboard didn't start, on every connected machine.
    pub async fn herdr_agents(&self) -> Result<Vec<(String, AgentSummary)>, HubError> {
        let running = self
            .list()
            .await?
            .into_iter()
            .filter(|s| matches!(s.lifecycle, Lifecycle::Starting | Lifecycle::Running))
            .filter_map(|s| s.agent_name)
            .collect();
        Ok(self.outside_agents(&running).await)
    }

    /// Agents Switchboard didn't start that ended in the last day, latest first.
    pub async fn ended_agents(&self) -> Result<Vec<SeenAgentRecord>, HubError> {
        Ok(self
            .store
            .ended_agents(self.now() - ENDED_WINDOW_MS)
            .await?)
    }

    /// Lists every machine's agents now and then, so one that starts and ends while no one is
    /// looking is still recorded.
    pub fn spawn_agent_watch(self: &Arc<Self>) -> JoinHandle<()> {
        let svc = self.clone();
        tokio::spawn(async move {
            let start = tokio::time::Instant::now() + AGENT_WATCH_INTERVAL;
            let mut tick = tokio::time::interval_at(start, AGENT_WATCH_INTERVAL);
            loop {
                tick.tick().await;
                if let Err(e) = svc.herdr_agents().await {
                    tracing::warn!(error = %e, "watching agents");
                }
            }
        })
    }

    /// Where a message goes. A named project starts a session there; `new <project> <prompt>`
    /// does so explicitly; `use <x>` picks something running; anything else goes to `current`.
    pub async fn route(&self, text: &str, current: Option<&Target>) -> Result<Route, HubError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(HubError::BadRequest("the message is empty".into()));
        }
        if let Some((reuse, said)) = route::parse_use(text) {
            let target = match reuse {
                Reuse::This => match current {
                    Some(t) => t.clone(),
                    None => {
                        return Ok(Route::Refuse(
                            "No session is current yet. Pick one first.".into(),
                        ));
                    }
                },
                Reuse::Named(x) => {
                    let mut hits = route::match_target(&x, &self.live().await?);
                    match hits.len() {
                        0 => {
                            return Ok(Route::Refuse(format!("Nothing running matches {x}.")));
                        }
                        1 => hits.remove(0),
                        _ => {
                            return Ok(Route::ChooseTarget {
                                options: hits,
                                text: said,
                            });
                        }
                    }
                }
            };
            return Ok(match said {
                Some(text) => Route::Send { target, text },
                None => Route::Select(target),
            });
        }
        let projects = self.projects();
        let all = || projects.iter().map(|p| p.id.clone()).collect::<Vec<_>>();
        if let Some((project, prompt)) = route::parse_new(text) {
            return Ok(match route::project_by_name(&project, &projects) {
                Some(p) => self.start_route(&p.id, &prompt),
                None => self.choose_project(
                    all(),
                    &prompt,
                    &format!("{project} isn't a project I know. Which one?"),
                ),
            });
        }
        Ok(match route::projects_named(text, &projects).as_slice() {
            [one] => self.start_route(one, text),
            [] => match current {
                Some(t) => Route::Send {
                    target: t.clone(),
                    text: text.to_owned(),
                },
                None => self.choose_project(
                    all(),
                    text,
                    "Which project should this start in? It names none I know, and no session is current.",
                ),
            },
            several => self.choose_project(
                several.to_vec(),
                text,
                "That names more than one project. Which one should this start in?",
            ),
        })
    }

    /// A start in `project`, on the one machine the prompt names, if it names any.
    pub fn start_route(&self, project: &str, prompt: &str) -> Route {
        match self.machine_named(prompt) {
            Ok(machine_id) => Route::Start {
                project_id: project.to_owned(),
                machine_id,
                prompt: prompt.to_owned(),
            },
            Err(why) => Route::Refuse(why),
        }
    }

    pub fn choose_project(&self, options: Vec<String>, prompt: &str, question: &str) -> Route {
        if options.is_empty() {
            return Route::Refuse("There are no projects in hub.toml yet.".into());
        }
        Route::ChooseProject {
            question: question.to_owned(),
            options,
            prompt: prompt.to_owned(),
            machine_id: self.machine_named(prompt).ok().flatten(),
        }
    }

    /// A configured machine named in the text, or `None` for the hub's default.
    fn machine_named(&self, text: &str) -> Result<Option<String>, String> {
        let ids: Vec<String> = self.cfg.machines.iter().map(|m| m.id.clone()).collect();
        match route::machines_named(text, &ids).as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(one.clone())),
            several => Err(format!(
                "That names more than one machine ({}), so I didn't start anything. Name one.",
                several.join(", ")
            )),
        }
    }

    // Approvals.

    /// Decides the approval with this short number. A used or expired number returns its
    /// recorded outcome; nothing is sent again.
    pub async fn decide_number(
        self: &Arc<Self>,
        caller: &Caller,
        number: i64,
        allow: bool,
    ) -> Result<DecideResult, HubError> {
        let a = self
            .store
            .get_approval_by_number(number)
            .await?
            .ok_or_else(|| HubError::UnknownApproval(number.to_string()))?;
        self.decide(caller, &a.session_id, &a.id, allow, None).await
    }

    pub async fn decide(
        self: &Arc<Self>,
        caller: &Caller,
        session_id: &str,
        approval_id: &str,
        allow: bool,
        request_id: Option<&str>,
    ) -> Result<DecideResult, HubError> {
        if allow && !self.may_approve(caller) {
            return Err(HubError::ApproveNotAllowed(caller.door.as_str()));
        }
        self.decide_with(
            caller,
            session_id,
            approval_id,
            allow,
            &[],
            request_id,
            None,
        )
        .await
    }

    /// Allows a question with the chosen option ids, or a plan; see `agents::claude::answers`.
    pub async fn decide_choices(
        self: &Arc<Self>,
        caller: &Caller,
        session_id: &str,
        approval_id: &str,
        choices: &[String],
        request_id: Option<&str>,
    ) -> Result<DecideResult, HubError> {
        if !self.may_approve(caller) {
            return Err(HubError::ApproveNotAllowed(caller.door.as_str()));
        }
        self.decide_with(
            caller,
            session_id,
            approval_id,
            true,
            choices,
            request_id,
            None,
        )
        .await
    }

    /// An app approval with a verified device signature. The decision uses the signed nonce in
    /// the same transaction, so a replayed or revoked one records nothing.
    pub async fn decide_signed(
        self: &Arc<Self>,
        caller: &Caller,
        session_id: &str,
        approval_id: &str,
        proof: ApprovalProof,
        choices: &[String],
        request_id: Option<&str>,
    ) -> Result<DecideResult, HubError> {
        if caller.door != Door::App || !self.cfg.approve.app {
            return Err(HubError::ApproveNotAllowed(caller.door.as_str()));
        }
        self.decide_with(
            caller,
            session_id,
            approval_id,
            true,
            choices,
            request_id,
            Some(proof),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn decide_with(
        self: &Arc<Self>,
        caller: &Caller,
        session_id: &str,
        approval_id: &str,
        allow: bool,
        choices: &[String],
        request_id: Option<&str>,
        proof: Option<ApprovalProof>,
    ) -> Result<DecideResult, HubError> {
        let choices = if allow { choices } else { &[] };
        let mut args = json!({
            "session_id": session_id, "approval_id": approval_id, "allow": allow,
        });
        if !choices.is_empty() {
            args["choices"] = json!(choices);
        }
        let fp = fingerprint(&args);
        if let Some(v) = self.replayed(request_id, KIND_DECIDE, &fp).await? {
            let mut r: DecideResult = from_recorded(v)?;
            r.replayed = true;
            return Ok(r);
        }
        let s = self.session(session_id).await?;
        let approval = self
            .store
            .get_approval(approval_id)
            .await?
            .filter(|a| a.session_id == session_id)
            .ok_or_else(|| HubError::UnknownApproval(approval_id.to_owned()))?;
        // The masked input has the same shape as the raw one the runner answers from.
        let labels = if allow {
            answers::chosen_labels(&approval.tool_name, &approval.tool_input, choices)
                .map_err(HubError::BadRequest)?
        } else {
            Vec::new()
        };
        let op_id = match self
            .begin(request_id, KIND_DECIDE, &fp, Some(session_id))
            .await?
        {
            Ok(id) => id,
            Err(v) => {
                let mut r: DecideResult = from_recorded(v)?;
                r.replayed = true;
                return Ok(r);
            }
        };
        let decision = if allow {
            Decision::Allow
        } else {
            Decision::Deny
        };
        let reason = format!(
            "{} by {}",
            if allow { "approved" } else { "denied" },
            caller.actor
        );
        let outcome = self
            .store
            .decide_approval_proved(approval_id, decision, Some(&reason), self.now(), proof)
            .await?;
        let result = match outcome {
            DecideOutcome::NotFound => {
                return Err(HubError::UnknownApproval(approval_id.to_owned()));
            }
            DecideOutcome::BadProof => {
                // Nothing was decided, so a retry with a fresh challenge may use the same request id.
                self.store.delete_operation(&op_id).await?;
                return Err(HubError::InvalidChallenge);
            }
            DecideOutcome::AlreadyDecided { .. } => {
                DecideResult::of(&approval_now(self, approval_id).await?, true)
            }
            DecideOutcome::Expired => {
                self.audit(
                    "hub",
                    Some(session_id),
                    "approval_expired",
                    json!({ "approval_id": approval_id, "tool_name": approval.tool_name }),
                )
                .await?;
                self.notify_next(&approval).await?;
                let a = self
                    .deliver(&s.machine_id, session_id, approval_id, false, &[])
                    .await?;
                DecideResult::of(&a, false)
            }
            DecideOutcome::Applied(d) => {
                self.audit(
                    &caller.actor,
                    Some(session_id),
                    "decision",
                    json!({
                        "approval_id": approval_id, "tool_name": approval.tool_name,
                        "tool_input": approval.tool_input, "decision": d.as_str(),
                        "answers": labels,
                    }),
                )
                .await?;
                self.notify_next(&approval).await?;
                let allowed = d == Decision::Allow;
                let a = self
                    .deliver(
                        &s.machine_id,
                        session_id,
                        approval_id,
                        allowed,
                        if allowed { choices } else { &[] },
                    )
                    .await?;
                DecideResult::of(&a, false)
            }
        };
        self.patch(session_id, SessionPatch::default()).await?;
        let v = serde_json::to_value(&result).expect("serializes");
        self.finish(&op_id, OpState::Done, Some(session_id), &v)
            .await?;
        Ok(result)
    }

    /// Notifies the session's next open approval once `closed`, the one that notified, closes.
    async fn notify_next(&self, closed: &ApprovalRecord) -> Result<(), HubError> {
        let Some(number) = closed.number else {
            return Ok(());
        };
        let next = self
            .store
            .notify_next_approval(&closed.session_id, number, self.now())
            .await?;
        if let Some(a) = next {
            let _ = self.events.send(HubEvent::ApprovalRequested {
                session_id: a.session_id,
                approval: ApprovalView {
                    number: a.number,
                    tool_name: redact_str(&a.tool_name),
                    tool_input: a.tool_input,
                    id: a.id,
                    created_at: a.created_at,
                    deadline: a.deadline,
                },
            });
        }
        Ok(())
    }

    /// Hands a recorded decision to the runner and records what became of it.
    async fn deliver(
        &self,
        machine: &str,
        session_id: &str,
        approval_id: &str,
        allow: bool,
        choices: &[String],
    ) -> Result<ApprovalRecord, HubError> {
        let op = Op::Decide {
            session_id: session_id.to_owned(),
            approval_id: approval_id.to_owned(),
            allow,
            choices: choices.to_vec(),
        };
        let delivery = match self.runners.call(machine, op, CALL_TIMEOUT).await {
            Ok(_) => Delivery::Delivered,
            Err(e) if e.code == ErrorCode::OutcomeUnknown => Delivery::Unknown,
            Err(e) => {
                if allow {
                    self.audit(
                        "hub",
                        Some(session_id),
                        "approval_not_delivered",
                        json!({ "approval_id": approval_id, "error": e.message }),
                    )
                    .await?;
                }
                Delivery::NotDelivered
            }
        };
        self.store
            .settle_delivery(approval_id, delivery)
            .await?
            .ok_or_else(|| HubError::UnknownApproval(approval_id.to_owned()))
    }

    /// Sends a recorded deny in the background; the runner denies on its own deadline anyway.
    fn deliver_deny_later(self: &Arc<Self>, machine: &str, a: &ApprovalRecord) {
        let (svc, machine, session_id, id) = (
            self.clone(),
            machine.to_owned(),
            a.session_id.clone(),
            a.id.clone(),
        );
        tokio::spawn(async move {
            if let Err(e) = svc.deliver(&machine, &session_id, &id, false, &[]).await {
                tracing::warn!(error = %e, approval_id = %id, "delivering a deny");
            }
        });
    }

    async fn audit_denied(&self, actor: &str, a: &ApprovalRecord) -> Result<(), HubError> {
        self.audit(
            actor,
            Some(&a.session_id),
            "approval_denied",
            json!({ "approval_id": a.id, "tool_name": a.tool_name, "reason": a.reason }),
        )
        .await?;
        self.patch(&a.session_id, SessionPatch::default()).await?;
        Ok(())
    }

    /// Denies approvals past their deadline. The background sweeper calls this every second.
    pub async fn sweep(self: &Arc<Self>) -> Result<usize, HubError> {
        let now = self.now();
        // A read first, so an idle hub takes no write lock; a failed read sweeps anyway.
        match self.store.next_deadline().await {
            Ok(Some(deadline)) if deadline <= now => {}
            Ok(_) => return Ok(0),
            Err(e) => tracing::warn!(error = %e, "reading the next approval deadline"),
        }
        let expired = self.store.expire_approvals(now).await?;
        for a in &expired {
            self.audit_denied("hub", a).await?;
            self.notify_next(a).await?;
            if let Some(s) = self.store.get_session(&a.session_id).await? {
                self.deliver_deny_later(&s.machine_id, a);
            }
        }
        Ok(expired.len())
    }

    pub fn spawn_sweeper(self: &Arc<Self>) -> JoinHandle<()> {
        let svc = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(SWEEP_INTERVAL);
            loop {
                tick.tick().await;
                if let Err(e) = svc.sweep().await {
                    tracing::warn!(error = %e, "approval sweep failed");
                }
            }
        })
    }

    // Stop.

    pub async fn stop(
        self: &Arc<Self>,
        caller: &Caller,
        session_id: &str,
        remove_worktree_if_clean: bool,
    ) -> Result<StopResult, HubError> {
        let s = self.session(session_id).await?;
        match s.lifecycle {
            Lifecycle::Stopped => {
                return Ok(StopResult {
                    session_id: s.id,
                    worktree_removed: false,
                    kept_because: None,
                    branch: s.branch,
                    already_stopped: true,
                });
            }
            Lifecycle::Starting => {
                return Err(HubError::NotRunning {
                    id: s.id,
                    lifecycle: s.lifecycle,
                });
            }
            _ => {}
        }
        if self.runners.readiness(&s.machine_id) == Readiness::Offline {
            return Err(HubError::MachineOffline(s.machine_id));
        }
        let fp = fingerprint(&json!({ "remove_worktree_if_clean": remove_worktree_if_clean }));
        let op_id = match self.begin(None, KIND_STOP, &fp, Some(session_id)).await? {
            Ok(id) => id,
            Err(v) => return from_recorded(v),
        };
        for a in self
            .store
            .deny_pending(session_id, "stopped", self.now())
            .await?
        {
            self.audit_denied(&caller.actor, &a).await?;
        }
        self.patch(
            session_id,
            SessionPatch {
                lifecycle: Some(Lifecycle::Stopping),
                ..Default::default()
            },
        )
        .await?;
        self.audit(
            &caller.actor,
            Some(session_id),
            "stop",
            json!({ "remove_worktree_if_clean": remove_worktree_if_clean, "operation_id": op_id }),
        )
        .await?;
        let op = Op::Stop {
            session_id: session_id.to_owned(),
            remove_worktree_if_clean,
        };
        let v = match self.runners.call(&s.machine_id, op, STOP_TIMEOUT).await {
            Ok(v) => v,
            // The runner no longer has it, so it is already stopped there.
            Err(e) if e.code == ErrorCode::NotFound => json!({ "worktree_removed": false }),
            Err(e) if e.code == ErrorCode::RunnerDisconnected => {
                self.patch(
                    session_id,
                    SessionPatch {
                        lifecycle: Some(s.lifecycle),
                        ..Default::default()
                    },
                )
                .await?;
                return Err(self
                    .settle_err(&op_id, Some(session_id), &s.machine_id, e)
                    .await);
            }
            Err(e) => {
                if e.code != ErrorCode::OutcomeUnknown {
                    self.patch(
                        session_id,
                        SessionPatch {
                            error: Some(format!("stop failed: {}", e.message)),
                            ..Default::default()
                        },
                    )
                    .await?;
                }
                return Err(self
                    .settle_err(&op_id, Some(session_id), &s.machine_id, e)
                    .await);
            }
        };
        self.patch(
            session_id,
            SessionPatch {
                lifecycle: Some(Lifecycle::Stopped),
                ..Default::default()
            },
        )
        .await?;
        let result = StopResult {
            session_id: session_id.to_owned(),
            worktree_removed: v
                .get("worktree_removed")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            kept_because: v
                .get("kept_because")
                .and_then(Value::as_str)
                .map(str::to_owned),
            branch: s.branch,
            already_stopped: false,
        };
        let v = serde_json::to_value(&result).expect("serializes");
        self.finish(&op_id, OpState::Done, Some(session_id), &v)
            .await?;
        Ok(result)
    }

    // Delete.

    /// Stops the session if it's running, removes its worktree only if clean and merged, and
    /// deletes its Herdr session. It then drops out of the list; its record stays for the audit.
    pub async fn delete(
        self: &Arc<Self>,
        caller: &Caller,
        session_id: &str,
    ) -> Result<DeleteResult, HubError> {
        let s = self.session(session_id).await?;
        match s.lifecycle {
            Lifecycle::Deleted => {
                return Ok(DeleteResult {
                    session_id: s.id,
                    worktree_removed: false,
                    kept_because: None,
                    branch: s.branch,
                    already_deleted: true,
                });
            }
            Lifecycle::Starting => {
                return Err(HubError::NotRunning {
                    id: s.id,
                    lifecycle: s.lifecycle,
                });
            }
            _ => {}
        }
        if self.runners.readiness(&s.machine_id) == Readiness::Offline {
            return Err(HubError::MachineOffline(s.machine_id));
        }
        let op_id = match self
            .begin(
                None,
                KIND_DELETE,
                &fingerprint(&json!({})),
                Some(session_id),
            )
            .await?
        {
            Ok(id) => id,
            Err(v) => return from_recorded(v),
        };
        for a in self
            .store
            .deny_pending(session_id, "deleted", self.now())
            .await?
        {
            self.audit_denied(&caller.actor, &a).await?;
        }
        if s.lifecycle == Lifecycle::Running {
            self.patch(
                session_id,
                SessionPatch {
                    lifecycle: Some(Lifecycle::Stopping),
                    ..Default::default()
                },
            )
            .await?;
        }
        self.audit(
            &caller.actor,
            Some(session_id),
            "delete",
            json!({ "operation_id": op_id }),
        )
        .await?;
        let repo_path = self
            .cfg
            .projects
            .iter()
            .find(|p| p.id == s.project_id)
            .and_then(|p| p.repos.get(&s.machine_id))
            .map(|r| r.to_string_lossy().into_owned());
        let op = Op::Delete {
            session_id: session_id.to_owned(),
            herdr_session: s.herdr_session.clone(),
            repo_path,
            // A folder that was there before the session is never the runner's to remove.
            worktree_path: s.worktree_path.clone().filter(|_| !s.in_place),
            branch: s.branch.clone(),
        };
        let v = match self.runners.call(&s.machine_id, op, STOP_TIMEOUT).await {
            Ok(v) => v,
            Err(e) => {
                if e.code != ErrorCode::OutcomeUnknown {
                    self.patch(
                        session_id,
                        SessionPatch {
                            lifecycle: Some(s.lifecycle),
                            error: Some(format!("delete failed: {}", e.message)),
                            ..Default::default()
                        },
                    )
                    .await?;
                }
                return Err(self
                    .settle_err(&op_id, Some(session_id), &s.machine_id, e)
                    .await);
            }
        };
        self.patch(
            session_id,
            SessionPatch {
                lifecycle: Some(Lifecycle::Deleted),
                ..Default::default()
            },
        )
        .await?;
        let result = DeleteResult {
            session_id: session_id.to_owned(),
            worktree_removed: v
                .get("worktree_removed")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            kept_because: v
                .get("kept_because")
                .and_then(Value::as_str)
                .map(str::to_owned),
            branch: s.branch,
            already_deleted: false,
        };
        let v = serde_json::to_value(&result).expect("serializes");
        self.finish(&op_id, OpState::Done, Some(session_id), &v)
            .await?;
        Ok(result)
    }

    // Reading sessions.

    async fn view(&self, s: SessionRecord) -> Result<SessionView, HubError> {
        let mute_all = self.store.notify_settings().await?.mute_all;
        let pending = self.store.pending_approvals(&s.id).await?;
        Ok(SessionView {
            machine: self.runners.readiness(&s.machine_id),
            notifies: !s.muted && !mute_all,
            pending_approvals: pending
                .into_iter()
                .map(|a| ApprovalView {
                    number: a.number,
                    id: a.id,
                    tool_name: a.tool_name,
                    tool_input: a.tool_input,
                    created_at: a.created_at,
                    deadline: a.deadline,
                })
                .collect(),
            id: s.id,
            project_id: s.project_id,
            machine_id: s.machine_id,
            agent: s.agent,
            agent_name: s.agent_name,
            branch: s.branch,
            worktree_path: s.worktree_path,
            lifecycle: s.lifecycle,
            agent_status: s.agent_status,
            hook_failed: s.hook_failed,
            error: s.error,
            revision: s.revision,
            created_at: s.created_at,
            updated_at: s.updated_at,
            muted: s.muted,
            start_commit: s.start_commit,
            herdr_session: s.herdr_session,
            name: s.name,
            space: s.space,
            space_id: s.space_id,
            in_place: s.in_place,
        })
    }

    /// The session's state. With `after_revision`, waits up to `wait` (capped at 25 s) for a newer one.
    pub async fn get(
        &self,
        session_id: &str,
        after_revision: Option<i64>,
        wait: Duration,
    ) -> Result<SessionView, HubError> {
        let mut changes = self.changes.subscribe();
        let deadline = Instant::now() + wait.min(MAX_WAIT);
        loop {
            let s = self.session(session_id).await?;
            if after_revision.is_none_or(|r| s.revision > r) || Instant::now() >= deadline {
                return self.view(s).await;
            }
            if !matches!(
                tokio::time::timeout_at(deadline, changes.changed()).await,
                Ok(Ok(()))
            ) {
                return self.view(self.session(session_id).await?).await;
            }
        }
    }

    pub async fn session_by_agent(&self, agent: &str) -> Result<Option<SessionView>, HubError> {
        match self.store.get_session_by_agent_name(agent).await? {
            Some(s) => Ok(Some(self.view(s).await?)),
            None => Ok(None),
        }
    }

    /// Every session but deleted ones, which stay readable by id.
    pub async fn list(&self) -> Result<Vec<SessionView>, HubError> {
        let mut out = Vec::new();
        for s in self.store.list_sessions().await? {
            if s.lifecycle != Lifecycle::Deleted {
                out.push(self.view(s).await?);
            }
        }
        Ok(out)
    }

    /// Every session. With `after_revision`, waits up to `wait` (capped at 25 s) for a newer list.
    pub async fn list_wait(
        &self,
        after_revision: Option<i64>,
        wait: Duration,
    ) -> Result<SessionList, HubError> {
        let mut changes = self.changes.subscribe();
        let deadline = Instant::now() + wait.min(MAX_WAIT);
        loop {
            // Read the revision first, so a change during the read shows up as a newer one.
            let revision = self.store.revision().await?;
            if after_revision.is_none_or(|r| revision > r) || Instant::now() >= deadline {
                return Ok(SessionList {
                    revision,
                    sessions: self.list().await?,
                });
            }
            if !matches!(
                tokio::time::timeout_at(deadline, changes.changed()).await,
                Ok(Ok(()))
            ) {
                return Ok(SessionList {
                    revision: self.store.revision().await?,
                    sessions: self.list().await?,
                });
            }
        }
    }

    // Notification mutes, shared with the WhatsApp bridge.

    pub async fn notify(
        &self,
        caller: &Caller,
        session_id: &str,
        muted: bool,
    ) -> Result<NotifyResult, HubError> {
        self.session(session_id).await?;
        let s = self
            .patch(
                session_id,
                SessionPatch {
                    muted: Some(muted),
                    ..Default::default()
                },
            )
            .await?
            .ok_or_else(|| HubError::UnknownSession(session_id.to_owned()))?;
        self.audit(
            &caller.actor,
            Some(session_id),
            "notify",
            json!({ "muted": muted }),
        )
        .await?;
        let mute_all = self.store.notify_settings().await?.mute_all;
        Ok(NotifyResult {
            session_id: s.id,
            agent_name: s.agent_name,
            muted: s.muted,
            mute_all,
            notifies: !s.muted && !mute_all,
        })
    }

    /// The bridge's view: agents followed on WhatsApp, muted agent names and mute-all. A
    /// session started from WhatsApp is followed there.
    pub async fn notify_state(&self) -> Result<WatchState, HubError> {
        let settings = self.store.notify_settings().await?;
        let mut state = WatchState {
            mute_all: settings.mute_all,
            ..Default::default()
        };
        for a in settings.agents {
            if a.watched {
                state.watched.insert(a.name.clone());
            }
            if a.muted {
                state.muted.insert(a.name);
            }
        }
        let from_whatsapp = self
            .store
            .sessions_started_by(&Caller::whatsapp().actor)
            .await?;
        for s in self.store.list_sessions().await? {
            let Some(name) = s.agent_name else { continue };
            if from_whatsapp.contains(&s.id) {
                state.watched.insert(name.clone());
            }
            if s.muted {
                state.muted.insert(name);
            }
        }
        Ok(state)
    }

    pub async fn set_mute_all(
        &self,
        caller: &Caller,
        mute_all: bool,
    ) -> Result<WatchState, HubError> {
        self.store.set_mute_all(mute_all).await?;
        self.audit(
            &caller.actor,
            None,
            "notify_all",
            json!({ "mute_all": mute_all }),
        )
        .await?;
        self.list_changed().await;
        self.notify_state().await
    }

    /// Mutes or unmutes by Herdr agent name: a session's `sb-` agent, or any other named agent.
    pub async fn set_agent_muted(
        &self,
        caller: &Caller,
        agent: &str,
        muted: bool,
    ) -> Result<WatchState, HubError> {
        match self.store.get_session_by_agent_name(agent).await? {
            Some(s) => {
                self.notify(caller, &s.id, muted).await?;
            }
            None => {
                self.store
                    .set_notify_agent(agent, None, Some(muted), self.now())
                    .await?;
                self.audit(
                    &caller.actor,
                    None,
                    "notify",
                    json!({ "agent": agent, "muted": muted }),
                )
                .await?;
            }
        }
        self.notify_state().await
    }

    /// Opts an agent that Switchboard did not create in or out of notifications.
    pub async fn set_agent_watched(
        &self,
        caller: &Caller,
        agent: &str,
        watched: bool,
    ) -> Result<WatchState, HubError> {
        self.store
            .set_notify_agent(agent, Some(watched), None, self.now())
            .await?;
        self.audit(
            &caller.actor,
            None,
            "watch",
            json!({ "agent": agent, "watched": watched }),
        )
        .await?;
        self.notify_state().await
    }

    /// Imports the bridge's own watch file once. Returns false if it was imported before.
    pub async fn import_watch_state(
        &self,
        caller: &Caller,
        state: &WatchState,
    ) -> Result<bool, HubError> {
        let imported = self
            .store
            .import_notify(
                state.watched.iter().cloned().collect(),
                state.muted.iter().cloned().collect(),
                state.mute_all,
                self.now(),
            )
            .await?;
        if imported {
            self.audit(
                &caller.actor,
                None,
                "notify_import",
                json!({
                    "watched": state.watched, "muted": state.muted, "mute_all": state.mute_all,
                }),
            )
            .await?;
            self.changed();
        }
        Ok(imported)
    }

    pub async fn audit_log(
        &self,
        session_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<crate::store::AuditEntry>, HubError> {
        Ok(self.store.list_audit(session_id, limit).await?)
    }

    // Runner connections.

    /// Attaches a runner's connection and reconciles its hello; the machine takes starts after that.
    pub async fn runner_connected(
        self: &Arc<Self>,
        machine: &str,
        hello: Hello,
    ) -> (u64, mpsc::Receiver<Frame>) {
        let info = RunnerInfo {
            runner_version: hello.runner_version.clone(),
            herdr_version: hello.herdr_version.clone(),
            connected_at: self.now(),
            capabilities: hello.capabilities.clone(),
        };
        let (generation, rx) = self.runners.attach(machine, info.clone());
        let reconciled = async {
            self.reconcile(machine, &hello.sessions).await?;
            self.audit(
                &format!("runner:{machine}"),
                None,
                "runner_connected",
                json!({ "runner_version": info.runner_version, "herdr_version": info.herdr_version,
                        "sessions": hello.sessions.len() }),
            )
            .await
        };
        match reconciled.await {
            Ok(()) => self.runners.set_ready(machine, generation),
            // Starts stay refused until the next connection reconciles.
            Err(e) => tracing::error!(error = %e, machine, "reconciling runner hello failed"),
        }
        self.list_changed().await;
        (generation, rx)
    }

    pub async fn runner_disconnected(self: &Arc<Self>, machine: &str, generation: u64) {
        if !self.runners.detach(machine, generation) {
            return;
        }
        let result = async {
            let denied = self
                .store
                .deny_pending_on_machine(machine, "runner_lost", self.now())
                .await?;
            for a in &denied {
                self.audit_denied("hub", a).await?;
            }
            self.audit(
                "hub",
                None,
                "runner_disconnected",
                json!({ "machine_id": machine }),
            )
            .await
        };
        if let Err(e) = result.await {
            tracing::error!(error = %e, machine, "handling runner loss");
        }
        self.list_changed().await;
    }

    pub async fn runner_frame(self: &Arc<Self>, machine: &str, generation: u64, frame: Frame) {
        match frame {
            Frame::Resp(resp) => {
                if !self.runners.complete(machine, generation, resp) {
                    tracing::debug!(machine, "dropping a stale or unknown reply");
                }
            }
            Frame::Event(event) if self.runners.is_current(machine, generation) => {
                if let Err(e) = self.event(machine, redact_as(event)).await {
                    tracing::warn!(error = %e, machine, "handling runner event");
                }
            }
            Frame::Event(_) => {}
            other => tracing::warn!(machine, ?other, "unexpected frame from runner"),
        }
    }

    /// Applies the runner's own list of sessions to the hub's records for that machine.
    async fn reconcile(
        self: &Arc<Self>,
        machine: &str,
        owned: &[OwnedSession],
    ) -> Result<(), HubError> {
        let now = self.now();
        let by_id: HashMap<&str, &OwnedSession> =
            owned.iter().map(|o| (o.session_id.as_str(), o)).collect();
        let mut known = HashSet::new();
        for s in self.store.list_sessions().await? {
            if s.machine_id != machine {
                continue;
            }
            known.insert(s.id.clone());
            match by_id.get(s.id.as_str()) {
                Some(o) => self.reconcile_owned(&s, o).await?,
                None => self.reconcile_missing(&s, now).await?,
            }
        }
        for o in owned.iter().filter(|o| !known.contains(&o.session_id)) {
            self.audit(
                &format!("runner:{machine}"),
                None,
                "unknown_runner_session",
                json!({ "session_id": o.session_id, "workspace_id": o.workspace_id }),
            )
            .await?;
        }
        // Denials recorded while the runner was away; it may still be holding those approvals.
        let since = now - DEADLINE_MARGIN.as_millis() as i64;
        for a in self.store.undelivered_denials(machine, since).await? {
            self.deliver_deny_later(machine, &a);
        }
        Ok(())
    }

    async fn reconcile_owned(&self, s: &SessionRecord, o: &OwnedSession) -> Result<(), HubError> {
        let mut patch = SessionPatch {
            agent_status: Some(o.agent_status.clone()),
            hook_failed: Some(o.hook_failed),
            workspace_id: Some(o.workspace_id.clone()),
            pane_id: o.pane_id.clone(),
            ..Default::default()
        };
        let start_reconciled = s.lifecycle == Lifecycle::Starting;
        if start_reconciled {
            patch.lifecycle = Some(Lifecycle::Running);
        }
        let unchanged = !start_reconciled
            && s.agent_status == o.agent_status
            && s.hook_failed == o.hook_failed
            && s.workspace_id.as_deref() == Some(&o.workspace_id)
            && (o.pane_id.is_none() || s.pane_id == o.pane_id);
        if unchanged {
            return Ok(());
        }
        let updated = self.patch(&s.id, patch).await?;
        if start_reconciled && let Some(updated) = updated {
            self.resolve_start(&updated).await?;
        }
        Ok(())
    }

    async fn reconcile_missing(
        self: &Arc<Self>,
        s: &SessionRecord,
        now: i64,
    ) -> Result<(), HubError> {
        match s.lifecycle {
            Lifecycle::Running => {
                for a in self
                    .store
                    .deny_pending(&s.id, "session_exited", now)
                    .await?
                {
                    self.audit_denied("hub", &a).await?;
                }
                self.patch(
                    &s.id,
                    SessionPatch {
                        lifecycle: Some(Lifecycle::Exited),
                        error: Some("the runner no longer has this session".into()),
                        ..Default::default()
                    },
                )
                .await?;
            }
            Lifecycle::Stopping => {
                self.patch(
                    &s.id,
                    SessionPatch {
                        lifecycle: Some(Lifecycle::Stopped),
                        ..Default::default()
                    },
                )
                .await?;
                self.store
                    .resolve_session_operations(
                        &s.id,
                        KIND_STOP,
                        OpState::Done,
                        &json!({ "session_id": s.id, "reconciled": true }),
                        now,
                    )
                    .await?;
                // A delete cut short got as far as the stop; deleting again finishes it.
                self.store
                    .resolve_session_operations(
                        &s.id,
                        KIND_DELETE,
                        OpState::OutcomeUnknown,
                        &json!({ "session_id": s.id, "reconciled": true }),
                        now,
                    )
                    .await?;
            }
            Lifecycle::Starting => {
                let deadline = s.created_at + START_TIMEOUT.as_millis() as i64;
                if now >= deadline {
                    self.fail_start(s, "the start did not complete on the runner")
                        .await?;
                } else {
                    // It may still be creating the worktree; look again once a start must be over.
                    self.set_unresolved(&s.machine_id, &s.id, true);
                    self.schedule_recheck(
                        &s.machine_id,
                        Duration::from_millis((deadline - now) as u64),
                    );
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn schedule_recheck(self: &Arc<Self>, machine: &str, after: Duration) {
        let (svc, machine) = (self.clone(), machine.to_owned());
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            if let Err(e) = svc.recheck(&machine).await {
                tracing::warn!(error = %e, machine, "rechecking unresolved starts");
            }
        });
    }

    /// Settles this machine's unresolved starts from the runner's current list of sessions.
    pub async fn recheck(self: &Arc<Self>, machine: &str) -> Result<(), HubError> {
        let ids = self.unresolved_on(machine);
        if ids.is_empty() || self.runners.readiness(machine) != Readiness::Ready {
            return Ok(());
        }
        let owned: Vec<OwnedSession> = match self
            .runners
            .call(machine, Op::ListSessions, CALL_TIMEOUT)
            .await
        {
            Ok(v) => serde_json::from_value(v)
                .map_err(|e| HubError::BadRequest(format!("runner session list: {e}")))?,
            Err(e) => {
                self.schedule_recheck(machine, RECHECK_RETRY);
                return Err(runner_error(machine, e));
            }
        };
        let now = self.now();
        let mut pending = false;
        for id in ids {
            let Some(s) = self.store.get_session(&id).await? else {
                self.set_unresolved(machine, &id, false);
                continue;
            };
            if s.lifecycle != Lifecycle::Starting {
                self.set_unresolved(machine, &id, false);
            } else if let Some(o) = owned.iter().find(|o| o.session_id == id) {
                self.reconcile_owned(&s, o).await?;
            } else if now >= s.created_at + START_TIMEOUT.as_millis() as i64 {
                self.fail_start(&s, "the start did not complete on the runner")
                    .await?;
            } else {
                pending = true;
            }
        }
        if pending {
            self.schedule_recheck(machine, RECHECK_RETRY);
        }
        Ok(())
    }

    /// Records a start that turned out to have happened.
    async fn resolve_start(&self, s: &SessionRecord) -> Result<(), HubError> {
        for op in self.store.open_operations(&s.id, KIND_START).await? {
            let result = StartResult::of(s, StartOutcome::Reconciled, &op.request_id);
            let v = serde_json::to_value(&result).expect("serializes");
            self.store
                .finish_operation(&op.request_id, OpState::Done, None, Some(&v), self.now())
                .await?;
        }
        self.set_unresolved(&s.machine_id, &s.id, false);
        self.audit("hub", Some(&s.id), "start_reconciled", json!({}))
            .await
    }

    async fn fail_start(&self, s: &SessionRecord, message: &str) -> Result<(), HubError> {
        self.patch(
            &s.id,
            SessionPatch {
                lifecycle: Some(Lifecycle::Failed),
                error: Some(message.to_owned()),
                ..Default::default()
            },
        )
        .await?;
        self.store
            .resolve_session_operations(
                &s.id,
                KIND_START,
                OpState::Failed,
                &error_json("start_failed", message),
                self.now(),
            )
            .await?;
        self.set_unresolved(&s.machine_id, &s.id, false);
        self.audit(
            "hub",
            Some(&s.id),
            "start_failed",
            json!({ "message": message }),
        )
        .await
    }

    async fn event(self: &Arc<Self>, machine: &str, event: Event) -> Result<(), HubError> {
        let actor = format!("runner:{machine}");
        match event {
            Event::AgentStatus {
                session_id,
                agent_status,
                ..
            } => {
                if let Some(s) = self.owned_by(machine, &session_id).await?
                    && let Some(agent) = &s.agent_name
                {
                    self.note_state(machine, agent, Some(&s.id), &agent_status, false)
                        .await;
                }
                if let Some(s) = self.owned_by(machine, &session_id).await?
                    && s.agent_status != agent_status
                {
                    self.patch(
                        &s.id,
                        SessionPatch {
                            finished: finished_turn(&s, &agent_status),
                            agent_status: Some(agent_status),
                            ..Default::default()
                        },
                    )
                    .await?;
                }
            }
            Event::ApprovalRequested {
                session_id,
                approval_id,
                tool_name,
                tool_input,
                deadline_ms,
            } => {
                let live = self
                    .owned_by(machine, &session_id)
                    .await?
                    .filter(|s| matches!(s.lifecycle, Lifecycle::Starting | Lifecycle::Running));
                if live.is_none() {
                    self.audit(
                        &actor,
                        None,
                        "approval_rejected",
                        json!({ "session_id": session_id, "approval_id": approval_id,
                                "tool_name": tool_name, "reason": "no live session" }),
                    )
                    .await?;
                    let svc = self.clone();
                    let machine = machine.to_owned();
                    tokio::spawn(async move {
                        let op = Op::Decide {
                            session_id,
                            approval_id,
                            allow: false,
                            choices: Vec::new(),
                        };
                        let _ = svc.runners.call(&machine, op, CALL_TIMEOUT).await;
                    });
                    return Ok(());
                }
                let now = self.now();
                let deadline =
                    (now + deadline_ms as i64 - DEADLINE_MARGIN.as_millis() as i64).max(now);
                let created = self
                    .store
                    .create_approval(ApprovalRecord {
                        id: approval_id.clone(),
                        session_id: session_id.clone(),
                        tool_name: tool_name.clone(),
                        // Only the masked input is stored; a decision doesn't need the raw one.
                        tool_input: redact(&tool_input),
                        created_at: now,
                        deadline,
                        outcome: None,
                        reason: None,
                        decided_at: None,
                        delivery: None,
                        number: None,
                    })
                    .await;
                let created = match created {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::warn!(error = %e, approval_id, "ignoring a repeated approval request");
                        return Ok(());
                    }
                };
                self.audit(
                    &actor,
                    Some(&session_id),
                    "approval_requested",
                    json!({ "approval_id": approval_id, "tool_name": tool_name,
                            "tool_input": tool_input, "deadline": deadline }),
                )
                .await?;
                self.patch(&session_id, SessionPatch::default()).await?;
                if created.notify {
                    let _ = self.events.send(HubEvent::ApprovalRequested {
                        session_id,
                        approval: ApprovalView {
                            id: approval_id,
                            number: Some(created.number),
                            tool_name: redact_str(&tool_name),
                            tool_input: redact(&tool_input),
                            created_at: now,
                            deadline,
                        },
                    });
                }
            }
            Event::ApprovalClosed {
                session_id,
                approval_id,
                reason,
            } => {
                let Some(s) = self.owned_by(machine, &session_id).await? else {
                    return Ok(());
                };
                let Some(closed) = self
                    .store
                    .get_approval(&approval_id)
                    .await?
                    .filter(|a| a.session_id == s.id)
                else {
                    return Ok(());
                };
                let outcome = self
                    .store
                    .decide_approval(&approval_id, Decision::Deny, Some(&reason), self.now())
                    .await?;
                if matches!(outcome, DecideOutcome::Applied(_) | DecideOutcome::Expired) {
                    // The runner closed it itself, so its deny is already in force there.
                    self.store
                        .settle_delivery(&approval_id, Delivery::Delivered)
                        .await?;
                    self.audit(
                        &actor,
                        Some(&s.id),
                        "approval_closed",
                        json!({ "approval_id": approval_id, "reason": reason }),
                    )
                    .await?;
                    self.patch(&s.id, SessionPatch::default()).await?;
                    self.notify_next(&closed).await?;
                }
            }
            Event::HookFailed {
                session_id,
                reason,
                screen_excerpt,
            } => {
                if let Some(s) = self.owned_by(machine, &session_id).await? {
                    self.patch(
                        &s.id,
                        SessionPatch {
                            hook_failed: Some(true),
                            ..Default::default()
                        },
                    )
                    .await?;
                    self.audit(
                        &actor,
                        Some(&s.id),
                        "hook_failed",
                        json!({ "reason": reason, "screen_excerpt": screen_excerpt }),
                    )
                    .await?;
                }
            }
            Event::Audit {
                session_id,
                kind,
                detail,
            } => {
                let s = self.owned_by(machine, &session_id).await?;
                let detail = match &s {
                    Some(_) => detail,
                    None => json!({ "claimed_session_id": session_id, "detail": detail }),
                };
                self.audit(
                    &actor,
                    s.as_ref().map(|s| s.id.as_str()),
                    &kind,
                    detail.clone(),
                )
                .await?;
                if let Some(s) = s {
                    self.lifecycle_hint(&s, &kind, &detail).await?;
                }
            }
            Event::SessionExited { session_id } => {
                let Some(s) = self.owned_by(machine, &session_id).await? else {
                    return Ok(());
                };
                let lifecycle = match s.lifecycle {
                    Lifecycle::Stopping => Lifecycle::Stopped,
                    Lifecycle::Starting | Lifecycle::Running => Lifecycle::Exited,
                    _ => return Ok(()),
                };
                for a in self
                    .store
                    .deny_pending(&s.id, "session_exited", self.now())
                    .await?
                {
                    self.audit_denied(&actor, &a).await?;
                }
                self.patch(
                    &s.id,
                    SessionPatch {
                        lifecycle: Some(lifecycle),
                        finished: lifecycle == Lifecycle::Exited,
                        ..Default::default()
                    },
                )
                .await?;
            }
            Event::NamedAgentStatus {
                agent_name,
                agent_status,
            } => {
                self.note_state(machine, &agent_name, None, &agent_status, false)
                    .await;
                // An agent that moved on no longer waits; its pushes not yet sent are dropped.
                if agent_status != "blocked" {
                    self.store
                        .resolve_attention(machine, &agent_name, None, "gone", self.now())
                        .await?;
                }
                let _ = self.events.send(HubEvent::AgentStatus {
                    machine_id: machine.to_owned(),
                    agent_name,
                    agent_status,
                });
            }
            Event::Waiting {
                agent_name,
                occurrence,
                terminal_id,
                herdr_session,
                session_id,
            } => {
                let session = match &session_id {
                    Some(id) => self.owned_by(machine, id).await?,
                    None => None,
                };
                // A hook approval already notified; one push per occurrence.
                if let Some(s) = &session
                    && !self.store.pending_approvals(&s.id).await?.is_empty()
                {
                    return Ok(());
                }
                let now = self.now();
                let (a, queued) = self
                    .store
                    .create_waiting(AttentionRecord {
                        id: random_id(),
                        machine_id: machine.to_owned(),
                        herdr_session,
                        agent: agent_name,
                        terminal_id,
                        session_id: session.map(|s| s.id),
                        occurrence,
                        created_at: now,
                        expires_at: now + ATTENTION_TTL.as_millis() as i64,
                        resolved_at: None,
                        resolution: None,
                    })
                    .await?;
                tracing::info!(attention = %a.id, queued, "agent waiting");
            }
            Event::Resynced { sessions } => {
                for o in sessions {
                    if let Some(s) = self.owned_by(machine, &o.session_id).await?
                        && (s.agent_status != o.agent_status || s.hook_failed != o.hook_failed)
                    {
                        self.patch(
                            &s.id,
                            SessionPatch {
                                finished: finished_turn(&s, &o.agent_status),
                                agent_status: Some(o.agent_status),
                                hook_failed: Some(o.hook_failed),
                                ..Default::default()
                            },
                        )
                        .await?;
                    }
                }
            }
        }
        Ok(())
    }

    /// The runner's own audit entries settle a start whose reply was lost.
    async fn lifecycle_hint(
        &self,
        s: &SessionRecord,
        kind: &str,
        detail: &Value,
    ) -> Result<(), HubError> {
        let unresolved = self
            .unresolved
            .lock()
            .unwrap()
            .get(&s.machine_id)
            .is_some_and(|set| set.contains(&s.id));
        if !unresolved || s.lifecycle != Lifecycle::Starting {
            return Ok(());
        }
        match kind {
            "prompt" if detail.get("initial") == Some(&json!(true)) => {
                if let Some(s) = self
                    .patch(
                        &s.id,
                        SessionPatch {
                            lifecycle: Some(Lifecycle::Running),
                            ..Default::default()
                        },
                    )
                    .await?
                {
                    self.resolve_start(&s).await?;
                }
            }
            "start_failed" => {
                let message = detail
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("the runner reported a failed start");
                self.fail_start(s, message).await?;
            }
            _ => {}
        }
        Ok(())
    }
}

/// A running agent that was working, or waiting at a dialog, and is now idle or done.
fn finished_turn(s: &SessionRecord, new_status: &str) -> bool {
    s.lifecycle == Lifecycle::Running
        && matches!(s.agent_status.as_str(), "working" | "blocked")
        && matches!(new_status, "idle" | "done")
}

/// The runner masked it already; masking is idempotent, so the label hashes still match.
fn remask(view: &mut DialogView) {
    view.prompt = redact_str(&view.prompt);
    for o in &mut view.options {
        o.label = redact_str(&o.label);
        o.detail = o.detail.as_deref().map(redact_str);
    }
    for s in &mut view.steps {
        s.label = redact_str(&s.label);
    }
}

/// The dialog a runner says the screen shows after its key, if it sent one.
fn shown(reply: &Value) -> Option<DialogView> {
    let mut view: DialogView = serde_json::from_value(reply.get("dialog")?.clone()).ok()?;
    remask(&mut view);
    Some(view)
}

/// A name the owner typed, trimmed, checked and masked like everything that leaves the machine.
fn clean_name(name: &str) -> Result<String, HubError> {
    route::check_name(name)
        .map(redact_str)
        .map_err(|e| HubError::BadRequest(e.into()))
}

/// The `name` a rename op answered with.
fn renamed_to(v: Value) -> Result<String, HubError> {
    v.get("name")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| HubError::BadRequest("the runner's rename answer has no name".into()))
}

/// The answer a close op gave.
fn closed(v: Value) -> Result<(), HubError> {
    match v.get("closed").and_then(Value::as_bool) {
        Some(true) => Ok(()),
        _ => Err(HubError::BadRequest(
            "the runner's close answer says nothing was closed".into(),
        )),
    }
}

fn runner_error(machine: &str, e: ProtoError) -> HubError {
    match e.code {
        ErrorCode::RunnerDisconnected => HubError::MachineOffline(machine.to_owned()),
        _ => HubError::Runner(e),
    }
}

fn replay(op: Operation) -> Result<Value, HubError> {
    match op.state {
        OpState::Done => Ok(op.result.unwrap_or(Value::Null)),
        OpState::Failed => {
            let err = op.result.as_ref().and_then(|r| r.get("error"));
            let field = |k: &str| {
                err.and_then(|e| e.get(k))
                    .and_then(Value::as_str)
                    .unwrap_or("failed")
                    .to_owned()
            };
            Err(HubError::Recorded {
                code: field("code"),
                message: field("message"),
            })
        }
        OpState::Pending | OpState::OutcomeUnknown => Err(HubError::OutcomeUnknown {
            operation_id: op.request_id,
            session_id: op.session_id,
        }),
    }
}

fn from_recorded<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, HubError> {
    serde_json::from_value(v)
        .map_err(|e| HubError::BadRequest(format!("recorded result is unreadable: {e}")))
}

async fn approval_now(svc: &SessionService, id: &str) -> Result<ApprovalRecord, HubError> {
    svc.store
        .get_approval(id)
        .await?
        .ok_or_else(|| HubError::UnknownApproval(id.to_owned()))
}

#[path = "away.rs"]
pub mod away;
#[path = "images.rs"]
pub mod images;
#[path = "places.rs"]
pub mod places;

#[cfg(test)]
#[path = "service_tests.rs"]
mod tests;
