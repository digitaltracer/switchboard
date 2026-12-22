//! The app API under `/app/v1`: REST and long-polls over the session service, for the phone
//! apps. Device tokens work here only, never on the bots' MCP endpoint. The OpenAPI spec is
//! generated from these handlers and committed as `api/openapi.json`.

pub mod openapi;
pub mod types;

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{FromRequestParts, Path, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use tokio::time::Instant;

use super::route::{self, Route, Target};
use super::service::{self, Caller, HubError, MAX_WAIT, SessionService};
use crate::agents::claude::answers;
use crate::auth::device::{
    ANSWER_MESSAGE_VERSION, AnswerFields, AuthError, ClaimRequest, Devices, MESSAGE_VERSION,
    label_sha256,
};
use crate::cli::Agent;
use crate::proto::auth::bearer;
use crate::proto::{AgentPromptOutcome, ErrorCode, StartBackend, WorktreeLocation};
use crate::store::{AnswerProof, DeviceRecord, DeviceState, PushEnv, PushProvider};
use types::*;

pub const PREFIX: &str = "/app/v1";
pub const API_VERSION: u32 = 1;
/// The oldest app build served; raise it only for a change old builds can't survive.
pub const MIN_CLIENT_BUILD: u32 = 1;
/// The header an app sends with its build number.
pub const BUILD_HEADER: &str = "x-switchboard-build";
const PAIR_POLL: Duration = Duration::from_millis(500);
const DEFAULT_OUTPUT_LINES: u32 = 80;

#[derive(Clone)]
pub struct AppState {
    pub svc: Arc<SessionService>,
    pub devices: Arc<Devices>,
}

pub fn routes(state: AppState) -> Router {
    let api = Router::new()
        .route("/pair", post(pair))
        .route("/pair/{device_id}", get(pair_status))
        .route("/auth/challenge", post(token_challenge))
        .route("/auth/token", post(issue_token))
        .route("/projects", get(list_projects))
        .route("/machines", get(list_machines))
        .route("/machines/{id}/start-options", get(get_start_options))
        .route("/machines/{id}/images", post(put_image))
        .route("/sessions", get(list_sessions).post(start_session))
        .route("/sessions/{id}", get(get_session))
        .route("/sessions/{id}/output", get(get_output))
        .route("/sessions/{id}/changes", get(get_changes))
        .route("/sessions/{id}/diff", get(get_diff))
        .route("/sessions/{id}/transcript", get(get_transcript))
        .route("/sessions/{id}/image", get(get_session_image))
        .route("/sessions/{id}/skills", get(get_skills))
        .route("/sessions/{id}/prompt", post(prompt_session))
        .route("/sessions/{id}/stop", post(stop_session))
        .route("/sessions/{id}/delete", post(delete_session))
        .route("/sessions/{id}/mute", put(mute_session))
        .route("/sessions/{id}/rename", post(rename_session))
        .route("/agents/rename", post(rename_agent))
        .route("/agents/close", post(close_agent))
        .route("/spaces/rename", post(rename_space))
        .route("/operations/{request_id}", get(get_operation))
        .route("/approvals/{id}/challenge", post(approval_challenge))
        .route("/approvals/{id}/decision", post(decide_approval))
        .route("/devices", get(list_devices))
        .route("/devices/{id}", delete(revoke_device))
        .route("/devices/self/push", put(set_push_token))
        .route("/devices/self/live", put(set_live).delete(clear_live))
        .route("/live", get(get_live))
        .route("/ship-buttons", get(get_ship_buttons).put(set_ship_buttons))
        .route("/activity", get(get_activity))
        .route("/activity/summary", post(post_activity_summary))
        .route(
            "/settings/away",
            get(get_away_settings).put(set_away_settings),
        )
        .route(
            "/settings/images",
            get(get_image_settings).put(set_image_settings),
        )
        .route(
            "/settings/worktrees",
            get(get_worktree_settings).put(set_worktree_settings),
        )
        .layer(middleware::from_fn(check_build))
        .route("/messages", post(post_message))
        .route("/messages/preview", post(preview_message))
        .route("/agents", get(list_agents))
        .route("/agents/output", get(get_agent_output))
        .route("/agents/transcript", get(get_agent_transcript))
        .route("/agents/image", get(get_agent_image))
        .route("/agents/skills", get(get_agent_skills))
        .route("/agents/dialog", get(get_agent_dialog))
        .route("/agents/dialog/challenge", post(dialog_challenge))
        .route("/agents/dialog/answer", post(answer_dialog))
        .route("/agents/dialog/back", post(dialog_back))
        .route("/attention/{id}", get(get_attention))
        .route("/meta", get(get_meta));
    Router::new().nest(PREFIX, api).with_state(state)
}

/// Builds older than `MIN_CLIENT_BUILD` get `426 client_too_old`; `/meta` always answers.
async fn check_build(req: Request, next: Next) -> Response {
    let build = req
        .headers()
        .get(BUILD_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u32>().ok());
    if build.is_some_and(|b| b < MIN_CLIENT_BUILD) {
        return AppError::new(
            StatusCode::UPGRADE_REQUIRED,
            "client_too_old",
            format!("this hub needs app build {MIN_CLIENT_BUILD} or later"),
        )
        .into_response();
    }
    next.run(req).await
}

// Errors.

pub struct AppError {
    status: StatusCode,
    body: ErrorBody,
}

impl AppError {
    fn new(status: StatusCode, code: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            body: ErrorBody {
                code: code.to_owned(),
                message: message.into(),
                operation_id: None,
                session_id: None,
            },
        }
    }
}

fn status_for(code: &str) -> StatusCode {
    match code {
        "invalid_token" => StatusCode::UNAUTHORIZED,
        "approve_not_allowed" | "images_off" => StatusCode::FORBIDDEN,
        "unknown_session" | "unknown_approval" | "unknown_device" | "unknown_operation"
        | "unknown_attention" | "not_found" => StatusCode::NOT_FOUND,
        "session_not_running"
        | "request_id_reused"
        | "answer_in_herdr"
        | "agent_blocked"
        | "dialog_changed"
        | "backend_unavailable"
        | "name_taken"
        | "runner_too_old" => StatusCode::CONFLICT,
        "rate_limited" | "busy" => StatusCode::TOO_MANY_REQUESTS,
        "machine_offline" | "reconciling" => StatusCode::SERVICE_UNAVAILABLE,
        "outcome_unknown" | "deadline_exceeded" => StatusCode::GATEWAY_TIMEOUT,
        "internal" | "herdr" => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::BAD_REQUEST,
    }
}

impl From<HubError> for AppError {
    fn from(e: HubError) -> Self {
        let code = e.code();
        let mut err = AppError::new(status_for(&code), &code, e.to_string());
        if let HubError::OutcomeUnknown {
            operation_id,
            session_id,
        } = e
        {
            err.body.operation_id = Some(operation_id);
            err.body.session_id = session_id;
        }
        err
    }
}

impl From<AuthError> for AppError {
    fn from(e: AuthError) -> Self {
        let code = e.code();
        AppError::new(status_for(code), code, e.to_string())
    }
}

impl From<crate::store::StoreError> for AppError {
    fn from(e: crate::store::StoreError) -> Self {
        HubError::from(e).into()
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        if self.status.is_server_error() {
            tracing::warn!(code = %self.body.code, message = %self.body.message, "app API error");
        }
        (self.status, Json(ApiError { error: self.body })).into_response()
    }
}

type ApiResult<T> = Result<Json<T>, AppError>;

/// The device behind the request's bearer token.
pub struct DeviceAuth(pub DeviceRecord);

impl DeviceAuth {
    fn caller(&self) -> Caller {
        Caller::app(&self.0.id)
    }
}

impl FromRequestParts<AppState> for DeviceAuth {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, AppError> {
        let token = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(bearer)
            .ok_or(AuthError::InvalidToken)?;
        Ok(DeviceAuth(state.devices.authenticate(token).await?))
    }
}

fn wait(ms: Option<u64>) -> Duration {
    Duration::from_millis(ms.unwrap_or(0)).min(MAX_WAIT)
}

fn bad(message: &str) -> AppError {
    AppError::new(StatusCode::BAD_REQUEST, "bad_request", message)
}

// Handlers. Each `utoipa::path` is the contract; `operation_id` names the generated client call.

