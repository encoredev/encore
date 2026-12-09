"""Choose a Slack notice from the latest v2 workflow's build history."""

import json
import os
import subprocess


def api(path):
    return json.loads(subprocess.check_output(["gh", "api", path]))


def pages(path, key):
    separator = "&" if "?" in path else "?"
    page = 1
    while True:
        items = api(f"{path}{separator}per_page=100&page={page}")[key]
        yield from items
        if len(items) < 100:
            return
        page += 1


def build_result(jobs):
    if any(result in ("failure", "timed_out") for result in jobs.values()):
        return "failure"
    smoke = [result for name, result in jobs.items() if name.startswith("Smoke test ")]
    required = [*smoke, jobs.get("Containers test"), jobs.get("upload")]
    if smoke and all(result == "success" for result in required):
        return "success"
    return None


def last_result(root, run, last_attempt):
    """A partial rerun inherits jobs it didn't repeat from earlier attempts."""
    run_path = f"{root}/runs/{run['id']}"
    jobs = None
    for attempt in range(last_attempt, 0, -1):
        info = run if attempt == run["run_attempt"] else api(f"{run_path}/attempts/{attempt}")
        if info["conclusion"] not in ("failure", "success", "timed_out"):
            continue
        if jobs is None:
            history = pages(f"{run_path}/jobs?filter=all", "jobs")
            jobs = sorted(history, key=lambda job: job["run_attempt"])
        effective = {
            job["name"]: job["conclusion"]
            for job in jobs
            if job["run_attempt"] <= attempt and job["name"] != "notify"
        }
        result = build_result(effective)
        if result:
            return result
    return None


def notice(root, number, attempt, failed):
    # Runs are listed newest first. Attempts keep their original run number.
    path = f"{root}/workflows/latest-v2.yml/runs?branch=main"
    for run in pages(path, "workflow_runs"):
        current = run["run_number"] == number
        if failed and run["run_number"] <= number:
            break
        result = last_result(root, run, attempt - 1 if current else run["run_attempt"])
        if result:
            if run["run_number"] > number:
                return "none"
            return "recovery" if result == "failure" else "none"
    return "failure" if failed else "none"


if __name__ == "__main__":
    chosen = notice(
        f"repos/{os.environ['GITHUB_REPOSITORY']}/actions",
        int(os.environ["GITHUB_RUN_NUMBER"]),
        int(os.environ["GITHUB_RUN_ATTEMPT"]),
        os.environ["BUILD_FAILED"] == "true",
    )
    print(chosen)
