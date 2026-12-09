// The TypeScript member of the multi-language multi-service example. One of four
// services (Go, Python, Rust, TypeScript) that form a single Encore app; the
// local run orchestrator discovers all four from their encore.service.json
// files and runs each in its own process, side by side. This service uses the
// Encore Infra SDK (@encore.dev/sdk) to read a greeting from its own provisioned SQL
// database. It is the app's public front, exposed through the gateway at `/`:
// `GET /greetings` calls the other three services, which stay internal.
import log from "@encore.dev/sdk/log";
import { CounterGroup } from "@encore.dev/sdk/metrics";
import { onShutdown } from "@encore.dev/sdk/shutdown";
import { fetch } from "@encore.dev/sdk/clients";
import { service } from "@encore.dev/sdk/env";
import { Database } from "@encore.dev/sdk/storage/postgres";
import { span } from "@encore.dev/sdk/tracing";
import { instrumentHTTP } from "@encore.dev/sdk/tracing/node";
import express from "express";
import { createServer } from "node:http";

// db is this service's database. Encore's static analysis discovers the
// declaration, provisions it, and applies the migrations in ./migrations before
// the service starts. Each service in this app owns a distinctly-named database
// so the four run side by side without colliding.
const db = new Database("typescript_db", { migrations: "./migrations" });

const greetingsLog = log.withName("greetings");

interface Greeting {
  /** Whether it was read from the database, rather than the default. */
  seeded: boolean;
}

/** Greetings served, by whether they were seeded. */
const greetings = new CounterGroup<Greeting>("greetings", {
  unit: "{greeting}"
});

interface Served {
  /** "database" or "default". */
  source: string;
}

/** Greetings served by every service. Declared here alone: the other
 * services bind it by name. */
const served = new CounterGroup<Served>("greetings.served", {
  scope: "shared",
  unit: "{greeting}"
});

const router = express.Router();

/** The greeting seeded into this service's database. */
async function greeting(): Promise<string> {
  const row = await span("load greeting", () =>
    db.queryRow`SELECT message FROM greetings ORDER BY id DESC LIMIT 1`
  );
  greetings.with({ seeded: row !== null }).increment();
  served.with({ source: row ? "database" : "default" }).increment();
  return row?.message ?? "Hello from the TypeScript service!";
}

/** Which service answered, touching no infrastructure. */
function whoami(): string {
  return `service=${process.env.ENCORE_SERVICE ?? "typescript"} lang=typescript`;
}

// GET / returns the greeting seeded into this service's database.
router.get("/", async (_req, res) => {
  res.send(`${await greeting()}\n`);
});

// GET /whoami is a liveness probe.
router.get("/whoami", (_req, res) => {
  res.send(`${whoami()}\n`);
});

interface ServiceView {
  greeting: string;
  whoami: string;
}

// GET /greetings collects every service's greeting and whoami line, so one
// trace spans all four languages.
router.get("/greetings", async (_req, res) => {
  // Each service is looked up by its name, written out: that is how Encore
  // knows this service depends on the other three.
  const bases = {
    go: service("go").url,
    python: service("python").url,
    rust: service("rust").url
  };
  const names = Object.keys(bases) as (keyof typeof bases)[];
  greetingsLog.info("collecting greetings", { services: [...names] });
  const [views, own] = await Promise.all([
    Promise.all(names.map((name) => viewOf(name, bases[name]))),
    greeting()
  ]);
  res.json({
    ...Object.fromEntries(names.map((name, i) => [name, views[i]])),
    typescript: { greeting: own, whoami: whoami() }
  });
});

/** Another service's `GET /` and `GET /whoami`, at its base URL `base`. */
async function viewOf(service: string, base: string): Promise<ServiceView> {
  const [greeting, whoami] = await Promise.all([
    get(service, base, ""),
    get(service, base, "whoami")
  ]);
  return { greeting, whoami };
}

/** `GET /<path>` of another service as one line of text. Python's FastAPI answers
 * JSON (`{"message": ...}` or `{"service": ..., "lang": ...}`); Go and Rust
 * answer plain text. */
async function get(service: string, base: string, path: string): Promise<string> {
  const res = await fetch(`${base}/${path}`);
  if (!res.ok) throw new Error(`${service}/${path}: ${res.status} ${res.statusText}`);
  if (!res.headers.get("content-type")?.includes("json")) {
    return (await res.text()).trim();
  }
  const body = (await res.json()) as Record<string, string>;
  return body.message ?? Object.entries(body).map(([k, v]) => `${k}=${v}`).join(" ");
}

const app = express();

app.use("/", router);

// Encore's local run sets ENCORE_LISTEN_ADDR to the "host:port" the service
// should bind to. Fall back to PORT (or 3000) when started standalone.
const addr = process.env.ENCORE_LISTEN_ADDR;
const server = createServer(instrumentHTTP(app));
if (addr) {
  const sep = addr.lastIndexOf(":");
  const host = addr.slice(0, sep);
  const port = Number(addr.slice(sep + 1));
  server.listen(port, host, () => {
    console.log(`typescript service listening on ${addr}`);
  });
} else {
  const port = Number(process.env.PORT ?? 3000);
  server.listen(port, () => {
    console.log(`typescript service listening on http://localhost:${port}`);
  });
}

// On shutdown, finish the requests in flight before Encore flushes telemetry.
onShutdown(() => new Promise<void>((resolve) => server.close(() => resolve())));
