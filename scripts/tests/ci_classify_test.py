#!/usr/bin/env python3
"""Offline tests for scripts/ci-classify.py using temporary local git repos."""

from __future__ import annotations

import importlib.util
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT_PATH = REPO_ROOT / "scripts" / "ci-classify.py"

SPEC = importlib.util.spec_from_file_location("ci_classify", SCRIPT_PATH)
assert SPEC is not None and SPEC.loader is not None
ci_classify = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ci_classify)


def git(cwd: Path, *args: str) -> str:
    res = subprocess.run(
        ["git", "-C", str(cwd), *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=True,
    )
    return res.stdout.strip()


def init_repo(path: Path) -> str:
    git(path, "init", "-b", "main")
    git(path, "config", "user.name", "Test User")
    git(path, "config", "user.email", "test@example.com")
    (path / "src").mkdir()
    (path / "docs").mkdir()
    (path / "scripts").mkdir()
    (path / "src" / "main.rs").write_text("fn main() {}\n", encoding="utf-8")
    (path / "docs" / "guide.md").write_text("# Guide\n", encoding="utf-8")
    (path / "docs" / "old.md").write_text("# Old\n", encoding="utf-8")
    (path / "Cargo.toml").write_text('[package]\nname = "demo"\n', encoding="utf-8")
    (path / "README.md").write_text("# Demo\n", encoding="utf-8")
    git(path, "add", ".")
    git(path, "commit", "-m", "Initial commit")
    return git(path, "rev-parse", "HEAD")


class CiClassifyTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        self.initial = init_repo(self.repo)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_push_docs_only_modify_add_delete_and_rename_within_docs(self) -> None:
        (self.repo / "docs" / "guide.md").write_text("# Guide v2\n", encoding="utf-8")
        (self.repo / "docs" / "extra note.md").write_text("# Space\n", encoding="utf-8")
        git(self.repo, "mv", "docs/old.md", "docs/renamed.md")
        git(self.repo, "add", ".")
        git(self.repo, "commit", "-m", "Update docs")
        head = git(self.repo, "rev-parse", "HEAD")

        res = ci_classify.classify_repo(
            self.repo, "push", before=self.initial, head_sha=head
        )
        self.assertTrue(res["docs_only"])
        self.assertFalse(res["run_full"])
        self.assertFalse(res["package_release"])

        # Pure deletion inside docs/ also stays docs-only.
        git(self.repo, "rm", "docs/renamed.md")
        git(self.repo, "commit", "-m", "Delete doc")
        head2 = git(self.repo, "rev-parse", "HEAD")
        res2 = ci_classify.classify_repo(
            self.repo, "push", before=head, head_sha=head2
        )
        self.assertTrue(res2["docs_only"])

    def test_push_cross_directory_renames_and_non_docs_delete_trigger_full(self) -> None:
        # Moving src/main.rs -> docs/main.rs deletes a code file; must NOT be docs-only.
        git(self.repo, "mv", "src/main.rs", "docs/main.rs")
        git(self.repo, "commit", "-m", "Move code into docs")
        head1 = git(self.repo, "rev-parse", "HEAD")
        res1 = ci_classify.classify_repo(
            self.repo, "push", before=self.initial, head_sha=head1
        )
        self.assertFalse(res1["docs_only"])
        self.assertTrue(res1["run_full"])
        self.assertTrue(res1["package_release"])

        # Moving docs/guide.md -> GUIDE.md touches a non-docs file.
        git(self.repo, "mv", "docs/guide.md", "GUIDE.md")
        git(self.repo, "commit", "-m", "Move doc to root")
        head2 = git(self.repo, "rev-parse", "HEAD")
        res2 = ci_classify.classify_repo(
            self.repo, "push", before=head1, head_sha=head2
        )
        self.assertFalse(res2["docs_only"])
        self.assertTrue(res2["run_full"])
        self.assertTrue(res2["package_release"])

        # Deleting a non-docs file triggers full build.
        git(self.repo, "rm", "README.md")
        git(self.repo, "commit", "-m", "Delete README")
        head3 = git(self.repo, "rev-parse", "HEAD")
        res3 = ci_classify.classify_repo(
            self.repo, "push", before=head2, head_sha=head3
        )
        self.assertFalse(res3["docs_only"])
        self.assertTrue(res3["package_release"])

        # Prefix trap: docs-extra/ must NOT match docs/**.
        (self.repo / "docs-extra").mkdir()
        (self.repo / "docs-extra" / "note.md").write_text("# Not docs/\n", encoding="utf-8")
        git(self.repo, "add", "docs-extra/note.md")
        git(self.repo, "commit", "-m", "Add docs-extra")
        head4 = git(self.repo, "rev-parse", "HEAD")
        res4 = ci_classify.classify_repo(
            self.repo, "push", before=head3, head_sha=head4
        )
        self.assertFalse(res4["docs_only"])
        self.assertTrue(res4["package_release"])

    def test_push_multi_commit_code_then_docs_triggers_full(self) -> None:
        (self.repo / "src" / "main.rs").write_text("fn main() { println!(\"hi\"); }\n", encoding="utf-8")
        git(self.repo, "add", "src/main.rs")
        git(self.repo, "commit", "-m", "Code change")
        (self.repo / "docs" / "guide.md").write_text("# Updated\n", encoding="utf-8")
        git(self.repo, "add", "docs/guide.md")
        git(self.repo, "commit", "-m", "Doc change")
        head = git(self.repo, "rev-parse", "HEAD")

        res = ci_classify.classify_repo(
            self.repo, "push", before=self.initial, head_sha=head
        )
        self.assertFalse(res["docs_only"])
        self.assertTrue(res["run_full"])
        self.assertTrue(res["package_release"])

    def test_pr_uses_merge_base_ignoring_unrelated_main_commits(self) -> None:
        # Branch off initial commit for a docs-only PR.
        git(self.repo, "checkout", "-b", "pr-docs")
        (self.repo / "docs" / "guide.md").write_text("# PR docs\n", encoding="utf-8")
        git(self.repo, "add", "docs/guide.md")
        git(self.repo, "commit", "-m", "PR doc edit")
        pr_head = git(self.repo, "rev-parse", "HEAD")

        # Advance main with a packaging-sensitive change.
        git(self.repo, "checkout", "main")
        (self.repo / "Cargo.toml").write_text('[package]\nname = "demo"\nversion = "0.2.0"\n', encoding="utf-8")
        git(self.repo, "add", "Cargo.toml")
        git(self.repo, "commit", "-m", "Main Cargo.toml bump")
        main_head = git(self.repo, "rev-parse", "HEAD")

        res = ci_classify.classify_repo(
            self.repo, "pull_request", base_sha=main_head, head_sha=pr_head
        )
        self.assertTrue(res["docs_only"])
        self.assertFalse(res["run_full"])
        self.assertFalse(res["package_release"])

    def test_pr_code_skips_packaging_but_sensitive_paths_enable_packaging(self) -> None:
        # Ordinary code PR
        git(self.repo, "checkout", "-b", "pr-code")
        (self.repo / "src" / "main.rs").write_text("fn main() { let _ = 1; }\n", encoding="utf-8")
        (self.repo / "docs" / "guide.md").write_text("# Code + doc\n", encoding="utf-8")
        git(self.repo, "add", ".")
        git(self.repo, "commit", "-m", "Feature PR")
        code_head = git(self.repo, "rev-parse", "HEAD")

        res_code = ci_classify.classify_repo(
            self.repo, "pull_request", base_sha=self.initial, head_sha=code_head
        )
        self.assertFalse(res_code["docs_only"])
        self.assertTrue(res_code["run_full"])
        self.assertFalse(res_code["package_release"])

        # Packaging-sensitive PRs: Cargo.toml, scripts/, workflows, npm/
        for idx, rel in enumerate(
            [
                "Cargo.toml",
                "Cargo.lock",
                "scripts/package-release.sh",
                ".github/workflows/ci.yml",
                "npm/radio-cli/package.json",
            ]
        ):
            git(self.repo, "checkout", "-b", f"pr-pkg-{idx}", self.initial)
            target = self.repo / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(f"changed {idx}\n", encoding="utf-8")
            git(self.repo, "add", rel)
            git(self.repo, "commit", "-m", f"Touch {rel}")
            head = git(self.repo, "rev-parse", "HEAD")

            res_pkg = ci_classify.classify_repo(
                self.repo, "pull_request", base_sha=self.initial, head_sha=head
            )
            self.assertFalse(res_pkg["docs_only"], rel)
            self.assertTrue(res_pkg["run_full"], rel)
            self.assertTrue(res_pkg["package_release"], rel)

    def test_pr_cross_directory_rename_out_of_docs_is_classified_properly(self) -> None:
        git(self.repo, "checkout", "-b", "pr-rename")
        git(self.repo, "mv", "docs/guide.md", "scripts/guide.sh")
        git(self.repo, "commit", "-m", "Move doc into scripts")
        head = git(self.repo, "rev-parse", "HEAD")

        res = ci_classify.classify_repo(
            self.repo, "pull_request", base_sha=self.initial, head_sha=head
        )
        self.assertFalse(res["docs_only"])
        self.assertTrue(res["run_full"])
        self.assertTrue(res["package_release"])

    def test_shallow_clones_and_fallbacks_fail_safe_to_full(self) -> None:
        # Add two commits so depth=1 shallow clone lacks `initial`.
        (self.repo / "docs" / "guide.md").write_text("# v2\n", encoding="utf-8")
        git(self.repo, "add", "docs/guide.md")
        git(self.repo, "commit", "-m", "Doc 1")
        mid = git(self.repo, "rev-parse", "HEAD")
        (self.repo / "docs" / "guide.md").write_text("# v3\n", encoding="utf-8")
        git(self.repo, "add", "docs/guide.md")
        git(self.repo, "commit", "-m", "Doc 2")
        head = git(self.repo, "rev-parse", "HEAD")

        shallow1 = self.root / "shallow1"
        git(self.root, "clone", "--depth", "1", f"file://{self.repo}", str(shallow1))
        res_missing = ci_classify.classify_repo(
            shallow1, "push", before=self.initial, head_sha=head
        )
        self.assertFalse(res_missing["docs_only"])
        self.assertTrue(res_missing["package_release"])

        # Depth=2 shallow clone has `mid` and `head` locally -> push diff is exact.
        shallow2 = self.root / "shallow2"
        git(self.root, "clone", "--depth", "2", f"file://{self.repo}", str(shallow2))
        res_shallow_push_ok = ci_classify.classify_repo(
            shallow2, "push", before=mid, head_sha=head
        )
        self.assertTrue(res_shallow_push_ok["docs_only"])
        self.assertFalse(res_shallow_push_ok["package_release"])

        # Shallow PR cannot guarantee merge-base -> fails safe to full.
        res_shallow_pr = ci_classify.classify_repo(
            shallow2, "pull_request", base_sha=mid, head_sha=head
        )
        self.assertFalse(res_shallow_pr["docs_only"])
        self.assertTrue(res_shallow_pr["package_release"])

        # workflow_dispatch, zero before SHA, empty diff, unknown event all fail safe.
        for kwargs in [
            {"event": "workflow_dispatch", "head_sha": head},
            {"event": "push", "before": "0" * 40, "head_sha": head},
            {"event": "push", "before": head, "head_sha": head},
            {"event": "schedule", "head_sha": head},
        ]:
            res = ci_classify.classify_repo(self.repo, **kwargs)
            self.assertFalse(res["docs_only"], kwargs)
            self.assertTrue(res["run_full"], kwargs)
            self.assertTrue(res["package_release"], kwargs)

    def test_cli_writes_github_output(self) -> None:
        (self.repo / "docs" / "guide.md").write_text("# CLI test\n", encoding="utf-8")
        git(self.repo, "add", "docs/guide.md")
        git(self.repo, "commit", "-m", "Doc CLI")
        head = git(self.repo, "rev-parse", "HEAD")
        out_file = self.root / "gh_output.txt"

        rc = ci_classify.main(
            [
                "--repo",
                str(self.repo),
                "--event",
                "push",
                "--before",
                self.initial,
                "--head-sha",
                head,
                "--github-output",
                str(out_file),
            ]
        )
        self.assertEqual(rc, 0)
        self.assertEqual(
            out_file.read_text(encoding="utf-8").splitlines(),
            ["docs_only=true", "run_full=false", "package_release=false"],
        )


if __name__ == "__main__":
    unittest.main()
