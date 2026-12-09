// The app's one service: three cron jobs, each a plain route Encore requests
// when the job is due, and a database that records the runs of one of them.
import { CronJob, IDEMPOTENCY_KEY_HEADER, TRIGGER_HEADER } from "@encore.dev/sdk/cron";
import { onShutdown } from "@encore.dev/sdk/shutdown";
import { Database } from "@encore.dev/sdk/storage/postgres";
import express from "express";

const db = new Database("jobs", { migrations: "./migrations" });

// When a job is due, Encore sends a POST for its path to this service.

/** Records each run. */
const recordRun = new CronJob("record-run", { title: "Record a run", every: "1h", path: "/jobs/record" });

/** Does nothing, at 03:00 each day. */
const nightly = new CronJob("nightly", { title: "Nightly", schedule: "0 3 * * *", path: "/jobs/nightly" });

/** Fails each run. */
const failing = new CronJob("failing", { title: "Always fails", every: "1h", path: "/jobs/fail" });

const app = express();

// Records the run by its execution id, which is the same each time Encore
// sends the run, so a run sent again is recorded once.
app.post(recordRun.cfg.path, async (req, res) => {
  const execution = req.get(IDEMPOTENCY_KEY_HEADER);
  const trigger = req.get(TRIGGER_HEADER);
  await db.exec`INSERT INTO runs (execution, trigger) VALUES (${execution}, ${trigger}) ON CONFLICT DO NOTHING`;
  res.json({});
});

app.post(nightly.cfg.path, (_req, res) => {
  res.json({});
});

app.post(failing.cfg.path, (_req, res) => {
  res.status(500).json({ error: "failed" });
});

app.get("/runs", async (_req, res) => {
  const rows = await db.queryAll<{ execution: string; trigger: string }>`SELECT execution, trigger FROM runs ORDER BY execution`;
  res.json({ runs: rows.map((row) => ({ execution: row.execution, trigger: row.trigger })) });
});

// Encore's local run sets ENCORE_LISTEN_ADDR to the "host:port" to bind;
// standalone, port 3000.
const addr = process.env.ENCORE_LISTEN_ADDR ?? "127.0.0.1:3000";
const sep = addr.lastIndexOf(":");
const server = app.listen(Number(addr.slice(sep + 1)), addr.slice(0, sep));

// On shutdown, finish the requests in flight.
onShutdown(() => new Promise<void>((resolve) => server.close(() => resolve())));
