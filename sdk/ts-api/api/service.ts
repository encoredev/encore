import type {Middleware} from './middleware';

/** Configuration for a service's runtime behavior (default-exported from `index.ts`). */
export interface ServiceOptions {
  /** Middleware wrapping the service's endpoints, executed in order (first is outermost). */
  middlewares?: Middleware[];
}

/**
 * Configures runtime options (such as middleware) for a service declared in
 * `encore.service.json`. Default-export an instance from the service's
 * `index.ts`:
 *
 * ```ts
 * export default new Service({ middlewares: [log] });
 * ```
 *
 * The Encore v1 signature `new Service("users", { … })` is also accepted;
 * the name must match the service name in `encore.service.json`.
 */
export class Service {
  /** Optional service name passed to the constructor. */
  readonly name?: string;
  /** Service configuration options. */
  readonly cfg: ServiceOptions;

  constructor(options?: ServiceOptions);
  constructor(name: string, options?: ServiceOptions);
  constructor(a?: string | ServiceOptions, b?: ServiceOptions) {
    if (typeof a === 'string') {
      this.name = a;
      this.cfg = b ?? {};
    } else {
      this.cfg = a ?? {};
    }
    const mws = this.cfg.middlewares;
    if (mws !== undefined) {
      if (!Array.isArray(mws)) {
        throw new TypeError('Service: middlewares must be an array');
      }
      mws.forEach((mw, i) => {
        if (typeof mw !== 'function') {
          throw new TypeError(
            `Service: middlewares[${i}] is not a middleware; create it with middleware()`,
          );
        }
      });
    }
  }
}

/** Registered symbol marking Service instances across multiple copies of this package. */
const SERVICE = Symbol.for('encore.dev/api.service');
Object.defineProperty(Service.prototype, SERVICE, {value: true});

/** Reports whether `value` is a {@link Service} instance. */
export function isService(value: unknown): value is Service {
  return (
    value instanceof Service ||
    (typeof value === 'object' &&
      value !== null &&
      (value as any)[SERVICE] === true)
  );
}
