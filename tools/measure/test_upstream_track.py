# SPDX-License-Identifier: MIT OR Apache-2.0
"""Test upstream inventory comparisons and issue transitions."""

from copy import deepcopy
import io
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import upstream_track as tracker


BASE = "a" * 40
PATCH = "b" * 40
DEV = "c" * 40
BLOB = "1" * 40
OTHER_BLOB = "2" * 40
RUN_URL = "https://github.com/wefti/wefti/actions/runs/1"
BASE_TREE = {
    "Modules/example.cmake": ("100644", BLOB),
    "Templates/template.in": ("100644", BLOB),
    "Help/policy/CMP0000.rst": ("100644", BLOB),
    "Tests/RunCMake/Existing/RunCMakeTest.cmake": ("100644", BLOB),
    "Tests/RunCMake/Existing/Case.cmake": ("100644", BLOB),
    "Tests/RunCMake/Removed/RunCMakeTest.cmake": ("100644", BLOB),
}
DEV_TREE = {**BASE_TREE, "Modules/example.cmake": ("100644", OTHER_BLOB)}


def groups(tree):
    return tracker.inventory({
        key: {path.removeprefix(f"{prefix}/"): blob for path, blob in tree.items()
              if path.startswith(f"{prefix}/")}
        for key, prefix in tracker.SCOPES.items()
    })


def snapshot(tree, ref="master", commit=DEV):
    return tracker.compare_snapshot(
        groups(BASE_TREE), {"ref": ref, "commit": commit, "source": tracker.UPSTREAM},
        groups(tree), {"Existing", "Pretracked"},
    )


def issue_report(tree=DEV_TREE, releases=()):
    dev = snapshot(tree)
    return {
        "baseline": {"ref": "v4.5.1", "commit": BASE},
        "checked_at": "2026-12-03T00:00:00+00:00",
        "discovery_mode": "online",
        "stable": {"releases": list(releases)},
        "development": dev,
        "has_delta": bool(releases or dev["has_delta"]),
    }


def issue(body, state="open", number=2, state_reason=None):
    return {"number": number, "state": state, "body": body, "state_reason": state_reason}


