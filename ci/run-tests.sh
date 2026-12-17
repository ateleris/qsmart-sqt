#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Ateleris GmbH
# SPDX-License-Identifier: ESA-PL-permissive-2.4
# Runs inside the ci build image (ci/Dockerfile); cwd is the repo checkout.
# Tests with coverage (rustfmt and clippy are separate CI jobs). Produces,
# in the workspace:
#   target/nextest/ci/junit.xml  -> published by dorny/test-reporter
#   coverage.json                -> raw llvm-cov report
#   coverage-summary.md          -> appended to the GitHub job summary
#   fulfilment-matrix.{json,md}  -> requirements fulfilment matrix (ci/fulfilment-matrix.py)
#   fulfilment-summary.md        -> appended to the GitHub job summary
# Exits non-zero if any test fails (so the workflow fails too), if the coverage
# report cannot be produced, if a test names no requirement or an unknown one,
# if COVERAGE_FAIL_UNDER is set and the Orchestrator's line coverage is below it
# (the release gate: measured on every merge, enforced at the tag), or if
# MATRIX_GATE is set to the release version and a Test requirement planned up
# to that release has no test that ran and passed in the gated job (the
# requirements release gate; a `#[ignore]`d test counts only when the JUnit of
# the job that ran it is supplied in EXTRA_JUNIT).
set -uo pipefail

# The target dir is a persistent cache shared by all CI runs. --no-report does
# not remove earlier .profraw files, so without this every run would merge the
# profiles of all previous runs (and fail on ones from another toolchain).
cargo llvm-cov clean --workspace
cargo llvm-cov --locked --no-report --workspace nextest --profile ci
status=$?

# Compilation (and nextest's junit) may live in a cached target dir outside the
# workspace (CARGO_TARGET_DIR). Copy the junit into the workspace so that
# dorny/test-reporter — which runs on the runner, not in this container — sees it.
TARGET_DIR="${CARGO_TARGET_DIR:-target}"
JUNIT=target/nextest/ci/junit.xml
if [ "$TARGET_DIR/nextest/ci/junit.xml" != "$JUNIT" ] && [ -f "$TARGET_DIR/nextest/ci/junit.xml" ]; then
  mkdir -p "$(dirname "$JUNIT")"
  cp "$TARGET_DIR/nextest/ci/junit.xml" "$JUNIT"
fi

# nextest omits the `time` attribute on <testsuite> elements (it only sets it on
# the root <testsuites> and each <testcase>). dorny/test-reporter sums per-suite
# times, so without this it reports the total as "NaNms". Backfill each suite's
# time as the sum of its testcases.
if [ -f "$JUNIT" ]; then
  node -e '
    const fs = require("fs");
    const f = process.argv[1];
    let xml = fs.readFileSync(f, "utf8");
    xml = xml.replace(/<testsuite\b([^>]*)>([\s\S]*?)<\/testsuite>/g, (m, attrs, body) => {
      if (/\stime=/.test(attrs)) return m;
      let sum = 0;
      for (const tc of body.matchAll(/<testcase\b[^>]*\stime="([\d.]+)"/g)) sum += parseFloat(tc[1]);
      return `<testsuite${attrs} time="${sum.toFixed(3)}">${body}</testsuite>`;
    });
    fs.writeFileSync(f, xml);
  ' "$JUNIT" || true
fi

# Fulfilment matrix from the tests' `/// Verifies:` lines and their results,
# against the SRS requirement list (ci/requirements.csv). A requirement is
# `verified` only when a test tagged with it ran and passed in this job; tests
# skipped here (`#[ignore]`, e.g. the Docker end-to-end suite) are reported in
# a separate category and only count when the report of the job that ran them
# is supplied in EXTRA_JUNIT (space-separated JUnit paths, passed as
# --extra-junit). Fails the job if a test names no requirement or one the SRS
# does not have; at a release tag (MATRIX_GATE), also if a planned Test
# requirement has no passing test.
extra_junit_args=()
for f in ${EXTRA_JUNIT:-}; do
  if [ -f "$f" ]; then
    extra_junit_args+=(--extra-junit "$f")
  else
    echo "EXTRA_JUNIT names $f, which does not exist" >&2
    status=1
  fi
done
python3 ci/fulfilment-matrix.py --junit "$JUNIT" "${extra_junit_args[@]}" \
  --requirements ci/requirements.csv \
  ${MATRIX_GATE:+--release-gate "$MATRIX_GATE"} \
  --json fulfilment-matrix.json --markdown fulfilment-matrix.md \
  --summary fulfilment-summary.md || status=1

# Coverage report + summary (written into the workspace). The Orchestrator
# figure is sqt-reporter alone: the Runner and the shared types are excluded.
ORCHESTRATOR_ONLY='/sqt-(runner|types)/'
# Coverage is measured on every merge, so a missing figure fails the job.
cargo llvm-cov report --json --output-path coverage.json || status=1
cargo llvm-cov report --json --output-path coverage-orchestrator.json \
  --ignore-filename-regex "$ORCHESTRATOR_ONLY" || status=1
if [ -f coverage.json ] && [ -f coverage-orchestrator.json ]; then
  node -e '
    const row = (label, f) => {
      const t = require(f).data[0].totals.lines;
      return "| " + label + " | " + t.percent.toFixed(1) + "% (" + t.covered + " / " + t.count + " lines) |\n";
    };
    require("fs").writeFileSync("coverage-summary.md",
      "## 📊 Coverage\n\n| Scope | Lines |\n|---|---|\n" +
      row("Workspace", "./coverage.json") +
      row("Orchestrator (sqt-reporter)", "./coverage-orchestrator.json") +
      "\n_Release gate: Orchestrator ≥ 80 % at the tag. Per-test results are in the **Tests** check above._\n");
  ' || true
fi

if [ -n "${COVERAGE_FAIL_UNDER:-}" ]; then
  cargo llvm-cov report --summary-only --ignore-filename-regex "$ORCHESTRATOR_ONLY" \
    --fail-under-lines "$COVERAGE_FAIL_UNDER" || status=1
fi

exit "$status"
