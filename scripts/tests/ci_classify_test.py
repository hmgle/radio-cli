#!/usr/bin/env python3
"""Offline tests for scripts/ci-classify.py using temporary local git repos."""

from __future__ import annotations

import contextlib
import importlib.util
import io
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


class CiClassifyTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        git(self.repo, "init", "-b", "main")
        git(self.repo, "config", "user.name", "Test User")
        git(self.repo, "config", "user.email", "test@example.com")
        self.initial = self.commit_files(
            {
                "src/main.rs": "fn main() {}\n",
                "docs/guide.md": "# Guide\n",
                "docs/old.md": "# Old\n",
                "Cargo.toml": '[package]\nname = "demo"\n',
                "README.md": "# Demo\n",
            },
            "Initial commit",
        )

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def commit_files(self, files: dict[str, str], msg: str) -> str:
        for rel, content in files.items():
            target = self.repo / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(content, encoding="utf-8")
            git(self.repo, "add", rel)
        git(self.repo, "commit", "-m", msg)
        return git(self.repo, "rev-parse", "HEAD")

    def mv_commit(self, src: str, dst: str, msg: str) -> str:
        (self.repo / dst).parent.mkdir(parents=True, exist_ok=True)
        git(self.repo, "mv", src, dst)
        git(self.repo, "commit", "-m", msg)
        return git(self.repo, "rev-parse", "HEAD")

    def rm_commit(self, rel: str, msg: str) -> str:
        git(self.repo, "rm", rel)
        git(self.repo, "commit", "-m", msg)
        return git(self.repo, "rev-parse", "HEAD")

    def assert_scope(
        self, expected: str, *, repo: Path | None = None, **kwargs: str
    ) -> object:
        res = ci_classify.classify_repo(repo or self.repo, **kwargs)
        self.assertEqual(res.scope, expected, f"got {res!r} for {kwargs!r}")
        return res

    def test_push_docs_only_modify_add_delete_and_rename_within_docs(self) -> None:
        (self.repo / "docs" / "guide.md").write_text("# Guide v2\n", encoding="utf-8")
        (self.repo / "docs" / "extra note.md").write_text("# Space\n", encoding="utf-8")
        git(self.repo, "mv", "docs/old.md", "docs/renamed.md")
        git(self.repo, "add", ".")
        git(self.repo, "commit", "-m", "Update docs")
        head = git(self.repo, "rev-parse", "HEAD")

        self.assert_scope("docs", event="push", before=self.initial, head_sha=head)
        head2 = self.rm_commit("docs/renamed.md", "Delete doc")
        self.assert_scope("docs", event="push", before=head, head_sha=head2)

    def test_push_cross_directory_renames_deletes_and_prefix_trap_trigger_package(self) -> None:
        head1 = self.mv_commit("src/main.rs", "docs/main.rs", "Move code into docs")
        self.assert_scope("package", event="push", before=self.initial, head_sha=head1)

        head2 = self.mv_commit("docs/guide.md", "GUIDE.md", "Move doc to root")
        self.assert_scope("package", event="push", before=head1, head_sha=head2)

        head3 = self.rm_commit("README.md", "Delete README")
        self.assert_scope("package", event="push", before=head2, head_sha=head3)

        head4 = self.commit_files({"docs-extra/note.md": "# Not docs/\n"}, "Add docs-extra")
        self.assert_scope("package", event="push", before=head3, head_sha=head4)

    def test_push_multi_commit_code_then_docs_triggers_package(self) -> None:
        self.commit_files({"src/main.rs": 'fn main() { println!("hi"); }\n'}, "Code change")
        head = self.commit_files({"docs/guide.md": "# Updated\n"}, "Doc change")
        self.assert_scope("package", event="push", before=self.initial, head_sha=head)

    def test_pr_uses_merge_base_ignoring_unrelated_main_commits(self) -> None:
        git(self.repo, "checkout", "-b", "pr-docs")
        pr_head = self.commit_files({"docs/guide.md": "# PR docs\n"}, "PR doc edit")

        git(self.repo, "checkout", "main")
        main_head = self.commit_files(
            {"Cargo.toml": '[package]\nname = "demo"\nversion = "0.2.0"\n'},
            "Main Cargo.toml bump",
        )
        self.assert_scope("docs", event="pull_request", base_sha=main_head, head_sha=pr_head)

    def test_pr_code_uses_check_while_packaging_sensitive_paths_use_package(self) -> None:
        git(self.repo, "checkout", "-b", "pr-code")
        code_head = self.commit_files(
            {"src/main.rs": "fn main() { let _ = 1; }\n", "docs/guide.md": "# Code + doc\n"},
            "Feature PR",
        )
        self.assert_scope("check", event="pull_request", base_sha=self.initial, head_sha=code_head)

        sensitive_paths = [
            "Cargo.toml",
            "Cargo.lock",
            "build.rs",
            "rust-toolchain.toml",
            ".cargo/config.toml",
            "scripts/package-release.sh",
            ".github/workflows/ci.yml",
            "npm/radio-cli/package.json",
            "skills/radio-cli-library/SKILL.md",
        ]
        for idx, rel in enumerate(sensitive_paths):
            git(self.repo, "checkout", "-b", f"pr-pkg-{idx}", self.initial)
            head = self.commit_files({rel: f"changed {idx}\n"}, f"Touch {rel}")
            res = self.assert_scope(
                "package", event="pull_request", base_sha=self.initial, head_sha=head
            )
            # Reason must not echo raw repository paths.
            self.assertNotIn(rel, res.reason)

    def test_pr_cross_directory_rename_out_of_docs_into_scripts_triggers_package(self) -> None:
        git(self.repo, "checkout", "-b", "pr-rename")
        head = self.mv_commit("docs/guide.md", "scripts/secret-name-token.sh", "Move doc to scripts")
        res = self.assert_scope("package", event="pull_request", base_sha=self.initial, head_sha=head)
        self.assertNotIn("secret-name-token", res.reason)

    def test_shallow_clones_and_fallbacks_fail_safe_to_package(self) -> None:
        mid = self.commit_files({"docs/guide.md": "# v2\n"}, "Doc 1")
        head = self.commit_files({"docs/guide.md": "# v3\n"}, "Doc 2")

        shallow1 = self.root / "shallow1"
        git(self.root, "clone", "--depth", "1", f"file://{self.repo}", str(shallow1))
        self.assert_scope("package", repo=shallow1, event="push", before=self.initial, head_sha=head)

        shallow2 = self.root / "shallow2"
        git(self.root, "clone", "--depth", "2", f"file://{self.repo}", str(shallow2))
        self.assert_scope("docs", repo=shallow2, event="push", before=mid, head_sha=head)
        self.assert_scope("package", repo=shallow2, event="pull_request", base_sha=mid, head_sha=head)

        for kwargs in [
            {"event": "workflow_dispatch", "head_sha": head},
            {"event": "push", "before": "0" * 40, "head_sha": head},
            {"event": "push", "before": head, "head_sha": head},
            {"event": "push", "before": self.initial, "head_sha": "deadbeef"},
            {"event": "schedule", "head_sha": head},
        ]:
            self.assert_scope("package", **kwargs)

    def test_cli_writes_scope_to_github_output_without_leaking_filenames(self) -> None:
        head = self.commit_files(
            {"scripts/sensitive-file-name.sh": "#!/bin/sh\n"}, "Sensitive script"
        )
        out_file = self.root / "gh_output.txt"
        stdout = io.StringIO()
        stderr = io.StringIO()

        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            rc = ci_classify.main(
                [
                    "--repo",
                    str(self.repo),
                    "--event",
                    "pull_request",
                    "--base-sha",
                    self.initial,
                    "--head-sha",
                    head,
                    "--github-output",
                    str(out_file),
                ]
            )
        self.assertEqual(rc, 0)
        self.assertEqual(out_file.read_text(encoding="utf-8").splitlines(), ["scope=package"])
        self.assertEqual(stdout.getvalue().splitlines(), ["scope=package"])
        self.assertNotIn("sensitive-file-name", stderr.getvalue())


if __name__ == "__main__":
    unittest.main()
