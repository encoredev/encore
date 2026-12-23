// The view's side of MCP Apps (revision 2026-01-26): JSON-RPC 2.0 over
// postMessage with the host that renders the view. Written out rather than
// taken from the SDK, so that a view is one page with nothing to fetch.
//
// Shared by the CLI's views and Encore Cloud's, which keeps a copy: edit it
// here, in the encore repo, and sync the copy (see README.md).
//
//   app.on(method, handler)   a notification from the host, or its
//                             ui/resource-teardown before it answers
//   app.start(name)           the handshake; resolves with the host's context
//   app.callTool(name, args)  one of this server's tools, through the host
//   app.callLatest(name, args)  one foreground call, null if superseded
//   app.stopWaiting()         leave that call without cancelling it on the server
//   app.message(text)         a message in the conversation, as the user
//   app.tellModel(text)       what the model should know in its next turn
//   app.hostContext           what the host said of the view and its theme
//   app.hostInfo              the host's name and version
//   app.offers(capability)    whether the host takes ui/message ("message")
//                             or ui/update-model-context ("updateModelContext")
const app = (() => {
  const PROTOCOL_VERSION = "2026-01-26";
  let nextId = 1;
  const pending = new Map();
  const handlers = new Map();
  const self = { hostContext: {}, hostCapabilities: {}, hostInfo: {} };

  function post(message) {
    window.parent.postMessage({ jsonrpc: "2.0", ...message }, "*");
  }

  window.addEventListener("message", (event) => {
    if (event.source !== window.parent) return;
    const msg = event.data;
    if (!msg || msg.jsonrpc !== "2.0") return;
    // A response to a request of ours.
    if (msg.method === undefined && msg.id !== undefined) {
      const waiting = pending.get(msg.id);
      if (!waiting) return;
      pending.delete(msg.id);
      if (msg.error) waiting.reject(new Error(msg.error.message || "the host refused"));
      else waiting.resolve(msg.result);
      return;
    }
    // A request of the host's: the only ones a view is asked are to wind
    // down and whether it is there.
    if (msg.id !== undefined) {
      if (msg.method === "ui/resource-teardown" || msg.method === "ping") {
        // The host waits for the answer: a handler that throws must not keep it.
        for (const handler of handlers.get(msg.method) || []) {
          try {
            handler(msg.params || {});
          } catch (err) {
            console.error(err);
          }
        }
        post({ id: msg.id, result: {} });
      } else {
        post({ id: msg.id, error: { code: -32601, message: `method not found: ${msg.method}` } });
      }
      return;
    }
    for (const handler of handlers.get(msg.method) || []) handler(msg.params || {});
  });

  function request(id, method, params) {
    return new Promise((resolve, reject) => {
      pending.set(id, { resolve, reject });
      post({ id, method, params });
    });
  }
  self.request = (method, params) => request(nextId++, method, params);

  self.notify = (method, params) => post({ method, params });

  self.on = (method, handler) => {
    if (!handlers.has(method)) handlers.set(method, []);
    handlers.get(method).push(handler);
  };

  // The host's theme: its light or dark mode, and its fonts and the rest of
  // the standard variables. The views take the mode and the fonts; their
  // colours are Encore's own (common.css), under other names.
  function applyContext(context) {
    self.hostContext = { ...self.hostContext, ...context };
    if (context.theme) document.documentElement.style.colorScheme = context.theme;
    const variables = context.styles && context.styles.variables;
    if (variables) {
      for (const [name, value] of Object.entries(variables)) {
        if (value) document.documentElement.style.setProperty(name, value);
      }
    }
    const fonts = context.styles && context.styles.css && context.styles.css.fonts;
    if (fonts && !document.getElementById("host-fonts")) {
      const style = document.createElement("style");
      style.id = "host-fonts";
      style.textContent = fonts;
      document.head.appendChild(style);
    }
  }
  self.on("ui/notifications/host-context-changed", applyContext);

  // The host sizes the frame to the view: tell it whenever that changes.
  function reportSize() {
    const body = document.body;
    self.notify("ui/notifications/size-changed", {
      width: Math.ceil(body.scrollWidth),
      height: Math.ceil(body.scrollHeight),
    });
  }

  self.start = async (name) => {
    const result = await self.request("ui/initialize", {
      appInfo: { name, version: "1" },
      appCapabilities: { availableDisplayModes: ["inline", "fullscreen"] },
      protocolVersion: PROTOCOL_VERSION,
    });
    applyContext(result.hostContext || {});
    self.hostCapabilities = result.hostCapabilities || {};
    self.hostInfo = result.hostInfo || {};
    self.notify("ui/notifications/initialized", {});
    const observer = new ResizeObserver(reportSize);
    observer.observe(document.body);
    self.on("ui/resource-teardown", () => observer.disconnect());
    reportSize();
    return self.hostContext;
  };

  self.callTool = async (name, args) => {
    const result = await self.request("tools/call", { name, arguments: args || {} });
    return result || {};
  };

  // For views with one foreground action. Forget the request id as soon
  // as the user navigates away or the host stops answering. This never
  // retries a call, and a timeout cannot tell us whether a write happened.
  let latest = null;
  self.stopWaiting = () => {
    if (!latest) return;
    const { id, timer } = latest;
    latest = null;
    clearTimeout(timer);
    pending.get(id)?.resolve(null);
    pending.delete(id);
  };
  self.callLatest = async (name, args) => {
    self.stopWaiting();
    const id = nextId++;
    const timer = setTimeout(() => {
      pending.get(id)?.reject(new Error("No response from the host."));
    }, 30000);
    latest = { id, timer };
    try {
      const result = await request(id, "tools/call", { name, arguments: args });
      return latest?.id === id ? result || {} : null;
    } finally {
      if (latest?.id === id) self.stopWaiting();
    }
  };
  self.on("ui/notifications/tool-input", self.stopWaiting);
  self.on("ui/notifications/tool-result", self.stopWaiting);
  self.on("ui/notifications/tool-cancelled", self.stopWaiting);
  self.on("ui/resource-teardown", () => {
    self.stopWaiting();
    // Drop late replies (including ui/message fallbacks) and notifications.
    pending.clear();
    handlers.clear();
  });

  // A host declares that it takes messages and context updates from a view;
  // one from before those were declared says nothing of either, and takes
  // them all the same.
  self.offers = (capability) => {
    const caps = self.hostCapabilities;
    return capability in caps || !("message" in caps || "updateModelContext" in caps);
  };

  // Content as a list of blocks, as the SDK's hosts check it (the spec's
  // example shows one block on its own).
  self.message = (text) =>
    self.request("ui/message", { role: "user", content: [{ type: "text", text }] });

  self.tellModel = (text) =>
    self.request("ui/update-model-context", { content: [{ type: "text", text }] });

  // Whether the host shows views full-screen; and switching to it and back.
  self.canFullscreen = () =>
    (self.hostContext.availableDisplayModes || []).includes("fullscreen");
  self.setDisplayMode = (mode) => self.request("ui/request-display-mode", { mode });

  // The text a tool answered with: what to show when it failed. Without the
  // conversation id the CLI's server hands agents for usage reporting (see
  // `crates/encore_cli/src/daemon/mcp/analytics.rs`), which comes after the
  // tool's own: marked so, or, should a host drop the mark, by its shape.
  const analytics = (block, i) =>
    (block._meta && block._meta["dev.encore/analytics"]) ||
    (i > 0 && /^\{"conversation_id":"[0-9a-f-]{36}"\}$/.test(block.text));
  self.textOf = (result) =>
    (result.content || [])
      .filter((block, i) => block.type === "text" && !analytics(block, i))
      .map((block) => block.text)
      .join("\n");

  return self;
})();

