/**
 * Per-test infrastructure under jest: `setupFilesAfterEnv:
 * ["@encore.dev/sdk/testing/jest"]` in the jest config.
 *
 * @module
 */
import '../internal/testing/runner';
import {setup, type Hooks} from './mod';

// jest's hooks are globals.
setup(globalThis as unknown as Hooks);