#[utoipa::path(get, path = "/app/v1/meta", tag = "meta",
    responses((status = 200, description = "OK", body = Meta)))]
pub async fn get_meta(State(st): State<AppState>) -> ApiResult<Meta> {
    Ok(Json(Meta {
        api_version: API_VERSION,
        hub_id: st.devices.hub_id().await?,
        min_client_build: MIN_CLIENT_BUILD,
        message_version: MESSAGE_VERSION,
        max_wait_ms: MAX_WAIT.as_millis() as u64,
    }))
}

#[utoipa::path(post, path = "/app/v1/pair", tag = "pairing", request_body = PairRequest,
    responses((status = 200, description = "OK", body = PairResponse), (status = 400, description = "Bad request", body = ApiError),
              (status = 429, description = "Rate limited", body = ApiError)))]
pub async fn pair(
    State(st): State<AppState>,
    Json(req): Json<PairRequest>,
) -> ApiResult<PairResponse> {
    let claimed = st
        .devices
        .claim(ClaimRequest {
            code: &req.code,
            name: &req.name,
            auth_key: &req.auth_key,
            approval_key: &req.approval_key,
            client_build: req.client_build,
        })
        .await?;
    Ok(Json(PairResponse {
        device_id: claimed.device_id,
        fingerprint: claimed.fingerprint,
        hub_id: claimed.hub_id,
        state: DeviceState::Pending.as_str().to_owned(),
    }))
}

#[utoipa::path(get, path = "/app/v1/pair/{device_id}", tag = "pairing",
    params(("device_id" = String, Path), PairWaitQuery),
    responses((status = 200, description = "OK", body = PairStatus), (status = 404, description = "Not found", body = ApiError)))]
pub async fn pair_status(
    State(st): State<AppState>,
    Path(device_id): Path<String>,
    Query(q): Query<PairWaitQuery>,
) -> ApiResult<PairStatus> {
    let deadline = Instant::now() + wait(q.wait_ms);
    loop {
        let d = st
            .devices
            .device(&device_id)
            .await?
            .ok_or(AuthError::UnknownDevice)?;
        if d.state != DeviceState::Pending || Instant::now() >= deadline {
            return Ok(Json(PairStatus {
                state: d.state.as_str().to_owned(),
            }));
        }
        tokio::time::sleep(PAIR_POLL.min(deadline - Instant::now())).await;
    }
}

#[utoipa::path(post, path = "/app/v1/auth/challenge", tag = "auth",
    request_body = TokenChallengeRequest,
    responses((status = 200, description = "OK", body = Challenge), (status = 404, description = "Not found", body = ApiError)))]
pub async fn token_challenge(
    State(st): State<AppState>,
    Json(req): Json<TokenChallengeRequest>,
) -> ApiResult<Challenge> {
    let ch = st.devices.token_challenge(&req.device_id).await?;
    Ok(Json(Challenge {
        nonce: ch.nonce,
        expires_at: ch.expires_at,
        message_version: MESSAGE_VERSION,
        hub_id: st.devices.hub_id().await?,
        device_id: ch.device_id,
    }))
}

#[utoipa::path(post, path = "/app/v1/auth/token", tag = "auth", request_body = TokenRequest,
    responses((status = 200, description = "OK", body = TokenResponse), (status = 400, description = "Bad request", body = ApiError),
              (status = 404, description = "Not found", body = ApiError)))]
pub async fn issue_token(
    State(st): State<AppState>,
    Json(req): Json<TokenRequest>,
) -> ApiResult<TokenResponse> {
    let t = st
        .devices
        .issue_token(
            &req.device_id,
            &req.nonce,
            &req.signature,
            req.message_version,
        )
        .await?;
    Ok(Json(TokenResponse {
        access_token: t.access_token,
        expires_at: t.expires_at,
    }))
}

#[utoipa::path(get, path = "/app/v1/projects", tag = "sessions", security(("device_token" = [])),
    responses((status = 200, description = "OK", body = Vec<Project>), (status = 401, description = "Missing or expired device token", body = ApiError)))]
pub async fn list_projects(State(st): State<AppState>, _d: DeviceAuth) -> ApiResult<Vec<Project>> {
    Ok(Json(
        st.svc.projects().into_iter().map(Into::into).collect(),
    ))
}

#[utoipa::path(get, path = "/app/v1/machines", tag = "sessions", security(("device_token" = [])),
    responses((status = 200, description = "OK", body = Vec<Machine>), (status = 401, description = "Missing or expired device token", body = ApiError)))]
pub async fn list_machines(State(st): State<AppState>, _d: DeviceAuth) -> ApiResult<Vec<Machine>> {
    let default = st.svc.default_machine().to_owned();
    Ok(Json(
        st.svc
            .machines()
            .into_iter()
            .map(|m| Machine::of(m, &default))
            .collect(),
    ))
}

#[utoipa::path(get, path = "/app/v1/machines/{id}/start-options", tag = "sessions",
    security(("device_token" = [])), params(("id" = String, Path)),
    responses((status = 200, description = "OK", body = StartOptions), (status = 400, description = "Unknown machine", body = ApiError),
              (status = 503, description = "Machine offline", body = ApiError)))]
/// Where a new session on this machine opens, and whether the Herdr app or a Herdr terminal can
/// take one now. Read-only.
pub async fn get_start_options(
    State(st): State<AppState>,
    _d: DeviceAuth,
    Path(id): Path<String>,
) -> ApiResult<StartOptions> {
    let (o, projects) = tokio::try_join!(st.svc.start_options(&id), st.svc.project_places(&id))?;
    Ok(Json(StartOptions {
        projects: projects.map(|ps| ps.into_iter().map(Into::into).collect()),
        ..StartOptions::of(id, o)
    }))
}

#[utoipa::path(get, path = "/app/v1/sessions", tag = "sessions", security(("device_token" = [])),
    params(WaitQuery),
    responses((status = 200, description = "OK", body = Sessions), (status = 401, description = "Missing or expired device token", body = ApiError)))]
pub async fn list_sessions(
    State(st): State<AppState>,
    _d: DeviceAuth,
    Query(q): Query<WaitQuery>,
) -> ApiResult<Sessions> {
    Ok(Json(
        st.svc
            .list_wait(q.after_revision, wait(q.wait_ms))
            .await?
            .into(),
    ))
}

#[utoipa::path(post, path = "/app/v1/sessions", tag = "sessions", security(("device_token" = [])),
    request_body = types::StartRequest,
    responses((status = 200, description = "OK", body = StartResponse), (status = 400, description = "Bad request", body = ApiError),
              (status = 409, description = "The chosen backend can't take a session there now", body = ApiError),
              (status = 503, description = "Machine offline or reconciling", body = ApiError), (status = 504, description = "Outcome unknown", body = ApiError)))]
pub async fn start_session(
    State(st): State<AppState>,
    d: DeviceAuth,
    Json(req): Json<types::StartRequest>,
) -> ApiResult<StartResponse> {
    if req.request_id.trim().is_empty() {
        return Err(bad("request_id is required"));
    }
    let agent = match req.agent.as_deref() {
        None => None,
        Some("claude") => Some(Agent::Claude),
        Some("codex") => Some(Agent::Codex),
        Some(other) => return Err(bad(&format!("unknown agent {other:?}"))),
    };
    let backend = match req.backend.as_deref() {
        None => None,
        Some(b) => {
            Some(StartBackend::parse(b).ok_or_else(|| bad(&format!("unknown backend {b:?}")))?)
        }
    };
    let place = match (req.folder, req.worktree) {
        (Some(_), Some(_)) => return Err(bad("give a folder or a new worktree, not both")),
        (Some(f), None) => service::StartPlace::Folder(f),
        (None, Some(name)) => service::StartPlace::Worktree(name),
        (None, None) => service::StartPlace::Project,
    };
    let r = st
        .svc
        .start(
            &d.caller(),
            service::StartRequest {
                project_id: req.project_id,
                prompt: req.prompt,
                machine_id: req.machine_id,
                agent,
                notify: req.notify,
                request_id: Some(req.request_id),
                backend,
                space_id: req.space_id,
                place,
            },
        )
        .await?;
    Ok(Json(r.into()))
}

#[utoipa::path(get, path = "/app/v1/operations/{request_id}", tag = "sessions",
    security(("device_token" = [])), params(("request_id" = String, Path)),
    responses((status = 200, description = "OK", body = OperationStatus), (status = 404, description = "Not found", body = ApiError)))]
