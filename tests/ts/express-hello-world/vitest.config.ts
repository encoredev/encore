import { defineConfig } from "vitest/config";

// The `@encore.dev/sdk` package finds its native runtime library automatically
// (in its dist/ folder; `cargo xtask build-ts-runtime` drops it there), so no
// ENCORE_RUNTIME_LIB override is needed here.
export default defineConfig({
  test: {
    // The tests connect to the Encore daemon and share the test run's
    // daemon-provisioned "helloworld" database instance, so run them serially in
    // a single process rather than across parallel workers that would race on
    // the same data.
    pool: "forks",
    poolOptions: { forks: { singleFork: true } },
    fileParallelism: false,
    // Provisioning infrastructure (a Postgres template + clone) on first use can
    // take a while on a cold daemon.
    testTimeout: 60_000,
    hookTimeout: 60_000,
  },
});
