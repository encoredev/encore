// Run with node --test views.test.mjs. Use the real postMessage bridge so the
// host can drop, reorder or reject individual requests by their JSON-RPC id.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { setImmediate } from "node:timers/promises";
import { runInNewContext } from "node:vm";

const read = (file) => readFileSync(new URL(file, import.meta.url), "utf8");
const bridge = read("../../../../../../pkg/mcpapps/bridge.js");
const app = "/project";
const result = (structuredContent) => ({ structuredContent });
const saved = { isError: false, content: [{ type: "text", text: "Saved." }] };
const refused = { isError: true, content: [{ type: "text", text: "offline" }] };

async function view(name, args, data) {
  const page = read(name + ".html");
  const elements = {},
    events = {},
    calls = [],
    timers = new Set();
  function element(id, dataset = {}) {
    const classes = new Set();
    if (page.includes(`id="${id}" class="hidden"`)) classes.add("hidden");
    return (elements[id] ??= {
      dataset,
      focus() {},
      replaceChildren() {
        this.rows = [];
      },
      insertRow() {
        const row = element(`row-${this.rows.length}`);
        row.cells = [];
        this.rows.push(row);
        return row;
      },
      insertCell() {
        const cell = { prepend() {} };
        this.cells.push(cell);
        return cell;
      },
      classList: {
        add: (c) => classes.add(c),
        remove: (c) => classes.delete(c),
        toggle: (c, on) => (on ? classes.add(c) : classes.delete(c)),
        contains: (c) => classes.has(c)
      },
      addEventListener(type, fn) {
        this[type] = fn;
      },
      querySelector: (selector) =>
        selector === ".form" && elements.list.innerHTML.includes('class="form"')
          ? element("form", { i: "0" })
          : null,
      querySelectorAll(selector) {
        if (selector === "a[data-trace]")
          return Array.from(
            this.innerHTML.matchAll(/data-trace="([^"]+)"/g),
            ([, trace]) => element(trace, { trace })
          );
        if (selector === "tbody tr") return [element("row", { i: "0" })];
        if (selector === "button[data-set]")
          return [
            element("first", { set: "0" }),
            element("second", { set: "1" })
          ];
        return [];
      }
    });
  }
  const parent = {
    postMessage: (msg) => {
      if (msg.id !== undefined && msg.method) calls.push(structuredClone(msg));
    }
  };
  const send = (msg) =>
    events.message({
      source: parent,
      data: structuredClone({ jsonrpc: "2.0", ...msg })
    });
  const notify = (method, params) =>
    send({ method: "ui/notifications/" + method, params });
  const reply = async (call, result, error) => {
    send({ id: call.id, result, error });
    await setImmediate();
  };
  runInNewContext(
    bridge + "\n" + page.match(/<script>([\s\S]*?)<\/script>/)[1],
    {
      window: {
        parent,
        addEventListener(type, fn) {
          events[type] = fn;
        }
      },
      document: {
        body: {},
        createElement: () => ({}),
        getElementById: element,
        querySelector: () => ({ clientWidth: 500 })
      },
      ResizeObserver: class {
        observe() {}
        disconnect() {}
      },
      setTimeout(fn) {
        timers.add(fn);
        return fn;
      },
      clearTimeout(fn) {
        timers.delete(fn);
      }
    }
  );
  await reply(calls.shift(), {});
  notify("tool-input", { arguments: args });
  notify("tool-result", result(data));
  return {
    elements,
    calls,
    timers,
    reply,
    notify,
    teardown: () => send({ method: "ui/resource-teardown", id: 100 }),
    async timeout() {
      assert.equal(timers.size, 1);
      const [fn] = timers;
      timers.delete(fn);
      fn();
      await setImmediate();
    }
  };
}

