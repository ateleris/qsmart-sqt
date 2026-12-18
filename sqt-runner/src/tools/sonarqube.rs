// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! `static.critical_issues` and `static.major_issues`: issue counts from a
//! `SonarQube` server.

use std::{
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};

use crate::docker::{self, Cancelled};

/// How often the wait for a `SonarQube` answer checks the job's cancellation
/// flag (#148).
const CANCEL_POLL: Duration = Duration::from_millis(50);

/// Query the `SonarQube` API for critical and major issues.
///
/// Uses the `api/issues/search` endpoint with component key derived from
/// the project name (typically the binary name).
///
/// Every outbound call has a bound (#148): `connect_timeout` for connecting
/// and `request_timeout` for one request, and neither may go past the job's
/// `deadline` — a hung `SonarQube` must not hold the job slot beyond the job's
/// own deadline. The job's cancellation flag is checked before each request
/// and while waiting for its answer, so a cancel stops the query promptly.
///
/// # Errors
///
/// Returns an error when the server cannot be reached, answers with a failure
/// status, does not answer in time, or the job is cancelled ([`Cancelled`] is
/// in the error chain, so the job ends `cancelled`).
pub fn collect(
    sonar_url: &str,
    sonar_token: &str,
    project_key: &str,
    connect_timeout: Duration,
    request_timeout: Duration,
    deadline: Instant,
) -> Result<(i64, i64)> {
    let critical = fetch_issue_count(
        sonar_url,
        sonar_token,
        project_key,
        "CRITICAL",
        connect_timeout,
        request_timeout,
        deadline,
    )?;
    let major = fetch_issue_count(
        sonar_url,
        sonar_token,
        project_key,
        "MAJOR",
        connect_timeout,
        request_timeout,
        deadline,
    )?;
    Ok((critical, major))
}

/// Fetch the issue count of `severity`, bounded by `request_timeout` and the
/// job `deadline`, stopping early when the job is cancelled (#148).
fn fetch_issue_count(
    sonar_url: &str,
    sonar_token: &str,
    project_key: &str,
    severity: &'static str,
    connect_timeout: Duration,
    request_timeout: Duration,
    deadline: Instant,
) -> Result<i64> {
    if docker::cancelled() {
        return Err(Cancelled.into());
    }
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        bail!("sonarqube: the job's deadline passed before the {severity} query");
    }
    let timeout = request_timeout.min(left);
    let connect = connect_timeout.min(timeout);
    let url = format!(
        "{}/api/issues/search?componentKeys={}&severities={}&resolved=false&ps=1",
        sonar_url.trim_end_matches('/'),
        project_key,
        severity,
    );

    // The request runs on its own thread so the wait can keep watching the
    // job's cancellation flag; the client's own timeout (at most `timeout`)
    // ends the thread even after the job has been cancelled and abandoned.
    let (tx, rx) = mpsc::channel();
    let token = sonar_token.to_string();
    thread::spawn(move || {
        let _ = tx.send(fetch(&url, &token, severity, connect, timeout));
    });

    let wait_until = Instant::now().checked_add(timeout);
    loop {
        if docker::cancelled() {
            return Err(Cancelled.into());
        }
        match rx.recv_timeout(CANCEL_POLL) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if wait_until.is_none_or(|d| Instant::now() >= d) {
                    bail!(
                        "sonarqube: the {severity} query did not finish within {:.1}s",
                        timeout.as_secs_f64()
                    );
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                bail!("sonarqube: the {severity} request thread ended without a result")
            }
        }
    }
}

