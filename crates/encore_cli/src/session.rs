//! A connection to Encore Cloud, shared by every command that needs an account.

use encore_platform::{
    AuthError, CredentialStore, PlatformClient, PlatformConfig, PlatformError, Secret, TokenSource,
    login::auth_key_from_env, token::TokenSourceOptions,
};

/// A client for the platform this CLI is pointed at.
pub(crate) fn client<E>() -> Result<PlatformClient, E>
where
    E: From<PlatformError>,
{
    // The CLI's own version, not this crate's: the platform records it for
    // diagnostics, and the useful number is the one a user would report.
    Ok(PlatformClient::new(PlatformConfig::from_env(
        crate::version::VERSION.as_str(),
    )?)?)
}

/// Credentials for a command that requires authentication, refreshed through its own client.
///
/// For the commands that want a token and nothing else; the rest want a whole
/// [`Session`].
pub(crate) fn authenticated_tokens<E>() -> Result<TokenSource, E>
where
    E: From<AuthError> + From<PlatformError>,
{
    Ok(tokens(&client::<E>()?, auth_key_from_env())?)
}

/// The stored token, if this machine is logged in, for the requests that are
/// made logged out otherwise: a search, a bug report. A token that can't be
/// had for any other reason is no token either, and logged at debug level.
pub(crate) async fn optional_token(client: &PlatformClient) -> Option<Secret> {
    let tokens = match tokens(client, None) {
        Ok(tokens) => tokens,
        Err(err) => {
            tracing::debug!(error = %err, "no credential store; going on logged out");
            return None;
        }
    };
    match tokens.access_token().await {
        Ok(token) => Some(token),
        Err(AuthError::NotLoggedIn) => None,
        Err(err) => {
            tracing::debug!(error = %err, "no usable token; going on logged out");
            None
        }
    }
}

/// The stored credentials, refreshed through `client` when they age out
/// mid-command.
fn tokens(client: &PlatformClient, auth_key: Option<Secret>) -> Result<TokenSource, AuthError> {
    Ok(TokenSource::with_options(
        CredentialStore::from_env()?,
        client.clone(),
        TokenSourceOptions {
            auth_key,
            ..Default::default()
        },
    ))
}

/// A platform client with a token to present, and the runtime to drive it.
///
/// The commands are synchronous and the platform crate is async, so each one
/// owns a runtime for the duration; the fields are read by the `Platform` impls
/// the command modules write against this type.
pub(crate) struct Session {
    pub(crate) runtime: tokio::runtime::Runtime,
    pub(crate) client: PlatformClient,
    pub(crate) token: Secret,
    /// Where [`token`](Self::token) came from, for a command that runs long
    /// enough to outlive it — see [`fresh_token`](Self::fresh_token).
    tokens: TokenSource,
}

impl Session {
    /// Connects and takes a token, so being logged out is reported before the
    /// command's own request is made rather than as a refusal midway through.
    ///
    /// Generic over the error so each command family reports through its own
    /// type; name it at the call site.
    pub(crate) fn connect<E>() -> Result<Self, E>
    where
        E: From<anyhow::Error> + From<AuthError> + From<PlatformError>,
    {
        let runtime = crate::runtime()?;
        let client = client::<E>()?;
        let tokens = tokens(&client, auth_key_from_env())?;
        let token = runtime.block_on(tokens.access_token())?;
        Ok(Session {
            runtime,
            client,
            token,
            tokens,
        })
    }

    /// A token that is valid now, refreshed if the one taken at connect has
    /// aged out. For the commands that wait on the platform for as long as a
    /// deploy takes, which can be longer than a token lasts.
    pub(crate) fn fresh_token(&self) -> Result<Secret, AuthError> {
        self.runtime.block_on(self.tokens.access_token())
    }
}
