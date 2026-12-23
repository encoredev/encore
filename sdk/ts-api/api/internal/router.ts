// Routes requests to endpoints by HTTP method and path. A path consists of
// `/`-separated segments, each a literal or `{param}`, with an optional final
// `{*name}` wildcard capturing the rest of the path. Literals take precedence
// over parameters, and both take precedence over wildcards. Routes share a
// parameter position regardless of parameter name, matching the gateway router
// and Encore v1: each route assigns its own names to the captured values.

/** One segment of a route path. */
type Segment = {literal: string} | {param: string} | {wildcard: string};

/** Parses a route path into segments, throwing if the path is invalid. */
export function parsePath(path: string): Segment[] {
  if (!path.startsWith('/')) {
    throw new Error(`path ${JSON.stringify(path)} must start with "/"`);
  }
  if (path === '/') return [];
  const seen = new Set<string>();
  const segs = path.slice(1).split('/');
  return segs.map((seg, i): Segment => {
    const w = /^\{\*([A-Za-z_][A-Za-z0-9_]*)\}$/.exec(seg);
    if (w) {
      const name = w[1]!;
      if (i !== segs.length - 1) {
        throw new Error(
          `path ${JSON.stringify(path)} has wildcard {*${name}} before the final segment`,
        );
      }
      if (seen.has(name)) {
        throw new Error(
          `path ${JSON.stringify(path)} defines parameter {${name}} more than once`,
        );
      }
      return {wildcard: name};
    }
    const m = /^\{([A-Za-z_][A-Za-z0-9_]*)\}$/.exec(seg);
    if (m) {
      const name = m[1]!;
      if (seen.has(name)) {
        throw new Error(
          `path ${JSON.stringify(path)} defines parameter {${name}} more than once`,
        );
      }
      seen.add(name);
      return {param: name};
    }
    if (/[{}]/.test(seg) || seg.startsWith(':') || seg.startsWith('*')) {
      throw new Error(
        `path ${JSON.stringify(path)} has invalid segment ${JSON.stringify(seg)}; expected a literal or {param}`,
      );
    }
    return {literal: seg};
  });
}

interface Node<T> {
  literals: Map<string, Node<T>>;
  /** Parameter child at this position, shared across routes regardless of name. */
  param?: Node<T>;
  /** Wildcard child ending here, capturing the remainder of the path. */
  wildcard?: Node<T>;
  /** Routes terminating at this node, keyed by HTTP method, with parameter
   * and wildcard names in path order. */
  methods: Map<string, {route: T; names: string[]}>;
  /** First route path registered at this node, used in error messages. */
  path?: string;
}

function node<T>(): Node<T> {
  return {literals: new Map(), methods: new Map()};
}

/** Result of matching a request against the router. */
export type Match<T> =
  | {route: T; params: Record<string, string>}
  /** The path matched a route, but not for the requested HTTP method. */
  | {route?: undefined; allowed: string[]}
  | undefined;

export class Router<T> {
  private readonly root: Node<T> = node();

  /** Registers `route` for `methods` and `path`. Throws if any method/path
   * conflicts with a previously registered route. */
  add(methods: string[], path: string, route: T): void {
    let n = this.root;
    const names: string[] = [];
    for (const seg of parsePath(path)) {
      if ('wildcard' in seg) {
        names.push(seg.wildcard);
        n = n.wildcard ??= node();
      } else if ('literal' in seg) {
        let next = n.literals.get(seg.literal);
        if (!next) n.literals.set(seg.literal, (next = node()));
        n = next;
      } else {
        names.push(seg.param);
        n = n.param ??= node();
      }
    }
    for (const m of methods) {
      if (n.methods.has(m)) {
        throw new Error(
          `duplicate route ${m} ${path} (conflicts with ${m} ${n.path ?? path})`,
        );
      }
      n.methods.set(m, {route, names});
    }
    n.path ??= path;
  }

  /** Matches `method` and `path` against registered routes. `HEAD` requests
   * fall back to a `GET` route if no `HEAD` route is registered. */
  match(method: string, path: string): Match<T> {
    if (!path.startsWith('/')) return undefined;
    const values: string[] = [];
    let found: Node<T>[];
    if (path === '/') {
      // The root is also the empty remainder of a root wildcard, which takes
      // the methods no route at the root does, as in the gateway router.
      found = [this.root, this.root.wildcard].filter(
        n => n !== undefined && n.methods.size > 0,
      ) as Node<T>[];
      values.push('');
    } else {
      const n = this.find(this.root, path.slice(1).split('/'), 0, values);
      found = n ? [n] : [];
    }
    if (found.length === 0) return undefined;
    let entry: {route: T; names: string[]} | undefined;
    for (const n of found) {
      entry ??=
        n.methods.get(method) ??
        (method === 'HEAD' ? n.methods.get('GET') : undefined);
    }
    if (entry === undefined) {
      const allowed = new Set(found.flatMap(n => [...n.methods.keys()]));
      return {allowed: [...allowed].sort()};
    }
    const params: Record<string, string> = {};
    entry.names.forEach((name, i) => {
      params[name] = values[i]!;
    });
    return {route: entry.route, params};
  }

  private find(
    n: Node<T>,
    segs: string[],
    i: number,
    values: string[],
  ): Node<T> | undefined {
    if (i === segs.length) return n.methods.size > 0 ? n : undefined;
    const seg = segs[i]!;
    let decoded: string;
    try {
      decoded = seg.includes('%') ? decodeURIComponent(seg) : seg;
    } catch {
      return undefined;
    }
    const lit = n.literals.get(decoded);
    if (lit) {
      const found = this.find(lit, segs, i + 1, values);
      if (found) return found;
    }
    if (n.param && seg !== '') {
      values.push(decoded);
      const found = this.find(n.param, segs, i + 1, values);
      if (found) return found;
      values.pop();
    }
    // Capture the rest of the path, including slashes (empty after a trailing slash).
    if (n.wildcard && n.wildcard.methods.size > 0) {
      let value: string;
      try {
        value = segs.slice(i).map(decodeURIComponent).join('/');
      } catch {
        return undefined;
      }
      values.push(value);
      return n.wildcard;
    }
    return undefined;
  }
}
