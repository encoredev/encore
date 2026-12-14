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

Encore lets AI agents ship to production safely, at scale, in your own cloud. Agents can run and validate locally and in sandboxes, while Encore handles provisioning, networking, security, permissions, and deployment in your own AWS or GCP account.

Rather than teaching agents how to safely update Terraform, configure cloud infrastructure, manage IAM policies, or follow engineering best practices, Encore removes that complexity from the agent's scope and builds those practices into the tools they use.

Encore has two parts that work together:

- **The Cloud SDK** *(open source, for TypeScript, Go, Python, and Rust)*: Simple, composable primitives for declaring the cloud resources your application needs (PostgreSQL, Pub/Sub, object storage, Redis, cron jobs, typed config, and secrets) directly in your application code, while keeping your own web framework.
- **The Encore Platform** *(optional managed platform)*: Turns those declarations into working infrastructure across isolated development environments, per-PR preview environments, and production in your own AWS or GCP account. It automatically handles provisioning, networking, least-privilege IAM, observability, and deployments.

You can also use just the open source Cloud SDK and CLI for local development or in self-hosted sandboxes, build container images with `encore build docker`, and provision production infrastructure yourself with Terraform or any other tool.

## Why Encore?

- **No separate infrastructure code to generate or maintain.** Connecting services to databases, wiring Pub/Sub, managing credentials, and configuring IAM is the same boilerplate on every service. Generating Terraform or Docker Compose files gives developers and coding agents a second implementation to debug alongside the app. With Encore, resources are declared directly in application code and parsed statically.
- **Test against real infrastructure, not mocks.** Unit tests with mocked queues or databases miss integration failures across services (for example, a message gets published, but the subscriber fails to decode or process it). `encore run`, `encore check`, and `encore test` start local Postgres, Pub/Sub, object storage, and Redis with no Docker dependency, so developers and agents can exercise real cross-service flows on a laptop or inside a sandbox container before opening a PR.
- **Consistent provisioning and least-privilege IAM in your cloud.** Because Encore builds an application graph from your source code, it knows which service reads or writes to which database, bucket, or topic. On deploy, the Encore Platform provisions those resources in your AWS or GCP account and derives IAM roles and network rules directly from the code paths, while keeping environment config (sizing, VPC, policies) out of application code.
- **Works with your existing stack and tools.** Keep your HTTP framework (Express, Fastify, Hono, NestJS, FastAPI, Django, Flask, `net/http`, Axum, etc.) and use any coding agent (Claude Code, Codex, Cursor, VS Code, Zed, or any MCP client).

## The Cloud SDK

Keep your existing API framework and use the Cloud SDK to import cloud-agnostic backend infrastructure directly in code. You can mix TypeScript, Go, Python, and Rust services in the same application, with generated typed clients (OpenAPI, gRPC, GraphQL) and automatic distributed tracing across services.

#### TypeScript (`@encore.dev/sdk`)

```typescript
import { Database } from "@encore.dev/sdk/storage/postgres";
import { Topic } from "@encore.dev/sdk/pubsub";
import { Bucket } from "@encore.dev/sdk/storage/objects";
import { Database as RedisDatabase } from "@encore.dev/sdk/storage/redis";

const db = new Database("orders", { migrations: "./migrations" });
const events = new Topic<OrderEvent>("order-events");
const invoices = new Bucket("invoices", { versioned: true });
const cache = new RedisDatabase("sessions");
```

#### Python (`encore-dev`)

```python
from encore import pubsub
from encore.storage import objects, postgres, redis

db = postgres.Database("orders", migrations="./migrations")
events = pubsub.Topic[OrderEvent]("order-events")
invoices = objects.Bucket("invoices", versioned=True)
cache = redis.Database("sessions")
```

#### Rust (`encore-dev`)

```rust
use encore::objects::Bucket;
use encore::pubsub::Topic;
use encore::storage::{postgres, redis};

static DB: postgres::Database = postgres::Database::new("orders").migrations("./migrations");
static EVENTS: Topic<OrderEvent> = Topic::new("order-events");
static INVOICES: Bucket = Bucket::new("invoices").versioned();
static CACHE: redis::Database = redis::Database::new("sessions");
```

