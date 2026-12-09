// The app's exposed service: a database, a bucket, a topic with a
// subscription, a cache, and a call to greeter.
import { start } from "@encore.dev/sdk";
import { Subscription, Topic } from "@encore.dev/sdk/pubsub";
import { serviceClient } from "@encore.dev/sdk/clients";
import { onShutdown, started } from "@encore.dev/sdk/shutdown";
import { Bucket } from "@encore.dev/sdk/storage/objects";
import { Database } from "@encore.dev/sdk/storage/postgres";
import { Database as RedisDatabase } from "@encore.dev/sdk/storage/redis";
import express from "express";

const db = new Database("basics", { migrations: "./migrations" });

const files = new Bucket("files");

interface Event {
  id: string;
}

const events = new Topic<Event>("events");

// Records each event it is delivered; at least once, so a redelivery is a
// no-op.
new Subscription(events, "record-events", {
  handler: async (msg) => {
    await db.exec`INSERT INTO events (id) VALUES (${msg.data.id}) ON CONFLICT DO NOTHING`;
  }
});

const cache = new RedisDatabase("cache");

const greeter = serviceClient("greeter");

const app = express();

app.post("/users/:name", async (req, res) => {
  await db.exec`INSERT INTO users (name) VALUES (${req.params.name})`;
  res.json({ added: req.params.name });
});

app.get("/users/:name", async (req, res) => {
  const row = await db.queryRow`SELECT name FROM users WHERE name = ${req.params.name}`;
  if (!row) {
    res.status(404).json({ error: "user not found" });
    return;
  }
  res.json({ name: row.name });
});

// The body is stored as it was sent, whatever its content type.
app.put("/files/:name", express.raw({ type: "*/*" }), async (req, res) => {
  const attrs = await files.upload(req.params.name, req.body as Buffer);
  res.json({ name: req.params.name, size: attrs.size });
});

app.get("/files/:name", async (req, res) => {
  const download = await files.download(req.params.name);
  res.send(await download.bytes());
});

app.post("/events/:id", async (req, res) => {
  await events.publish({ id: req.params.id });
  res.json({ published: req.params.id });
});

app.get("/events/:id", async (req, res) => {
  const row = await db.queryRow`SELECT id FROM events WHERE id = ${req.params.id}`;
  if (!row) {
    res.status(404).json({ error: "event not received" });
    return;
  }
  res.json({ received: row.id });
});

app.post("/counter", async (_req, res) => {
  res.json({ count: await cache.string.incr("counter", 1) });
});

// Answers what greeter answers.
app.get("/greetings/:name", async (req, res) => {
  const greeting = await greeter.fetch(`/greet/${encodeURIComponent(req.params.name)}`);
  res
    .status(greeting.status)
    .type(greeting.headers.get("content-type") ?? "text/plain")
    .send(Buffer.from(await greeting.arrayBuffer()));
});

// Holds its request until the service is asked to stop: records in the cache
// that it began, then answers once the shutdown has begun, or after ten
// minutes, saying which.
app.post("/slow/:id", async (req, res) => {
  await cache.string.set(`slow:${req.params.id}`, "started");
  let timer: ReturnType<typeof setTimeout> | undefined;
  const stopping = await Promise.race([
    started().then(() => true),
    new Promise<boolean>((resolve) => {
      timer = setTimeout(() => resolve(false), 10 * 60 * 1000);
    })
  ]);
  clearTimeout(timer);
  res.json({ slow: req.params.id, stopping });
});

// Says whether /slow began the request.
app.get("/slow/:id", async (req, res) => {
  if ((await cache.string.get(`slow:${req.params.id}`).text()) === null) {
    res.status(404).json({ error: "not started" });
    return;
  }
  res.json({ started: true });
});

// Starts the subscriptions; the app serves HTTP itself.
await start();

// Encore's local run sets ENCORE_LISTEN_ADDR to the "host:port" to bind;
// standalone, port 3000.
const addr = process.env.ENCORE_LISTEN_ADDR ?? "127.0.0.1:3000";
const sep = addr.lastIndexOf(":");
const server = app.listen(Number(addr.slice(sep + 1)), addr.slice(0, sep));

// On shutdown, finish the requests in flight.
onShutdown(() => new Promise<void>((resolve) => server.close(() => resolve())));