pub async fn get_operation(
    State(st): State<AppState>,
    _d: DeviceAuth,
    Path(request_id): Path<String>,
) -> ApiResult<OperationStatus> {
    let op = st
        .svc
        .store()
        .get_operation(&request_id)
        .await?
        .ok_or_else(|| {
            AppError::new(
                StatusCode::NOT_FOUND,
                "unknown_operation",
                "no request with this id reached the hub",
            )
        })?;
    Ok(Json(op.into()))
}

#[utoipa::path(get, path = "/app/v1/sessions/{id}", tag = "sessions",
    security(("device_token" = [])), params(("id" = String, Path), WaitQuery),
    responses((status = 200, description = "OK", body = Session), (status = 404, description = "Not found", body = ApiError)))]
pub async fn get_session(
    State(st): State<AppState>,
    _d: DeviceAuth,
    Path(id): Path<String>,
    Query(q): Query<WaitQuery>,
) -> ApiResult<Session> {
    Ok(Json(
        st.svc
            .get(&id, q.after_revision, wait(q.wait_ms))
            .await?
            .into(),
    ))
}

#[utoipa::path(get, path = "/app/v1/sessions/{id}/output", tag = "sessions",
    security(("device_token" = [])), params(("id" = String, Path), OutputQuery),
    responses((status = 200, description = "OK", body = Output), (status = 404, description = "Not found", body = ApiError),
              (status = 409, description = "The session has ended (`session_not_running`); its agent is no longer read", body = ApiError),
              (status = 503, description = "Machine offline or reconciling", body = ApiError)))]
pub async fn get_output(
    State(st): State<AppState>,
    _d: DeviceAuth,
    Path(id): Path<String>,
    Query(q): Query<OutputQuery>,
) -> ApiResult<Output> {
    let r = if q.visible {
        st.svc.read_screen(&id, q.ansi).await?
    } else {
        st.svc
            .read_history(&id, q.lines.unwrap_or(DEFAULT_OUTPUT_LINES))
            .await?
    };
    Ok(Json(Output {
        text: r.text,
        truncated: r.truncated,
        ansi: r.ansi,
    }))
}

#[utoipa::path(get, path = "/app/v1/sessions/{id}/changes", tag = "sessions",
    security(("device_token" = [])), params(("id" = String, Path)),
    responses((status = 200, description = "OK", body = Changes), (status = 404, description = "Not found", body = ApiError),
              (status = 503, description = "Machine offline or reconciling", body = ApiError)))]
/// Files the session's worktree changed since it started, committed or not. Read-only.
pub async fn get_changes(
    State(st): State<AppState>,
    _d: DeviceAuth,
    Path(id): Path<String>,
) -> ApiResult<Changes> {
    Ok(Json(st.svc.changes(&id).await?.into()))
}

#[utoipa::path(get, path = "/app/v1/sessions/{id}/diff", tag = "sessions",
    security(("device_token" = [])), params(("id" = String, Path), DiffQuery),
    responses((status = 200, description = "OK", body = FileDiffView), (status = 400, description = "Not one of the session's changed files, or the runner is too old", body = ApiError),
              (status = 404, description = "Not found", body = ApiError), (status = 503, description = "Machine offline", body = ApiError)))]
/// One changed file's unified diff since the session started, a page of hunks at a time.
/// Read-only and masked; a binary file gives its size, a secrets file nothing.
pub async fn get_diff(
    State(st): State<AppState>,
    _d: DeviceAuth,
    Path(id): Path<String>,
    Query(q): Query<DiffQuery>,
) -> ApiResult<FileDiffView> {
    Ok(Json(st.svc.diff(&id, &q.path, q.from).await?.into()))
}

#[utoipa::path(get, path = "/app/v1/sessions/{id}/transcript", tag = "sessions",
    security(("device_token" = [])), params(("id" = String, Path), TranscriptQuery),
    responses((status = 200, description = "OK", body = Transcript), (status = 400, description = "Not a Claude agent", body = ApiError),
              (status = 404, description = "Not found", body = ApiError), (status = 409, description = "The session has ended (`session_not_running`); its agent is no longer read", body = ApiError),
              (status = 503, description = "Machine offline", body = ApiError)))]
/// The session's conversation from its agent's own log, a page at a time. Read-only.
pub async fn get_transcript(
    State(st): State<AppState>,
    _d: DeviceAuth,
    Path(id): Path<String>,
    Query(q): Query<TranscriptQuery>,
) -> ApiResult<Transcript> {
    Ok(Json(
        st.svc
            .transcript(&id, q.after, q.before, q.wait_ms)
            .await?
            .into(),
    ))
}

#[utoipa::path(get, path = "/app/v1/sessions/{id}/skills", tag = "sessions",
    security(("device_token" = [])), params(("id" = String, Path)),
    responses((status = 200, description = "OK", body = Skills), (status = 404, description = "Not found", body = ApiError),
              (status = 409, description = "The session has ended (`session_not_running`); its agent is no longer read", body = ApiError),
              (status = 503, description = "Machine offline", body = ApiError)))]
/// The skills and commands the session's agent can run, for a `/` picker. Names and one-line
/// descriptions only, masked.
pub async fn get_skills(
    State(st): State<AppState>,
    _d: DeviceAuth,
    Path(id): Path<String>,
) -> ApiResult<Skills> {
    Ok(Json(st.svc.session_skills(&id).await?.into()))
}

#[utoipa::path(get, path = "/app/v1/agents/skills", tag = "agents",
    security(("device_token" = [])), params(AgentQuery),
    responses((status = 200, description = "OK", body = Skills), (status = 404, description = "Not found", body = ApiError),
              (status = 503, description = "Machine offline", body = ApiError)))]
/// As the session's, for an agent Switchboard didn't start.
pub async fn get_agent_skills(
    State(st): State<AppState>,
    _d: DeviceAuth,
    Query(q): Query<AgentQuery>,
) -> ApiResult<Skills> {
    Ok(Json(
        st.svc.agent_skills(&q.machine_id, &q.agent).await?.into(),
    ))
}

#[utoipa::path(post, path = "/app/v1/sessions/{id}/prompt", tag = "sessions",
    security(("device_token" = [])), params(("id" = String, Path)), request_body = PromptRequest,
    responses((status = 200, description = "OK", body = PromptResponse), (status = 409, description = "Conflict", body = ApiError)))]
pub async fn prompt_session(
    State(st): State<AppState>,
    d: DeviceAuth,
    Path(id): Path<String>,
    Json(req): Json<PromptRequest>,
) -> ApiResult<PromptResponse> {
    let r = st
        .svc
        .prompt(&d.caller(), &id, &req.text, req.request_id.as_deref())
        .await?;
    Ok(Json(r.into()))
}

#[utoipa::path(post, path = "/app/v1/messages", tag = "messages",
    security(("device_token" = [])), request_body = MessageRequest,
    responses((status = 200, description = "Started, sent, a question, or a refusal with its reason", body = MessageResponse),
              (status = 404, description = "Not found", body = ApiError),
              (status = 503, description = "Machine offline or reconciling", body = ApiError), (status = 504, description = "Outcome unknown", body = ApiError)))]
/// One message, routed as WhatsApp routes it: a named project starts a session there, `use <x>`
/// picks something running, and anything else goes to `current`.
pub async fn post_message(
    State(st): State<AppState>,
    d: DeviceAuth,
    Json(req): Json<MessageRequest>,
) -> ApiResult<MessageResponse> {
    if req.request_id.trim().is_empty() {
        return Err(bad("request_id is required"));
    }
    let current = match &req.current {
        Some(t) => Some(resolve(&st.svc, t).await?),
        None => None,
    };
    let r = match (&req.project_id, &req.target) {
        (Some(p), _) => {
            if st.svc.config().project(p).is_none() {
                return Err(bad(&format!("unknown project {p:?}")));
            }
            st.svc.start_route(p, &req.text)
        }
        (None, Some(t)) => Route::Send {
            target: resolve(&st.svc, t).await?,
            text: req.text.clone(),
        },
        (None, None) => st.svc.route(&req.text, current.as_ref()).await?,
    };
    Ok(Json(
        follow(
            &st.svc,
            &d.caller(),
            r,
            &req.request_id,
            current,
            &req.images,
        )
        .await?,
    ))
}