#### Go (`sdk.encore.dev/v2`)

```go
import (
	"sdk.encore.dev/v2/pubsub"
	"sdk.encore.dev/v2/storage/objects"
	"sdk.encore.dev/v2/storage/postgres"
	"sdk.encore.dev/v2/storage/redis"
)

var db = postgres.NewDatabase("orders", postgres.DatabaseConfig{Migrations: "./migrations"})
var events = pubsub.NewTopic[OrderEvent]("order-events", pubsub.TopicConfig{})
var invoices = objects.NewBucket("invoices", objects.BucketConfig{Versioned: true})
var cache = redis.NewDatabase("sessions", redis.DatabaseConfig{})
```

### How it works: From Code to Cloud Infrastructure

Each declaration becomes a node in Encore's static application graph. On `encore run` and `encore test`, Encore runs migrations and boots local infrastructure automatically. On deploy, the Encore Platform diffs the application graph against your target environment, provisions missing resources in your AWS or GCP account, wires up least-privilege IAM from actual code paths, and rolls out the new release:

| Resource | Local (`encore run` / `encore test`) | AWS | GCP | Also supported |
| --- | --- | --- | --- | --- |
| **Compute** | Local processes | Fargate / EKS | Cloud Run / GKE | |
| **PostgreSQL** | Bundled native Postgres | RDS / Aurora | Cloud SQL | Neon |
| **Pub/Sub** | Built-in local broker | SNS + SQS | Cloud Pub/Sub | |
| **Object Storage** | Local emulator | S3 | GCS | Cloudflare R2 |
| **Redis** | Built-in local Redis | ElastiCache | Memorystore | |
| **Cron Jobs** | Local scheduler & `encore cron trigger` | Encore Managed | Encore Managed | |
| **Secrets** | Secrets Manager | Secrets Manager | Secret Manager | |

### Built-in Guardrails: Separating Application Code from Cloud Config

Encore separates application semantics from environment-specific configuration. Application code declares *what* resources a service needs, never instance sizes, VPC topology, IAM policies, or production capacity. That gives your agents freedom to build without the freedom to misconfigure your cloud.

Encore provisions every resource with production-ready defaults, and lets you manage environment configuration separately in whatever way you choose:

- **Encore Platform dashboard:** Configure process allocation, instance sizes, replicas, networking, and approvals per environment. [See configuration docs](https://encore.dev/docs/platform/infrastructure/configuration).
- **Your AWS or GCP console:** Adjust cloud resources directly in your provider console; Encore reconciles changes on the next deploy.
- **Infrastructure as Code:** Manage configuration for Encore-provisioned resources alongside the rest of your stack via the [Terraform provider](https://encore.dev/docs/platform/integrations/terraform).

## Agentic Development Workflow

The same infrastructure model runs locally, in per-PR preview environments, and in production. That means validation shifts from "push, wait, and hope" to agents proving changes work against a running system before opening a PR:

1. **Local & sandbox agent environments:**
   - `encore run` starts every service and its local Postgres, Pub/Sub, object storage, and Redis with zero Docker setup, so it runs just as easily inside self-hosted agent sandboxes and containers as on a laptop.
   - `encore check` boots a fresh instance, runs requests against the running system, and exits cleanly so coding agents can validate full cross-service flows end-to-end in a single command.
   - `encore test` runs each service's native test suite (`vitest`/`bun test`, `go test`, `pytest`, `cargo test`) against isolated per-run infrastructure.
   - **Automatic worktree isolation:** Each git worktree (or Jujutsu workspace) gets its own isolated local infrastructure namespace, so multiple branches or parallel coding agents never collide.
2. **Per-PR preview environments:** Open a pull request and the Encore Platform spins up an ephemeral environment with real cloud infrastructure and optional [database branching](https://encore.dev/docs/platform/infrastructure/neon) for end-to-end validation before merge.
3. **Production in your own cloud:** Push to deploy. Encore provisions what changed in your AWS or GCP account, generates least-privilege IAM and firewall rules from your code, and rolls out safely.

See the [Development Workflow](https://encore.dev/docs/platform/workflow) docs for more.

### Works With Any Coding Agent

We strongly recommend both Encore skills for SDK guidance and local MCP so your agent can inspect the app and run tests. Select your agent in `encore app new` or `encore app init` to see setup options. For an existing Encore app, rerun `encore app init`. The CLI only runs the user-level setup commands you select.

You can also configure each integration manually.

- **Agent skills:** Install [Encore's skills](https://github.com/encoredev/skills) for your agent:

  ```bash
  npx skills add encoredev/skills
  ```

- **Project instruction files:** Generate pre-made Encore rules for your repo:

  ```bash
  encore llm-rules init
  ```

- **Encore MCP:** Configure your client once to launch `encore mcp` over stdio. Local tools work offline. On the first Cloud tool call, the proxy opens Encore’s consent page and returns the link in the tool response. Choose the apps and permissions to grant, then retry the call. The proxy saves this grant separately from your CLI login; run `encore mcp login` to sign in ahead of time or change the granted apps and permissions. For Codex, run `codex mcp add encore -- encore mcp`. For Claude Code, run `claude mcp add --transport stdio --scope user encore -- encore mcp`. Hosted agents can connect directly to the [Cloud MCP server](https://encore.dev/docs/platform/cloud-mcp).

See the [AI integration docs](https://encore.dev/docs/ai-integration) for details.

## Quick Start

Install the Encore CLI:

- **macOS:** `brew install encoredev/tap/encore`
- **Linux:** `curl -L https://encore.dev/install.sh | bash`
- **Windows:** `iwr https://encore.dev/install.ps1 | iex`

Start a new app and add a service in TypeScript, Go, Python, or Rust:

```bash
encore app new myapp
cd myapp
encore service new api    # choose a template (Fastify, FastAPI, Axum, Go, etc.)
encore run                # run locally with provisioned infra + dev dashboard
```
Full walkthrough in the [Quickstart guide](https://encore.dev/docs/quick-start).

Or add Encore to an existing backend without rewriting your routes:

```bash
cd your-existing-repo
encore app init
```
See the [adoption guide](https://encore.dev/docs/platform/migration/migrate-to-encore) for more details.


## The Encore Platform

[The Encore Platform](https://encore.dev/docs/platform/introduction) is the optional managed platform that automates cloud infrastructure in your own AWS or GCP account, so engineering teams can scale agentic development without scaling infrastructure bottlenecks:

- **Your cloud, your VPC:** Provisions standard AWS or GCP resources in your own account, VPC, or existing Kubernetes cluster (EKS / GKE).
- **Least-privilege security by default:** Automatically derives IAM roles, service permissions, and firewall rules from your application graph.
- **Ephemeral & persistent environments:** Automatic per-PR preview environments plus repeatable staging and production environments.
- **Governance and operational control:** Infrastructure approval workflows, auditable deployments, SSO, scoped/temporary deployment privileges, and custom organizational policies.
- **Built-in observability & architecture visibility:** Distributed tracing, logs, metrics, cost analytics, and an auto-generated service catalog and architecture diagram kept in sync with code.

See [pricing](https://encore.dev/pricing) for details.

You can skip the platform completely: run `encore build docker` to build standalone container images and supply your own infrastructure configuration (provisioned via Terraform, Pulumi, or any other tool). See the [self-hosting guide](https://encore.dev/docs/self-host/build).

### Migrating Away

Encore is designed to keep exit costs low. Your business logic and HTTP routing remain ordinary TypeScript, Go, Python, or Rust in your chosen framework, and your cloud resources live in your own AWS or GCP account. See the [migrate-away guide](https://encore.dev/docs/migrate-away) for details.

## Limitations

Encore has some known limitations:

- **Languages:** The Cloud SDK supports TypeScript (Node.js / Bun), Go, Python, and Rust.
- **Infrastructure scope:** Encore covers the core primitives most distributed backends depend on: services, gateways, PostgreSQL, Pub/Sub, object storage, Redis, cron jobs, typed config, and secrets. For specialized or domain-specific cloud services, you can use the provider's SDK or Terraform alongside Encore as normal.
- **Cloud providers:** The Encore Platform's automated cloud provisioning supports AWS and GCP (Azure is on the roadmap). Self-hosting via `encore build docker` works on any cloud or on-prem environment.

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
