/**
 * Per-test infrastructure under `bun test`: `[test] preload =
 * ["@encore.dev/sdk/testing/bun"]` in `bunfig.toml`.
 *
 * @module
 */
import '../internal/testing/runner';
// eslint-disable-next-line @typescript-eslint/ban-ts-comment -- an error in the build only, without bun's types
// @ts-ignore: bun's own module, there when bun runs this.
import {afterAll, afterEach, beforeEach} from 'bun:test';
import {setup} from './mod';

setup({beforeEach, afterEach, afterAll});
