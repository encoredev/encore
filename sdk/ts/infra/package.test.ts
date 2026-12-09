import {describe, expect, test} from 'bun:test';
import {readFileSync} from 'node:fs';

type Conditions = {types: string};
type Manifest = {
  types: string;
  exports: Record<string, Conditions>;
  typesVersions: Record<string, Record<string, string[]>>;
};

const manifest = JSON.parse(
  readFileSync(`${import.meta.dir}/package.json`, 'utf8'),
) as Manifest;

/**
 * TypeScript's `moduleResolution: node10`, which `module: commonjs` implies,
 * ignores `exports`: it finds the package's types by its `types` field and its
 * subpaths' by `typesVersions`, which must name the same files.
 */
describe('types for node10 resolution', () => {
  test('the package root is typed as its "." export', () => {
    expect(manifest.types).toBe(manifest.exports['.'].types);
  });

  test('every subpath export is in typesVersions, with its types', () => {
    const subpaths = Object.entries(manifest.exports)
      .filter(([path]) => path !== '.')
      .map(([path, conditions]) => [path.slice(2), [conditions.types]]);
    expect(manifest.typesVersions).toEqual({'*': Object.fromEntries(subpaths)});
  });
});
