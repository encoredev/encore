//! Apps on the platform: creating one, finding one, and how it deploys.
//!
//! All four calls use the REST API rather than GraphQL. The GraphQL `createApp`
//! exists and is what the dashboard uses, but it is only *needed* for the GitHub
//! variants, which carry an account-link and installation model of their own.
//! Provisioning a plain app is `POST /apps`, which is live and is what the Go
//! CLI has always used.

use serde::{Deserialize, Serialize};

use crate::client::PlatformClient;
use crate::error::PlatformError;
use crate::secret::Secret;

/// An app as the platform describes it.
///
/// `Default` so a test can build one by naming only the fields it cares about.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct App {
    /// The slug: `<app name>-<four characters>`, is the id to record in
    /// `encore.app.json`.
    pub slug: String,

    /// The platform's canonical id, `app_<xid>`.
    #[serde(default)]
    pub eid: String,

    /// The pre-EID id: 32 hexadecimal characters.
    #[serde(rename = "id", default)]
    pub legacy_id: String,

    /// The name given at creation.
    #[serde(default)]
    pub name: String,

    /// The branch whose pushes deploy. `None` when the platform has not settled
    /// on one, which is the state of a new app until its first push.
    #[serde(default)]
    pub main_branch: Option<String>,

    /// Where `encore.app.json` sits relative to the repository root: `.` for the
    /// ordinary case, a subdirectory for one app among several in a monorepo.
    #[serde(default)]
    pub app_root_relpath: String,
}

/// What to provision.
///
/// The field names are capitalized on the wire, as expected from the platform
/// backend.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct NewApp<'a> {
    /// The app's name, which the platform turns into `<name>-<four characters>`.
    /// Check it with [`check_app_name`] first — the slug is permanent.
    #[serde(rename = "Name")]
    pub name: &'a str,

    /// Where `encore.app.json` sits relative to the repository root. Empty means the
    /// root itself, which the platform stores as `.`.
    ///
    /// This is what makes several apps in one repository work, so it is worth
    /// sending even for the ordinary single-app case.
    #[serde(rename = "AppRootDir")]
    pub app_root_dir: &'a str,

    /// The id of the organization to create the app in, from
    /// [`crate::org::list`]. `None` leaves it out, and the platform creates
    /// the app in the account's personal organization.
    #[serde(rename = "OrgID", skip_serializing_if = "Option::is_none")]
    pub org: Option<&'a str>,
}

/// One app setting, sent on its own.
///
/// A `PATCH` body: every field is optional, and an absent one leaves the
/// platform's value alone. Only the app root is here because it is the only
/// setting this CLI has cause to change.
#[derive(Debug, Serialize)]
struct Settings<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    app_root_relpath: Option<&'a str>,
}

/// Records where `encore.app.json` sits relative to the repository root.
///
/// `relpath` must be a relative path inside the repository; the platform cleans
/// it and refuses anything that escapes.
pub async fn set_app_root(
    client: &PlatformClient,
    token: &Secret,
    id: &str,
    relpath: &str,
) -> Result<(), PlatformError> {
    let path = format!("/apps/{}/settings", check_app_id(id)?);
    client
        .patch(
            &path,
            &Settings {
                app_root_relpath: Some(relpath),
            },
            Some(token),
        )
        .await
}

/// Whether an app deploys through the GitHub integration, and from where.
///
/// The question the `encore` git remote depends on: the remote exists to push
/// to, so an app that deploys from GitHub should not have one. This is the same
/// call the dashboard makes to decide where an app's code lives.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct GitHubLink {
    /// Whether a repository is connected at all. Everything below is set only
    /// when this is true.
    pub linked: bool,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub installation_id: i64,
    #[serde(default)]
    pub repository_id: i64,
    /// Set when the link goes through a GitHub Enterprise app rather than
    /// github.com.
    #[serde(default)]
    pub github_host: String,
}

