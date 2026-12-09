//! Reporting product telemetry: which CLI features are used.
//!
//! One GraphQL mutation, and the only operation in this crate that is sent with
//! or without a token. The platform records the event either way; when a token
//! is present it also links the anonymous id to the account, which is why the
//! CLI rotates that id on logout.
//!
//! Deciding *whether* to report, and with which id, is the CLI's business. This
//! module only knows the wire shape.

use serde::{Deserialize, Serialize};

use crate::PlatformClient;
use crate::error::PlatformError;
use crate::secret::Secret;

/// The mutation, as the Go CLI sent it.
const MUTATION: &str = "mutation Telemetry($msg: TelemetryMessage!) { telemetry(msg: $msg) }";

/// One telemetry event, in the shape of the platform's `TelemetryMessage` input.
#[derive(Debug, Clone, Serialize)]
pub struct Message {
    pub event: String,
    #[serde(rename = "anonymousId")]
    pub anonymous_id: String,
    /// Left off the wire when empty, as the Go CLI's `omitempty` did.
    #[serde(skip_serializing_if = "serde_json::Map::is_empty")]
    pub properties: serde_json::Map<String, serde_json::Value>,
}

#[derive(Serialize)]
struct Variables<'a> {
    msg: &'a Message,
}

#[derive(Deserialize)]
struct Reply {
    telemetry: bool,
}

/// Reports `message`, authenticated as `auth` when given and anonymously
/// otherwise.
///
/// Returns whether the platform accepted the event. A `false` is not an error
/// here, so that the caller decides what a refusal means, but it is one to
/// anything that tracks delivery.
pub async fn send(
    client: &PlatformClient,
    message: &Message,
    auth: Option<&Secret>,
) -> Result<bool, PlatformError> {
    let reply: Reply = client
        .graphql_with("Telemetry", MUTATION, Variables { msg: message }, auth)
        .await?;
    Ok(reply.telemetry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PlatformConfig;
    use crate::test_server::serve;

    async fn client(replies: Vec<(u16, &str)>) -> (PlatformClient, crate::test_server::Fake) {
        let (base, fake) = serve(replies).await;
        let client = PlatformClient::new(PlatformConfig::new(&base, "9.9.9").unwrap()).unwrap();
        (client, fake)
    }

    fn message(properties: serde_json::Value) -> Message {
        let serde_json::Value::Object(properties) = properties else {
            panic!("properties must be an object");
        };
        Message {
            event: "app.create".to_owned(),
            anonymous_id: "3f1c5b8e-0000-4000-8000-000000000000".to_owned(),
            properties,
        }
    }

    const ACCEPTED: &str = r#"{"data":{"telemetry":true}}"#;

    #[tokio::test]
    async fn sends_the_mutation_the_platform_expects() {
        let (client, fake) = client(vec![(200, ACCEPTED)]).await;

        let msg = message(serde_json::json!({"lang": "go", "error": false}));
        assert!(send(&client, &msg, None).await.unwrap());

        let seen = &fake.requests()[0];
        assert_eq!(
            (seen.method.as_str(), seen.path.as_str()),
            ("POST", "/graphql")
        );
        let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
        assert_eq!(body["query"], MUTATION);
        assert_eq!(body["operationName"], "Telemetry");
        assert_eq!(
            body["variables"],
            serde_json::json!({"msg": {
                "event": "app.create",
                "anonymousId": "3f1c5b8e-0000-4000-8000-000000000000",
                "properties": {"lang": "go", "error": false},
            }})
        );
    }

    #[tokio::test]
    async fn an_anonymous_report_carries_no_credentials() {
        // Telemetry is reported whether or not anyone is logged in; a logged-out
        // user must not be refused for it, nor sent a stale header.
        let (client, fake) = client(vec![(200, ACCEPTED)]).await;

        send(&client, &message(serde_json::json!({})), None)
            .await
            .unwrap();

        assert!(fake.requests()[0].headers.get("authorization").is_none());
    }

    #[tokio::test]
    async fn a_logged_in_report_presents_the_token() {
        // How the platform links the anonymous id to the account.
        let (client, fake) = client(vec![(200, ACCEPTED)]).await;
        let token = Secret::new("tok".to_owned());

        send(&client, &message(serde_json::json!({})), Some(&token))
            .await
            .unwrap();

        assert_eq!(
            fake.requests()[0].headers.get("authorization").unwrap(),
            "Bearer tok"
        );
    }

    #[tokio::test]
    async fn empty_properties_are_left_off_the_wire() {
        let (client, fake) = client(vec![(200, ACCEPTED)]).await;

        send(&client, &message(serde_json::json!({})), None)
            .await
            .unwrap();

        let body: serde_json::Value = serde_json::from_str(&fake.requests()[0].body).unwrap();
        assert!(
            body["variables"]["msg"].get("properties").is_none(),
            "{body}"
        );
    }

    #[tokio::test]
    async fn a_refused_event_reads_as_not_accepted() {
        let (client, _) = client(vec![(200, r#"{"data":{"telemetry":false}}"#)]).await;

        let accepted = send(&client, &message(serde_json::json!({})), None)
            .await
            .unwrap();

        assert!(!accepted);
    }

    #[tokio::test]
    async fn a_graphql_error_is_an_error() {
        let (client, _) = client(vec![(200, r#"{"errors":[{"message":"nope"}]}"#)]).await;

        let result = send(&client, &message(serde_json::json!({})), None).await;

        assert!(
            matches!(result, Err(PlatformError::GraphQl { .. })),
            "{result:?}"
        );
    }
}
