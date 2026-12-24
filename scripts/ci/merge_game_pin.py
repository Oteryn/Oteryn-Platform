#!/usr/bin/env python3
"""Merge the newest Game pin bump pull request once every check on its head is green.

Only the pull request of the pin bot that changes nothing but the GAME_SHA line is
merged. Anything else, a check that has not passed, or an open review thread leaves
it open for a person. The repository has no required checks, so GitHub's own
auto-merge would not wait for them.
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import time

BOT = "oteryn-game-pin[bot]"
BRANCH = "chore/game-pin-"
WORKFLOW = ".github/workflows/full-stack-gate.yml"
GAME_REPO = "Oteryn/Oteryn-Game"
REQUIRED = ("Full-stack / portal", "platform-gate", "platform-heavy-gate")
PASSED = {"success", "skipped", "neutral"}
PIN_LINE = re.compile(r"  GAME_SHA: ([0-9a-f]{40})")
THREADS = """query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){
pullRequest(number:$number){reviewDecision reviewThreads(first:100){totalCount nodes{isResolved}}}}}"""


def newest_bump(pulls: list[dict], repo: str) -> dict | None:
    """The newest open pull request of the pin bot from a branch of this repository."""
    own = [
        pull
        for pull in pulls
        if pull["user"]["login"] == BOT
        and pull["head"]["ref"].startswith(BRANCH)
        and (pull["head"]["repo"] or {}).get("full_name") == repo
        and pull["base"]["ref"] == "main"
    ]
    return max(own, key=lambda pull: pull["number"], default=None)


def proposed_pin(files: list[dict]) -> str | None:
    """The new Game commit, or None when the change is more than the pin line."""
    if len(files) != 1 or files[0]["filename"] != WORKFLOW or files[0]["status"] != "modified":
        return None
    changed = [line for line in files[0].get("patch", "").splitlines() if line[:1] in ("+", "-")]
    if len(changed) != 2 or files[0]["changes"] != 2:
        return None
    if changed[0][0] != "-" or changed[1][0] != "+":
        return None
    old, new = (PIN_LINE.fullmatch(line[1:]) for line in changed)
    return new[1] if old and new else None


def checks_blocker(runs: list[dict]) -> str | None:
    """Why the checks do not allow a merge, or None when all of them passed."""
    pending = sorted({run["name"] for run in runs if run["status"] != "completed"})
    failed = sorted(
        {run["name"] for run in runs if run["status"] == "completed" and run["conclusion"] not in PASSED}
    )
    if failed:
        return "failed checks: " + ", ".join(failed)
    if pending:
        return "checks still running: " + ", ".join(pending)
    passed = {run["name"] for run in runs if run["conclusion"] == "success"}
    missing = [name for name in REQUIRED if name not in passed]
    return "checks without a success: " + ", ".join(missing) if missing else None


def review_blocker(pull: dict) -> str | None:
    threads = pull["reviewThreads"]
    if pull["reviewDecision"] == "CHANGES_REQUESTED":
        return "a reviewer asked for changes"
    if threads["totalCount"] > len(threads["nodes"]) or not all(
        thread["isResolved"] for thread in threads["nodes"]
    ):
        return "an open review thread"
    return None


def gh(*args: str, token: str | None = None) -> object:
    env = {**os.environ, "GH_TOKEN": token} if token else None
    out = subprocess.run(["gh", "api", *args], check=True, stdout=subprocess.PIPE, text=True, env=env).stdout
    return json.loads(out)


def pages(path: str, key: str | None = None) -> list[dict]:
    items: list[dict] = []
    for page in range(1, 11):
        body = gh(f"{path}{'&' if '?' in path else '?'}per_page=100&page={page}")
        batch = body[key] if key else body
        items.extend(batch)
        if len(batch) < 100:
            return items
    raise RuntimeError(f"{path} has too many pages")


def blocker(repo: str, pull: dict) -> str | None:
    """Reads everything at one head; the merge call then names that head."""
    number, head = pull["number"], pull["head"]["sha"]
    if pull["draft"]:
        return "it is a draft"
    if len(pages(f"repos/{repo}/pulls/{number}/commits")) != 1:
        return "it has more than the bot's commit"
    pin = proposed_pin(pages(f"repos/{repo}/pulls/{number}/files"))
    if pin is None:
        return "it changes more than the GAME_SHA line"
    if gh(f"repos/{GAME_REPO}/compare/{pin}...staging")["status"] not in ("ahead", "identical"):
        return "its Game commit is not on Game's staging branch"
    reason = checks_blocker(pages(f"repos/{repo}/commits/{head}/check-runs", "check_runs"))
    if reason:
        return reason
    owner, name = repo.split("/")
    answer = gh(
        "graphql", "-f", f"query={THREADS}", "-f", f"owner={owner}", "-f", f"name={name}", "-F", f"number={number}"
    )
    reason = review_blocker(answer["data"]["repository"]["pullRequest"])
    if reason:
        return reason
    for _ in range(5):
        state = gh(f"repos/{repo}/pulls/{number}")["mergeable_state"]
        if state != "unknown":
            break
        time.sleep(5)
    return None if state == "clean" else f"GitHub reports its merge state as {state}"


def main() -> int:
    repo, token = os.environ["REPO"], os.environ["MERGE_TOKEN"]
    pull = newest_bump(pages(f"repos/{repo}/pulls?state=open&base=main"), repo)
    if pull is None:
        print("No open Game pin bump pull request.")
        return 0
    number, head = pull["number"], pull["head"]["sha"]
    reason = blocker(repo, pull)
    if reason:
        print(f"#{number} stays open: {reason}.")
        return 0
    gh("-X", "PUT", f"repos/{repo}/pulls/{number}/merge", "-f", "merge_method=squash", "-f", f"sha={head}", token=token)
    print(f"Merged #{number} at {head}.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
