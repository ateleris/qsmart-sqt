// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Operator progress signals (SRS-FUNC-012, SRS-SEC-003).
//!
//! The qualification process of SRS-SEC-003 is a fixed sequence of
//! activities. This module names them as [`Step`]s, in the order a run
//! performs them, and emits the progress signal the SRS asks for at each step
//! — one line, at INFO (the default log level), naming the step
//! (`number/total` and name, with the SRS-SEC-003 activity it implements), its
//! outcome, and what the operator does next or must intervene in — so that a
//! run is guided without recourse to an external runbook.
//!
//! The line of a step is emitted as soon as the step's outcome is known, so
//! the last line of the output always carries the outcome of the step behind
//! the operator and names the step ahead (or the intervention the operator
//! must apply, or that the run stops there).
//!
//! The two activities of SRS-SEC-003 with no separate action of their own
//! (triggering external verification activities, #62, and API-profile
//! qualification, whose profile, workloads and coverage are reported through
//! their own outputs, #161–#163) are part of the step list and get a
//! `NOT PERFORMED` line where the run reaches them: they are never silently
//! skipped.
//!
//! While the jobs run, [`JobTracker`] records each job's state so the
//! orchestrator can emit a line per job as it finishes and a periodic
//! `n of m done` line ([`JOB_PROGRESS_INTERVAL`]).
//!
//! The lines go on the Reporter's tracing output, which is the plain text of
//! the `tracing` subscriber (`main.rs`): the default INFO level shows them,
//! `-q` (warn) silences them.

use std::{
    fmt::{self, Write as _},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

/// One step of the qualification process of a run, in the order the run
/// performs the steps, each mapped to the SRS-SEC-003 activity it implements.
///
/// The numbering is the run order (it is what the operator sees); the
/// SRS-SEC-003 activity of each step is part of its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Configuration and the test specifications are loaded and validated
    /// (SRS-FUNC-001, SRS-FUNC-002, SRS-FUNC-013; SRS-SEC-003 activity 2).
    ConfigAndSpecs,
    /// The Runner's contract version is read and gated (SRS-IF-008).
    RunnerVersionCheck,
    /// The Runner's declared requirements are fetched and classified
    /// (SRS-FUNC-018; SRS-SEC-003 activity 1).
    RequirementsDiscovery,
    /// Every testable requirement has a specification (SRS-FUNC-018).
    CoverageCheck,
    /// The workload jobs are submitted, polled and their measurements
    /// collected (SRS-FUNC-007; SRS-SEC-003 activity 3).
    JobExecution,
    /// Triggering project verification activities through the Runner API
    /// (SRS-FUNC-014, SRS-FUNC-015; SRS-SEC-003 activity 4) — not performed
    /// by the SQT yet (#62).
    VerificationActivities,
    /// API-profile qualification (SRS-FUNC-021 to SRS-FUNC-023;
    /// SRS-SEC-003 activity 5) — no separate action: the declared profile
    /// (#161), the workload set (#162) and the API-coverage section (#163) are
    /// reported through their own outputs.
    ApiProfileQualification,
    /// The measurements are compared against the declared constraints, and
    /// the accuracy and output-precision references are scored
    /// (SRS-FUNC-004, SRS-FUNC-016, SRS-FUNC-017; SRS-SEC-003 activities 6
    /// and 7).
    ConstraintEvaluation,
    /// The report, the evidence, the traceability matrix and the QDP are
    /// written (SRS-FUNC-008, SRS-FUNC-009, SRS-FUNC-010; SRS-SEC-003
    /// activity 8).
    ReportAndEvidence,
}

impl Step {
    /// Every step of the process, in run order.
    pub const ALL: [Self; 9] = [
        Self::ConfigAndSpecs,
        Self::RunnerVersionCheck,
        Self::RequirementsDiscovery,
        Self::CoverageCheck,
        Self::JobExecution,
        Self::VerificationActivities,
        Self::ApiProfileQualification,
        Self::ConstraintEvaluation,
        Self::ReportAndEvidence,
    ];

    /// The step's position in the process, starting at 1.
    pub fn number(self) -> usize {
        Self::ALL.iter().position(|s| *s == self).unwrap_or(0) + 1
    }

    /// How many steps the process has.
    pub fn total() -> usize {
        Self::ALL.len()
    }