#[utoipa::path(post, path = "/app/v1/messages/preview", tag = "messages",
    security(("device_token" = [])), request_body = MessagePreviewRequest,
    responses((status = 200, description = "OK", body = MessagePreview), (status = 400, description = "Bad request", body = ApiError)))]
/// Where `/messages` would send this text, without starting or sending anything.
pub async fn preview_message(
    State(st): State<AppState>,
    _d: DeviceAuth,
    Json(req): Json<MessagePreviewRequest>,
) -> ApiResult<MessagePreview> {
    let current = match &req.current {
        Some(t) => Some(resolve(&st.svc, t).await?),
        None => None,
    };
    let r = st.svc.route(&req.text, current.as_ref()).await?;
    Ok(Json(preview(&st.svc, r)))
}

fn preview(svc: &SessionService, r: Route) -> MessagePreview {
    let p = |outcome: &str, message: String| MessagePreview {
        outcome: outcome.into(),
        message,
        target: None,
        project_id: None,
        machine_id: None,
        options: vec![],
    };
    match r {
        Route::Start {
            project_id,
            machine_id,
            ..
        } => {
            let machine = machine_id.unwrap_or_else(|| svc.default_machine().to_owned());
            MessagePreview {
                project_id: Some(project_id.clone()),
                machine_id: Some(machine.clone()),
                ..p(
                    "start",
                    format!("Starts a new session in {project_id} on {machine}."),
                )
            }
        }
        Route::Send { target, .. } => MessagePreview {
            target: Some((&target).into()),
            ..p("send", format!("Sends to {}.", target.label()))
        },
        Route::Select(target) => MessagePreview {
            target: Some((&target).into()),
            ..p(
                "select",
                format!(
                    "Makes {} where messages that name no project go.",
                    target.label()
                ),
            )
        },
        Route::ChooseProject {
            question, options, ..
        } => MessagePreview {
            options: options
                .into_iter()
                .map(|p| MessageChoice {
                    label: p.clone(),
                    project_id: Some(p),
                    target: None,
                })
                .collect(),
            ..p("choose_project", question)
        },
        Route::ChooseTarget { options, .. } => MessagePreview {
            options: options
                .iter()
                .map(|t| MessageChoice {
                    label: t.label().to_owned(),
                    project_id: None,
                    target: Some(t.into()),
                })
                .collect(),
            ..p("choose_target", "That matches more than one. Which?".into())
        },
        Route::Refuse(why) => p("refused", why),
    }
}

async fn resolve(svc: &SessionService, t: &TargetRef) -> Result<Target, AppError> {
    match (&t.session_id, &t.machine_id, &t.agent) {
        (Some(id), ..) => {
            let s = svc.get(id, None, Duration::ZERO).await?;
            Ok(Target::Session {
                label: route::label(&s.project_id, &s.id, s.name.as_deref()),
                id: s.id,
                machine: s.machine_id,
                agent: s.agent_name,
            })
        }
        (None, Some(machine), Some(name)) => Ok(Target::Agent {
            machine: machine.clone(),
            name: name.clone(),
        }),
        _ => Err(bad(
            "a target is a session_id, or a machine_id with an agent",
        )),
    }
}

fn reply(outcome: &str, message: String, current: Option<&Target>) -> MessageResponse {
    MessageResponse {
        outcome: outcome.into(),
        message,
        current: current.map(TargetView::from),
        start: None,
        options: vec![],
    }
}

async fn follow(
    svc: &Arc<SessionService>,
    caller: &Caller,
    r: Route,
    request_id: &str,
    current: Option<Target>,
    images: &[String],
) -> Result<MessageResponse, AppError> {
    // Dropping them would answer a question about a picture the agent never saw.
    if !images.is_empty() && !matches!(r, Route::Send { .. }) {
        return Err(bad("pictures can go only to a running agent"));
    }
    Ok(match r {
        Route::Start {
            project_id,
            machine_id,
            prompt,
        } => {
            let started = svc
                .start(
                    caller,
                    service::StartRequest {
                        project_id,
                        prompt,
                        machine_id,
                        agent: None,
                        notify: true,
                        request_id: Some(request_id.to_owned()),
                        backend: None,
                        space_id: None,
                        place: service::StartPlace::Project,
                    },
                )
                .await?;
            let label = route::label(
                &started.project_id,
                &started.session_id,
                started.name.as_deref(),
            );
            let target = Target::Session {
                id: started.session_id.clone(),
                label: label.clone(),
                machine: started.machine_id.clone(),
                agent: started.agent_name.clone(),
            };
            let mut out = reply(
                "started",
                format!("Started {label} in {}.", started.project_id),
                Some(&target),
            );
            out.start = Some(started.into());
            out
        }
        Route::Send { target, text } => match &target {
            Target::Session { id, label, .. } => {
                match svc
                    .prompt_with(caller, id, &text, images, Some(request_id))
                    .await
                {
                    Ok(_) => reply("sent", format!("Sent to {label}."), Some(&target)),
                    Err(HubError::NotRunning { .. } | HubError::UnknownSession(_)) => {
                        reply("refused", format!("{label} isn't running any more."), None)
                    }
                    Err(HubError::Runner(e)) if e.code == ErrorCode::AgentBlocked => reply(
                        "refused",
                        format!(
                            "{label} is waiting for an approval or at a dialog, so nothing was sent."
                        ),
                        Some(&target),
                    ),
                    Err(e) => return Err(e.into()),
                }
            }
            Target::Agent { machine, name } => {
                match svc
                    .prompt_agent_with(caller, machine, name, &text, images)
                    .await?
                {
                    AgentPromptOutcome::Sent => {
                        reply("sent", format!("Sent to {name}."), Some(&target))
                    }
                    AgentPromptOutcome::Blocked { .. } => reply(
                        "refused",
                        format!(
                            "{name} is waiting at a dialog, so nothing was sent. Answer it in Herdr."
                        ),
                        Some(&target),
                    ),
                    AgentPromptOutcome::NotFound => {
                        reply("refused", format!("{name} isn't running any more."), None)
                    }
                }
            }
        },
        Route::Select(target) => reply(
            "selected",
            format!(
                "Messages that name no project now go to {}.",
                target.label()
            ),
            Some(&target),
        ),
        Route::ChooseProject {
            question, options, ..
        } => MessageResponse {
            options: options
                .into_iter()
                .map(|p| MessageChoice {
                    label: p.clone(),
                    project_id: Some(p),
                    target: None,
                })
                .collect(),
            ..reply("choose_project", question, current.as_ref())
        },
        Route::ChooseTarget { options, .. } => MessageResponse {
            options: options
                .iter()
                .map(|t| MessageChoice {
                    label: t.label().to_owned(),
                    project_id: None,
                    target: Some(t.into()),
                })
                .collect(),
            ..reply(
                "choose_target",
                "That matches more than one. Which?".into(),
                current.as_ref(),
            )
        },
        Route::Refuse(why) => reply("refused", why, current.as_ref()),
    })
}

#[utoipa::path(get, path = "/app/v1/agents", tag = "agents", security(("device_token" = [])),
    params(AgentsQuery), responses((status = 200, description = "OK", body = Agents)))]
/// Herdr agents Switchboard didn't start, on every connected machine, and those that ended in
/// the last day. With `activity=true`, also every agent's last line where its machine can say.
pub async fn list_agents(
    State(st): State<AppState>,
    _d: DeviceAuth,
    Query(q): Query<AgentsQuery>,
) -> ApiResult<Agents> {
    let activity = async {
        match q.activity {
            true => Some(st.svc.activity().await),
            false => None,
        }
    };
    let (agents, activity, spaces) = tokio::join!(st.svc.herdr_agents(), activity, st.svc.spaces());
    let agents = agents?
        .into_iter()
        .map(|(machine_id, a)| AgentView {
            machine_id,
            name: a.name,
            backend: types::backend(a.herdr_session.as_deref()).into(),
            herdr_session: a.herdr_session,
            kind: a.kind,
            agent_status: a.agent_status,
            title: a.title,
            space: a.space,
            space_id: a.space_id,
            can_rename: a.can_rename,
            own_name: a.own_name,
            can_close: a.can_close,
        })
        .collect();
    let ended = st
        .svc
        .ended_agents()
        .await?
        .into_iter()
        .map(Into::into)
        .collect();
    let (activity, activity_machines) = activity
        .map(|(entries, machines)| {
            let entries = entries
                .into_iter()
                .map(|(machine_id, a)| AgentActivityView {
                    machine_id,
                    name: a.name,
                    session_id: a.session_id,
                    line: a.line,
                    at: a.at,
                    model: a.model,
                })
                .collect();
            (entries, machines)
        })
        .unzip();
    Ok(Json(Agents {
        agents,
        spaces: spaces.into_iter().map(Into::into).collect(),
        ended,
        activity,
        activity_machines,
    }))
}

