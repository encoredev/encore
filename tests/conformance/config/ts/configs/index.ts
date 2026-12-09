// The app's one service: a config of its own, layered from its files for the
// environment, with a field that reads the service's secret, and a shared
// config written beside encore.app.json.
import { config, secret, type Duration, type Int, type Max, type Min, type Secret } from "@encore.dev/sdk/config";
import { onShutdown } from "@encore.dev/sdk/shutdown";
import express from "express";

// The API key, which `settings.api_key` reads.
const apiKey = secret("ApiKey");

interface Settings {
  greeting: string;
  max_items: number & Int & Min<1> & Max<500>;
  tags: string[];
  timeout: Duration;
  feature: {
    enabled: boolean;
    level: number & Int;
  };
  motto?: string;
  api_key: Secret<"ApiKey">;
}

interface Flags {
  new_checkout: boolean;
}

export const settings = config<Settings>("settings");
export const flags = config<Flags>("flags", { scope: "shared" });

// The greeting of the last value the listener was called with; null until it
// is called.
let changedGreeting: string | null = null;
settings.onChange((value) => {
  changedGreeting = value.greeting;
});

const app = express();

app.get("/settings", (_req, res) => {
  const s = settings();
  res.json({
    greeting: s.greeting,
    max_items: s.max_items,
    tags: s.tags,
    timeout_seconds: Math.floor(s.timeout.seconds),
    feature: { enabled: s.feature.enabled, level: s.feature.level },
    motto: s.motto ?? null,
    api_key: s.api_key()
  });
});

app.get("/flags", (_req, res) => {
  res.json({ new_checkout: flags().new_checkout });
});

app.get("/settings/changed", (_req, res) => {
  res.json({ greeting: changedGreeting });
});

// Encore's local run sets ENCORE_LISTEN_ADDR to the "host:port" to bind;
// standalone, port 3000.
const addr = process.env.ENCORE_LISTEN_ADDR ?? "127.0.0.1:3000";
const sep = addr.lastIndexOf(":");
const server = app.listen(Number(addr.slice(sep + 1)), addr.slice(0, sep));

// On shutdown, finish the requests in flight.
onShutdown(() => new Promise<void>((resolve) => server.close(() => resolve())));
