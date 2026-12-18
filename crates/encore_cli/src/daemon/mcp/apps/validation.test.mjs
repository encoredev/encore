// Run with node --test validation.test.mjs. Exercise the inline script
// with a host that can lose, delay or reject validation_get replies.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { setImmediate } from "node:timers/promises";
import { runInNewContext } from "node:vm";

const page = readFileSync(new URL("validation.html", import.meta.url), "utf8");
const script = page.match(/<script>([\s\S]*?)<\/script>/)[1];
const result = (state) => ({
  structuredContent: { app: "/project", id: "run1", state, lang: "go" }
});

function view() {
  const calls = [],
    timers = new Map(),
    events = {},
    elements = {};
  const document = {
    getElementById(id) {
      return (elements[id] ??= {
        classList: {
          add() {
            this.hidden = true;
          },
          remove() {
            this.hidden = false;
          },
          toggle(_, hidden) {
            this.hidden = hidden;
          }
        },
        addEventListener(name, fn) {
          this[name] = fn;
        },
        querySelectorAll: () => []
      });
    }
  };
  const app = {
    start: async () => {},
    canFullscreen: () => false,
    offers: () => false,
    on(name, fn) {
      events[name] = fn;
    },
    textOf: (reply) => reply.content[0].text,
    callTool(name, args) {
      return new Promise((resolve, reject) =>
        calls.push({ name, args, resolve, reject })
      );
    }
  };
  runInNewContext(script, {
    document,
    app,
    esc: String,
    setTimeout(fn, ms) {
      timers.set(fn, ms);
      return fn;
    },
    clearTimeout(fn) {
      timers.delete(fn);
    }
  });
  events["ui/notifications/tool-result"](result("running"));
  return { calls, timers, events, elements };
}

test("lost and refused reads back off, then Retry follows the same run", async () => {
  const { calls, timers, elements } = view();
  for (const delay of [2000, 4000, 8000]) {
    calls.at(-1).reject(new Error("offline"));
    await setImmediate();
    assert.equal(elements.state.textContent, "Retrying");
    const [next] = timers.keys();
    assert.equal(timers.get(next), delay);
    timers.delete(next);
    next();
  }
  calls
    .at(-1)
    .resolve({ isError: true, content: [{ text: "permission denied" }] });
  await setImmediate();
  assert.equal(elements.state.textContent, "Not updating");
  assert.match(elements["refresh-error"].textContent, /permission denied/);
  assert.equal(timers.size, 0);
  assert.equal(elements.retry.classList.hidden, false);
  elements.retry.click();
  assert.equal(calls.length, 5);
  for (const { name, args } of calls) {
    assert.equal(name, "validation_get");
    assert.deepEqual(structuredClone(args), {
      app: "/project",
      id: "run1",
      wait_seconds: 20
    });
  }
  calls.at(-1).resolve(result("passed"));
  await setImmediate();
  assert.equal(elements.state.textContent, "passed");
  assert.equal(elements["refresh-error"].classList.hidden, true);
  assert.equal(calls.length, 5);
});

test("a late wait cannot reverse Stop", async () => {
  const { calls, elements } = view();
  const stopped = elements.cancel.click();
  assert.equal(calls[1].args.cancel, true);
  calls[1].resolve(result("cancelled"));
  await stopped;
  calls[0].resolve(result("running"));
  await setImmediate();
  assert.equal(elements.state.textContent, "cancelled");
  assert.equal(calls.length, 2);
});

test("a dropped reply times out and a late reply cannot reverse recovery", async () => {
  const { calls, timers, elements } = view();
  for (const delay of [30000, 2000]) {
    const [next] = timers.keys();
    assert.equal(timers.get(next), delay);
    timers.delete(next);
    next();
    await setImmediate();
  }
  calls[1].resolve(result("failed"));
  await setImmediate();
  calls[0].resolve(result("running"));
  await setImmediate();
  assert.equal(elements.state.textContent, "failed");
  assert.equal(timers.size, 0);
});

test("teardown clears a scheduled retry", async () => {
  const { calls, events, timers } = view();
  calls[0].reject(new Error("offline"));
  await setImmediate();
  assert.equal(timers.size, 1);
  events["ui/resource-teardown"]();
  assert.equal(timers.size, 0);
});