    /// The step name as the operator reads it.
    pub fn name(self) -> &'static str {
        match self {
            Self::ConfigAndSpecs => "Configuration and specifications",
            Self::RunnerVersionCheck => "Runner contract version check",
            Self::RequirementsDiscovery => "Requirements discovery and baseline",
            Self::CoverageCheck => "Specification coverage check",
            Self::JobExecution => "Job execution and measurement",
            Self::VerificationActivities => "External verification-activity triggering",
            Self::ApiProfileQualification => "API-profile qualification",
            Self::ConstraintEvaluation => "Constraint evaluation",
            Self::ReportAndEvidence => "Report, evidence, traceability and QDP",
        }
    }

    /// The SRS-SEC-003 activity (or requirement) the step implements.
    pub fn activity(self) -> &'static str {
        match self {
            Self::ConfigAndSpecs => "SRS-SEC-003 activity 2",
            Self::RunnerVersionCheck => "SRS-IF-008",
            Self::RequirementsDiscovery => "SRS-SEC-003 activity 1",
            Self::CoverageCheck => "SRS-FUNC-018",
            Self::JobExecution => "SRS-SEC-003 activity 3",
            Self::VerificationActivities => "SRS-SEC-003 activity 4",
            Self::ApiProfileQualification => "SRS-SEC-003 activity 5",
            Self::ConstraintEvaluation => "SRS-SEC-003 activities 6 and 7",
            Self::ReportAndEvidence => "SRS-SEC-003 activity 8",
        }
    }

    /// Whether the SQT performs the step. The two activities it does not
    /// perform yet are named in the step list all the same.
    pub fn performed(self) -> bool {
        !matches!(self, Self::VerificationActivities | Self::ApiProfileQualification)
    }

    /// Why the step is not performed, and where it is tracked.
    fn not_performed_detail(self) -> Option<&'static str> {
        match self {
            Self::VerificationActivities => Some(
                "the SQT does not trigger project verification activities (static analysis, \
                 coding-standard conformance, coverage) through the Runner API yet (#62)",
            ),
            Self::ApiProfileQualification => Some(
                "API-profile qualification has no separate step: the declared profile, the \
                 workload results and the API-coverage section are written with the report \
                 and the traceability matrix (SRS-FUNC-021 to SRS-FUNC-023, #161-#163)",
            ),
            _ => None,
        }
    }

    /// The step after this one in the process, if any.
    pub fn next(self) -> Option<Self> {
        Self::ALL.get(self.number()).copied()
    }

    /// The step prefix every progress line of this step carries:
    /// `step 3/9 Requirements discovery and baseline (SRS-SEC-003 activity 1)`.
    fn label(self) -> String {
        format!("step {}/{} {} ({})", self.number(), Self::total(), self.name(), self.activity())
    }
}

