import type {Runtime} from './napi/napi.cjs';

/**
 * Current phase of Encore's graceful shutdown:
 *
 * - `not-started`: shutdown has not begun.
 * - `started`: Pub/Sub intake has stopped; Encore is waiting for in-flight
 *   message handlers and application holds to finish.
 * - `cleanup`: Encore is closing managed resources and flushing telemetry.
 * - `completed`: cleanup has finished (whether it succeeded or timed out).
 */
export type ShutdownPhase = 'not-started' | 'started' | 'cleanup' | 'completed';

/**
 * Outcome of a completed shutdown: `'success'` if cleanup finished within the
 * shutdown deadline, or `'timeout'` if the deadline expired. A failed cleanup
 * rejects with {@link ShutdownError}.
 */
export type ShutdownResult = 'success' | 'timeout';

/** Thrown when Encore's resource cleanup fails or a shutdown API is called invalidly. */
export class ShutdownError extends Error {
  override name = 'ShutdownError';
}

/**
 * A hold that delays Encore resource cleanup until {@link release} is called
 * or the shutdown deadline expires. Calling `release()` more than once is a
 * no-op. Implements `Disposable` so `using` releases it automatically at the
 * end of a scope.
 */
export interface ShutdownHold extends Disposable {
  release(): void;
}

/** Context passed to an {@link onShutdown} callback. */
export interface ShutdownContext {
  /** Aborts when resource cleanup begins (either because the shutdown deadline
   * expired or because cleanup was forced), even if the callback is still running. */
  signal: AbortSignal;
  /** Timestamp when the shutdown deadline expires, in milliseconds since the
   * Unix epoch (matching `Date.now()`). */
  deadline: number;
}

/** Callback invoked when shutdown begins. Resource cleanup waits for any
 * returned promise to settle (up to the shutdown deadline). */
export type ShutdownCallback = (ctx: ShutdownContext) => void | Promise<void>;

/** Signals that initiate graceful shutdown. On Windows under Node.js, includes
 * `SIGBREAK` (sent by the daemon when a process does not handle stop requests);
 * Bun terminates immediately on `SIGBREAK` regardless of listeners. */
const SIGNALS: readonly NodeJS.Signals[] =
  process.platform === 'win32' && !process.versions.bun
    ? ['SIGTERM', 'SIGINT', 'SIGBREAK']
    : ['SIGTERM', 'SIGINT'];
/** Minimum interval after the first signal before the same signal is treated
 * as a deliberate repeat rather than a duplicate forwarded by a process group. */
const REPEAT_MS = 1000;

let runtime: Runtime | undefined;
/** Whether the process is in test mode (where signal watchers are not installed). */
let inTestMode = false;
/** Whether OS signal listeners have been installed. */
let watching = false;
/** Whether the caller (e.g. `encore.run()`) owns exiting the process after shutdown. */
let appExits = false;
/** Whether the native runtime owns the event loop ({@link runUntilShutdown}),
 * handling signals natively and letting its caller exit. */
let hosted = false;
const callbacks = new Set<ShutdownCallback>();
/** Callbacks registered internally by Encore (such as the API framework's
 * server), which do not count as application-managed shutdown hooks. */
const ownCallbacks = new WeakSet<ShutdownCallback>();
let holds = 0;
let begun = false;
let markBegun!: () => void;
const begunAt = new Promise<void>(resolve => (markBegun = resolve));
let deadline = 0;
/** Whether the application has already been marked drained (new holds no longer delay cleanup). */
let drained = false;
let cleaningUp = false;
const startAbort = new AbortController();
const cleanupAbort = new AbortController();
let markStarted!: () => void;
const startedAt = new Promise<void>(resolve => (markStarted = resolve));
let markCleanup!: () => void;
const cleanupAt = new Promise<void>(resolve => (markCleanup = resolve));
let completion: Promise<ShutdownResult> | undefined;

/** Signals that force immediate cleanup when received a second time (a second
 * Ctrl-C, or for gateway processes a second `SIGTERM` from the supervisor). */
const forcing = new Set<NodeJS.Signals>(['SIGINT']);

/** Signal that initiated shutdown; when set, Encore exits the process once cleanup finishes. */
let signalled: NodeJS.Signals | undefined;
let signalledAt = 0;
/** Automatic hold kept while an application handles the shutdown signal itself. */
let appHold: ShutdownHold | undefined;
/** Signal re-raised by the application after removing its own listener, re-sent after cleanup. */
let reraised: NodeJS.Signals | undefined;
/** Whether Encore is currently waiting on cleanup to exit the process. */
let exiting = false;
/** Whether the process exit path has already started. */
let finished = false;

/** Aborts as soon as shutdown begins: Encore stops accepting new Pub/Sub
 * messages, and your application should stop accepting new work as well. */
export const signal: AbortSignal = startAbort.signal;

/** Sets the native runtime instance used to coordinate shutdown. */
export function setShutdownRuntime(rt: Runtime, testing = false): void {
  runtime = rt;
  inTestMode = testing;
}

