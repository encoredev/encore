/**
 * Matchers that select which requests trigger a middleware.
 *
 * Encore evaluates every {@link Matcher} natively before a request reaches
 * JavaScript, so unmatched requests incur no JS overhead. Matchers inspect the
 * original client request — header edits by earlier middleware do not affect
 * which later middleware run — and a middleware does not need to read a field
 * in order to match on it.
 *
 * Combine matchers with `.and()`, `.or()`, and `.not()`, or with {@link allOf},
 * {@link anyOf}, and {@link not}:
 *
 * ```typescript
 * import { match } from "@encore.dev/sdk/gateway";
 *
 * const admin = match.pathPrefix("/admin").and(match.method("OPTIONS").not());
 * const bearer = match.header("authorization", match.prefix("Bearer "));
 * const either = match.service("billing", "orders").or(match.route("GET", "/users/{id}"));
 * ```
 *
 * @module
 */

/** Serialized matcher or condition JSON consumed by the gateway core. */
type Expr = Record<string, unknown>;

/**
 * A predicate over incoming requests (by service, route, method, path,
 * headers, query parameters, or cookies). Construct matchers using the
 * functions in this module.
 */
export class Matcher {
  /** @internal */
  readonly expr: Expr;

  /** @internal */
  constructor(expr: Expr) {
    this.expr = expr;
  }

  /** Matches requests that satisfy both this matcher and `other`. */
  and(other: Matcher): Matcher {
    return allOf(this, other);
  }

  /** Matches requests that satisfy either this matcher or `other`. */
  or(other: Matcher): Matcher {
    return anyOf(this, other);
  }

  /** Matches requests that do not satisfy this matcher. */
  not(): Matcher {
    return not(this);
  }

  /** Serializes the matcher to the gateway core's JSON format. */
  toJSON(): Expr {
    return this.expr;
  }
}

/**
 * A value condition for {@link header}, {@link query}, or {@link cookie}.
 * When a field appears multiple times, any condition other than {@link absent}
 * matches if at least one value satisfies it. Construct conditions using the
 * functions in this module.
 */
export class Cond {
  /** @internal */
  readonly expr: Expr;

  /** @internal */
  constructor(expr: Expr) {
    this.expr = expr;
  }

  /** Serializes the condition to the gateway core's JSON format. */
  toJSON(): Expr {
    return this.expr;
  }
}

function matchers(what: string, ms: readonly Matcher[]): Expr[] {
  return ms.map(m => {
    if (!(m instanceof Matcher)) {
      throw new TypeError(
        `match.${what} expects Matcher arguments, got ${describe(m)}`,
      );
    }
    return m.expr;
  });
}

function strings(what: string, values: readonly string[]): string[] {
  for (const v of values) {
    if (typeof v !== 'string') {
      throw new TypeError(
        `match.${what} expects string arguments, got ${describe(v)}`,
      );
    }
  }
  return [...values];
}

function describe(v: unknown): string {
  return v === null
    ? 'null'
    : typeof v === 'object'
      ? v.constructor.name
      : typeof v;
}

/** Matches requests that satisfy every matcher in `ms` (matches all requests when empty). */
export function allOf(...ms: Matcher[]): Matcher {
  return new Matcher({all: matchers('allOf', ms)});
}

/** Matches requests that satisfy at least one matcher in `ms` (matches no requests when empty). */
export function anyOf(...ms: Matcher[]): Matcher {
  return new Matcher({anyOf: matchers('anyOf', ms)});
}

/** Matches requests that do not satisfy `m` (equivalent to `m.not()`). */
export function not(m: Matcher): Matcher {
  return new Matcher({not: matchers('not', [m])[0]});
}

/** Matches requests routed to any of the given `services`. */
export function service(...services: string[]): Matcher {
  return new Matcher({service: strings('service', services)});
}