impl GitHubLink {
    /// `owner/name`, when there is a repository to name.
    ///
    /// `None` rather than an empty string for an unlinked app, so a caller
    /// cannot print `/` and call it a repository.
    pub fn repo(&self) -> Option<String> {
        let named = self.linked && !self.owner.is_empty() && !self.name.is_empty();
        named.then(|| format!("{}/{}", self.owner, self.name))
    }
}

/// Provisions an app, returning it as the platform recorded it.
///
/// Every new app is created with a staging environment bound to its main
/// branch, so what comes back is already deployable — it just has nothing to
/// deploy yet.
pub async fn create(
    client: &PlatformClient,
    token: &Secret,
    app: &NewApp<'_>,
) -> Result<App, PlatformError> {
    client.post("/apps", app, Some(token)).await
}

/// Looks an app up by slug, EID or legacy id.
///
/// `Ok(None)` covers both "no such app" and "not yours": the platform answers
/// 404 to each, and the difference is not one it would be willing to tell us —
/// confirming which ids exist is exactly what it declines to do. That single
/// answer is what `encore platform link <app-id>` needs anyway, since "you cannot
/// use this id" is the whole of what the user can act on.
pub async fn get(
    client: &PlatformClient,
    token: &Secret,
    id: &str,
) -> Result<Option<App>, PlatformError> {
    let path = format!("/apps/{}", check_app_id(id)?);
    match client.get::<App>(&path, Some(token)).await {
        Ok(app) => Ok(Some(app)),
        Err(err) if err.http_status() == Some(404) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Every app this account can reach.
///
/// What a picker offers, and what makes it possible to notice that provisioning
/// would create a second app with a name the account already uses.
pub async fn list(client: &PlatformClient, token: &Secret) -> Result<Vec<App>, PlatformError> {
    client.get("/user/apps", Some(token)).await
}

/// Whether `id` deploys through GitHub.
pub async fn github_link(
    client: &PlatformClient,
    token: &Secret,
    id: &str,
) -> Result<GitHubLink, PlatformError> {
    let path = format!("/apps/{}/github/link", check_app_id(id)?);
    client.get(&path, Some(token)).await
}

/// The longest name the platform accepts, from its own `validation.Slug` call.
pub const MAX_APP_NAME: usize = 50;

/// The longest id worth putting in a path, comfortably above every real one:
/// a slug is a name plus five characters, an EID is twenty-four, the legacy id
/// thirty-two.
const MAX_APP_ID: usize = 128;

/// Why a name cannot be used for a new app.
///
/// Split finer than the platform's single `Format` verdict, because "you used a
/// capital letter" and "you ended it with a dash" want different fixes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidAppName {
    #[error("cannot be empty")]
    Empty,
    #[error("must be at most {MAX_APP_NAME} characters")]
    TooLong,
    #[error("must contain only lowercase letters, digits, and dashes")]
    Charset,
    #[error("cannot start or end with a dash or contain consecutive dashes")]
    Dashes,
}

/// Checks a name against the rules the platform holds it to.
///
/// Checked here rather than left to the server for one reason: the slug is
/// `<name>-<four characters>` and **apps cannot be renamed**, so a name is a
/// one-time choice. Failing before the request is what lets the CLI say which
/// rule was broken while the name is still changeable.
///
/// Ported from the platform's `validation.Slug("Name", name, 1, 50)`, which is
/// the authority — not from the Go CLI's copy of the same rules, though the two
/// agree today. Length is counted in bytes, as it is there; since the charset is
/// ASCII, anything multi-byte fails on the charset rule first regardless.
pub fn check_app_name(name: &str) -> Result<(), InvalidAppName> {
    if name.is_empty() {
        return Err(InvalidAppName::Empty);
    }
    if name.len() > MAX_APP_NAME {
        return Err(InvalidAppName::TooLong);
    }

    let bytes = name.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        let allowed = b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
        if !allowed {
            return Err(InvalidAppName::Charset);
        }
        if b == b'-' && (i == 0 || i + 1 == bytes.len() || bytes[i - 1] == b'-') {
            return Err(InvalidAppName::Dashes);
        }
    }
    Ok(())
}

