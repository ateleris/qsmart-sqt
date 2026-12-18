// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! HTTP handlers of the contract operations: jobs, version, health and docs.

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::Context as _;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State, rejection::JsonRejection},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use sqt_types::{
    AcceptedStatus, ApiError as ApiErrorBody, Attachment, DocsResponse, ErrorCode, ErrorResponse,
    HealthCheckValue, HealthChecks, HealthResponse, HealthStatus, JobAccepted, JobRequest,
    JobStatus, JobStatusResponse, StrictdocDocument, VersionResponse,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use uuid::Uuid;

use crate::{
    executor::ExecutionBackend,
    store::{self, JobStore},
    tools::repetition::MAX_REPETITIONS,
};

/// Shared application state passed to all handlers.
#[derive(Clone)]
pub struct AppState {
    /// All jobs since startup, by id.
    pub store: JobStore,
    /// Directory under which each job gets its own working directory.
    pub workspace: PathBuf,
    /// Keep a job's working directory after it finished (otherwise removed).
    pub keep_job_workspaces: bool,
    /// Finished jobs kept in the store; older ones are evicted (F-M5).
    pub max_finished_jobs: usize,
    /// Accepted jobs that may wait in the queue; further submissions are
    /// refused (#146).
    pub max_queued_jobs: usize,
    /// Largest `timeout_secs` a job may ask for (#146).
    pub max_timeout_secs: u64,
    /// The backend that executes jobs and describes the target.
    pub executor: Arc<dyn ExecutionBackend>,
    /// Limits concurrent job execution to `max_concurrent_jobs` (a
    /// sequential queue for the reference Runner).
    pub job_semaphore: Arc<Semaphore>,
    /// How many jobs run at the same time; the size of `job_semaphore`,
    /// declared in `GET /api/v1/version`.
    pub max_concurrent_jobs: u32,
    /// The accepted jobs waiting to execute. Its dispatcher starts them in
    /// submission order (SRS-PERF-005).
    pub job_queue: Arc<JobQueue>,
    /// Directory scanned by GET /api/v1/docs (`.sdoc` → documents, rest → attachments).
    pub docs_dir: Option<PathBuf>,
    /// Cached encoded response of GET /api/v1/docs, rebuilt when a file's
    /// mtime/size or the directory listing changes (#146).
    pub docs_cache: Arc<Mutex<DocsCache>>,
    /// Runner crate version, populated from `env!("CARGO_PKG_VERSION")` at startup.
    pub runner_version: String,
    /// Operating system name, e.g. `"linux"`.
    ///
    /// `target_id` and `toolchain_versions` are sourced from the backend via
    /// [`ExecutionBackend::describe`], not stored here.
    pub os: String,
}

/// The `Runner`'s HTTP router: every operation of the contract, with the
/// bearer-token middleware (SRS-IF-006) in front of all of them except the
/// `GET /api/v1/health` liveness probe, which stays unauthenticated.
///
/// `auth_token` is the expected bearer token; `None` when no `auth:` section was
/// configured (a warning was already logged), in which case the routes are
/// served without authentication. The server in `main.rs` and the tests both
/// serve this router (#147).
pub fn router(state: AppState, auth_token: Option<String>) -> Router {
    let mut protected = Router::new()
        .route("/api/v1/jobs", post(create_job))
        .route("/api/v1/jobs/{job_id}", get(get_job))
        .route("/api/v1/jobs/{job_id}/cancel", post(cancel_job))
        .route("/api/v1/docs", get(get_docs))
        .route("/api/v1/version", get(get_version));
    if let Some(token) = auth_token {
        protected = protected.route_layer(axum::middleware::from_fn_with_state(
            Arc::new(token),
            crate::auth::require_bearer,
        ));
    }
    Router::new().route("/api/v1/health", get(get_health)).merge(protected).with_state(state)
}

/// An accepted job on its way to the dispatcher.
struct QueuedJob {
    /// The job's id.
    id: String,
    /// The request the backend runs.
    request: JobRequest,
}

/// The queue of accepted jobs. [`create_job`] submits each job under the
/// store's write lock, so the queue order is the submission order and a job's
/// reported `queue_position` is its real place in the line. A single
/// dispatcher consumes the queue and starts each job only once it holds an
/// execution slot, so jobs start in submission order (SRS-PERF-005).
///
/// The dispatcher starts on the first [`submit`](JobQueue::submit) rather than
/// at construction, so every `AppState` — the server's and the tests' — runs
/// its jobs without extra wiring.
pub struct JobQueue {
    /// Sends an accepted job to the dispatcher; bounded by `max_queued_jobs`
    /// so the queue itself can never grow without bound (#146).
    sender: mpsc::Sender<QueuedJob>,
    /// The dispatcher's end of the queue; taken when it starts.
    receiver: Mutex<Option<mpsc::Receiver<QueuedJob>>>,
}

impl JobQueue {
    /// An empty queue that holds at most `max_queued_jobs` jobs. The
    /// dispatcher starts with the first job submitted.
    pub fn new(max_queued_jobs: usize) -> Self {
        let (sender, receiver) = mpsc::channel(max_queued_jobs.max(1));
        Self { sender, receiver: Mutex::new(Some(receiver)) }
    }

    /// Queue `job` and make sure the dispatcher is running. `create_job` calls
    /// this with the store's write lock held, so the queue order is the
    /// submission order. Returns `false` when the queue is full, in which case
    /// the job was not queued.
    fn submit(&self, state: &AppState, job: QueuedJob) -> bool {
        self.start_dispatcher(state);
        self.sender.try_send(job).is_ok()
    }

    /// Start the only dispatcher, once: it takes one submission after another
    /// and starts each only when an execution slot is free, so jobs start in
    /// submission order (SRS-PERF-005).
    fn start_dispatcher(&self, state: &AppState) {
        let Some(mut receiver) =
            self.receiver.lock().expect("job queue receiver mutex poisoned").take()
        else {
            return; // already running
        };
        let state = state.clone();
        tokio::spawn(async move {
            while let Some(job) = receiver.recv().await {
                // Wait for an execution slot; the reference Runner runs one
                // job at a time (sequential queue per AD-022).
                let Ok(permit) = state.job_semaphore.clone().acquire_owned().await else {
                    // The semaphore was closed: the Runner is stopping.
                    tracing::debug!("job semaphore closed; the job dispatcher stops");
                    break;
                };
                let cancel = {
                    let mut store = state.store.write().await;
                    match store.get_mut(&job.id) {
                        Some(j) if j.status == JobStatus::Accepted => {
                            j.status = JobStatus::Running;
                            j.started_at = Some(crate::now_iso());
                            Some(j.cancel.clone())
                        }
                        // Cancelled while it was queued (#63): it never starts,
                        // and its slot goes to the next job.
                        _ => None,
                    }
                };
                let Some(cancel) = cancel else { continue };
                tracing::info!(job_id = %job.id, "job started");
                tokio::spawn(run_job(state.clone(), job, cancel, permit));
            }
        });
    }
}

impl Default for JobQueue {
    fn default() -> Self {
        Self::new(64)
    }
}

// ---------------------------------------------------------------------------
// POST /api/v1/jobs
// ---------------------------------------------------------------------------

/// `POST /api/v1/jobs`: queue a job and return 202 with its id. The job
/// runs in the background once the jobs before it have finished.
///
/// Every refused request gets an `ErrorResponse` (SRS-REL-003): a body over
/// the size limit is refused with 413 `PAYLOAD_TOO_LARGE`; malformed JSON, a
/// wrong content type, a missing or unknown field value, a `repetitions`
/// outside 1..=[`MAX_REPETITIONS`], a `warmup_repetitions` above it, a
/// `timeout_secs` of 0 or above the Runner's `max_timeout_secs` (#146) and a
/// request the backend cannot run as asked (e.g. an `instrumentation` it has
/// no tool for) are refused with 400 `VALIDATION_ERROR`. A submission while
/// `max_queued_jobs` jobs are already waiting is refused with the closest
/// response the contract defines for this operation, 500 `INTERNAL_ERROR`
/// (neither 429 nor 503 is defined here).
pub async fn create_job(
    State(state): State<AppState>,
    body: Result<Json<JobRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<JobAccepted>), (StatusCode, Json<ErrorResponse>)> {
    let Json(req) = body.map_err(|r| reject_body(&r))?;
    validate_request(&req, state.executor.as_ref(), state.max_timeout_secs)?;
    let job_id = Uuid::new_v4().to_string();

    tracing::info!(
        job_id = %job_id,
        use_case = ?req.use_case,
        input = ?req.input,
        timeout_secs = ?req.timeout_secs,
        "POST /api/v1/jobs - accepted"
    );

    // The job's place in the store and its place in the dispatcher's queue are
    // taken under one write lock, so the submission order, the reported queue
    // positions and the order the jobs start all agree, even for simultaneous
    // submissions (SRS-PERF-005). Counting the waiting jobs under the same
    // lock bounds both the queue and the store (#146).
    let (created_at, queue_position) = {
        let mut store = state.store.write().await;
        let waiting = store.values().filter(|j| j.status == JobStatus::Accepted).count();
        if waiting >= state.max_queued_jobs {
            return Err(queue_full(state.max_queued_jobs));
        }
        let job = store::JobState::new(job_id.clone(), &req);
        let created_at = job.created_at.clone();
        store.insert(job_id.clone(), job);
        let queue_position = store::queue_position(&store, &job_id).unwrap_or(1);
        if !state.job_queue.submit(&state, QueuedJob { id: job_id.clone(), request: req }) {
            store.remove(&job_id);
            return Err(queue_full(state.max_queued_jobs));
        }
        (created_at, queue_position)
    };

    Ok((
        StatusCode::ACCEPTED,
        Json(JobAccepted { job_id, status: AcceptedStatus::Accepted, queue_position, created_at }),
    ))
}

/// A submission while the queue is full: refused with the closest response the
/// contract defines for `POST /api/v1/jobs`, 500 `INTERNAL_ERROR` (#146).
fn queue_full(max_queued_jobs: usize) -> (StatusCode, Json<ErrorResponse>) {
    refuse(
        StatusCode::INTERNAL_SERVER_ERROR,
        ErrorCode::InternalError,
        format!(
            "the job queue is full: {max_queued_jobs} jobs are already waiting; try again later"
        ),
    )
}

/// Run one job the dispatcher started: create its workspace, execute the
/// backend, store the result and drop the oldest finished jobs. `permit` is
/// the execution slot, held until the result is stored so the next queued job
/// starts only then; `cancel` is the flag `cancel_job` sets while the job runs
/// (#63).
async fn run_job(
    state: AppState,
    job: QueuedJob,
    cancel: Arc<AtomicBool>,
    permit: OwnedSemaphorePermit,
) {
    let QueuedJob { id, request } = job;
    let workspace = state.workspace.join(&id); // per-job subdirectory

    // Create the per-job workspace directory.
    if let Err(e) = std::fs::create_dir_all(&workspace) {
        tracing::error!(job_id = %id, error = %e, "failed to create workspace");
        let mut store = state.store.write().await;
        if let Some(job) = store.get_mut(&id) {
            job.status = JobStatus::Failed;
            job.completed_at = Some(crate::now_iso());
            job.error = Some(sqt_types::JobError::new(
                sqt_types::JobErrorCode::InfrastructureError,
                // The path stays in the log above, not in the client's response (#145).
                "failed to create the job workspace".to_string(),
            ));
        }
        drop(store);
        // The next queued job may start.
        drop(permit);
        return;
    }

    let result = tokio::task::spawn_blocking({
        let workspace = workspace.clone();
        let executor = state.executor.clone();
        let cancel = cancel.clone();
        move || crate::docker::with_cancel(cancel, || executor.execute(&request, &workspace))
    })
    .await;

    // Host paths never reach the client: the message is logged in full and
    // stored with the Runner's own paths replaced (#145).
    let mut host_paths = state.executor.host_paths();
    host_paths.push(workspace.display().to_string());
    host_paths.push(state.workspace.display().to_string());

    let mut store = state.store.write().await;
    if let Some(job) = store.get_mut(&id) {
        record_result(job, result, &host_paths);
        // Cancelled while running: whatever the steps after the kill
        // returned, the job ends `cancelled` (#63).
        if cancel.load(Ordering::SeqCst) {
            mark_cancelled(job, "cancelled while running");
        }
    }
    let evicted = store::evict_finished(&mut store, state.max_finished_jobs);
    if evicted > 0 {
        tracing::debug!(evicted, "dropped the oldest finished jobs from the store");
    }
    drop(store);
    // The result is stored; the next queued job may start.
    drop(permit);

    if !state.keep_job_workspaces {
        remove_workspace(state.executor.clone(), workspace, &id).await;
    }
}

/// Store the outcome of a job's execution in its state: `complete` with the
/// metrics, `timed_out` (#68) or `failed` with the error.
///
/// The error message is logged in full and stored with the Runner's host paths
/// (`host_paths`) replaced: the client gets the reason, not the layout of the
/// host (#145).
fn record_result(
    job: &mut store::JobState,
    result: Result<anyhow::Result<crate::executor::ExecutionOutcome>, tokio::task::JoinError>,
    host_paths: &[String],
) {
    let id = job.id.clone();
    job.completed_at = Some(crate::now_iso());
    match result {
        Ok(Ok(outcome)) => {
            job.status = JobStatus::Complete;
            tracing::info!(
                job_id = %id,
                return_code = ?outcome.metrics.return_code,
                time_ms = ?outcome.metrics.time_avg_ms,
                peak_rss_kb = ?outcome.metrics.memory_peak_rss_kb,
                cpu_pct = ?outcome.metrics.cpu_avg_normalized_pct,
                binary_size_kb = ?outcome.metrics.binary_size_kb,
                has_output = outcome.output.is_some(),
                "job complete"
            );
            job.metrics = Some(outcome.metrics);
            job.output = outcome.output;
            job.asan_findings = outcome.asan_findings;
            job.profile = outcome.profile;
        }
        // The binary outlasted `timeout_secs`: a run outcome, not an
        // infrastructure failure (#68). Nothing was measured.
        Ok(Err(e)) => {
            let mut error = crate::executor::job_error(&e);
            if error.code == sqt_types::JobErrorCode::Timeout {
                job.status = JobStatus::TimedOut;
                tracing::warn!(job_id = %id, error = %error, "job timed out");
            } else {
                job.status = JobStatus::Failed;
                tracing::error!(job_id = %id, error = %error, "job failed");
            }
            error.message = redact_host_paths(&error.message, host_paths);
            job.error = Some(error);
        }
        Err(e) => {
            job.status = JobStatus::Failed;
            tracing::error!(job_id = %id, error = %e, "job panicked");
            let message = format!("task panicked: {e}");
            job.error = Some(sqt_types::JobError::new(
                sqt_types::JobErrorCode::InfrastructureError,
                redact_host_paths(&message, host_paths),
            ));
        }
    }
}

/// What a host path is replaced with in a message to a client.
const REDACTED_PATH: &str = "<runner-path>";

/// Replace every occurrence of a host path of the Runner in `message` with
/// [`REDACTED_PATH`] (#145).
///
/// Paths are replaced longest first, so a directory does not hide a longer
/// path inside it, and only at a path boundary, so `/opt/app` does not match
/// inside `/opt/application`; `/` is never replaced. The Runner logs the
/// message in full, so the operator still sees the real paths.
fn redact_host_paths(message: &str, host_paths: &[String]) -> String {
    let mut paths: Vec<&str> =
        host_paths.iter().map(String::as_str).filter(|p| p.len() > 1 && *p != "/").collect();
    paths.sort_unstable_by_key(|p| std::cmp::Reverse(p.len()));
    let mut redacted = message.to_string();
    let mut last = "";
    for path in paths {
        if path == last {
            continue;
        }
        last = path;
        redacted = replace_at_path_boundaries(&redacted, path);
    }
    redacted
}

/// Whether `c` may stand next to a path in a message.
fn is_path_boundary(c: char) -> bool {
    c.is_whitespace() || "'\",:;()[]{}".contains(c)
}

/// `message` with every boundary-delimited occurrence of `path` replaced.
fn replace_at_path_boundaries(message: &str, path: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(at) = rest.find(path) {
        let after = &rest[at + path.len()..];
        let starts_here = at == 0 || rest[..at].chars().next_back().is_some_and(is_path_boundary);
        let ends_here = after.is_empty()
            || after.starts_with('/')
            || after.chars().next().is_some_and(is_path_boundary);
        if starts_here && ends_here {
            out.push_str(&rest[..at]);
            out.push_str(REDACTED_PATH);
        } else {
            out.push_str(&rest[..at + path.len()]);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Remove a finished job's working directory. The metrics and output are in
/// memory by then; the directory only holds tool output (backlog F-M5).
/// Removing it can take a while and may need a container, so it runs on a
/// blocking thread. A failure is logged, not fatal.
async fn remove_workspace(
    executor: Arc<dyn ExecutionBackend>,
    workspace: std::path::PathBuf,
    id: &str,
) {
    match tokio::task::spawn_blocking(move || executor.remove_workspace(&workspace)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::warn!(
            job_id = %id,
            error = format!("{e:#}"),
            "could not remove the job workspace"
        ),
        Err(e) => tracing::warn!(job_id = %id, error = %e, "workspace removal panicked"),
    }
}

/// Turn a request body that could not be read as a `JobRequest` into an
/// `ErrorResponse`, instead of axum's plain-text rejection.
fn reject_body(rejection: &JsonRejection) -> (StatusCode, Json<ErrorResponse>) {
    if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        refuse(StatusCode::PAYLOAD_TOO_LARGE, ErrorCode::PayloadTooLarge, rejection.body_text())
    } else {
        refuse(StatusCode::BAD_REQUEST, ErrorCode::ValidationError, rejection.body_text())
    }
}

/// Refuse a job request outside the contract's bounds and the Runner's
/// limits, or one the backend cannot run as asked.
fn validate_request(
    req: &JobRequest,
    executor: &dyn ExecutionBackend,
    max_timeout_secs: u64,
) -> Result<(), (StatusCode, Json<ErrorResponse>)> {
    let problem = if !(1..=MAX_REPETITIONS).contains(&req.repetitions) {
        Some(format!(
            "repetitions must be between 1 and {MAX_REPETITIONS}, got {}",
            req.repetitions
        ))
    } else if let Some(w) = req.warmup_repetitions.filter(|&w| w > MAX_REPETITIONS) {
        Some(format!("warmup_repetitions must be at most {MAX_REPETITIONS}, got {w}"))
    } else if req.timeout_secs == Some(0) {
        Some("timeout_secs must be at least 1, got 0".to_string())
    } else if let Some(t) = req.timeout_secs.filter(|&t| t > max_timeout_secs) {
        Some(format!("timeout_secs must be at most {max_timeout_secs}, got {t}"))
    } else {
        executor.check_request(req).err().map(|e| format!("{e:#}"))
    };
    match problem {
        None => Ok(()),
        Some(message) => Err(refuse(StatusCode::BAD_REQUEST, ErrorCode::ValidationError, message)),
    }
}

/// A refused job submission: logged, and answered with an `ErrorResponse`.
fn refuse(
    status: StatusCode,
    code: ErrorCode,
    message: String,
) -> (StatusCode, Json<ErrorResponse>) {
    tracing::warn!("POST /api/v1/jobs - rejected ({code}): {message}");
    (
        status,
        Json(ErrorResponse {
            error: ApiErrorBody { code, message, details: None, timestamp: crate::now_iso() },
        }),
    )
}

// ---------------------------------------------------------------------------
// GET /api/v1/jobs/{job_id}
// ---------------------------------------------------------------------------

type NotFound = (StatusCode, Json<ErrorResponse>);

/// `GET /api/v1/jobs/{job_id}`: the job's current status, metrics and
/// output; 404 for an unknown id.
pub async fn get_job(
    State(state): State<AppState>,
    Path(job_id): Path<String>,
) -> Result<Json<JobStatusResponse>, NotFound> {
    let response = {
        let store = state.store.read().await;
        status_response(&store, &job_id)
    } // read lock released here
    .ok_or_else(|| not_found(&job_id))?;
    tracing::debug!(job_id = %job_id, status = ?response.status, "GET /api/v1/jobs/{job_id}");
    Ok(Json(with_hardware(response, &state)))
}

/// The status response of job `job_id`, `None` for an unknown id. `hardware`
/// is left out; [`with_hardware`] adds it once the store's lock is released.
fn status_response(
    store: &std::collections::HashMap<String, store::JobState>,
    job_id: &str,
) -> Option<JobStatusResponse> {
    let job = store.get(job_id)?;
    Some(JobStatusResponse {
        job_id: job.id.clone(),
        use_case: job.workload_type.clone(),
        mode: job.mode.clone(),
        repetitions: job.repetitions,
        status: job.status.clone(),
        // Non-null only while the job is still accepted (queued).
        queue_position: store::queue_position(store, job_id),
        created_at: job.created_at.clone(),
        started_at: job.started_at.clone(),
        completed_at: job.completed_at.clone(),
        error: job.error.clone(),
        tags: job.tags.clone(),
        hardware: None,
        metrics: job.metrics.clone().unwrap_or_default(),
        output: job.output.clone(),
        asan_findings: job.asan_findings.clone(),
        profile: job.profile.clone(),
    })
}

/// `response` with the backend's hardware, which is null until the job
/// starts (and stays null for a job cancelled while queued).
fn with_hardware(mut response: JobStatusResponse, state: &AppState) -> JobStatusResponse {
    if response.started_at.is_some() {
        response.hardware = Some(state.executor.describe().hardware);
    }
    response
}

/// 404 `NOT_FOUND` for job `job_id`.
fn not_found(job_id: &str) -> NotFound {
    (
        StatusCode::NOT_FOUND,
        Json(ErrorResponse {
            error: ApiErrorBody {
                code: ErrorCode::NotFound,
                message: format!("job '{job_id}' not found"),
                details: None,
                timestamp: crate::now_iso(),
            },
        }),
    )
}

// ---------------------------------------------------------------------------
// POST /api/v1/jobs/{job_id}/cancel
// ---------------------------------------------------------------------------

/// `POST /api/v1/jobs/{job_id}/cancel`: stop a job (SRS-OPS-008, #63).
///
/// - A queued job is taken out of the queue at once: 200, status `cancelled`.
/// - A running job's container is killed and no further step starts: 202,
///   status still `running`; it ends `cancelled` within moments.
/// - A finished job is left as it is: 200 with its status. Cancelling is
///   idempotent, so a client may resend the request.
/// - 404 for an unknown id.
pub async fn cancel_job(
    State(state): State<AppState>,
    Path(job_id): Path<String>,
) -> Result<(StatusCode, Json<JobStatusResponse>), NotFound> {
    let (code, response) = {
        let mut store = state.store.write().await;
        let job = store.get_mut(&job_id).ok_or_else(|| not_found(&job_id))?;
        let mut left_the_queue = false;
        let code = match job.status {
            JobStatus::Accepted => {
                mark_cancelled(job, "cancelled while queued");
                left_the_queue = true;
                StatusCode::OK
            }
            JobStatus::Running => {
                job.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                StatusCode::ACCEPTED
            }
            _ => StatusCode::OK,
        };
        // A job cancelled while queued becomes terminal without ever running,
        // so it would otherwise never go through `run_job`'s eviction: evict
        // here too, or cancelled jobs could grow the store without bound
        // (#146).
        if left_the_queue {
            let evicted = store::evict_finished(&mut store, state.max_finished_jobs);
            if evicted > 0 {
                tracing::debug!(evicted, "dropped the oldest finished jobs from the store");
            }
        }
        (code, status_response(&store, &job_id).ok_or_else(|| not_found(&job_id))?)
    };
    tracing::info!(job_id = %job_id, status = ?response.status, "POST /api/v1/jobs/{job_id}/cancel");
    Ok((code, Json(with_hardware(response, &state))))
}

/// End `job` as `cancelled`, dropping anything it measured: a job stopped
/// part-way has no figures that could stand as its result.
fn mark_cancelled(job: &mut store::JobState, message: &str) {
    job.status = JobStatus::Cancelled;
    job.completed_at = Some(crate::now_iso());
    job.error = Some(sqt_types::JobError::new(sqt_types::JobErrorCode::Cancelled, message));
    job.metrics = None;
    job.output = None;
    job.asan_findings = None;
    job.profile = None;
}

// ---------------------------------------------------------------------------
// GET /api/v1/version
// ---------------------------------------------------------------------------

/// `GET /api/v1/version`: contract version, Runner version and the target
/// description of the backend.
pub async fn get_version(State(state): State<AppState>) -> Json<VersionResponse> {
    let descriptor = state.executor.describe();
    Json(VersionResponse {
        api_version: "2.1".to_string(),
        runner_version: state.runner_version.clone(),
        target_id: descriptor.target_id,
        os: state.os.clone(),
        toolchain_versions: descriptor.toolchain_versions,
        max_concurrent_jobs: Some(state.max_concurrent_jobs),
    })
}

// ---------------------------------------------------------------------------
// GET /api/v1/health
// ---------------------------------------------------------------------------

/// Liveness/readiness probe. Unauthenticated (no Bearer token). Returns 200 for
/// `healthy`/`degraded` and 503 for `unhealthy` (a critical check failed).
pub async fn get_health(State(state): State<AppState>) -> (StatusCode, Json<HealthResponse>) {
    // job_store: accessible if the read lock can be taken (tokio RwLock never
    // poisons, so this is effectively always ok — but we exercise it for real).
    let job_store = {
        let _guard = state.store.read().await;
        HealthCheckValue::Ok
    };

    // workspace: critical — the directory must exist on disk.
    let workspace =
        if state.workspace.is_dir() { HealthCheckValue::Ok } else { HealthCheckValue::Missing };

    // docs_dir: non-critical — contributes to `degraded`, never `unhealthy`.
    let docs_dir = match state.docs_dir {
        None => HealthCheckValue::NotConfigured,
        Some(ref dir) if dir.is_dir() => HealthCheckValue::Ok,
        Some(_) => HealthCheckValue::Missing,
    };

    let critical_ok = job_store == HealthCheckValue::Ok && workspace == HealthCheckValue::Ok;
    let status = if !critical_ok {
        HealthStatus::Unhealthy
    } else if docs_dir == HealthCheckValue::Ok {
        HealthStatus::Healthy
    } else {
        HealthStatus::Degraded
    };

    let code = if status == HealthStatus::Unhealthy {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };

    tracing::debug!(?status, "GET /api/v1/health");

    (
        code,
        Json(HealthResponse {
            status,
            runner_version: state.runner_version.clone(),
            target_id: state.executor.describe().target_id,
            checks: HealthChecks { job_store, workspace, docs_dir },
        }),
    )
}

// ---------------------------------------------------------------------------
// GET /api/v1/docs
// ---------------------------------------------------------------------------

/// `GET /api/v1/docs`: the `.sdoc` files of the docs directory as documents
/// and every other file as a base64 attachment; an empty set when no
/// directory is configured (SRS-FUNC-018). The extension `.sdoc` is matched in
/// any letter case, and symbolic links to files are followed (#147).
///
/// The scanned and encoded response is cached and rebuilt only when a file's
/// size or mtime or the directory listing changes (#146).
pub async fn get_docs(State(state): State<AppState>) -> Response {
    // A Runner without documents declares no requirements: an empty set, not
    // an error (the contract defines only 200, 401 and 500 here).
    let Some(ref docs_dir) = state.docs_dir else {
        tracing::info!("GET /api/v1/docs - no docs directory configured; serving an empty set");
        return Json(DocsResponse { documents: vec![], attachments: vec![] }).into_response();
    };

    let dir = docs_dir.clone();
    let cache = state.docs_cache.clone();
    let scan_result = tokio::task::spawn_blocking(move || cached_docs(&dir, &cache)).await;

    match scan_result {
        Ok(Ok(body)) => (
            [(header::CONTENT_TYPE, "application/json")],
            axum::body::Body::from(body.as_ref().clone()),
        )
            .into_response(),
        Ok(Err(e)) => {
            tracing::error!(error = %e, "GET /api/v1/docs - failed to scan docs directory");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: ApiErrorBody {
                        code: ErrorCode::InternalError,
                        // The directory stays in the log above, not in the
                        // client's response (#145).
                        message: "failed to read the docs directory".to_string(),
                        details: None,
                        timestamp: crate::now_iso(),
                    },
                }),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "GET /api/v1/docs - task panicked");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: ApiErrorBody {
                        code: ErrorCode::InternalError,
                        message: format!("internal error: {e}"),
                        details: None,
                        timestamp: crate::now_iso(),
                    },
                }),
            )
                .into_response()
        }
    }
}