/**
 * Matches requests routed to the route matching `template` (e.g.
 * `/users/{id}`) and `method` (or any HTTP method if `method` is `undefined`).
 * Path parameter names are ignored, matching router behavior (`/users/{userId}`
 * matches the same route). A `method` of `"GET"` matches `HEAD` requests too,
 * as for `method()`.
 */
export function route(method: string | undefined, template: string): Matcher {
  return new Matcher({
    route: method === undefined ? {template} : {method, template},
  });
}

/**
 * Matches requests using any of the given HTTP `methods` (e.g. `"POST"`).
 * `"GET"` matches `HEAD` requests too, since services answer `HEAD` with the
 * `GET` handler; the middleware still sees `HEAD` as the request's method.
 */
export function method(...methods: string[]): Matcher {
  return new Matcher({method: strings('method', methods)});
}

/**
 * Matches requests whose path equals `path`. Paths are matched as the router
 * matches them, each segment percent-decoded (`/a%3Ab` is `/a:b`), so write
 * `path` decoded too. Trailing slashes are ignored, matching router behavior.
 */
export function path(path: string): Matcher {
  return new Matcher({path: {exact: path}});
}

/**
 * Matches requests whose path starts with `prefix` on whole-segment boundaries
 * (for example, `/admin` matches `/admin` and `/admin/users`, but not
 * `/administrators`). Like {@link path}, it matches the path with each segment
 * percent-decoded, so write `prefix` decoded too.
 */
export function pathPrefix(prefix: string): Matcher {
  return new Matcher({path: {prefix}});
}

/**
 * Matches requests whose path matches `glob`, where `*` matches a single path
 * segment and `**` matches zero or more segments (e.g. `/users/*` matches
 * `/users/1`, and `/users/**` matches `/users` and `/users/1/posts/2`). Like
 * {@link path}, it matches the path with each segment percent-decoded, so
 * write `glob` decoded too.
 */
export function pathGlob(glob: string): Matcher {
  return new Matcher({path: {glob}});
}

function field(kind: string, name: string, cond: Cond | undefined): Matcher {
  const c = cond ?? present();
  if (!(c instanceof Cond)) {
    throw new TypeError(`match.${kind} expects a Cond, got ${describe(c)}`);
  }
  return new Matcher({[kind]: {name, cond: c.expr}});
}

/**
 * Matches requests whose header `name` satisfies `cond`, or is present when
 * `cond` is omitted. Header names are case-insensitive; values are compared as
 * sent.
 */
export function header(name: string, cond?: Cond): Matcher {
  return field('header', name, cond);
}

/**
 * Matches requests whose query parameter `name` satisfies `cond`, or is
 * present when `cond` is omitted. Parameter names are case-sensitive; values
 * are percent-decoded before comparison.
 */
export function query(name: string, cond?: Cond): Matcher {
  return field('query', name, cond);
}

/**
 * Matches requests whose cookie `name` satisfies `cond`, or is present when
 * `cond` is omitted. Cookie names are case-sensitive; values are compared as
 * sent.
 */
export function cookie(name: string, cond?: Cond): Matcher {
  return field('cookie', name, cond);
}

/** Matches when the field is present. */
export function present(): Cond {
  return new Cond({present: true});
}

/** Matches when the field is absent. */
export function absent(): Cond {
  return new Cond({absent: true});
}

/** Matches when the field equals `value`. */
export function equals(value: string): Cond {
  return new Cond({equals: value});
}

/** Matches when the field starts with `prefix` (e.g. `"Bearer "`). */
export function prefix(prefix: string): Cond {
  return new Cond({prefix});
}

/** Matches when the field equals one of `values`. */
export function oneOf(...values: string[]): Cond {
  return new Cond({oneOf: strings('oneOf', values)});
}

/**
 * Matches when `pattern` matches the field's entire value. Uses RE2 syntax
 * (not JavaScript RegExp syntax) because Encore evaluates it natively. An
 * invalid pattern causes `serve` to reject.
 */
export function regex(pattern: string): Cond {
  return new Cond({regex: pattern});
}
