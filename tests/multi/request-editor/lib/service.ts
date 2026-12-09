// Helpers shared by the fixture's services.

/** Where the run told this service to listen ("host:port"). */
export function listenAddr(): { hostname: string; port: number } {
  const addr = process.env.ENCORE_LISTEN_ADDR ?? "127.0.0.1:3000";
  const sep = addr.lastIndexOf(":");
  return { hostname: addr.slice(0, sep), port: Number(addr.slice(sep + 1)) };
}

/**
 * Logs one line in the Encore SDK's JSON format, which the daemon turns into
 * structured log entries, so the dev dash can show them once it reads logs.
 */
export function log(
  level: "debug" | "info" | "warn" | "error",
  message: string,
  fields: Record<string, unknown> = {},
): void {
  console.log(JSON.stringify({ level, message, time: new Date().toISOString(), ...fields }));
}
