//! The Encore Cloud platform client and the credentials it authenticates with.
//!
//! * [`app`] — apps on the platform: creating one, finding one, and how it
//!   deploys.
//! * [`bug_reports`] — reports about Encore itself, which agents file.
//! * [`env`](mod@env) — an app's environments, and whether one has anything
//!   running.
//! * [`credentials`] — the stored credential file: what is in it, and reading
//!   and replacing it safely.
//! * [`secret`] — a string wrapper that keeps tokens out of logs.
//! * [`secrets`] — an app's secrets: where each value applies, and setting one.
//! * [`secret_values`] — the values themselves, for a local run.
//! * [`service_templates`] — the templates `encore service new` picks from.
//! * [`app_templates`] — the example apps `encore app new` can start from.
//! * [`config`] — where the platform is and how this client identifies itself.
//! * [`error`] — what can go wrong, and what to suggest when it does.
//! * [`github`] — the GitHub account link, and the repositories it reaches.
//! * [`kubernetes`] — the clusters behind an environment, for a kubeconfig.
//! * [`graphql`] — the one endpoint that reports failure inside a 200.
//! * [`logs`] — an environment's log stream, over a WebSocket.
//! * [`org`] — the organizations an account can create an app in.
//! * [`sqldb`] — a Postgres connection to a database on Encore Cloud, tunnelled
//!   over a WebSocket.
//! * [`rollout`] — rollouts: starting one, listing them, reading one.
//! * [`rollout_logs`] — a rollout's stage logs, as server-sent events.
//! * [`telemetry`] — reporting which CLI features are used.
//! * [`client`] — the HTTP client over the platform's two request conventions.
//! * [`token`] — access tokens, and refreshing them when they age out.
//! * [`login`] — exchanging a key or an OAuth handshake for credentials.
// `PlatformError` is 88 bytes (mostly two `String`s and a `serde_json::Value`
// inside `ApiError`), which trips clippy's `result_large_err` — its estimate is
// conservative and reports "at least 128". Boxing the payload to satisfy that
// would add indirection to a public error type and an allocation on every
// failure, to save copying a few dozen bytes on calls that are network round
// trips anyway. The same lint is already tolerated elsewhere in the workspace.
#![allow(clippy::result_large_err)]

pub mod app;
pub mod app_templates;
pub mod bug_reports;
pub mod client;
pub mod config;
pub mod credentials;
pub mod env;
pub mod error;
pub mod github;
pub mod graphql;
pub mod kubernetes;
pub mod login;
pub mod logs;
pub mod org;
pub mod rollout;
pub mod rollout_logs;
pub mod secret;
pub mod secret_values;
pub mod secrets;
pub mod service_templates;
pub mod sqldb;
pub mod telemetry;
pub mod tls;
pub mod token;
mod websocket;

/// A fake platform server, shared by the client and token-source tests.
#[cfg(test)]
mod test_server;

pub use app::{App, GitHubLink, InvalidAppName, NewApp};
pub use client::{Conditional, PlatformClient};
pub use config::PlatformConfig;
pub use credentials::{CredentialStore, Credentials, CredentialsError, Identity};
pub use error::{ApiError, AuthError, PlatformError};
pub use login::{LoginResponse, auth_key_from_env};
pub use secret::Secret;
pub use token::{TokenResponse, TokenSource};