/// The cached response of `GET /api/v1/docs` (#146): the encoded JSON body
/// and the fingerprint of the directory it was built from.
#[derive(Default)]
pub struct DocsCache {
    /// Name, size and mtime of every docs file when the body was built.
    fingerprint: Vec<DocFile>,
    /// The encoded response body, shared with every request served from the
    /// cache.
    body: Option<Arc<Bytes>>,
}

/// One file of the docs directory, as the cache fingerprint sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DocFile {
    /// File name.
    name: std::ffi::OsString,
    /// Size in bytes.
    len: u64,
    /// Modification time, when the file system reports one.
    modified: Option<std::time::SystemTime>,
}

/// The regular files directly in `dir`, sorted by name. Symbolic links are
/// followed, so a link to a document is served like the document itself; a
/// link that cannot be resolved (broken, or a loop) is logged and skipped
/// (#147). Subdirectories are not descended into.
fn docs_files(dir: &std::path::Path) -> anyhow::Result<Vec<DocFile>> {
    let mut files: Vec<DocFile> = Vec::new();
    for entry in std::fs::read_dir(dir)
        .with_context(|| format!("cannot read docs directory: {}", dir.display()))?
    {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                tracing::warn!(error = %e, "skipping an unreadable entry of the docs directory");
                continue;
            }
        };
        let path = entry.path();
        // `metadata` follows a symlink; a broken one is an error here.
        let meta = match std::fs::metadata(&path) {
            Ok(meta) => meta,
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "skipping a docs entry that cannot be read"
                );
                continue;
            }
        };
        if !meta.is_file() {
            continue; // a directory, or a device or socket
        }
        files.push(DocFile {
            name: entry.file_name(),
            len: meta.len(),
            modified: meta.modified().ok(),
        });
    }
    files.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(files)
}