/// Derives a name the platform will accept from a directory name.
///
/// So that no local directory name can be one the cloud refuses: holding
/// `encore app new` to the platform's rule instead would refuse `my_app`, a
/// cost paid by everyone who never links.
///
/// One rule, so the result is predictable: lowercase the ASCII letters and
/// digits, turn everything else into a separator, then collapse and trim the
/// separators and cut the result to length.
///
/// ```text
/// MyApp      -> myapp
/// my_app     -> my-app
/// My App v2  -> my-app-v2
/// ```
///
/// `None` when nothing survives — a directory called `___`, or one with no
/// ASCII in it at all — which is the one case a caller still has to ask for a
/// name. The output always satisfies [`check_app_name`]; callers should still
/// report it, since the slug built from it is permanent.
pub fn app_name_from(dir_name: &str) -> Option<String> {
    let mut out = String::with_capacity(dir_name.len());
    for c in dir_name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            // One separator per run, so `my   app` and `my_app` agree.
            out.push('-');
        }
    }

    // Safe as a byte truncation: everything pushed above is ASCII. Trimming
    // comes after, so a cut that lands mid-word does not leave a dangling dash.
    out.truncate(MAX_APP_NAME);
    let trimmed = out.trim_matches('-');
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Checks that `id` is safe to interpolate into a URL path, returning it as is.
///
/// Every id the platform issues lives in this set: a slug is `[a-z0-9-]`, an
/// EID is `app_` followed by an xid so `[a-z0-9_]`, and the legacy id is
/// hexadecimal. Refusing anything else rather than percent-encoding it is the
/// point — an "id" holding a slash or a `..` is not an id, and quietly turning
/// one into a request against a *different* endpoint is worse than declining to
/// send it. Uppercase is allowed because no id uses it and rejecting it would
/// only turn a lookup that answers "no such app" into a parse error.
pub fn check_app_id(id: &str) -> Result<&str, PlatformError> {
    let shaped = !id.is_empty()
        && id.len() <= MAX_APP_ID
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');

    if shaped {
        Ok(id)
    } else {
        Err(PlatformError::InvalidAppId { id: id.to_owned() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PlatformConfig;
    use crate::test_server::{Fake, serve};

    const APP: &str = r#"{"ok":true,"data":{
        "slug":"shop-a4b2","eid":"app_00tt2knrirfk1b3j4i5g",
        "id":"0123456789abcdef0123456789abcdef","name":"shop",
        "main_branch":"main","app_root_relpath":"."
    }}"#;

    async fn client(replies: Vec<(u16, &str)>) -> (PlatformClient, Fake) {
        let (base, fake) = serve(replies).await;
        let client = PlatformClient::new(PlatformConfig::new(&base, "9.9.9").unwrap()).unwrap();
        (client, fake)
    }

    fn token() -> Secret {
        Secret::new("tok".to_string())
    }

    #[tokio::test]
    async fn creating_an_app_sends_the_payload_the_platform_expects() {
        let (client, fake) = client(vec![(200, APP)]).await;

        let app = create(
            &client,
            &token(),
            &NewApp {
                name: "shop",
                app_root_dir: "services/api",
                org: None,
            },
        )
        .await
        .unwrap();

        assert_eq!(app.slug, "shop-a4b2");
        assert_eq!(app.name, "shop");
        assert_eq!(app.main_branch.as_deref(), Some("main"));

        let seen = &fake.requests()[0];
        assert_eq!(
            (seen.method.as_str(), seen.path.as_str()),
            ("POST", "/apps")
        );
        // Capitalized, matching what the Go CLI has always sent.
        let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
        assert_eq!(body["Name"], "shop");
        assert_eq!(body["AppRootDir"], "services/api");
        // Left out, not null: the platform then picks the personal organization.
        assert!(body.get("OrgID").is_none());
        assert_eq!(
            seen.headers.get("authorization").unwrap(),
            "Bearer tok",
            "the request must be authenticated"
        );
    }

    #[tokio::test]
    async fn creating_an_app_in_an_organization_names_it() {
        let (client, fake) = client(vec![(200, APP)]).await;

        create(
            &client,
            &token(),
            &NewApp {
                name: "shop",
                app_root_dir: "",
                org: Some("org_acme"),
            },
        )
        .await
        .unwrap();

        let body: serde_json::Value = serde_json::from_str(&fake.requests()[0].body).unwrap();
        assert_eq!(body["OrgID"], "org_acme");
    }

    #[tokio::test]
    async fn an_app_is_identified_by_its_slug_not_its_eid() {
        // The guard on the one field that ends up in `encore.app.json` and in the git
        // remote URL. Both other ids are parsed, and neither is `slug`.
        let (client, _) = client(vec![(200, APP)]).await;
        let app = get(&client, &token(), "shop-a4b2").await.unwrap().unwrap();

        assert_eq!(app.slug, "shop-a4b2");
        assert_eq!(app.eid, "app_00tt2knrirfk1b3j4i5g");
        assert_eq!(app.legacy_id, "0123456789abcdef0123456789abcdef");
        assert_ne!(app.slug, app.eid);
    }

    #[tokio::test]
    async fn a_missing_or_invisible_app_is_not_an_error() {
        // 404 covers both, and `platform link <id>` needs the same answer for each.
        let (client, _) = client(vec![(404, r#"{"ok":false,"error":{"code":"not_found"}}"#)]).await;
        assert!(get(&client, &token(), "nope-0000").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_real_failure_is_still_an_error() {
        // Only 404 is folded into `None`; anything else must not read as "no
        // such app", or a broken platform would look like a bad id.
        let (client, _) = client(vec![(500, r#"{"ok":false,"error":{"code":"internal"}}"#)]).await;
        let err = get(&client, &token(), "shop-a4b2").await.unwrap_err();
        assert_eq!(err.http_status(), Some(500), "{err}");
    }

    #[tokio::test]
    async fn an_unshaped_id_never_reaches_the_network() {
        // A traversing id would otherwise build a request against a different
        // endpoint entirely — `/apps/../user/apps` is not a lookup.
        for id in [
            "../user/apps",
            "shop/../other",
            "shop a4b2",
            "shop%2f",
            "",
            "shop?x=1",
            "shop#f",
        ] {
            let (client, fake) = client(vec![(200, APP)]).await;

            let err = get(&client, &token(), id).await.unwrap_err();
            assert!(
                matches!(err, PlatformError::InvalidAppId { .. }),
                "{id:?} gave {err:?}"
            );
            assert_eq!(fake.count(), 0, "{id:?} was sent anyway");
        }
    }

    #[tokio::test]
    async fn every_shape_of_real_id_is_accepted() {
        for id in [
            "shop-a4b2",
            "app_00tt2knrirfk1b3j4i5g",
            "0123456789abcdef0123456789abcdef",
        ] {
            let (client, fake) = client(vec![(200, APP)]).await;
            get(&client, &token(), id).await.unwrap();
            assert_eq!(fake.requests()[0].path, format!("/apps/{id}"));
        }
    }

    #[tokio::test]
    async fn listing_apps_reads_an_array() {
        let body = r#"{"ok":true,"data":[
            {"slug":"a-0001","name":"a"},
            {"slug":"b-0002","name":"b","main_branch":null}
        ]}"#;
        let (client, fake) = client(vec![(200, body)]).await;

        let apps = list(&client, &token()).await.unwrap();

        let slugs: Vec<&str> = apps.iter().map(|a| a.slug.as_str()).collect();
        assert_eq!(slugs, ["a-0001", "b-0002"]);
        // An app with no main branch yet, and no optional fields at all, still
        // parses — a brand new app is exactly that.
        assert_eq!(apps[1].main_branch, None);
        assert_eq!(apps[1].eid, "");
        assert_eq!(fake.requests()[0].path, "/user/apps");
    }

    #[tokio::test]
    async fn a_long_app_list_survives_being_compressed() {
        // The platform gzips any reply over 10KB and does *not* consult
        // `Accept-Encoding` first — it sets `Content-Encoding: gzip` and writes
        // compressed bytes regardless. So a client that cannot decompress does
        // not lose an optimisation, it fails to read the response at all, with
        // gzip's leading bytes reported as invalid JSON.
        //
        // `/user/apps` is where this bites: enough apps on an account and the
        // listing crosses the threshold, which is why the picker was the first
        // thing to break against the real platform.
        let many: Vec<serde_json::Value> = (0..200)
            .map(|n| {
                serde_json::json!({
                    "slug": format!("app-{n:04}"),
                    "eid": format!("app_00tt2knrirfk1b3j4i{n:03}"),
                    "name": format!("application-number-{n}"),
                    "main_branch": "main",
                    "app_root_relpath": "."
                })
            })
            .collect();
        let body = serde_json::json!({"ok": true, "data": many}).to_string();
        let (client, fake) = client(vec![(200, &body)]).await;
        let apps = list(&client, &token()).await.unwrap();

        assert_eq!(apps.len(), 200);
        assert_eq!(apps[0].slug, "app-0000");
        assert_eq!(apps[199].slug, "app-0199");
        // The reply really was compressed, or this test proves nothing.
        assert_eq!(fake.count(), 1);
    }

    #[tokio::test]
    async fn an_empty_account_lists_nothing_rather_than_failing() {
        let (client, _) = client(vec![(200, r#"{"ok":true,"data":[]}"#)]).await;
        assert!(list(&client, &token()).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_app_root_is_patched_on_its_own() {
        let (base, fake) = serve(vec![(200, r#"{"ok":true}"#)]).await;
        let client = PlatformClient::new(PlatformConfig::new(&base, "9.9.9").unwrap()).unwrap();

        set_app_root(
            &client,
            &Secret::new("tok".to_owned()),
            "shop-a4b2",
            "apps/shop",
        )
        .await
        .unwrap();

        let seen = &fake.requests()[0];
        assert_eq!(
            (seen.method.as_str(), seen.path.as_str()),
            ("PATCH", "/apps/shop-a4b2/settings")
        );
        // One field, so nothing else about the app is touched by sending it.
        let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
        assert_eq!(body, serde_json::json!({"app_root_relpath": "apps/shop"}));
    }

    #[tokio::test]
    async fn an_app_root_for_something_that_is_not_an_id_is_refused_before_the_request() {
        let (base, fake) = serve(vec![]).await;
        let client = PlatformClient::new(PlatformConfig::new(&base, "9.9.9").unwrap()).unwrap();

        let err = set_app_root(
            &client,
            &Secret::new("tok".to_owned()),
            "../settings",
            "apps/shop",
        )
        .await
        .unwrap_err();

        assert!(matches!(err, PlatformError::InvalidAppId { .. }), "{err:?}");
        assert!(fake.requests().is_empty(), "a request was built anyway");
    }

    #[tokio::test]
    async fn a_github_linked_app_names_its_repository() {
        let body = r#"{"ok":true,"data":{"linked":true,"owner":"fredr","name":"shop",
            "installation_id":42,"repository_id":7}}"#;
        let (client, fake) = client(vec![(200, body)]).await;

        let link = github_link(&client, &token(), "shop-a4b2").await.unwrap();

        assert!(link.linked);
        assert_eq!(link.repo().as_deref(), Some("fredr/shop"));
        assert_eq!(link.installation_id, 42);
        assert_eq!(fake.requests()[0].path, "/apps/shop-a4b2/github/link");
    }

    #[tokio::test]
    async fn an_unlinked_app_names_no_repository() {
        // The platform sends `{"linked":false}` and nothing else, so every other
        // field has to be optional.
        let (client, _) = client(vec![(200, r#"{"ok":true,"data":{"linked":false}}"#)]).await;

        let link = github_link(&client, &token(), "shop-a4b2").await.unwrap();

        assert!(!link.linked);
        assert_eq!(link.repo(), None);
    }

    #[test]
    fn a_half_named_repository_is_not_a_repository() {
        // Guards against printing `fredr/` or `/shop` as if it were one.
        let half = GitHubLink {
            linked: true,
            owner: "fredr".into(),
            ..Default::default()
        };
        assert_eq!(half.repo(), None);
    }

    #[test]
    fn a_usable_app_name_is_accepted() {
        for name in [
            "shop",
            "s",
            "my-shop",
            "a1",
            "shop-2",
            "a-b-c",
            &"x".repeat(50),
        ] {
            assert_eq!(check_app_name(name), Ok(()), "{name:?}");
        }
    }

    #[test]
    fn each_way_a_name_can_be_wrong_says_which() {
        use InvalidAppName::*;
        for (name, want) in [
            ("", Empty),
            ("x".repeat(51).as_str(), TooLong),
            ("MyShop", Charset),
            ("my_shop", Charset),
            ("my shop", Charset),
            ("my.shop", Charset),
            ("shöp", Charset),
            ("-shop", Dashes),
            ("shop-", Dashes),
            ("my--shop", Dashes),
            ("-", Dashes),
        ] {
            assert_eq!(check_app_name(name), Err(want), "{name:?}");
        }
    }

    #[test]
    fn a_directory_name_becomes_an_app_name() {
        for (dir, want) in [
            // Already valid, so untouched.
            ("shop", "shop"),
            ("my-shop", "my-shop"),
            ("shop2", "shop2"),
            // The two cases that made deriving worth doing.
            ("MyApp", "myapp"),
            ("my_app", "my-app"),
            // Separators of every kind, collapsed to one each.
            ("My App v2", "my-app-v2"),
            ("shop.v2", "shop-v2"),
            ("my___app", "my-app"),
            ("my - app", "my-app"),
            ("--shop--", "shop"),
            // A leading digit is fine for an app name, unlike an identifier, so
            // nothing is prefixed to it.
            ("2fast", "2fast"),
        ] {
            assert_eq!(app_name_from(dir).as_deref(), Some(want), "{dir:?}");
        }
    }

    #[test]
    fn a_name_with_nothing_usable_in_it_has_to_be_asked_for() {
        // The one case deriving cannot rescue. Inventing a name would be worse
        // than asking, because the slug built from it is permanent.
        for dir in ["", "___", "---", "   ", "日本語", "!!!"] {
            assert_eq!(app_name_from(dir), None, "{dir:?}");
        }
    }

    #[test]
    fn a_long_directory_name_is_cut_without_leaving_a_dangling_dash() {
        let long = app_name_from(&"x".repeat(60)).unwrap();
        assert_eq!(long.len(), MAX_APP_NAME);

        // A cut that lands exactly on a separator must not leave it behind, or
        // the result would break the trailing-dash rule.
        let awkward = format!("{}_tail", "x".repeat(MAX_APP_NAME - 1));
        let cut = app_name_from(&awkward).unwrap();
        assert_eq!(cut, "x".repeat(MAX_APP_NAME - 1), "{cut:?}");
    }

    #[test]
    fn anything_derived_is_a_name_the_platform_accepts() {
        // The invariant the whole function exists for: whatever a directory is
        // called, what comes out either links or is `None`.
        for dir in [
            "shop",
            "MyApp",
            "my_app",
            "My App",
            "  spaced  ",
            "-leading",
            "trailing-",
            "double--dash",
            "shöp",
            "emoji-🎉-app",
            "UPPER_CASE_NAME",
            "a.b.c.d",
            "/etc/passwd",
            "..",
            &"long-".repeat(30),
            &"x".repeat(200),
        ] {
            if let Some(name) = app_name_from(dir) {
                assert_eq!(check_app_name(&name), Ok(()), "{dir:?} -> {name:?}");
            }
        }
    }

    #[test]
    fn a_name_given_explicitly_is_held_to_the_rule_rather_than_derived() {
        // The division of labour: `app_name_from` is for a directory name, which
        // nobody chose with the platform in mind, and normalizes it. An explicit
        // `--name` is a choice, so it is checked and refused instead — silently
        // changing what someone typed would be the worse failure, given the slug
        // built from it can never be changed.
        assert!(check_app_name("MyApp").is_err());
        assert!(check_app_name("my.app").is_err());
        assert_eq!(check_app_name("my-app"), Ok(()));
        assert_eq!(app_name_from("MyApp").as_deref(), Some("myapp"));
    }
}
