/**
 * Per-test infrastructure under vitest: `test.setupFiles:
 * ["@encore.dev/sdk/testing/vitest"]` in the vitest config.
 *
 * @module
 */
import '../internal/testing/runner';
// eslint-disable-next-line @typescript-eslint/ban-ts-comment -- an error in the build, which has no vitest
// @ts-ignore: vitest's own module, there when vitest runs this.
import {afterAll, afterEach, beforeEach} from 'vitest';
import {setup} from './mod';

setup({beforeEach, afterEach, afterAll});
