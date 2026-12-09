import { beforeAll, describe, expect, it } from "vitest";
import { db } from "./db";

// Integration tests: they run against a real Postgres database that the Encore
// daemon provisions on demand for the test run (migrations applied to a
// template, then cloned into an isolated database) when run via
// `encore test -- vitest run`. The clone is torn down when the process exits.

describe("helloworld database", () => {
  beforeAll(async () => {
    // The migration seeds a single 'Encore' row; the clone is shared across this
    // file's tests, so normalize to just the seed regardless of run order.
    await db.exec`DELETE FROM users WHERE name <> 'Encore'`;
  });

  it("applies migrations and seeds the initial user", async () => {
    const row = await db.queryRow`SELECT name FROM users ORDER BY id ASC LIMIT 1`;
    expect(row).not.toBeNull();
    expect(row!.name).toBe("Encore");
  });

  it("inserts a row and reads it back", async () => {
    await db.exec`INSERT INTO users (name) VALUES (${"Ada"})`;

    const row = await db.queryRow`SELECT name FROM users WHERE name = ${"Ada"}`;
    expect(row).not.toBeNull();
    expect(row!.name).toBe("Ada");
  });

  it("returns the most recently inserted user", async () => {
    await db.exec`INSERT INTO users (name) VALUES (${"Grace"})`;

    const row = await db.queryRow`SELECT name FROM users ORDER BY id DESC LIMIT 1`;
    expect(row!.name).toBe("Grace");
  });

  it("reads every row with queryAll", async () => {
    const rows = await db.queryAll`SELECT name FROM users ORDER BY id ASC`;
    const names = rows.map((r: any) => r.name);
    expect(names).toContain("Encore");
    expect(names).toContain("Ada");
    expect(names).toContain("Grace");
  });

  it("counts rows via a streaming query", async () => {
    let count = 0;
    for await (const _ of db.query`SELECT id FROM users`) {
      count++;
    }
    expect(count).toBeGreaterThanOrEqual(3);
  });
});
