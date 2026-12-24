#!/usr/bin/env python3
from __future__ import annotations

import copy
import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts" / "ci"))
import merge_game_pin as pin

REPO = "Oteryn/Oteryn-Platform"
OLD, NEW, HEAD = "a" * 40, "b" * 40, "c" * 40
PULL = {
    "number": 7, "draft": False, "user": {"login": pin.BOT}, "base": {"ref": "main"},
    "head": {"ref": "chore/game-pin-bbbbbbbbbbbb", "sha": HEAD, "repo": {"full_name": REPO}},
}
FILE = {
    "filename": pin.WORKFLOW, "status": "modified", "changes": 2,
    "patch": f"@@ -29,3 +29,3 @@ env:\n   # comment\n-  GAME_SHA: {OLD}\n+  GAME_SHA: {NEW}\n   GAME_IMAGE: x",
}
RUNS = [{"name": name, "status": "completed", "conclusion": "success"} for name in pin.REQUIRED]
RUNS.append({"name": "optional", "status": "completed", "conclusion": "skipped"})


def threads(*resolved, decision=None, total=None):
    nodes = [{"isResolved": value} for value in resolved]
    return {"reviewDecision": decision,
            "reviewThreads": {"totalCount": len(nodes) if total is None else total, "nodes": nodes}}


class Rules(unittest.TestCase):
    def test_only_the_bots_newest_branch_of_this_repository_counts(self):
        self.assertIsNone(pin.newest_bump([], REPO))
        self.assertEqual(pin.newest_bump([PULL, {**PULL, "number": 9}], REPO)["number"], 9)
        for change in ({"user": {"login": "someone"}}, {"base": {"ref": "other"}},
                       {"head": {**PULL["head"], "ref": "feature"}},
                       {"head": {**PULL["head"], "repo": {"full_name": "fork/Oteryn-Platform"}}},
                       {"head": {**PULL["head"], "repo": None}}):
            self.assertIsNone(pin.newest_bump([{**PULL, **change}], REPO), change)

    def test_the_change_must_be_the_pin_line_alone(self):
        self.assertEqual(pin.proposed_pin([FILE]), NEW)
        other = FILE["patch"].replace("   GAME_IMAGE: x", "-  GAME_IMAGE: x\n+  GAME_IMAGE: y")
        for files in ([], [FILE, FILE], [{**FILE, "filename": "ci.yml"}], [{**FILE, "status": "renamed"}],
                      [{**FILE, "changes": 4}], [{**FILE, "patch": other, "changes": 4}],
                      [{**FILE, "patch": other}], [{**FILE, "patch": FILE["patch"].replace(NEW, "main")}],
                      [{key: value for key, value in FILE.items() if key != "patch"}]):
            self.assertIsNone(pin.proposed_pin(files), files)

    def test_every_check_must_have_passed(self):
        self.assertIsNone(pin.checks_blocker(RUNS))
        self.assertIn("without a success", pin.checks_blocker([]))
        for name in pin.REQUIRED:
            self.assertIn(name, pin.checks_blocker([run for run in RUNS if run["name"] != name]))
            skipped = [{**run, "conclusion": "skipped"} if run["name"] == name else run for run in RUNS]
            self.assertIn(name, pin.checks_blocker(skipped))
        for conclusion in ("failure", "cancelled", "timed_out", "action_required", "stale", None):
            run = {"name": "other", "status": "completed", "conclusion": conclusion}
            self.assertIn("failed checks: other", pin.checks_blocker([*RUNS, run]))
        run = {"name": "other", "status": "in_progress", "conclusion": None}
        self.assertIn("still running: other", pin.checks_blocker([*RUNS, run]))

    def test_an_open_review_blocks(self):
        self.assertIsNone(pin.review_blocker(threads()))
        self.assertIsNone(pin.review_blocker(threads(True, True)))
        self.assertIsNotNone(pin.review_blocker(threads(True, False)))
        self.assertIsNotNone(pin.review_blocker(threads(True, total=101)))
        self.assertIsNotNone(pin.review_blocker(threads(decision="CHANGES_REQUESTED")))


class Run(unittest.TestCase):
    def merges(self, **changes):
        """Runs main() against canned answers and returns the merge calls."""
        answers = {
            "pulls?": [PULL], "/commits?": [{}], "/files?": [FILE], "compare/": {"status": "ahead"},
            "check-runs?": {"check_runs": RUNS}, "graphql": threads(True), "/pulls/7": {"mergeable_state": "clean"},
            **changes,
        }
        calls = []

        def gh(*args, token=None):
            if args[0] == "-X":
                calls.append((args, token))
                return {}
            key = next(key for key in answers if key in args[0])
            body = copy.deepcopy(answers[key])
            return {"data": {"repository": {"pullRequest": body}}} if key == "graphql" else body

        with mock.patch.object(pin, "gh", gh), mock.patch.object(pin.time, "sleep"), \
                mock.patch.dict(pin.os.environ, {"REPO": REPO, "MERGE_TOKEN": "app"}), mock.patch("builtins.print"):
            self.assertEqual(pin.main(), 0)
        return calls

    def test_a_green_bump_is_merged_at_the_head_that_was_checked(self):
        [(args, token)] = self.merges()
        self.assertEqual(args, ("-X", "PUT", f"repos/{REPO}/pulls/7/merge", "-f", "merge_method=squash",
                                "-f", f"sha={HEAD}"))
        self.assertEqual(token, "app")

    def test_anything_else_stays_open(self):
        red = [*RUNS, {"name": "e2e", "status": "completed", "conclusion": "failure"}]
        for changes in ({"pulls?": []}, {"pulls?": [{**PULL, "draft": True}]}, {"/commits?": [{}, {}]},
                        {"/files?": [FILE, FILE]}, {"compare/": {"status": "diverged"}},
                        {"check-runs?": {"check_runs": red}}, {"graphql": threads(False)},
                        {"/pulls/7": {"mergeable_state": "dirty"}}, {"/pulls/7": {"mergeable_state": "unknown"}}):
            self.assertEqual(self.merges(**changes), [], changes)


if __name__ == "__main__":
    unittest.main()
