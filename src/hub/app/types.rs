//! The app API's public types. They are separate from the hub's internal ones so the contract
//! changes only on purpose. Status-like fields are strings with documented values, so an old
//! client never fails to decode a value added later.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::{IntoParams, ToSchema};

use crate::agents::claude::answers;
use crate::hub::route::Target;
use crate::hub::service::{
    ApprovalView, ChangesResult, DecideResult, DeleteResult, MachineView, ProjectView,
    PromptResult, SessionList, SessionView, StartResult, StopResult,
};
use crate::proto::{DialogView, TranscriptPage};
use crate::store::{DeviceRecord, Operation, SeenAgentRecord};

#[derive(Debug, Serialize, ToSchema)]
pub struct ApiError {
    pub error: ErrorBody,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorBody {
    /// Stable code, e.g. `outcome_unknown`, `approve_not_allowed`, `invalid_token`.
    pub code: String,
    pub message: String,
    /// Set with `outcome_unknown`: look the request up later by its request id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Meta {
    pub api_version: u32,
    pub hub_id: String,
    /// The oldest app build this hub still serves; older builds should ask to be updated.
    pub min_client_build: u32,
    /// The signed message version the hub accepts.
    pub message_version: u32,
    /// The longest long-poll wait the hub honours.
    pub max_wait_ms: u64,
}

// Pairing and tokens.

#[derive(Debug, Deserialize, ToSchema)]
pub struct PairRequest {
    /// The single-use code from `switchboard admin pair-device`.
    pub code: String,
    /// Shown in the devices list, e.g. "Adarsh's iPhone".
    pub name: String,
    /// P-256 public key, SEC1 uncompressed, base64url without padding. Signs token challenges.
    pub auth_key: String,
    /// Same encoding. Signs approvals; the phone keeps it behind Face ID or the passcode.
    pub approval_key: String,
    #[serde(default)]
    pub client_build: Option<i64>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PairResponse {
    pub device_id: String,
    /// Show this; the admin confirms the terminal shows the same.
    pub fingerprint: String,
    pub hub_id: String,
    /// `pending` until the admin confirms.
    pub state: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PairStatus {
    /// `pending`, `active`, `rejected` or `revoked`.
    pub state: String,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct WaitQuery {
    /// Return as soon as something is newer than this revision.
    pub after_revision: Option<i64>,
    /// How long to wait for a change, capped at `max_wait_ms`.
    pub wait_ms: Option<u64>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PairWaitQuery {
    /// How long to wait while the device is still pending, capped at `max_wait_ms`.
    pub wait_ms: Option<u64>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct TokenChallengeRequest {
    pub device_id: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Challenge {
    pub nonce: String,
    /// Unix milliseconds; part of the signed message.
    pub expires_at: i64,
    pub message_version: u32,
    pub hub_id: String,
    pub device_id: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct TokenRequest {
    pub device_id: String,
    pub nonce: String,
    /// DER ECDSA P-256 over SHA-256 of the token message, base64url. The message is
    /// `switchboard-token-v1`, then `hub=`, `device=`, `nonce=`, `expires=` lines, joined by `\n`.
    pub signature: String,
    pub message_version: u32,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TokenResponse {
    pub access_token: String,
    pub expires_at: i64,
}

// Projects, machines and sessions.

#[derive(Debug, Serialize, ToSchema)]
pub struct Project {
    pub id: String,
    pub aliases: Vec<String>,
    pub description: String,
    /// `claude` or `codex`.
    pub default_agent: String,
    pub machines: Vec<String>,
}

impl From<ProjectView> for Project {
    fn from(p: ProjectView) -> Self {
        Self {
            id: p.id,
            aliases: p.aliases,
            description: p.description,
            default_agent: p.default_agent.as_str().to_owned(),
            machines: p.machines,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Machine {
    pub id: String,
    /// `offline`, `reconciling` or `ready`.
    pub status: String,
    pub default: bool,
}

impl Machine {
    pub fn of(m: MachineView, default_machine: &str) -> Self {
        Self {
            default: m.id == default_machine,
            id: m.id,
            status: enum_str(&m.readiness),
        }
    }
}

/// Where a new session on one machine opens, and what the New session screen may choose.
#[derive(Debug, Serialize, ToSchema)]
pub struct StartOptions {
    pub machine_id: String,
    /// `hc` (the Herdr app) or `herdr` (a Herdr terminal session): where a start with no
    /// `backend` opens now. Absent when the machine's runner is too old to say.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub default: Option<String>,
    /// One entry per backend, `hc` first.
    pub backends: Vec<BackendOption>,
    /// Each project's folder there. A start may then give `folder` or `worktree`; without either
    /// it works in the project's folder. Absent from an older hub, and when the machine's runner
    /// is too old, which then can't start anything until it is updated.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub projects: Option<Vec<ProjectFolders>>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ProjectFolders {
    pub project_id: String,
    /// Its own folder, `~/` for the home folder.
    pub folder: String,
    /// A new worktree's folder is this followed by its name.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub worktree_prefix: Option<String>,
    /// Why no worktree can be made, to show the owner.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub worktree_problem: Option<String>,
}

impl From<crate::hub::service::places::ProjectPlaces> for ProjectFolders {
    fn from(p: crate::hub::service::places::ProjectPlaces) -> Self {
        Self {
            project_id: p.project_id,
            folder: p.places.folder,
            worktree_prefix: p.places.worktree_prefix,
            worktree_problem: p.places.problem,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct BackendOption {
    /// `hc` or `herdr`.
    pub backend: String,
    pub available: bool,
    /// Why it can't be chosen: `not_answering` (the Herdr app isn't open there), `not_followed`
    /// (its runner follows no Herdr app) or `runner_too_old` (its runner can't be told).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub reason: Option<String>,
}

impl StartOptions {
    pub fn of(machine_id: String, o: Option<crate::proto::StartOptions>) -> Self {
        let Some(o) = o else {
            let too_old = |b: &str| BackendOption {
                backend: b.into(),
                available: false,
                reason: Some("runner_too_old".into()),
            };
            return Self {
                machine_id,
                default: None,
                backends: vec![too_old("hc"), too_old("herdr")],
                projects: None,
            };
        };
        Self {
            machine_id,
            default: Some(o.default.as_str().into()),
            backends: o
                .backends
                .into_iter()
                .map(|b| BackendOption {
                    backend: b.backend.as_str().into(),
                    available: b.available,
                    reason: b.reason,
                })
                .collect(),
            projects: None,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Approval {
    pub id: String,
    /// `permission`, `question` (Claude's AskUserQuestion) or `plan` (plan approval). A question
    /// is answered with the ids of its chosen options, a plan with its one option `allow`.
    pub kind: String,
    pub tool_name: String,
    /// The masked tool input as text: a shell command, or the input as JSON.
    pub input_text: String,
    /// For a question, each question's text.
    pub questions: Vec<String>,
    /// For a question, each question with its options.
    pub question_options: Vec<ApprovalQuestion>,
    /// For a plan, the plan.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub created_at: i64,
    /// Unix milliseconds; unanswered by then means denied.
    pub deadline: i64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ApprovalQuestion {
    pub question: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    /// More than one option may be chosen.
    pub multi_select: bool,
    pub options: Vec<ApprovalOption>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ApprovalOption {
    /// Opaque; sent back in `choices`.
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Classifies an approval the way the app shows it.
pub fn approval_kind(tool_name: &str) -> &'static str {
    match tool_name {
        "AskUserQuestion" => "question",
        "ExitPlanMode" => "plan",
        _ => "permission",
    }
}

impl From<ApprovalView> for Approval {
    fn from(a: ApprovalView) -> Self {
        let input = &a.tool_input;
        let input_text = match input.get("command").and_then(Value::as_str) {
            Some(cmd) => cmd.to_owned(),
            None => serde_json::to_string_pretty(input).unwrap_or_default(),
        };
        let questions = input
            .get("questions")
            .and_then(Value::as_array)
            .map(|qs| {
                qs.iter()
                    .filter_map(|q| q.get("question").and_then(Value::as_str))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let question_options = answers::questions(input)
            .into_iter()
            .map(|q| ApprovalQuestion {
                question: q.question,
                header: q.header,
                multi_select: q.multi_select,
                options: q
                    .options
                    .into_iter()
                    .map(|o| ApprovalOption {
                        id: o.id,
                        label: o.label,
                        description: o.description,
                    })
                    .collect(),
            })
            .collect();
        Self {
            question_options,
            kind: approval_kind(&a.tool_name).to_owned(),
            plan: input.get("plan").and_then(Value::as_str).map(str::to_owned),
            id: a.id,
            tool_name: a.tool_name,
            input_text,
            questions,
            created_at: a.created_at,
            deadline: a.deadline,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Session {
    pub id: String,
    /// Project plus the first four characters of the id, as WhatsApp shows it.
    pub label: String,
    pub project_id: String,
    pub machine_id: String,
    /// `offline`, `reconciling` or `ready`.
    pub machine_status: String,
    /// `claude` or `codex`.
    pub agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// `starting`, `running`, `stopping`, `stopped`, `exited`, `failed` or `deleted`.
    pub lifecycle: String,
    /// Herdr's view: `idle`, `working`, `blocked`, `done` or `unknown`.
    pub agent_status: String,
    /// Stuck at a dialog the runner won't answer; answer it in Herdr.
    pub hook_failed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub revision: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub muted: bool,
    /// False when muted or when mute-all is on.
    pub notifies: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_commit: Option<String>,
    /// The Herdr session it runs in; `herdr session attach <name>` opens it on the machine.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub herdr_session: Option<String>,
    /// `herdr` for a Herdr TUI session, `hc` for one in the Herdr app. Older hubs leave it out.
    #[schema(required = false)]
    pub backend: String,
    /// The Herdr app space, or Herdr workspace, its agent was last seen in, as in `AgentView`.
    /// Untrusted text. Absent until the hub has seen it, and from older hubs.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub space: Option<String>,
    /// That space's id on its machine, for `POST /spaces/rename` and a start's `space_id`.
    /// Absent until the hub has seen it, from an older hub or runner, and for an agent in the
    /// Herdr app outside every space.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub space_id: Option<String>,
    /// `POST /sessions/{id}/rename` can name it. Older hubs leave it out.
    #[schema(required = false)]
    pub can_rename: bool,
    /// The folder it works in, `~/` for a home folder. Absent until it has started, and from
    /// older hubs.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub folder: Option<String>,
    /// That folder was there before it and is never removed; `false` for a worktree made for it.
    /// Older hubs leave it out.
    #[schema(required = false)]
    pub in_place: bool,
    pub pending_approvals: Vec<Approval>,
}

/// `/Users/me/work/x` as `~/work/x`, masked. The hub doesn't know another machine's home, so this
/// goes by where macOS and Linux keep them.
fn home_tilde(path: &str) -> String {
    let rest = ["/Users/", "/home/"]
        .iter()
        .find_map(|root| path.strip_prefix(root))
        .and_then(|r| r.split_once('/'))
        .map(|(_, rest)| format!("~/{rest}"));
    crate::redact::redact_str(rest.as_deref().unwrap_or(path))
}

impl From<SessionView> for Session {
    fn from(s: SessionView) -> Self {
        Self {
            label: crate::hub::route::label(&s.project_id, &s.id, s.name.as_deref()),
            machine_status: enum_str(&s.machine),
            lifecycle: s.lifecycle.as_str().to_owned(),
            pending_approvals: s.pending_approvals.into_iter().map(Into::into).collect(),
            id: s.id,
            project_id: s.project_id,
            machine_id: s.machine_id,
            agent: s.agent,
            agent_name: s.agent_name,
            branch: s.branch,
            agent_status: s.agent_status,
            hook_failed: s.hook_failed,
            error: s.error,
            revision: s.revision,
            created_at: s.created_at,
            updated_at: s.updated_at,
            muted: s.muted,
            notifies: s.notifies,
            start_commit: s.start_commit,
            backend: backend(s.herdr_session.as_deref()).into(),
            herdr_session: s.herdr_session,
            space: s.space,
            space_id: s.space_id,
            can_rename: s.lifecycle != crate::store::Lifecycle::Deleted,
            folder: s.worktree_path.as_deref().map(home_tilde),
            in_place: s.in_place,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Sessions {
    /// Pass back as `after_revision` to wait for the next change.
    pub revision: i64,
    pub sessions: Vec<Session>,
}

impl From<SessionList> for Sessions {
    fn from(l: SessionList) -> Self {
        Self {
            revision: l.revision,
            sessions: l.sessions.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct StartRequest {
    pub project_id: String,
    pub prompt: String,
    /// Defaults to the hub's default machine.
    #[serde(default)]
    pub machine_id: Option<String>,
    /// `claude` or `codex`; defaults to the project's agent.
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default = "yes")]
    pub notify: bool,
    /// Required: a lost response can be looked up, or retried, by this id.
    pub request_id: String,
    /// Where it opens on the machine: `hc` for the Herdr app, `herdr` for a Herdr terminal
    /// session. Omitted, the machine's runner chooses as it always has. A choice the machine
    /// can't serve fails with `backend_unavailable`; it never falls back or moves machine.
    #[serde(default)]
    pub backend: Option<String>,
    /// A Herdr app space, by the `space_id` a session or agent listed, for the session's tab to
    /// open in instead of a new space. Only with the Herdr app: with `backend` `herdr` it is a
    /// bad request. A space that has gone fails with `not_found` before anything is created.
    #[serde(default)]
    pub space_id: Option<String>,
    /// A folder from `GET /agents`' `spaces`, for the session to work in: a checkout of the
    /// project that exists. Omitted, it works in the project's own folder.
    #[serde(default)]
    pub folder: Option<String>,
    /// Makes a new worktree by this name, with a branch of the same name, and works there. Up to
    /// 60 lowercase letters, digits, `-` and `_`. Not with `folder`.
    #[serde(default)]
    pub worktree: Option<String>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Serialize, ToSchema)]
pub struct StartResponse {
    pub session_id: String,
    pub label: String,
    pub project_id: String,
    pub machine_id: String,
    pub agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub muted: bool,
    /// `started`; `deduplicated` when the same start ran in the last minute ("already running");
    /// `replayed` for a retried request id; `reconciled` when a lost reply was settled.
    pub outcome: String,
    pub operation_id: String,
}

impl From<StartResult> for StartResponse {
    fn from(r: StartResult) -> Self {
        Self {
            label: crate::hub::route::label(&r.project_id, &r.session_id, r.name.as_deref()),
            outcome: enum_str(&r.outcome),
            session_id: r.session_id,
            project_id: r.project_id,
            machine_id: r.machine_id,
            agent: r.agent,
            branch: r.branch,
            muted: r.muted,
            operation_id: r.operation_id,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OperationStatus {
    pub request_id: String,
    /// e.g. `session_start`.
    pub kind: String,
    /// `pending`, `done`, `failed` or `outcome_unknown` (the hub is reconciling).
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

impl From<Operation> for OperationStatus {
    fn from(op: Operation) -> Self {
        let err = op.result.as_ref().and_then(|r| r.get("error"));
        let field = |k: &str| {
            err.and_then(|e| e.get(k))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        Self {
            error_code: field("code"),
            error_message: field("message"),
            state: op.state.as_str().to_owned(),
            request_id: op.request_id,
            kind: op.kind,
            session_id: op.session_id,
        }
    }
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct OutputQuery {
    /// Lines of output; defaults to 80, capped at 500.
    pub lines: Option<u32>,
    /// Only the screen as it is now. Reading further back makes Herdr scroll an idle agent's
    /// terminal on its machine, so a view that refreshes should ask for this.
    #[serde(default)]
    pub visible: bool,
    /// With `visible`, also the screen with its colours, in `ansi`.
    #[serde(default)]
    pub ansi: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Output {
    /// The agent's terminal text, masked. Untrusted: it's the agent's, not Switchboard's.
    pub text: String,
    pub truncated: bool,
    /// The same screen with its colours as ANSI SGR codes, when asked for and when it shows
    /// exactly `text`. Left out when masking changed the screen, or by older hubs and runners.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ansi: Option<String>,
}

/// One file a session changed since it started.
#[derive(Debug, Serialize, ToSchema)]
pub struct ChangedFile {
    /// Relative to the worktree, masked.
    pub path: String,
    /// Lines added; absent for a binary or new untracked file.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub added: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub deleted: Option<u64>,
    /// A binary file: its diff shows its size only. Absent means false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub binary: bool,
    /// Bytes, for a binary file still in the worktree.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub size: Option<u64>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ActivityQuery {
    /// Unix ms: when this phone last had the app open.
    pub since: i64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AwayFactView {
    /// Unix ms.
    pub at: i64,
    /// `started`, `working`, `finished`, `waiting`, `error`, `asked`, `allowed` or `denied`.
    pub kind: String,
    /// Masked.
    pub text: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AwayAgentView {
    pub machine_id: String,
    /// Its Herdr name.
    pub agent: String,
    pub session_id: Option<String>,
    /// Now: `waiting`, `error`, `working` or `idle`, when the hub has seen it.
    pub state: Option<String>,
    /// Oldest first.
    pub facts: Vec<AwayFactView>,
    /// The first line of the last thing it said, masked.
    pub last_reply: Option<String>,
}

/// What agents did since a time, from facts the hub records; no model involved.
#[derive(Debug, Serialize, ToSchema)]
pub struct Activity {
    pub since: i64,
    /// Unix ms, the hub's clock.
    pub now: i64,
    /// Who needs you first, then the most recent.
    pub agents: Vec<AwayAgentView>,
    /// The owner turned on the `claude -p` summary.
    pub summary_on: bool,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct SummaryRequest {
    pub since: i64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SummaryResponse {
    /// Masked.
    pub summary: String,
}

/// "While you were away" choices, kept on the hub.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct AwaySettingsView {
    /// Summarise with `claude -p` on the owner's Claude account, every tool off. Off by default.
    pub summary: bool,
    /// The model it uses, e.g. `haiku`.
    pub model: String,
}

/// Where new worktrees go, kept on the hub.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct WorktreeSettingsView {
    /// `sibling` (`<repo>-<name>` beside the project, the default), `herdr`
    /// (`~/.herdr/worktrees/<repo>/<name>`) or `folder` (`<repo>-<name>` in `folder`).
    pub location: String,
    /// For `folder`: a full path, or one from `~/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
}

/// A button on a finished agent that asks it to run one of its own skills.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ShipButtonView {
    /// As the agent runs it: `/pr` for Claude Code, `$pr` for a Codex skill. A bare name gets `/`.
    pub skill: String,
    pub label: String,
    /// Shown only once the agent's reply names a pull request.
    #[serde(default)]
    pub after_pr: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ShipScope {
    pub project: String,
    pub buttons: Vec<ShipButtonView>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ShipButtons {
    /// For every project without its own list. The first that isn't after-PR is the main one.
    pub all: Vec<ShipButtonView>,
    /// Projects with their own list, which replaces `all` there.
    pub projects: Vec<ShipScope>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct SetShipButtonsRequest {
    /// `*` for all projects, or a project id.
    pub scope: String,
    /// In order; an empty list removes a project's own list.
    pub buttons: Vec<ShipButtonView>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DiffQuery {
    /// A path from the session's Changes, as listed.
    pub path: String,
    /// The first hunk to return: 0, or an earlier page's `next`.
    #[serde(default)]
    pub from: u32,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DiffLineView {
    /// `" "` unchanged, `"+"` added or `"-"` deleted.
    pub kind: String,
    /// Its number in the old file; absent for an added line.
    pub old: Option<u32>,
    /// Its number in the new file; absent for a deleted line.
    pub new: Option<u32>,
    /// Masked.
    pub text: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DiffHunkView {
    /// The `@@ -a,b +c,d @@` line, masked.
    pub header: String,
    pub old_start: u32,
    pub new_start: u32,
    /// With up to 25 unchanged lines around each change; the app folds long runs.
    pub lines: Vec<DiffLineView>,
    /// The hunk was too long for one page and is cut short.
    pub cut: bool,
}

/// A page of one changed file's unified diff since the session started. Read-only, masked.
#[derive(Debug, Serialize, ToSchema)]
pub struct FileDiffView {
    pub path: String,
    pub binary: bool,
    /// Bytes, for a binary file.
    pub size: Option<u64>,
    pub added: Option<u64>,
    pub deleted: Option<u64>,
    pub hunk_count: u32,
    pub hunks: Vec<DiffHunkView>,
    /// Pass as `from` for the next page; absent on the last.
    pub next: Option<u32>,
    /// The file is the kind that holds secrets (an env file or a key), so nothing of it is shown.
    pub withheld: bool,
}

impl From<crate::hub::service::FileDiff> for FileDiffView {
    fn from(d: crate::hub::service::FileDiff) -> Self {
        Self {
            path: d.path,
            binary: d.binary,
            size: d.size,
            added: d.added,
            deleted: d.deleted,
            hunk_count: d.hunk_count,
            hunks: d
                .hunks
                .into_iter()
                .map(|h| DiffHunkView {
                    header: h.header,
                    old_start: h.old_start,
                    new_start: h.new_start,
                    lines: h
                        .lines
                        .into_iter()
                        .map(|l| DiffLineView {
                            kind: l.kind,
                            old: l.old,
                            new: l.new,
                            text: l.text,
                        })
                        .collect(),
                    cut: h.cut,
                })
                .collect(),
            next: d.next,
            withheld: d.withheld,
        }
    }
}

/// Part of an agent's conversation, read from its own log; Claude agents only. Untrusted text,
/// masked.
#[derive(Debug, Serialize, ToSchema)]
pub struct Transcript {
    /// Oldest first. An item whose id was seen before replaces it: a tool call comes again
    /// with its result.
    pub items: Vec<TranscriptItem>,
    /// Pass as `before` for the page before this one; 0 means it's the first.
    pub start: u64,
    /// Pass as `after` for what comes next. A page asked for with `after` that doesn't start
    /// there skipped some: replace what's shown instead of appending.
    pub end: u64,
    /// Messages waiting for the agent to take them in, oldest first, as of `end`: what to show
    /// as queued now, replacing any shown before. Only on pages that reach the conversation's
    /// end; absent when none wait. Older hubs leave it out.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub queued: Vec<TranscriptItem>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TranscriptItem {
    pub id: String,
    /// `user`, `assistant`, `tool`, `note`, or `peer` for a message another terminal sent the
    /// agent. Show a kind you don't know as a note.
    pub kind: String,
    /// What was said, in Markdown; for a tool, a one-line summary. Absent on a tool result
    /// whose call is on an earlier page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The tool's name, e.g. `Bash` or `mcp__server__tool`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// The tool's input as JSON, shortened.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    /// The tool's result, shortened.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// The tool's result has arrived.
    pub done: bool,
    pub failed: bool,
    /// When it was written, RFC 3339.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// Lines an edit adds and removes, when its input says. Older hubs leave them out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removed: Option<u32>,
    /// The reply the agent ended its turn with: its answer, even when work follows that something
    /// else started. Older hubs leave it out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ends_turn: bool,
    /// Who sent a `peer` message: the sending terminal's agent name, else its id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Pictures a tool returned, or a note's attached one, to fetch by id. Absent when there are
    /// none, and from older hubs and runners.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schema(required = false)]
    pub images: Vec<ImageRef>,
}

/// A picture in a conversation, without its data.
#[derive(Debug, Serialize, ToSchema)]
pub struct ImageRef {
    /// Opaque; for `GET /sessions/{id}/image` or `GET /agents/image`.
    pub id: String,
    pub media_type: String,
    pub bytes: u64,
    /// In pixels, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub height: Option<u32>,
}

/// A picture, not masked. Keep it in memory only.
#[derive(Debug, Serialize, ToSchema)]
pub struct ImageView {
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
    pub media_type: String,
    /// Base64.
    pub data: String,
}

impl From<crate::hub::service::images::Image> for ImageView {
    fn from(i: crate::hub::service::images::Image) -> Self {
        Self {
            media_type: i.media_type,
            data: i.data,
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct PutImageRequest {
    /// Base64 of a PNG, JPEG, GIF or WebP of up to 700 KB.
    pub data: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PutImageResponse {
    /// For a message's `images`. The same picture gets the same name.
    pub name: String,
}

/// Whether paired phones show pictures from agents, kept on the hub. Off by default.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ImageSettingsView {
    pub on: bool,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ImageQuery {
    /// An `ImageRef`'s id.
    pub image: String,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AgentImageQuery {
    pub machine_id: String,
    pub agent: String,
    /// An `ImageRef`'s id.
    pub image: String,
}

impl From<TranscriptPage> for Transcript {
    fn from(p: TranscriptPage) -> Self {
        let items = |v: Vec<crate::proto::TranscriptItem>| {
            v.into_iter()
                .map(|i| TranscriptItem {
                    id: i.id,
                    kind: i.kind,
                    text: i.text,
                    tool: i.tool,
                    input: i.input,
                    output: i.output,
                    done: i.done,
                    failed: i.failed,
                    at: i.at,
                    added: i.added,
                    removed: i.removed,
                    ends_turn: i.ends_turn,
                    from: i.from,
                    images: i
                        .images
                        .into_iter()
                        .map(|r| ImageRef {
                            id: r.id,
                            media_type: r.media_type,
                            bytes: r.bytes,
                            width: r.width,
                            height: r.height,
                        })
                        .collect(),
                })
                .collect()
        };
        Self {
            items: items(p.items),
            start: p.start,
            end: p.end,
            queued: items(p.queued),
        }
    }
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct TranscriptQuery {
    /// Continue from an earlier page's `end`.
    pub after: Option<u64>,
    /// Go back from an earlier page's `start`.
    pub before: Option<u64>,
    /// With `after`, wait up to this long, capped at 20000, for the conversation to go on past it.
    pub wait_ms: Option<u64>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AgentTranscriptQuery {
    pub machine_id: String,
    pub agent: String,
    /// Continue from an earlier page's `end`.
    pub after: Option<u64>,
    /// Go back from an earlier page's `start`.
    pub before: Option<u64>,
    /// With `after`, wait up to this long, capped at 20000, for the conversation to go on past it.
    pub wait_ms: Option<u64>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AgentQuery {
    pub machine_id: String,
    pub agent: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Skills {
    pub skills: Vec<Skill>,
}

/// A skill or command, as typed: `/name`, or `$name` for a Codex skill.
#[derive(Debug, Serialize, ToSchema)]
pub struct Skill {
    pub name: String,
    /// One line. Untrusted text.
    pub description: String,
    /// `repo`, `user`, `plugin` or `builtin`.
    pub source: String,
}

impl From<Vec<crate::proto::SkillInfo>> for Skills {
    fn from(list: Vec<crate::proto::SkillInfo>) -> Self {
        Self {
            skills: list
                .into_iter()
                .map(|s| Skill {
                    name: s.name,
                    description: s.description,
                    source: s.source,
                })
                .collect(),
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Changes {
    pub files: Vec<ChangedFile>,
    /// More files changed than are listed.
    pub truncated: bool,
}

impl From<ChangesResult> for Changes {
    fn from(c: ChangesResult) -> Self {
        Self {
            files: c
                .files
                .into_iter()
                .map(|f| ChangedFile {
                    path: f.path,
                    added: f.added,
                    deleted: f.deleted,
                    binary: f.binary,
                    size: f.size,
                })
                .collect(),
            truncated: c.truncated,
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct PromptRequest {
    pub text: String,
    #[serde(default)]
    pub request_id: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PromptResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_status: Option<String>,
}

impl From<PromptResult> for PromptResponse {
    fn from(p: PromptResult) -> Self {
        Self {
            agent_status: p.agent_status,
        }
    }
}

/// Something a message can go to: a session by id, or an agent Switchboard didn't start by
/// machine and name.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct TargetRef {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub machine_id: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct TargetView {
    /// `session` or `agent` (one Switchboard didn't start).
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub machine_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub label: String,
}

impl From<&Target> for TargetView {
    fn from(t: &Target) -> Self {
        match t {
            Target::Session {
                id,
                label,
                machine,
                agent,
            } => Self {
                kind: "session".into(),
                session_id: Some(id.clone()),
                machine_id: machine.clone(),
                agent: agent.clone(),
                label: label.clone(),
            },
            Target::Agent { machine, name } => Self {
                kind: "agent".into(),
                session_id: None,
                machine_id: machine.clone(),
                agent: Some(name.clone()),
                label: name.clone(),
            },
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct MessageRequest {
    pub text: String,
    /// Required, one per draft: a retried send with the same id is not sent twice.
    pub request_id: String,
    /// Where text that names no project goes.
    #[serde(default)]
    #[schema(nullable = false)]
    pub current: Option<TargetRef>,
    /// Answers a `choose_project`: start in this project.
    #[serde(default)]
    pub project_id: Option<String>,
    /// Answers a `choose_target`: send to this one.
    #[serde(default)]
    #[schema(nullable = false)]
    pub target: Option<TargetRef>,
    /// Up to 4 names from `POST /machines/{id}/images` on the agent's machine. Only for a message
    /// to a running agent, not one that starts a task.
    #[serde(default)]
    pub images: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct MessageChoice {
    pub label: String,
    /// Set for a project to start in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Set for something running to send to.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub target: Option<TargetView>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct MessageResponse {
    /// `started`, `sent`, `selected`, `choose_project`, `choose_target` or `refused`.
    pub outcome: String,
    /// What happened, or the question to answer, in a sentence.
    pub message: String,
    /// Where text that names no project goes from now on.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub current: Option<TargetView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub start: Option<StartResponse>,
    pub options: Vec<MessageChoice>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct MessagePreviewRequest {
    pub text: String,
    /// Where text that names no project goes.
    #[serde(default)]
    #[schema(nullable = false)]
    pub current: Option<TargetRef>,
}

/// Where a message would go, without sending it.
#[derive(Debug, Serialize, ToSchema)]
pub struct MessagePreview {
    /// `start`, `send`, `select`, `choose_project`, `choose_target` or `refused`.
    pub outcome: String,
    /// What sending would do, or the question sending would ask, in a sentence.
    pub message: String,
    /// For `send` and `select`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub target: Option<TargetView>,
    /// For `start`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// For `start`: the machine it would run on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    /// For `choose_project` and `choose_target`.
    pub options: Vec<MessageChoice>,
}

/// A Herdr agent Switchboard didn't start. It has no permission hooks, so its dialogs
/// are answered in Herdr.
#[derive(Debug, Serialize, ToSchema)]
pub struct AgentView {
    pub machine_id: String,
    /// `<herdr session>/<agent>` when the machine runs several Herdr sessions. An agent without
    /// a Herdr name goes by its pane id, e.g. `mono1/w1:p2`.
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub herdr_session: Option<String>,
    /// e.g. `claude` or `codex`, as Herdr reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// `idle`, `working`, `blocked`, `done` or `unknown`.
    pub agent_status: String,
    /// Its terminal title, usually what it's working on. Untrusted text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The label of the Herdr workspace (space) it runs in. Untrusted text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub space: Option<String>,
    /// `herdr` for a Herdr TUI agent, `hc` for one in the Herdr app, named `hc/<agent>`. Older
    /// hubs leave it out.
    #[schema(required = false)]
    pub backend: String,
    /// The id of the space it runs in, as on a session. Absent from an older hub or runner, and
    /// for an agent in the Herdr app outside every space.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub space_id: Option<String>,
    /// `POST /agents/rename` can rename it. False for one in the Herdr app whose name was fixed
    /// when it started or that shares its tab; rename those at the machine. Older hubs leave
    /// it out.
    #[schema(required = false)]
    pub can_rename: bool,
    /// For one in the Herdr app, its own name. `name` adds its address when another agent shares
    /// the name; inside its space this one is shown. Absent from an older hub or runner.
    /// Untrusted text.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub own_name: Option<String>,
    /// `POST /agents/close` can close it: an agent in the Herdr app. Older hubs and runners
    /// leave it out.
    #[schema(required = false)]
    pub can_close: bool,
}

/// Which Herdr hosts an agent, from the session it runs in.
pub fn backend(herdr_session: Option<&str>) -> &'static str {
    if herdr_session == Some(crate::proto::CORE_SERVER) {
        "hc"
    } else {
        "herdr"
    }
}

/// A Herdr app space.
#[derive(Debug, Serialize, ToSchema)]
pub struct SpaceView {
    pub machine_id: String,
    pub space_id: String,
    /// As `space` on its agents. Untrusted text.
    pub name: String,
    /// The folders its terminals are in, in tab order.
    pub folders: Vec<SpaceFolderView>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SpaceFolderView {
    /// `~/` for the home folder.
    pub path: String,
    /// The project it is a checkout of; absent when it's in none, so nothing can start there.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub project_id: Option<String>,
}

impl From<crate::hub::service::places::Space> for SpaceView {
    fn from(s: crate::hub::service::places::Space) -> Self {
        Self {
            machine_id: s.machine_id,
            space_id: s.space_id,
            name: s.name,
            folders: s
                .folders
                .into_iter()
                .map(|f| SpaceFolderView {
                    path: f.path,
                    project_id: f.project_id,
                })
                .collect(),
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Agents {
    pub agents: Vec<AgentView>,
    /// The Herdr app's spaces, those with no agent too, in the app's order, from the machines
    /// that can list them. Older hubs leave it out.
    #[schema(required = false)]
    pub spaces: Vec<SpaceView>,
    /// Agents Switchboard didn't start that ended in the last day, latest first. Older hubs
    /// leave it out.
    #[schema(required = false)]
    pub ended: Vec<EndedAgent>,
    /// With `activity=true`: every agent's last line, sessions' agents included, on the machines
    /// in `activity_machines`, one entry per agent. Older hubs leave it out.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub activity: Option<Vec<AgentActivityView>>,
    /// With `activity=true`: the machines `activity` covers. For an agent on any other machine,
    /// read its conversation instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub activity_machines: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AgentsQuery {
    /// Adds `activity` and `activity_machines`.
    #[serde(default)]
    pub activity: bool,
}

/// The first line of the last thing an agent said or did, as a tile shows it.
#[derive(Debug, Serialize, ToSchema)]
pub struct AgentActivityView {
    pub machine_id: String,
    /// As in `AgentView`; for a session's agent, its Herdr name.
    pub name: String,
    /// Set when the agent is a session's.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub session_id: Option<String>,
    /// At most about 200 characters, masked. Absent when the agent has said nothing yet.
    /// Untrusted text.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub line: Option<String>,
    /// When the line was written, as an RFC 3339 time from the agent's log.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub at: Option<String>,
    /// The model of its last reply as its log names it, e.g. `claude-opus-5-5` or
    /// `gpt-5.5-codex`. Absent before its first reply and from an older hub or runner.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub model: Option<String>,
}

/// An agent that has left its pane. Sessions Switchboard started keep their own records.
#[derive(Debug, Serialize, ToSchema)]
pub struct EndedAgent {
    pub machine_id: String,
    /// Its name when it ended, as in `AgentView`.
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub herdr_session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Its last terminal title. Untrusted text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The Herdr workspace or Herdr app space it last ran in, as in `AgentView`. Untrusted
    /// text. Absent for one that ended before spaces were recorded, and from older hubs.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub space: Option<String>,
    /// When the hub first saw it, in milliseconds.
    pub started_at: i64,
    pub ended_at: i64,
}

impl From<SeenAgentRecord> for EndedAgent {
    fn from(a: SeenAgentRecord) -> Self {
        Self {
            machine_id: a.machine_id,
            name: a.name,
            herdr_session: a.herdr_session,
            kind: a.kind,
            title: a.title,
            space: a.space,
            started_at: a.first_seen,
            ended_at: a.ended_at.unwrap_or(a.last_seen),
        }
    }
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AgentOutputQuery {
    pub machine_id: String,
    pub agent: String,
    /// Lines of output; defaults to 80, capped at 500.
    pub lines: Option<u32>,
    /// Only the screen as it is now. Reading further back makes Herdr scroll an idle agent's
    /// terminal on its machine, so a view that refreshes should ask for this.
    #[serde(default)]
    pub visible: bool,
    /// With `visible`, also the screen with its colours, in `ansi`.
    #[serde(default)]
    pub ansi: bool,
}

#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct StopRequest {
    /// Removes the worktree only if it is clean and merged.
    #[serde(default)]
    pub remove_worktree_if_clean: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct StopResponse {
    pub worktree_removed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kept_because: Option<String>,
    pub already_stopped: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DeleteResponse {
    pub worktree_removed: bool,
    /// Why the worktree was kept: uncommitted or unmerged work, or a failed removal.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub kept_because: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub branch: Option<String>,
    pub already_deleted: bool,
}

impl From<DeleteResult> for DeleteResponse {
    fn from(d: DeleteResult) -> Self {
        Self {
            worktree_removed: d.worktree_removed,
            kept_because: d.kept_because,
            branch: d.branch,
            already_deleted: d.already_deleted,
        }
    }
}

impl From<StopResult> for StopResponse {
    fn from(s: StopResult) -> Self {
        Self {
            worktree_removed: s.worktree_removed,
            kept_because: s.kept_because,
            already_stopped: s.already_stopped,
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct MuteRequest {
    pub muted: bool,
}

/// A new name: one line of 1 to 40 characters, without `/`. Masked like any other text.
#[derive(Debug, Deserialize, ToSchema)]
pub struct RenameSessionRequest {
    pub name: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct RenameAgentRequest {
    pub machine_id: String,
    /// The agent's name as listed.
    pub agent: String,
    /// In a Herdr terminal: a lowercase letter, then lowercase letters, digits, `-` or `_`, at
    /// most 32. In the Herdr app: as for a session, since it names the agent's tab.
    pub name: String,
    /// A lost response can be retried with this id.
    #[serde(default)]
    pub request_id: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CloseAgentRequest {
    pub machine_id: String,
    /// The agent's name as listed.
    pub agent: String,
    /// A lost response can be retried with this id.
    #[serde(default)]
    pub request_id: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CloseAgentResponse {
    pub closed: bool,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct RenameSpaceRequest {
    pub machine_id: String,
    /// The `herdr_session` of the session or agent that listed the space; `hc` for the Herdr app.
    #[serde(default)]
    pub herdr_session: Option<String>,
    pub space_id: String,
    pub name: String,
    #[serde(default)]
    pub request_id: Option<String>,
}

/// The name as it is now listed; for a session, its label.
#[derive(Debug, Serialize, ToSchema)]
pub struct RenameResponse {
    pub name: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct MuteResponse {
    pub muted: bool,
    pub notifies: bool,
}

// Approvals.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum DecisionKind {
    Allow,
    Deny,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ApprovalChallenge {
    pub nonce: String,
    pub expires_at: i64,
    pub message_version: u32,
    pub hub_id: String,
    pub device_id: String,
    pub approval_id: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct DecisionRequest {
    pub decision: DecisionKind,
    /// Required to allow: the nonce from the approval's challenge.
    #[serde(default)]
    pub nonce: Option<String>,
    /// Required to allow: DER ECDSA P-256 over SHA-256 of the approval message, base64url,
    /// made with the approval key. For a permission (version 1) the message is
    /// `switchboard-approval-v1`, then `hub=`, `device=`, `approval=`, `decision=allow`,
    /// `nonce=`, `expires=` lines, joined by `\n`. For a question or plan (version 3) it is the
    /// answer message: `switchboard-answer-v1`, then `hub=`, `device=`, `target=approval:<id>`,
    /// `occurrence=<id>`, `option=` (the choices joined by `,`), `label=` (SHA-256 hex of the
    /// chosen labels joined by `\n`), `request=`, `nonce=`, `expires=`.
    #[serde(default)]
    pub signature: Option<String>,
    #[serde(default)]
    pub message_version: Option<u32>,
    /// Required for a signed answer.
    #[serde(default)]
    pub request_id: Option<String>,
    /// For a question, the chosen option ids, one per question (several for a multi-select);
    /// a plan's only option is `allow`.
    #[serde(default)]
    pub choices: Option<Vec<String>>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DecisionResponse {
    pub session_id: String,
    pub approval_id: String,
    /// The recorded outcome, `allow` or `deny`. An allow that never reached the agent is a deny.
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// `delivered`, `not_delivered` or `unknown` (an allow may have run).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
    /// Already decided; nothing was sent again.
    pub replayed: bool,
}

impl From<DecideResult> for DecisionResponse {
    fn from(d: DecideResult) -> Self {
        Self {
            session_id: d.session_id,
            approval_id: d.approval_id,
            outcome: d.outcome.as_str().to_owned(),
            reason: d.reason,
            delivery: d.delivery.map(|d| d.as_str().to_owned()),
            replayed: d.replayed,
        }
    }
}

// Devices.

#[derive(Debug, Serialize, ToSchema)]
pub struct Device {
    pub id: String,
    pub name: String,
    /// `pending`, `active`, `rejected` or `revoked`.
    pub state: String,
    pub fingerprint: String,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<i64>,
    /// The device making this request.
    pub this_device: bool,
    pub push_enabled: bool,
}

impl Device {
    pub fn of(d: DeviceRecord, me: &str) -> Self {
        Self {
            this_device: d.id == me,
            push_enabled: d.push_token.is_some(),
            state: d.state.as_str().to_owned(),
            id: d.id,
            name: d.name,
            fingerprint: d.fingerprint,
            created_at: d.created_at,
            last_seen_at: d.last_seen_at,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum PushEnvironment {
    Sandbox,
    Production,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct PushTokenRequest {
    /// The APNs device token as hex, or the FCM registration token; null turns push off for
    /// this device.
    #[serde(default)]
    pub token: Option<String>,
    /// For APNs; an FCM token ignores it.
    pub environment: PushEnvironment,
    /// Which service the token is for; Apple's when absent.
    #[serde(default)]
    #[schema(nullable = false)]
    pub provider: Option<PushProviderKind>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct LiveRegistrationRequest {
    /// iOS: the P-256 key-agreement key boards are sealed to, SEC1 uncompressed, base64url.
    #[serde(default)]
    pub live_key: Option<String>,
    /// iOS 17.2 and later: the push-to-start token, as hex.
    #[serde(default)]
    pub start_token: Option<String>,
    /// iOS: the running card's update token, as hex; null when no card is running.
    #[serde(default)]
    pub activity_token: Option<String>,
    /// Unix seconds the running card started.
    #[serde(default)]
    pub activity_started_at: Option<i64>,
    /// When the card shows; `working` when absent.
    #[serde(default)]
    #[schema(nullable = false)]
    pub mode: Option<LiveMode>,
}

/// When a phone's lock-screen card shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum LiveMode {
    /// While something works or waits; it ends fifteen minutes after everything is idle.
    Working,
    /// Always, with "All quiet" when nothing runs. iOS renews it before its eight-hour limit.
    Always,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LiveWaitingView {
    /// The agent's Herdr name.
    pub name: String,
    pub space: Option<String>,
    /// Unix seconds it has waited since.
    pub since: i64,
    /// It stopped on an error rather than asking.
    pub error: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LiveBoardView {
    /// Unix seconds the board was built.
    pub at: i64,
    /// Longest wait first, at most two.
    pub waiting: Vec<LiveWaitingView>,
    /// How many more wait.
    pub more: u32,
    pub running: Vec<String>,
    /// Running agents beyond the named ones.
    pub running_more: u32,
    pub idle: u32,
    /// An agent that finished within the last minute.
    pub finished: Option<String>,
    pub finished_at: Option<i64>,
}

impl From<crate::live::Board> for LiveBoardView {
    fn from(b: crate::live::Board) -> Self {
        Self {
            at: b.at,
            waiting: b
                .waiting
                .into_iter()
                .map(|w| LiveWaitingView {
                    name: w.name,
                    space: w.space,
                    since: w.since,
                    error: w.error,
                })
                .collect(),
            more: b.more,
            running: b.running,
            running_more: b.running_more,
            idle: b.idle,
            finished: b.finished,
            finished_at: b.finished_at,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum PushProviderKind {
    Apns,
    Fcm,
}

fn enum_str<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into())
}

/// A dialog on an agent's screen. Masked; the ids are opaque.
#[derive(Debug, Serialize, ToSchema)]
pub struct Dialog {
    /// `question`, `plan`, `permission`, or `other` for a list no recogniser knows.
    pub kind: String,
    pub prompt: String,
    pub options: Vec<DialogOption>,
    /// The option the screen has selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected: Option<String>,
    pub occurrence_id: String,
    /// It can be answered from the phone now; otherwise answer it in Herdr.
    pub answerable: bool,
    /// Why not: `read_only`, `hooked` (answered as an approval instead),
    /// `hook_pending`, `hook_failed`, `not_blocked` or `answered`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// When the agent asked several questions together: one per question, in order, to show as
    /// tabs. Claude's ends with its `Submit` tab. Empty otherwise, and absent from older hubs.
    #[serde(default)]
    pub steps: Vec<DialogStep>,
    /// The group's previous question can be shown again, with `/agents/dialog/back`. Absent
    /// from older hubs.
    #[serde(default)]
    pub can_go_back: bool,
}

/// One question of a group asked together.
#[derive(Debug, Serialize, ToSchema)]
pub struct DialogStep {
    /// The agent's short name for the question, or its number.
    pub label: String,
    /// It has an answer already. Codex doesn't say, so its steps are never marked.
    pub answered: bool,
    /// The dialog shows this one now. Claude marks its open tab only in colour, so there it is
    /// the first unanswered question, and no step is marked when that can't be told.
    pub current: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DialogOption {
    pub id: String,
    pub label: String,
    /// Explanation shown under the option, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// SHA-256 hex of `label`; an answer signs and repeats it.
    pub label_sha256: String,
    /// Choosing it needs no signature.
    pub is_deny: bool,
    /// It may be chosen from the phone; the others are shown for context.
    pub offered: bool,
    /// It answers one question of a group and submits nothing, so it needs no signature either.
    /// The choice that submits the group is signed. Absent from older hubs.
    #[serde(default)]
    pub provisional: bool,
}

impl From<DialogView> for Dialog {
    fn from(d: DialogView) -> Self {
        let kind = serde_json::to_value(d.kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        Self {
            kind,
            prompt: d.prompt,
            options: d
                .options
                .into_iter()
                .map(|o| DialogOption {
                    id: o.id,
                    label: o.label,
                    detail: o.detail,
                    label_sha256: o.label_sha256,
                    is_deny: o.is_deny,
                    offered: o.offered,
                    provisional: o.provisional,
                })
                .collect(),
            selected: d.selected,
            occurrence_id: d.occurrence,
            answerable: d.answerable,
            reason: d.reason,
            steps: d
                .steps
                .into_iter()
                .map(|s| DialogStep {
                    label: s.label,
                    answered: s.answered,
                    current: s.current,
                })
                .collect(),
            can_go_back: d.back,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AgentDialog {
    pub machine_id: String,
    pub agent: String,
    /// None when the screen shows no dialog Switchboard recognises; show the screen instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub dialog: Option<Dialog>,
    /// The agent is waiting on its owner. With no `dialog`, it waits on something the phone
    /// can't show as options: say so and offer the screen. Absent from older hubs.
    #[serde(default)]
    pub waiting: bool,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct DialogChallengeRequest {
    pub machine_id: String,
    pub agent: String,
    pub occurrence_id: String,
}

/// What an answer signs, as `switchboard-answer-v1` (message version 3): `hub=`, `device=`,
/// `target=agent:<machine_id>/<agent>`, `occurrence=`, `option=`, `label=` (the option's
/// `label_sha256`), `request=`, `nonce=`, `expires=` lines, joined by `\n`.
#[derive(Debug, Serialize, ToSchema)]
pub struct DialogChallenge {
    pub nonce: String,
    pub expires_at: i64,
    pub message_version: u32,
    pub hub_id: String,
    pub device_id: String,
    pub target: String,
    pub occurrence_id: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct DialogAnswerRequest {
    pub machine_id: String,
    pub agent: String,
    pub occurrence_id: String,
    pub option_id: String,
    pub label_sha256: String,
    /// Replays return the recorded outcome; required with a signature.
    #[serde(default)]
    pub request_id: Option<String>,
    /// Required for any option but the deny: the nonce from the dialog's challenge.
    #[serde(default)]
    pub nonce: Option<String>,
    /// DER ECDSA P-256 over SHA-256 of the answer message, base64url, by the approval key.
    #[serde(default)]
    pub signature: Option<String>,
    #[serde(default)]
    pub message_version: Option<u32>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct DialogBackRequest {
    pub machine_id: String,
    pub agent: String,
    /// The dialog being shown, so a stale tap moves nothing.
    pub occurrence_id: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DialogBackResponse {
    /// `moved`: the previous question shows.
    pub outcome: String,
    /// The dialog now showing, which saves reading it again. Absent when the hub's runner didn't
    /// say; read the dialog then.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub dialog: Option<Dialog>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DialogAnswerResponse {
    /// `answered`: the dialog closed after the Enter.
    pub outcome: String,
    pub operation_id: String,
    /// Already answered with this request id; nothing was sent again.
    pub replayed: bool,
    /// The dialog the screen shows after the answer, such as the next question of a group, which
    /// saves reading it again. Absent when nothing shows, on a replay, and from older hubs.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub next: Option<Dialog>,
}

/// What a `waiting` push named.
#[derive(Debug, Serialize, ToSchema)]
pub struct Attention {
    pub id: String,
    /// `open`, `answered`, `gone` (the agent moved on or was replaced) or `expired`.
    pub state: String,
    pub machine_id: String,
    pub agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// While open, the dialog it waits at, if one is recognised.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub dialog: Option<Dialog>,
    /// Whether the agent now under `agent` is the one that asked. False once it ended or another
    /// agent took the name, so a client shouldn't open it; left out when the hub can't tell.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub same_agent: Option<bool>,
}
