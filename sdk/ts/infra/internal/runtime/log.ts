import log from '../../log';
import type {Logger} from '../../log/logger';

/** SDK diagnostics retain their module target. */
export function sdkLogger(target: string): Logger {
  return log.withRuntimeTarget(target);
}
