// The app's one service: two buckets, a database and a Redis database, each
// used beyond plain reads and writes.
import { onShutdown } from "@encore.dev/sdk/shutdown";
import { Bucket, ObjectNotFound, PreconditionFailed } from "@encore.dev/sdk/storage/objects";
import { Database, DatabaseError, ErrorCode } from "@encore.dev/sdk/storage/postgres";
import { Database as RedisDatabase } from "@encore.dev/sdk/storage/redis";
import express, { type NextFunction, type Request, type Response } from "express";

const files = new Bucket("files", { versioned: true });
const publicFiles = new Bucket("public-files", { public: true });

const db = new Database("storage", { migrations: "./migrations" });

const cache = new RedisDatabase("cache");

const app = express();

// Bodies are taken as they were sent, whatever their content type.
const raw = express.raw({ type: "*/*" });

// An object's name is the rest of the path, slashes and all.
const objectName = (req: Request) => (req.params.name as unknown as string[]).join("/");

// Objects

app.get("/objects", async (req, res) => {
  const objects = [];
  for await (const entry of files.list({ prefix: String(req.query.prefix ?? "") })) {
    objects.push({ name: entry.name, size: entry.size });
  }
  objects.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
  res.json({ objects });
});

app.get("/objects/*name/exists", async (req, res) => {
  res.json({ exists: await files.exists(objectName(req)) });
});

app.get("/objects/*name/signed-download", async (req, res) => {
  const { url } = await files.signedDownloadUrl(objectName(req));
  res.json({ content: await (await fetch(url)).text() });
});

app.post("/objects/*name/signed-upload", raw, async (req, res) => {
  const name = objectName(req);
  const { url } = await files.signedUploadUrl(name);
  const put = await fetch(url, { method: "PUT", body: req.body as Buffer });
  if (!put.ok) {
    throw new Error(`signed upload: ${put.status} ${await put.text()}`);
  }
  const download = await files.download(name);
  res.json({ content: (await download.bytes()).toString() });
});

app.post("/objects/*name/replace", raw, async (req, res) => {
  const name = objectName(req);
  const { etag, version } = await files.attrs(name);
  await files.uploadIfMatch(name, req.body as Buffer, { etag, version });
  res.json({ replaced: true });
});

// Changes the object between reading its attributes and the conditional
// upload, which then fails.
app.post("/objects/*name/replace-stale", raw, async (req, res) => {
  const name = objectName(req);
  const { etag, version } = await files.attrs(name);
  await files.upload(name, Buffer.from("changed"));
  await files.uploadIfMatch(name, req.body as Buffer, { etag, version });
  res.json({ replaced: true });
});

// Streams partial 10 000 times to the object, more than an upload holds
// before it sends, then errors, which aborts the upload and leaves the object
// as it was.
app.post("/objects/*name/aborted-upload", async (req, res) => {
  const aborted = new Error("aborted on purpose");
  async function* body() {
    yield Buffer.from("partial".repeat(10_000));
    throw aborted;
  }
  try {
    await files.uploadStream(objectName(req), body());
  } catch (err) {
    if (err !== aborted) {
      throw err;
    }
    res.json({ aborted: true });
    return;
  }
  throw new Error("the aborted upload succeeded");
});

// Uploads each byte value once, 0 to 255, and reads it back.
app.post("/objects/*name/every-byte", async (req, res) => {
  const name = objectName(req);
  const content = Buffer.from(Array.from({ length: 256 }, (_, i) => i));
  await files.upload(name, content);
  await readBack(res, name, content);
});

// Streams 9 MiB and 17 bytes to the object, 64 KiB at a time, more than one
// part of an upload made in parts (8 MiB each, on S3), and reads it back.
// Byte i is i % 251, so that no part repeats another.
app.post("/objects/*name/large", async (req, res) => {
  const name = objectName(req);
  const content = Buffer.alloc(9 * 1024 * 1024 + 17);
  for (let i = 0; i < content.length; i++) {
    content[i] = i % 251;
  }
  async function* body() {
    for (let i = 0; i < content.length; i += 64 * 1024) {
      yield content.subarray(i, i + 64 * 1024);
    }
  }
  await files.uploadStream(name, body());
  await readBack(res, name, content);
});

// Downloads the object, and answers its size and whether it holds content.
async function readBack(res: Response, name: string, content: Buffer) {
  const got = await (await files.download(name)).bytes();
  res.json({ size: got.length, same: got.equals(content) });
}

app.put("/objects/*name", raw, async (req, res) => {
  const name = objectName(req);
  await files.upload(name, req.body as Buffer, {
    contentType: req.get("content-type"),
    preconditions: req.query.if_not_exists === "true" ? { notExists: true } : undefined
  });
  const attrs = await files.attrs(name);
  res.json({
    name: attrs.name,
    size: attrs.size,
    content_type: attrs.contentType,
    etag: attrs.etag,
    version: attrs.version
  });
});

app.get("/objects/*name", async (req, res) => {
  const download = await files.download(objectName(req));
  res.send(await download.bytes());
});

app.delete("/objects/*name", async (req, res) => {
  const name = objectName(req);
  const { etag, version } = await files.attrs(name);
  await files.removeIfMatch(name, { etag, version });
  res.json({ removed: name });
});

