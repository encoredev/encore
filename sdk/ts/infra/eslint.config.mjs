import js from '@eslint/js';
import {defineConfig} from 'eslint/config';
import prettier from 'eslint-config-prettier/flat';
import tseslint from 'typescript-eslint';

export default defineConfig(
  {ignores: ['node_modules/**', 'dist/**', 'internal/runtime/napi/**']},
  {
    files: ['**/*.{ts,cts,mts}'],
    extends: [js.configs.recommended, tseslint.configs.recommended],
    rules: {
      // Existing public SDK types and native boundaries use any. Changing these
      // contracts belongs in an API review, not the formatting migration.
      '@typescript-eslint/no-explicit-any': 'off',
      '@typescript-eslint/no-unused-vars': [
        'error',
        {
          argsIgnorePattern: '^_',
          varsIgnorePattern: '^_',
          caughtErrors: 'none',
        },
      ],
      '@typescript-eslint/explicit-member-accessibility': [
        'error',
        {
          accessibility: 'no-public',
          overrides: {parameterProperties: 'off'},
        },
      ],
      'no-restricted-syntax': [
        'error',
        {
          selector: 'ExportDefaultDeclaration',
          message: 'Use named exports for SDK APIs.',
        },
      ],
      eqeqeq: ['error', 'always', {null: 'ignore'}],
      'no-var': 'error',
      'prefer-const': 'error',
    },
  },
  // Preserve the established default logger API.
  {files: ['log/index.ts'], rules: {'no-restricted-syntax': 'off'}},
  // Formatting is exclusively Prettier's responsibility.
  prettier,
);
