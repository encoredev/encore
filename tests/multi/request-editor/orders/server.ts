// The orders service: a small OpenAPI service over an in-memory store.
import { listenAddr, log } from "../lib/service";

type Order = { id: string; customerId: string; items: unknown[]; status: string };
const orders = new Map<string, Order>([
  ["ord_1", { id: "ord_1", customerId: "usr_29xk", items: [{ sku: "MUG-BLK-01", qty: 2 }], status: "paid" }],
]);
let nextId = 2;

const json = (status: number, body: unknown) =>
  new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });

const { hostname, port } = listenAddr();
Bun.serve({
  hostname,
  port,
  async fetch(req) {
    const url = new URL(req.url);
    log("info", "handling request", { method: req.method, path: url.pathname });

    if (req.method === "POST" && url.pathname === "/orders") {
      const parsed: unknown = await req.json().catch(() => null);
      // Valid JSON need not be an object: `null` or `[]` is as invalid as no body.
      const body = (typeof parsed === "object" && parsed !== null && !Array.isArray(parsed)
        ? parsed
        : {}) as Partial<Order>;
      if (typeof body.customerId !== "string" || !body.customerId) {
        log("warn", "rejected order", { reason: "missing customerId" });
        return json(422, { error: "invalid", message: "customerId is required" });
      }
      const order: Order = {
        id: `ord_${nextId++}`,
        customerId: body.customerId,
        items: body.items ?? [],
        status: "pending",
      };
      orders.set(order.id, order);
      log("info", "created order", { id: order.id });
      return json(201, order);
    }

    const m = /^\/orders\/([^/]+)$/.exec(url.pathname);
    if (req.method === "GET" && m) {
      const order = orders.get(decodeURIComponent(m[1]));
      return order ? json(200, order) : json(404, { error: "not_found", message: `no order ${m[1]}` });
    }
    return json(404, { error: "not_found", message: `no route for ${req.method} ${url.pathname}` });
  },
});
log("info", "orders listening", { addr: `${hostname}:${port}` });
