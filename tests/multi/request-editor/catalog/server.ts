// The catalog service: a GraphQL API over an in-memory list of products.
import { readFileSync } from "node:fs";
import { buildSchema, graphql } from "graphql";
import { listenAddr, log } from "../lib/service";

const schema = buildSchema(readFileSync(new URL("./schema.graphql", import.meta.url), "utf8"));
const products = new Map([
  ["1", { id: "1", name: "Black mug", price: 1200 }],
  ["2", { id: "2", name: "White tee", price: 2500 }],
]);
const rootValue = {
  product: ({ id }: { id: string }) => products.get(id) ?? null,
  renameProduct: ({ id, name }: { id: string; name: string }) => {
    const p = products.get(id);
    if (!p) throw new Error(`no product ${id}`);
    p.name = name;
    return p;
  },
};

const { hostname, port } = listenAddr();
Bun.serve({
  hostname,
  port,
  async fetch(req) {
    const parsed: unknown = await req.json().catch(() => null);
    if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
      return Response.json(
        { errors: [{ message: "the request body must be a JSON object" }] },
        { status: 400 },
      );
    }
    const params = parsed as {
      query?: string;
      variables?: Record<string, unknown>;
      operationName?: string;
    };
    log("info", "executing operation", { operation: params.operationName ?? "anonymous" });
    const result = await graphql({
      schema,
      source: params.query ?? "",
      variableValues: params.variables,
      operationName: params.operationName,
      rootValue,
    });
    if (result.errors) log("warn", "operation failed", { error: result.errors[0].message });
    return Response.json(result);
  },
});
log("info", "catalog listening", { addr: `${hostname}:${port}` });