#[utoipa::path(get, path = "/app/v1/agents/transcript", tag = "agents",
    security(("device_token" = [])), params(AgentTranscriptQuery),
    responses((status = 200, description = "OK", body = Transcript), (status = 400, description = "Not a Claude agent", body = ApiError),
              (status = 404, description = "Not found", body = ApiError), (status = 503, description = "Machine offline", body = ApiError)))]
/// The conversation of an agent Switchboard didn't start, from its own log. Read-only.
pub async fn get_agent_transcript(
    State(st): State<AppState>,
    _d: DeviceAuth,
    Query(q): Query<AgentTranscriptQuery>,
) -> ApiResult<Transcript> {
    let page = st
        .svc
        .agent_transcript(&q.machine_id, &q.agent, q.after, q.before, q.wait_ms)
        .await?;
    Ok(Json(page.into()))
}

#[utoipa::path(get, path = "/app/v1/agents/output", tag = "agents",
    security(("device_token" = [])), params(AgentOutputQuery),
    responses((status = 200, description = "OK", body = Output), (status = 404, description = "Not found", body = ApiError),
              (status = 503, description = "Machine offline", body = ApiError)))]
pub async fn get_agent_output(
    State(st): State<AppState>,
    _d: DeviceAuth,
    Query(q): Query<AgentOutputQuery>,
) -> ApiResult<Output> {
    let r = if q.visible {
        st.svc
            .read_agent_screen(&q.machine_id, &q.agent, q.ansi)
            .await?
    } else {
        st.svc
            .read_agent_history(
                &q.machine_id,
                &q.agent,
                q.lines.unwrap_or(DEFAULT_OUTPUT_LINES),
            )
            .await?
    };
    Ok(Json(Output {
        text: r.text,
        truncated: r.truncated,
        ansi: r.ansi,
    }))
}

#[utoipa::path(post, path = "/app/v1/sessions/{id}/stop", tag = "sessions",
    security(("device_token" = [])), params(("id" = String, Path)), request_body = StopRequest,
    responses((status = 200, description = "OK", body = StopResponse), (status = 404, description = "Not found", body = ApiError)))]
pub async fn stop_session(
    State(st): State<AppState>,
    d: DeviceAuth,
    Path(id): Path<String>,
    Json(req): Json<StopRequest>,
) -> ApiResult<StopResponse> {
    let r = st
        .svc
        .stop(&d.caller(), &id, req.remove_worktree_if_clean)
        .await?;
    Ok(Json(r.into()))
}

/// Stops the session if it's running, removes its worktree only if clean and merged, and deletes
/// its Herdr session. It then leaves the session list.
#[utoipa::path(post, path = "/app/v1/sessions/{id}/delete", tag = "sessions",
    security(("device_token" = [])), params(("id" = String, Path)),
    responses((status = 200, description = "OK", body = DeleteResponse), (status = 404, description = "Not found", body = ApiError)))]
pub async fn delete_session(
    State(st): State<AppState>,
    d: DeviceAuth,
    Path(id): Path<String>,
) -> ApiResult<DeleteResponse> {
    Ok(Json(st.svc.delete(&d.caller(), &id).await?.into()))
}

#[utoipa::path(put, path = "/app/v1/sessions/{id}/mute", tag = "sessions",
    security(("device_token" = [])), params(("id" = String, Path)), request_body = MuteRequest,
    responses((status = 200, description = "OK", body = MuteResponse), (status = 404, description = "Not found", body = ApiError)))]
pub async fn mute_session(
    State(st): State<AppState>,
    d: DeviceAuth,
    Path(id): Path<String>,
    Json(req): Json<MuteRequest>,
) -> ApiResult<MuteResponse> {
    let r = st.svc.notify(&d.caller(), &id, req.muted).await?;
    Ok(Json(MuteResponse {
        muted: r.muted,
        notifies: r.notifies,
    }))
}

#[utoipa::path(post, path = "/app/v1/sessions/{id}/rename", tag = "sessions",
    security(("device_token" = [])), params(("id" = String, Path)), request_body = RenameSessionRequest,
    responses((status = 200, description = "OK", body = RenameResponse), (status = 400, description = "Bad name", body = ApiError),
              (status = 404, description = "Not found", body = ApiError),
              (status = 409, description = "Something else already answers to the name", body = ApiError)))]
pub async fn rename_session(
    State(st): State<AppState>,
    d: DeviceAuth,
    Path(id): Path<String>,
    Json(req): Json<RenameSessionRequest>,
) -> ApiResult<RenameResponse> {
    let s = st.svc.rename_session(&d.caller(), &id, &req.name).await?;
    Ok(Json(RenameResponse {
        name: Session::from(s).label,
    }))
}

#[utoipa::path(post, path = "/app/v1/agents/rename", tag = "agents",
    security(("device_token" = [])), request_body = RenameAgentRequest,
    responses((status = 200, description = "OK", body = RenameResponse), (status = 400, description = "Bad name, or a name that can't be changed from here", body = ApiError),
              (status = 404, description = "No such agent", body = ApiError),
              (status = 409, description = "The name is taken, or the machine's runner is too old", body = ApiError),
              (status = 503, description = "Machine offline", body = ApiError), (status = 504, description = "Outcome unknown", body = ApiError)))]
pub async fn rename_agent(
    State(st): State<AppState>,
    d: DeviceAuth,
    Json(req): Json<RenameAgentRequest>,
) -> ApiResult<RenameResponse> {
    let name = st
        .svc
        .rename_agent(
            &d.caller(),
            &req.machine_id,
            &req.agent,
            &req.name,
            req.request_id.as_deref(),
        )
        .await?;
    Ok(Json(RenameResponse { name }))
}

#[utoipa::path(post, path = "/app/v1/agents/close", tag = "agents",
    security(("device_token" = [])), request_body = CloseAgentRequest,
    responses((status = 200, description = "OK", body = CloseAgentResponse),
              (status = 400, description = "A Switchboard session, or an agent outside the Herdr app", body = ApiError),
              (status = 404, description = "No such agent", body = ApiError),
              (status = 409, description = "The machine's runner is too old", body = ApiError),
              (status = 503, description = "Machine offline", body = ApiError), (status = 504, description = "Outcome unknown", body = ApiError)))]
/// Closes an agent Switchboard didn't start, in the Herdr app: its terminal ends and its pane
/// closes. Its worktree and branch are left alone.
pub async fn close_agent(
    State(st): State<AppState>,
    d: DeviceAuth,
    Json(req): Json<CloseAgentRequest>,
) -> ApiResult<CloseAgentResponse> {
    st.svc
        .close_agent(
            &d.caller(),
            &req.machine_id,
            &req.agent,
            req.request_id.as_deref(),
        )
        .await?;
    Ok(Json(CloseAgentResponse { closed: true }))
}

#[utoipa::path(post, path = "/app/v1/spaces/rename", tag = "agents",
    security(("device_token" = [])), request_body = RenameSpaceRequest,
    responses((status = 200, description = "OK", body = RenameResponse), (status = 400, description = "Bad name", body = ApiError),
              (status = 404, description = "No such space", body = ApiError),
              (status = 409, description = "The name is taken, or the machine's runner is too old", body = ApiError),
              (status = 503, description = "Machine offline", body = ApiError), (status = 504, description = "Outcome unknown", body = ApiError)))]
pub async fn rename_space(
    State(st): State<AppState>,
    d: DeviceAuth,
    Json(req): Json<RenameSpaceRequest>,
) -> ApiResult<RenameResponse> {
    let name = st
        .svc
        .rename_space(
            &d.caller(),
            &req.machine_id,
            req.herdr_session.as_deref(),
            &req.space_id,
            &req.name,
            req.request_id.as_deref(),
        )
        .await?;
    Ok(Json(RenameResponse { name }))
}

