// An internal service, called by basics: it greets with a secret of its own.
import { secret } from "@encore.dev/sdk/config";
import { onShutdown } from "@encore.dev/sdk/shutdown";
import express from "express";

const greeting = secret("Greeting");

const app = express();

app.get("/greet/:name", (req, res) => {
  res.json({ greeting: `${greeting()}, ${req.params.name}!` });
});

// Encore's local run sets ENCORE_LISTEN_ADDR to the "host:port" to bind;
// standalone, port 3000.
const addr = process.env.ENCORE_LISTEN_ADDR ?? "127.0.0.1:3000";
const sep = addr.lastIndexOf(":");
const server = app.listen(Number(addr.slice(sep + 1)), addr.slice(0, sep));

// On shutdown, finish the requests in flight.
onShutdown(() => new Promise<void>((resolve) => server.close(() => resolve())));
