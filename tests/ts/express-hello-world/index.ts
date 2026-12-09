import log from "@encore.dev/sdk/log";
import { CounterGroup } from "@encore.dev/sdk/metrics";
import { onShutdown } from "@encore.dev/sdk/shutdown";
import { Bucket, InvalidArgument } from "@encore.dev/sdk/storage/objects";
import { span } from "@encore.dev/sdk/tracing";
import { instrumentHTTP } from "@encore.dev/sdk/tracing/node";
import express from "express";
import { createServer } from "node:http";
import { Readable } from "node:stream";
import type { ReadableStream as WebReadableStream } from "node:stream/web";
import { db } from "./db";

const usersLog = log.withName("users");

// uploads is the object-storage bucket. Encore's static analysis discovers this
// declaration and the local daemon provisions it — via the built-in GCS
// emulator — before the service starts.
const uploads = new Bucket("uploads");

interface Upload {
  /** Whether the object was stored. */
  stored: boolean;
}

/** Uploads to the bucket, by outcome. */
const uploadsDone = new CounterGroup<Upload>("uploads", { unit: "{upload}" });

const app = express();

// Treat raw request bodies as binary so objects can be stored verbatim.
app.use(express.raw({ type: "*/*", limit: "50mb" }));

// Greet the most recently added user, or the world if there are none.
app.get("/", async (_req, res) => {
  console.log("hello");
  const row =
    await db.queryRow`SELECT name FROM users ORDER BY id DESC LIMIT 1`;
  res.send(`Hello, ${row?.name ?? "World"}!`);
});

// POST /users/:name inserts a user.
app.post("/users/:name", async (req, res) => {
  usersLog.info("adding user", { user: req.params.name });
  await span("add user", () =>
    db.exec`INSERT INTO users (name) VALUES (${req.params.name})`
  );
  res.status(201).send(`added ${req.params.name}\n`);
});

// POST /users/batch/:a/:b inserts two users in one transaction. `await using`
// rolls back if `commit` is never reached.
app.post("/users/batch/:a/:b", async (req, res) => {
  await using tx = await db.begin();
  await tx.exec`INSERT INTO users (name) VALUES (${req.params.a})`;
  await tx.exec`INSERT INTO users (name) VALUES (${req.params.b})`;
  await tx.commit();
  res.status(201).send(`added ${req.params.a}, ${req.params.b}\n`);
});

// POST /users/rollback/:name inserts inside a transaction and then throws, so
// the `await using` scope rolls it back.
app.post("/users/rollback/:name", async (req, res) => {
  try {
    await using tx = await db.begin();
    await tx.exec`INSERT INTO users (name) VALUES (${req.params.name})`;
    throw new Error("deliberate failure before commit");
  } catch {
    // Swallowed: the point is that the insert is gone.
  }
  const row =
    await db.queryRow`SELECT count(*) AS n FROM users WHERE name = ${req.params.name}`;
  res.send(`after rollback: ${row?.n}\n`);
});

// PUT /files/:name stores the request body as an object.
app.put("/files/:name", async (req, res) => {
  try {
    const attrs = await uploads.upload(req.params.name, req.body as Buffer);
    uploadsDone.with({ stored: true }).increment();
    res.status(201).send(`stored ${req.params.name} (${attrs.size} bytes)\n`);
  } catch (err) {
    uploadsDone.with({ stored: false }).increment();
    res.status(500).send(`upload failed: ${err}\n`);
  }
});

// GET /files/:name returns the object's contents.
//
// ?offset=N (with an optional &length=N) downloads only that byte range
// instead of the whole object, and ?last=N only its last N bytes. A range is
// answered with where it is in the object: "ell (3 of 5 bytes)".
// ?stream=true passes the contents on as they arrive.
app.get("/files/:name", async (req, res) => {
  const { offset, length, last, stream } = req.query;
  const range =
    last !== undefined
      ? { last: Number(last) }
      : offset === undefined
        ? undefined
        : {
            offset: Number(offset),
            length: length === undefined ? undefined : Number(length)
          };

  try {
    const download = await uploads.download(req.params.name, { range });
    if (stream === "true") {
      Readable.fromWeb(download.stream() as WebReadableStream).pipe(res);
      return;
    }
    const data = await download.bytes();
    if (range === undefined) {
      res.send(data);
    } else {
      res.send(`${data} (${data.length} of ${download.size} bytes)\n`);
    }
  } catch (err) {
    if (err instanceof InvalidArgument) {
      res.status(400).send(`bad range: ${err.message}\n`);
      return;
    }
    res.status(404).send(`${req.params.name} not found\n`);
  }
});

// Encore's local run sets ENCORE_LISTEN_ADDR to the "host:port" the service
// should bind to. Fall back to PORT (or 3000) when started standalone.
const addr = process.env.ENCORE_LISTEN_ADDR;
const server = createServer(instrumentHTTP(app));
if (addr) {
  const sep = addr.lastIndexOf(":");
  const host = addr.slice(0, sep);
  const port = Number(addr.slice(sep + 1));
  server.listen(port, host, () => {
    console.log(`express-hello-world listening on ${addr}`);
  });
} else {
  const port = Number(process.env.PORT ?? 3000);
  server.listen(port, () => {
    console.log(`express-hello-world listening on http://localhost:${port}`);
  });
}

// On shutdown, finish the requests in flight before Encore flushes telemetry.
onShutdown(() => new Promise<void>((resolve) => server.close(() => resolve())));