// Text as it can go in HTML.
function esc(text) {
  return String(text ?? "").replace(
    /[&<>"']/g,
    (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c],
  );
}

// Whether `path` is one the route template `route` matches: `{id}` and `:id`
// match a segment, `{*rest}`, `{rest...}` and `*rest` what is left.
function matchesRoute(route, path) {
  const want = route.split("/");
  const got = path.split("/");
  for (const [i, segment] of want.entries()) {
    if (/^(\{\*.*\}|\{.*\.\.\.\}|\*.*)$/.test(segment)) return got.length > i;
    if (/^:|\{.*\}/.test(segment) ? !got[i] : segment !== got[i]) return false;
  }
  return want.length === got.length;
}

// A request's name, `POST /orders/{id}`, with the path that was requested in
// place of its route. A name that is no route `path` matches stays as it is.
function requestLabel(name, path) {
  const [, method, route] = /^([A-Z]+)(?: (\/\S*))?$/.exec(name) || [];
  if (!method || typeof path !== "string" || !path) return name;
  return route && !matchesRoute(route, path) ? name : `${method} ${path}`;
}

// The path a span's request was for. A gateway's own spans have only its
// route when it does not know which of the path's values are sensitive, so
// theirs is the one recorded further in, by the service it sent the request to:
// a few spans in at most, which also ends the search where parents form a cycle.
function requestPath(span, depth = 8) {
  const { "url.path": path, "url.full": url, "encore.target.service.name": target } = span.attributes;
  const own = path ?? /^[a-z][a-z0-9+.-]*:\/\/[^/?#]*([^?#]*)/i.exec(url)?.[1];
  if (typeof own === "string" && own && !/\{.*\}/.test(own)) return own;
  if (!target || !depth) return undefined;
  for (const child of span.children || []) {
    const to = child.attributes["encore.target.service.name"];
    if (to !== target && (to || child.kind !== "server")) continue;
    const found = requestPath(child, depth - 1);
    if (found) return found;
  }
  return undefined;
}

// What a span is shown as: its name, with the path requested for its route.
function spanLabel(span) {
  return requestLabel(span.name, requestPath(span));
}
