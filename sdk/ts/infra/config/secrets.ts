import type {EnvSet} from '../env/mod';
import * as runtime from '../internal/runtime/mod';
import {lookupScope, testMode} from '../internal/testing/scope';
import {StringLiteral} from '../internal/utils/constraints';

/**
 * Represents a single secret loaded into the application. It is strongly typed
 * to its secret name so functions can require a specific secret.
 *
 * Use {@link AnySecret} to accept any secret regardless of its name.
 *
 * `T` is the secret's value type (only `string` is supported).
 *
 * @example
 *
 * function doFoo(s: Secret<"foo">): void {
 *   const foo = s();
 * }
 */
export interface Secret<Name extends string, T extends string = string> {
  /**
   * Returns the value of the secret.
   *
   * The value is loaded once per process and does not change while it is
   * running; updated values take effect when the service restarts.
   *
   * Locally (`encore run`, `encore test`), an unset secret returns `""` so
   * checks like `if (!apiKey())` can skip unconfigured integrations. In all
   * other environments, reading an unset secret throws an `Error` naming it.
   */
  (): T;

  /**
   * The name of the secret.
   */
  readonly name: Name;

  /**
   * Type brand used by Encore's parser to detect secret fields inside a config
   * type. Never set at runtime.
   *
   * When used in a config interface, `apiKey: Secret<"StripeKey">` references
   * the secret with that name in the config's scope (the declaring service for
   * a service config, or the app for a shared or global config). The secret
   * itself must still be declared with {@link secret}.
   */
  readonly '~encore.secret'?: true;
}

/**
 * Represents any {@link Secret} without requiring a specific name.
 */
export type AnySecret = Secret<string>;

/**
 * Represents an optional secret loaded into the application. Calling the
 * handle returns the secret's value when configured, or `undefined` when
 * unset (in both local and deployed environments).
 *
 * Use {@link AnyOptionalSecret} to accept any optional secret regardless of
 * its name.
 */
export interface OptionalSecret<
  Name extends string,
  T extends string = string,
> {
  /**
   * Returns the value of the secret, or `undefined` if it is not set.
   *
   * The value is loaded once per process and does not change while it is
   * running; updated values take effect when the service restarts.
   */
  (): T | undefined;

  /**
   * The name of the secret.
   */
  readonly name: Name;

  /**
   * Type brands used by Encore's parser to detect optional secret fields
   * inside a config type. Never set at runtime.
   */
  readonly '~encore.secret'?: true;
  readonly '~encore.optionalSecret'?: true;
}

/**
 * Represents any {@link OptionalSecret} without requiring a specific name.
 */
export type AnyOptionalSecret = OptionalSecret<string>;

/**
 * Options for declaring a secret with {@link secret}. Values must be literals
 * so Encore's parser can inspect them statically.
 */
export interface SecretOptions {
  /**
   * Controls which services own and can read the secret. Must be a string
   * literal so Encore can resolve it statically:
   *
   * - `"service"` (default): scoped to the declaring service. Two services may
   *   declare secrets with the same name and hold independent values, avoiding
   *   accidental collisions or silent reuse. Must be declared inside a
   *   service; Encore reports an error otherwise.
   * - `"shared"`: app-wide and readable from any service, with each reading
   *   service recorded as a consumer. May be declared outside a service. Use
   *   this only when multiple services genuinely share a value — widening a
   *   secret's scope later is easier than narrowing it.
   * - `"global"`: app-wide with a single value available to every service
   *   without requiring per-service grants. May be declared outside a service.
   */
  scope?: 'service' | 'shared' | 'global';

  /**
   * Human-readable description of the secret (what it is, who issues it, and
   * how to rotate it), displayed wherever secret values are managed. A doc
   * comment on the declaration takes precedence if both are present.
   */
  description?: string;

  /**
   * Static string-literal tags that classify the secret for policy checks
   * (e.g. `{data: "pci"}`). Keys and values may contain lowercase letters,
   * digits, `_`, and `-`, up to 63 characters. Keys must start with a letter
   * and cannot start with the reserved prefix `encore`. At most 32 tags.
   */
  tags?: Record<string, string>;
}

/**
 * Options for declaring an optional secret with {@link optionalSecret}. Values
 * must be literals so Encore's parser can inspect them statically.
 */
export interface OptionalSecretOptions extends SecretOptions {
  /**
   * Environments in which this optional secret is still required to be set for
   * deploys, using Encore's envset syntax (for example `"production"`,
   * `"production | name(staging)"`, or `"deployed ~ preview"`).
   * Omit to leave the secret optional in all environments.
   */
  requiredIn?: EnvSet;
}

