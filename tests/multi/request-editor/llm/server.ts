// The llm service: an HTTP passthrough that echoes each request back.
import { listenAddr, log } from "../lib/service";

const { hostname, port } = listenAddr();
Bun.serve({
  hostname,
  port,
  async fetch(req) {
    const url = new URL(req.url);
    log("info", "echoing request", { method: req.method, path: url.pathname });
    return Response.json({
      method: req.method,
      path: url.pathname,
      // As pairs, so a repeated parameter keeps every value.
      query: [...url.searchParams],
      headers: Object.fromEntries(req.headers),
      body: await req.text(),
    });
  },
});
log("info", "llm listening", { addr: `${hostname}:${port}` });
