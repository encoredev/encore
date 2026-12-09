import { defineConfig } from "vite";

// `encore run` launches this Vite dev server as a *static* Encore frontend
// (see encore.frontend.json) when the browser first opens its stable origin,
// and hands it PORT / ENCORE_LISTEN_ADDR: the port Encore forwards that origin
// to.
//
// Vite ignores PORT by default, so we read it here and bind the exact port
// Encore expects. `strictPort` makes a mismatch fail loudly instead of vite
// silently drifting to the next free port (where Encore's readiness probe
// would never find it).
//
// Where the "api" gateway is is this app's to say: API_URL, else its local
// address.
// Its path on the app port, which resolves from server-side code wherever
// `api.localhost` does not.
const gateway = process.env.API_URL ?? "http://localhost:4000/api";

export default defineConfig({
  // Dev and test sessions can serve this checkout concurrently.
  cacheDir: process.env.PORT ? `node_modules/.vite-encore/${process.env.PORT}` : undefined,
  server: {
    host: "127.0.0.1",
    port: Number(process.env.PORT) || 5173,
    strictPort: true,
    // Proxy same-origin `/api/*` to the gateway so the browser never makes a
    // cross-origin request — the backend services set no CORS headers.
    // `/api/greetings` reaches the TypeScript service's `GET /greetings`.
    proxy: {
      "/api": {
        target: gateway,
        changeOrigin: true,
        rewrite: (path) => path.replace(/^\/api/, ""),
      },
    },
  },
});
