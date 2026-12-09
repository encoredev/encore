// Bundles protoc-gen-es, with what it imports, into the one CommonJS script
// the protoc-gen/es component holds: `node bundle.mjs <out>`. Run from this
// directory, after `npm ci`, by .github/scripts/components.py, which packs it.
import * as esbuild from "esbuild";
import { fileURLToPath } from "node:url";

const here = fileURLToPath(new URL(".", import.meta.url));
const stub = fileURLToPath(new URL("stub.cjs", import.meta.url));

await esbuild.build({
  absWorkingDir: here,
  entryPoints: ["entry.cjs"],
  outfile: process.argv[2],
  bundle: true,
  platform: "node",
  format: "cjs",
  target: "node18",
  minify: true,
  banner: { js: "#!/usr/bin/env node" },
  // The packages' licence comments, gathered at the end.
  legalComments: "eof",
  logLevel: "warning",
  plugins: [
    {
      name: "stub-typescript",
      setup(build) {
        build.onResolve({ filter: /^(typescript|@typescript\/vfs)$/ }, () => ({ path: stub }));
      },
    },
  ],
});
