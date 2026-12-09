# Component names are DNS labels, spelled one way

A Service's, Gateway's or Frontend's name is how a person reaches it: it is
the hostname of its local URL (`web.localhost:4000`, workspace ADR 0008), the
path segment of its fallback one (`localhost:4000/web`), and what a deployment
derives its cloud names and default hostnames from. We decided the names of
all three — and of Domains, which share their rule — are DNS labels: lowercase
letters, digits and `-`, starting with a letter, not ending with `-`, without
`--`, at most 63 characters. A name with `_` is an error suggesting the
spelling with `-` (`user_events` → `user-events`).

Where a name has to be an identifier — a generated client's field, a Go
package, a Python module, a database role — it is spelled with `_` for `-`,
by one function. Names have no `_`, so the mapping is one to one.

## Reserved names

`all` and `shared` are valid labels but no component's name: a file keyed by
component name uses them for what is no one component's. `[all]` of a
deployer's `encore build --build-env` file gives every service and static
frontend its variables (build ADR 0010), and `[shared]` of
`secrets.user.toml` holds the app-wide secrets, beside a table per service. A Service, Frontend or Gateway named either is an error of its
config file, at the name. Domains and suites, which are not components, may
have them.

## No aliases

A name is written one way, everywhere: `services::url("user_events")` is an
unknown service, not `user-events`, and so is a lookup by any command or tool.
Every place a name appears can then be found by searching for it. An opt-in
equivalence may come later where one is useful; none is the default.

## Infrastructure resources

A resource's name is not a component's, and never a hostname: buckets,
databases, topics, subscriptions, caches and cron jobs take lowercase letters,
digits, `-` and `_` (topics `.` as well), starting with a letter, ending with
a letter or digit. Two of a kind may not differ only in `-` against `_`:
`user_files` and `user-files` are one name for that check, since a deployment
maps one to the other where a cloud allows only one of them (an S3 bucket
takes no `_`; a Postgres role is named with `_`).

Two exceptions: a Context Field's name is kebab-case only, since it names a
header (`x-encore-meta-ctx-<name>`) and proxies drop headers with `_`; and a
database may not start with `encore_` or `encore-`, which are Encore's.

## Considered Options

- **`_` for components, as before** (the rule was "a DNS label with `_` in
  place of `-`", to be an identifier in every language): rejected. A hostname
  with `_` is refused by some resolvers and URL parsers and by every public
  certificate authority, so the name would need translating wherever it
  becomes a host — the one place a person sees it most.
- **Accepting both spellings as one name**: rejected, as above.
- **Accepting `_` with a warning and rewriting it**: rejected. A deployed
  component renamed under it looks like a new one to the platform.
