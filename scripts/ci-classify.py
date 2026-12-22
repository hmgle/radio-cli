#!/usr/bin/env python3
"""Classify GitHub Actions CI scope from repository git diffs.

Fail-safe by design: any manual dispatch, unknown event, missing commit,
truncated shallow history, or diff error falls back to full build + packaging.
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
from pathlib import Path

ZERO_SHA = "0" * 40

PACKAGING_PREFIXES = (
    ".github/workflows/",
    ".cargo/",
    "scripts/",
    "npm/",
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
    if not rev or rev == ZERO_SHA:
        return False
    res = _git(repo, "cat-file", "-e", f"{rev}^{{commit}}")
    return res.returncode == 0


def _is_shallow(repo: Path) -> bool:
    res = _git(repo, "rev-parse", "--is-shallow-repository")
    return res.returncode == 0 and res.stdout.strip() == b"true"


def _diff_paths(repo: Path, from_rev: str, to_rev: str) -> list[str] | None:
    # --no-renames ensures cross-directory renames emit both old (deleted) and
    # new (added) paths so a move like src/a.rs -> docs/a.md is never treated
    # as docs-only.
    res = _git(
        repo,
        "diff",
        "--no-renames",
        "--name-only",
        "-z",
        from_rev,
        to_rev,
    )
    if res.returncode != 0:
        return None
    raw = res.stdout
    if not raw:
        return []
    return [part.decode("utf-8", errors="surrogateescape") for part in raw.split(b"\0") if part]


def classify_paths(event: str, paths: list[str]) -> dict[str, object]:
    if not paths:
        return {
            "docs_only": False,
            "run_full": True,
            "package_release": True,
            "reason": f"{event}: empty diff; falling back to full build",
        }

    if all(is_docs_path(p) for p in paths):
        return {
            "docs_only": True,
            "run_full": False,
            "package_release": False,
            "reason": f"{event}: docs-only change ({len(paths)} path(s))",
        }

    if event == "pull_request":
        sensitive = [p for p in paths if is_packaging_sensitive(p)]
        if sensitive:
            return {
                "docs_only": False,
                "run_full": True,
                "package_release": True,
                "reason": f"pull_request: packaging-sensitive path(s) changed ({sensitive[0]})",
            }
        return {
            "docs_only": False,
            "run_full": True,
            "package_release": False,
            "reason": f"pull_request: code/non-packaging change ({len(paths)} path(s))",
        }

    return {
        "docs_only": False,
        "run_full": True,
        "package_release": True,
        "reason": f"{event}: non-docs change ({len(paths)} path(s))",
    }


def classify_repo(
    repo: Path,
    event: str,
    before: str = "",
    base_sha: str = "",
    head_sha: str = "",
) -> dict[str, object]:
    if event == "workflow_dispatch":
        return {
            "docs_only": False,
            "run_full": True,
            "package_release": True,
            "reason": "workflow_dispatch: always run full build and packaging",
        }

    if event not in ("push", "pull_request"):
        return {
            "docs_only": False,
            "run_full": True,
            "package_release": True,
            "reason": f"{event or 'unknown'}: unsupported event; falling back to full build",
        }

    if not _commit_exists(repo, head_sha):
        return {
            "docs_only": False,
            "run_full": True,
            "package_release": True,
            "reason": f"{event}: head commit unavailable locally; falling back to full build",
        }

    if event == "push":
        if not before or before == ZERO_SHA:
            return {
                "docs_only": False,
                "run_full": True,
                "package_release": True,
                "reason": "push: missing or zero before SHA; falling back to full build",
            }
        if not _commit_exists(repo, before):
            return {
                "docs_only": False,
                "run_full": True,
                "package_release": True,
                "reason": "push: before commit missing (shallow or rewritten history); falling back to full build",
            }
        from_rev = before
    else:
        if not _commit_exists(repo, base_sha):
            return {
                "docs_only": False,
                "run_full": True,
                "package_release": True,
                "reason": "pull_request: base commit missing locally; falling back to full build",
            }
        if _is_shallow(repo):
            return {
                "docs_only": False,
                "run_full": True,
                "package_release": True,
                "reason": "pull_request: shallow repository cannot guarantee merge-base; falling back to full build",
            }
        mb = _git(repo, "merge-base", base_sha, head_sha)
        if mb.returncode != 0 or not mb.stdout.strip():
            return {
                "docs_only": False,
                "run_full": True,
                "package_release": True,
                "reason": "pull_request: merge-base unavailable; falling back to full build",
            }
        from_rev = mb.stdout.decode("utf-8").strip()

    paths = _diff_paths(repo, from_rev, head_sha)
    if paths is None:
        return {
            "docs_only": False,
            "run_full": True,
            "package_release": True,
            "reason": f"{event}: git diff failed; falling back to full build",
        }

    return classify_paths(event, paths)


def _format_bool(value: object) -> str:
    return "true" if value else "false"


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

    lines = [
        f"docs_only={_format_bool(result['docs_only'])}",
        f"run_full={_format_bool(result['run_full'])}",
        f"package_release={_format_bool(result['package_release'])}",
    ]
    if args.github_output:
        with open(args.github_output, "a", encoding="utf-8") as fh:
            fh.write("\n".join(lines) + "\n")

    for line in lines:
        print(line)
    print(f"reason={result['reason']}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
