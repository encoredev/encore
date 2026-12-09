//! The organizations an account is in: where a new app can be created.
//!
//! Every account has an organization of its own, its personal one, and an app
//! created without naming an organization goes there. The others are the ones
//! the account was invited to, and only some of those let it create apps.

use serde::Deserialize;

use crate::client::PlatformClient;
use crate::error::PlatformError;
use crate::secret::Secret;

/// An organization, as far as creating an app in it goes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Org {
    /// The id the platform takes: `org_<xid>`.
    pub id: String,
    pub name: String,
    /// What the dashboard's URLs call it. Not every organization has one.
    pub slug: Option<String>,
    /// Whether this is the account's own organization.
    pub personal: bool,
    /// Whether the account may create apps in it.
    pub can_create_app: bool,
}

impl Org {
    /// Whether `key` names this organization: its id, or its slug.
    pub fn is(&self, key: &str) -> bool {
        self.id == key || self.slug.as_deref() == Some(key)
    }
}

/// The scope that lets an account create apps in an organization.
const CREATE_APP: &str = "ORGS_CREATE_APP";

/// `me` beside the organizations, because an organization only says whose
/// personal one it is, not whether that is the account asking.
const LIST_ORGS: &str = r#"
query ListOrgs {
  me {
    id
  }
  organizations {
    id
    name
    slug
    personalUser {
      id
    }
    userScopes {
      name
    }
  }
}
"#;

#[derive(Debug, Deserialize)]
struct ListOrgs {
    me: Id,
    organizations: Vec<Listed>,
}

#[derive(Debug, Deserialize)]
struct Id {
    id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Listed {
    id: String,
    name: String,
    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    personal_user: Option<Id>,
    #[serde(default)]
    user_scopes: Vec<Scope>,
}

#[derive(Debug, Deserialize)]
struct Scope {
    name: String,
}

/// The organizations the account is in, in the platform's order.
pub async fn list(client: &PlatformClient, token: &Secret) -> Result<Vec<Org>, PlatformError> {
    let reply: ListOrgs = client
        .graphql("ListOrgs", LIST_ORGS, serde_json::json!({}), token)
        .await?;
    let me = reply.me.id;
    Ok(reply
        .organizations
        .into_iter()
        .map(|org| Org {
            personal: org.personal_user.is_some_and(|user| user.id == me),
            can_create_app: org.user_scopes.iter().any(|scope| scope.name == CREATE_APP),
            id: org.id,
            name: org.name,
            // An empty slug is no slug: it must not match an empty `--org`.
            slug: org.slug.filter(|slug| !slug.is_empty()),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PlatformConfig;
    use crate::test_server::{Fake, serve};

    async fn client(replies: Vec<(u16, &str)>) -> (PlatformClient, Fake) {
        let (base, fake) = serve(replies).await;
        let client = PlatformClient::new(PlatformConfig::new(&base, "9.9.9").unwrap()).unwrap();
        (client, fake)
    }

    fn token() -> Secret {
        Secret::new("tok".to_owned())
    }

    const ORGS: &str = r#"{"data":{
        "me":{"id":"usr_me"},
        "organizations":[
            {"id":"org_own","name":"Ada","slug":null,
             "personalUser":{"id":"usr_me"},
             "userScopes":[{"name":"ORGS_CREATE_APP"},{"name":"ORGS_READ"}]},
            {"id":"org_acme","name":"Acme","slug":"acme",
             "personalUser":null,
             "userScopes":[{"name":"ORGS_CREATE_APP"}]},
            {"id":"org_guest","name":"Guest","slug":"",
             "personalUser":null,
             "userScopes":[{"name":"ORGS_READ"}]},
            {"id":"org_theirs","name":"Grace","slug":"grace",
             "personalUser":{"id":"usr_other"},
             "userScopes":[]}
        ]}}"#;

    #[tokio::test]
    async fn listing_says_which_is_personal_and_which_take_apps() {
        let (client, fake) = client(vec![(200, ORGS)]).await;

        let orgs = list(&client, &token()).await.unwrap();

        assert_eq!(
            orgs,
            vec![
                Org {
                    id: "org_own".to_owned(),
                    name: "Ada".to_owned(),
                    slug: None,
                    personal: true,
                    can_create_app: true,
                },
                Org {
                    id: "org_acme".to_owned(),
                    name: "Acme".to_owned(),
                    slug: Some("acme".to_owned()),
                    personal: false,
                    can_create_app: true,
                },
                Org {
                    id: "org_guest".to_owned(),
                    name: "Guest".to_owned(),
                    slug: None,
                    personal: false,
                    can_create_app: false,
                },
                // Somebody else's personal organization is not this account's.
                Org {
                    id: "org_theirs".to_owned(),
                    name: "Grace".to_owned(),
                    slug: Some("grace".to_owned()),
                    personal: false,
                    can_create_app: false,
                },
            ]
        );

        let body: serde_json::Value = serde_json::from_str(&fake.requests()[0].body).unwrap();
        assert_eq!(body["operationName"], "ListOrgs");
    }

    #[test]
    fn an_organization_is_named_by_its_id_or_its_slug() {
        let org = Org {
            id: "org_acme".to_owned(),
            slug: Some("acme".to_owned()),
            ..Default::default()
        };
        assert!(org.is("org_acme"));
        assert!(org.is("acme"));
        assert!(!org.is("Acme"));
        // One without a slug is not named by nothing.
        assert!(!Org::default().is("x"));
        let unslugged = Org {
            id: "org_own".to_owned(),
            ..Default::default()
        };
        assert!(!unslugged.is(""));
    }
}
