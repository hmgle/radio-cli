#!/usr/bin/env python3
"""Classify GitHub Actions CI scope from repository git diffs.

Outputs a single `scope` value:
  - `docs`: pure `docs/**` change on push or pull_request
  - `check`: ordinary pull_request (all tests/checks, no release tarballs)
  - `package`: full build + 3-platform release archives (main non-docs,
    packaging-sensitive PR, workflow_dispatch, or any fail-safe fallback)
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
from pathlib import Path
from typing import NamedTuple

ZERO_SHA = "0" * 40
SCOPE_DOCS = "docs"
SCOPE_CHECK = "check"
SCOPE_PACKAGE = "package"

PACKAGING_PREFIXES = (
    ".github/workflows/",
    ".cargo/",
    "scripts/",
    "npm/",
    "skills/",
)

PACKAGING_EXACT = frozenset(
    {
        "Cargo.toml",
        "Cargo.lock",
        "build.rs",
        "rust-toolchain",
        "rust-toolchain.toml",
    }
)


class Classification(NamedTuple):
    scope: str
    reason: str


def is_docs_path(path: str) -> bool:
    return path.startswith("docs/")


def is_packaging_sensitive(path: str) -> bool:
    return path in PACKAGING_EXACT or any(
        path.startswith(prefix) for prefix in PACKAGING_PREFIXES
    )


def _git(repo: Path, *args: str) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(
        ["git", "-C", str(repo), *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )


def _commit_exists(repo: Path, rev: str) -> bool:
    return bool(rev) and rev != ZERO_SHA and _git(repo, "cat-file", "-e", f"{rev}^{{commit}}").returncode == 0


def _is_shallow(repo: Path) -> bool:
    res = _git(repo, "rev-parse", "--is-shallow-repository")
    return res.returncode == 0 and res.stdout.strip() == b"true"


def _resolve_base_rev(
    repo: Path, event: str, before: str, base_sha: str, head_sha: str
) -> tuple[str | None, str]:
    if event == "workflow_dispatch":
        return None, "workflow_dispatch: full build and packaging"
    if event not in ("push", "pull_request"):
        return None, "unsupported event: fallback to full packaging"
    if not _commit_exists(repo, head_sha):
        return None, f"{event}: head commit unavailable; fallback to full packaging"

    if event == "push":
        if not _commit_exists(repo, before):
            return None, "push: before commit missing or zero; fallback to full packaging"
        return before, ""

    if not _commit_exists(repo, base_sha):
        return None, "pull_request: base commit unavailable; fallback to full packaging"
    if _is_shallow(repo):
        return None, "pull_request: shallow repository; fallback to full packaging"
    mb = _git(repo, "merge-base", base_sha, head_sha)
    from_rev = mb.stdout.decode("utf-8", errors="replace").strip()
    if mb.returncode != 0 or not from_rev:
        return None, "pull_request: merge-base unavailable; fallback to full packaging"
    return from_rev, ""


def _diff_paths(repo: Path, from_rev: str, to_rev: str) -> list[str] | None:
    # --no-renames emits both old and new paths for cross-directory moves.
    res = _git(repo, "diff", "--no-renames", "--name-only", "-z", from_rev, to_rev)
    if res.returncode != 0:
        return None
    if not res.stdout:
        return []
    return [part.decode("utf-8", errors="surrogateescape") for part in res.stdout.split(b"\0") if part]


def classify_paths(event: str, paths: list[str]) -> Classification:
    count = len(paths)
    if count == 0:
        return Classification(SCOPE_PACKAGE, f"{event}: empty diff; fallback to full packaging")
    if all(is_docs_path(p) for p in paths):
        return Classification(SCOPE_DOCS, f"{event}: docs-only change ({count} path(s))")
    if event == "pull_request":
        sensitive_count = sum(1 for p in paths if is_packaging_sensitive(p))
        if sensitive_count:
            return Classification(
                SCOPE_PACKAGE,
                f"pull_request: packaging-sensitive change ({sensitive_count}/{count} path(s))",
            )
        return Classification(SCOPE_CHECK, f"pull_request: non-packaging change ({count} path(s))")
    return Classification(SCOPE_PACKAGE, f"{event}: non-docs change ({count} path(s))")


def classify_repo(
    repo: Path,
    event: str,
    before: str = "",
    base_sha: str = "",
    head_sha: str = "",
) -> Classification:
    try:
        from_rev, fallback_reason = _resolve_base_rev(repo, event, before, base_sha, head_sha)
        if from_rev is None:
            return Classification(SCOPE_PACKAGE, fallback_reason)
        paths = _diff_paths(repo, from_rev, head_sha)
        if paths is None:
            return Classification(SCOPE_PACKAGE, f"{event}: git diff failed; fallback to full packaging")
        return classify_paths(event, paths)
    except Exception:
        return Classification(SCOPE_PACKAGE, "unexpected error: fallback to full packaging")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Classify CI workflow scope from git diff.")
    parser.add_argument("--repo", default=".", help="Path to git repository")
    parser.add_argument("--event", default=os.environ.get("GITHUB_EVENT_NAME", ""))
    parser.add_argument("--before", default=os.environ.get("CI_BEFORE_SHA", ""))
    parser.add_argument("--base-sha", default=os.environ.get("CI_BASE_SHA", ""))
    parser.add_argument("--head-sha", default=os.environ.get("CI_HEAD_SHA", ""))
    parser.add_argument(
        "--github-output",
        default=os.environ.get("GITHUB_OUTPUT", ""),
        help="Optional GITHUB_OUTPUT file path",
    )
    args = parser.parse_args(argv)

    result = classify_repo(
        repo=Path(args.repo),
        event=args.event,
        before=args.before,
        base_sha=args.base_sha,
        head_sha=args.head_sha,
    )

    line = f"scope={result.scope}"
    if args.github_output:
        with open(args.github_output, "a", encoding="utf-8") as fh:
            fh.write(line + "\n")

    print(line)
    print(f"reason={result.reason}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
