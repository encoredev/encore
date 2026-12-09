import {expect, test} from 'bun:test';
import {readFileSync} from 'node:fs';
import {ErrCode, httpStatus} from './error';

/** The error tables as the SDK core has them, written by its tests. */
const TABLES = `${import.meta.dir}/../../../crates/encore_sdk_core/src/api/testdata/error_tables.json`;

test("every code's status is the core's", () => {
  const tables = JSON.parse(readFileSync(TABLES, 'utf8')) as {
    http_status: Record<string, number>;
  };
  const statuses = Object.fromEntries(
    Object.values(ErrCode)
      // OK is the framework's own.
      .filter(code => code !== ErrCode.OK)
      .map(code => [code, httpStatus(code)]),
  );
  expect(statuses).toEqual(tables.http_status);
});
