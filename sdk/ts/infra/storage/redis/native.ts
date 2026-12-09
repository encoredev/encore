import * as runtime from '../../internal/runtime/mod';
import {currentScope} from '../../internal/testing/scope';

/**
 * The native handle of the database `name`: where the SDK meets the runtime,
 * and what its tests stand in for.
 *
 * @internal
 */
export function openDatabase(name: string): runtime.RedisDatabase {
  return runtime.RT.redisDatabase(name);
}

/**
 * The current test's instance of the database `name`, in test mode; `null`
 * for the process's own.
 *
 * @internal
 */
export function testDatabase(name: string): runtime.RedisDatabase | null {
  return currentScope()?.redisDatabase(name) ?? null;
}
