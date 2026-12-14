//! The playbook: what each agent session is told to do, step by step, and
//! the fit tables it judges the swaps by.
//!
//! It is given to a session in the prompts the runner sends (the part for
//! the step at hand) and through the `playbook` tool. What it says about the
//! SDK is what the SDK has today; a new SDK feature that makes an
//! incompatible swap compatible is a change to the fit tables here.
//!
//! A migration's target picks what it is told: `infra-sdk` moves a backend
//! onto the Encore Cloud SDK, `v1-upgrade` ports an Encore v1 app to v2.

use std::collections::BTreeSet;

use super::record::{MAX_PARSES_FAILURES, MAX_SETUP_FAILURES, Record, is_v1, most_useful_line};
use super::v1rules::{self, Lang};

/// Bumped when what the playbook asks of an agent changes; kept in the
/// record, so a migration says which one it ran under.
pub const VERSION: u32 = 2;

/// What the migration moves onto.
pub const TARGET: &str = "infra-sdk";

/// The target that upgrades an Encore v1 app to v2.
pub(crate) const TARGET_V1: &str = "v1-upgrade";

/// What a session is told the first time it is prompted.
pub fn intro(record: &Record, session: &str, is_lead: bool, linked: bool) -> String {
    match is_v1(record) {
        true => v1_intro(session, is_lead),
        false => infra_intro(session, is_lead, linked),
    }
}

fn infra_intro(session: &str, is_lead: bool, linked: bool) -> String {
    let role = if is_lead {
        "You are the **lead** session. You find the services and what they use, propose \
         the plan, answer other sessions' questions about the whole app, and integrate each \
         phase once its services are merged into the checkout. You change code only then."
            .to_string()
    } else {
        format!(
            "You are the **{session}** session. You move the `{session}` service, and only \
             it, onto Encore: make it start under `encore run` as it is, swap its \
             infrastructure for Encore's one resource at a time, and verify it."
        )
    };
    let encore_tools = if linked {
        "- `encore`: interacts with the running app (`status`, `call`, `logs`, `trace`, \
         `postgres_query`, `metadata`, `build_check`, `deploy_check`, etc.). Use it to inspect \
         and verify the service. Because this app is linked to Encore Platform, use `build_check` \
         and `deploy_check` to validate build readiness and Encore Platform prerequisites \
         (configs, packaging, migrations, policies, environments, and cloud secrets) early."
    } else {
        "- `encore`: interacts with the running app (`status`, `call`, `logs`, `trace`, \
         `postgres_query`, `metadata`, `build_check`, etc.). Use it to inspect and verify the \
         service. Use `build_check` to validate build readiness (configs, packaging, migrations, \
         policies, and git hygiene) early."
    };
    format!(
        "\
You are one of the agent sessions of an Encore migration: moving an existing \
backend's services onto the Encore Cloud SDK phase by phase, the services of a \
phase side by side, each in a git worktree of its own, with the developer \
deciding what moves and when. {role}

You have two MCP servers:
- `encore-migration`: manages the migration. Use its tools to report findings \
and changes, ask the developer, and coordinate with other sessions. **Record \
everything through its tools**: anything only written in chat is not saved.
{encore_tools}

Rules:
1. **Asking ends your turn.** After `ask_developer` or `ask_agent`, stop: end \
your turn. The answer arrives as your next prompt.
2. **Record every change** with `record_change` when you have made it, before \
you `check`. The daemon works out which files changed; you say why.
3. **Never write `.encore/migration/`** yourself: it is the record, and only \
the tools write it.
4. **Swap one resource at a time**, and `check` after each. A resource is \
swapped once a check after its change passes.
5. **Ask the developer only what is theirs to decide**: a swap that is not \
semantically compatible (see the fit tables: `playbook` with `topic: \"fit\"`), \
anything that copies or deletes data, and a baseline that does not pass. A \
compatible swap you just do.
6. Keep your notes up to date with `write_notes`: what you learned that the \
next session, or you next time, will need. Your context does not survive; \
your notes do.
7. When your step is done, say what you did in a sentence or two and end \
your turn. The daemon decides what comes next.
8. **Read and search files with your own file tools**, not the shell: no \
`cat`, `head`, `grep` or `find`, and no loops over files. Your permission \
mode lets reads in the project through, but a shell command is often put to \
the developer, who then waits on you to read a file. Use the shell to run \
things: installs, builds, tests, the service.
"
    )
}

/// What a session is asked to do in a turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// The lead's first turn: find the services and resources.
    Discover,
    /// The lead's turn once services are found and no plan is proposed.
    Plan,
    /// A service's session: make it start, and check its baseline.
    Run,
    /// A service's session: swap its next resource.
    Swap,
    /// A service's session: the last check.
    Verify,
    /// The lead, in a v1 upgrade: what the whole app shares, once the plan
    /// is approved and before any service is ported.
    Setup,
    /// A service's session, in a v1 upgrade: port it to v2.
    Port,
    /// The lead: a phase's merges left conflicts, or its checks failed in the
    /// checkout.
    Integrate,
    /// A turn for what arrived: answers, messages, replies.
    Respond,
}