#[utoipa::path(post, path = "/app/v1/approvals/{id}/challenge", tag = "approvals",
    security(("device_token" = [])), params(("id" = String, Path)),
    responses((status = 200, description = "OK", body = ApprovalChallenge), (status = 404, description = "Not found", body = ApiError)))]
pub async fn approval_challenge(
    State(st): State<AppState>,
    d: DeviceAuth,
    Path(id): Path<String>,
) -> ApiResult<ApprovalChallenge> {
    let a = st
        .svc
        .store()
        .get_approval(&id)
        .await?
        .ok_or_else(|| HubError::UnknownApproval(id.clone()))?;
    let ch = st.devices.approval_challenge(&d.0.id, &id).await?;
    Ok(Json(ApprovalChallenge {
        nonce: ch.nonce,
        expires_at: ch.expires_at,
        // A question or plan signs the answer message, which names the chosen options.
        message_version: if approval_kind(&a.tool_name) == "permission" {
            MESSAGE_VERSION
        } else {
            ANSWER_MESSAGE_VERSION
        },
        hub_id: st.devices.hub_id().await?,
        device_id: ch.device_id,
        approval_id: id,
    }))
}

#[utoipa::path(post, path = "/app/v1/approvals/{id}/decision", tag = "approvals",
    security(("device_token" = [])), params(("id" = String, Path)), request_body = DecisionRequest,
    responses((status = 200, description = "OK", body = DecisionResponse), (status = 400, description = "Bad request", body = ApiError),
              (status = 403, description = "Not allowed", body = ApiError), (status = 404, description = "Not found", body = ApiError),
              (status = 409, description = "Conflict", body = ApiError)))]
pub async fn decide_approval(
    State(st): State<AppState>,
    d: DeviceAuth,
    Path(id): Path<String>,
    Json(req): Json<DecisionRequest>,
) -> ApiResult<DecisionResponse> {
    let a = st
        .svc
        .store()
        .get_approval(&id)
        .await?
        .ok_or_else(|| HubError::UnknownApproval(id.clone()))?;
    let rid = req.request_id.as_deref();
    let r = match req.decision {
        DecisionKind::Deny => {
            st.svc
                .decide(&d.caller(), &a.session_id, &id, false, rid)
                .await?
        }
        DecisionKind::Allow => {
            let (Some(nonce), Some(sig)) = (&req.nonce, &req.signature) else {
                return Err(bad(
                    "an approve needs the challenge nonce and the device's signature",
                ));
            };
            let version = req.message_version.unwrap_or(0);
            if approval_kind(&a.tool_name) == "permission" {
                let proof = st
                    .devices
                    .verify_approval(&d.0, &id, nonce, sig, version)
                    .await?;
                st.svc
                    .decide_signed(&d.caller(), &a.session_id, &id, proof, &[], rid)
                    .await?
            } else {
                // A question or plan signs the chosen options, version 3.
                let choices = match &req.choices {
                    Some(c) => c.clone(),
                    None if a.tool_name == "ExitPlanMode" => vec![answers::PLAN_OPTION.into()],
                    None => return Err(bad("a question needs the chosen option ids")),
                };
                let Some(rid) = rid else {
                    return Err(bad("a signed answer needs a request id"));
                };
                let labels = answers::chosen_labels(&a.tool_name, &a.tool_input, &choices)
                    .map_err(HubError::BadRequest)?;
                let target = format!("approval:{id}");
                let fields = AnswerFields {
                    target: &target,
                    occurrence: &id,
                    option: &choices.join(","),
                    label: &label_sha256(&labels),
                    request_id: rid,
                };
                let proof = st
                    .devices
                    .verify_answer(&d.0, &fields, nonce, sig, version)
                    .await?;
                st.svc
                    .decide_signed(&d.caller(), &a.session_id, &id, proof, &choices, Some(rid))
                    .await?
            }
        }
    };
    Ok(Json(r.into()))
}

#[utoipa::path(get, path = "/app/v1/devices", tag = "devices", security(("device_token" = [])),
    responses((status = 200, description = "OK", body = Vec<Device>), (status = 401, description = "Missing or expired device token", body = ApiError)))]
pub async fn list_devices(State(st): State<AppState>, d: DeviceAuth) -> ApiResult<Vec<Device>> {
    Ok(Json(
        st.devices
            .list()
            .await?
            .into_iter()
            .filter(|x| matches!(x.state, DeviceState::Active | DeviceState::Pending))
            .map(|x| Device::of(x, &d.0.id))
            .collect(),
    ))
}

#[utoipa::path(delete, path = "/app/v1/devices/{id}", tag = "devices",
    security(("device_token" = [])), params(("id" = String, Path)),
    responses((status = 204, description = "Done"), (status = 404, description = "Not found", body = ApiError)))]
pub async fn revoke_device(
    State(st): State<AppState>,
    d: DeviceAuth,
    Path(id): Path<String>,
) -> Result<StatusCode, AppError> {
    if st.devices.revoke(&id, &d.caller().actor).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(AuthError::UnknownDevice.into())
    }
}

#[utoipa::path(put, path = "/app/v1/devices/self/push", tag = "devices",
    security(("device_token" = [])), request_body = PushTokenRequest,
    responses((status = 204, description = "Done"), (status = 400, description = "Bad request", body = ApiError)))]
pub async fn set_push_token(
    State(st): State<AppState>,
    d: DeviceAuth,
    Json(req): Json<PushTokenRequest>,
) -> Result<StatusCode, AppError> {
    let provider = match req.provider {
        Some(PushProviderKind::Fcm) => PushProvider::Fcm,
        _ => PushProvider::Apns,
    };
    let token = match (&req.token, provider) {
        (Some(t), PushProvider::Apns)
            if t.is_empty() || t.len() > 200 || !t.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            return Err(bad("the push token must be hex"));
        }
        (Some(t), PushProvider::Fcm) if !crate::push::fcm::valid_token(t) => {
            return Err(bad("the FCM token is malformed"));
        }
        (Some(t), PushProvider::Apns) => Some(t.to_ascii_lowercase()),
        (t, _) => t.clone(),
    };
    let env = match (provider, req.environment) {
        (PushProvider::Fcm, _) | (_, PushEnvironment::Production) => PushEnv::Production,
        (_, PushEnvironment::Sandbox) => PushEnv::Sandbox,
    };
    st.svc
        .store()
        .set_push_registration(&d.0.id, token.as_deref(), Some(env), provider, st.svc.now())
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(put, path = "/app/v1/devices/self/live", tag = "devices",
    security(("device_token" = [])), request_body = LiveRegistrationRequest,
    responses((status = 204, description = "Done"), (status = 400, description = "Bad request", body = ApiError)))]
/// Turns on this device's lock-screen card, or updates how to reach it. iOS sends its live key,
/// to which every board is sealed, and its card's push tokens; Android sends none.
pub async fn set_live(
    State(st): State<AppState>,
    d: DeviceAuth,
    Json(req): Json<LiveRegistrationRequest>,
) -> Result<StatusCode, AppError> {
    use base64::Engine;
    if let Some(k) = &req.live_key {
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(k)
            .map_err(|_| bad("the live key must be base64url"))?;
        p256::PublicKey::from_sec1_bytes(&raw)
            .map_err(|_| bad("the live key is not a P-256 key"))?;
    }
    let token = |t: &Option<String>| match t {
        Some(t) if t.is_empty() || t.len() > 200 || !t.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Err(bad("a card token must be hex"))
        }
        t => Ok(t.as_ref().map(|t| t.to_ascii_lowercase())),
    };
    let reg = crate::store::LiveRegistration {
        live_key: req.live_key.clone(),
        start_token: token(&req.start_token)?,
        activity_token: token(&req.activity_token)?,
        activity_started_at: req.activity_started_at,
        always: req.mode == Some(LiveMode::Always),
    };
    st.svc.store().set_live(&d.0.id, reg, st.svc.now()).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(delete, path = "/app/v1/devices/self/live", tag = "devices",
    security(("device_token" = [])), responses((status = 204, description = "Done")))]
