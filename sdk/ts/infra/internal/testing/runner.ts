/**
 * Imported first by each runner adapter of `@encore.dev/sdk/testing`: the
 * process is a test runner's, whatever its environment says, which the
 * runtime reads when it is made.
 *
 * @internal
 */
(globalThis as Record<symbol, unknown>)[Symbol.for('encore.testRunner')] = true;

export {};
