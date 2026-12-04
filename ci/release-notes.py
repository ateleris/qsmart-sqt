#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Ateleris GmbH
# SPDX-License-Identifier: ESA-PL-permissive-2.4
"""Write the release notes of a tagged SQT release.

The release pipeline calls this after it has built and checksummed the
assets, so the notes are generated, never written by hand (SQT-TN-AP,
status accounting). They name the release, list what changed since the
previous release tag, including the third-party crates added, removed and
updated, summarise the verification run of the tag and list the delivered
assets with their SHA-256 values.

Inputs, all produced earlier in the same release job:
  --changes FILE    `git log --first-parent --merges --format=%s%x00%b%x1e`
                    of the range since the previous release tag
  --matrix FILE     fulfilment-matrix.json (ci/fulfilment-matrix.py)
  --coverage FILE   coverage-orchestrator.json (cargo llvm-cov, sqt-reporter only)
  --sums FILE       dist/SHA256SUMS
  --images FILE     dist/IMAGES.txt
  --lock FILE       Cargo.lock of the tag (default: ./Cargo.lock)
  --previous-lock FILE
                    Cargo.lock at the previous release tag (`git show`);
                    omitted for the first release
"""

import argparse
import json
import re
import sys
import tomllib
from datetime import datetime, timezone
from pathlib import Path

PR_MERGE = re.compile(r"^Merge pull request #(\d+) from [^/\s]+/(\S+)$")
TOOLCHAIN = re.compile(r'^channel\s*=\s*"([^"]+)"', re.MULTILINE)
ENGINE = re.compile(r"^# Docker Engine (\S+), (\w+) image store$", re.MULTILINE)
COVERAGE_GATE = 80


def read_changes(path: Path) -> tuple[list, list]:
    """Merged pull requests as (number, title), split into changes and dependency bumps."""
    changes, deps = [], []
    for record in path.read_text().split("\x1e"):
        record = record.strip("\n")
        if not record:
            continue
        subject, _, body = record.partition("\x00")
        m = PR_MERGE.match(subject.strip())
        if not m:
            continue  # a merge that is not a pull request
        number, branch = int(m.group(1)), m.group(2)
        title = next((line.strip() for line in body.splitlines() if line.strip()), branch)
        (deps if branch.startswith("dependabot/") else changes).append((number, title))
    return changes, deps


def read_lock(path: Path) -> dict:
    """Third-party crates of a Cargo.lock: name -> set of versions.

    Workspace crates have no `source` and are left out. A crate can be locked
    in several versions at once."""
    crates = {}
    for package in tomllib.loads(path.read_text()).get("package", []):
        if "source" in package:
            crates.setdefault(package["name"], set()).add(package["version"])
    return crates


def version_key(version: str) -> tuple:
    """Order versions numerically (0.10.0 after 0.9.0); pre-release text last."""
    core, _, pre = version.partition("-")
    return tuple(int(p) if p.isdigit() else 0 for p in core.split(".")), pre == "", pre


def versions(vs: set) -> str:
    return ", ".join(sorted(vs, key=version_key))


def dependency_changes(old: dict, new: dict) -> list:
    """Markdown lines: crates added, removed and updated between two locks."""
    added = [f"- `{n}` {versions(new[n])}" for n in sorted(new.keys() - old.keys())]
    removed = [f"- `{n}` {versions(old[n])}" for n in sorted(old.keys() - new.keys())]
    updated = [f"- `{n}` {versions(old[n])} → {versions(new[n])}"
               for n in sorted(old.keys() & new.keys()) if old[n] != new[n]]
    lines = []
    for title, items in (("Added", added), ("Removed", removed), ("Updated", updated)):
        lines += ["", f"{title}:", ""] + (items or ["- none"])
    return lines


def count(crates: dict) -> int:
    return sum(len(vs) for vs in crates.values())