/// The fingerprint of `dir`: the sorted docs files with their size and mtime.
/// Any added, removed, renamed, resized or modified file changes it.
fn docs_fingerprint(dir: &std::path::Path) -> anyhow::Result<Vec<DocFile>> {
    docs_files(dir)
}

/// The encoded response of `GET /api/v1/docs`, from `cache` when the directory
/// fingerprint is unchanged and freshly scanned and encoded otherwise (#146).
fn cached_docs(dir: &std::path::Path, cache: &Mutex<DocsCache>) -> anyhow::Result<Arc<Bytes>> {
    let fingerprint = docs_fingerprint(dir)?;
    let mut cache = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(body) = &cache.body
        && cache.fingerprint == fingerprint
    {
        tracing::debug!("GET /api/v1/docs - serving cached docs");
        return Ok(body.clone());
    }
    let response = scan_docs_dir(dir)?;
    let documents = response.documents.len();
    let attachments = response.attachments.len();
    let encoded = serde_json::to_vec(&response).context("encoding the docs response")?;
    let body = Arc::new(Bytes::from(encoded));
    tracing::info!(
        documents,
        attachments,
        bytes = body.len(),
        "GET /api/v1/docs - docs scanned and cached"
    );
    cache.fingerprint = fingerprint;
    cache.body = Some(body.clone());
    Ok(body)
}

/// Scan `dir` for docs files (non-recursive).
///
/// `.sdoc` files (in any letter case) are read as UTF-8 text and placed in
/// `documents`. All other files are base64-encoded and placed in
/// `attachments`. Symbolic links to files are followed; a link that cannot be
/// resolved is skipped with a warning (#147). Entries are sorted by filename
/// for deterministic responses.
fn scan_docs_dir(dir: &std::path::Path) -> anyhow::Result<DocsResponse> {
    use base64::Engine as _;

    let mut documents: Vec<StrictdocDocument> = Vec::new();
    let mut attachments: Vec<Attachment> = Vec::new();

    for file in docs_files(dir)? {
        let path = dir.join(&file.name);
        let filename = file.name.to_string_lossy().into_owned();

        let is_sdoc = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("sdoc"));
        if is_sdoc {
            let content = std::fs::read_to_string(&path)
                .with_context(|| format!("cannot read {filename}"))?;
            let title = extract_sdoc_title(&content);
            documents.push(StrictdocDocument { filename, title, content });
        } else {
            let bytes = std::fs::read(&path).with_context(|| format!("cannot read {filename}"))?;
            let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
            let content_type = mime_type_for(&filename).to_string();
            attachments.push(Attachment { filename, content_type, data });
        }
    }

    Ok(DocsResponse { documents, attachments })
}

/// Extract the title from the first `[DOCUMENT]` block's `TITLE:` field.
fn extract_sdoc_title(content: &str) -> Option<String> {
    let mut in_document = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == "[DOCUMENT]" {
            in_document = true;
            continue;
        }
        if in_document {
            if let Some(title) = trimmed.strip_prefix("TITLE:") {
                return Some(title.trim().to_string());
            }
            // Stop at the next block marker.
            if trimmed.starts_with('[') {
                break;
            }
        }
    }
    None
}

