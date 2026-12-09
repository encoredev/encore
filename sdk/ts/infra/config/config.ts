import * as runtime from '../internal/runtime/mod';
import {lookupScope, testMode, type Scope} from '../internal/testing/scope';
import {secretOfField} from './secrets';
import {build} from './value';

export {Duration} from './value';

/**
 * A typed configuration value defined in config files alongside your code and
 * hot-reloaded while the app runs. Call the handle to read the current value.
 *
 * Declare a config with {@link config}, passing its TypeScript type as the
 * type argument. Encore derives a schema from that type and validates config
 * files against it before delivering values to your code.
 *
 * ```ts
 * import { config, type Min, type Max, type Duration } from "@encore.dev/sdk/config";
 *
 * interface Checkout {
 *   // Maximum number of items in an order.
 *   maxItems: number & Int & Min<1> & Max<500>;
 *   currencies?: string[];
 *   paymentTimeout: Duration;
 * }
 *
 * export const checkout = config<Checkout>("checkout");
 *
 * if (items.length > checkout().maxItems) { ... }
 * ```
 *
 * # Config files
 *
 * Values live in a file named after the config — `checkout.config.toml` or
 * `.json` — next to the declaring service's `encore.service.json` (or next to
 * `encore.app.json` for a shared or global config). Environment-specific
 * overlay files override the base file:
 * - `checkout.production.config.toml` for all environments of a given type
 * - `checkout.@prod-eu.config.toml` for a single named environment
 * - `checkout.user.config.toml` (gitignored) for local overrides during
 *   `encore run` (ignored in tests)
 *
 * Calling the config returns a snapshot that remains the same object until the
 * value changes. Because values can update at runtime without a restart, call
 * the config where you use it rather than caching the result, or subscribe
 * with {@link Config.onChange}.
 */
export interface Config<T> {
  /** Returns the current config value. */
  (): T;

  /** The name the config was declared with. */
  readonly name: string;

  /**
   * Registers a `listener` invoked whenever the config value changes while the
   * app is running. Returns an unsubscribe function (the subscription stays
   * active even if you discard the returned function). Rapid updates are
   * coalesced so the listener receives the latest value once. Does not keep
   * the process alive.
   */
  onChange(listener: (value: T) => void): () => void;
}

/** Options for declaring a config with {@link config}. */
export interface ConfigOptions {
  /**
   * Controls which services own and can read the config. Must be a string
   * literal so Encore can resolve it statically:
   *
   * - `"service"` (default): scoped to the declaring service, which has its
   *   own value. Two services may declare configs with the same name. Must be
   *   declared inside a service.
   * - `"shared"`: app-wide with a single value; each service that reads it is
   *   recorded as a consumer. May be declared outside a service.
   * - `"global"`: app-wide with a single value available to every service
   *   without tracking per-service usage. May be declared outside a service.
   *
   * Each config name has a single scope across the app, just like secrets: a
   * name declared as `shared` or `global` cannot also be declared as a
   * service-scoped config.
   */
  scope?: 'service' | 'shared' | 'global';

  /**
   * Static string-literal tags that classify the config for policy checks
   * (e.g. `{data: "pci"}`). Keys and values may contain lowercase letters,
   * digits, `_`, and `-`, up to 63 characters. Keys must start with a letter
   * and cannot start with the reserved prefix `encore`. At most 32 tags.
   */
  tags?: Record<string, string>;
}

/**
 * Declares a {@link Config}, scoped by default to the declaring service (see
 * {@link ConfigOptions.scope}). Must be a module-level `export const` with a
 * string-literal name.
 *
 * @example
 * ```ts
 * // A config shared by several services.
 * export const flags = config<Flags>("flags", {scope: "shared"});
 * ```
 */
export function config<T>(
  name: string,
  // The options are Encore's parser's to read: a config is read by name
  // whatever its scope, a name having one scope across the app.
  // eslint-disable-next-line @typescript-eslint/no-unused-vars
  opts?: ConfigOptions,
): Config<T> {
  const handle = makeConfig<T>(name, runtime.RT.config(name));
  names.set(handle, name);
  return handle;
}

/** The name of the config each handle reads. */
const names = new WeakMap<Config<any>, string>();

/**
 * Sets `cfg` to `value` for the given test `scope` after validating it against
 * the config's schema. For `@encore.dev/sdk/testing`.
 *
 * @internal
 */