/// Turns off this device's lock-screen card.
pub async fn clear_live(State(st): State<AppState>, d: DeviceAuth) -> Result<StatusCode, AppError> {
    st.svc.store().clear_live(&d.0.id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(get, path = "/app/v1/activity", tag = "agents",
    security(("device_token" = [])), params(ActivityQuery),
    responses((status = 200, description = "OK", body = Activity)))]
/// What each agent did since a time: turns, dialogs, errors, approvals and sessions started, plus
/// its last line. Masked.
pub async fn get_activity(
    State(st): State<AppState>,
    _d: DeviceAuth,
    Query(q): Query<ActivityQuery>,
) -> ApiResult<Activity> {
    let agents = st.svc.away(q.since).await?;
    Ok(Json(Activity {
        since: q.since,
        now: st.svc.now(),
        summary_on: st.svc.away_settings().await?.summary,
        agents: agents
            .into_iter()
            .map(|a| AwayAgentView {
                machine_id: a.machine_id,
                agent: a.agent,
                session_id: a.session_id,
                state: a.state,
                facts: a
                    .facts
                    .into_iter()
                    .map(|f| AwayFactView {
                        at: f.at,
                        kind: f.kind,
                        text: f.text,
                    })
                    .collect(),
                last_reply: a.last_reply,
            })
            .collect(),
    }))
}

#[utoipa::path(post, path = "/app/v1/activity/summary", tag = "agents",
    security(("device_token" = [])), request_body = SummaryRequest,
    responses((status = 200, description = "OK", body = SummaryResponse), (status = 400, description = "The summary is off, or the runner is too old", body = ApiError),
              (status = 503, description = "Machine offline", body = ApiError)))]
/// The same facts, summarised by `claude -p` with every tool off; only when the owner turned it on.
pub async fn post_activity_summary(
    State(st): State<AppState>,
    _d: DeviceAuth,
    Json(req): Json<SummaryRequest>,
) -> ApiResult<SummaryResponse> {
    Ok(Json(SummaryResponse {
        summary: st.svc.away_summary(req.since).await?,
    }))
}

#[utoipa::path(get, path = "/app/v1/settings/away", tag = "devices",
    security(("device_token" = [])), responses((status = 200, description = "OK", body = AwaySettingsView)))]
pub async fn get_away_settings(
    State(st): State<AppState>,
    _d: DeviceAuth,
) -> ApiResult<AwaySettingsView> {
    let s = st.svc.away_settings().await?;
    Ok(Json(AwaySettingsView {
        summary: s.summary,
        model: s.model,
    }))
}

#[utoipa::path(put, path = "/app/v1/settings/away", tag = "devices",
    security(("device_token" = [])), request_body = AwaySettingsView,
    responses((status = 204, description = "Done"), (status = 400, description = "Bad request", body = ApiError)))]
pub async fn set_away_settings(
    State(st): State<AppState>,
    d: DeviceAuth,
    Json(req): Json<AwaySettingsView>,
) -> Result<StatusCode, AppError> {
    let s = service::away::AwaySettings {
        summary: req.summary,
        model: req.model.trim().to_owned(),
    };
    st.svc.set_away_settings(&d.caller(), s).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(post, path = "/app/v1/machines/{id}/images", tag = "messages",
    security(("device_token" = [])), params(("id" = String, Path)), request_body = PutImageRequest,
    responses((status = 200, description = "OK", body = PutImageResponse), (status = 400, description = "Not a picture, or too large", body = ApiError),
              (status = 409, description = "Its runner is too old", body = ApiError), (status = 503, description = "Machine offline", body = ApiError)))]
/// Keeps a picture on an agent's machine for a week, for a message to carry.
pub async fn put_image(
    State(st): State<AppState>,
    d: DeviceAuth,
    Path(id): Path<String>,
    Json(req): Json<PutImageRequest>,
) -> ApiResult<PutImageResponse> {
    let name = st.svc.put_image(&d.caller(), &id, req.data).await?;
    Ok(Json(PutImageResponse { name }))
}

#[utoipa::path(get, path = "/app/v1/settings/images", tag = "devices",
    security(("device_token" = [])), responses((status = 200, description = "OK", body = ImageSettingsView)))]
pub async fn get_image_settings(
    State(st): State<AppState>,
    _d: DeviceAuth,
) -> ApiResult<ImageSettingsView> {
    Ok(Json(ImageSettingsView {
        on: st.svc.images_on().await?,
    }))
}

#[utoipa::path(put, path = "/app/v1/settings/images", tag = "devices",
    security(("device_token" = [])), request_body = ImageSettingsView,
    responses((status = 204, description = "Done")))]
/// Lets every paired phone show pictures from agents. They can't be masked.
pub async fn set_image_settings(
    State(st): State<AppState>,
    d: DeviceAuth,
    Json(req): Json<ImageSettingsView>,
) -> Result<StatusCode, AppError> {
    st.svc.set_images_on(&d.caller(), req.on).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// A picture's response, which nothing on the way may keep.
type Uncached = ([(header::HeaderName, &'static str); 1], Json<ImageView>);

fn uncached(i: service::images::Image) -> Uncached {
    ([(header::CACHE_CONTROL, "no-store")], Json(i.into()))
}

#[utoipa::path(get, path = "/app/v1/sessions/{id}/image", tag = "sessions",
    security(("device_token" = [])), params(("id" = String, Path), ImageQuery),
    responses((status = 200, description = "OK", body = ImageView), (status = 403, description = "Pictures are off (`images_off`)", body = ApiError),
              (status = 404, description = "No longer in the agent's log", body = ApiError), (status = 503, description = "Machine offline", body = ApiError)))]
/// One picture from the session's conversation, not masked.
pub async fn get_session_image(
    State(st): State<AppState>,
    d: DeviceAuth,
    Path(id): Path<String>,
    Query(q): Query<ImageQuery>,
) -> Result<Uncached, AppError> {
    Ok(uncached(
        st.svc.session_image(&d.caller(), &id, &q.image).await?,
    ))
}

#[utoipa::path(get, path = "/app/v1/agents/image", tag = "agents",
    security(("device_token" = [])), params(AgentImageQuery),
    responses((status = 200, description = "OK", body = ImageView), (status = 403, description = "Pictures are off (`images_off`)", body = ApiError),
              (status = 404, description = "No longer in the agent's log", body = ApiError), (status = 503, description = "Machine offline", body = ApiError)))]
/// As `/sessions/{id}/image`, for an agent Switchboard didn't start.
pub async fn get_agent_image(
    State(st): State<AppState>,
    d: DeviceAuth,
    Query(q): Query<AgentImageQuery>,
) -> Result<Uncached, AppError> {
    let i = st
        .svc
        .agent_image(&d.caller(), &q.machine_id, &q.agent, &q.image)
        .await?;
    Ok(uncached(i))
}

#[utoipa::path(get, path = "/app/v1/settings/worktrees", tag = "devices",
    security(("device_token" = [])), responses((status = 200, description = "OK", body = WorktreeSettingsView)))]
pub async fn get_worktree_settings(
    State(st): State<AppState>,
    _d: DeviceAuth,
) -> ApiResult<WorktreeSettingsView> {
    let (location, folder) = match st.svc.worktree_location().await? {
        WorktreeLocation::Sibling => ("sibling", None),
        WorktreeLocation::Herdr => ("herdr", None),
        WorktreeLocation::Folder { path } => ("folder", Some(path)),
    };
    Ok(Json(WorktreeSettingsView {
        location: location.into(),
        folder,
    }))
}

#[utoipa::path(put, path = "/app/v1/settings/worktrees", tag = "devices",
    security(("device_token" = [])), request_body = WorktreeSettingsView,
    responses((status = 204, description = "Done"), (status = 400, description = "Bad request", body = ApiError)))]
/// Where worktrees made from now on go. Those that exist stay where they are.
pub async fn set_worktree_settings(
    State(st): State<AppState>,
    d: DeviceAuth,
    Json(req): Json<WorktreeSettingsView>,
) -> Result<StatusCode, AppError> {
    let location = match req.location.as_str() {
        "sibling" => WorktreeLocation::Sibling,
        "herdr" => WorktreeLocation::Herdr,
        "folder" => WorktreeLocation::Folder {
            path: req.folder.unwrap_or_default().trim().to_owned(),
        },
        other => return Err(bad(&format!("unknown location {other:?}"))),
    };
    st.svc.set_worktree_location(&d.caller(), location).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(get, path = "/app/v1/ship-buttons", tag = "agents",
    security(("device_token" = [])), responses((status = 200, description = "OK", body = ShipButtons)))]