/// Where the run goes after the step a progress line is about.
#[derive(Clone, Copy)]
enum Tail<'a> {
    /// The SQT carries on with the next step of the process.
    Next,
    /// The run (or pre-flight) ends after this step; the note says how.
    End(&'a str),
    /// The run stops at this step: the operator's intervention is what
    /// resumes it.
    Stops(&'a str),
    /// The SQT carries on, but the operator has something to look at.
    Intervention(&'a str),
}

/// Render the one progress line of `step`: the step, its outcome, and where
/// the operator goes from here.
fn render(step: Step, status: &str, detail: &str, tail: Tail<'_>) -> String {
    let mut line = format!("{}: {status} — {detail}", step.label());
    let next = step.next();
    match tail {
        Tail::Next => {
            if let Some(next) = next {
                let _ = write!(line, "; next: {}; no action needed", next.label());
            } else {
                line.push_str("; next: end of run");
            }
        }
        Tail::End(note) => {
            let _ = write!(line, "; next: {note}");
        }
        Tail::Stops(intervention) => {
            let _ = write!(line, "; the run stops here; intervention: {intervention}");
        }
        Tail::Intervention(intervention) => {
            if let Some(next) = next {
                let _ = write!(line, "; next: {}; intervention: {intervention}", next.label());
            } else {
                let _ = write!(line, "; intervention: {intervention}");
            }
        }
    }
    line
}

/// Emit a progress line at INFO, on the Reporter's tracing output.
fn emit(line: &str) {
    tracing::info!("{line}");
}

/// `step` succeeded and the SQT carries on with the next step.
pub fn ok(step: Step, detail: impl fmt::Display) {
    emit(&render(step, "OK", &detail.to_string(), Tail::Next));
}

/// `step` succeeded and the run ends after it; `end` names the end (for
/// example the exit code).
pub fn ok_end(step: Step, detail: impl fmt::Display, end: impl fmt::Display) {
    emit(&render(step, "OK", &detail.to_string(), Tail::End(&end.to_string())));
}

/// `step` failed, the run carries on (the report and the summary are still
/// written), and `intervention` is what the operator must do about it.
pub fn failed(step: Step, detail: impl fmt::Display, intervention: impl fmt::Display) {
    emit(&render(
        step,
        "FAILED",
        &detail.to_string(),
        Tail::Intervention(&intervention.to_string()),
    ));
}

/// `step` blocked the run: it stops here, and `intervention` is what the
/// operator must do to make the next run pass.
pub fn halted(step: Step, detail: impl fmt::Display, intervention: impl fmt::Display) {
    emit(&render(step, "BLOCKED", &detail.to_string(), Tail::Stops(&intervention.to_string())));
}

/// `step` is a step the SQT does not perform yet: named, with where it is
/// tracked, so it is not silently skipped (#62, #162–#163).
pub fn not_performed(step: Step) {
    let detail =
        step.not_performed_detail().unwrap_or("this SQT release does not perform this step");
    emit(&render(step, "NOT PERFORMED", detail, Tail::Next));
}

/// A detail line of `step`: a subordinate signal of the step (one job
/// finished, a submission, a periodic progress count). It names the step, so
/// the last line of the output always says where the run is.
pub fn detail(step: Step, detail: impl fmt::Display) {
    emit(&format!("{}: {detail}", step.label()));
}

/// A detail line of `step` that the operator should look at.
pub fn detail_warn(step: Step, detail: impl fmt::Display) {
    tracing::warn!("{}: {detail}", step.label());
}

/// How often the periodic job-progress line is emitted while jobs run.
pub const JOB_PROGRESS_INTERVAL: Duration = Duration::from_secs(30);

/// What the run's jobs are doing, shared by the job tasks and the periodic
/// progress line.
#[derive(Debug)]
pub struct JobTracker {
    total: usize,
    /// One state per job, by job index (the submission order).
    states: Mutex<Vec<JobState>>,
    /// `true` once the run is waiting for the jobs ([`JobTracker::open`]).
    open: AtomicUsize,
}

/// The state of one job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobState {
    /// Not submitted yet (waiting for a free concurrency slot).
    Pending,
    /// Accepted by the Runner and queued there.
    Queued,
    /// Running on the Runner.
    Running,
    /// Finished: completed, failed, cancelled or not submitted at all.
    Done,
}

/// How many of the run's jobs are in each state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobCounts {
    /// The jobs of the run.
    pub total: usize,
    /// Jobs that reached a final state.
    pub done: usize,
    /// Jobs the Runner is running.
    pub running: usize,
    /// Jobs not running yet: queued on the Runner, or not submitted yet.
    pub queued: usize,
}

impl JobTracker {
    /// A tracker for `total` jobs, all pending.
    pub fn new(total: usize) -> Self {
        Self {
            total,
            states: Mutex::new(vec![JobState::Pending; total]),
            open: AtomicUsize::new(0),
        }
    }

    /// Mark the run as waiting for its jobs, so the periodic line is emitted.
    pub fn open(&self) {
        self.open.store(1, Ordering::SeqCst);
    }

    /// Record that poll `index` was accepted by the Runner and is queued
    /// there.
    pub fn queued(&self, index: usize) {
        self.advance(index, JobState::Queued);
    }

    /// Record that poll `index` is running.
    pub fn running(&self, index: usize) {
        self.advance(index, JobState::Running);
    }

    /// Record that poll `index` is finished.
    pub fn finished(&self, index: usize) {
        self.advance(index, JobState::Done);
    }

    /// Move job `index` forward to `state`; a state never moves backwards, so
    /// a repeated poll of an earlier status cannot undo a later one.
    fn advance(&self, index: usize, state: JobState) {
        let mut states = self.states.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(current) = states.get_mut(index) {
            let rank = |s: JobState| match s {
                JobState::Pending => 0,
                JobState::Queued => 1,
                JobState::Running => 2,
                JobState::Done => 3,
            };
            if rank(state) > rank(*current) {
                *current = state;
            }
        }
    }

    /// What the run's jobs are doing now.
    pub fn counts(&self) -> JobCounts {
        let states = self.states.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = |want: JobState| states.iter().filter(|s| **s == want).count();
        let done = count(JobState::Done);
        let running = count(JobState::Running);
        let queued = count(JobState::Queued) + count(JobState::Pending);
        JobCounts { total: self.total, done, running, queued }
    }

    /// The periodic progress line, or `None` while no job is in flight.
    fn progress_line(&self) -> Option<String> {
        if self.open.load(Ordering::SeqCst) == 0 {
            return None;
        }
        let counts = self.counts();
        if counts.done == counts.total && counts.total > 0 {
            return None;
        }
        Some(counts.to_string())
    }
}

impl fmt::Display for JobCounts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} of {} job(s) done, {} running, {} queued",
            self.done, self.total, self.running, self.queued
        )
    }
}

