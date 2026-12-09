/**
 * Per-test infrastructure under `node --test`: `import
 * "@encore.dev/sdk/testing/node"` at the top of each test file, before
 * anything else.
 *
 * @module
 */
import '../internal/testing/runner';
import {after, afterEach, beforeEach} from 'node:test';
import {setup} from './mod';

setup({beforeEach, afterEach, afterAll: after});
