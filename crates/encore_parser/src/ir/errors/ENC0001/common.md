# Syntax error

A source file could not be parsed because it contains invalid syntax. Encore parses every source file before discovering infrastructure resources and service dependencies, so a syntax error halts analysis for the affected file.

## Why this happens

Encore's static analyzer parses TypeScript/JavaScript, Go, Python, and Rust source files into syntax trees to find resource declarations (`Database`, `Topic`, `Bucket`, `Secret`, `Config`, `CronJob`), service calls, and API framework endpoints. When the language parser encounters malformed syntax, it cannot reliably walk the file's AST and reports `ENC0001` at the location where parsing failed.

Common causes:

- **Typo or incomplete edit**: a missing closing brace `}`, parenthesis `)`, quote, or comma — often on the line *above* the reported location where the parser finally gave up.
- **Wrong file extension or dialect**: JSX inside a `.ts` file instead of `.tsx`, TypeScript type syntax inside a `.js` file, or unsupported preview syntax outside the language version configured for the project.
- **Unresolved merge conflict markers**: stray `<<<<<<<`, `=======`, or `>>>>>>>` markers left in a source file.
- **Generated or scratch files in the service directory**: broken scratch scripts or unignored build artifacts inside a service tree are parsed alongside application code.

## How to fix

1. Inspect the reported file and line — and the few lines immediately preceding it — for unclosed delimiters, stray tokens, or conflict markers.
2. Run your language's native compiler or checker (`tsc --noEmit`, `go vet ./...`, `python3 -m py_compile <file>`, or `cargo check`) for additional context on the syntax error.
3. If the error comes from a generated or scratch directory that Encore should not inspect, add it to `.encoreignore` (or `.gitignore`) at the app root.

## Related

- [ENC0046: Encore SDK loaded with `require()`](https://encore.dev/docs/errors/ENC0046) — another parse-stage issue specific to JavaScript/TypeScript modules
- [ENC0048: Invalid `.env` file syntax](https://encore.dev/docs/errors/ENC0048) — syntax errors in `.env` and `.env.local` files
- [ENC0010: Invalid service definition](https://encore.dev/docs/errors/ENC0010) — JSON syntax and schema errors in `encore.service.json`