/// Emit the periodic job-progress line for `tracker` every `interval` until
/// the returned handle is aborted (the jobs all finished, SRS-FUNC-012).
pub fn spawn_job_progress(
    tracker: std::sync::Arc<JobTracker>,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
        loop {
            ticker.tick().await;
            if let Some(line) = tracker.progress_line() {
                detail(Step::JobExecution, line);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{JobCounts, JobTracker, Step};

    /// Verifies: SRS-FUNC-012
    #[test]
    fn the_step_list_is_complete_ordered_and_names_its_activities() {
        // The step list is the SRS-SEC-003 process in run order: every step is
        // numbered once, in order, and names the activity it implements.
        assert_eq!(Step::total(), Step::ALL.len());
        for (i, step) in Step::ALL.iter().enumerate() {
            assert_eq!(step.number(), i + 1, "{step:?}");
            assert_eq!(step.next(), Step::ALL.get(i + 1).copied(), "{step:?}");
            assert!(step.activity().starts_with("SRS-"), "{step:?}");
        }
        assert_eq!(Step::ReportAndEvidence.next(), None);
    }

    /// Verifies: SRS-FUNC-012
    #[test]
    fn the_activities_the_sqt_does_not_perform_are_part_of_the_list() {
        // #62 and #162-#163: named in the step list, not silently skipped.
        let not_performed: Vec<&str> =
            Step::ALL.iter().filter(|s| !s.performed()).map(|s| s.name()).collect();
        assert_eq!(
            not_performed,
            ["External verification-activity triggering", "API-profile qualification"]
        );
        assert!(Step::VerificationActivities.activity().contains("activity 4"));
        assert!(Step::ApiProfileQualification.activity().contains("activity 5"));
    }

    /// Verifies: SRS-FUNC-012
    #[test]
    fn a_progress_line_names_the_step_the_outcome_and_the_next_action() {
        let line = super::render(
            Step::CoverageCheck,
            "OK",
            "all 2 testable requirement(s) have a specification",
            super::Tail::Next,
        );
        assert!(line.starts_with("step 4/9 Specification coverage check"), "{line}");
        assert!(line.contains("OK — all 2 testable requirement(s)"), "{line}");
        assert!(line.contains("next: step 5/9 Job execution and measurement"), "{line}");
        assert!(line.contains("no action needed"), "{line}");

        // A blocked step names the intervention and says the run stops there.
        let blocked = super::render(
            Step::CoverageCheck,
            "BLOCKED",
            "1 testable requirement(s) have no specification: REQ-B",
            super::Tail::Stops("add a specification for REQ-B, then re-run"),
        );
        assert!(blocked.contains("BLOCKED"), "{blocked}");
        assert!(blocked.contains("the run stops here"), "{blocked}");
        assert!(blocked.contains("intervention: add a specification for REQ-B"), "{blocked}");
        assert!(!blocked.contains("next:"), "{blocked}");

        // The last step ends the run instead of naming a next step.
        let last =
            super::render(Step::ReportAndEvidence, "OK", "written", super::Tail::End("end of run"));
        assert!(last.contains("next: end of run"), "{last}");
    }

    /// Verifies: SRS-FUNC-012
    #[test]
    fn a_job_state_only_moves_forwards() {
        let tracker = JobTracker::new(3);
        assert_eq!(tracker.counts(), JobCounts { total: 3, done: 0, running: 0, queued: 3 });
        tracker.queued(0);
        tracker.running(0);
        tracker.queued(1);
        assert_eq!(tracker.counts(), JobCounts { total: 3, done: 0, running: 1, queued: 2 });
        // A repeated poll of an earlier status never moves a job backwards.
        tracker.queued(0);
        assert_eq!(tracker.counts().running, 1);
        tracker.finished(0);
        assert_eq!(tracker.counts(), JobCounts { total: 3, done: 1, running: 0, queued: 2 });
        // An index past the job list is ignored, not a panic.
        tracker.finished(99);
        assert_eq!(tracker.counts().done, 1);
    }

    /// Verifies: SRS-FUNC-012
    #[test]
    fn the_periodic_line_reports_progress_while_jobs_run() {
        let tracker = Arc::new(JobTracker::new(2));
        tracker.queued(0);
        tracker.running(0);
        // Before the wait is open, nothing is emitted.
        assert!(tracker.progress_line().is_none());
        tracker.open();
        assert_eq!(
            tracker.progress_line().as_deref(),
            Some("0 of 2 job(s) done, 1 running, 1 queued")
        );
        tracker.finished(0);
        tracker.finished(1);
        // Once every job is done there is nothing left to report.
        assert!(tracker.progress_line().is_none());
    }
}
