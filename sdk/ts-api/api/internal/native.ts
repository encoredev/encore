// Native request-decoding module (`encore-api.node`). Loaded lazily the first
// time a decoder is constructed, so code that only declares endpoints or calls
// them in unit tests never needs it.

import {existsSync} from 'node:fs';
import {createRequire} from 'node:module';
import {dirname, join} from 'node:path';
import {fileURLToPath} from 'node:url';

/** Compiled request decoder backed by the Rust `Decoder`. */
export interface NativeDecoder {
  /** Decodes an incoming HTTP request. `rawHeaders` is an alternating array of
   * header names and values, matching Node's `IncomingMessage.rawHeaders`. */
  decode(
    method: string,
    pathParams: Record<string, string>,
    query: string,
    rawHeaders: string[],
    body: Buffer | undefined,
  ): DecodeOutcome;
}

/** Compiled stream message decoder backed by the Rust `MessageDecoder`. */
export interface NativeMessageDecoder {
  decode(data: Buffer): DecodeOutcome;
}

export type DecodeOutcome =
  | {value: any; error?: undefined}
  | {value?: undefined; error: string; issues: {at: string; message: string}[]};

interface NativeModule {
  Decoder: new (encodingJson: string) => NativeDecoder;
  MessageDecoder: new (schemaJson: string) => NativeMessageDecoder;
  version(): string;
}

const LIB = 'encore-api.node';

/** Resolves the native library path from `ENCORE_API_RUNTIME_LIB`, or walks up
 * from this file looking for `encore-api.node` or `dist/encore-api.node`. */
function findLib(): string {
  const override = process.env.ENCORE_API_RUNTIME_LIB;
  if (override) return override;
  const start = dirname(fileURLToPath(import.meta.url));
  let dir = start;
  for (;;) {
    for (const candidate of [join(dir, LIB), join(dir, 'dist', LIB)]) {
      if (existsSync(candidate)) return candidate;
    }
    const parent = dirname(dir);
    if (parent === dir) {
      throw new Error(
        `@encore.dev/framework: could not find native module '${LIB}' in ${start} or any parent directory; set ENCORE_API_RUNTIME_LIB to its path`,
      );
    }
    dir = parent;
  }
}

let loaded: NativeModule | undefined;

/** Returns the native module, loading it on first use. */
export function native(): NativeModule {
  if (!loaded) {
    const require = createRequire(import.meta.url);
    loaded = require(findLib()) as NativeModule;
  }
  return loaded;
}