/** Leaves process exit to the caller (such as `encore.run()`) once shutdown completes. */
export function leaveExitToApp(): void {
  appExits = true;
}

/** Resolves once shutdown has been initiated via a signal or {@link begin}. */
export function begunPromise(): Promise<void> {
  return begunAt;
}

function rt(): Runtime {
  if (!runtime) throw new ShutdownError('the Encore runtime is not loaded');
  return runtime;
}

/**
 * Delays Encore's resource cleanup until the returned hold is released or the
 * shutdown deadline expires. If called after the application has already
 * drained or cleanup has begun, returns an already-released hold and logs a
 * warning.
 */
export function hold(): ShutdownHold {
  if (runtime && !inTestMode && !hosted && !appExits) watchShutdownSignals();
  if (drained || cleaningUp) {
    console.warn(
      'encore: shutdown hold acquired after the app drained; cleanup will not wait for it',
    );
    const release = () => {};
    return {release, [Symbol.dispose]: release};
  }
  holds++;
  let held = true;
  const release = () => {
    if (!held) return;
    held = false;
    holds--;
    settle();
  };
  return {release, [Symbol.dispose]: release};
}

/** Delays resource cleanup until `work` settles. Any rejection is logged. */
export function waitUntil(work: PromiseLike<unknown>): void {
  const held = hold();
  Promise.resolve(work)
    .then(undefined, err => console.error('encore: shutdown work failed:', err))
    .finally(() => held.release());
}

/**
 * Registers `callback` to run when shutdown begins (or immediately if shutdown
 * has already begun), delaying resource cleanup until it settles. Disposing
 * the returned handle unregisters the callback.
 */
export function onShutdown(callback: ShutdownCallback): Disposable {
  if (runtime && !inTestMode && !hosted && !appExits) watchShutdownSignals();
  callbacks.add(callback);
  if (begun) run(callback);
  return {[Symbol.dispose]: () => void callbacks.delete(callback)};
}

/** Registers an Encore-internal shutdown callback without disabling automatic
 * detection of application-owned signal handlers or installing signal listeners. */
export function onShutdownInternal(callback: ShutdownCallback): Disposable {
  ownCallbacks.add(callback);
  callbacks.add(callback);
  if (begun) run(callback);
  return {[Symbol.dispose]: () => void callbacks.delete(callback)};
}

/**
 * Initiates graceful shutdown (idempotent): stops Pub/Sub intake, aborts
 * {@link signal}, and invokes all registered {@link onShutdown} callbacks.
 * Encore cleans up resources once every hold is released or the shutdown
 * deadline expires. Outside tests, `SIGTERM` and `SIGINT` call this
 * automatically.
 */
export function begin(): void {
  if (begun) return;
  const r = rt();
  begun = true;
  r.beginShutdown(true);
  deadline = Date.now() + r.shutdownTimeoutMs();
  r.watchShutdown(onPhase);
  if (!hosted) process.once('exit', finishOnExit);
  markBegun();
  startAbort.abort();
  for (const callback of callbacks) run(callback);
  settle();
}

/** Returns the current shutdown phase. */
export function phase(): ShutdownPhase {
  return (runtime?.shutdownPhase() ?? 'not-started') as ShutdownPhase;
}

/** Resolves once shutdown has begun and Pub/Sub intake has stopped. Awaiting
 * this promise does not keep the event loop alive. */
export function started(): Promise<void> {
  return startedAt;
}

/** Resolves once resource cleanup begins (because the app drained, the
 * shutdown deadline expired, or cleanup was forced). Awaiting this promise
 * does not keep the event loop alive. */
export function cleanup(): Promise<void> {
  return cleanupAt;
}

/** Resolves with the shutdown result once cleanup completes (even after the
 * deadline), or rejects with {@link ShutdownError} if cleanup failed. Once
 * shutdown has begun, awaiting this keeps the event loop alive. */
export function completed(): Promise<ShutdownResult> {
  return (completion ??= begunAt
    .then(() => rt().shutdownCompleted())
    .then(result => {
      if (result === 'failed') {
        throw new ShutdownError('Encore resource cleanup failed');
      }
      return result as ShutdownResult;
    }));
}

/**
 * Initiates shutdown if it has not begun yet, waits for application holds and
 * Encore resource cleanup to complete, and returns the shutdown result.
 * Leaves exiting the process to the caller.
 */
export function finish(): Promise<ShutdownResult> {
  appExits = true;
  begin();
  return completed();
}

/** Starts resource cleanup immediately without waiting for application holds
 * or in-flight Pub/Sub handlers. Work still running may encounter closed
 * resources. */
export function forceCleanup(): void {
  if (!begun) throw new ShutdownError('shutdown has not begun');
  rt().forceShutdownCleanup();
}

/**
 * Installs signal listeners for `SIGTERM` and `SIGINT` (and daemon stop
 * requests on Windows) to drive graceful shutdown and exit once cleanup
 * completes. Exits with `process.exitCode` (0 unless set) if cleanup succeeds
 * within the deadline, or 1 otherwise. A second `SIGINT` forces cleanup.
 *
 * Subsequent calls are no-ops, and nothing is installed in test mode.
 */
