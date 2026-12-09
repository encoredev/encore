//! The platform's GraphQL endpoint.
//!
//! A third response convention, and the odd one out. The REST endpoints wrap
//! everything in `{ok, data, error}` and signal failure with a status; GraphQL
//! returns a bare `{data, errors}` and reports failure **at HTTP 200**. A client
//! that only checked the status would read a refusal as an empty success.
//!
//! Only reached for what REST cannot do. `POST /apps` creates an ordinary app
//! perfectly well; the GitHub variants need `createApp`'s `createGitHubRepo` and
//! `importGitHubRepo` inputs, and the account links and installations those
//! reference exist nowhere in REST — the REST GitHub routes read a *legacy*
//! per-user record and never yield an `accountLinkID`.
//!
//! Note that `/graphql` is behind a gzip middleware keyed on `Accept-Encoding`,
//! which this client sends. So every reply here arrives compressed whatever its
//! size — see the `gzip` feature note in `Cargo.toml`.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::client::PlatformClient;
use crate::error::PlatformError;
use crate::secret::Secret;

/// The path every GraphQL operation goes to.
const PATH: &str = "/graphql";

/// A GraphQL request, in the shape the endpoint expects.
#[derive(Debug, Serialize)]
struct Request<'a, V> {
    query: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    variables: Option<V>,
    /// Sent so the platform's logs name the operation rather than a hash of it,
    /// which is the difference between a readable trace and an unreadable one.
    #[serde(rename = "operationName", skip_serializing_if = "Option::is_none")]
    operation_name: Option<&'a str>,
}

/// A GraphQL reply.
///
/// The bound is stated rather than inferred: `#[serde(default)]` on a generic
/// field makes `serde_derive` over-approximate and demand `T: Default`, which
/// callers have no reason to satisfy.
#[derive(Debug, Deserialize)]
#[serde(bound(deserialize = "T: DeserializeOwned"))]
struct Reply<T> {
    #[serde(default)]
    data: Option<T>,
    #[serde(default)]
    errors: Vec<GraphQlError>,
}

/// One entry from a GraphQL `errors` array.
#[derive(Debug, Clone, Deserialize)]
pub struct GraphQlError {
    /// What went wrong, in prose the platform wrote.
    #[serde(default)]
    pub message: String,
    /// Which field failed, as a path from the query root.
    #[serde(default)]
    pub path: Vec<serde_json::Value>,
    /// Structured specifics. The platform's resolvers put a stable `code` here —
    /// `VALIDATION_ERROR`, `REPOSITORY_ALREADY_EXISTS` — which is the only part
    /// worth branching on.
    #[serde(default)]
    pub extensions: serde_json::Map<String, serde_json::Value>,
}

impl GraphQlError {
    /// The `extensions.code` the platform tagged this with, if any.
    pub fn code(&self) -> Option<&str> {
        self.extensions.get("code")?.as_str()
    }
}

impl std::fmt::Display for GraphQlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.code() {
            Some(code) => write!(f, "{} ({code})", self.message),
            None => write!(f, "{}", self.message),
        }
    }
}

/// Everything a failed GraphQL operation reported.
///
/// A list, because GraphQL may refuse several fields of one query at once, and
/// keeping only the first would hide the rest.
#[derive(Debug, Clone)]
pub struct GraphQlErrors(pub Vec<GraphQlError>);

impl GraphQlErrors {
    /// Whether any of these carries `code`.
    ///
    /// How a caller acts on a specific refusal — a repository that already
    /// exists, say — without matching on prose that may be reworded.
    pub fn has_code(&self, code: &str) -> bool {
        self.0.iter().any(|err| err.code() == Some(code))
    }

    /// The first `extensions.code` present.
    pub fn code(&self) -> Option<&str> {
        self.0.iter().find_map(GraphQlError::code)
    }
}

impl std::error::Error for GraphQlErrors {}

impl std::fmt::Display for GraphQlErrors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.split_first() {
            None => write!(f, "the Encore platform refused the request"),
            Some((first, [])) => write!(f, "{first}"),
            Some((first, rest)) => write!(f, "{first} (and {} more)", rest.len()),
        }
    }
}

impl PlatformClient {
    /// Runs a GraphQL operation and returns its `data`.
    ///
    /// `operation` names the operation for the platform's logs; it must match the
    /// name in `query`.
    ///
    /// Failure arrives as a 200 with a populated `errors`, so that is checked
    /// before `data` — and checked even when `data` is present, since GraphQL
    /// may return both when one field of several failed.
    pub async fn graphql<V, T>(
        &self,
        operation: &str,
        query: &str,
        variables: V,
        auth: &Secret,
    ) -> Result<T, PlatformError>
    where
        V: Serialize,
        T: DeserializeOwned,
    {
        self.graphql_with(operation, query, variables, Some(auth))
            .await
    }

