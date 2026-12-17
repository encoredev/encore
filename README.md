<p align="center" dir="auto">
<a href="https://encore.dev"><img src="https://user-images.githubusercontent.com/78424526/214602214-52e0483a-b5fc-4d4c-b03e-0b7b23e012df.svg" width="160px" alt="Encore"></a>
<br/><br/>
<b>Encore: The agentic development platform for building distributed systems in your own cloud</b><br/><br/>

[![License](https://img.shields.io/badge/license-MPL--2.0-blue.svg)](LICENSE)
[![Discord](https://img.shields.io/discord/814482502336905216?label=discord)](https://encore.dev/discord)
[![TypeScript SDK](https://img.shields.io/npm/v/@encore.dev/sdk?label=npm)](https://www.npmjs.com/package/@encore.dev/sdk)
[![Python SDK](https://img.shields.io/pypi/v/encore-dev?label=pypi)](https://pypi.org/project/encore-dev/)
[![Rust SDK](https://img.shields.io/crates/v/encore-dev?label=crates.io)](https://crates.io/crates/encore-dev)
[![Go SDK](https://img.shields.io/badge/go-sdk.encore.dev%2Fv2-00ADD8)](https://pkg.go.dev/sdk.encore.dev/v2)

</p>

## What is Encore?

Encore lets you declare infrastructure in application code, run it locally, and deploy your backend to your own AWS account or Google Cloud project. Keep the framework you use for HTTP, whether that's Express, FastAPI, Go's `net/http`, or Axum.

- **The open-source Cloud SDK and CLI** start local versions of the resources your services declare. For example, a developer or coding agent can start a Node.js API with Postgres and a background worker, publish a test order, and check the worker's database write locally.
- **The optional [Encore Platform](https://encore.dev/docs/platform/deploy/own-cloud)** provisions resources and deploys services in your cloud. For that API, it can set up ECS on Fargate, RDS, and SNS/SQS on AWS, or Cloud Run, Cloud SQL, and Pub/Sub on Google Cloud. This requires a [paid plan](https://encore.dev/pricing), plus your provider's charges.

**Already running on ECS or Cloud Run?** If you just need another instance of an existing worker, use your deployment pipeline. If you're adding a new service, you can [try Encore with just that service](https://encore.dev/docs/platform/migration/migrate-to-encore). Keep shared databases and queues [under their current owner](https://encore.dev/docs/platform/migration/from-iac) and use your existing clients to reach them. You can also [self-host](https://encore.dev/docs/self-host/build) with your own CI and infrastructure.

**Using Encore v1?** Apps with `encore.app` and `encore.dev/...` imports use the [v1 documentation](https://encore.dev/docs/v1). The Cloud SDK examples below use `encore.app.json` and different packages. See [Migrating from v1](https://encore.dev/docs/migrate-from-v1) before changing imports.

## Why Encore?

- **Declare resources where you use them.** Encore analyzes the declarations in your application code. You can add a database or a queue without maintaining a separate Terraform module for each service.
- **Test locally.** `encore run` starts the app with local Postgres, a Pub/Sub broker, object storage, and Redis as needed. Use a system test to check that a published order reaches the worker. Service tests record published messages for assertions without delivering them automatically.
- **Separate application code from cloud settings.** Choose compute, networking, and database sizing per environment. Encore Platform uses the application graph to provision the resources each service needs.
- **Works with your existing stack and tools.** Keep your HTTP framework (Express, Fastify, Hono, NestJS, FastAPI, Django, Flask, `net/http`, Axum, etc.) and use any coding agent (Claude Code, Codex, Cursor, VS Code, Zed, or any MCP client).

## The Cloud SDK

You can mix TypeScript, Go, Python, and Rust services in the same application. The examples below show four ways to declare the same resources for an orders service in a [starter app](#quick-start). Choose one language. Add the declarations at module scope, reusing imports the starter already has. In a `migrations` directory next to that file, add `1_create_orders.up.sql` containing `CREATE TABLE orders (id text PRIMARY KEY);`.

#### [TypeScript](https://encore.dev/docs/ts) (`@encore.dev/sdk`)

In the TypeScript starter, edit `hello/index.ts`.

```typescript
import { Database } from "@encore.dev/sdk/storage/postgres";
import { Topic } from "@encore.dev/sdk/pubsub";
import { Bucket } from "@encore.dev/sdk/storage/objects";
import { Database as RedisDatabase } from "@encore.dev/sdk/storage/redis";

type OrderEvent = { id: string };

const db = new Database("orders", { migrations: "./migrations" });
const events = new Topic<OrderEvent>("order-events");
const invoices = new Bucket("invoices", { versioned: true });
const cache = new RedisDatabase("sessions");
```

#### [Python](https://encore.dev/docs/py) (`encore-dev`)

In `hello/main.py`, use the starter's Pydantic 2 dependency for the message type.

```python
from encore import pubsub
from encore.storage import objects, postgres, redis
from pydantic import BaseModel


class OrderEvent(BaseModel):
    id: str


db = postgres.Database("orders", migrations="./migrations")
events = pubsub.Topic[OrderEvent]("order-events")
invoices = objects.Bucket("invoices", versioned=True)
cache = redis.Database("sessions")
```

#### [Rust](https://encore.dev/docs/rs) (`encore-dev`)

In the Rust starter, edit `hello/src/main.rs`. Its `serde` dependency already includes the `derive` feature.

```rust
use encore::objects::Bucket;
use encore::pubsub::Topic;
use encore::storage::{postgres, redis};

#[derive(serde::Serialize, serde::Deserialize)]
struct OrderEvent {
    id: String,
}

static DB: postgres::Database = postgres::Database::new("orders").migrations("./migrations");
static EVENTS: Topic<OrderEvent> = Topic::new("order-events");
static INVOICES: Bucket = Bucket::new("invoices").versioned();
static CACHE: redis::Database = redis::Database::new("sessions");
```

#### [Go](https://encore.dev/docs/go) (`sdk.encore.dev/v2`)

In the Go starter, create `hello/resources.go`. Run `go mod tidy` in `hello` after adding the imports to pick up the Postgres driver dependencies.

```go
package main

import (
	"sdk.encore.dev/v2/pubsub"
	"sdk.encore.dev/v2/storage/objects"
	"sdk.encore.dev/v2/storage/postgres"
	"sdk.encore.dev/v2/storage/redis"
)

type OrderEvent struct {
	ID string `json:"id"`
}

var db = postgres.NewDatabase("orders", postgres.DatabaseConfig{Migrations: "./migrations"})
var events = pubsub.NewTopic[OrderEvent]("order-events", pubsub.TopicConfig{})
var invoices = objects.NewBucket("invoices", objects.BucketConfig{Versioned: true})
var cache = redis.NewDatabase("sessions", redis.DatabaseConfig{})
```

### Verify the local database

Start the app with `encore run`. From another terminal in the app directory, check that the migration created the table.

```bash
encore postgres query --database orders 'SELECT count(*) AS stored_orders FROM orders'
```

A fresh database returns `0`. To test a background job, add a subscription, publish a test event, and assert the resulting write separately.

### How it works: From Code to Cloud Infrastructure

Each declaration becomes a node in Encore's static application graph. On `encore run` and `encore test`, Encore runs migrations and boots local infrastructure automatically. On deploy, the Encore Platform diffs the application graph against your target environment, provisions missing resources in your AWS or GCP account, and rolls out the new release. These are common deployment targets.

| Resource | Local (`encore run` / `encore test`) | [AWS](https://encore.dev/docs/platform/infrastructure/aws) | [Google Cloud (GCP)](https://encore.dev/docs/platform/infrastructure/gcp) | Also supported |
| --- | --- | --- | --- | --- |
| **Compute** | Local processes | Fargate / EKS | Cloud Run / GKE | |
| **PostgreSQL** | Bundled native Postgres | RDS / Aurora | Cloud SQL | Neon |
| **Pub/Sub** | Local broker or test recorder | SNS + SQS | Cloud Pub/Sub | |
| **Object Storage** | Local emulator | S3 | GCS | Cloudflare R2 |
| **Redis** | Built-in local Redis | ElastiCache | Memorystore | |
| **Cron Jobs** | Opt-in scheduling or `encore cron trigger` | Encore Managed | Encore Managed | |
| **Secrets** | Local overrides or synced values | Secrets Manager | Secret Manager | |

### Built-in Guardrails: Separating Application Code from Cloud Config

Encore separates application semantics from environment-specific configuration. Application code declares *what* resources a service needs. Review changes to those declarations alongside the code, including which services can access each resource.

- **Encore Platform dashboard:** Configure process allocation, instance sizes, replicas, networking, and approvals per environment. [See configuration docs](https://encore.dev/docs/platform/infrastructure/configuration).
- Check [how Encore handles drift](https://encore.dev/docs/platform/infrastructure/configuration) before changing settings directly in your cloud console.
- Keep shared resources in Terraform and [connect to them as external dependencies](https://encore.dev/docs/platform/migration/from-iac).

## Agentic Development Workflow

The same infrastructure model runs locally, in per-PR preview environments, and in production. That means validation shifts from "push, wait, and hope" to agents proving changes work against a running system before opening a PR:

1. **Local & sandbox agent environments:**
   - `encore run` starts every service and its local Postgres, Pub/Sub, object storage, and Redis with zero Docker setup, so it runs just as easily inside self-hosted agent sandboxes and containers as on a laptop.
   - `encore check` starts a fresh instance and checks that it boots. Supply HTTP requests to exercise specific routes. See `encore check --help` for the request format in your CLI version.
   - `encore test` runs each service's native test suite (`vitest`/`bun test`, `go test`, `pytest`, `cargo test`) against isolated per-run infrastructure.
   - Each Git worktree (or Jujutsu workspace) gets its own local infrastructure namespace. Use separate test credentials and data for external dependencies, which remain shared unless you isolate them yourself.
2. When **preview environments** are enabled, opening a pull request creates an ephemeral environment with real cloud infrastructure and optional [database branching](https://encore.dev/docs/platform/infrastructure/neon) for end-to-end validation before merge.
3. To deploy to **production in your own cloud**, configure a deployment branch or deploy manually. Verify the environment's cloud account or project, region, and revision before checking the running service.

See the [Development Workflow](https://encore.dev/docs/platform/workflow) docs for more.

### Works With Any Coding Agent

Encore integrates with any AI coding agent through skills, language-aware instruction files, and MCP servers:

- **Agent skills:** Install [Encore's skills](https://github.com/encoredev/skills) for your agent:

  ```bash
  npx skills add encoredev/skills
  ```

- **Project instruction files:** Generate pre-made Encore rules for your repo:

  ```bash
  encore llm-rules init
  ```

- **Encore MCP:** Configure your client once to launch `encore mcp` over stdio. Local tools work offline. The proxy prefixes Platform tools with `cloud_`, so `cron_trigger` runs locally and `cloud_cron_trigger` runs in a deployed environment. On the first Cloud tool call, the proxy opens Encore’s consent page and returns the link in the tool response. Choose the apps and permissions to grant, then retry the call. The proxy saves this grant separately from your CLI login; run `encore mcp login` to sign in ahead of time or change the granted apps and permissions. For Codex, run `codex mcp add encore -- encore mcp`. For Claude Code, run `claude mcp add --transport stdio --scope user encore -- encore mcp`. Hosted agents can connect directly to the [Cloud MCP server](https://encore.dev/docs/platform/cloud-mcp).

See the [AI integration docs](https://encore.dev/docs/ai-integration) for details.

## Quick Start

Install the Encore CLI:

- **macOS:** `brew install encoredev/tap/encore`
- **Linux:** `curl -L https://encore.dev/install.sh | bash`
- **Windows:** `iwr https://encore.dev/install.ps1 | iex`

Start with a TypeScript service and gateway using Bun, or choose another [app template](https://github.com/encoredev/examples/tree/cloud-sdk/apps).

```bash
encore app new myapp --template hello-world-typescript
cd myapp
encore run
```

In a second terminal, run `curl http://api.localhost:4000/hello/World` using the port printed by the CLI. Expect `{"message":"Hello, World!"}`. Follow the [quickstart](https://encore.dev/docs/quick-start) to add Postgres.

Or add Encore to an existing backend without rewriting your routes:

```bash
cd your-existing-repo
encore app init
```

This creates `encore.app.json`. [Describe one service](https://encore.dev/docs/platform/migration/migrate-to-encore) in `encore.service.json`, configure a gateway for public routes, and listen on `ENCORE_LISTEN_ADDR`. Point external clients at test resources before starting the app.

## The Encore Platform

[The Encore Platform](https://encore.dev/docs/platform/introduction) is the optional managed platform that automates cloud infrastructure in your own AWS or GCP account, so engineering teams can scale agentic development without scaling infrastructure bottlenecks:

- **Your cloud, your VPC:** Provisions standard AWS or GCP resources in your own account, VPC, or existing Kubernetes cluster (EKS / GKE).
- Configure permissions for each deployment. See [pricing](https://encore.dev/pricing) for plan-specific features such as least-privilege IAM management.
- **Ephemeral & persistent environments:** Automatic per-PR preview environments plus repeatable staging and production environments.
- **Governance and operational control:** Infrastructure approval workflows, auditable deployments, SSO, scoped/temporary deployment privileges, and custom organizational policies.
- **Built-in observability & architecture visibility:** Distributed tracing, logs, metrics, cost analytics, and an auto-generated service catalog and architecture diagram kept in sync with code.

To [self-host](https://encore.dev/docs/self-host/build), build images with `encore build docker --tag myapp-{name}:latest`, provision infrastructure with your own tools, and supply [runtime configuration](https://encore.dev/docs/self-host/configure-infra).

### Migrating Away

If you leave the Platform, you can continue using the Cloud SDK and take over provisioning, configuration, and deployments. To remove the SDK too, replace its resource declarations and calls with your own clients and connection setup. See [Migrating away](https://encore.dev/docs/migrate-away).

## Limitations

Encore has some known limitations:

- The Cloud SDK supports TypeScript (Node.js / Bun), Go, Python, and Rust. The [Python](https://encore.dev/docs/py) and [Rust](https://encore.dev/docs/rs) SDKs are in early access.
- **Infrastructure scope:** Encore covers the core primitives most distributed backends depend on: services, gateways, PostgreSQL, Pub/Sub, object storage, Redis, cron jobs, typed config, and secrets. For specialized or domain-specific cloud services, you can use the provider's SDK or Terraform alongside Encore as normal.
- Encore Platform automates provisioning on AWS and Google Cloud. For other clouds or on-premises environments, you can self-host.

## Who's Using Encore

150+ engineering teams are shipping production systems with Encore, including: Groupon, Echo (a Coinbase company), Pave Bank, Bookshop.org, Gradient Labs, Ashby, Later.com, Pallet, and Playwire. See [case studies](https://encore.dev/customers) to learn more.

> "Our engineers are 10x more productive with Encore. Work that used to take days of back-and-forth with infrastructure teams now happens automatically, with the same engineering standards enforced across every service. Encore has become the backbone of how we build and ship software with agents."
>
> Pavel Jakl, Senior Director of Engineering, Groupon

> "AI agents now let us build software much faster, and Encore gets it into production just as quickly. It's basically our DevOps team. It's become the foundation for how our engineers and agents build together."
>
> Nilkanth Patel, CTO, Pallet

## Resources

- [Encore website](https://encore.dev)
- [Documentation](https://encore.dev/docs)
- [Quickstart guide](https://encore.dev/docs/quick-start)
- [Migration guide](https://encore.dev/docs/platform/migration/migrate-to-encore)
- [Example apps](https://github.com/encoredev/examples/)
- [Discord](https://encore.dev/discord)
- [Book a 1:1 demo](https://encore.dev/book)
- [Contributing](CONTRIBUTING.md)

## License

Encore is licensed under the [Mozilla Public License 2.0](LICENSE).

The Cloud SDKs, parser, runtime, CLI, and everything needed to develop, build, and self-host an Encore application are Open Source. The Encore Platform is an optional commercial service.

See [CONTRIBUTING.md](CONTRIBUTING.md) for additional details.
