// A one-off script for `encore exec`: it imports the app's existing
// infrastructure — the four databases owned by the Go, Python, Rust, and
// TypeScript services — and seeds a fresh greeting into each.
//
// Run it from the app root (any directory inside the app works):
//
//   encore exec bun scripts/seed.ts
//   encore exec bun scripts/seed.ts "Custom greeting"
//
// `encore exec` sets ENCORE_EXEC, so the Encore runtime in this process
// connects to the daemon and attaches to the app's run, starting it if
// `encore run` hasn't: each database is the one the run's services use. Seed
// here, then hit each service's GET / to see the new greeting.
import { Database } from "@encore.dev/sdk/storage/postgres";

// Import the services' databases by name. `Database.named` references a
// database declared elsewhere in the app (each service declares its own, in
// its own language); this script declares no infrastructure of its own.
const databases = {
  go: Database.named("go_db"),
  python: Database.named("python_db"),
  rust: Database.named("rust_db"),
  typescript: Database.named("typescript_db"),
};

const message =
  process.argv[2] ?? `Hello from encore exec at ${new Date().toISOString()}`;

for (const [service, db] of Object.entries(databases)) {
  await db.exec`INSERT INTO greetings (message) VALUES (${message})`;
  const latest = await db.queryRow<{ message: string }>`
    SELECT message FROM greetings ORDER BY id DESC LIMIT 1
  `;
  const total = await db.queryRow<{ count: number }>`
    SELECT COUNT(*)::int AS count FROM greetings
  `;
  console.log(
    `${service.padEnd(10)} ${total?.count} greeting(s), latest: ${latest?.message}`,
  );
}