/**
 * Declares a {@link Secret}, scoped by default to the declaring service. See
 * {@link SecretOptions.scope} for app-wide secrets.
 *
 * A doc comment on the declaration (or the `description` option) is shown
 * wherever secret values are managed.
 *
 * @example
 * ```ts
 * // Loading a single secret.
 * import {secret} from "@encore.dev/sdk/config";
 * const foo = secret("foo");
 * ```
 *
 * @example
 * ```ts
 * // A secret shared by several services.
 * import {secret} from "@encore.dev/sdk/config";
 * const signingKey = secret("SigningKey", {scope: "shared"});
 * ```
 *
 * @example
 * ```ts
 * // Documenting a secret.
 * const apiKey = secret("ApiKey", {
 *   description: "Issued by Acme Pay. Rotate it in their portal under Settings → API.",
 * });
 * ```
 */
export function secret<Name extends string>(
  name: StringLiteral<Name>,
  // The options are Encore's parser's to read: a secret is read by name
  // whatever its scope, a name having one scope across the app.
  // eslint-disable-next-line @typescript-eslint/no-unused-vars
  opts?: SecretOptions,
): Secret<Name> {
  return makeSecret<Secret<Name>>(name, runtime.RT.secret(name));
}

/**
 * Declares an {@link OptionalSecret}, scoped by default to the declaring
 * service. Unlike {@link secret}, an optional secret may be left unset in
 * environments not matched by `opts.requiredIn`, and returns `undefined` when
 * unset (in both local and deployed environments).
 *
 * @example
 * ```ts
 * import {optionalSecret} from "@encore.dev/sdk/config";
 * const slackWebhook = optionalSecret("SlackWebhook");
 * const resendKey = optionalSecret("ResendKey", {requiredIn: "production"});
 * ```
 */
export function optionalSecret<Name extends string>(
  name: StringLiteral<Name>,
  // eslint-disable-next-line @typescript-eslint/no-unused-vars
  opts?: OptionalSecretOptions,
): OptionalSecret<Name> {
  return makeOptionalSecret<OptionalSecret<Name>>(
    name,
    runtime.RT.secret(name),
  );
}

/**
 * Returns the secret handle referenced by a config's secret field placeholder.
 * Internal to the config module.
 *
 * @internal
 */
export function secretOfField(
  name: string,
  optional?: boolean,
): AnySecret | AnyOptionalSecret {
  const impl = runtime.RT.secret(name);
  return optional
    ? makeOptionalSecret<AnyOptionalSecret>(name, impl)
    : makeSecret<AnySecret>(name, impl);
}

/**
 * Builds the secret handle around an already-resolved implementation. `impl`
 * is null when the runtime config gives the service no secret of that name.
 */
function makeSecret<S extends AnySecret>(
  name: string,
  impl: ReturnType<typeof runtime.RT.secret>,
): S {
  // The runtime caches the bytes. Keep the decoded string on the handle.
  let cached: string | undefined;
  const secretObj = () => {
    // The value the current test gave it, if it did.
    const override = testMode ? lookupScope()?.native.secret(name) : null;
    if (override != null) return override.toString('utf8');
    if (impl === null) {
      // Unset locally: it reads as one set empty.
      if (runtime.RT.unsetSecretsReadEmpty()) return '';
      throw new Error(`secret ${name} is not set`);
    }
    return (cached ??= impl.cached());
  };

  secretObj.toString = () => {
    if (impl === null) {
      return `Secret<${name}>(not set)`;
    }
    return `Secret<${name}>(*********)`;
  };
  Object.defineProperty(secretObj, 'name', {value: name});

  return secretObj as unknown as S;
}

/**
 * Builds an optional secret handle around an already-resolved implementation.
 * Returns `undefined` when `impl` is null (whether locally or deployed).
 */
function makeOptionalSecret<S extends AnyOptionalSecret>(
  name: string,
  impl: ReturnType<typeof runtime.RT.secret>,
): S {
  let cached: string | undefined;
  const secretObj = () => {
    const override = testMode ? lookupScope()?.native.secret(name) : null;
    if (override != null) return override.toString('utf8');
    if (impl === null) return undefined;
    return (cached ??= impl.cached());
  };

  secretObj.toString = () => {
    if (impl === null) {
      return `OptionalSecret<${name}>(not set)`;
    }
    return `OptionalSecret<${name}>(*********)`;
  };
  Object.defineProperty(secretObj, 'name', {value: name});

  return secretObj as unknown as S;
}