/// One `api/issues/search` request with the given connect and overall
/// timeouts.
fn fetch(
    url: &str,
    token: &str,
    severity: &str,
    connect_timeout: Duration,
    timeout: Duration,
) -> Result<i64> {
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(timeout)
        .build()
        .context("sonarqube: failed to build the HTTP client")?;
    let resp = client
        .get(url)
        .basic_auth(token, Option::<&str>::None)
        .send()
        .context("sonarqube: failed to connect to SonarQube API")?;

    if !resp.status().is_success() {
        bail!("sonarqube: API returned status {} for severity {}", resp.status(), severity);
    }

    let body: serde_json::Value = resp.json().with_context(|| {
        format!("sonarqube: failed to parse JSON response for severity {severity}")
    })?;

    body["total"].as_i64().with_context(|| {
        format!("sonarqube: 'total' field missing or not an integer for severity {severity}")
    })
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        net::TcpListener,
        sync::{Arc, Mutex},
    };

    use axum::{
        Json, Router,
        extract::Query,
        http::{HeaderMap, StatusCode},
        response::IntoResponse as _,
        routing::get,
    };
    use base64::Engine as _;

    use super::*;

    /// One request the mock `SonarQube` received.
    #[derive(Debug, Clone)]
    struct Seen {
        severity: String,
        component: String,
        resolved: String,
        authorization: Option<String>,
    }

    /// Spawn a mock `SonarQube` API. `mode` selects its answer: `"ok"` returns
    /// 3 CRITICAL and 7 MAJOR issues, `"error"` returns HTTP 500, `"no-total"`
    /// returns an object without `total`, `"bad-json"` returns invalid JSON.
    async fn spawn_sonar(mode: &'static str) -> (String, Arc<Mutex<Vec<Seen>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorder = seen.clone();
        let app = Router::new().route(
            "/api/issues/search",
            get(move |Query(q): Query<HashMap<String, String>>, headers: HeaderMap| {
                let recorder = recorder.clone();
                async move {
                    let severity = q.get("severities").cloned().unwrap_or_default();
                    recorder.lock().unwrap().push(Seen {
                        severity: severity.clone(),
                        component: q.get("componentKeys").cloned().unwrap_or_default(),
                        resolved: q.get("resolved").cloned().unwrap_or_default(),
                        authorization: headers
                            .get(axum::http::header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned),
                    });
                    match mode {
                        "ok" => {
                            let total = if severity == "CRITICAL" { 3 } else { 7 };
                            (StatusCode::OK, Json(serde_json::json!({ "total": total })))
                                .into_response()
                        }
                        "error" => (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({ "errors": [{ "msg": "boom" }] })),
                        )
                            .into_response(),
                        "no-total" => (StatusCode::OK, Json(serde_json::json!({ "issues": [] })))
                            .into_response(),
                        _ => (
                            StatusCode::OK,
                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                            "{not valid json",
                        )
                            .into_response(),
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), seen)
    }

    /// Issues are counted by severity from the `SonarQube` API, each query
    /// asking for one severity of the project and carrying the configured
    /// token as HTTP basic-auth credentials (SRS-FUNC-005).
    /// Verifies: SRS-FUNC-005
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn issues_are_counted_by_severity_with_the_configured_token() {
        let (url, seen) = spawn_sonar("ok").await;
        let (critical, major) = collect(
            &url,
            "my-token",
            "my-project",
            Duration::from_secs(2),
            Duration::from_secs(5),
            Instant::now() + Duration::from_secs(30),
        )
        .expect("the two queries succeed");
        assert_eq!((critical, major), (3, 7), "CRITICAL and MAJOR issue counts");

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "one query per severity: {seen:?}");
        assert_eq!(seen[0].severity, "CRITICAL");
        assert_eq!(seen[1].severity, "MAJOR");
        for request in seen.iter() {
            assert_eq!(request.component, "my-project");
            assert_eq!(request.resolved, "false");
            let expected =
                format!("Basic {}", base64::engine::general_purpose::STANDARD.encode("my-token:"));
            assert_eq!(request.authorization.as_deref(), Some(expected.as_str()));
        }
    }

    /// A `SonarQube` error status, a response without `total`, and malformed
    /// JSON are each reported as a `SonarQube` error naming the severity —
    /// never silently counted as zero issues (SRS-FUNC-005).
    /// Verifies: SRS-FUNC-005
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sonarqube_errors_are_reported_not_counted_as_zero() {
        for (mode, expected) in [
            ("error", "status 500 Internal Server Error"),
            ("no-total", "'total' field missing"),
            ("bad-json", "failed to parse JSON"),
        ] {
            let (url, _seen) = spawn_sonar(mode).await;
            let err = collect(
                &url,
                "token",
                "project",
                Duration::from_secs(2),
                Duration::from_secs(5),
                Instant::now() + Duration::from_secs(30),
            )
            .expect_err("a failed query is an error, not zero issues");
            let message = format!("{err:#}");
            assert!(message.contains(expected), "{mode}: {message}");
            assert!(message.contains("CRITICAL"), "{mode}: names the severity: {message}");
        }
    }

    /// A server that accepts a connection and never answers, as a hung
    /// `SonarQube` does. The listener lives on its own thread; the returned
    /// address is what to query.
    fn silent_server() -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a local port");
        let addr = listener.local_addr().expect("local address");
        thread::spawn(move || {
            // Accept and hold the connection open without writing a response.
            if let Ok((stream, _)) = listener.accept() {
                thread::sleep(Duration::from_secs(2));
                drop(stream);
            }
        });
        addr
    }

    /// A `SonarQube` that never answers cannot hold the job slot: the query
    /// times out within its configured request timeout and within the job's
    /// deadline (#148).
    /// Verifies: SRS-RES-003
    #[test]
    fn a_hung_sonarqube_times_out_within_the_job_deadline() {
        let addr = silent_server();
        let url = format!("http://{addr}");
        let start = Instant::now();
        let err = collect(
            &url,
            "token",
            "project",
            Duration::from_millis(100),
            Duration::from_millis(200),
            Instant::now() + Duration::from_secs(5),
        )
        .expect_err("a hung server must time out");
        assert!(format!("{err:#}").to_lowercase().contains("sonarqube"), "{err:#}");
        assert!(start.elapsed() < Duration::from_secs(2), "bounded: {:?}", start.elapsed());

        // A job deadline that has already passed skips the query entirely.
        let err = collect(
            &url,
            "token",
            "project",
            Duration::from_millis(100),
            Duration::from_millis(200),
            Instant::now(),
        )
        .expect_err("the deadline passed");
        assert!(format!("{err:#}").contains("deadline"), "{err:#}");
    }

    /// A cancel arriving while the `SonarQube` query waits for an answer stops
    /// it promptly instead of waiting for the timeout (#148).
    /// Verifies: SRS-OPS-008
    #[test]
    fn a_cancelled_job_stops_the_sonarqube_query() {
        let addr = silent_server();
        let url = format!("http://{addr}");
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let canceller = {
            let flag = flag.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(100));
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            })
        };
        let start = Instant::now();
        let err = docker::with_job(flag, "job-sonar", || {
            collect(
                &url,
                "token",
                "project",
                Duration::from_secs(5),
                Duration::from_secs(5),
                Instant::now() + Duration::from_secs(10),
            )
        })
        .expect_err("cancelled while waiting");
        canceller.join().expect("the canceller thread ends");
        assert!(
            crate::docker::is_cancelled_error(&err),
            "a cancelled error, not a timeout: {err:#}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "stopped promptly: {:?}",
            start.elapsed()
        );
    }
}
