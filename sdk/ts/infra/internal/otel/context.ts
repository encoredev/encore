import {
  context,
  createContextKey,
  ROOT_CONTEXT,
  type Context,
} from '@opentelemetry/api';
import {ContextManager} from './context_manager';

/** Encore's context manager. Without a global one, Encore's own requests
 * are tracked in it, so infra calls, logs, and exemplars still see them. */
const manager = new ContextManager();
let isGlobal = false;

const PROBE = createContextKey('encore.context-manager-probe');

/** Whether this thread's OTel API has a context manager: the API's no-op
 * default keeps no context. */
function hasContextManager(): boolean {
  return (
    context.with(ROOT_CONTEXT.setValue(PROBE, true), () =>
      context.active().getValue(PROBE),
    ) === true
  );
}

/** Registers Encore's context manager as this thread's OTel API global,
 * unless another is registered. Returns whether Encore's is the global. */
export function installContextManager(): boolean {
  if (!isGlobal && !hasContextManager()) {
    isGlobal = context.setGlobalContextManager(manager);
  }
  return isGlobal;
}

/** The active context: the global context manager's, falling back to
 * Encore's own when the global has none. */
export function activeContext(): Context {
  const ctx = context.active();
  return isGlobal || ctx !== ROOT_CONTEXT ? ctx : manager.active();
}

/** Runs `fn` with `ctx` active, in Encore's context manager too when it is
 * not the global. */
export function withContext<T>(ctx: Context, fn: () => T): T {
  return isGlobal
    ? context.with(ctx, fn)
    : context.with(ctx, () => manager.with(ctx, fn));
}
