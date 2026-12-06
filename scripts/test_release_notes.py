#!/usr/bin/env python3
"""Tests for per-PR change fragments and release-notes assembly."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
from pathlib import Path
import subprocess
import sys
import tempfile
from typing import Any
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parent.parent
SPEC = importlib.util.spec_from_file_location("rvoip_release_notes", ROOT / "scripts/release/notes.py")
assert SPEC and SPEC.loader
notes = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = notes
SPEC.loader.exec_module(notes)
RELEASE_SPEC = importlib.util.spec_from_file_location("rvoip_release_for_notes", ROOT / "scripts/release.py")
assert RELEASE_SPEC and RELEASE_SPEC.loader
release = importlib.util.module_from_spec(RELEASE_SPEC)
sys.modules[RELEASE_SPEC.name] = release
RELEASE_SPEC.loader.exec_module(release)


CHANGELOG = """# Changelog

## Unreleased

### Highlights

Hand-written highlight prose stays.

### Fixed

- An entry written by hand. (#400)

## 0.4.0 — 2026-11-01

- Old entry.
"""

NOTES = """# rvoip 9.9.9 Release Notes

<!-- hand-written:summary:start -->
Prose.
<!-- hand-written:summary:end -->

## Highlights

<!-- hand-written:highlights:start -->
- Highlight.
<!-- hand-written:highlights:end -->

<!-- generated:changes:start -->
<!-- generated:changes:end -->

## Compatibility

<!-- hand-written:compatibility:start -->
Text.
<!-- hand-written:compatibility:end -->

Applications upgrading from 0.4.x must also follow the 0.5.0 migrations.

<!-- generated:qualification:start -->
## Qualification record

Placeholder written before qualification.
<!-- generated:qualification:end -->
"""

# The notes as the previous release (9.9.8) published them: its prose, its
# changes and its qualification record, as on main when 9.9.9 is prepared.
PREVIOUS_NOTES = """# rvoip 9.9.8 Release Notes

<!-- hand-written:summary:start -->
9.9.8 is a hardening release. The workspace publishes all 48 public crates
together; the Rust requirement remains 1.95.
<!-- hand-written:summary:end -->

## Highlights

<!-- hand-written:highlights:start -->
- **SDP.** Old highlight from 9.9.8.
<!-- hand-written:highlights:end -->

Each change is listed under "Changes in this release" below.

## Performance evaluation

**NOT RUN for 9.9.8.** General-user 10,000 CPS full-media capability remains
outside this release's claims.

## Interoperability

The extended Jambonz OSS matrix was not repeated by this patch profile.

## Compatibility

<!-- hand-written:compatibility:start -->
An over-long `r=` interval is dropped in 9.9.8.
<!-- hand-written:compatibility:end -->

Applications upgrading from 0.4.x must also follow the 0.5.0 migrations.

<!-- generated:changes:start -->
## Changes in this release

### Fixed

- Old fix shipped in 9.9.8. (#100)
<!-- generated:changes:end -->

<!-- generated:qualification:start -->
## Qualification record

Candidate `""" + "a" * 40 + """` passed `74` gates in the protected `release-patch-smoke` [workflow run](https://example.invalid/runs/1).

The `9.9.8` version-bump commit must pass the same profile.
<!-- generated:qualification:end -->
"""


def fragment(section: str, body: str, breaking: bool = False) -> str:
    return f"---\nsection: {section}\nbreaking: {str(breaking).lower()}\n---\n{body}\n"


class ReleaseNotesTests(unittest.TestCase):
    def tree(self, directory: str, fragments: dict[str, str]) -> Path:
        root = Path(directory)
        (root / "changes").mkdir()
        (root / "changes/README.md").write_text("how to write fragments\n")
        for name, text in fragments.items():
            (root / "changes" / name).write_text(text)
        (root / "docs/release").mkdir(parents=True)
        (root / "docs/release/RELEASE_NOTES_NEXT.md").write_text(NOTES)
        (root / "CHANGELOG.md").write_text(CHANGELOG)
        return root

    def test_fragments_are_validated(self) -> None:
        cases = {
            "not-a-pr.md": fragment("Fixed", "x"),
            "12.md": "no front matter\n",
            "13.md": fragment("Misc", "x"),
            "14.md": "---\nsection: Fixed\nbreaking: maybe\n---\nx\n",
            "15.md": fragment("Fixed", ""),
            "16.md": fragment("Fixed", "### a heading"),
            "17.md": fragment("Changed", "Renames a field.", breaking=True),
            "18.md": "---\nsection: Fixed\nowner: me\n---\nx\n",
        }
        for name, text in cases.items():
            with self.subTest(name=name), tempfile.TemporaryDirectory() as directory:
                root = self.tree(directory, {name: text})
                with self.assertRaises(notes.NotesError):
                    notes.load_fragments(root)
        with tempfile.TemporaryDirectory() as directory:
            root = self.tree(
                directory,
                {
                    "21-tls.md": fragment("Fixed", "TLS flows apply back-pressure."),
                    "22.md": fragment("Breaking changes", "Removes `Foo`. Migration: use `Bar`."),
                },
            )
            loaded = notes.load_fragments(root)
            self.assertEqual([item["pr"] for item in loaded], [22, 21])
            self.assertTrue(loaded[0]["breaking"])
            self.assertEqual(notes.check(root), 0)

    def test_assembly_appends_to_changelog_and_notes_then_removes_fragments(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = self.tree(
                directory,
                {
                    "21.md": fragment("Fixed", "TLS flows apply back-pressure\ninstead of dropping responses."),
                    "22.md": fragment("Added", "`MediaExecutorConfig::v2()`."),
                    "23.md": fragment("Changed", "Default changed. Migration: set `x = false`.", breaking=True),
                },
            )
            self.assertEqual(notes.assemble(root, "9.9.9", None, None), 0)
            changelog = (root / "CHANGELOG.md").read_text()
            unreleased = changelog.split("## 0.4.0", 1)[0]
            self.assertIn("Hand-written highlight prose stays.", unreleased)
            self.assertIn(
                "- An entry written by hand. (#400)\n\n- TLS flows apply back-pressure\n"
                "  instead of dropping responses. (#21)",
                unreleased,
            )
            self.assertIn("### Added\n\n- `MediaExecutorConfig::v2()`. (#22)", unreleased)
            self.assertIn("### Changed\n\n- Default changed. Migration: set `x = false`. (#23)", unreleased)
            self.assertNotIn("(#21)", changelog.split("## 0.4.0", 1)[1])
            rendered = (root / "docs/release/RELEASE_NOTES_NEXT.md").read_text()
            self.assertIn("## Changes in this release", rendered)
            self.assertIn("### Breaking changes summary\n\n- Default changed.", rendered)
            self.assertIn("### Fixed\n\n- TLS flows", rendered)
            # Without evidence the qualification record becomes a placeholder
            # that notes-final rejects, never whatever was there before.
            self.assertNotIn("Placeholder written before qualification.", rendered)
            record = rendered.split(notes.QUALIFICATION_START, 1)[1]
            self.assertIn("## Qualification record", record)
            self.assertIn("**Pending.**", record)
            self.assertIn(notes.TODO, record)
            self.assertEqual(sorted(path.name for path in (root / "changes").iterdir()), ["README.md"])

    def test_qualification_record_comes_from_the_candidate_evidence(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = self.tree(directory, {})
            evidence = root / "evidence"
            (evidence / "release-qualification").mkdir(parents=True)
            (evidence / "release-evidence/interop.jambonz-latest").mkdir(parents=True)
            (evidence / "release-qualification/aggregate.json").write_text(
                json.dumps(
                    {
                        "status": "PASS",
                        "failures": [],
                        "profile": "remote-release",
                        "candidate_sha": "c" * 40,
                        "gate_count": 230,
                        "fresh_count": 225,
                        "reused_count": 5,
                    }
                )
            )
            (evidence / "release-evidence/interop.jambonz-latest/latest.json").write_text(
                json.dumps({"selected_release_line": "0.9.14"})
            )
            notes.assemble(root, "9.9.9", evidence, "https://example.invalid/run/1")
            rendered = (root / "docs/release/RELEASE_NOTES_NEXT.md").read_text()
            self.assertNotIn("Placeholder", rendered)
            record = rendered.split(notes.QUALIFICATION_START, 1)[1]
            for expected in (
                "## Qualification record",
                "c" * 40,
                "230 of 230 gates",
                "225 run fresh, 5 reused",
                "Jambonz OSS was tested at the pinned `0.9.14`",
                "protected",
                "`v9.9.9` tag",
                "Performance evaluation",
            ):
                self.assertIn(expected, record)
            for forbidden in ("pending", "Candidate Release Notes"):
                self.assertNotIn(forbidden, record)

    def test_patch_notes_disclose_reduced_scope(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            evidence = Path(directory)
            folder = evidence / "release-qualification"
            folder.mkdir()
            (folder / "aggregate.json").write_text(json.dumps({
                "status": "PASS", "failures": [], "profile": "release-patch-smoke",
                "candidate_sha": "c" * 40, "gate_count": 73,
            }))
            rendered = notes.render_qualification(evidence, "https://example.invalid/run", "0.5.1")
            self.assertIn("intentionally not run", rendered)
            self.assertNotIn("including the complete", rendered)
            self.assertIn("exact commit", rendered)

    def test_failed_qualification_cannot_fill_the_record(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = self.tree(directory, {})
            evidence = root / "evidence/release-qualification"
            evidence.mkdir(parents=True)
            (evidence / "aggregate.json").write_text(
                json.dumps({"status": "FAIL", "failures": ["x"], "profile": "remote-release"})
            )
            with self.assertRaises(notes.NotesError):
                notes.assemble(root, "9.9.9", root / "evidence", "https://example.invalid")

    def test_notes_must_keep_one_of_each_generated_block(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = self.tree(directory, {})
            path = root / "docs/release/RELEASE_NOTES_NEXT.md"
            path.write_text(NOTES.replace(notes.CHANGES_END, ""))
            with self.assertRaises(notes.NotesError):
                notes.check(root)

    def test_notes_must_keep_one_of_each_hand_written_block(self) -> None:
        for name in notes.PROSE_BLOCKS:
            start, _ = notes.prose_markers(name)
            with self.subTest(block=name), tempfile.TemporaryDirectory() as directory:
                root = self.tree(directory, {})
                path = root / "docs/release/RELEASE_NOTES_NEXT.md"
                path.write_text(NOTES.replace(start, ""))
                with self.assertRaises(notes.NotesError):
                    notes.check(root)
                with self.assertRaises(notes.NotesError):
                    notes.assemble(root, "9.9.9", None, None)

    def test_repository_notes_and_fragments_are_valid(self) -> None:
        self.assertEqual(notes.check(ROOT), 0)


def git(root: Path, *args: str) -> str:
    return subprocess.run(
        ["git", "-C", str(root), *args],
        check=True,
        capture_output=True,
        text=True,
        env={
            "GIT_AUTHOR_NAME": "t",
            "GIT_AUTHOR_EMAIL": "t@example.invalid",
            "GIT_COMMITTER_NAME": "t",
            "GIT_COMMITTER_EMAIL": "t@example.invalid",
            "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_CONFIG_NOSYSTEM": "1",
            "PATH": "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin",
        },
    ).stdout


class PreparedNotesTests(unittest.TestCase):
    """What Prepare release PR made of 0.5.4's notes, in a temp repository.

    0.5.4's prepared notes (35a8b80b1) kept 0.5.3's summary, highlights,
    compatibility and qualification record, listed 0.5.3's changes above
    0.5.4's, said "48 public crates" after a crate was added, and left out
    a pull request (#525) that had no fragment.
    """

    PACKAGE_COUNT = 49

    def released_tree(self, directory: str) -> Path:
        """A repository tagged v9.9.8, with 9.9.9's fragments merged since."""
        root = Path(directory)
        git(root, "init", "-q", "-b", "main")
        (root / "changes").mkdir()
        (root / "changes/README.md").write_text("how to write fragments\n")
        (root / "docs/release").mkdir(parents=True)
        (root / "docs/release/RELEASE_NOTES_NEXT.md").write_text(PREVIOUS_NOTES)
        (root / "CHANGELOG.md").write_text(CHANGELOG)
        (root / "Cargo.toml").write_text(
            '[workspace.package]\nversion = "9.9.8"\nrust-version = "1.95"\n'
        )
        (root / "scripts").mkdir()
        (root / "scripts/release.py").write_text(
            f"EXPECTED_PACKAGE_COUNT = {self.PACKAGE_COUNT}\n"
        )
        git(root, "add", "--all")
        git(root, "commit", "-q", "-m", "Prepare v9.9.8")
        git(root, "tag", "v9.9.8")
        (root / "changes/124.md").write_text(fragment("Added", "Q.850 `Reason` helpers."))
        git(root, "add", "--all")
        git(root, "commit", "-q", "-m", "sip: Reason helpers (#124)")
        (root / "src.txt").write_text("dtmf\n")
        git(root, "add", "--all")
        git(root, "commit", "-q", "-m", "Include DTMF collection config (#125)")
        git(root, "switch", "-q", "-c", "feature")
        (root / "changes/126-policy.md").write_text(fragment("Fixed", "Policy fix."))
        git(root, "add", "--all")
        git(root, "commit", "-q", "-m", "policy fix")
        git(root, "switch", "-q", "main")
        git(root, "merge", "-q", "--no-ff", "feature", "-m",
            "Merge pull request #126 from someone/feature")
        return root

    def evidence(self, root: Path) -> Path:
        evidence = root.parent / (root.name + "-evidence")
        (evidence / "release-qualification").mkdir(parents=True)
        (evidence / "release-qualification/aggregate.json").write_text(json.dumps({
            "status": "PASS", "failures": [], "profile": "release-patch-smoke",
            "candidate_sha": "b" * 40, "gate_count": 76,
        }))
        return evidence

    def assemble(self, root: Path, *args: Any) -> tuple[str, str]:
        stdout, stderr = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            self.assertEqual(notes.assemble(root, "9.9.9", *args), 0)
        return stdout.getvalue(), stderr.getvalue()

    def rendered(self, root: Path) -> str:
        return (root / "docs/release/RELEASE_NOTES_NEXT.md").read_text()

    def test_changes_block_holds_only_this_release(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = self.released_tree(directory)
            self.assemble(root, None, None)
            changes = notes.block_content(self.rendered(root), notes.CHANGES_START, notes.CHANGES_END)
            self.assertEqual(changes.count("## Changes in this release"), 1)
            self.assertNotIn("(#100)", changes)
            self.assertIn("- Q.850 `Reason` helpers. (#124)", changes)
            self.assertIn("- Policy fix. (#126)", changes)

    def test_changes_block_without_fragments_is_a_placeholder(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = self.released_tree(directory)
            for path in (root / "changes").glob("1*.md"):
                path.unlink()
            self.assemble(root, None, None)
            changes = notes.block_content(self.rendered(root), notes.CHANGES_START, notes.CHANGES_END)
            self.assertNotIn("(#100)", changes)
            self.assertIn(notes.TODO, changes)

    def test_stale_prose_becomes_a_placeholder_with_the_tree_crate_count(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = self.released_tree(directory)
            self.assemble(root, None, None)
            rendered = self.rendered(root)
            for name in notes.PROSE_BLOCKS:
                with self.subTest(block=name):
                    content = notes.block_content(rendered, *notes.prose_markers(name))
                    self.assertIn(notes.TODO, content)
                    self.assertNotIn("9.9.8", content)
            self.assertNotIn("Old highlight", rendered)
            self.assertNotIn("over-long", rendered)
            self.assertNotIn("48 public crates", rendered)
            self.assertIn(f"all {self.PACKAGE_COUNT} public crates", rendered)
            self.assertIn("the Rust requirement is 1.95", rendered)
            # Standing text outside the hand-written blocks stays.
            self.assertIn("Applications upgrading from 0.4.x", rendered)
            self.assertIn("General-user 10,000 CPS full-media capability", rendered)

    def test_prose_written_for_this_release_is_kept(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = self.released_tree(directory)
            path = root / "docs/release/RELEASE_NOTES_NEXT.md"
            written = "9.9.9 adds Reason helpers. The workspace publishes all 49 public crates together."
            start, end = notes.prose_markers("summary")
            path.write_text(notes.replace_block(path.read_text(), start, end, written))
            self.assemble(root, None, None)
            rendered = self.rendered(root)
            self.assertEqual(notes.block_content(rendered, start, end), written)
            # The other blocks still held 9.9.8's text.
            self.assertIn(notes.TODO, notes.block_content(rendered, *notes.prose_markers("highlights")))

    def test_qualification_record_is_filled_from_the_given_run(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = self.released_tree(directory)
            self.assemble(root, self.evidence(root), "https://example.invalid/runs/2")
            record = notes.block_content(self.rendered(root), notes.QUALIFICATION_START, notes.QUALIFICATION_END)
            self.assertEqual(record.count("## Qualification record"), 1)
            self.assertIn("b" * 40, record)
            self.assertIn("`76` gates", record)
            self.assertIn("https://example.invalid/runs/2", record)
            self.assertIn("The `9.9.9` version-bump commit", record)
            for stale in ("a" * 40, "`74`", "runs/1", "9.9.8"):
                self.assertNotIn(stale, record)

    def test_qualification_record_without_a_run_is_a_rejected_placeholder(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = self.released_tree(directory)
            self.assemble(root, None, None)
            record = notes.block_content(self.rendered(root), notes.QUALIFICATION_START, notes.QUALIFICATION_END)
            self.assertNotIn("a" * 40, record)
            self.assertNotIn("9.9.8", record)
            self.assertIn("**Pending.**", record)

    def test_pull_requests_without_a_fragment_are_reported(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = self.released_tree(directory)
            report = root.parent / (root.name + "-missing.md")
            _, stderr = self.assemble(root, None, None, report)
            self.assertIn("#125", stderr)
            self.assertIn("Include DTMF collection config (#125)", report.read_text())
            self.assertNotIn("#124", report.read_text())
            self.assertNotIn("#126", report.read_text())
            # Advisory only: the fragments were still assembled.
            self.assertIn("(#124)", self.rendered(root))

    def test_release_pull_requests_are_not_reported(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = self.released_tree(directory)
            git(root, "switch", "-q", "-c", "release/v9.9.9")
            (root / "bump.txt").write_text("bump\n")
            git(root, "add", "--all")
            git(root, "commit", "-q", "-m", "Prepare v9.9.9")
            git(root, "switch", "-q", "main")
            git(root, "merge", "-q", "--no-ff", "release/v9.9.9", "-m",
                "Merge pull request #127 from someone/release/v9.9.9")
            merged = [number for number, _ in notes.merged_pull_requests(root, "v9.9.8")]
            self.assertEqual(sorted(merged), [124, 125, 126])

    def test_github_actions_gets_a_warning_annotation(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = self.released_tree(directory)
            with mock.patch.dict("os.environ", {"GITHUB_ACTIONS": "true"}):
                stdout, _ = self.assemble(root, None, None)
            self.assertIn("::warning title=Pull requests without a change fragment::#125", stdout)

    def test_prepared_notes_survive_the_version_bump_and_fail_notes_final(self) -> None:
        """The whole Prepare path: assemble, then release.py's metadata bump.

        With a qualification run given, the filled record names the target
        version. The bump used to take that as a candidate-aware file and
        left the `# rvoip 9.9.8 Release Notes` heading in place.
        """
        with tempfile.TemporaryDirectory() as directory:
            root = self.released_tree(directory)
            self.assemble(root, self.evidence(root), "https://example.invalid/runs/2")
            relative = Path("docs/release/RELEASE_NOTES_NEXT.md")
            with mock.patch.object(release, "ACTIVE_RELEASE_METADATA_FILES", (relative,)), \
                    mock.patch.object(release, "validate_live_dependency_examples"):
                edits = release.planned_release_metadata_edits(root, "9.9.8", "9.9.9")
            bumped = edits[root / relative].decode()
            self.assertTrue(bumped.startswith("# rvoip 9.9.9 Release Notes\n"))
            self.assertIn("**NOT RUN for 9.9.9.**", bumped)
            (root / relative).write_text(bumped)
            with self.assertRaisesRegex(release.ReleaseError, notes.TODO):
                release.validate_release_notes_final(root, "9.9.9")
            # A person writes the prose; the notes are then final.
            text = bumped
            for name in notes.PROSE_BLOCKS:
                text = notes.replace_block(text, *notes.prose_markers(name), f"Written {name}.")
            (root / relative).write_text(text)
            release.validate_release_notes_final(root, "9.9.9")


if __name__ == "__main__":
    unittest.main()
