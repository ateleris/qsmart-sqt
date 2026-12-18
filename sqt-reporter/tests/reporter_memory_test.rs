// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Reporter memory bounds and evidence volume (#156): a Runner response body
//! over the configured limit fails cleanly instead of being buffered, a large
//! but steadily streaming body succeeds under the idle timeout, only a job's
//! final status response is persisted as evidence, and the evidence file
//! extension comes from the response Content-Type.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{Json, Router, extract::Path, routing::get};
use sqt_reporter::{
    api::{ApiClient, client::ClientOptions},
    evidence::{EvidenceStore, RunDir},
    orchestrator,
};
use sqt_types::{JobMetrics, JobStatus, JobStatusResponse, MeasurementMode};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

const VERSION_BODY: &str = r#"{"api_version":"3.0","runner_version":"0.1.0","target_id":"x","os":"linux","toolchain_versions":{},"max_input_bytes":67108864}"#;

/// What the scripted server does after reading one request.
#[derive(Clone, Copy)]
enum Step {
    /// Stream a body of `len` bytes without Content-Length, in 16 KiB chunks.
    Oversized(usize),
    /// Stream `body` in chunks of `chunk_len` bytes, pausing `gap` between
    /// them.
    Slow { body: &'static str, chunk_len: usize, gap: Duration },
    /// Answer with a status, content type and body.
    Respond { status: u16, content_type: &'static str, body: &'static str },
}

/// Serve `script`, one step per connection; the last step repeats.
async fn scripted_server(script: Vec<Step>) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let served = count.clone();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let n = served.fetch_add(1, Ordering::SeqCst);
            let step = script[n.min(script.len() - 1)];
            tokio::spawn(handle(stream, step));
        }
    });
    (url, count)
}

async fn handle(mut stream: TcpStream, step: Step) {
    if !read_request(&mut stream).await {
        return;
    }
    match step {
        Step::Oversized(len) => {
            let head =
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n";
            if stream.write_all(head.as_bytes()).await.is_err() {
                return;
            }
            let chunk = vec![b'x'; 16 * 1024];
            let mut sent = 0;
            while sent < len {
                let take = chunk.len().min(len - sent);
                if stream.write_all(&chunk[..take]).await.is_err() {
                    return;
                }
                sent += take;
            }
        }
        Step::Slow { body, chunk_len, gap } => {
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            if stream.write_all(head.as_bytes()).await.is_err() {
                return;
            }
            for chunk in body.as_bytes().chunks(chunk_len) {
                if stream.write_all(chunk).await.is_err() {
                    return;
                }
                let _ = stream.flush().await;
                tokio::time::sleep(gap).await;
            }
        }
        Step::Respond { status, content_type, body } => {
            let head = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            if stream.write_all(head.as_bytes()).await.is_err() {
                return;
            }
            let _ = stream.write_all(body.as_bytes()).await;
        }
    }
}