def verification(matrix: dict) -> list:
    reqs = matrix["requirements"]
    by_test = [r for r in reqs if r["tests"]]
    statuses = {}
    for r in by_test:
        statuses[r["status"]] = statuses.get(r["status"], 0) + 1
    failing = [r["uid"] for r in reqs if r["status"] == "failing"]
    gates = [r["uid"] for r in reqs if r["ci_gate"] and not r["tests"]]
    none = matrix["tests_without_requirement"]
    lines = [
        f"- {matrix['tests_total']} tests, each naming the SRS requirement it verifies"
        + (f" ({none} name none, with a stated reason)." if none else "."),
        f"- {len(by_test)} SRS requirements are verified by tests: "
        + ", ".join(f"{n} {s}" for s, n in sorted(statuses.items())) + ".",
    ]
    if gates:
        lines.append(f"- Verified by a CI gate of the release run: {', '.join(gates)}.")
    lines.append(f"- Failing requirements: {', '.join(failing) if failing else 'none'}.")
    return lines


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--tag", required=True)
    ap.add_argument("--commit", required=True)
    ap.add_argument("--epoch", type=int, required=True, help="tag commit time (SOURCE_DATE_EPOCH)")
    ap.add_argument("--previous", default="", help="previous release tag; empty for the first release")
    ap.add_argument("--changes", type=Path, required=True)
    ap.add_argument("--matrix", type=Path, required=True)
    ap.add_argument("--coverage", type=Path, required=True)
    ap.add_argument("--sums", type=Path, required=True)
    ap.add_argument("--images", type=Path, required=True)
    ap.add_argument("--lock", type=Path, default=Path("Cargo.lock"))
    ap.add_argument("--previous-lock", type=Path, help="Cargo.lock at the previous release tag")
    ap.add_argument("--toolchain", type=Path, default=Path("rust-toolchain.toml"))
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args()

    version = args.tag.removeprefix("v")
    date = datetime.fromtimestamp(args.epoch, tz=timezone.utc).strftime("%Y-%m-%d")
    m = TOOLCHAIN.search(args.toolchain.read_text())
    if not m:
        print(f"error: no toolchain channel in {args.toolchain}", file=sys.stderr)
        return 1
    toolchain = m.group(1)
    changes, deps = read_changes(args.changes)
    matrix = json.loads(args.matrix.read_text())
    lines_cov = json.loads(args.coverage.read_text())["data"][0]["totals"]["lines"]
    sums = [line.split(None, 1) for line in args.sums.read_text().splitlines() if line.strip()]
    images_text = args.images.read_text()
    images = [line.split() for line in images_text.splitlines()
              if line.strip() and not line.startswith("#")]
    engine = ENGINE.search(images_text)
    lock = read_lock(args.lock)
    previous_lock = read_lock(args.previous_lock) if args.previous_lock else None

    out = [
        f"# SQT {args.tag}",
        "",
        f"Software Qualification Toolkit (SQT), release `{args.tag}` of {date}.",
        "",
        f"- Tag: `{args.tag}` (annotated, signed)",
        f"- Commit: `{args.commit}`",
        f"- Toolchain: Rust `{toolchain}` (`rust-toolchain.toml`), target `x86_64-unknown-linux-musl`",
        "- Licence: ESA Software Community Licence Permissive v2.4 (`LICENSE`, `NOTICE`)",
        "",
        "Release content, the tools used, installation and known limitations are recorded "
        "in the Software Release Document (SQT-RP-0002-ATS); the installation procedure is "
        "in the Software User Manual (SQT-MAN-0001-ATS).",
        "",
        "## Changes",
        "",
        f"Pull requests merged since `{args.previous}`:" if args.previous
        else "First release. Pull requests merged up to this tag:",
        "",
    ]
    out += [f"- {title} (#{n})" for n, title in changes] or ["- none"]
    if deps:
        out += ["", "Dependency updates:", ""]
        out += [f"- {title} (#{n})" for n, title in deps]

    out += ["", "## Dependency changes", ""]
    if previous_lock is not None:
        out.append(f"Third-party crates in `Cargo.lock`: {count(previous_lock)} at "
                   f"`{args.previous}`, {count(lock)} at `{args.tag}`. Why a direct "
                   "dependency was added or removed is stated in the pull request "
                   "that changed it (see Changes).")
        out += dependency_changes(previous_lock, lock)
    else:
        out.append(f"First release: {count(lock)} third-party crates in `Cargo.lock`. "
                   "The SBOMs list the components of each binary.")

    out += ["", "## Verification", "", "Every gate ran again on the tag before any asset was built:", ""]
    out += verification(matrix)
    out += [
        f"- Orchestrator (sqt-reporter) line coverage: {lines_cov['percent']:.1f} % "
        f"({lines_cov['covered']} / {lines_cov['count']} lines); release gate ≥ {COVERAGE_GATE} %.",
        "- End-to-end run against the reference Runner, formatting, lints, licence, "
        "advisory and SBOM gates: passed.",
        f"- Full matrix: `fulfilment-matrix-{version}.md` / `.json`.",
        "",
        "## Assets",
        "",
        "| File | SHA-256 |",
        "|---|---|",
    ]
    out += [f"| `{name.lstrip('*')}` | `{digest}` |" for digest, name in sums]
    if images:
        out += ["", "Container images, installed with `docker load -i <archive>`. "
                "`docker image inspect --format '{{.Id}}' <image>` must show one of the "
                "values below: the image ID on a Docker daemon with the same image store "
                "as the build, or the configuration digest on a daemon with the classic "
                "image store (`IMAGES.txt`):", ""]
        for fields in images:
            ref, image_id = fields[0], fields[1]
            line = f"- `{ref}`: image ID `{image_id}`"
            if len(fields) > 2 and fields[2] != image_id:
                line += f", configuration digest `{fields[2]}`"
            out.append(line)
        if engine:
            out += ["", f"Built with Docker Engine {engine.group(1)}, "
                    f"{engine.group(2)} image store."]
        out += ["", "When this release is published, the same images are pushed to "
                f"`ghcr.io/ateleris/<image>:{version}` "
                "(`publish-images.yml` workflow), and `GHCR.txt`, attached to "
                "the release, lists their registry digests. The release assets remain "
                "the formal delivery."]
    out += [
        "",
        "Verify the downloads with `sha256sum -c SHA256SUMS`. These release notes are "
        "generated from the assets and are not themselves listed in `SHA256SUMS`.",
        "",
    ]
    args.out.write_text("\n".join(out))
    return 0


if __name__ == "__main__":
    sys.exit(main())
