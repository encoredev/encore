/**
 * Returns the `host:port` address the service should listen on.
 *
 * Reads `ENCORE_LISTEN_ADDR` when set by Encore, otherwise `0.0.0.0:PORT`
 * (defaulting `PORT` to `8080`).
 */
export function listenAddr(): string {
  const addr = process.env.ENCORE_LISTEN_ADDR;
  if (addr) return addr;
  const port = process.env.PORT || '8080';
  return `0.0.0.0:${port}`;
}