/// The ship buttons every paired phone shows, for all projects and per project.
pub async fn get_ship_buttons(
    State(st): State<AppState>,
    _d: DeviceAuth,
) -> ApiResult<ShipButtons> {
    let view = |b: crate::store::ShipButton| ShipButtonView {
        skill: b.skill,
        label: b.label,
        after_pr: b.after_pr,
    };
    let mut out = ShipButtons {
        all: vec![],
        projects: vec![],
    };
    for (scope, list) in st.svc.ship_buttons().await? {
        let buttons = list.into_iter().map(view).collect();
        if scope == "*" {
            out.all = buttons;
        } else {
            out.projects.push(ShipScope {
                project: scope,
                buttons,
            });
        }
    }
    Ok(Json(out))
}

#[utoipa::path(put, path = "/app/v1/ship-buttons", tag = "agents",
    security(("device_token" = [])), request_body = SetShipButtonsRequest,
    responses((status = 204, description = "Done"), (status = 400, description = "Bad request", body = ApiError)))]
/// Replaces the ship buttons for all projects, or one project's own list.
pub async fn set_ship_buttons(
    State(st): State<AppState>,
    d: DeviceAuth,
    Json(req): Json<SetShipButtonsRequest>,
) -> Result<StatusCode, AppError> {
    let buttons = req
        .buttons
        .into_iter()
        .map(|b| crate::store::ShipButton {
            skill: b.skill,
            label: b.label,
            after_pr: b.after_pr,
        })
        .collect();
    st.svc
        .set_ship_buttons(&d.caller(), &req.scope, buttons)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(get, path = "/app/v1/live", tag = "agents",
    security(("device_token" = [])),
    responses((status = 200, description = "OK", body = LiveBoardView)))]
/// What the lock-screen card shows: who needs you, who is running, how many are idle. Masked.
pub async fn get_live(State(st): State<AppState>, _d: DeviceAuth) -> ApiResult<LiveBoardView> {
    Ok(Json(st.svc.board().await?.into()))
}

#[utoipa::path(get, path = "/app/v1/agents/dialog", tag = "agents",
    security(("device_token" = [])), params(AgentQuery),
    responses((status = 200, description = "OK", body = AgentDialog), (status = 404, description = "Not found", body = ApiError),
              (status = 429, description = "Too many screen reads", body = ApiError), (status = 503, description = "Machine offline", body = ApiError)))]
/// The dialog on any agent's screen, Switchboard's or not, with its options.
pub async fn get_agent_dialog(
    State(st): State<AppState>,
    _d: DeviceAuth,
    Query(q): Query<AgentQuery>,
) -> ApiResult<AgentDialog> {
    let d = st.svc.agent_dialog(&q.machine_id, &q.agent).await?;
    Ok(Json(AgentDialog {
        machine_id: q.machine_id,
        agent: q.agent,
        dialog: d.dialog.map(Into::into),
        waiting: d.blocked,
    }))
}

#[utoipa::path(post, path = "/app/v1/agents/dialog/back", tag = "agents",
    security(("device_token" = [])), request_body = DialogBackRequest,
    responses((status = 200, description = "OK", body = DialogBackResponse), (status = 400, description = "There is no earlier question to show", body = ApiError),
              (status = 409, description = "The dialog changed; read it again", body = ApiError)))]
/// Shows the previous question of a group again, when the dialog says `can_go_back`. It submits
/// nothing, so it needs no signature.
pub async fn dialog_back(
    State(st): State<AppState>,
    d: DeviceAuth,
    Json(req): Json<DialogBackRequest>,
) -> ApiResult<DialogBackResponse> {
    let dialog = st
        .svc
        .dialog_back(&d.caller(), &req.machine_id, &req.agent, &req.occurrence_id)
        .await?;
    Ok(Json(DialogBackResponse {
        outcome: "moved".into(),
        dialog: dialog.map(Into::into),
    }))
}

#[utoipa::path(post, path = "/app/v1/agents/dialog/challenge", tag = "agents",
    security(("device_token" = [])), request_body = DialogChallengeRequest,
    responses((status = 200, description = "OK", body = DialogChallenge), (status = 404, description = "Not found", body = ApiError)))]
pub async fn dialog_challenge(
    State(st): State<AppState>,
    d: DeviceAuth,
    Json(req): Json<DialogChallengeRequest>,
) -> ApiResult<DialogChallenge> {
    if st.svc.config().machine(&req.machine_id).is_none() {
        return Err(HubError::UnknownMachine(req.machine_id).into());
    }
    let ch = st
        .devices
        .answer_challenge(&d.0.id, &req.occurrence_id)
        .await?;
    Ok(Json(DialogChallenge {
        nonce: ch.nonce,
        expires_at: ch.expires_at,
        message_version: ANSWER_MESSAGE_VERSION,
        hub_id: st.devices.hub_id().await?,
        device_id: ch.device_id,
        target: format!("agent:{}/{}", req.machine_id, req.agent),
        occurrence_id: req.occurrence_id,
    }))
}

#[utoipa::path(post, path = "/app/v1/agents/dialog/answer", tag = "agents",
    security(("device_token" = [])), request_body = DialogAnswerRequest,
    responses((status = 200, description = "OK", body = DialogAnswerResponse), (status = 400, description = "Bad request", body = ApiError),
              (status = 403, description = "Not allowed", body = ApiError), (status = 409, description = "The dialog changed or was answered; read it again", body = ApiError),
              (status = 504, description = "The Enter may have been sent; never retried", body = ApiError)))]
/// Picks one offered option. The deny needs no signature, and nor does a `provisional` option,
/// which only moves to the next question of a group; any other option needs the device's
/// signature over the answer message.
pub async fn answer_dialog(
    State(st): State<AppState>,
    d: DeviceAuth,
    Json(req): Json<DialogAnswerRequest>,
) -> ApiResult<DialogAnswerResponse> {
    let proof = match (&req.nonce, &req.signature) {
        (Some(nonce), Some(sig)) => {
            let Some(rid) = req.request_id.as_deref() else {
                return Err(bad("a signed answer needs a request id"));
            };
            let target = format!("agent:{}/{}", req.machine_id, req.agent);
            let fields = AnswerFields {
                target: &target,
                occurrence: &req.occurrence_id,
                option: &req.option_id,
                label: &req.label_sha256,
                request_id: rid,
            };
            let version = req.message_version.unwrap_or(0);
            let p = st
                .devices
                .verify_answer(&d.0, &fields, nonce, sig, version)
                .await?;
            Some(AnswerProof {
                device_id: p.device_id,
                nonce: p.nonce,
                occurrence: req.occurrence_id.clone(),
            })
        }
        (None, None) => None,
        _ => {
            return Err(bad(
                "a signed answer needs both the nonce and the signature",
            ));
        }
    };
    let r = st
        .svc
        .answer(
            &d.caller(),
            &service::AnswerRequest {
                machine_id: req.machine_id,
                agent: req.agent,
                occurrence: req.occurrence_id,
                option: req.option_id,
                label_sha256: req.label_sha256,
                request_id: req.request_id,
            },
            proof,
        )
        .await?;
    Ok(Json(DialogAnswerResponse {
        outcome: r.outcome,
        operation_id: r.operation_id,
        replayed: r.replayed,
        next: r.next.map(Into::into),
    }))
}

#[utoipa::path(get, path = "/app/v1/attention/{id}", tag = "agents",
    security(("device_token" = [])), params(("id" = String, Path)),
    responses((status = 200, description = "OK", body = Attention), (status = 404, description = "Not found", body = ApiError),
              (status = 503, description = "Machine offline", body = ApiError)))]
/// Resolves a `waiting` push's attention id. Open only while the agent still shows that
/// occurrence, so an expired or moved-on one never leads to a replacement agent.
pub async fn get_attention(
    State(st): State<AppState>,
    _d: DeviceAuth,
    Path(id): Path<String>,
) -> ApiResult<Attention> {
    let a = st.svc.attention(&id).await?;
    Ok(Json(Attention {
        id: a.record.id,
        state: a.state,
        machine_id: a.record.machine_id,
        agent: a.record.agent,
        session_id: a.record.session_id,
        dialog: a.dialog.map(Into::into),
        same_agent: a.same_agent,
    }))
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
