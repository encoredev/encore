# Offline SDK reference

Use the relevant [Encore skill](https://github.com/encoredev/skills/tree/main/skills)
and its language reference for task instructions. Maintain workflows and
in-depth examples there. Agents load skills themselves. Installations can be
partial, and a skill can be newer or older than the CLI.

For a short lookup, even offline or without skills, call `docs_get` with
`{"topic":"database","language":"go"}` for example. The topic is the suffix
of the skill name (`encore-database` for Postgres). Only topics covered by
these guides are available. Pass `app` to detect languages, or omit both
`language` and `app` for all languages. Omit `topic` for a full guide.
Use `code` instead of `topic` for an ENC diagnostic.

The CLI embeds these compact references at build time. They can lag changes
to the skills, but stay with the CLI release and require no network or access
to agent files. Check the installed SDK if a signature differs.

## Editing the guides

Keep shared rules in `common.md` and SDK details in the language files.
A `<!-- topics: database clickhouse -->` marker applies until the next marker.
The full guide joins the passages verbatim, removing each marker and its
following newline. Tag shared material once, including table headers. Put
each row under its own marker. Keep code examples indented.

The installed fallback for `docs_search` links to the first listed topic
unless another listed topic matches the query. The published index is
independent. Keep the tool's topic enum and markers in sync. Run
`cargo test -p encore-cli daemon::mcp::developer` to check coverage and size.
