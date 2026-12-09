import { Database } from "@encore.dev/sdk/storage/postgres";

// db is the hello-world database. Encore's static analysis discovers this
// declaration, provisions it, and applies the migrations in ./migrations before
// the service starts.
//
// It lives in its own module (rather than inline in index.ts) so tests can
// import it without also running index.ts's HTTP-server side effects.
export const db = new Database("helloworld", { migrations: "./migrations" });