/// Read the request head and body; `false` if the connection closed first.
async fn read_request(stream: &mut TcpStream) -> bool {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    let head_end = loop {
        let Ok(n) = stream.read(&mut chunk).await else { return false };
        if n == 0 {
            return false;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
    let length: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .map_or(0, |v| v.trim().parse().unwrap_or(0));
    while buf.len() < head_end + length {
        let Ok(n) = stream.read(&mut chunk).await else { return false };
        if n == 0 {
            return false;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    true
}

fn client(url: &str, options: ClientOptions) -> ApiClient {
    ApiClient::new(url, None, options).unwrap()
}

/// Verifies: SRS-RES-003
#[tokio::test]
async fn a_response_body_over_the_limit_fails_cleanly_naming_the_limit() {
    let (url, served) = scripted_server(vec![Step::Oversized(4 * 1024 * 1024)]).await;
    let options = ClientOptions {
        retry_max: 3,
        max_response_bytes: 1024,
        request_timeout_secs: 1,
        ..ClientOptions::default()
    };
    let err = client(&url, options).get_version().await.unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("runner.max_response_bytes"), "{msg}");
    assert!(msg.contains("1024"), "the error names the limit: {msg}");
    assert!(!msg.contains("Failed to parse"), "no partial parse: {msg}");
    assert_eq!(served.load(Ordering::SeqCst), 1, "an over-limit body is not retried");
}

/// Verifies: SRS-FUNC-020
#[tokio::test]
async fn a_slow_but_steady_body_succeeds_with_the_idle_timeout() {
    let (url, served) = scripted_server(vec![Step::Slow {
        body: VERSION_BODY,
        chunk_len: 16,
        gap: Duration::from_millis(250),
    }])
    .await;
    let options = ClientOptions {
        retry_max: 0,
        request_timeout_secs: 1,
        max_response_bytes: 128 * 1024,
        ..ClientOptions::default()
    };
    let version = client(&url, options)
        .get_version()
        .await
        .expect("chunks closer together than the idle timeout must succeed");
    assert_eq!(version.api_version, "3.0");
    assert_eq!(served.load(Ordering::SeqCst), 1);
}

/// Verifies: SRS-FUNC-008, SRS-PERF-003
#[tokio::test]
async fn only_the_final_status_response_is_persisted() {
    let polls = Arc::new(AtomicUsize::new(0));
    let served = Arc::clone(&polls);
    let app = Router::new().route(
        "/api/v1/jobs/{job_id}",
        get(move |Path(job_id): Path<String>| {
            let n = served.fetch_add(1, Ordering::SeqCst);
            async move {
                let status = if n == 0 { JobStatus::Running } else { JobStatus::Complete };
                Json(JobStatusResponse {
                    job_id,
                    use_case: sqt_types::WorkloadType::Regression,
                    mode: MeasurementMode::Latency,
                    repetitions: 1,
                    status,
                    queue_position: None,
                    created_at: "2026-01-01T00:00:00Z".into(),
                    started_at: Some("2026-01-01T00:00:01Z".into()),
                    completed_at: Some("2026-01-01T00:00:02Z".into()),
                    error: None,
                    tags: None,
                    hardware: None,
                    metrics: JobMetrics::default(),
                    output: None,
                    asan_findings: None,
                    profile: None,
                    tool_errors: Vec::new(),
                })
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let options = ClientOptions {
        retry_max: 0,
        poll_interval_initial_secs: 1,
        poll_interval_max_secs: 1,
        ..ClientOptions::default()
    };
    let client = client(&format!("http://{addr}"), options);
    let final_resp =
        client.wait_for_job("job-1", Duration::from_secs(30)).await.expect("job completes");
    assert_eq!(final_resp.status, JobStatus::Complete);
    assert_eq!(polls.load(Ordering::SeqCst), 2, "one running poll and one final poll");

    let tmp = tempfile::tempdir().unwrap();
    let mut store = EvidenceStore::new(RunDir::create(tmp.path()).unwrap()).unwrap();
    orchestrator::persist_runner_responses(&client, &mut store);
    let entries = store.manifest();
    assert_eq!(entries.len(), 1, "only the final status is evidence: {entries:?}");
    assert_eq!(entries[0].id, "evidence/runner/0001-get_job_status-job-1.json");
    assert_eq!(entries[0].details["http_status"], "200");
    let stored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(store.run().path.join(&entries[0].id)).unwrap())
            .unwrap();
    assert_eq!(stored["status"], "complete", "the intermediate running poll is not kept");
}

/// Verifies: SRS-FUNC-008
#[tokio::test]
async fn evidence_extension_comes_from_the_content_type() {
    let (url, _) = scripted_server(vec![
        Step::Respond { status: 500, content_type: "text/plain", body: "upstream down" },
        Step::Respond { status: 200, content_type: "application/json", body: VERSION_BODY },
    ])
    .await;
    let options = ClientOptions { retry_max: 0, ..ClientOptions::default() };
    let client = client(&url, options);
    let err = client.get_version().await.expect_err("the 500 is an error");
    assert!(format!("{err:#}").contains("upstream down"), "{err:#}");
    client.get_version().await.expect("the second response is valid");

    let tmp = tempfile::tempdir().unwrap();
    let mut store = EvidenceStore::new(RunDir::create(tmp.path()).unwrap()).unwrap();
    orchestrator::persist_runner_responses(&client, &mut store);
    let ids: Vec<&str> = store.manifest().iter().map(|e| e.id.as_str()).collect();
    assert_eq!(
        ids,
        ["evidence/runner/0001-get_version.txt", "evidence/runner/0002-get_version.json"],
        "the extension follows the response Content-Type"
    );
    assert_eq!(
        std::fs::read(store.run().path.join(ids[0])).unwrap(),
        b"upstream down",
        "the non-2xx error response is persisted as evidence"
    );
}
