# Migrations directory not found

A Postgres or ClickHouse database specifies a `migrations` directory that does not exist on disk or escapes the directory of the file declaring the database.

## Why this happens

Encore resolves a database's `migrations` path relative to the **source file that declares the database** (not the repository root or service root), and bundles that directory so it can run migrations automatically during `encore run`, `encore test`, and cloud deploys.

Two conditions trigger `ENC0011`:

1. **Directory missing on disk**: the resolved path does not exist (even if you have no SQL files yet, the directory itself must exist).
2. **Path escapes the declaring file's directory**: absolute paths (such as `/migrations`) and `..` segments that climb outside the declaring file's directory (such as `../migrations`) are rejected so each database's migration tree stays self-contained beneath its declaration.

## How to fix

1. Create the directory at the resolved path relative to the declaring file (for example, `mkdir -p orders/migrations`), and add numbered migration files such as `1_create_orders.up.sql`.
2. If your migrations already live in a parent or sibling folder (for example, `orders/migrations` while the database is declared in `orders/src/db.ts`), either:
   - Move the database declaration up to `orders/db.ts` (or a file in `orders/`) so `./migrations` is inside the declaring file's directory, **or**
   - Move the `migrations/` folder under the declaring file's directory (for example, `orders/src/migrations`).
3. If the database does not use Encore-managed migrations (for example, Django manages its own schema or you are only reading an existing database), omit the `migrations` option entirely.

## Workarounds

- **Using an ORM (Drizzle, Prisma, Django, Atlas, sqlx)**:
  - In TypeScript with Drizzle or Prisma, point `migrations` at the ORM's generated migrations directory under the declaring file and set `source`: `{ path: "./drizzle", source: "drizzle" }` (or `"drizzle/v1"` for Drizzle v1's `{version}_{identifier}/migration.sql` layout, or `"prisma"`).
  - If your ORM keeps migrations at the repo root outside the service's `src/` folder, place a small `db.ts` (or `db.go` / `db.py`) file in the directory containing `migrations/` and re-export the database from there (or omit `migrations` and apply migrations via `encore exec`).

## Related

- [ENC0002: Invalid resource configuration](https://encore.dev/docs/errors/ENC0002) — invalid `migrations.source` or non-literal migrations path
- [ENC0003: Invalid constructor arguments](https://encore.dev/docs/errors/ENC0003) — non-literal database name or path argument
- [ENC0005: Duplicate resource](https://encore.dev/docs/errors/ENC0005) — use `named` instead of re-declaring a database with migrations in another service