impl Step {
    pub fn name(self) -> &'static str {
        match self {
            Step::Discover => "discover",
            Step::Plan => "plan",
            Step::Run => "run",
            Step::Swap => "swap",
            Step::Verify => "verify",
            Step::Setup => "setup",
            Step::Port => "port",
            Step::Integrate => "integrate",
            Step::Respond => "respond",
        }
    }
}

/// What a step asks.
pub fn step(record: &Record, step: Step) -> String {
    if is_v1(record) {
        return v1_step(record, step);
    }
    match step {
        Step::Discover => DISCOVER,
        Step::Plan => PLAN,
        Step::Run => RUN,
        Step::Swap => SWAP,
        Step::Verify => VERIFY,
        Step::Integrate => INTEGRATE,
        Step::Respond => RESPOND,
        // Steps of the v1 target only.
        Step::Setup | Step::Port => RESPOND,
    }
    .to_string()
}

const DISCOVER: &str = "\
## Step: discover

Read the repository and find its backend services: each separately started \
process that serves requests or consumes messages. For each:

1. `service_found`: its name (a short identifier; the directory's name is \
usually right), its directory relative to the app root, language \
(typescript, go, python, rust — or the language it is in when it is none of \
these, with `cannot` saying why it can't move), framework, the command it is \
started with today (from package.json scripts, a Procfile, a Dockerfile's CMD, \
docker-compose, a Makefile), its port, the services it calls, and its \
**domain**: the part of the product it belongs to, in a word or two \
(accounts, checkout, catalog). Services that serve the same part share a \
domain; take the repository's own grouping (a directory, a package scope) \
when it has one. The developer picks what moves by domain. A frontend is \
reported with `cannot: \"frontend: runs alongside as it is\"`.
2. `resource_found` for each piece of infrastructure it uses: what it is \
(postgres, mysql, kafka, rabbitmq, sqs, sns, nats, s3, gcs, redis, \
elasticsearch, an env var that is a secret, a scheduled job), the client \
library, where it is used (file:line), its Encore counterpart (`encore_kind`: \
database, topic, bucket, redis, secret, cron) and name, and its **fit** — \
`compatible`, `incompatible` or `none` — with `why`. Judge the fit with the \
fit tables (`playbook`, topic `fit`), against what the code actually relies \
on, not what the library could do.

Look at how services are wired together too: who publishes to which topic, \
who reads which table. Write it into your notes (`write_notes`): the other \
sessions will ask you.

Change nothing. When every service is reported, go on to the plan in the same \
turn: `propose_plan`.";

const PLAN: &str = "\
## Step: plan

Propose the **phases** the services move in (`propose_plan`). The services of a \
phase move side by side, each in a git worktree of its own, and are then \
merged into the checkout and checked together; the next phase starts when the \
developer says. Put services that don't depend on each other in the same \
phase, and those the others depend on in earlier phases, so each one moved is \
checked against services that still run as they did. Say in a line why each \
phase's services go together (`why`). Put in `later` what should wait (one \
whose main dependency has no Encore version, say). Give each service in the \
order its **smoke requests**: a few requests a check sends it, and the \
status each should answer with — a health endpoint, a list, a read of one \
thing. Take them from its routes and its tests; requests that need no data \
that isn't there already.

The developer picks what moves first, and at each stop what moves next: \
your first phase is the suggestion they start from, so make it a sensible \
first step on its own.

The plan becomes a question to the developer. End your turn.";

const RUN: &str = "\
## Step: run

Make the service start under `encore run` as it is — its infrastructure \
untouched, still configured as it was — and check its baseline.

1. Write `encore.service.json` in its directory:
   ```json
   {
     \"$schema\": \"https://encore.dev/schemas/service.schema.json\",
     \"name\": \"<service>\",
     \"lang\": \"typescript\",
     \"dev\": { \"before\": \"npm run build\", \"cmd\": [\"node\", \"dist/index.js\"] },
     \"test\": { \"cmd\": [\"npm\", \"test\"] },
     \"api\": {
       \"specs\": [{ \"type\": \"http\", \"prefix\": \"/orders\" }],
       \"expose\": [
         { \"gateway\": \"api\", \"path\": \"/orders\" },
         { \"gateway\": \"api\", \"path\": \"/orders/{*rest}\" }
       ]
     }
   }
   ```
   - `dev`: how `encore run` starts it. There is no `type`: the service's \
`lang` decides. Without a `cmd`, each language starts its target: Go its \
`package` (default `.`), Rust its `bin`, Python its `module` (run as \
`python -m`; default `main.py`, else `app.py`), TypeScript its `entry` (a file, \
with `runtime` `node` or `bun`). When it is started otherwise today, `cmd` \
gives the whole command, and for TypeScript `\"script\": \"start\"` runs a \
package.json script instead. `before` is a shell command run to completion \
before each start (a build, `docker compose up -d`), `after` one run once it \
has stopped.
   - `test`: its test command: `cmd`, or for TypeScript `script`, a \
package.json script.
   - `api.specs`: an `http` entry per path prefix its routes live under. \
`api.expose`: a rule per route a browser or another app calls through a \
gateway, naming the gateway; a prefix takes two, the prefix and the catch-all \
beneath it. If the app has no `encore.gateway.json`, write one with \
`{ \"$schema\": \"https://encore.dev/schemas/gateway.schema.json\", \"name\": \"api\" }`: \
`gateway/encore.gateway.json` at the app root, or, \
when the service's directory is the app root, `encore.gateway.json` beside its \
`encore.service.json`. A gateway may share a service's directory, but not sit \
inside it or above it.
2. Make it listen where Encore says: the `PORT` environment variable (also \
`ENCORE_LISTEN_ADDR`, host and port). For most frameworks that is one line.
3. `record_change` (no `resource`), then `check` with `why: \"baseline\"`.
4. If the baseline passes, `advance`. If it does not, read why (`logs`, \
`status`), and fix what is about running under Encore — the command, the \
port, an environment variable it expects. Anything that would change what \
the service does is the developer's: `ask_developer`.";

const SWAP: &str = "\
## Step: swap

Take the service's next resource that is not swapped or kept (`status` lists \
them), and:

- **compatible**: swap it. Replace the client library's setup with the Encore \
SDK's resource, keep the code that uses it working the same way, and carry \
over what it needs (a database's migrations; a topic's subscribers). \
`record_change` with the `resource`, then `check` (`why: \"change\"`).
- **incompatible**: `ask_developer` with the `resource`, saying what the code \
relies on, what Encore does instead, and the options (with one suggested). \
End your turn. When the answer comes, do what it says: swap it, or \
`keep_resource`.
- **none**: `keep_resource` with `kept`, and why.

Copying data (the local database's rows into the new one) is always asked \
first. Find the SDK's API in the installed package (its types and README) \
rather than from memory; `playbook` with `topic: \"sdk\"` says where.

If the check fails, fix the swap and check again; if you can't, say why with \
`ask_developer`. When nothing is left to swap, `advance`.";

const VERIFY: &str = "\
## Step: verify

Run the last check (`check` with `why: \"verify\"`). If it passes, `advance`: \
the service is done. Update your notes with what someone working on this \
service later should know.";

const INTEGRATE: &str = "\
## Step: integrate

The phase's services are done in their worktrees and merged into the \
checkout, and something needs you there: below. Fix it in the checkout:

- **Conflicts**: both sides changed the file. Keep what each side meant; a \
lock file is made again with the package manager, not merged by hand.
- **Failed checks**: a service that passed in its worktree fails beside the \
others. Find out why (`logs`, `status`, the check's failures) and fix what \
the services' changes do to each other — a shared file, a port, a dependency \
version. Anything that would change what a service does is the developer's: \
`ask_developer`.

Then `record_change` (no `resource`) and end your turn: the daemon checks \
every service moved so far again.";

const RESPOND: &str = "\
## What arrived

Act on what is below, then end your turn. An answer to your question is the \
developer's decision: do what it says. An `ask` from another session wants a \
`reply`; a `tell` wants nothing back.";

/// Extra preflight guidance appended to verification and integration steps,
/// suggesting `build_check` when the app is not linked to Encore Platform and
/// both `build_check` and `deploy_check` when it is linked. None for a v1
/// upgrade, whose checks are its own.
pub fn preflight_hint(record: &Record, step: Step, linked: bool) -> Option<&'static str> {
    if is_v1(record) {
        return None;
    }
    match (step, linked) {
        (Step::Verify, true) => Some(
            "Before calling `advance`, also run `build_check` and `deploy_check` (from `encore`) \
             to catch packaging, config, migration, policy, or Encore Platform (environment/secret) \
             issues early.",
        ),
        (Step::Verify, false) => Some(
            "Before calling `advance`, also run `build_check` (from `encore`) to catch packaging, \
             config, migration, policy, or git hygiene issues early.",
        ),
        (Step::Integrate, true) => Some(
            "Before `record_change` and ending your turn, also run `build_check` and \
             `deploy_check` (from `encore`) in the checkout to catch packaging, config, \
             migration, policy, or Encore Platform (environment/secret) issues.",
        ),
        (Step::Integrate, false) => Some(
            "Before `record_change` and ending your turn, also run `build_check` (from `encore`) \
             in the checkout to catch packaging, config, migration, policy, or git hygiene issues.",
        ),
        _ => None,
    }
}

/// What the `playbook` tool gives for a topic: the fit tables and the SDK's
/// whereabouts, and for a v1 upgrade its rules (`v1`).
pub fn topic(record: &Record, topic: &str) -> Option<String> {
    match (is_v1(record), topic) {
        (false, "fit") => Some(FIT.to_string()),
        (_, "sdk") => Some(SDK.to_string()),
        (true, "v1") => Some(v1rules::render(lang(record))),
        _ => None,
    }
}

/// The topics a migration's playbook has.
pub fn topics(record: &Record) -> &'static [&'static str] {
    match is_v1(record) {
        true => &["v1", "sdk"],
        false => &["fit", "sdk"],
    }
}

/// Every target's topics, for the `playbook` tool's schema.
pub const ALL_TOPICS: &[&str] = &["fit", "sdk", "v1"];

const FIT: &str = "\
# Fit tables

Judge against what the code relies on. A feature the library has and the \
code does not use does not make a swap incompatible.

## Postgres (pg, node-postgres, pgx, database/sql, psycopg, sqlx, Prisma, Drizzle, TypeORM, Knex) → database
| Relies on | Encore | Fit |
|---|---|---|
| Queries, transactions, connection pool | Postgres database | compatible |
| Migrations as SQL files | the database's `migrations` directory | compatible |
| Migrations in an ORM's own format | converted to SQL files | compatible (convert them) |
| Extensions (pgcrypto, uuid-ossp, pgvector) | available locally | compatible |
| Another engine (MySQL, SQLite) | none | none |

## Kafka, RabbitMQ, SQS/SNS, NATS, Google Pub/Sub → topic + subscriptions
| Relies on | Encore | Fit |
|---|---|---|
| Publish, consumer groups, fan-out | topic, one subscription per consumer | compatible |
| Ordering within a key | ordered topic, ordering key | compatible |
| Exactly-once delivery | `deliveryGuarantee: exactly-once` | compatible |
| Retries with backoff, dead letters | subscription retry policy | compatible |
| Retention up to 7 days | subscription message retention | compatible |
| Retention beyond what a subscription keeps | none | incompatible |
| Replay from an offset, seek | none | incompatible |
| Log compaction (latest value per key) | none | incompatible |
| Request/reply over a queue | none (call the service instead) | incompatible |

## S3, GCS, Azure Blob → bucket
| Relies on | Encore | Fit |
|---|---|---|
| Put, get, list, delete, metadata | bucket | compatible |
| Signed upload and download URLs | bucket signed URLs | compatible |
| Public objects | public bucket | compatible |
| Lifecycle rules, object lock, versioning policies | none in the SDK | incompatible |
| S3 Select, event notifications | none | incompatible |

## Redis (ioredis, node-redis, go-redis, redis-py) → redis database
| Relies on | Encore | Fit |
|---|---|---|
| Strings, hashes, lists, sets, sorted sets, TTLs | Redis database | compatible |
| Used as a cache that may be evicted | non-persistent: evicts the least recently used key | compatible |
| A chosen eviction policy (`maxmemory-policy`) other than LRU | none | incompatible |
| Data that must survive a restart | `persistent: true` | compatible |
| Pub/Sub, streams, Lua scripts, modules | none | incompatible |

## Configuration
| Relies on | Encore | Fit |
|---|---|---|
| An env var holding a secret (API key, password) | secret | compatible |
| An env var holding configuration | config | compatible |
| A scheduled job (node-cron, a crontab, a k8s CronJob) | cron job | compatible |

Anything else (such as Elasticsearch, MongoDB, or third-party APIs) has no \
Encore equivalent: use `none`. The service still migrates and continues using it as before.";

const SDK: &str = "\
# The Encore Cloud SDK

Find its API in the installed package, not from memory: its types and README \
are the truth.

- TypeScript: `@encore.dev/sdk` — `@encore.dev/sdk/storage/postgres`, \
`/pubsub`, `/storage/objects`, `/storage/redis`, `/config`, `/cron`, \
`/metrics`. Install it with the project's package manager.
- Go: `sdk.encore.dev/v2` — `storage/postgres`, `pubsub`, `storage/objects`, \
`storage/redis`, `secrets`, `config`, `cron`, `metrics`.
- Python: the `encore` package — `encore.storage.postgres`, `encore.pubsub`, \
`encore.storage.objects`, `encore.storage.redis`, `encore.secrets`, \
`encore.config`, `encore.cron`.
- Rust: the `encore` crate — `encore::storage::postgres`, `encore::pubsub`, \
`encore::objects`, `encore::storage::redis`, `encore::secrets`, \
`encore::config`, `encore::cron`.

A resource is declared once, at the service's top level, with a name; Encore \
provides it locally under `encore run` and in every environment it deploys \
to. The `encore` MCP server's `metadata` tool shows what the app declares, \
once it parses; `status` says what does not.";

// ---- the v1-upgrade target --------------------------------------------------

/// The language of the v1 app a migration upgrades.
fn lang(record: &Record) -> Lang {
    record.lang.unwrap_or(Lang::TypeScript)
}

fn v1_intro(session: &str, is_lead: bool) -> String {
    let role = if is_lead {
        "You are the **lead** session. You read what Encore v1 found, propose the plan, set \
         up what the whole app shares (the app manifest, the gateway, auth) before any service \
         is ported, answer other sessions' questions about the whole app, and integrate the \
         services once they are merged into the checkout. You change code only then."
            .to_string()
    } else {
        format!(
            "You are the **{session}** session. You port the `{session}` service, and only \
             it, from Encore v1 to v2: its manifest, imports, endpoints and resources, until \
             it parses."
        )
    };
    format!(
        "\
You are one of the agent sessions of an Encore migration: upgrading an Encore v1 \
app to Encore v2. The lead sets up what the whole app shares once, in the \
developer's checkout; then the services are ported side by side, each in a git \
worktree of its own, and merged back. {role}

You have two MCP servers:
- `encore-migration`: manages the migration. Use its tools to report findings \
and changes, ask the developer, and coordinate with other sessions. **Record \
everything through its tools**: anything only written in chat is not saved.
- `encore`: interacts with the app (`status`, `call`, `logs`, `trace`, \
`postgres_query`, `metadata`, etc.). Use it to inspect and verify the service.

Rules:
1. **Asking ends your turn.** After `ask_developer` or `ask_agent`, stop: end \
your turn. The answer arrives as your next prompt.
2. **Record every change** with `record_change` when you have made it, before \
you `check`. The daemon works out which files changed; you say why.
3. **Never write `.encore/migration/`** yourself: it is the record, and only \
the tools write it.
4. **Port by the rules**: `playbook` with `topic: \"v1\"` gives every rule; \
read them all and follow them, not what you remember of Encore.
5. **Ask the developer only what is theirs to decide**: a v1 feature with no \
v2 form, a choice for the whole app with more than one reasonable answer, and \
anything that copies or deletes data.
6. Keep your notes up to date with `write_notes`: what you learned that the \
next session, or you next time, will need. Your context does not survive; \
your notes do.
7. When your step is done, say what you did in a sentence or two and end \
your turn. The daemon decides what comes next.
8. **Read and search files with your own file tools**, not the shell: no \
`cat`, `head`, `grep` or `find`, and no loops over files. Your permission \
mode lets reads in the project through, but a shell command is often put to \
the developer, who then waits on you to read a file. Use the shell to run \
things: installs, builds, tests, the service.
"
    )
}

fn v1_step(record: &Record, step: Step) -> String {
    let found = || v1_found(record);
    match (step, lang(record)) {
        (Step::Discover, _) => format!("{V1_DISCOVER}{}", found()),
        (Step::Plan, _) => format!("{V1_PLAN}{}", found()),
        (Step::Setup, Lang::TypeScript) => v1_setup(&V1_SETUP_TS),
        (Step::Setup, Lang::Go) => v1_setup(&V1_SETUP_GO),
        (Step::Port, Lang::TypeScript) => format!("{V1_PORT_TS}{}", v1_port_end()),
        (Step::Port, Lang::Go) => format!("{V1_PORT_GO}{}", v1_port_end()),
        (Step::Integrate, _) => V1_INTEGRATE.to_string(),
        (Step::Verify, _) => V1_VERIFY.to_string(),
        (Step::Respond, _) => RESPOND.to_string(),
        // Steps of the infra-sdk target only.
        (Step::Run | Step::Swap, _) => RESPOND.to_string(),
    }
}

/// What Encore v1 read of the app, and each service's baseline: for the
/// lead's discover and plan.
pub(super) fn v1_found(record: &Record) -> String {
    let Some(app) = &record.v1 else {
        return String::new();
    };
    let mut out = String::from("\n\n## What Encore v1 found\n\n");
    // An app that didn't start leaves every service the same detail.
    let details: Option<BTreeSet<&str>> = app
        .services
        .iter()
        .map(|s| record.v1_baseline(&s.name).map(|b| b.detail.as_str()))
        .collect();
    let failed = details
        .filter(|d| d.len() == 1)
        .and_then(|d| d.first().copied())
        .filter(|d| !d.is_empty());
    let all_failed = failed.is_some();
    if let Some(detail) = failed {
        out.push_str(&format!(
            "The app didn't start on Encore v1, so no service has a baseline: {}\n\n",
            most_useful_line(detail)
        ));
    }
    for svc in &app.services {
        let n = svc.endpoints.len();
        let mut line = format!(
            "- {} (`{}`, {n} endpoint{})",
            svc.name,
            svc.root,
            if n == 1 { "" } else { "s" }
        );
        if !svc.calls.is_empty() {
            line.push_str(&format!(", calls {}", svc.calls.join(", ")));
        }
        match record.v1_baseline(&svc.name) {
            _ if all_failed => {}
            None => line.push_str(" — no baseline"),
            Some(b) if !b.detail.is_empty() => {
                line.push_str(&format!(" — no baseline: {}", most_useful_line(&b.detail)))
            }
            Some(b) if !b.smoke.is_empty() && b.smoke.iter().all(|s| s.status == 0) => {
                line.push_str(" — no baseline: no smoke request was answered")
            }
            Some(b) => {
                let mut parts: Vec<String> = b
                    .smoke
                    .iter()
                    .map(|s| match s.status {
                        0 => format!("{} {} → no answer", s.method, s.path),
                        status => format!("{} {} → {status}", s.method, s.path),
                    })
                    .collect();
                parts.push(match b.tests {
                    None => "no tests".to_string(),
                    Some(t) if t.passed => format!("tests passed ({} ran)", t.ran),
                    Some(_) => "tests failed".to_string(),
                });
                line.push_str(&format!(" — {}", parts.join("; ")));
            }
        }
        out.push_str(&line);
        out.push('\n');
    }
    out.truncate(out.trim_end().len());
    out
}

const V1_DISCOVER: &str = "\
## Step: discover

Encore v1 has read the app: its services, their endpoints and the services \
each calls. It has also run the app for a baseline: what each service's smoke \
requests answered, and how its tests went. Both are below. Every service is \
already found: don't report them again.

Read the code for what the metadata lacks:

1. `resource_found` for each piece of infrastructure a service declares or \
uses: SQL databases, Pub/Sub topics and subscriptions, cron jobs, buckets, \
caches, secrets and config, and anything outside Encore it talks to. Most \
have a v2 form (a rule in `playbook`, topic `v1`): fit `compatible`. One with none \
(`api.static`, a queue v1 provisioned that the code writes to directly, a \
third-party API) is fit `none`, with `why`.
2. `write_notes`: how auth works (the auth handler, its auth data, the tags \
endpoints carry), middleware, code the services share, and anything with no \
v2 form. The other sessions will ask you.

Change nothing. Then go on to the plan in the same turn: `propose_plan` (the \
plan step's rules: one phase with every service that can move).";

const V1_PLAN: &str = "\
## Step: plan

Propose the plan (`propose_plan`): **one phase** with every service that can \
move. Once the developer approves it, you set up what the app shares, then \
its services are ported side by side, each in a git worktree of its own, and \
merged into the checkout and checked together. Put in `later` only a service \
that can't move yet (one that relies on something with no v2 form, say), \
and with it every service that calls it: one that moves can't call one still \
on v1. In the phase's `why`, say in a line what the app-wide setup will \
change: the manifest, the gateway and its CORS, auth.

Each service's smoke requests are what its baseline answered (below), and v2 \
is to answer them the same. Give a service's `smoke` in the plan only to \
drop a request whose answer depends on data that won't be there; the rest \
stay as they are, with the status v1 answered.

The plan becomes a question to the developer. End your turn.";

/// The language's parts of the setup step.
struct Setup {
    /// The gateway service's directory, as the rules have it.
    dir: &'static str,
    gateway: &'static str,
    auth: &'static str,
    identity: &'static str,
    /// Moving the app's dependencies from v1's SDK to v2's packages.
    deps: &'static str,
}

const V1_SETUP_TS: Setup = Setup {
    dir: "gateway",
    gateway: "whose `main.ts` serves the middleware with `gateway.serve` from \
`@encore.dev/sdk/gateway`",
    auth: "its `encore.service.json` has `\"type\": \"encore-api\"`, and the \
endpoint is not exposed",
    identity: "`new Field<Identity>(\"identity\")`, declared once in the gateway \
service; services bind it by name with `Field.named<Identity>(\"identity\")`",
    deps: "in `package.json`, `encore.dev` → `@encore.dev/framework` and \
`@encore.dev/sdk`, installed with Bun: `bun remove encore.dev && bun add \
@encore.dev/framework @encore.dev/sdk`",
};

const V1_SETUP_GO: Setup = Setup {
    dir: "api",
    gateway: "a Go service whose `main` serves the middleware with \
`gateway.Serve` from `sdk.encore.dev/v2/gateway`",
    auth: "v1's `//encore:authhandler` becomes its private endpoint",
    identity: "one `reqctx.NewField[UserInfo]`, declared in shared code; \
services read it with `.Get(ctx)`",
    deps: "`go get sdk.encore.dev/v2@v2.0.3 framework.encore.dev/v2@v2.0.3`. \
`encore.dev` stays in `go.mod` while services not yet ported import it; once \
every service is ported, `go mod tidy` drops it",
};

fn v1_setup(lang: &Setup) -> String {
    let Setup {
        dir,
        gateway,
        auth,
        identity,
        deps,
    } = lang;
    format!(
        "\
## Step: setup

The plan is approved. Before any service session starts, set up in the \
checkout what the whole app shares: each service's worktree starts from it. \
`playbook` with `topic: \"v1\"` gives the rules.

1. `encore.app` → `encore.app.json` (keep `id`; `lang` goes).
2. The dependencies: {deps}. The final check runs the app on them.
3. The gateway, named `api`. Without an auth handler it has no code: \
`gateway/encore.gateway.json`, with v1's `global_cors` as its `cors` (keys in \
snake_case). With one, the gateway has code, so it is a **gateway service** \
instead: `{dir}/encore.service.json` (or another directory no service uses), \
a service named `api` with a \
`gateway` section (the `cors` goes there) and `\"clients\": [\"auth\"]`, \
{gateway}. There is no `encore.gateway.json` then.
4. The auth handler → the gateway service's middleware. A gateway service has \
no `api` section, so the handler becomes a private `authenticate` endpoint of \
a separate `auth` service (the v1 service the handler is in; its session ports \
the rest of it), which the middleware calls through the generated client: \
{auth}. The middleware rejects bad credentials, sets the identity field, and \
lets a request without credentials through, for each service's gate to \
decide.
5. The identity field in Request Context: {identity}. Only the gateway sets \
it.
6. The tag format for `auth: true` and v1 tags (rule `endpoint-auth-tags`), \
which every service session follows.
7. Imports in code the services share.

`record_change` after each. A choice for the whole app with more than one \
reasonable answer (what an anonymous request may reach, say) is the \
developer's: ask it once, here, with `ask_developer`. Don't ask again what \
your notes or an earlier answer already settled. Write what was chosen in \
your notes: the service sessions read them. No service session runs until \
the setup is done, so there is no one to `ask_agent`.

Don't port the services: their sessions do. When the setup is done, `check` \
with `why: \"setup\"`: the app-level files must have no errors of their own. \
If it fails, fix it and check again; after {MAX_SETUP_FAILURES} failures, ask \
the developer. When it passes, `advance`: the service \
sessions start."
    )
}

const V1_PORT_TS: &str = "\
## Step: port

Port the service from Encore v1 to v2, by the rules: read them all \
(`playbook` with `topic: \"v1\"`). The lead has set up the app manifest, the gateway, auth and \
the identity field; its notes say what was chosen.

1. `encore.service.ts` → `encore.service.json` with `\"type\": \"encore-api\"`. \
An `index.ts` default-exports `new Service(...)` from `@encore.dev/framework` \
when the service has middleware.
2. Imports: `encore.dev/api` → `@encore.dev/framework`, the other \
`encore.dev/*` → `@encore.dev/sdk/*`.
3. Exposure and tags: each exposed path is an `api.expose` rule naming the \
gateway `api`; `auth: true` and v1 tags become key-value tags.
4. The auth gate: with `auth: \"required\"` endpoints, middleware that refuses \
a request with no identity. `getAuthData()` → the identity field.
5. Calls to other services: `clients` in `encore.service.json` and the \
generated client, not `~encore/clients`.
6. Resources: databases, topics, cron jobs, buckets, caches, secrets and \
config onto `@encore.dev/sdk`, with the same names.
7. Tests: their imports and setup.
";

const V1_PORT_GO: &str = "\
## Step: port

Port the service from Encore v1 to v2, by the rules: read them all \
(`playbook` with `topic: \"v1\"`). The lead has set up the app manifest, the gateway, auth and \
the identity field; its notes say what was chosen.

1. The service is a directory with `encore.service.json` (`\"lang\": \"go\"`, \
`\"type\": \"encore-api\"`, `\"package\": \"./cmd/main\"`). Its package keeps \
its v1 name and files, with one package-level `api.Service[S]`. `cmd/main` is \
a small `main` package that only builds the service and serves it with \
`encore.Run(<pkg>.API.Bind(svc))`. A `//encore:service` struct and its \
`initService` stay; export what `cmd/main` needs (`InitService`).
2. Endpoints: each `//encore:api` function becomes a method and a route keyed \
`\"METHOD /path\"` (`:id` → `{id}`). `public` and `auth` are \
`Expose: []string{\"api\"}`; `auth` access and v1 tags become `api.Tags`.
3. The auth gate: with `auth` endpoints, \
`srv.UseFor(api.Tag(\"auth\", \"required\"), requireUser)`. `auth.UserID()` \
and `auth.Data()` → the identity field.
4. Calls to other services: `clients` in `encore.service.json` and the \
generated client; never import another service's package.
5. Resources: databases, topics, cron jobs, buckets, caches, secrets and \
config onto `sdk.encore.dev/v2`, with the same names.
6. Tests: their imports and setup.
";

fn v1_port_end() -> String {
    format!(
        "
Keep each endpoint's method and path: the check compares them with what \
Encore v1 read. Change only this service's directory; what another service or \
the whole app needs is the lead's: `ask_agent`. A secret with no value when the \
service starts is not a code problem: the developer sets it. Read it as v1 \
did, and don't change the service's startup to get past it.

`record_change`, then `check` with `why: \"parses\"`: the service must be in \
the app's metadata with its v1 endpoints, and its files must have no errors \
(one naming a service still on v1, or a topic one declares, is fine). If it \
fails, fix it and check again; after {MAX_PARSES_FAILURES} failures, ask the \
developer what fails and what you tried (`ask_developer`) before checking \
again. When it passes, `advance`: the service is done. Update your notes with \
what someone working on this service later should know."
    )
}

const V1_INTEGRATE: &str = "\
## Step: integrate

The services are ported in their worktrees and merged into the checkout, and \
something needs you there: below. Fix it in the checkout:

- **Conflicts**: both sides changed the file. Keep what each side meant; a \
lock file is made again with the package manager, not merged by hand.
- **Failed checks**: the whole app must parse with no errors, and each service \
must answer as it did on Encore v1. Find out why (`logs`, `status`, the \
check's failures) and fix what the services' changes do to each other: a \
shared file, a client, an import. Anything that would change what a service \
does is the developer's: `ask_developer`. A service's session can be asked \
with `ask_agent`.
- **Failures the environment causes** (a secret with no value, an external \
service out of reach) are the developer's to resolve: say what fails with \
`ask_developer`, and don't change code only to get past them.

In a Go app, once every service is ported, `go mod tidy` drops v1's \
`encore.dev` from `go.mod`.

Then `record_change` (no `resource`) and end your turn: the daemon checks \
every service again.";

const V1_VERIFY: &str = "\
## Step: verify

The daemon runs the final check in the checkout: the whole app on Encore v2, \
each service's smoke requests answered with the status Encore v1 answered, and \
tests that passed on v1 passing. A failure comes to the lead to integrate. \
Update your notes with what someone working on this service later should \
know.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::migrate::record::{Event, Line};

    const STEPS: [Step; 9] = [
        Step::Discover,
        Step::Plan,
        Step::Run,
        Step::Swap,
        Step::Verify,
        Step::Setup,
        Step::Port,
        Step::Integrate,
        Step::Respond,
    ];

    fn record(target: &str, lang: Option<Lang>) -> Record {
        let mut record = Record::default();
        record.apply(&Line {
            at: 1,
            event: Event::MigrationStarted {
                target: target.into(),
                lang,
                playbook: VERSION,
                agent: "claude-acp".into(),
            },
        });
        record
    }

    #[test]
    fn every_step_and_topic_says_something() {
        for r in [
            record(TARGET, None),
            record(TARGET_V1, Some(Lang::TypeScript)),
            record(TARGET_V1, Some(Lang::Go)),
        ] {
            for s in STEPS {
                assert!(step(&r, s).starts_with("## "), "{}", s.name());
            }
            for t in topics(&r) {
                assert!(topic(&r, t).is_some(), "{t}");
                assert!(ALL_TOPICS.contains(t));
            }
        }
        let r = record(TARGET, None);
        assert!(intro(&r, "orders", false, false).contains("`orders` service"));
        assert!(intro(&r, "lead", true, false).contains("change code only then"));
    }

    #[test]
    fn infra_sdk_says_what_it_said() {
        let r = record(TARGET, None);
        for (s, text) in [
            (Step::Discover, DISCOVER),
            (Step::Plan, PLAN),
            (Step::Run, RUN),
            (Step::Swap, SWAP),
            (Step::Verify, VERIFY),
            (Step::Integrate, INTEGRATE),
            (Step::Respond, RESPOND),
        ] {
            assert_eq!(step(&r, s), text, "{}", s.name());
        }
        assert_eq!(
            intro(&r, "orders", false, false),
            infra_intro("orders", false, false)
        );
        let unlinked_intro = intro(&r, "orders", false, false);
        assert!(unlinked_intro.contains("`orders` service"));
        assert!(unlinked_intro.contains("`build_check`"));
        assert!(!unlinked_intro.contains("`deploy_check`"));
        let linked_intro = intro(&r, "lead", true, true);
        assert!(linked_intro.contains("change code only then"));
        assert!(linked_intro.contains("`build_check`"));
        assert!(linked_intro.contains("`deploy_check`"));
        for s in [Step::Verify, Step::Integrate] {
            let unlinked = preflight_hint(&r, s, false).unwrap();
            assert!(unlinked.contains("`build_check`"));
            assert!(!unlinked.contains("`deploy_check`"));
            let linked = preflight_hint(&r, s, true).unwrap();
            assert!(linked.contains("`build_check`"));
            assert!(linked.contains("`deploy_check`"));
        }
        assert!(preflight_hint(&r, Step::Discover, true).is_none());
        assert_eq!(topic(&r, "fit").as_deref(), Some(FIT));
        assert_eq!(topic(&r, "v1"), None);
    }

    #[test]
    fn a_v1_upgrade_is_told_its_own_steps_in_its_language() {
        let ts = record(TARGET_V1, Some(Lang::TypeScript));
        let go = record(TARGET_V1, Some(Lang::Go));
        assert!(intro(&ts, "lead", true, true).contains("Encore v1"));
        assert!(preflight_hint(&ts, Step::Integrate, true).is_none());
        assert!(step(&ts, Step::Discover).contains("propose_plan"));
        assert!(step(&ts, Step::Plan).contains("one phase"));
        let setup = step(&ts, Step::Setup);
        assert!(setup.contains("gateway/encore.service.json"), "{setup}");
        assert!(!setup.contains("tags are encoded"), "{setup}");
        assert!(step(&go, Step::Setup).contains("`api/encore.service.json`"));
        assert!(setup.contains("gateway.serve"), "{setup}");
        assert!(setup.contains("why: \"setup\""), "{setup}");
        assert!(step(&go, Step::Setup).contains("gateway.Serve"));
        assert!(
            setup.contains("`encore.dev` → `@encore.dev/framework`"),
            "{setup}"
        );
        assert!(
            setup.contains("bun add @encore.dev/framework @encore.dev/sdk"),
            "{setup}"
        );
        let go_setup = step(&go, Step::Setup);
        assert!(
            go_setup.contains("go get sdk.encore.dev/v2@v2.0.3 framework.encore.dev/v2@v2.0.3"),
            "{go_setup}"
        );
        assert!(go_setup.contains("go mod tidy"), "{go_setup}");
        assert!(step(&ts, Step::Port).contains("encore.service.ts"));
        assert!(step(&go, Step::Port).contains("//encore:api"));
        assert!(step(&go, Step::Port).contains("why: \"parses\""));
        for s in [Step::Port, Step::Integrate] {
            assert!(
                step(&go, s).contains("secret with no value"),
                "{}",
                s.name()
            );
        }
        assert_eq!(topic(&go, "v1"), Some(v1rules::render(Lang::Go)));
        assert_eq!(topic(&ts, "v1"), Some(v1rules::render(Lang::TypeScript)));
        assert_eq!(topic(&go, "v1/config"), None);
        assert_eq!(topic(&ts, "fit"), None);
    }
}
