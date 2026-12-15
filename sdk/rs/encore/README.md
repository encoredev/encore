# Encore Cloud SDK for Rust

The Rust SDK for [Encore](https://encore.dev): declare the infrastructure your
application uses in code, and Encore provisions it locally and in your own AWS
or GCP account.

The SDK covers infrastructure only: SQL databases, Pub/Sub topics and
subscriptions, object storage buckets, Redis and ClickHouse databases, cron
jobs, secrets, metrics and tracing. Keep Axum, tonic or your existing HTTP
framework for your endpoints. Services are declared in language-agnostic
`encore.service.json` files, not in Rust.

## Installation

The package is `encore-dev`, and its library is `encore`:

```sh
cargo add encore-dev
```

Keep `encore-dev` at the version of the Encore CLI you run it with
(`encore version` prints it). To install the CLI, see
[encore.dev/docs/rs](https://encore.dev/docs/rs).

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