const input = { app, test_session: true };
const traces = {
  traces: [
    {
      trace_id: "abc",
      root: "Orders",
      started: "2025-01-03T10:00:00Z",
      spans: 1
    }
  ],
  next: "older"
};
const metrics = {
  start: "2025-01-03T10:00:00Z",
  step_ms: 15000,
  metrics: [{ name: "hits", services: ["api"] }]
};
const metric = { start: metrics.start, series: [] };

test("a trace keeps its session and Back supersedes a pending detail", async () => {
  const { elements: e, calls, reply } = await view("trace", input, traces);
  e["trace-rows"].rows[0].click();
  assert.deepEqual(calls[0].params, {
    name: "traces_get",
    arguments: { ...input, trace_id: "abc" }
  });
  assert.equal(e.back.classList.contains("hidden"), false);
  e.back.click();
  await reply(calls[0], result({ trace_id: "abc", spans: [] }));
  assert.equal(e.traces.classList.contains("hidden"), false);
  assert.equal(
    e["trace-rows"].rows[0].cells[4].textContent,
    new Date(traces.traces[0].started).toLocaleString()
  );
});

test("trace list values remain literal text even in a malformed host reply", async () => {
  const root = "<b>Orders</b>",
    service = "<i>shop</i>",
    spans = "<b>count</b>";
  const { elements } = await view("trace", input, {
    traces: [{ ...traces.traces[0], root, service, spans }]
  });
  const { cells } = elements["trace-rows"].rows[0];
  assert.equal(cells[0].textContent, root);
  assert.equal(cells[1].textContent, service);
  assert.equal(cells[3].textContent, spans);
});

// A span of a request, as `traces_get` answers with it.
const span = (name, kind, attributes, ...children) => ({
  name,
  kind,
  attributes,
  children,
  start_ms: 0,
  duration_ms: 1,
  self_ms: 0,
  status: "unset"
});
const target = { "encore.target.service.name": "web" };
const labels = (html) =>
  [...html.matchAll(/<span class="label">([^<]*)<\/span>/g)]
    .map(([, label]) => label)
    .slice(1);

test("the trace list shows the path requested in place of its route", async () => {
  for (const [root, path, shown] of [
    ["POST /{*rest}", "/journal", "POST /journal"],
    ["GET /orders/{id}", "/orders/7", "GET /orders/7"],
    ["GET /orders/:id", "/orders/7", "GET /orders/7"],
    ["GET /files/{rest...}", "/files/a/b", "GET /files/a/b"],
    ["GET", "/missing", "GET /missing"],
    // The service saw another path than the one requested of the gateway.
    ["POST /api/{*rest}", "/journal", "POST /api/{*rest}"],
    ["GET /orders/{id}", "/orders/7/items", "GET /orders/{id}"],
    ["GET /orders/{id}", undefined, "GET /orders/{id}"],
    ["orders.Orders/Get", "/orders.Orders/Get", "orders.Orders/Get"]
  ]) {
    const { elements } = await view("trace", input, {
      traces: [{ ...traces.traces[0], root, path }]
    });
    assert.equal(elements["trace-rows"].rows[0].cells[0].textContent, shown);
  }
});

test("a gateway's spans show the path its target service recorded", async () => {
  const name = "POST /{*rest}";
  const relayed = { ...target, "url.path": "/{*rest}" };
  const { elements } = await view("trace", input, {
    trace_id: "abc",
    spans: [
      span(
        name,
        "server",
        relayed,
        span(
          name,
          "client",
          { ...target, "url.full": "http://127.0.0.1:1/{*rest}" },
          span(
            name,
            "server",
            { ...target, "url.path": "/journal" },
            span(
              name,
              "client",
              { ...target, "url.full": "http://127.0.0.1:2/journal?a=b" },
              span(
                name,
                "server",
                { "url.path": "/journal" },
                span("INSERT visits", "client", {
                  "db.system.name": "postgresql"
                })
              )
            )
          )
        )
      )
    ]
  });
  assert.equal(elements.title.textContent, "POST /journal");
  assert.deepEqual(labels(elements.trace.innerHTML), [
    ...Array(5).fill("POST /journal"),
    "INSERT visits"
  ]);
});

