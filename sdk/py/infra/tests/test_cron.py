"""A cron job keeps what it was declared with, to read but not change."""

import pytest

from encore import cron


def test_a_job_reads_as_it_was_declared() -> None:
    job = cron.Job(
        "cleanup", path="/internal/cleanup", title="Nightly cleanup", every="24h"
    )
    assert job.name == "cleanup"
    assert job.path == "/internal/cleanup"
    assert job.title == "Nightly cleanup"
    assert job.every == "24h"
    assert job.schedule is None

    scheduled = cron.Job("report", path="/internal/report", schedule="0 9 * * 1")
    assert scheduled.title is None
    assert scheduled.every is None
    assert scheduled.schedule == "0 9 * * 1"
    assert scheduled.run_in == {}


def test_a_job_keeps_where_it_runs() -> None:
    local = cron.Job("refresh", path="/r", every="30m", run_in={"local": True})
    assert local.run_in == {"local": True}
    remote = cron.Job("sync", path="/s", every="1h", run_in={"local": False})
    assert remote.run_in == {"local": False}
    # A copy: changing it changes nothing Encore reads.
    local.run_in["local"] = False
    assert local.run_in == {"local": True}


def test_a_job_cannot_be_changed() -> None:
    # Encore requests the declared path: a route from a changed one would
    # never be called.
    job = cron.Job("cleanup", path="/internal/cleanup", every="24h")
    for field in ("name", "path", "title", "every", "schedule", "run_in"):
        with pytest.raises(AttributeError):
            setattr(job, field, "/other")
    assert job.path == "/internal/cleanup"