export function watchShutdownSignals(): void {
  if (watching || inTestMode) return;
  watching = true;
  for (const s of SIGNALS) process.on(s, onSignal);
  // Windows has no SIGTERM: the daemon signals a named event instead, which we
  // surface as SIGTERM so application listeners see it too.
  rt().watchStopRequest(() => void process.emit('SIGTERM', 'SIGTERM'));
}

/** Removes the signal listeners installed by {@link watchShutdownSignals}. */
export function unwatchShutdownSignals(): void {
  if (!watching) return;
  watching = false;
  for (const s of SIGNALS) process.off(s, onSignal);
  process.off('beforeExit', onIdle);
}

/** Runs `r` until shutdown completes and returns the exit code. The native
 * runtime handles `SIGTERM`, `SIGINT`, and Windows console close events,
 * triggers JS shutdown here, and waits for application holds before cleanup. */
export function runUntilShutdown(r: Runtime): Promise<number> {
  runtime = r;
  hosted = true;
  return r.runForever(true, begin);
}

/** Configures `sig` to force immediate cleanup when received a second time. */
export function forceCleanupOnRepeat(sig: NodeJS.Signals): void {
  forcing.add(sig);
}

function onSignal(sig: NodeJS.Signals): void {
  if (hosted) return begin();
  if (signalled || begun) return repeated(sig);
  signalled = sig;
  signalledAt = Date.now();
  if (!appTellsShutdown() && process.listenerCount(sig) > 1) {
    // The app's own listeners run after this one and may take time to drain.
    appHold = hold();
    console.warn(
      `encore: detected custom ${sig} handler; Encore will clean up after it finishes. ` +
        'Use onShutdown() from @encore.dev/sdk/shutdown to coordinate shutdown explicitly.',
    );
  }
  if (!appExits) process.on('beforeExit', onIdle);
  begin();
}

/** Returns whether the application has any active holds or user-registered callbacks. */
function appTellsShutdown(): boolean {
  if (holds > 0) return true;
  for (const callback of callbacks) {
    if (!ownCallbacks.has(callback)) return true;
  }
  return false;
}

function repeated(sig: NodeJS.Signals): void {
  if (!signalled) return;
  if (appHold && sig === signalled && process.listenerCount(sig) === 1) {
    // The app removed its own listener and re-raised the original signal.
    reraised = sig;
    appHold.release();
    return;
  }
  if (forcing.has(sig) && Date.now() - signalledAt > REPEAT_MS) {
    rt().forceShutdownCleanup();
  }
}

/** Called when the event loop empties: releases any automatic app-signal hold
 * while still honoring explicit holds until the deadline. */
function onIdle(): void {
  // Defer one turn so a signal re-raised while closing the last handle is
  // observed first.
  setImmediate(() => {
    appHold?.release();
    if (!finished && !appExits) exitOnCompletion();
  });
}

function settle(): void {
  if (begun && !drained && holds === 0) markDrained();
}

function markDrained(): void {
  drained = true;
  rt().markApplicationDrained();
  // Once the app is drained, keep the event loop alive while cleanup finishes.
  if (signalled && !appExits) exitOnCompletion();
}

/** Waits for cleanup to complete (keeping the event loop alive) and exits. */
function exitOnCompletion(): void {
  if (exiting) return;
  exiting = true;
  completed().then(
    result => exit(result),
    () => exit('failed'),
  );
}

function onPhase(phase: string, result?: string): void {
  reached(phase);
  // Cleanup also completes if the deadline expires before the app finishes.
  if (phase === 'completed' && signalled && !appExits) exit(result ?? 'failed');
}

/** Resolves promises waiting on `phase` and any earlier phases. */
function reached(phase: string): void {
  if (phase === 'cleanup' || phase === 'completed') {
    cleaningUp = true;
    cleanupAbort.abort();
    markCleanup();
  }
  markStarted();
}

/** Exits with 1 if cleanup failed or timed out; otherwise re-raises any signal
 * the application re-raised, or exits with `process.exitCode`. */
function exit(result: string): void {
  if (finished) return;
  finished = true;
  // Completion may arrive before intermediate phase callbacks.
  reached('completed');
  if (result !== 'success') process.exit(1);
  if (reraised) {
    for (const s of SIGNALS) process.off(s, onSignal);
    process.kill(process.pid, reraised);
    return;
  }
  process.exit();
}

/** Handles synchronous process exit initiated by the application: finishes
 * cleanup synchronously and overrides the exit code if cleanup fails. */
function finishOnExit(): void {
  if (finished) return;
  finished = true;
  const code = rt().finishShutdownSync();
  if (code !== 0) process.exitCode = code;
}

function run(callback: ShutdownCallback): void {
  const ctx = {signal: cleanupAbort.signal, deadline};
  waitUntil((async () => callback(ctx))());
}
