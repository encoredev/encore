"""The jobs service: cron jobs, each a FastAPI route, and the runs they record."""

from fastapi import FastAPI, Request
from fastapi.responses import JSONResponse

import encore
from encore import cron
from encore.storage import postgres

db = postgres.Database("jobs", migrations="./migrations")

# Not declared to run locally: `encore cron trigger` sends its POST request.
record_run = cron.Job(
    "record-run", path="/jobs/record", title="Record a run", every="1h"
)
nightly = cron.Job(
    "nightly", path="/jobs/nightly", title="Nightly", schedule="0 3 * * *"
)
failing = cron.Job("failing", path="/jobs/fail", title="Always fails", every="1h")

app = FastAPI()


@app.post("/jobs/record")
async def record(request: Request) -> dict[str, str]:
    # A run may be sent again: its execution id is recorded once.
    await db.exec(
        "INSERT INTO runs (execution, trigger) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        request.headers.get(cron.IDEMPOTENCY_KEY_HEADER),
        request.headers.get(cron.TRIGGER_HEADER),
    )
    return {}


@app.post("/jobs/nightly")
async def run_nightly() -> dict[str, str]:
    return {}


@app.post("/jobs/fail")
async def fail() -> JSONResponse:
    return JSONResponse({"error": "failed"}, status_code=500)


@app.get("/runs")
async def list_runs() -> dict[str, list[dict[str, str]]]:
    rows = await db.query(
        "SELECT execution, trigger FROM runs ORDER BY execution"
    ).all()
    return {
        "runs": [{"execution": r["execution"], "trigger": r["trigger"]} for r in rows]
    }


if __name__ == "__main__":
    encore.run(app)