test("a path withheld as sensitive is not taken from another request", async () => {
  const name = "GET /{*rest}";
  const withheld = { ...target, "url.path": "/{*rest}" };
  const { elements } = await view("trace", input, {
    trace_id: "abc",
    spans: [
      span(
        name,
        "server",
        withheld,
        span(
          name,
          "server",
          { "url.path": "/{*rest}" },
          span(name, "client", { "url.full": "https://example.com/other" })
        )
      )
    ]
  });
  assert.deepEqual(labels(elements.trace.innerHTML), [
    name,
    name,
    "GET /other"
  ]);
});

test("a requested path is never markup", async () => {
  const path = "/<img src=x>";
  const { elements: e } = await view("trace", input, {
    trace_id: "abc",
    spans: [span("GET /{*rest}", "server", { "url.path": path })]
  });
  assert.equal(e.title.textContent, `GET ${path}`);
  assert.doesNotMatch(e.trace.innerHTML, /<img/);
});

test("older traces can time out, go Back, and refresh the original filtered list", async () => {
  const args = { ...input, errors: true, limit: 10 };
  const {
    elements: e,
    calls,
    reply,
    timeout
  } = await view("trace", args, traces);
  e.older.click();
  assert.deepEqual(calls[0].params.arguments, { ...args, before: "older" });
  await timeout();
  assert.match(e.status.textContent, /response/i);
  e.back.click();
  e.refresh.click();
  assert.deepEqual(calls[1].params, { name: "traces_list", arguments: args });
  await reply(calls[1], result({ traces: [] }));
  await reply(calls[0], result(traces));
  assert.match(e.status.textContent, /No stored trace/);
});

test("metric drill-down and refresh keep the service, window and session", async () => {
  const args = { ...input, since: "30s" };
  const { elements: e, calls, reply } = await view("metrics", args, metrics);
  e.row.click();
  const get = {
    name: "metrics_get",
    arguments: { ...args, name: "hits", attributes: { "service.name": "api" } }
  };
  assert.deepEqual(calls[0].params, get);
  await reply(calls[0], refused);
  assert.equal(e.back.classList.contains("hidden"), false);
  e.back.click();
  e.row.click();
  await reply(calls[1], result(metric));
  e.refresh.click();
  assert.deepEqual(calls[2].params, get);
  await reply(calls[2], result(metric));
  e.back.click();
  e.refresh.click();
  assert.deepEqual(calls[3].params, { name: "metrics_list", arguments: args });
  await reply(calls[3], result({ ...metrics, metrics: [] }));
  assert.match(e.status.textContent, /no metrics/i);
});

test("the last exemplar wins even when the previous request fails late", async () => {
  const series = ["one", "two"].map((id) => ({
    attributes: {},
    stats: { exemplar_trace_id: id },
    trend: [1]
  }));
  const {
    elements: e,
    calls,
    reply
  } = await view(
    "metrics",
    { ...input, name: "hits" },
    { ...metric, step_ms: 1000, series }
  );
  e.one.click({ preventDefault() {} });
  e.two.click({ preventDefault() {} });
  await reply(calls[1], result({ trace_id: "two", spans: [] }));
  await reply(calls[0], undefined, { message: "offline" });
  assert.match(e.exemplar.innerHTML, /Trace two/);
  assert.equal(calls[1].params.arguments.test_session, true);
});

const secrets = {
  app,
  secrets: [
    { name: "Token", service: "api" },
    { name: "Token", service: "web" }
  ]
};
async function saving() {
  const v = await view("secrets", { app }, secrets);
  v.elements.first.click();
  v.elements.value.value = "private";
  v.elements.save.click();
  return v;
}

