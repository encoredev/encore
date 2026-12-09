import {Decimal} from '../../types/mod';
import {printRuntimeLine} from '../../log/runtime';
import {setShutdownRuntime} from './shutdown';
import {Runtime, setRuntimeLogHandler} from './napi/napi.cjs';
import {setDeclaredLookup} from '../reqfields';

export * from './napi/napi.cjs';

/** `ENCORE_TEST=0` (or `false`, `off`): the process is not run as a test. */
const optedOut = ['0', 'false', 'off'].includes(
  process.env.ENCORE_TEST?.trim() ?? '',
);

const testMode = process.env.NODE_ENV === 'test' && !optedOut;

/**
 * Whether a test runner runs the process: vitest, jest and bun set
 * `NODE_ENV=test`, vitest `VITEST` too, and `node --test` starts each file's
 * process with `NODE_TEST_CONTEXT`. A runner adapter of
 * `@encore.dev/sdk/testing` says so for a runner that sets none of them. The
 * core then runs the process as a test, unless its environment says
 * otherwise (`ENCORE_TEST=0`, a runtime config).
 */
const testRunner =
  testMode ||
  !!process.env.VITEST ||
  !!process.env.NODE_TEST_CONTEXT ||
  (globalThis as Record<symbol, unknown>)[Symbol.for('encore.testRunner')] ===
    true;

setRuntimeLogHandler(printRuntimeLine);

export const RT = new Runtime({
  testMode,
  testRunner,
  typeConstructors: {
    decimal: (val: string | number | bigint) => new Decimal(val),
  },
});

/** Each test's infrastructure: null outside test mode. */
export const TEST_SCOPES = RT.testScopes();

if (TEST_SCOPES !== null) {
  // What the app's .env files set, which `encore test` would have started
  // the process with: the variables it lacks.
  for (const [name, value] of Object.entries(RT.testDotenv())) {
    if (process.env[name] === undefined) process.env[name] = value;
  }
}

/** Whether the process runs tests: a test runner's, or in test mode. */
export const TESTING = testMode || TEST_SCOPES !== null;

setShutdownRuntime(RT, TESTING);
// How each Request Context field travels, as the app declares it.
setDeclaredLookup(name => RT.reqctxField(name));

export {runUntilShutdown} from './shutdown';

export interface RuntimeConfig {
  /** The service hosted by this process, if any. */
  currentService?: string;
  /** The Worker of that service this process runs, if any: none for the
   * service's main process. */
  currentWorker?: string;
  /** Base URLs of the services this process can reach, keyed by service
   * name. */
  services: Record<string, string>;
}

let cached: RuntimeConfig | null = null;
export function runtimeConfig(): RuntimeConfig {
  if (cached === null) {
    const cfg = RT.runtimeConfig();
    cached = {
      currentService: cfg.currentService,
      currentWorker: cfg.currentWorker ?? undefined,
      services: cfg.services ?? {},
    };
  }
  return cached;
}
