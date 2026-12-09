# Invalid `.env` file syntax

An `.env` or `.env.local` file at the app root or beside a service's `encore.service.json` contains a syntax error.

## Why this happens

Encore parses `.env` and `.env.local` files statically so environment variables are validated and injected consistently across `encore run`, `encore test`, and cloud deployments. A parse error stops the build rather than silently starting your app with missing or truncated variables.

Syntax rules:

- Each entry defines one `KEY=value` pair (optionally prefixed with `export `). Blank lines and `#` comment lines are ignored.
- **Unquoted values**: `$NAME` and `${NAME}` are expanded; the value ends at unescaped whitespace or `#`.
- **Double-quoted values (`"..."`)**: `$NAME`, `${NAME}`, and `${secret:NAME}` are expanded; multiline values are allowed; only the escape sequences `\\`, `\'`, `\"`, `\$`, `\ `, and `\n` are supported — any unknown `\x` escape is an error.
- **Single-quoted values (`'...'`)**: preserved verbatim with no escaping or variable expansion (multiline values are allowed).

## How to fix

1. Inspect the reported line number in the `.env` or `.env.local` file.
2. Close any unterminated single or double quotes, escape literal backslashes as `\\` inside double quotes, or wrap values containing regexes, Windows paths, or `$` signs in single quotes (`'...'`).
3. Ensure lines with spaces or `#` inside a value are quoted:

```dotenv
# ❌ unquoted # truncates value; invalid \d escape inside double quotes
BAD_URL=https://example.com#section
BAD_REGEX="\d+"

# ✅ quote values with `#` or whitespace; use single quotes for literal backslashes
GOOD_URL="https://example.com#section"
GOOD_REGEX='\d+'
```

## Related

- [ENC0049: Undefined variable in `.env` file](https://encore.dev/docs/errors/ENC0049) — referencing `$NAME` before it is defined in the same directory's `.env` files
- [ENC0062: Reserved variable name in `.env` file](https://encore.dev/docs/errors/ENC0062) — defining `ENCORE_*` variables in `.env`
- [ENC0063: Unknown secret referenced in `.env` file](https://encore.dev/docs/errors/ENC0063) — referencing undeclared secrets with `${secret:NAME}`