app.post("/versions/:name", async (req, res) => {
  const name = req.params.name;
  const { version } = await files.upload(name, Buffer.from("first"));
  await files.upload(name, Buffer.from("second"));
  res.json({
    current: (await (await files.download(name)).bytes()).toString(),
    first: (await (await files.download(name, { version })).bytes()).toString()
  });
});

app.post("/public/:name", raw, async (req, res) => {
  await publicFiles.upload(req.params.name, req.body as Buffer);
  const got = await fetch(publicFiles.publicUrl(req.params.name));
  res.json({ content: await got.text() });
});

// Postgres

app.post("/items/:name/commit", async (req, res) => {
  const tx = await db.begin();
  await tx.exec`INSERT INTO items (name) VALUES (${`${req.params.name}-1`})`;
  await tx.exec`INSERT INTO items (name) VALUES (${`${req.params.name}-2`})`;
  await tx.commit();
  res.json({ committed: 2 });
});

app.post("/items/:name/rollback", async (req, res) => {
  const tx = await db.begin();
  await tx.exec`INSERT INTO items (name) VALUES (${req.params.name})`;
  await tx.rollback();
  res.json({ rolled_back: true });
});

app.post("/items/:name/read-only", async (req, res) => {
  try {
    await db.read().exec`INSERT INTO items (name) VALUES (${req.params.name})`;
  } catch (err) {
    if (err instanceof DatabaseError) {
      res.json({ code: err.code });
      return;
    }
    throw err;
  }
  throw new Error("a write through a read handle succeeded");
});

app.post("/items/:name", async (req, res) => {
  try {
    await db.exec`INSERT INTO items (name) VALUES (${req.params.name})`;
  } catch (err) {
    if (err instanceof DatabaseError && err.code === ErrorCode.UniqueViolation) {
      res.status(409).json({ error: "already exists" });
      return;
    }
    throw err;
  }
  res.json({ added: req.params.name });
});

app.get("/items/:name", async (req, res) => {
  const row = await db.queryRow`SELECT name FROM items WHERE name = ${req.params.name}`;
  if (!row) {
    res.status(404).json({ error: "item not found" });
    return;
  }
  res.json({ name: row.name });
});

// Redis

app.post("/redis/string", async (_req, res) => {
  await cache.string.set("s", "hello");
  res.json({
    value: await cache.string.get("s").text(),
    missing: await cache.string.get("missing-key").text()
  });
});

app.post("/redis/set-nx", async (_req, res) => {
  const first = await cache.string.setNx("nx", "1");
  const second = await cache.string.setNx("nx", "2");
  res.json({ first, second });
});

app.post("/redis/ttl", async (_req, res) => {
  await cache.string.setEx("t", "v", 100);
  await cache.string.set("p", "v");
  const ttl = await cache.generic.ttl("t");
  res.json({
    expiring: ttl >= 1 && ttl <= 100,
    persistent: await cache.generic.ttl("p"),
    missing: await cache.generic.ttl("missing-key")
  });
});

app.post("/redis/list", async (_req, res) => {
  await cache.list.lpush("l", "a", "b", "c");
  res.json({ list: await cache.list.lrange("l", 0, -1).texts() });
});

app.post("/redis/hash", async (_req, res) => {
  await cache.hash.hset("h", "f1", "v1");
  await cache.hash.hset("h", "f2", "v2");
  res.json({ hash: await cache.hash.hgetall("h").textMap() });
});

app.post("/redis/set", async (_req, res) => {
  await cache.set.sadd("st", "x", "y", "x");
  res.json({
    members: await cache.set.scard("st"),
    has_x: await cache.set.sismember("st", "x"),
    has_z: await cache.set.sismember("st", "z")
  });
});

app.post("/redis/sorted-set", async (_req, res) => {
  await cache.sortedSet.zadd("z", "a", 2);
  await cache.sortedSet.zadd("z", "b", 1);
  await cache.sortedSet.zadd("z", "c", 3);
  res.json({
    ranked: await cache.sortedSet.zrange("z", 0, -1).texts(),
    score_of_a: await cache.sortedSet.zscore("z", "a")
  });
});

app.post("/redis/transaction", async (_req, res) => {
  const tx = cache.transaction();
  tx.string.incr("tx", 1);
  tx.string.incr("tx", 2);
  const replies = await tx.exec();
  res.json({ results: replies.map((reply) => reply.number()) });
});

// A missing object is a 404, and a failed precondition a 412.
app.use((err: unknown, _req: Request, res: Response, next: NextFunction) => {
  if (err instanceof ObjectNotFound) {
    res.status(404).json({ error: "object not found" });
  } else if (err instanceof PreconditionFailed) {
    res.status(412).json({ error: "precondition failed" });
  } else {
    next(err);
  }
});

// Encore's local run sets ENCORE_LISTEN_ADDR to the "host:port" to bind;
// standalone, port 3000.
const addr = process.env.ENCORE_LISTEN_ADDR ?? "127.0.0.1:3000";
const sep = addr.lastIndexOf(":");
const server = app.listen(Number(addr.slice(sep + 1)), addr.slice(0, sep));

// On shutdown, finish the requests in flight.
onShutdown(() => new Promise<void>((resolve) => server.close(() => resolve())));