    /// As [`graphql`](Self::graphql), with the token optional.
    ///
    /// For the few operations the platform also accepts anonymously — telemetry,
    /// which is reported whether or not anyone is logged in. Everything else
    /// goes through [`graphql`](Self::graphql), so forgetting a token is a type
    /// error rather than a refusal at runtime.
    pub(crate) async fn graphql_with<V, T>(
        &self,
        operation: &str,
        query: &str,
        variables: V,
        auth: Option<&Secret>,
    ) -> Result<T, PlatformError>
    where
        V: Serialize,
        T: DeserializeOwned,
    {
        let request = Request {
            query,
            variables: Some(variables),
            operation_name: Some(operation),
        };

        let reply: Reply<T> = self.post_unwrapped(PATH, &request, auth).await?;

        if !reply.errors.is_empty() {
            return Err(PlatformError::GraphQl {
                operation: operation.to_owned(),
                errors: GraphQlErrors(reply.errors),
            });
        }

        reply.data.ok_or_else(|| PlatformError::Malformed {
            method: "POST".to_owned(),
            path: PATH.to_owned(),
            status: 200,
            reason: format!("{operation} returned neither data nor errors"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PlatformConfig;
    use crate::test_server::serve;

    #[derive(Debug, Deserialize)]
    struct Me {
        username: String,
    }

    async fn client(replies: Vec<(u16, &str)>) -> (PlatformClient, crate::test_server::Fake) {
        let (base, fake) = serve(replies).await;
        let client = PlatformClient::new(PlatformConfig::new(&base, "9.9.9").unwrap()).unwrap();
        (client, fake)
    }

    fn token() -> Secret {
        Secret::new("tok".to_owned())
    }

    #[tokio::test]
    async fn a_successful_operation_yields_its_data() {
        let (client, fake) = client(vec![(200, r#"{"data":{"username":"fredr"}}"#)]).await;

        let me: Me = client
            .graphql(
                "Me",
                "query Me { username }",
                serde_json::json!({}),
                &token(),
            )
            .await
            .unwrap();

        assert_eq!(me.username, "fredr");

        let seen = &fake.requests()[0];
        assert_eq!(
            (seen.method.as_str(), seen.path.as_str()),
            ("POST", "/graphql")
        );
        let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
        assert_eq!(body["query"], "query Me { username }");
        assert_eq!(body["operationName"], "Me");
        assert_eq!(seen.headers.get("authorization").unwrap(), "Bearer tok");
    }

    #[tokio::test]
    async fn a_refusal_arrives_as_a_success_and_is_still_a_refusal() {
        // The trap this whole module exists to avoid: GraphQL reports failure at
        // HTTP 200, so a client that branched on the status would read this as an
        // empty success and carry on.
        let body = r#"{"errors":[{"message":"Repository already exists",
            "path":["createApp"],"extensions":{"code":"REPOSITORY_ALREADY_EXISTS"}}]}"#;
        let (client, _) = client(vec![(200, body)]).await;

        let err = client
            .graphql::<_, Me>(
                "Me",
                "query Me { username }",
                serde_json::json!({}),
                &token(),
            )
            .await
            .unwrap_err();

        let PlatformError::GraphQl { errors, .. } = &err else {
            panic!("{err:?}");
        };
        assert!(errors.has_code("REPOSITORY_ALREADY_EXISTS"), "{errors:?}");
        // The reason rides on the source, as everywhere else in `PlatformError`:
        // the message says what failed, the cause says why.
        assert_eq!(
            errors.to_string(),
            "Repository already exists (REPOSITORY_ALREADY_EXISTS)"
        );
    }

    #[tokio::test]
    async fn every_refusal_is_kept_not_just_the_first() {
        // GraphQL may refuse several fields of one query, and dropping the rest
        // would hide whichever the caller actually needed to hear about.
        let body = r#"{"errors":[
            {"message":"first","extensions":{"code":"A"}},
            {"message":"second","extensions":{"code":"B"}}
        ]}"#;
        let (client, _) = client(vec![(200, body)]).await;

        let err = client
            .graphql::<_, Me>(
                "Me",
                "query Me { username }",
                serde_json::json!({}),
                &token(),
            )
            .await
            .unwrap_err();

        let PlatformError::GraphQl { errors, .. } = &err else {
            panic!("{err:?}");
        };
        assert_eq!(errors.0.len(), 2);
        assert!(errors.has_code("B"), "the second was dropped");
        // The cause names the first and counts the rest, so nothing is silent.
        assert!(errors.to_string().contains("and 1 more"), "{errors}");
    }

    #[tokio::test]
    async fn errors_are_checked_even_when_data_came_back_too() {
        // A partial result: one field resolved, another failed. Returning the
        // data would let a caller act on a half-finished operation.
        let body = r#"{"data":{"username":"fredr"},
            "errors":[{"message":"nope","extensions":{"code":"X"}}]}"#;
        let (client, _) = client(vec![(200, body)]).await;

        let result = client
            .graphql::<_, Me>(
                "Me",
                "query Me { username }",
                serde_json::json!({}),
                &token(),
            )
            .await;

        assert!(result.is_err(), "a partial result was accepted");
    }

    #[tokio::test]
    async fn a_reply_with_neither_data_nor_errors_is_malformed() {
        let (client, _) = client(vec![(200, "{}")]).await;

        let err = client
            .graphql::<_, Me>(
                "Me",
                "query Me { username }",
                serde_json::json!({}),
                &token(),
            )
            .await
            .unwrap_err();

        assert!(matches!(err, PlatformError::Malformed { .. }), "{err:?}");
    }

    #[test]
    fn an_error_without_a_code_still_reads_as_something() {
        let bare = GraphQlError {
            message: "something went wrong".to_owned(),
            path: Vec::new(),
            extensions: serde_json::Map::new(),
        };
        assert_eq!(bare.to_string(), "something went wrong");
        assert_eq!(bare.code(), None);
    }
}
