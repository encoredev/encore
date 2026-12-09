import {writeSync} from 'node:fs';

const STDERR = 2;
const sleep = new Int32Array(new SharedArrayBuffer(4));

/**
 * Writes `buf` to stderr synchronously, so no line is lost on
 * `process.exit` or a crash. `process.stderr.write` is asynchronous for pipes
 * on POSIX under Node, and the process manager reads stderr through one.
 * When the pipe is full (EAGAIN on a non-blocking descriptor) the write is
 * retried, blocking the caller like a blocking write would; other errors
 * drop the line.
 */
export function writeStderr(buf: Uint8Array): void {
  let off = 0;
  while (off < buf.length) {
    try {
      off += writeSync(STDERR, buf, off);
    } catch (err) {
      if ((err as NodeJS.ErrnoException).code !== 'EAGAIN') return;
      Atomics.wait(sleep, 0, 0, 1);
    }
  }
}
