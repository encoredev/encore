/**
 * The environment the application runs in: its metadata, and its services,
 * API gateways and frontends.
 *
 * {@link service}, {@link gateway} and {@link frontend} describe a component
 * of the app as the current environment reaches it. Each `url` has no trailing
 * slash, so paths can be appended directly:
 *
 * ```ts
 * import {fetch} from '@encore.dev/sdk/clients';
 * import {frontend, gateway, service} from '@encore.dev/sdk/env';
 *
 * const order = await fetch(`${service('orders').url}/orders/1`);
 * const callback = `${gateway('api').url}/webhooks/stripe`;
 * const reset = `${frontend('web').url}/reset?token=${token}`;
 * ```
 *
 * To call another service, `serviceClient` of `@encore.dev/sdk/clients` gives
 * a client whose `fetch` takes service-relative paths. {@link appMeta}
 * describes the application, its environment, build and deployment.
 *
 * ## Static dependencies
 *
 * Calling {@link service}, {@link gateway} or {@link frontend} registers a
 * dependency from the calling service to the component it names. Because
 * Encore resolves these references statically, the name must be a string
 * literal matching the component's declared name, the function must be
 * called directly (not stored in a variable or passed around), and the call
 * must appear inside a service. What the call returns can be used freely.
 *
 * Encore gives a service every component its code names, so a lookup that
 * finds none is a bug in the deployment: it throws.
 *
 * @module
 */

import {recordOrigin} from '../internal/fetch';
import * as runtime from '../internal/runtime/mod';

export {appMeta} from '../app_meta';
export type {
  AppMeta,
  BuildMeta,
  CloudProvider,
  DeployMeta,
  EnvironmentMeta,
  EnvironmentType,
  HostedService,
} from '../app_meta';

/**
 * An environment set expression selecting a subset of environments, parsed and
 * validated statically by Encore at compile time.
 *
 * @example
 *  "production"
 *  "production | development"
 *  "production | name(staging)"
 *  "deployed ~ preview"
 *  'name(glob:"pr-*")'
 */
export type EnvSet = string;

/** Describes a service of the application and where it is reached. */
export interface ServiceMeta {
  /** The service name as declared by the application. */
  name: string;

  /**
   * The base URL at which the service is reached from this process, without
   * a trailing slash. Requests to it made with `fetch` or `serviceClient` of
   * `@encore.dev/sdk/clients` carry the active trace and Request Context.
   */
  url: string;
}

/** Describes an API gateway serving the application. */
export interface GatewayMeta {
  /** The gateway name as declared by the application. */
  name: string;

  /**
   * The primary URL at which this gateway is reached (the first entry in
   * `origins`), without a trailing slash.
   */
  url: string;

  /**
   * All origins at which the gateway is reached in this environment
   * (`scheme://host[:port]`). The first entry is the primary `url`. Subsequent
   * entries may be wildcard patterns (such as `https://*.example.com`) or `*`,
   * which makes this gateway handle requests that no other origin matches.
   */
  origins: string[];
}

/** Describes a frontend of the application and where it is reached. */
export interface FrontendMeta {
  /** The frontend name (or the hosting service's name for a service-hosted frontend). */
  name: string;

  /**
   * The primary URL at which the frontend is reached (the first entry in
   * `origins`), without a trailing slash.
   */
  url: string;

  /**
   * All origins at which the frontend is reached in this environment. The first
   * entry is the primary `url`; subsequent entries may be wildcard patterns
   * such as `https://*.example.com`.
   */
  origins: string[];
}

// Only configured bases enter this map, after registering their origins.
const serviceUrls = new Map<string, string>();

/**
 * Describes `name`, a service of the app, as this process reaches it: its
 * `url` is its base URL, without a trailing slash (so paths can be appended
 * directly, e.g. `` `${service("orders").url}/orders/1` ``).
 *
 * Throws if `name` is unknown to this process (either no such service exists
 * or service discovery was not configured).
 *
 * @example
 *  import {fetch} from "@encore.dev/sdk/clients";
 *  import {service} from "@encore.dev/sdk/env";
 *  const res = await fetch(`${service("orders").url}/orders/1`);
 */