test("a failed reread never turns a confirmed save into a failed write", async () => {
  const { elements: e, calls, reply } = await saving();
  await reply(calls[0], saved);
  assert.equal(calls[2].params.name, "secrets_list");
  assert.doesNotMatch(JSON.stringify(calls.slice(1)), /private/);
  await reply(calls[2], undefined, { message: "offline" });
  assert.match(e.list.innerHTML, /Saved on this machine/);
  assert.match(e.summary.textContent, /1 not set/);
  assert.match(e.status.textContent, /refresh/i);
  e.refresh.click();
  assert.deepEqual(calls[3].params, {
    name: "secrets_list",
    arguments: { app }
  });
  await reply(calls[3], result({ app, secrets: [] }));
  assert.equal(e.summary.textContent, "");
  assert.equal(calls.filter((c) => c.params.name === "secrets_set").length, 1);
});

test("secret feedback follows the service, not the row index", async () => {
  const { elements: e, calls, reply } = await saving();
  await reply(calls[0], saved);
  await reply(
    calls[2],
    result({
      app,
      secrets: [secrets.secrets[1], { ...secrets.secrets[0], here: true }]
    })
  );
  assert.match(
    e.list.innerHTML,
    /service web[\s\S]*service api[\s\S]*Saved on this machine/
  );
});

test("lost secret write stays unconfirmed and is never replayed", async () => {
  const { elements: e, calls, reply, timeout } = await saving();
  await timeout();
  assert.match(e.list.innerHTML, /confirm/i);
  await reply(calls[0], saved);
  assert.equal(calls.length, 1);
});

const env = { app, view: "env", file: ".env.local", local: true, name: "PORT" };
test("a cancelled prompt cannot report a late save to the agent", async () => {
  const { elements: e, calls, reply, notify } = await view("ask", { app }, env);
  e.value.value = "private";
  e.save.click();
  notify("tool-cancelled", {});
  await reply(calls[0], saved);
  assert.equal(calls.length, 1);
  assert.equal(e.ask.classList.contains("hidden"), true);
});

test("unanswered config writes stay unconfirmed, without retries", async () => {
  const {
    elements: e,
    calls,
    timeout,
    reply
  } = await view(
    "ask",
    { app },
    {
      app,
      view: "config",
      config: "service",
      key: "service",
      layer: "user",
      path: "count",
      schema: { type: "integer" },
      now: 1
    }
  );
  e.value.value = "2";
  e.save.click();
  await timeout();
  assert.match(e.ask.innerHTML, /confirm/i);
  await reply(calls[0], saved);
  assert.equal(calls.length, 1);
});

test("teardown stops a secret save before it can notify or reread", async () => {
  const { calls, reply, teardown, timers } = await saving();
  teardown();
  assert.equal(timers.size, 0);
  await reply(calls[0], saved);
  assert.equal(calls.length, 1);
});

test("reopening a direct metric keeps its historical window until manual refresh", async () => {
  const args = {
    ...input,
    name: "latency",
    attributes: { route: "index" },
    step: "1m",
    since: "1h",
    group_by: []
  };
  const {
    elements: e,
    calls,
    reply,
    timers
  } = await view("metrics", args, metric);
  assert.equal(calls.length, 0);
  assert.equal(timers.size, 0);
  assert.match(e.total.textContent, /1h from .*2025/);
  e.refresh.click();
  assert.deepEqual(calls[0].params, { name: "metrics_get", arguments: args });
  await reply(calls[0], result({ ...metric, start: "2026-04-04T10:00:00Z" }));
  assert.match(e.total.textContent, /2026/);
  assert.equal(timers.size, 0);
});

