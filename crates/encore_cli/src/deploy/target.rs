//! Which app, and which of its deploys, a command is about.

use std::path::Path;

use encore_platform::rollout::{Query, Rollout, StateFilter};

use super::DeployError;
use super::follow::Cloud;
use crate::located::Located;

/// The app: `--app`, or the one this directory is a checkout of.
pub(crate) fn app_of(cwd: &Path, given: Option<&str>) -> Result<String, DeployError> {
    if let Some(app) = given {
        return Ok(app.to_owned());
    }
    Located::find::<DeployError>(cwd)?
        .app_id
        .ok_or(DeployError::NotLinked)
}

/// A deploy as given on the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Named {
    /// The app, when the deploy was given as a dashboard URL.
    pub app: Option<String>,
    pub id: String,
}

/// Reads a deploy id — `roll_00tt…` or `00tt…` — or the dashboard URL of one,
/// in any of the forms the dashboard serves:
///
/// * `https://app.encore.dev/<app>/envs/<env>/deploys/<id>`, the deploy's
///   page, as `git push encore` prints it;
/// * `https://app.encore.dev/<app>/deploys/<id>`, which finds the env;
/// * `https://app.encore.dev/<app>/deploys/<env>/<id>`, the form it used to
///   have, which redirects.
pub(crate) fn parse(given: &str) -> Result<Named, DeployError> {
    let unusable = || DeployError::UnusableDeploy {
        given: given.to_owned(),
    };
    let given = given.trim();
    let is_id = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };

    let Some((_, rest)) = given.split_once("://") else {
        return if is_id(given) {
            Ok(Named {
                app: None,
                id: given.to_owned(),
            })
        } else {
            Err(unusable())
        };
    };
    let path = rest.split(['?', '#']).next().unwrap_or_default();
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    // [host, app, …]; whatever comes after the id is the page's, not the
    // deploy's.
    let (app, id) = match segments.as_slice() {
        [_, app, "envs", _, "deploys", id, ..] => (app, id),
        [_, app, "deploys", id] => (app, id),
        [_, app, "deploys", _, id, ..] => (app, id),
        _ => return Err(unusable()),
    };
    if !is_id(app) || !is_id(id) {
        return Err(unusable());
    }
    Ok(Named {
        app: Some((*app).to_owned()),
        id: (*id).to_owned(),
    })
}

/// The app and the deploy named, if one was.
pub(crate) fn resolve(
    cwd: &Path,
    app: Option<&str>,
    deploy: Option<&str>,
) -> Result<(String, Option<String>), DeployError> {
    let named = deploy.map(parse).transpose()?;
    let from_url = named.as_ref().and_then(|named| named.app.clone());
    let app = match (app, from_url) {
        (Some(app), Some(url)) if app != url => {
            return Err(DeployError::AppMismatch {
                url,
                app: app.to_owned(),
            });
        }
        (_, Some(url)) => url,
        (app, None) => app_of(cwd, app)?,
    };
    Ok((app, named.map(|named| named.id)))
}

/// The newest of the app's deploys, of `env` if given, and in `state` if
/// given. `None` when there is none.
pub(crate) fn newest(
    cloud: &dyn Cloud,
    app: &str,
    env: Option<&str>,
    state: Option<StateFilter>,
) -> Result<Option<Rollout>, DeployError> {
    let page = cloud.list(
        app,
        &Query {
            env,
            state,
            limit: 1,
            page: 1,
        },
    )?;
    let Some(listed) = page.rollouts.into_iter().next() else {
        return Ok(None);
    };
    // The listing's stages are a summary; the detail is what is followed.
    cloud.rollout(app, &listed.id).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(app: Option<&str>, id: &str) -> Named {
        Named {
            app: app.map(str::to_owned),
            id: id.to_owned(),
        }
    }

    #[test]
    fn reads_an_id_with_or_without_its_prefix() {
        assert_eq!(parse("roll_00tt2k").unwrap(), named(None, "roll_00tt2k"));
        assert_eq!(parse("00tt2k").unwrap(), named(None, "00tt2k"));
    }

    #[test]
    fn reads_a_dashboard_url() {
        for url in [
            // As `git push encore` prints it.
            "https://app.encore.dev/shop-a4b2/envs/staging/deploys/00tt2k",
            "https://app.encore.dev/shop-a4b2/envs/staging/deploys/00tt2k/",
            // An env may be called anything, even `deploys`.
            "https://app.encore.dev/shop-a4b2/envs/deploys/deploys/00tt2k",
            "https://app.encore.dev/shop-a4b2/deploys/00tt2k",
            "https://app.encore.dev/shop-a4b2/deploys/staging/00tt2k",
            // Whatever comes after the id is the page's, not the deploy's.
            "https://app.encore.dev/shop-a4b2/envs/staging/deploys/00tt2k/logs?x=1#top",
            "https://app.encore.dev/shop-a4b2/deploys/pr%2012/00tt2k/logs?x=1#top",
            "https://app.encore.dev/shop-a4b2/deploys/00tt2k?x=1",
        ] {
            assert_eq!(
                parse(url).unwrap(),
                named(Some("shop-a4b2"), "00tt2k"),
                "{url}"
            );
        }
    }

    #[test]
    fn refuses_what_is_neither() {
        for given in [
            "",
            "roll 1",
            "../roll_1",
            "https://app.encore.dev/shop-a4b2",
            "https://app.encore.dev/shop-a4b2/deploys",
            "https://app.encore.dev/deploys/staging/00tt",
            "https://app.encore.dev/shop-a4b2/envs/staging",
            "https://app.encore.dev/shop-a4b2/envs/staging/deploys",
            "https://app.encore.dev/shop-a4b2/envs/staging/traces/00tt",
            "https://app.encore.dev/shop-a4b2/builds/00tt",
        ] {
            assert!(
                matches!(parse(given), Err(DeployError::UnusableDeploy { .. })),
                "{given:?}"
            );
        }
    }

    #[test]
    fn a_url_names_the_app_unless_app_disagrees() {
        let url = "https://app.encore.dev/shop-a4b2/deploys/staging/00tt";
        let cwd = Path::new("/nonexistent");
        assert_eq!(
            resolve(cwd, None, Some(url)).unwrap(),
            ("shop-a4b2".to_owned(), Some("00tt".to_owned()))
        );
        assert_eq!(
            resolve(cwd, Some("shop-a4b2"), Some(url)).unwrap().0,
            "shop-a4b2"
        );
        assert!(matches!(
            resolve(cwd, Some("other"), Some(url)),
            Err(DeployError::AppMismatch { .. })
        ));
        assert_eq!(
            resolve(cwd, Some("shop-a4b2"), Some("00tt")).unwrap(),
            ("shop-a4b2".to_owned(), Some("00tt".to_owned()))
        );
    }
}