export function setTestValue<T>(scope: Scope, cfg: Config<T>, value: T): void {
  const name = names.get(cfg);
  if (name === undefined) {
    throw new TypeError('setConfig requires a config declared with `config()`');
  }
  const json = JSON.stringify(value);
  if (json === undefined) {
    throw new TypeError(`config ${name}: value cannot be serialized to JSON`);
  }
  const prepared = JSON.parse(scope.native.setConfig(name, json));
  const impl = runtime.RT.config(name);
  const built =
    impl === null
      ? prepared
      : build(JSON.parse(impl.schema()), prepared, secretOfField);
  scope.configs.set(name, built);
}

/** The native handle to a config, when the runtime config has it. */
type Impl = NonNullable<ReturnType<typeof runtime.RT.config>>;

/**
 * The native watches not yet stopped. A watch stops when it is collected, and
 * a caller that drops the function `onChange` returns would otherwise leave
 * nothing that is sure to hold it: its calls could end at any collection.
 */
const watches = new Set<ReturnType<Impl['onChange']>>();

function makeConfig<T>(name: string, impl: Impl | null): Config<T> {
  let schema: Record<string, any> | undefined;
  let cached: {revision: number; value: T} | undefined;

  /** The value of one revision, built once for it. */
  const valueOf = (impl: Impl, revision: runtime.ConfigRevision): T => {
    if (cached?.revision === revision.number) return cached.value;
    schema ??= JSON.parse(impl.schema());
    const value = build(
      schema!,
      JSON.parse(revision.value),
      secretOfField,
    ) as T;
    // Only a newer revision replaces the snapshot: a listener may build one
    // that the value has since moved on from.
    if (cached === undefined || cached.revision < revision.number) {
      cached = {revision: revision.number, value};
    }
    return value;
  };

  const read = (): T => {
    if (testMode) {
      // The value the current test gave it, if it did.
      const configs = lookupScope()?.configs;
      if (configs?.has(name)) return configs.get(name) as T;
    }
    if (impl === null) {
      // No value at all: every field takes its default, which in TypeScript is
      // none. The runtime config has every config the app declares, so this
      // is an app run outside Encore.
      if (cached === undefined) cached = {revision: -1, value: {} as T};
      return cached.value;
    }
    if (cached === undefined || cached.revision !== impl.revision()) {
      return valueOf(impl, impl.current());
    }
    return cached.value;
  };

  const handle = (() => read()) as Config<T>;
  Object.defineProperty(handle, 'name', {value: name});
  handle.onChange = (listener: (value: T) => void) => {
    if (impl === null) return () => {};
    const watch = impl.onChange(revision => {
      // A later revision is on its way to this listener too: the latest is
      // the one it gets, once.
      if (revision.number < impl.revision()) return;
      // The revision it was told of, not the value now, which may have moved
      // on since.
      listener(valueOf(impl, revision));
    });
    watches.add(watch);
    return () => {
      if (watches.delete(watch)) watch.stop();
    };
  };
  return handle;
}

/**
 * Requires a `number` config field to be at least `N`, written as an
 * intersection (`number & Min<1>`). Validated by Encore against config files;
 * at runtime the field is a plain `number`.
 */
export type Min<N extends number> = {readonly '~encore.min'?: N};

/** Requires a `number` config field to be at most `N` (`number & Max<500>`). See {@link Min}. */
export type Max<N extends number> = {readonly '~encore.max'?: N};

/** Requires a `number` config field to be an integer (`number & Int`). See {@link Min}. */
export type Int = {readonly '~encore.int'?: true};

/** Requires a `string` config field to be at least `N` characters long (`string & MinLen<3>`). */
export type MinLen<N extends number> = {readonly '~encore.min_len'?: N};

/** Requires a `string` config field to be at most `N` characters long (`string & MaxLen<64>`). */
export type MaxLen<N extends number> = {readonly '~encore.max_len'?: N};

/** Requires a `string` config field to match the regular expression `S` (`string & Pattern<"^[A-Z]+$">`). */
export type Pattern<S extends string> = {readonly '~encore.pattern'?: S};

/** Requires an array config field to have at least `N` items (`string[] & MinItems<1>`). */
export type MinItems<N extends number> = {readonly '~encore.min_items'?: N};

/** Requires an array config field to have at most `N` items (`string[] & MaxItems<10>`). */
export type MaxItems<N extends number> = {readonly '~encore.max_items'?: N};