export function service(name: string): ServiceMeta {
  const base = runtime.runtimeConfig().services[name];
  if (base === undefined) {
    throw new Error(`encore: unknown service ${JSON.stringify(name)}`);
  }
  let url = serviceUrls.get(base);
  if (url === undefined) {
    recordOrigin(base);
    url = base.replace(/\/+$/, '');
    serviceUrls.set(base, url);
  }
  return {name, url};
}

/**
 * Describes `name`, an API gateway of the app, as this environment serves it.
 * Its `url` is its first origin, without a trailing slash (so paths can be
 * appended directly, e.g. `` `${gateway("api").url}/webhooks/stripe` ``).
 *
 * The name must match the gateway's declared name in `encore.gateway.json` (or
 * the hosting service's name): for example, `"public_api"` will not match
 * `"public-api"`.
 *
 * To call other services within the same application, use
 * `@encore.dev/sdk/clients` instead of going through a gateway.
 *
 * Throws if no URL is available for `name` — either because no gateway with
 * that name exists in the app (which Encore's parser reports) or because no
 * origins are configured for it in this environment.
 *
 * The result is shared between calls, so callers must not mutate it.
 *
 * @example
 *  import {gateway} from "@encore.dev/sdk/env";
 *  const api = gateway("api").url;
 */
export function gateway(name: string): GatewayMeta {
  const gw = components().gateways[name];
  if (gw === undefined) {
    throw new Error(
      `encore: no URL is known for gateway ${JSON.stringify(name)}: ` +
        'no gateway with that name exists in this app',
    );
  }
  if (!gw.url) {
    throw new Error(
      `encore: no URL is known for gateway ${JSON.stringify(name)}: ` +
        'no origins are configured for it in this environment',
    );
  }
  return gw;
}

/**
 * Describes `name`, a frontend of the app, as this environment serves it. Its
 * `url` is its first origin, without a trailing slash (so paths can be
 * appended directly, e.g. `` `${frontend("web").url}/reset` ``).
 *
 * The name must match the frontend's declared name in `encore.frontend.json`
 * (or the hosting service's name): for example, `"web_app"` will not match
 * `"web-app"`.
 *
 * Throws if no URL is available for `name` — either because no frontend with
 * that name exists in the app (which Encore's parser reports) or because no
 * origins are configured for it in this environment.
 *
 * The result is shared between calls, so callers must not mutate it.
 *
 * @example
 *  import {frontend} from "@encore.dev/sdk/env";
 *  const home = frontend("web").url;
 */
export function frontend(name: string): FrontendMeta {
  const fe = components().frontends[name];
  if (fe === undefined || !fe.url) {
    throw new Error(
      `encore: no URL is known for frontend ${JSON.stringify(name)}: ` +
        'no frontend with that name exists, or no origins are configured for it in this environment',
    );
  }
  return fe;
}

/** The gateways and frontends the runtime gives this service, by name. */
interface Components {
  gateways: Record<string, GatewayMeta>;
  frontends: Record<string, FrontendMeta>;
}

let cached: Components | null = null;

/** The runtime's components, read on first use, each `url` its first origin
 * without a trailing slash. */
function components(): Components {
  if (cached === null) {
    const rt = runtime.RT.components();
    cached = {
      gateways: withUrls(rt.gateways),
      frontends: withUrls(rt.frontends),
    };
  }
  return cached;
}

function withUrls(
  byName: Record<string, {name: string; origins: string[]}>,
): Record<string, GatewayMeta & FrontendMeta> {
  const out: Record<string, GatewayMeta & FrontendMeta> = {};
  for (const [key, c] of Object.entries(byName)) {
    out[key] = {
      name: c.name,
      url: c.origins[0]?.replace(/\/+$/, '') ?? '',
      origins: c.origins,
    };
  }
  return out;
}
