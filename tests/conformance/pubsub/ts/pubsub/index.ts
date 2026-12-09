// The app's one service: four topics, each with a subscription that records
// what it is delivered, or forwards it.
import { start } from "@encore.dev/sdk";
import { OrderedTopic, Subscription, Topic } from "@encore.dev/sdk/pubsub";
import { onShutdown } from "@encore.dev/sdk/shutdown";
import { Database } from "@encore.dev/sdk/storage/postgres";
import express from "express";

const db = new Database("pubsub", { migrations: "./migrations" });

interface Event {
  id: string;
}

interface Numbered {
  n: number;
}

// Its field is named as it is on the wire: a TypeScript message's fields
// can't be renamed.
interface Order {
  order_id: string;
}

// Its text and tags are what a message's strings may hold beyond plain
// ASCII: see NOTE_TEXT and NOTE_TAGS.
interface Note {
  id: string;
  text: string;
  tags: Record<string, string>;
}

// Non-ASCII letters, a character outside the Basic Multilingual Plane,
// quotes, a backslash, a newline, a tab and a line separator (U+2028), each
// of which JSON escapes or a language may.
const NOTE_TEXT = "ünïcödé 中文 🎉 \"quoted\" back\\slash\nnew line\ttab\u2028end";

// Keys that are the names of JavaScript's Object.prototype and two of its
// members, each an own property here, as JSON.parse makes them.
const NOTE_TAGS: Record<string, string> = JSON.parse(
  '{"__proto__": "p", "constructor": "c", "toString": "t"}'
);

const events = new Topic<Event>("events");
const flaky = new Topic<Event>("flaky");
const ordered = new OrderedTopic<Numbered>("ordered");
const chain = new Topic<Event>("chain");
const orders = new Topic<Order>("orders");
const notes = new Topic<Note>("notes");

// Delivery is at least once, so each subscription's insert ignores a row
// that is already there.

// Records each event with its attribute `kind`, null when it has none.
new Subscription(events, "record-events", {
  handler: async (msg) => {
    const kind = msg.attributes.kind ?? null;
    await db.exec`INSERT INTO events (id, kind) VALUES (${msg.data.id}, ${kind}) ON CONFLICT DO NOTHING`;
  }
});

// Fails the first two deliveries, and records the attempt of the third.
new Subscription(flaky, "flaky-handler", {
  handler: async (msg) => {
    if (msg.deliveryAttempt < 3) {
      throw new Error(`failing delivery attempt ${msg.deliveryAttempt}`);
    }
    await db.exec`INSERT INTO flaky (id, attempt) VALUES (${msg.data.id}, ${msg.deliveryAttempt}) ON CONFLICT DO NOTHING`;
  },
  retryPolicy: { minBackoff: "1s", maxBackoff: "1s", maxAttempts: 5 }
});

// Fails the first delivery of 2, which holds back 3 to 5 until it is retried.
new Subscription(ordered, "record-ordered", {
  handler: async (msg) => {
    if (msg.data.n === 2 && msg.deliveryAttempt === 1) {
      throw new Error("failing the first delivery of 2");
    }
    await db.exec`INSERT INTO ordered (n) VALUES (${msg.data.n}) ON CONFLICT DO NOTHING`;
  },
  retryPolicy: { minBackoff: "1s", maxBackoff: "1s", maxAttempts: 5 }
});

// Forwards each message to `events`, with the attribute `kind`.
new Subscription(chain, "forward", {
  handler: async (msg) => {
    await events.publish({ id: `${msg.data.id}-forwarded` }, { kind: "forwarded" });
  }
});

// Records each order by its ID.
new Subscription(orders, "record-orders", {
  handler: async (msg) => {
    await db.exec`INSERT INTO orders (id) VALUES (${msg.data.order_id}) ON CONFLICT DO NOTHING`;
  }
});

// Records each note as it was delivered.
new Subscription(notes, "record-notes", {
  handler: async (msg) => {
    await db.exec`INSERT INTO notes (id, text, tags) VALUES (${msg.data.id}, ${msg.data.text}, ${JSON.stringify(msg.data.tags)}::text::jsonb) ON CONFLICT DO NOTHING`;
  }
});

const app = express();

app.post("/events/:id", async (req, res) => {
  const kind = req.query.kind;
  const id = await events.publish(
    { id: req.params.id },
    typeof kind === "string" ? { kind } : undefined
  );
  res.json({ published: req.params.id, has_message_id: id !== "" });
});

app.get("/events/:id", async (req, res) => {
  const row = await db.queryRow`SELECT id, kind FROM events WHERE id = ${req.params.id}`;
  if (!row) {
    res.status(404).json({ error: "not received" });
    return;
  }
  res.json({ id: row.id, kind: row.kind });
});

app.post("/flaky/:id", async (req, res) => {
  await flaky.publish({ id: req.params.id });
  res.json({ published: req.params.id });
});

app.get("/flaky/:id", async (req, res) => {
  const row = await db.queryRow`SELECT id, attempt FROM flaky WHERE id = ${req.params.id}`;
  if (!row) {
    res.status(404).json({ error: "not received" });
    return;
  }
  res.json({ id: row.id, attempt: row.attempt });
});

// One after the other, so they are published in order.
app.post("/ordered", async (_req, res) => {
  for (let n = 1; n <= 5; n++) {
    await ordered.publish({ n }, "k");
  }
  res.json({ published: 5 });
});

app.get("/ordered", async (_req, res) => {
  const rows = await db.queryAll<{ n: number }>`SELECT n FROM ordered ORDER BY seq`;
  if (rows.length < 5) {
    res.status(404).json({ error: "not received" });
    return;
  }
  res.json({ order: rows.map((row) => row.n) });
});

app.post("/chain/:id", async (req, res) => {
  await chain.publish({ id: req.params.id });
  res.json({ published: req.params.id });
});

app.post("/orders/:id", async (req, res) => {
  await orders.publish({ order_id: req.params.id });
  res.json({ published: req.params.id });
});

app.get("/orders/:id", async (req, res) => {
  const row = await db.queryRow`SELECT id FROM orders WHERE id = ${req.params.id}`;
  if (!row) {
    res.status(404).json({ error: "not received" });
    return;
  }
  res.json({ order_id: row.id });
});

app.post("/notes/:id", async (req, res) => {
  await notes.publish({ id: req.params.id, text: NOTE_TEXT, tags: NOTE_TAGS });
  res.json({ published: req.params.id });
});

app.get("/notes/:id", async (req, res) => {
  const row = await db.queryRow`SELECT id, text, tags::text AS tags FROM notes WHERE id = ${req.params.id}`;
  if (!row) {
    res.status(404).json({ error: "not received" });
    return;
  }
  res.json({ id: row.id, text: row.text, tags: JSON.parse(row.tags) });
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
