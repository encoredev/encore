//! The playbook: what each agent session is told to do, step by step, and
//! the fit tables it judges the swaps by.
//!
//! It is given to a session in the prompts the runner sends (the part for
//! the step at hand) and through the `playbook` tool. What it says about the
//! SDK is what the SDK has today; a new SDK feature that makes an
//! incompatible swap compatible is a change to the fit tables here.

/// Bumped when what the playbook asks of an agent changes; kept in the
/// record, so a migration says which one it ran under.
pub const VERSION: u32 = 2;

/// What the migration moves onto.
pub const TARGET: &str = "infra-sdk";

/// What a session is told the first time it is prompted.
pub fn intro(session: &str, is_lead: bool, linked: bool) -> String {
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
backend's services onto Encore's Infra SDK phase by phase, the services of a \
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
            Step::Integrate => "integrate",
            Step::Respond => "respond",
        }
    }
}

/// What a step asks.
pub fn step(step: Step) -> &'static str {
    match step {
        Step::Discover => DISCOVER,
        Step::Plan => PLAN,
        Step::Run => RUN,
        Step::Swap => SWAP,
        Step::Verify => VERIFY,
        Step::Integrate => INTEGRATE,
        Step::Respond => RESPOND,
    }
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
/// both `build_check` and `deploy_check` when it is linked.
pub fn preflight_hint(step: Step, linked: bool) -> Option<&'static str> {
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

/// The fit tables and the SDK's whereabouts, for the `playbook` tool.
pub fn topic(topic: &str) -> Option<&'static str> {
    match topic {
        "fit" => Some(FIT),
        "sdk" => Some(SDK),
        _ => None,
    }
}

pub const TOPICS: &[&str] = &["fit", "sdk"];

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
# The Infra SDK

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_step_and_topic_says_something() {
        for s in [
            Step::Discover,
            Step::Plan,
            Step::Run,
            Step::Swap,
            Step::Verify,
            Step::Integrate,
            Step::Respond,
        ] {
            assert!(step(s).starts_with("## "), "{}", s.name());
        }
        for t in TOPICS {
            assert!(topic(t).is_some());
        }
        let unlinked_intro = intro("orders", false, false);
        assert!(unlinked_intro.contains("`orders` service"));
        assert!(unlinked_intro.contains("`build_check`"));
        assert!(!unlinked_intro.contains("`deploy_check`"));

        let linked_intro = intro("lead", true, true);
        assert!(linked_intro.contains("change code only then"));
        assert!(linked_intro.contains("`build_check`"));
        assert!(linked_intro.contains("`deploy_check`"));

        for s in [Step::Verify, Step::Integrate] {
            let unlinked = preflight_hint(s, false).unwrap();
            assert!(unlinked.contains("`build_check`"));
            assert!(!unlinked.contains("`deploy_check`"));
            let linked = preflight_hint(s, true).unwrap();
            assert!(linked.contains("`build_check`"));
            assert!(linked.contains("`deploy_check`"));
        }
        assert!(preflight_hint(Step::Discover, true).is_none());
    }
}
