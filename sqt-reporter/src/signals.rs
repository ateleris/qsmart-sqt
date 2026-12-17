// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Graceful shutdown on termination signals (SRS-OPS-008): one signal stops
//! new submissions, a second cancels the jobs still in flight on the Runner,
//! and a third ends the process at once.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// The exit code of a run a termination signal interrupted (SRS-OPS-001,
/// SRS-OPS-008).
pub const INTERRUPTED_EXIT_CODE: i32 = 2;

/// How long the Orchestrator waits, after the second termination signal, for
/// the Runner to acknowledge the cancellation of a job still in flight
/// (SRS-OPS-008).
pub const CANCEL_WAIT: Duration = Duration::from_secs(30);

/// Extra time after the settle window for the report and summary to be
/// written before the process ends at once with [`INTERRUPTED_EXIT_CODE`].
const REPORT_GRACE: Duration = Duration::from_secs(5);

/// The termination signals of this process as one stream: Ctrl-C (SIGINT) and
/// SIGTERM on Unix, Ctrl-C elsewhere.
///
/// The handlers are installed once for the whole run and every signal is sent
/// into the channel, so a second signal that arrives while the first is being
/// handled is queued instead of lost (#154).
///
/// # Panics
///
/// Panics if the OS signal handlers cannot be installed.
pub fn termination_signals() -> mpsc::Receiver<()> {
    let (tx, rx) = mpsc::channel(8);
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sigint =
                signal(SignalKind::interrupt()).expect("failed to install SIGINT handler");
            let mut sigterm =
                signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
            loop {
                tokio::select! {
                    _ = sigint.recv() => {},
                    _ = sigterm.recv() => {},
                }
                if tx.send(()).await.is_err() {
                    break;
                }
            }
        }
        #[cfg(not(unix))]
        {
            while tokio::signal::ctrl_c().await.is_ok() {
                if tx.send(()).await.is_err() {
                    break;
                }
            }
        }
    });
    rx
}

/// Drive the two shutdown tokens from a stream of termination signals
/// (SRS-OPS-008, #154):
///
/// * the first signal cancels `shutdown`, which stops new submissions and lets
///   the jobs already on the Runner finish;
/// * the second cancels `abort`, which cancels the jobs on the Runner and
///   waits at most [`CANCEL_WAIT`] for them to settle;
/// * a third signal — or any signal after the settle window — ends the process
///   at once with [`INTERRUPTED_EXIT_CODE`], and so does a watchdog when the
///   settle window and the report grace have passed.
///
/// `exit` is called with the exit code instead of exiting the process
/// directly, so tests can drive the handler with their own signal channel and
/// record the exit.
pub fn spawn_signal_handler(
    mut signals: mpsc::Receiver<()>,
    exit: impl Fn(i32) + Send + Sync + 'static,
) -> (CancellationToken, CancellationToken) {
    let (shutdown, abort) = (CancellationToken::new(), CancellationToken::new());
    let (s, a) = (shutdown.clone(), abort.clone());
    tokio::spawn(async move {
        let exit = Arc::new(exit);
        let mut seen = 0u32;
        let mut settle_until: Option<Instant> = None;
        while signals.recv().await.is_some() {
            let now = Instant::now();
            if settle_until.is_some_and(|deadline| now >= deadline) {
                tracing::error!("Termination signal after the settle window -- exiting at once");
                exit(INTERRUPTED_EXIT_CODE);
                return;
            }
            seen += 1;
            match seen {
                1 => {
                    s.cancel();
                    tracing::warn!(
                        "Shutdown signal received -- no further jobs are submitted; waiting for \
                         the jobs already running to finish (signal again to cancel them)"
                    );
                }
                2 => {
                    a.cancel();
                    settle_until = Some(now + CANCEL_WAIT + REPORT_GRACE);
                    tracing::warn!(
                        "Second shutdown signal -- cancelling the running jobs on the Runner"
                    );
                    let exit = Arc::clone(&exit);
                    tokio::spawn(async move {
                        tokio::time::sleep(CANCEL_WAIT + REPORT_GRACE).await;
                        tracing::error!(
                            "Jobs did not settle after the second signal -- exiting at once"
                        );
                        exit(INTERRUPTED_EXIT_CODE);
                    });
                }
                _ => {
                    tracing::error!("Third shutdown signal -- exiting at once");
                    exit(INTERRUPTED_EXIT_CODE);
                    return;
                }
            }
        }
    });
    (shutdown, abort)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies: SRS-OPS-008
    #[tokio::test]
    async fn signals_are_not_lost_and_become_shutdown_then_abort() {
        let (tx, rx) = mpsc::channel(8);
        let exited = Arc::new(std::sync::Mutex::new(None));
        let record = Arc::clone(&exited);
        let (shutdown, abort) = spawn_signal_handler(rx, move |code| {
            *record.lock().unwrap() = Some(code);
        });

        // Both signals arrive back to back, before the handler has necessarily
        // run: the second must not be lost (#154).
        tx.send(()).await.unwrap();
        tx.send(()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            shutdown.cancelled().await;
            abort.cancelled().await;
        })
        .await
        .expect("both signals are handled");
        assert!(exited.lock().unwrap().is_none(), "two signals do not exit");

        assert!(shutdown.is_cancelled());
        assert!(abort.is_cancelled());
    }

    /// Verifies: SRS-OPS-008, SRS-OPS-001
    #[tokio::test]
    async fn a_third_signal_exits_immediately_with_the_interrupted_code() {
        let (tx, rx) = mpsc::channel(8);
        let exited = Arc::new(std::sync::Mutex::new(None));
        let record = Arc::clone(&exited);
        let (shutdown, abort) =
            spawn_signal_handler(rx, move |code| *record.lock().unwrap() = Some(code));

        for _ in 0..3 {
            tx.send(()).await.unwrap();
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if *exited.lock().unwrap() == Some(INTERRUPTED_EXIT_CODE) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a third signal ends the process at once");
        assert!(shutdown.is_cancelled());
        assert!(abort.is_cancelled());
    }
}
