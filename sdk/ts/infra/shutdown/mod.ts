/**
 * Graceful shutdown on `SIGTERM` or `SIGINT`.
 *
 * When a shutdown signal arrives, Encore stops accepting new Pub/Sub messages,
 * waits for in-flight message handlers and application work to finish, closes
 * managed resources, flushes metrics and telemetry, and exits. If cleanup
 * finishes within the shutdown deadline, the process exits with
 * `process.exitCode` (0 unless set by the application); otherwise it exits
 * with 1. A second `SIGINT` (Ctrl-C) skips waiting for application work and
 * forces immediate cleanup.
 *
 * Use {@link onShutdown} to drain servers or close frameworks cleanly:
 *
 * ```typescript
 * import { onShutdown } from "@encore.dev/sdk/shutdown";
 *
 * const server = app.listen(port);
 * onShutdown(() => new Promise((resolve) => server.close(() => resolve())));
 * ```
 *
 * If your framework has its own shutdown hooks, invoke them inside
 * `onShutdown` instead of registering separate signal handlers. For example,
 * with NestJS (instead of `enableShutdownHooks()`):
 *
 * ```typescript
 * onShutdown(() => app.close());
 * ```
 *
 * For in-flight background work that isn't a shutdown callback, delay cleanup
 * with {@link hold} or {@link waitUntil}. With `using`, a hold is released
 * automatically when the block exits:
 *
 * ```typescript
 * import * as shutdown from "@encore.dev/sdk/shutdown";
 *
 * async function processJob(job: Job) {
 *   using _ = shutdown.hold();
 *   await handle(job);
 * }
 * ```
 *
 * Encore begins resource cleanup once all holds are released or the shutdown
 * deadline expires, whichever comes first. {@link signal} aborts when shutdown
 * starts; each callback's `ctx.signal` aborts when cleanup starts.
 *
 * If an application registers its own signal listener without using Encore's
 * shutdown APIs (such as NestJS's `enableShutdownHooks()`), Encore stops
 * taking new work immediately and waits for the application to re-raise the
 * signal, exit, or drain its event loop before cleaning up. The process then
 * exits with the application's own exit code, or with 1 if the shutdown
 * deadline expires first.
 *
 * Database connections owned by third-party pools (such as `pg` or Drizzle)
 * stay open until the application closes them or the process exits.
 *
 * @module
 */
import '../internal/runtime/mod';

export {
  begin,
  cleanup,
  completed,
  finish,
  forceCleanup,
  hold,
  onShutdown,
  phase,
  signal,
  started,
  waitUntil,
  watchShutdownSignals as watchSignals,
  ShutdownError,
} from '../internal/runtime/shutdown';
export type {
  ShutdownCallback,
  ShutdownContext,
  ShutdownHold,
  ShutdownPhase,
  ShutdownResult,
} from '../internal/runtime/shutdown';
