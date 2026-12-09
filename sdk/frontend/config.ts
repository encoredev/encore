/**
 * Gateway base URL handling.
 *
 * A generated Gateway Client is given its gateway's base URL as the `baseURL`
 * client option, from wherever the app has it (such as a bundler environment
 * variable Encore sets, a config endpoint, or `window.location.origin`), e.g.:
 * `new Client({ baseURL: import.meta.env.VITE_ENCORE_GATEWAY_URL_API })`.
 */

/**
 * Checks a Gateway Client's `baseURL` option and returns it without trailing
 * slashes. Throws if it is missing or empty, naming the gateway, for callers
 * the type checker does not reach (plain JavaScript, a variable not set).
 *
 * @param gateway - The gateway name, e.g. `"api"`.
 * @param baseURL - The client's `baseURL` option.
 */
export function resolveBaseURL(gateway: string, baseURL: string | undefined): string {
  if (baseURL === undefined || baseURL === "") {
    throw new Error(
      `no base URL for gateway "${gateway}": pass baseURL in the client options, ` +
        `e.g. new Client({ baseURL: import.meta.env.VITE_ENCORE_GATEWAY_URL_${gatewayVarName(gateway)} })`,
    );
  }
  return baseURL.replace(/\/+$/, "");
}

/** The gateway's part of its URL variable's name: uppercased, `-` as `_` (ADR 0018). */
function gatewayVarName(gateway: string): string {
  return gateway.replace(/-/g, "_").toUpperCase();
}