test("secret refresh is blocked while editing or saving and recovers from a lost read", async () => {
  const { elements: e, calls, timeout, reply } = await saving();
  assert.equal(e.second.disabled, true);
  assert.equal(e.refresh.disabled, true);
  await reply(calls[0], saved);
  await timeout();
  assert.equal(e.refresh.disabled, false);
  assert.match(e.list.innerHTML, /Saved on this machine/);
  assert.match(e.status.textContent, /refresh/i);
  assert.equal(calls.length, 3);
  assert.equal(calls[2].params.name, "secrets_list");
});

test("a refreshed secret list reflects external changes without a write", async () => {
  const {
    elements: e,
    calls,
    reply
  } = await view("secrets", { app }, { app, secrets: [] });
  assert.equal(calls.length, 0);
  e.refresh.click();
  await reply(calls[0], result(secrets));
  assert.equal(e.summary.textContent, "2 not set");
  e.refresh.click();
  await reply(calls[1], refused);
  assert.equal(e.summary.textContent, "2 not set");
  assert.match(e.status.textContent, /offline/);
  assert.deepEqual(
    calls.map((c) => c.params.name),
    ["secrets_list", "secrets_list"]
  );
});

test("an environment receipt never repeats the value in the conversation", async () => {
  const { elements: e, calls, reply, timers } = await view("ask", { app }, env);
  assert.match(e.ask.innerHTML, /When asked/);
  e.value.value = "private";
  e.save.click();
  await reply(calls[0], saved);
  assert.match(e.ask.innerHTML, /Saved/);
  assert.doesNotMatch(e.ask.innerHTML, /saving replaces|private/);
  assert.equal(calls[1].method, "ui/message");
  assert.doesNotMatch(JSON.stringify(calls[1]), /private/);
  assert.equal(timers.size, 0);
});

const recorded = {
  app,
  id: "run1",
  state: "passed",
  lang: "go",
  ended_unix_ms: 123,
  started_unix_ms: 100,
  tests: [
    {
      test_id: "test",
      name: "Test",
      outcome: "passed",
      recording: { bytes: 100 }
    }
  ]
};
test("teardown stops a recording before the next page is read", async () => {
  const { calls, reply, teardown } = await view(
    "validation",
    { app },
    recorded
  );
  assert.equal(calls[0].params.name, "validation_recording");
  teardown();
  await reply(calls[0], result({ pages: [{ events: 1 }], screenshots: [] }));
  assert.equal(calls.length, 1);
});

test("a dropped recording read leaves the terminal run intact and reports the error", async () => {
  const {
    elements: e,
    calls,
    timeout
  } = await view("validation", { app }, recorded);
  await timeout();
  assert.match(e.playing.textContent, /response/i);
  assert.equal(e.state.textContent, "passed");
  assert.equal(calls.length, 1);
});

test("late host replies after teardown cannot send context or reopen a prompt", async () => {
  const {
    elements: e,
    calls,
    reply,
    notify,
    teardown
  } = await view("ask", { app }, env);
  e.decline.click();
  teardown();
  await reply(calls[0], undefined, { message: "refused" });
  notify("tool-result", result({ ...env, name: "OTHER" }));
  assert.equal(e.title.textContent, "PORT");
  assert.equal(calls.length, 1);
});

test("an untracked validation stops polling and removes the running controls", async () => {
  const run = {
    app,
    id: "v123",
    lang: "go",
    state: "running",
    started_unix_ms: 1
  };
  const {
    elements: e,
    calls,
    reply,
    timers
  } = await view("validation", { app }, run);
  assert.equal(calls[0].params.name, "validation_get");
  assert.equal(e.cancel.classList.contains("hidden"), false);
  const problems = "The final outcome is unknown.";
  await reply(calls[0], result({ ...run, state: "error", problems }));
  assert.equal(e.state.textContent, "error");
  assert.equal(e.problems.textContent, problems);
  assert.equal(e.cancel.classList.contains("hidden"), true);
  assert.doesNotMatch(e.summary.innerHTML, /running|took/);
  assert.equal(calls.length, 1);
  assert.equal(timers.size, 0);
});