fn mime_type_for(filename: &str) -> &'static str {
    let ext = filename.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "pdf" => "application/pdf",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "zip" => "application/zip",
        "txt" => "text/plain",
        "html" => "text/html",
        "json" => "application/json",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::{
        Router,
        routing::{get, post},
    };
    use base64::Engine as _;
    use http_body_util::BodyExt as _;
    use sqt_types::{AsanFinding, HardwareInfo, JobMetrics, MeasurementMode, Profile};
    use tokio::sync::Semaphore;
    use tower::ServiceExt as _;

    use super::*;
    use crate::{
        executor::{BackendDescriptor, ExecutionOutcome, JobContext, LifecycleBackend},
        store,
    };

    struct StubExecutor;
    impl LifecycleBackend for StubExecutor {
        type Prepared = ();
        type RawRun = ();

        fn preflight(&self) -> anyhow::Result<()> {
            Ok(())
        }
        fn describe(&self) -> BackendDescriptor {
            BackendDescriptor {
                hardware: HardwareInfo::default(),
                target_id: "test-target".to_string(),
                toolchain_versions: std::collections::HashMap::new(),
            }
        }
        fn prepare(&self, _ctx: &JobContext) -> anyhow::Result<()> {
            Ok(())
        }
        fn run(&self, _ctx: &JobContext, _prepared: &()) -> anyhow::Result<()> {
            Ok(())
        }
        fn collect(&self, _ctx: &JobContext, _raw: ()) -> anyhow::Result<ExecutionOutcome> {
            Ok(ExecutionOutcome {
                metrics: JobMetrics::default(),
                output: None,
                asan_findings: None,
                profile: None,
            })
        }
    }

    /// A backend whose job completes carrying both an `asan` job's findings
    /// and a `gprof` job's profile, as the Docker backend's `collect` does.
    struct FindingsExecutor;
    impl LifecycleBackend for FindingsExecutor {
        type Prepared = ();
        type RawRun = ();

        fn preflight(&self) -> anyhow::Result<()> {
            Ok(())
        }
        fn describe(&self) -> BackendDescriptor {
            LifecycleBackend::describe(&StubExecutor)
        }
        fn prepare(&self, _ctx: &JobContext) -> anyhow::Result<()> {
            Ok(())
        }
        fn run(&self, _ctx: &JobContext, _prepared: &()) -> anyhow::Result<()> {
            Ok(())
        }
        fn collect(&self, _ctx: &JobContext, _raw: ()) -> anyhow::Result<ExecutionOutcome> {
            Ok(ExecutionOutcome {
                metrics: JobMetrics { memory_asan_errors: Some(1), ..JobMetrics::default() },
                output: None,
                asan_findings: Some(vec![AsanFinding {
                    kind: "heap-buffer-overflow".to_string(),
                    access: Some("READ of size 4".to_string()),
                    location: Some("/src/main.c:10 in read_input".to_string()),
                    summary: "SUMMARY: AddressSanitizer: heap-buffer-overflow /src/main.c:10"
                        .to_string(),
                }]),
                profile: Some(Profile {
                    format: "gprof-flat".to_string(),
                    content: "  flat profile: total 1.0\n".to_string(),
                }),
            })
        }
    }

    /// A backend that refuses every request at submission, as the Docker
    /// backend does for an instrumentation it cannot provide.
    struct RefusingExecutor;
    impl LifecycleBackend for RefusingExecutor {
        type Prepared = ();
        type RawRun = ();

        fn preflight(&self) -> anyhow::Result<()> {
            Ok(())
        }
        fn describe(&self) -> BackendDescriptor {
            LifecycleBackend::describe(&StubExecutor)
        }
        fn check_request(&self, _request: &JobRequest) -> anyhow::Result<()> {
            anyhow::bail!("instrumentation 'valgrind' is not available")
        }
        fn prepare(&self, _ctx: &JobContext) -> anyhow::Result<()> {
            unreachable!("a refused job is never run")
        }
        fn run(&self, _ctx: &JobContext, _prepared: &()) -> anyhow::Result<()> {
            unreachable!("a refused job is never run")
        }
        fn collect(&self, _ctx: &JobContext, _raw: ()) -> anyhow::Result<ExecutionOutcome> {
            unreachable!("a refused job is never run")
        }
    }

    /// A backend whose job runs until it is cancelled, the way the Docker
    /// steps watch the flag (#63).
    struct UntilCancelledExecutor;
    impl LifecycleBackend for UntilCancelledExecutor {
        type Prepared = ();
        type RawRun = ();

        fn preflight(&self) -> anyhow::Result<()> {
            Ok(())
        }
        fn describe(&self) -> BackendDescriptor {
            LifecycleBackend::describe(&StubExecutor)
        }
        fn prepare(&self, _ctx: &JobContext) -> anyhow::Result<()> {
            Ok(())
        }
        fn run(&self, _ctx: &JobContext, _prepared: &()) -> anyhow::Result<()> {
            for _ in 0..1000 {
                if crate::docker::cancelled() {
                    return Err(crate::docker::Cancelled.into());
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            anyhow::bail!("never cancelled")
        }
        fn collect(&self, _ctx: &JobContext, _raw: ()) -> anyhow::Result<ExecutionOutcome> {
            unreachable!("run ended the job")
        }
    }

    /// A backend that records the id of every job it is asked to run, in the
    /// order it sees them; a job's id is the name of its workspace directory.
    struct OrderRecordingExecutor {
        started: Arc<std::sync::Mutex<Vec<String>>>,
    }
    impl LifecycleBackend for OrderRecordingExecutor {
        type Prepared = ();
        type RawRun = ();

        fn preflight(&self) -> anyhow::Result<()> {
            Ok(())
        }
        fn describe(&self) -> BackendDescriptor {
            LifecycleBackend::describe(&StubExecutor)
        }
        fn prepare(&self, ctx: &JobContext) -> anyhow::Result<()> {
            let id = ctx
                .workspace
                .file_name()
                .expect("the job workspace is named after the job")
                .to_string_lossy()
                .into_owned();
            self.started.lock().expect("the start-order mutex").push(id);
            Ok(())
        }
        fn run(&self, _ctx: &JobContext, _prepared: &()) -> anyhow::Result<()> {
            Ok(())
        }
        fn collect(&self, _ctx: &JobContext, _raw: ()) -> anyhow::Result<ExecutionOutcome> {
            Ok(ExecutionOutcome {
                metrics: JobMetrics::default(),
                output: None,
                asan_findings: None,
                profile: None,
            })
        }
    }

    /// How [`EndingExecutor`] ends its job.
    #[derive(Clone, Copy)]
    enum Ending {
        /// The binary outlasts the job's timeout (#68).
        Timeout,
        /// The binary cannot be built.
        Build,
        /// The binary never ran (#144).
        NeverRan,
        /// The instrumentation's tool fails.
        Tool,
        /// The Runner's own set-up is broken.
        Infrastructure,
        /// The container wrote more stdout than the capture limit (#146).
        OutputLimit,
    }

    /// A backend whose job ends without completing, as [`Ending`] says: a
    /// timeout ends `timed_out`, everything else `failed` (#68, #65).
    struct EndingExecutor {
        ending: Ending,
    }
    impl LifecycleBackend for EndingExecutor {
        type Prepared = ();
        type RawRun = ();

        fn preflight(&self) -> anyhow::Result<()> {
            Ok(())
        }
        fn describe(&self) -> BackendDescriptor {
            LifecycleBackend::describe(&StubExecutor)
        }
        fn prepare(&self, _ctx: &JobContext) -> anyhow::Result<()> {
            Ok(())
        }
        fn run(&self, _ctx: &JobContext, _prepared: &()) -> anyhow::Result<()> {
            let error = match self.ending {
                Ending::Timeout => anyhow::Error::new(crate::executor::TimedOut(
                    "timeout of 1s exceeded during measured run 1 of 1".into(),
                )),
                Ending::Build => anyhow::Error::new(crate::executor::BuildFailed(
                    "compilation failed (exit 1)".into(),
                )),
                Ending::NeverRan => anyhow::Error::new(crate::executor::BinaryNotRun(
                    "the binary './app' never ran: GNU time could not execute the binary".into(),
                )),
                Ending::Tool => anyhow::Error::new(crate::executor::ToolFailed {
                    tool: "valgrind",
                    message: "no leak summary".into(),
                }),
                Ending::Infrastructure => anyhow::anyhow!("no run image configured"),
                Ending::OutputLimit => anyhow::Error::new(crate::docker::OutputLimitExceeded {
                    container: "sqt-1".into(),
                    limit: 4096,
                }),
            };
            Err(error.context("running the binary"))
        }
        fn collect(&self, _ctx: &JobContext, _raw: ()) -> anyhow::Result<ExecutionOutcome> {
            unreachable!("run ended the job")
        }
    }

    fn test_app(docs_dir: Option<std::path::PathBuf>) -> Router {
        test_app_with(docs_dir, Arc::new(StubExecutor))
    }

    fn test_app_with(
        docs_dir: Option<std::path::PathBuf>,
        executor: Arc<dyn ExecutionBackend>,
    ) -> Router {
        let state = AppState {
            store: store::new_store(),
            workspace: std::path::PathBuf::from("/tmp"),
            keep_job_workspaces: true,
            max_finished_jobs: 1000,
            max_queued_jobs: 64,
            max_timeout_secs: 86_400,
            executor,
            job_semaphore: Arc::new(Semaphore::new(1)),
            max_concurrent_jobs: 1,
            job_queue: Arc::new(JobQueue::new(64)),
            docs_dir,
            docs_cache: Arc::new(Mutex::new(DocsCache::default())),
            runner_version: "0.0.0-test".to_string(),
            os: "linux".to_string(),
        };
        router(state, None)
    }

    async fn post_jobs(
        app: Router,
        content_type: &str,
        body: String,
    ) -> axum::http::Response<axum::body::Body> {
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/v1/jobs")
            .header("content-type", content_type)
            .body(axum::body::Body::from(body))
            .unwrap();
        app.oneshot(req).await.unwrap()
    }

    async fn body_json(body: axum::body::Body) -> serde_json::Value {
        let bytes = body.collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    // ---- GET /api/v1/jobs/{job_id} ------------------------------------------

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn get_job_unknown_id_returns_404() {
        let app = test_app(None);
        let req = axum::http::Request::builder()
            .uri("/api/v1/jobs/no-such-job")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let json = body_json(resp.into_body()).await;
        assert_eq!(json["error"]["code"], "NOT_FOUND");
    }

    // ---- GET /api/v1/docs ---------------------------------------------------

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn get_docs_not_configured_returns_an_empty_set() {
        let app = test_app(None);
        let req = axum::http::Request::builder()
            .uri("/api/v1/docs")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let json = body_json(resp.into_body()).await;
        assert_eq!(json["documents"], serde_json::json!([]));
        assert_eq!(json["attachments"], serde_json::json!([]));
    }

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn get_docs_empty_directory_returns_empty_arrays() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(Some(dir.path().to_path_buf()));
        let req = axum::http::Request::builder()
            .uri("/api/v1/docs")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let json = body_json(resp.into_body()).await;
        assert_eq!(json["documents"], serde_json::json!([]));
        assert_eq!(json["attachments"], serde_json::json!([]));
    }

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn get_docs_returns_sdoc_in_documents_and_pdf_in_attachments() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("reqs.sdoc"),
            "[DOCUMENT]\nTITLE: Test Reqs\n\n[REQUIREMENT]\nUID: R-001\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("evidence.pdf"), b"%PDF placeholder").unwrap();

        let app = test_app(Some(dir.path().to_path_buf()));
        let req = axum::http::Request::builder()
            .uri("/api/v1/docs")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let json = body_json(resp.into_body()).await;

        assert_eq!(json["documents"].as_array().unwrap().len(), 1);
        assert_eq!(json["documents"][0]["filename"], "reqs.sdoc");
        assert_eq!(json["documents"][0]["title"], "Test Reqs");
        assert!(json["documents"][0]["content"].as_str().unwrap().contains("R-001"));

        assert_eq!(json["attachments"].as_array().unwrap().len(), 1);
        assert_eq!(json["attachments"][0]["filename"], "evidence.pdf");
        assert_eq!(json["attachments"][0]["content_type"], "application/pdf");
        assert!(!json["attachments"][0]["data"].as_str().unwrap().is_empty());
    }

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn get_docs_nonexistent_directory_returns_500() {
        let app = test_app(Some(std::path::PathBuf::from("/nonexistent/path/12345")));
        let req = axum::http::Request::builder()
            .uri("/api/v1/docs")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let json = body_json(resp.into_body()).await;
        assert_eq!(json["error"]["code"], "INTERNAL_ERROR");
    }

    // ---- POST /api/v1/jobs --------------------------------------------------

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn post_job_accepted_returns_202() {
        let app = test_app(None);
        let body = serde_json::json!({ "use_case": "image_classification" });
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/v1/jobs")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let json = body_json(resp.into_body()).await;
        assert_eq!(json["status"], "accepted");
        assert!(!json["job_id"].as_str().unwrap().is_empty());
        assert_eq!(json["queue_position"], 1);
    }

    /// Verifies: SRS-INST-001, SRS-IF-002
    #[tokio::test]
    async fn post_job_outside_the_repetition_bounds_returns_400() {
        for body in [
            serde_json::json!({ "use_case": "regression", "repetitions": 0 }),
            serde_json::json!({ "use_case": "regression", "repetitions": 4_294_967_295_u64 }),
            serde_json::json!({ "use_case": "regression", "warmup_repetitions": 10_001 }),
        ] {
            let app = test_app(None);
            let req = axum::http::Request::builder()
                .method("POST")
                .uri("/api/v1/jobs")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap();
            let resp = app.oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{body}");
            let json = body_json(resp.into_body()).await;
            assert_eq!(json["error"]["code"], "VALIDATION_ERROR", "{body}");
        }
    }

    /// Verifies: SRS-INST-001, SRS-IF-002
    #[tokio::test]
    async fn post_job_with_a_zero_timeout_returns_400() {
        let body = serde_json::json!({ "use_case": "regression", "timeout_secs": 0 });
        let resp = post_jobs(test_app(None), "application/json", body.to_string()).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let json = body_json(resp.into_body()).await;
        assert_eq!(json["error"]["code"], "VALIDATION_ERROR");
        assert!(json["error"]["message"].as_str().unwrap().contains("timeout_secs"));
    }

    /// Verifies: SRS-REL-003, SRS-IF-002
    #[tokio::test]
    async fn unreadable_job_requests_return_a_validation_error_response() {
        for (content_type, body) in [
            // Unknown enum value
            ("application/json", r#"{"use_case":"depth_estimation"}"#),
            // Missing required field
            ("application/json", r#"{"repetitions":3}"#),
            // Wrong type
            ("application/json", r#"{"use_case":"regression","repetitions":"ten"}"#),
            // Malformed JSON
            ("application/json", r#"{"use_case":"#),
            // Wrong content type
            ("text/plain", r#"{"use_case":"regression"}"#),
        ] {
            let resp = post_jobs(test_app(None), content_type, body.to_string()).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{body}");
            let json = body_json(resp.into_body()).await;
            assert_eq!(json["error"]["code"], "VALIDATION_ERROR", "{body}");
            assert!(!json["error"]["message"].as_str().unwrap().is_empty(), "{body}");
        }
    }

    /// Verifies: SRS-IF-002, SRS-FUNC-005
    #[tokio::test]
    async fn job_the_backend_cannot_run_as_asked_is_refused_at_submission() {
        let app = test_app_with(None, Arc::new(RefusingExecutor));
        let body = serde_json::json!({ "use_case": "regression", "instrumentation": "valgrind" });
        let resp = post_jobs(app, "application/json", body.to_string()).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let json = body_json(resp.into_body()).await;
        assert_eq!(json["error"]["code"], "VALIDATION_ERROR");
        assert!(json["error"]["message"].as_str().unwrap().contains("valgrind"));
    }

    /// Verifies: SRS-REL-003, SRS-IF-002
    #[tokio::test]
    async fn oversized_job_request_returns_413_payload_too_large() {
        // Over axum's default body limit of 2 MiB.
        let filler = "x".repeat(3 * 1024 * 1024);
        let body = serde_json::json!({ "use_case": "regression", "input": filler });
        let resp = post_jobs(test_app(None), "application/json", body.to_string()).await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let json = body_json(resp.into_body()).await;
        assert_eq!(json["error"]["code"], "PAYLOAD_TOO_LARGE");
    }

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn post_job_returns_job_id_that_is_retrievable() {
        let state = AppState {
            store: store::new_store(),
            workspace: std::path::PathBuf::from("/tmp"),
            keep_job_workspaces: true,
            max_finished_jobs: 1000,
            max_queued_jobs: 64,
            max_timeout_secs: 86_400,
            executor: Arc::new(StubExecutor),
            job_semaphore: Arc::new(Semaphore::new(1)),
            max_concurrent_jobs: 1,
            job_queue: Arc::new(JobQueue::new(64)),
            docs_dir: None,
            docs_cache: Arc::new(Mutex::new(DocsCache::default())),
            runner_version: "0.0.0-test".to_string(),
            os: "linux".to_string(),
        };
        let app = Router::new()
            .route("/api/v1/jobs", post(create_job))
            .route("/api/v1/jobs/{job_id}", get(get_job))
            .with_state(state);

        // Submit a job and capture the job_id.
        let body = serde_json::json!({ "use_case": "regression" });
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/v1/jobs")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let json = body_json(resp.into_body()).await;
        let job_id = json["job_id"].as_str().unwrap().to_string();

        // Poll for the job - it should be found (accepted or already complete).
        let req = axum::http::Request::builder()
            .uri(format!("/api/v1/jobs/{job_id}"))
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let json = body_json(resp.into_body()).await;
        assert_eq!(json["job_id"], job_id);
        assert_eq!(json["use_case"], "regression");
    }

    /// Verifies: SRS-INST-001, SRS-IF-002
    #[tokio::test]
    async fn get_job_surfaces_captured_output() {
        // F-H1: a completed job's captured output must reach the response
        // (previously hardcoded to null, making ML precision/accuracy dead).
        use sqt_types::JobOutput;

        let state = AppState {
            store: store::new_store(),
            workspace: std::path::PathBuf::from("/tmp"),
            keep_job_workspaces: true,
            max_finished_jobs: 1000,
            max_queued_jobs: 64,
            max_timeout_secs: 86_400,
            executor: Arc::new(StubExecutor),
            job_semaphore: Arc::new(Semaphore::new(1)),
            max_concurrent_jobs: 1,
            job_queue: Arc::new(JobQueue::new(64)),
            docs_dir: None,
            docs_cache: Arc::new(Mutex::new(DocsCache::default())),
            runner_version: "0.0.0-test".to_string(),
            os: "linux".to_string(),
        };

        // Insert a completed job carrying an output block.
        {
            let req = JobRequest {
                use_case: sqt_types::WorkloadType::Regression,
                input: None,
                repetitions: 5,
                instrumentation: sqt_types::Instrumentation::default(),
                mode: MeasurementMode::Throughput,
                warmup_repetitions: None,
                timeout_secs: None,
                tags: None,
            };
            let mut job = store::JobState::new("job-1".to_string(), &req);
            job.status = JobStatus::Complete;
            job.output = Some(JobOutput {
                output_type: "regression".to_string(),
                result_consistent: true,
                outputs: Some(vec![serde_json::json!({ "prediction": 0.5 })]),
                outputs_checksum: Some("deadbeef".to_string()),
            });
            state.store.write().await.insert("job-1".to_string(), job);
        }

        let app = Router::new().route("/api/v1/jobs/{job_id}", get(get_job)).with_state(state);
        let req = axum::http::Request::builder()
            .uri("/api/v1/jobs/job-1")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let json = body_json(resp.into_body()).await;
        assert_eq!(json["output"]["result_consistent"], true);
        assert_eq!(json["output"]["outputs_checksum"], "deadbeef");
        assert_eq!(json["output"]["outputs"][0]["prediction"], 0.5);
        // The status echoes the request's measurement settings (it always
        // said "latency" before).
        assert_eq!(json["mode"], "throughput");
        assert_eq!(json["repetitions"], 5);
    }

    /// Verifies: SRS-IF-001, SRS-INST-001
    #[tokio::test]
    async fn get_job_surfaces_asan_findings_and_profile() {
        // #130: an `asan` job's findings and a `gprof` job's profile must
        // survive from what the backend collected into the `GET /jobs/{id}`
        // response, next to the metrics, not be dropped on the way.
        let mut state = queue_state(std::path::PathBuf::from("/tmp"), true, 1000, 1);
        state.executor = Arc::new(FindingsExecutor);
        let app = jobs_app(state.clone());
        let id = submit(&app).await["job_id"].as_str().unwrap().to_string();
        until_all_finished(&state).await;

        let (status, json) = status_of(&app, &id).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["status"], "complete");
        assert_eq!(json["metrics"]["memory.asan_errors"], 1);
        assert_eq!(json["asan_findings"][0]["type"], "heap-buffer-overflow");
        assert_eq!(json["asan_findings"][0]["access"], "READ of size 4");
        assert_eq!(json["asan_findings"][0]["location"], "/src/main.c:10 in read_input");
        assert!(
            json["asan_findings"][0]["summary"]
                .as_str()
                .unwrap()
                .starts_with("SUMMARY: AddressSanitizer:")
        );
        assert_eq!(json["profile"]["format"], "gprof-flat");
        assert_eq!(json["profile"]["content"], "  flat profile: total 1.0\n");

        // The whole reply is still a conformant `JobStatusResponse`.
        let response: JobStatusResponse = serde_json::from_value(json).unwrap();
        assert_eq!(response.asan_findings.unwrap()[0].kind, "heap-buffer-overflow");
        assert_eq!(response.profile.unwrap().format, "gprof-flat");
    }

    /// Verifies: SRS-INST-001
    #[test]
    fn extract_title_from_document_block() {
        let sdoc =
            "[DOCUMENT]\nTITLE: ML-L Requirements\nVERSION: 1.0\n\n[REQUIREMENT]\nUID: R-001\n";
        assert_eq!(extract_sdoc_title(sdoc), Some("ML-L Requirements".into()));
    }

    /// Verifies: SRS-INST-001
    #[test]
    fn extract_title_ignores_requirement_title() {
        let sdoc = "[DOCUMENT]\nTITLE: Doc Title\n\n[REQUIREMENT]\nTITLE: Req Title\n";
        assert_eq!(extract_sdoc_title(sdoc), Some("Doc Title".into()));
    }

    /// Verifies: SRS-INST-001
    #[test]
    fn extract_title_returns_none_when_absent() {
        let sdoc = "[DOCUMENT]\nVERSION: 1.0\n\n[REQUIREMENT]\nUID: R-001\n";
        assert_eq!(extract_sdoc_title(sdoc), None);
    }

    /// Verifies: SRS-INST-001
    #[test]
    fn mime_type_known_extensions() {
        assert_eq!(mime_type_for("report.pdf"), "application/pdf");
        assert_eq!(
            mime_type_for("data.xlsx"),
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
        );
        assert_eq!(mime_type_for("notes.txt"), "text/plain");
    }

    /// Verifies: SRS-INST-001
    #[test]
    fn mime_type_unknown_falls_back_to_octet_stream() {
        assert_eq!(mime_type_for("binary.bin"), "application/octet-stream");
        assert_eq!(mime_type_for("noextension"), "application/octet-stream");
    }

    /// Verifies: SRS-INST-001
    #[test]
    fn scan_docs_dir_splits_sdoc_from_attachments() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("reqs.sdoc"), "[DOCUMENT]\nTITLE: Reqs\n").unwrap();
        let mut pdf = std::fs::File::create(dir.path().join("evidence.pdf")).unwrap();
        pdf.write_all(b"%PDF-1.4 placeholder").unwrap();

        let result = scan_docs_dir(dir.path()).unwrap();

        assert_eq!(result.documents.len(), 1);
        assert_eq!(result.documents[0].filename, "reqs.sdoc");
        assert_eq!(result.documents[0].title.as_deref(), Some("Reqs"));

        assert_eq!(result.attachments.len(), 1);
        assert_eq!(result.attachments[0].filename, "evidence.pdf");
        assert_eq!(result.attachments[0].content_type, "application/pdf");
        // data is valid base64
        assert!(
            base64::engine::general_purpose::STANDARD.decode(&result.attachments[0].data).is_ok()
        );
    }

    /// Verifies: SRS-INST-001
    #[test]
    fn scan_docs_dir_empty_directory() {
        let dir = tempfile::tempdir().unwrap();
        let result = scan_docs_dir(dir.path()).unwrap();
        assert!(result.documents.is_empty());
        assert!(result.attachments.is_empty());
    }

    /// Verifies: SRS-INST-001
    #[test]
    fn scan_docs_dir_sorted_order() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("z-last.sdoc"), "[DOCUMENT]\nTITLE: Z\n").unwrap();
        std::fs::write(dir.path().join("a-first.sdoc"), "[DOCUMENT]\nTITLE: A\n").unwrap();

        let result = scan_docs_dir(dir.path()).unwrap();
        assert_eq!(result.documents[0].filename, "a-first.sdoc");
        assert_eq!(result.documents[1].filename, "z-last.sdoc");
    }

    // ---- GET /api/v1/version ------------------------------------------------

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn get_version_returns_200_with_required_fields() {
        let app = test_app(None);
        let req = axum::http::Request::builder()
            .uri("/api/v1/version")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let json = body_json(resp.into_body()).await;
        assert!(json["api_version"].as_str().is_some(), "api_version must be present");
        assert!(json["runner_version"].as_str().is_some(), "runner_version must be present");
        assert!(json["target_id"].as_str().is_some(), "target_id must be present");
        assert!(json["os"].as_str().is_some(), "os must be present");
        assert_eq!(
            json["max_concurrent_jobs"], 1,
            "the reference Runner declares one job at a time"
        );
        assert!(json["toolchain_versions"].is_object(), "toolchain_versions must be an object");
    }

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn get_version_api_version_is_2_1() {
        let app = test_app(None);
        let req = axum::http::Request::builder()
            .uri("/api/v1/version")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let json = body_json(resp.into_body()).await;
        assert_eq!(json["api_version"], "2.1");
    }

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn get_version_runner_version_matches_stub() {
        let app = test_app(None);
        let req = axum::http::Request::builder()
            .uri("/api/v1/version")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let json = body_json(resp.into_body()).await;
        // The test_app uses "0.0.0-test" as the runner_version.
        assert_eq!(json["runner_version"], "0.0.0-test");
    }

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn get_version_target_id_and_os_from_state() {
        let app = test_app(None);
        let req = axum::http::Request::builder()
            .uri("/api/v1/version")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let json = body_json(resp.into_body()).await;
        assert_eq!(json["target_id"], "test-target");
        assert_eq!(json["os"], "linux");
    }

    // ---- GET /api/v1/health -------------------------------------------------

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn get_health_healthy_when_workspace_and_docs_ok() {
        let dir = tempfile::tempdir().unwrap();
        // test_app uses workspace "/tmp" (exists); docs points at an existing dir.
        let app = test_app(Some(dir.path().to_path_buf()));
        let req = axum::http::Request::builder()
            .uri("/api/v1/health")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let json = body_json(resp.into_body()).await;
        assert_eq!(json["status"], "healthy");
        assert_eq!(json["checks"]["job_store"], "ok");
        assert_eq!(json["checks"]["workspace"], "ok");
        assert_eq!(json["checks"]["docs_dir"], "ok");
        assert_eq!(json["runner_version"], "0.0.0-test");
        assert_eq!(json["target_id"], "test-target");
    }

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn get_health_degraded_when_docs_not_configured() {
        let app = test_app(None);
        let req = axum::http::Request::builder()
            .uri("/api/v1/health")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        // Non-critical: still 200, but degraded.
        assert_eq!(resp.status(), StatusCode::OK);
        let json = body_json(resp.into_body()).await;
        assert_eq!(json["status"], "degraded");
        assert_eq!(json["checks"]["docs_dir"], "not_configured");
    }

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn get_health_degraded_when_docs_dir_missing() {
        let app = test_app(Some(std::path::PathBuf::from("/nonexistent/docs/zzz")));
        let req = axum::http::Request::builder()
            .uri("/api/v1/health")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let json = body_json(resp.into_body()).await;
        assert_eq!(json["status"], "degraded");
        assert_eq!(json["checks"]["docs_dir"], "missing");
    }

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn get_health_unhealthy_when_workspace_missing() {
        // Build a state whose workspace directory does not exist (critical check).
        let state = AppState {
            store: store::new_store(),
            workspace: std::path::PathBuf::from("/nonexistent/workspace/zzz"),
            keep_job_workspaces: true,
            max_finished_jobs: 1000,
            max_queued_jobs: 64,
            max_timeout_secs: 86_400,
            executor: Arc::new(StubExecutor),
            job_semaphore: Arc::new(Semaphore::new(1)),
            max_concurrent_jobs: 1,
            job_queue: Arc::new(JobQueue::new(64)),
            docs_dir: None,
            docs_cache: Arc::new(Mutex::new(DocsCache::default())),
            runner_version: "0.0.0-test".to_string(),
            os: "linux".to_string(),
        };
        let app = Router::new().route("/api/v1/health", get(get_health)).with_state(state);
        let req = axum::http::Request::builder()
            .uri("/api/v1/health")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let json = body_json(resp.into_body()).await;
        assert_eq!(json["status"], "unhealthy");
        assert_eq!(json["checks"]["workspace"], "missing");
    }

    fn queue_state(
        workspace: std::path::PathBuf,
        keep: bool,
        max_finished: usize,
        permits: usize,
    ) -> AppState {
        AppState {
            store: store::new_store(),
            workspace,
            keep_job_workspaces: keep,
            max_finished_jobs: max_finished,
            max_queued_jobs: 64,
            max_timeout_secs: 86_400,
            executor: Arc::new(StubExecutor),
            job_semaphore: Arc::new(Semaphore::new(permits)),
            max_concurrent_jobs: u32::try_from(permits).unwrap(),
            job_queue: Arc::new(JobQueue::new(64)),
            docs_dir: None,
            docs_cache: Arc::new(Mutex::new(DocsCache::default())),
            runner_version: "0.0.0-test".to_string(),
            os: "linux".to_string(),
        }
    }

    fn jobs_app(state: AppState) -> Router {
        Router::new()
            .route("/api/v1/jobs", post(create_job))
            .route("/api/v1/jobs/{job_id}", get(get_job))
            .route("/api/v1/jobs/{job_id}/cancel", post(cancel_job))
            .with_state(state)
    }

    async fn cancel(app: &Router, job_id: &str) -> (StatusCode, serde_json::Value) {
        let req = axum::http::Request::builder()
            .method("POST")
            .uri(format!("/api/v1/jobs/{job_id}/cancel"))
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        (status, body_json(resp.into_body()).await)
    }

    /// Wait until job `id` has `status`.
    async fn until_status(app: &Router, id: &str, status: &str) -> serde_json::Value {
        for _ in 0..200 {
            let (_, json) = status_of(app, id).await;
            if json["status"] == status {
                return json;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("job {id} did not reach {status}");
    }

    async fn submit(app: &Router) -> serde_json::Value {
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/v1/jobs")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(r#"{"use_case":"regression"}"#))
            .unwrap();
        body_json(app.clone().oneshot(req).await.unwrap().into_body()).await
    }

    async fn status_of(app: &Router, job_id: &str) -> (StatusCode, serde_json::Value) {
        let req = axum::http::Request::builder()
            .uri(format!("/api/v1/jobs/{job_id}"))
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        (status, body_json(resp.into_body()).await)
    }

    /// Wait until every job in the store has finished.
    async fn until_all_finished(state: &AppState) {
        for _ in 0..200 {
            let done = state.store.read().await.values().all(|j| j.status.is_terminal());
            if done {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("jobs did not finish");
    }

    /// Verifies: SRS-PERF-004, SRS-OPS-006, SRS-REL-003
    #[tokio::test]
    async fn a_job_that_does_not_complete_says_why_with_a_code() {
        for (ending, status, code, message) in [
            (Ending::Timeout, "timed_out", "TIMEOUT", "timeout of 1s exceeded"),
            (Ending::Build, "failed", "EXECUTION_ERROR", "compilation failed"),
            (Ending::NeverRan, "failed", "EXECUTION_ERROR", "never ran"),
            (Ending::Tool, "failed", "TOOL_ERROR", "valgrind failed: no leak summary"),
            (Ending::Infrastructure, "failed", "INFRASTRUCTURE_ERROR", "no run image configured"),
            (Ending::OutputLimit, "failed", "EXECUTION_ERROR", "4096"),
        ] {
            let mut state = queue_state(std::path::PathBuf::from("/tmp"), true, 1000, 1);
            state.executor = Arc::new(EndingExecutor { ending });
            let app = jobs_app(state.clone());
            let id = submit(&app).await["job_id"].as_str().unwrap().to_string();
            until_all_finished(&state).await;
            let (_, json) = status_of(&app, &id).await;
            assert_eq!(json["status"], status, "{json}");
            assert_eq!(json["error"]["code"], code, "{json}");
            let text = json["error"]["message"].as_str().unwrap();
            assert!(text.starts_with("running the binary: "), "the whole chain: {json}");
            assert!(text.contains(message), "{json}");
            if code == "TOOL_ERROR" {
                assert_eq!(json["error"]["details"]["tool"], "valgrind", "{json}");
            } else {
                assert!(json["error"].get("details").is_none(), "{json}");
            }
            assert!(json["completed_at"].is_string(), "{json}");
            assert!(json["metrics"]["time.avg_ms"].is_null(), "nothing measured: {json}");
        }
    }

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn queued_jobs_report_their_place_in_the_queue() {
        // No execution slot is free, so every job waits.
        let app = jobs_app(queue_state(std::path::PathBuf::from("/tmp"), true, 1000, 0));

        let mut ids = Vec::new();
        for expected in 1..=3 {
            let accepted = submit(&app).await;
            assert_eq!(accepted["queue_position"], expected, "{accepted}");
            ids.push(accepted["job_id"].as_str().unwrap().to_string());
        }
        for (i, id) in ids.iter().enumerate() {
            let (_, json) = status_of(&app, id).await;
            assert_eq!(json["status"], "accepted");
            assert_eq!(json["queue_position"], i + 1, "{json}");
        }
    }

    /// Jobs start in submission order (draft SRS-PERF-005, cited once the
    /// SRS revision that adds it is approved).
    ///
    /// Verifies: SRS-INST-001
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn queued_jobs_start_in_submission_order() {
        // No execution slot is free while the jobs are submitted, so all of
        // them wait in the queue; then one slot is released and they run one
        // at a time. A Runner that started them from independent tasks could
        // see them at the backend in any order; this one must not.
        let root = tempfile::tempdir().unwrap();
        let started = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut state = queue_state(root.path().to_path_buf(), true, 1000, 0);
        state.executor = Arc::new(OrderRecordingExecutor { started: started.clone() });
        let app = jobs_app(state.clone());

        let mut ids = Vec::new();
        for _ in 0..4 {
            ids.push(submit(&app).await["job_id"].as_str().unwrap().to_string());
        }

        // One slot, so the jobs start one after the other, in order.
        state.job_semaphore.add_permits(1);
        until_all_finished(&state).await;

        assert_eq!(
            *started.lock().expect("the start-order mutex"),
            ids,
            "jobs must start in submission order"
        );
    }

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn the_oldest_finished_jobs_are_evicted_and_answer_404() {
        let state = queue_state(std::path::PathBuf::from("/tmp"), true, 2, 1);
        let app = jobs_app(state.clone());

        let mut ids = Vec::new();
        for _ in 0..3 {
            ids.push(submit(&app).await["job_id"].as_str().unwrap().to_string());
            until_all_finished(&state).await;
        }

        let (status, json) = status_of(&app, &ids[0]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{json}");
        assert_eq!(json["error"]["code"], "NOT_FOUND");
        for id in &ids[1..] {
            assert_eq!(status_of(&app, id).await.0, StatusCode::OK, "{id} should still be kept");
        }
        assert_eq!(state.store.read().await.len(), 2);
    }

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn a_finished_job_leaves_no_workspace_behind_unless_asked_to() {
        for keep in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let state = queue_state(root.path().to_path_buf(), keep, 1000, 1);
            let app = jobs_app(state.clone());

            let id = submit(&app).await["job_id"].as_str().unwrap().to_string();
            until_all_finished(&state).await;

            assert_eq!(status_of(&app, &id).await.1["status"], "complete");
            assert_eq!(root.path().join(&id).exists(), keep, "keep_job_workspaces = {keep}");
        }
    }

    /// Verifies: SRS-OPS-008
    #[tokio::test]
    async fn a_running_job_is_cancelled_and_the_queued_one_behind_it_too() {
        let mut state = queue_state(std::path::PathBuf::from("/tmp"), true, 1000, 1);
        state.executor = Arc::new(UntilCancelledExecutor);
        let app = jobs_app(state.clone());
        let running = submit(&app).await["job_id"].as_str().unwrap().to_string();
        let queued = submit(&app).await["job_id"].as_str().unwrap().to_string();
        until_status(&app, &running, "running").await;

        // The queued job leaves the queue at once, without ever starting.
        let (code, json) = cancel(&app, &queued).await;
        assert_eq!(code, StatusCode::OK, "{json}");
        assert_eq!(json["status"], "cancelled", "{json}");
        assert_eq!(json["error"]["code"], "CANCELLED", "{json}");
        assert!(json["started_at"].is_null() && json["hardware"].is_null(), "{json}");

        // The running one is stopped and ends cancelled shortly after.
        let (code, json) = cancel(&app, &running).await;
        assert_eq!(code, StatusCode::ACCEPTED, "{json}");
        assert_eq!(json["status"], "running", "{json}");
        let json = until_status(&app, &running, "cancelled").await;
        assert_eq!(json["error"]["code"], "CANCELLED", "{json}");
        assert!(json["completed_at"].is_string(), "{json}");

        // Cancelling again changes nothing; an unknown id is 404.
        let (code, again) = cancel(&app, &running).await;
        assert_eq!((code, &again["status"]), (StatusCode::OK, &json["status"]));
        assert_eq!(cancel(&app, "no-such-job").await.0, StatusCode::NOT_FOUND);
        until_all_finished(&state).await;
        assert_eq!(status_of(&app, &queued).await.1["status"], "cancelled", "never started");
    }

    /// A job naming an input file outside the Runner's allowed input
    /// directories is refused at submission: 400 `VALIDATION_ERROR`, and the
    /// message names the path the client sent, not a directory of the Runner
    /// (#145).
    /// Verifies: SRS-IF-002, SRS-RES-001
    #[tokio::test]
    async fn post_job_with_an_input_outside_the_allowed_directories_returns_400() {
        let root = tempfile::tempdir().unwrap();
        let allowed = root.path().join("inputs");
        std::fs::create_dir(&allowed).unwrap();
        let outside = root.path().join("outside.txt");
        std::fs::write(&outside, b"x").unwrap();
        let inside = allowed.join("sample.bin");
        std::fs::write(&inside, b"x").unwrap();

        let executor = crate::executor::docker::DockerExecutor::new(
            crate::config::BinaryConfig {
                path: "/opt/sqt/bin/app".into(),
                args: vec![],
                env: std::collections::HashMap::new(),
                input_mode: crate::config::InputMode::Stdin,
            },
            None,
            crate::config::ToolConfig {
                run_image: Some("sqt-run:latest".into()),
                valgrind_image: None,
                coverage_image: None,
                sonar_url: None,
                sonar_token: None,
                static_image: None,
            },
            HardwareInfo::default(),
            "test-target".into(),
            std::collections::HashMap::new(),
        )
        .with_allowed_input_dirs(vec![allowed.clone()]);
        let app = test_app_with(None, Arc::new(executor));

        // A refused job is never queued, so nothing is ever executed here; the
        // accepted case is checked by the backend's own tests.
        for input in [
            outside.to_str().unwrap().to_string(),
            "/".to_string(),
            format!("{}/../outside.txt", allowed.display()),
        ] {
            let body = serde_json::json!({ "use_case": "regression", "input": input });
            let resp = post_jobs(app.clone(), "application/json", body.to_string()).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "input {input}");
            let json = body_json(resp.into_body()).await;
            assert_eq!(json["error"]["code"], "VALIDATION_ERROR", "{json}");
            // Exactly the path the client sent and nothing else: no directory
            // of the Runner's configuration is named.
            assert_eq!(
                json["error"]["message"],
                format!("input '{input}' is not an allowed input path"),
                "{json}"
            );
        }
    }

    /// Verifies: SRS-OPS-008
    #[tokio::test]
    async fn cancelling_a_finished_job_leaves_it_as_it_is() {
        let state = queue_state(std::path::PathBuf::from("/tmp"), true, 1000, 1);
        let app = jobs_app(state.clone());
        let id = submit(&app).await["job_id"].as_str().unwrap().to_string();
        until_all_finished(&state).await;
        let (code, json) = cancel(&app, &id).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(json["status"], "complete", "{json}");
        assert!(json["error"].is_null(), "{json}");
    }

    // --- Host paths never reach the client (#145) ---------------------------

    /// A message to a client keeps the reason but not the Runner's own
    /// directories: longest path first (so the job workspace does not leave a
    /// tail of the path behind), at a path boundary only (so a prefix of
    /// another name does not match), and `/` is never replaced.
    /// Verifies: SRS-REL-003
    #[test]
    fn host_paths_are_replaced_in_a_client_message() {
        let paths = vec![
            "/var/sqt".to_string(),
            "/var/sqt/workspace/job-1".to_string(),
            "/opt/sqt/bin".to_string(),
            "/".to_string(),
        ];
        let redact = |m: &str| redact_host_paths(m, &paths);

        assert_eq!(
            redact("the binary '/opt/sqt/bin/app' never ran: sh: not found"),
            "the binary '<runner-path>/app' never ran: sh: not found"
        );
        assert_eq!(
            redact("gprof: the binary left no /var/sqt/workspace/job-1/gmon.out"),
            "gprof: the binary left no <runner-path>/gmon.out"
        );
        assert_eq!(
            redact("cannot read /var/sqt/workspace/job-1: Permission denied"),
            "cannot read <runner-path>: Permission denied"
        );
        // A longer name that merely starts with a host path stays intact.
        assert_eq!(redact("cannot run /opt/sqt/binary"), "cannot run /opt/sqt/binary");
        // `/` is never a host path to hide: every path in a message starts with it.
        assert_eq!(redact("no such file: /etc/passwd"), "no such file: /etc/passwd");
        assert_eq!(redact("timeout of 1s exceeded"), "timeout of 1s exceeded");
    }

    // --- Resource bounds (#146) ---------------------------------------------

    /// A `timeout_secs` above the Runner's configured maximum is refused with
    /// 400 `VALIDATION_ERROR`; `u64::MAX` is refused, not a panic (#146).
    /// Verifies: SRS-RES-003, SRS-IF-002
    #[tokio::test]
    async fn post_job_with_a_timeout_above_the_maximum_returns_400() {
        for timeout in [86_401_u64, u64::MAX] {
            let body = serde_json::json!({ "use_case": "regression", "timeout_secs": timeout });
            let resp = post_jobs(test_app(None), "application/json", body.to_string()).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{timeout}");
            let json = body_json(resp.into_body()).await;
            assert_eq!(json["error"]["code"], "VALIDATION_ERROR", "{json}");
            let message = json["error"]["message"].as_str().unwrap();
            assert!(message.contains("timeout_secs") && message.contains("86400"), "{message}");
        }

        // The configured maximum is what counts.
        let mut state = queue_state(std::path::PathBuf::from("/tmp"), true, 1000, 1);
        state.max_timeout_secs = 60;
        let body = serde_json::json!({ "use_case": "regression", "timeout_secs": 61 });
        let resp = post_jobs(jobs_app(state), "application/json", body.to_string()).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    /// A submission while `max_queued_jobs` jobs already wait is refused and
    /// the store does not grow with queued jobs (#146).
    /// Verifies: SRS-RES-003, SRS-REL-003
    #[tokio::test]
    async fn a_submission_when_the_queue_is_full_is_refused() {
        let mut state = queue_state(std::path::PathBuf::from("/tmp"), true, 1000, 0);
        state.max_queued_jobs = 2;
        state.job_queue = Arc::new(JobQueue::new(2));
        let app = jobs_app(state.clone());
        assert_eq!(submit(&app).await["queue_position"], 1);
        assert_eq!(submit(&app).await["queue_position"], 2);

        let resp =
            post_jobs(app.clone(), "application/json", r#"{"use_case":"regression"}"#.to_string())
                .await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let json = body_json(resp.into_body()).await;
        assert_eq!(json["error"]["code"], "INTERNAL_ERROR", "{json}");
        assert!(json["error"]["message"].as_str().unwrap().contains("queue is full"), "{json}");
        assert_eq!(state.store.read().await.len(), 2, "the refused job is not stored");
    }

    /// Cancelling queued jobs does not grow the store past `max_finished_jobs`:
    /// they become terminal without ever running, so eviction happens then
    /// too (#146).
    /// Verifies: SRS-RES-003, SRS-OPS-008
    #[tokio::test]
    async fn cancelled_queued_jobs_are_evicted_like_finished_ones() {
        let state = queue_state(std::path::PathBuf::from("/tmp"), true, 2, 0);
        let app = jobs_app(state.clone());
        let mut ids = Vec::new();
        for _ in 0..5 {
            let id = submit(&app).await["job_id"].as_str().unwrap().to_string();
            let (code, json) = cancel(&app, &id).await;
            assert_eq!(code, StatusCode::OK, "{json}");
            assert_eq!(json["status"], "cancelled");
            ids.push(id);
        }
        assert_eq!(state.store.read().await.len(), 2, "only the newest finished jobs stay");
        assert_eq!(status_of(&app, &ids[0]).await.0, StatusCode::NOT_FOUND);
        assert_eq!(status_of(&app, &ids[4]).await.0, StatusCode::OK);
    }

    /// Unchanged docs are served from the cache; a changed file size or mtime
    /// and an added or removed file each rebuild it (#146).
    /// Verifies: SRS-RES-003, SRS-INST-001
    #[tokio::test]
    async fn docs_cache_is_reused_and_invalidated_by_file_or_listing_changes() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("reqs.sdoc");
        std::fs::write(&docs, "[DOCUMENT]\nTITLE: One\n").unwrap();
        let cache = Mutex::new(DocsCache::default());
        let first = cached_docs(dir.path(), &cache).unwrap();
        let second = cached_docs(dir.path(), &cache).unwrap();
        assert!(Arc::ptr_eq(&first, &second), "unchanged docs are served from the cache");

        // A new mtime with the same size rebuilds the cache.
        let mtime =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        std::fs::File::options().write(true).open(&docs).unwrap().set_modified(mtime).unwrap();
        let third = cached_docs(dir.path(), &cache).unwrap();
        assert!(!Arc::ptr_eq(&first, &third), "a changed mtime rebuilds the cache");
        let body: serde_json::Value = serde_json::from_slice(&third).unwrap();
        assert_eq!(body["documents"][0]["title"], "One");

        // A resized (and changed) file rebuilds it.
        std::fs::write(&docs, "[DOCUMENT]\nTITLE: Two\n").unwrap();
        let fourth = cached_docs(dir.path(), &cache).unwrap();
        assert!(!Arc::ptr_eq(&third, &fourth));
        let body: serde_json::Value = serde_json::from_slice(&fourth).unwrap();
        assert_eq!(body["documents"][0]["title"], "Two");

        // A new file in the listing rebuilds it.
        std::fs::write(dir.path().join("extra.txt"), "hello").unwrap();
        let fifth = cached_docs(dir.path(), &cache).unwrap();
        assert!(!Arc::ptr_eq(&fourth, &fifth));
        let body: serde_json::Value = serde_json::from_slice(&fifth).unwrap();
        assert_eq!(body["attachments"][0]["filename"], "extra.txt");

        // A removed file rebuilds it.
        std::fs::remove_file(dir.path().join("extra.txt")).unwrap();
        let sixth = cached_docs(dir.path(), &cache).unwrap();
        assert!(!Arc::ptr_eq(&fifth, &sixth));
        let body: serde_json::Value = serde_json::from_slice(&sixth).unwrap();
        assert!(body["attachments"].as_array().unwrap().is_empty());
    }

    /// A job that fails with the Runner's own paths in its error reports the
    /// reason to the client with those paths replaced; the full message is
    /// what the Runner logs (asserted through `redact_host_paths` above).
    /// Verifies: SRS-REL-003
    #[test]
    fn a_failed_jobs_error_names_no_host_path() {
        let req = JobRequest {
            use_case: sqt_types::WorkloadType::Regression,
            input: None,
            repetitions: 1,
            instrumentation: sqt_types::Instrumentation::default(),
            mode: MeasurementMode::Latency,
            warmup_repetitions: None,
            timeout_secs: None,
            tags: None,
        };
        let mut job = store::JobState::new("job-1".to_string(), &req);
        let error = anyhow::anyhow!(
            "valgrind: failed to read XML output /var/sqt/workspace/job-1/valgrind.xml"
        );
        let paths = vec!["/var/sqt".to_string(), "/var/sqt/workspace/job-1".to_string()];
        record_result(&mut job, Ok(Err(error)), &paths);

        let stored = job.error.expect("a failed job says why");
        assert_eq!(stored.code, sqt_types::JobErrorCode::InfrastructureError);
        assert_eq!(
            stored.message,
            "valgrind: failed to read XML output <runner-path>/valgrind.xml"
        );
        assert_eq!(job.status, JobStatus::Failed);
    }

    // --- The real router's auth, and the docs scan (#147) -------------------

    /// Send one request to `app`, with an `Authorization` header and a JSON
    /// body when given.
    async fn send(
        app: Router,
        method: &str,
        uri: &str,
        body: Option<&str>,
        auth: Option<&str>,
    ) -> axum::http::Response<axum::body::Body> {
        let mut b = axum::http::Request::builder().method(method).uri(uri);
        if let Some(a) = auth {
            b = b.header("authorization", a);
        }
        if body.is_some() {
            b = b.header("content-type", "application/json");
        }
        let body =
            body.map_or_else(axum::body::Body::empty, |b| axum::body::Body::from(b.to_owned()));
        app.oneshot(b.body(body).unwrap()).await.unwrap()
    }

    /// Every route of the real router — the one `main.rs` serves — with the
    /// request that reaches its handler and the status that handler answers.
    const ROUTES: [(&str, &str, Option<&str>, StatusCode); 5] = [
        ("GET", "/api/v1/version", None, StatusCode::OK),
        ("GET", "/api/v1/docs", None, StatusCode::OK),
        ("POST", "/api/v1/jobs", Some(r#"{"use_case":"regression"}"#), StatusCode::ACCEPTED),
        ("GET", "/api/v1/jobs/no-such-job", None, StatusCode::NOT_FOUND),
        ("POST", "/api/v1/jobs/no-such-job/cancel", None, StatusCode::NOT_FOUND),
    ];

    /// On the router `main.rs` actually serves, every route but `/health`
    /// demands the bearer token: without a header and with a wrong token the
    /// answer is `401`, never the handler's own status; with the right token
    /// the handler answers (#147, SRS-IF-006).
    /// Verifies: SRS-IF-006
    #[tokio::test]
    async fn every_route_but_health_requires_the_bearer_token() {
        for (method, uri, body, expected) in ROUTES {
            let state = queue_state(std::path::PathBuf::from("/tmp"), true, 1000, 1);
            let app = router(state, Some("s3cr3t-token".to_string()));

            let resp = send(app.clone(), method, uri, body, None).await;
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {uri} without a token must answer 401"
            );
            let resp = send(app.clone(), method, uri, body, Some("Bearer wrong-token")).await;
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {uri} with a wrong token must answer 401"
            );
            let resp = send(app, method, uri, body, Some("Bearer s3cr3t-token")).await;
            assert_eq!(
                resp.status(),
                expected,
                "{method} {uri} with the right token must reach its handler"
            );
        }
    }

    /// `/api/v1/health` is the one unauthenticated route of the real router:
    /// it answers `200` with no token and with a wrong one (#147).
    /// Verifies: SRS-IF-006, SRS-INST-001
    #[tokio::test]
    async fn health_is_served_without_a_token() {
        let state = queue_state(std::path::PathBuf::from("/tmp"), true, 1000, 1);
        let app = router(state, Some("s3cr3t-token".to_string()));
        for auth in [None, Some("Bearer wrong-token")] {
            let resp = send(app.clone(), "GET", "/api/v1/health", None, auth).await;
            assert_eq!(resp.status(), StatusCode::OK, "auth: {auth:?}");
        }
    }

    /// With no `auth:` section the router is built without the middleware and
    /// serves its routes unauthenticated (a startup warning says so) (#147).
    /// Verifies: SRS-IF-006
    #[tokio::test]
    async fn a_runner_without_auth_serves_its_routes_unauthenticated() {
        for (method, uri, body, expected) in ROUTES {
            let state = queue_state(std::path::PathBuf::from("/tmp"), true, 1000, 1);
            let app = router(state, None);
            let resp = send(app, method, uri, body, None).await;
            assert_eq!(resp.status(), expected, "{method} {uri} without auth configured");
        }
    }

    /// A `.SDOC` file in upper case is a document like a lower-case `.sdoc`,
    /// and a symbolic link to a file is served like the file itself; a broken
    /// link and a link to a directory are skipped (#147).
    /// Verifies: SRS-FUNC-018
    #[cfg(unix)]
    #[test]
    fn docs_scan_accepts_upper_case_sdoc_and_follows_symlinks_to_files() {
        use base64::Engine as _;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("REQS.SDOC"), "[DOCUMENT]\nTITLE: Reqs\n").unwrap();
        std::fs::write(elsewhere.path().join("evidence.txt"), "signed off\n").unwrap();
        symlink(elsewhere.path().join("evidence.txt"), dir.path().join("evidence.txt")).unwrap();
        symlink(dir.path().join("missing.sdoc"), dir.path().join("broken.sdoc")).unwrap();
        symlink(elsewhere.path(), dir.path().join("subdir")).unwrap();

        let result = scan_docs_dir(dir.path()).unwrap();

        assert_eq!(result.documents.len(), 1, "the upper-case .SDOC is a document");
        assert_eq!(result.documents[0].filename, "REQS.SDOC");
        assert_eq!(result.documents[0].title.as_deref(), Some("Reqs"));
        assert_eq!(result.attachments.len(), 1, "only the resolvable link to a file is served");
        assert_eq!(result.attachments[0].filename, "evidence.txt");
        assert_eq!(result.attachments[0].content_type, "text/plain");
        let data =
            base64::engine::general_purpose::STANDARD.decode(&result.attachments[0].data).unwrap();
        assert_eq!(data, b"signed off\n", "the link serves the file's content");
    }

    /// `GET /api/v1/docs` serves an upper-case `.SDOC` document through the
    /// real router too, and its cache rebuilds when the link appears (#147).
    /// Verifies: SRS-FUNC-018
    #[cfg(unix)]
    #[tokio::test]
    async fn get_docs_serves_a_symlinked_upper_case_sdoc() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::write(elsewhere.path().join("reqs.SDOC"), "[DOCUMENT]\nTITLE: Linked\n").unwrap();
        let state = queue_state(std::path::PathBuf::from("/tmp"), true, 1000, 1);
        let app = router(AppState { docs_dir: Some(dir.path().to_path_buf()), ..state }, None);

        // First request: the directory is empty and the empty answer is cached.
        let resp = send(app.clone(), "GET", "/api/v1/docs", None, None).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let json = body_json(resp.into_body()).await;
        assert!(json["documents"].as_array().unwrap().is_empty(), "{json}");

        symlink(elsewhere.path().join("reqs.SDOC"), dir.path().join("reqs.SDOC")).unwrap();
        let resp = send(app, "GET", "/api/v1/docs", None, None).await;
        let json = body_json(resp.into_body()).await;
        assert_eq!(json["documents"][0]["filename"], "reqs.SDOC");
        assert_eq!(json["documents"][0]["title"], "Linked");
    }
}