class ComparisonTests(unittest.TestCase):
    def test_offline_baseline_uses_local_sources_without_network(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "cmake-4.5.1"
            version = source / "Source/CMakeVersion.cmake"
            version.parent.mkdir(parents=True)
            version.write_text("set(CMake_VERSION_MAJOR 4)\nset(CMake_VERSION_MINOR 5)\n"
                               "set(CMake_VERSION_PATCH 1)\n", encoding="utf-8")
            for relative in BASE_TREE:
                path = source / relative
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("fixture\n", encoding="utf-8")
            with (patch.object(tracker, "VENDORED", source),
                  patch.object(tracker, "vendor_policies", return_value={"CMP0000"}),
                  patch.object(tracker, "remote_refs") as refs,
                  patch.object(tracker, "remote_tree") as tree):
                report = tracker.compare(source, 1)
            refs.assert_not_called()
            tree.assert_not_called()
        self.assertEqual(report["discovery_mode"], "offline")
        self.assertEqual(report["baseline"]["ref"], "v4.5.1")
        self.assertIsNone(report["baseline"]["commit"])
        self.assertEqual(report["stable"]["releases"], [])
        self.assertIsNone(report["development"])
        self.assertFalse(report["has_delta"])
        self.assertTrue(all(not paths for scope in report["vendor_drift"].values()
                            for paths in scope.values()))
        self.assertIn("Remote release status is unknown.", tracker.markdown(report))

    def test_stable_patch_and_master_are_compared_with_the_tag(self):
        refs = "\n".join([
            f"{DEV}\trefs/heads/master",
            f"{'d' * 40}\trefs/tags/v4.5.1",
            f"{BASE}\trefs/tags/v4.5.1^{{}}",
            f"{'e' * 40}\trefs/tags/v4.5.2",
            f"{PATCH}\trefs/tags/v4.5.2^{{}}",
            f"{'f' * 40}\trefs/tags/v4.6.0-rc1",
        ])
        policy = "Help/policy/CMP0001.rst"
        trees = {
            BASE: BASE_TREE,
            PATCH: {**BASE_TREE, "Modules/patch.cmake": ("100644", BLOB)},
            DEV: {**DEV_TREE, policy: ("100644", BLOB)},
        }
        vendored = groups(DEV_TREE)
        with (patch.object(tracker.subprocess, "run", return_value=subprocess.CompletedProcess(
                  args=[], returncode=0, stdout=refs)) as git,
              patch.object(tracker, "remote_tree", side_effect=lambda sha, _: trees[sha]) as tree,
              patch.object(tracker, "local_files", side_effect=lambda path: (
                  vendored["modules"] if path.name == "Modules" else vendored["templates"])),
              patch.object(tracker, "vendor_policies", return_value={"CMP0000", "CMP0001"})):
            report = tracker.compare(None, 5)
        self.assertIn("refs/heads/master", git.call_args.args[0])
        self.assertEqual({call.args[0] for call in tree.call_args_list}, {BASE, PATCH, DEV})
        self.assertEqual(report["discovery_mode"], "online")
        self.assertEqual(report["baseline"]["commit"], BASE)
        patch_release, = report["stable"]["releases"]
        self.assertEqual(patch_release["commit"], PATCH)
        self.assertEqual(patch_release["ref"], "v4.5.2")
        self.assertEqual(patch_release["delta"]["modules"]["added"], ["patch.cmake"])
        self.assertEqual(patch_release["delta"]["policies"]["added"], [])
        development = report["development"]
        self.assertEqual(development["commit"], DEV)
        self.assertEqual(development["delta"]["modules"]["added"], [])
        self.assertEqual(development["delta"]["modules"]["changed"], ["example.cmake"])
        self.assertEqual(development["delta"]["policies"]["added"], ["CMP0001"])
        self.assertEqual(report["vendor_drift"]["policies"]["added"], ["CMP0001"])
        self.assertEqual(report["vendor_drift"]["modules"]["changed"], ["example.cmake"])

    def test_second_edit_changes_fingerprint_with_the_same_path_delta(self):
        first = snapshot(DEV_TREE)
        second = snapshot({**BASE_TREE, "Modules/example.cmake": ("100644", "3" * 40)})
        self.assertEqual(first["delta"], second["delta"])
        self.assertNotEqual(first["fingerprint"], second["fingerprint"])
        reordered = dict(reversed(list(DEV_TREE.items())))
        self.assertEqual(first["fingerprint"], snapshot(reordered, commit=PATCH)["fingerprint"])

    def test_mode_only_changes_are_reported(self):
        path = "Modules/example.cmake"
        executable = snapshot({**BASE_TREE, path: ("100755", BLOB)})
        symlink = snapshot({**BASE_TREE, path: ("120000", BLOB)})
        self.assertEqual(executable["delta"]["modules"]["changed"], ["example.cmake"])
        self.assertNotEqual(executable["fingerprint"], snapshot(BASE_TREE)["fingerprint"])
        self.assertNotEqual(executable["fingerprint"], symlink["fingerprint"])

    def test_suite_inventory_keeps_pretracked_additions_and_detects_removed_drivers(self):
        target = {
            **BASE_TREE,
            "Tests/RunCMake/Pretracked/RunCMakeTest.cmake": ("100644", BLOB),
            "Tests/RunCMake/Removed/Case.cmake": ("100644", BLOB),
            "Tests/RunCMake/Existing/Case.cmake": ("100644", OTHER_BLOB),
        }
        del target["Tests/RunCMake/Removed/RunCMakeTest.cmake"]
        self.assertEqual(snapshot(target)["delta"]["runcmake"], {
            "added": [{"name": "Pretracked", "tracked": True}],
            "changed": [{"name": "Existing", "tracked": True}],
            "removed": [{"name": "Removed", "tracked": False}],
        })

    def test_policy_removals_and_policy_gaps(self):
        extra = {**BASE_TREE, "Help/policy/CMP0001.rst": ("100644", BLOB)}
        result = tracker.compare_snapshot(groups(extra), {}, groups(BASE_TREE), set())
        self.assertEqual(result["delta"]["policies"]["removed"], ["CMP0001"])
        with self.assertRaisesRegex(ValueError, "missing policy IDs"):
            groups({**BASE_TREE, "Help/policy/CMP0002.rst": ("100644", BLOB)})

    def test_incomplete_remote_tree_is_rejected(self):
        with patch.object(tracker, "urlopen", return_value=io.BytesIO(b'{"truncated": true}')):
            with self.assertRaisesRegex(ValueError, "incomplete tree"):
                tracker.remote_tree(DEV, 1)


class IssueTests(unittest.TestCase):
    def test_clear_without_an_issue_does_nothing(self):
        self.assertEqual(tracker.issue_update(issue_report(BASE_TREE), None, RUN_URL), ({}, None))

    def test_first_development_delta_creates_an_issue(self):
        fields, alert = tracker.issue_update(issue_report(), None, RUN_URL)
        self.assertIn("title", fields)
        self.assertIn(tracker.MARKER, fields["body"])
        self.assertIn(f"/commit/{DEV})", fields["body"])
        self.assertIn(f"/commit/{BASE})", fields["body"])
        self.assertIn("No stable release after v4.5.1 was found.", fields["body"])
        self.assertEqual(alert, "New upstream CMake development changes")

    def test_closed_issue_stays_closed_when_only_time_and_commit_change(self):
        report = issue_report()
        fields, _ = tracker.issue_update(report, None, RUN_URL)
        acknowledged = issue(fields["body"], state="closed")
        self.assertEqual(tracker.issue_update(report, acknowledged, RUN_URL), ({}, None))
        current = deepcopy(report)
        current["checked_at"] = "2026-12-04T00:00:00+00:00"
        current["development"]["commit"] = PATCH
        fields, alert = tracker.issue_update(current, acknowledged, RUN_URL)
        self.assertEqual(set(fields), {"body"})
        self.assertIn(current["checked_at"], fields["body"])
        self.assertIn(f"/commit/{PATCH})", fields["body"])
        self.assertIsNone(alert)

    def test_meaningful_development_edit_reopens_acknowledged_issue(self):
        fields, _ = tracker.issue_update(issue_report(), None, RUN_URL)
        acknowledged = issue(fields["body"], state="closed")
        updated = issue_report({**BASE_TREE, "Modules/example.cmake": ("100755", OTHER_BLOB)})
        fields, alert = tracker.issue_update(updated, acknowledged, RUN_URL)
        self.assertEqual(fields["state"], "open")
        self.assertEqual(alert, "New upstream CMake development changes")

    def test_stable_release_alert_is_independent_of_development(self):
        fields, _ = tracker.issue_update(issue_report(), None, RUN_URL)
        release = snapshot(BASE_TREE, ref="v4.5.2", commit=PATCH)
        report = issue_report(releases=[release])
        reopened, alert = tracker.issue_update(report, issue(fields["body"], state="closed"), RUN_URL)
        self.assertEqual(reopened["state"], "open")
        self.assertEqual(alert, "New stable CMake release")
        self.assertIn(f"/commit/{PATCH})", reopened["body"])
        self.assertEqual(tracker.issue_update(report, issue(reopened["body"], state="closed"), RUN_URL),
                         ({}, None))

    def test_clear_updates_and_closes_open_issue(self):
        fields, _ = tracker.issue_update(issue_report(), None, RUN_URL)
        cleared = issue_report(BASE_TREE)
        fields, alert = tracker.issue_update(cleared, issue(fields["body"]), RUN_URL)
        self.assertEqual(fields["state"], "closed")
        self.assertEqual(fields["state_reason"], "completed")
        self.assertIn("No changes in the tracked development files.", fields["body"])
        self.assertIsNone(alert)
        self.assertEqual(tracker.issue_update(cleared, issue(fields["body"], state="closed"), RUN_URL),
                         ({}, None))

    def test_canonical_issue_wins_and_closed_legacy_issue_is_never_adopted(self):
        legacy = issue(tracker.LEGACY_MARKER, number=1)
        canonical = issue(tracker.MARKER, state="closed")
        self.assertIs(tracker.select_issue([legacy, canonical]), canonical)
        self.assertIs(tracker.select_issue([legacy]), legacy)
        self.assertIsNone(tracker.select_issue([issue(tracker.LEGACY_MARKER, state="closed", number=1)]))
        self.assertIsNone(tracker.select_issue([issue(tracker.MARKER, state="closed", state_reason="duplicate")]))

    def test_legacy_migration_preserves_notes_and_seeds_the_fingerprint(self):
        legacy = issue(f"{tracker.LEGACY_MARKER}\nOriginal report.\n\nHandwritten note.", number=1)
        fields, alert = tracker.issue_update(issue_report(), legacy, RUN_URL)
        self.assertTrue(fields["body"].endswith(legacy["body"]))
        self.assertIn(tracker.MARKER, fields["body"])
        self.assertIsNone(alert)
        body = f"Text above.\n{fields['body']}\nText below."
        changed = issue_report({**BASE_TREE, "Modules/example.cmake": ("100755", BLOB)})
        fields, alert = tracker.issue_update(changed, issue(body, number=1), RUN_URL)
        self.assertTrue(fields["body"].startswith("Text above.\n"))
        self.assertTrue(fields["body"].endswith(f"{legacy['body']}\nText below."))
        self.assertIsNotNone(alert)

    def test_migration_does_not_reopen_closed_canonical_issue_on_first_dev_report(self):
        old_body = f"{tracker.MARKER}\nOriginal report."
        fields, alert = tracker.issue_update(issue_report(), issue(old_body, state="closed"), RUN_URL)
        self.assertEqual(set(fields), {"body"})
        self.assertIsNone(alert)

    def test_issue_api_updates_only_the_canonical_issue(self):
        legacy = issue(tracker.LEGACY_MARKER, number=1)
        canonical = issue(tracker.MARKER)
        listing = subprocess.CompletedProcess(args=[], returncode=0, stdout=json.dumps([[legacy, canonical]]))
        with (patch.dict(tracker.os.environ, {
                  "GITHUB_SERVER_URL": "https://github.com", "GITHUB_REPOSITORY": "wefti/wefti",
                  "GITHUB_RUN_ID": "1",
              }),
              patch.object(tracker.subprocess, "run", side_effect=[listing, None]) as gh):
            tracker.update_github_issue(issue_report(), 1)
        update = gh.call_args_list[1]
        self.assertEqual(update.args[0], [
            "gh", "api", "--method", "PATCH", "repos/wefti/wefti/issues/2", "--input", "-", "--silent",
        ])
        self.assertEqual(set(json.loads(update.kwargs["input"])), {"body"})


if __name__ == "__main__":
    unittest.main()
