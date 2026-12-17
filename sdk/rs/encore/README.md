# Encore Cloud SDK for Rust

Use `encore-dev` with Axum, tonic, or your existing Rust framework. Declare
Postgres databases, Pub/Sub topics and subscriptions, storage buckets,
Redis, ClickHouse, cron jobs, and secrets as module-level statics. The SDK
also provides metrics and tracing. The [Rust SDK](https://encore.dev/docs/rs)
is in early access. APIs may change.

`encore run` starts your service with local infrastructure. Use
[`encore test`](https://encore.dev/docs/rs/develop/testing) to run tests
with isolated resources. The optional [Encore Platform](https://encore.dev/docs/platform/deploy/own-cloud)
can provision the resources you declare and deploy your service in your own AWS account
or Google Cloud project. Postgres can run on Amazon RDS or Cloud SQL.
Managed deployment to your cloud requires a [paid plan](https://encore.dev/pricing)
plus your cloud provider's charges.

## Installation

The package is `encore-dev`, and its library is `encore`:

```sh
cargo add encore-dev
```

Keep `encore-dev` at the version of the Encore CLI you run it with
(`encore version` prints it).

## The Encore CLI

Install the CLI to run your app locally.

```sh
brew install encoredev/tap/encore              # macOS
curl -L https://encore.dev/install.sh | bash   # Linux
iwr https://encore.dev/install.ps1 | iex       # Windows
```

For a new app, the [starter](https://github.com/encoredev/examples/tree/cloud-sdk/apps/hello-world-rust)
uses Rust and Cargo with edition 2024 support and includes a service and gateway.

```sh
encore app new myapp --template hello-world-rust
cd myapp
encore run
```

In a second terminal, run `curl http://api.localhost:4000/hello/World`
with the port printed by the CLI. Expect `{"message":"Hello, World!"}`. Use the
[quickstart](https://encore.dev/docs/quick-start) to add Postgres.

For an existing backend, [start with one service](https://encore.dev/docs/platform/migration/migrate-to-encore).
Run `encore app init` to create `encore.app.json`, add `encore.service.json`,
and configure `encore.gateway.json` for public routes.

For Axum, pass your router to `encore::run(app).await`.
This binds the address in `ENCORE_LISTEN_ADDR` and starts subscriptions.
Existing databases and queues can [stay external](https://encore.dev/docs/platform/migration/from-iac).
Use test connections for them locally.

## For AI coding agents

- Add Encore's MCP server to call endpoints, query databases and read traces:
  `claude mcp add --transport stdio --scope user encore -- encore mcp`
  (Claude Code) or `codex mcp add encore -- encore mcp` (Codex). See
  [AI integration](https://encore.dev/docs/ai-integration).
- Install Encore's skills with `npx skills add encoredev/skills`, or add
  instruction files to the repo with `encore llm-rules init`.
- Docs for agents: https://encore.dev/llms.txt

## Declare resources

Resources are module-level statics built by `const` constructors. Encore finds
them in your code, provisions them, and connects your application to them at
runtime:

```rust,ignore
use axum::{Json, Router, http::StatusCode, routing::post};
use encore::pubsub::Topic;
use encore::storage::postgres::Database;
use serde::{Deserialize, Serialize};

static DB: Database = Database::new("orders").migrations("./migrations");

#[derive(Serialize, Deserialize)]
struct OrderPlaced {
    id: String,
}

static ORDERS: Topic<OrderPlaced> = Topic::new("order-placed");

async fn place_order(Json(order): Json<OrderPlaced>) -> StatusCode {
    let inserted = DB
        .execute("INSERT INTO orders (id) VALUES ($1)", &[&order.id])
        .await;
    if inserted.is_err() || ORDERS.publish(&order).await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR;
    }
    StatusCode::CREATED
}

#[tokio::main]
async fn main() -> Result<(), encore::Error> {
    let app = Router::new().route("/orders", post(place_order));
    encore::run(app).await
}
```

`encore::run` serves the router on the address Encore assigns, traces each
request, starts the service's Pub/Sub subscriptions, and shuts down gracefully.

Run the app with `encore run`, and test it with `encore test`, which gives each
test its own databases and other infrastructure.

## Learn more

- [Documentation](https://encore.dev/docs/rs)
- [API reference](https://docs.rs/encore-dev)
- [Source and issues](https://github.com/encoredev/encore)
- [Discord](https://encore.dev/discord)

## License

MPL-2.0
