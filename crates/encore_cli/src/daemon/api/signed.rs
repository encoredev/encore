//! Object URLs: where an object's bytes are read and written, instead of
//! through the API.
//!
//! A URL says what it is for — reading, or writing, one object of one app's
//! bucket, until a time — and is signed with a key the daemon keeps. Whoever
//! has one can do what it says; nobody can make one. Being signed rather than
//! remembered, a URL needs nothing kept in memory, and stays good across the
//! daemon restarting for as long as it says.
//!
//! The key is the private half of a self-signed certificate the daemon makes
//! the first time it needs one, and keeps in its cache directory
//! (`<cache>/encore/url-signing/`): the certificate is the public half, for
//! anything that wants to check a URL without asking the daemon. Losing them
//! costs only the URLs handed out with them.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use connectrpc::ConnectError;
use encore_daemon_api as v3;
use rcgen::SigningKey as _;

use crate::daemon::infra::postgres::{ClusterId, ClusterType};

/// Where object URLs are served, under the daemon's HTTP address.
pub const PATH: &str = "/__encore/objects";

/// What an object URL lets its holder do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    /// Write the object, rather than read it.
    pub write: bool,
    /// The app's storage key and the infra namespace: whose object store.
    pub app_key: String,
    pub namespace: String,
    pub bucket: String,
    pub key: String,
    /// Serve the object as a file to save, rather than to show. Reads only.
    pub attachment: bool,
    /// Until when, in seconds since the Unix epoch.
    pub expires: u64,
}

impl Grant {
    /// The object store the grant is for: the directory the app's emulator
    /// serves.
    pub fn store_dir(&self) -> PathBuf {
        let cluster = ClusterId::with_namespace(
            self.app_key.clone(),
            self.namespace.clone(),
            ClusterType::Run,
        );
        crate::daemon::run::resources::objects_data_dir(&cluster)
    }

    /// What the signature is over: every field, each with its length in
    /// front, so that no two grants read the same.
    fn message(&self) -> Vec<u8> {
        let mut message = b"encore object url v1".to_vec();
        let fields = [
            if self.write { "PUT" } else { "GET" },
            &self.app_key,
            &self.namespace,
            &self.bucket,
            &self.key,
            if self.attachment {
                "attachment"
            } else {
                "inline"
            },
            &self.expires.to_string(),
        ];
        for field in fields {
            message.extend_from_slice(format!("\n{}:", field.len()).as_bytes());
            message.extend_from_slice(field.as_bytes());
        }
        message
    }
}

/// See the module docs.
pub struct ObjectUrls {
    key: rcgen::KeyPair,
    /// Where the daemon serves HTTP, once it does.
    base: OnceLock<String>,
}

impl ObjectUrls {
    /// The daemon's: signed with the key kept in its cache directory, which is
    /// made if it is not there. A key that cannot be kept is made for this
    /// process alone, and its URLs end with it.
    pub fn persistent() -> Self {
        let dir = encore_lib::paths::cache_dir()
            .unwrap_or_else(|| std::env::temp_dir().join("encore"))
            .join("url-signing");
        match Self::kept_in(&dir) {
            Ok(urls) => urls,
            Err(err) => {
                tracing::warn!(error = %err, dir = %dir.display(), "could not keep the key object URLs are signed with; URLs will not outlive the daemon");
                Self::ephemeral()
            }
        }
    }

    /// Signed with a key of this process's alone: for tests, and a daemon that
    /// cannot keep one.
    pub fn ephemeral() -> Self {
        Self::with_key(rcgen::KeyPair::generate().expect("an ECDSA key can be made"))
    }

    fn with_key(key: rcgen::KeyPair) -> Self {
        Self {
            key,
            base: OnceLock::new(),
        }
    }

    /// Signed with the key in `dir`, made there — with its certificate — if
    /// there is none to be read.
    pub fn kept_in(dir: &Path) -> std::io::Result<Self> {
        let key_file = dir.join("key.pem");
        let cert_file = dir.join("cert.pem");
        let kept = std::fs::read_to_string(&key_file)
            .ok()
            .and_then(|pem| rcgen::KeyPair::from_pem(&pem).ok())
            .filter(|key| key.algorithm() == &rcgen::PKCS_ECDSA_P256_SHA256);
        if let (Some(key), true) = (kept, cert_file.exists()) {
            return Ok(Self::with_key(key));
        }

        let key = rcgen::KeyPair::generate().map_err(std::io::Error::other)?;
        let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()])
            .map_err(std::io::Error::other)?;
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "Encore daemon object URLs");
        let cert = params.self_signed(&key).map_err(std::io::Error::other)?;
        create_private_dir(dir)?;
        write_private(&key_file, key.serialize_pem().as_bytes())?;
        std::fs::write(&cert_file, cert.pem())?;
        Ok(Self::with_key(key))
    }

    /// Says where the daemon serves HTTP ("http://127.0.0.1:9400").
    pub fn serve_at(&self, base: String) {
        let _ = self.base.set(base);
    }

    /// A URL for `grant`.
    pub fn issue(&self, grant: &Grant) -> Result<v3::ObjectUrl, ConnectError> {
        let base = self.base.get().ok_or_else(|| {
            ConnectError::failed_precondition(
                "the daemon is not serving HTTP, so it cannot issue signed URLs",
            )
        })?;
        let signature = self
            .key
            .sign(&grant.message())
            .map_err(|err| ConnectError::internal(format!("sign the URL: {err}")))?;
        // What the URL is for goes in its query, as it is: a key's segments
        // can be "." or "..", which a client resolves away in a path. The
        // path only names the file, for whoever looks at the URL.
        let mut url = format!(
            "{base}{PATH}/{}?app={}&namespace={}&bucket={}&key={}&expires={}",
            escape(file_name(&grant.key)),
            escape(&grant.app_key),
            escape(&grant.namespace),
            escape(&grant.bucket),
            escape(&grant.key),
            grant.expires,
        );
        if grant.attachment {
            url.push_str("&download=1");
        }
        url.push_str("&signature=");
        url.push_str(&base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(signature));
        let expires = UNIX_EPOCH + Duration::from_secs(grant.expires);
        Ok(v3::ObjectUrl {
            url,
            expires_at: chrono::DateTime::<chrono::Utc>::from(expires).to_rfc3339(),
            ..Default::default()
        })
    }

    /// The grant a URL makes, if it makes one: its signature is the daemon's,
    /// it has not expired, and it is for what is being done with it.
    pub fn redeem(&self, grant: &Grant, signature: &str) -> bool {
        let Ok(signature) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(signature)
        else {
            return false;
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(u64::MAX);
        let public = ring::signature::UnparsedPublicKey::new(
            &ring::signature::ECDSA_P256_SHA256_ASN1,
            self.key.public_key_raw(),
        );
        grant.expires >= now && public.verify(&grant.message(), &signature).is_ok()
    }
}

/// When a URL made now for `ttl_seconds` (0 for `default`, at most `max`)
/// expires, in seconds since the Unix epoch.
pub fn expiry(ttl_seconds: u32, default: Duration, max: Duration) -> u64 {
    let ttl = match ttl_seconds {
        0 => default,
        seconds => Duration::from_secs(seconds.into()).min(max),
    };
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|now| (now + ttl).as_secs())
        .unwrap_or(0)
}

/// `text` escaped for a URL's path or query: anything but the characters
/// that need no escaping in either.
fn escape(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            b => format!("%{b:02X}"),
        })
        .collect()
}

/// The name to give the object at `key` as a file: its key's last segment,
/// or "download" when that is no name a file can have.
pub fn file_name(key: &str) -> &str {
    let key = key.trim_end_matches('/');
    match key.rsplit('/').next().unwrap_or(key) {
        "" | "." | ".." => "download",
        name => name,
    }
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Writes `contents` to `path`, readable by this user alone.
fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    std::io::Write::write_all(&mut options.open(path)?, contents)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A grant for a minute from now. Each call reads the clock, so a test
    /// makes one and uses it throughout: two calls a second apart differ.
    fn grant() -> Grant {
        Grant {
            write: false,
            app_key: "shop".into(),
            namespace: "default".into(),
            bucket: "avatars".into(),
            key: "team/a b.png".into(),
            attachment: false,
            expires: expiry(60, Duration::ZERO, Duration::from_secs(3600)),
        }
    }

    fn signature_of(url: &str) -> String {
        url.split("signature=").nth(1).unwrap().to_string()
    }

    #[test]
    fn a_url_is_good_for_what_it_says_and_nothing_else() {
        let grant = grant();
        let urls = ObjectUrls::ephemeral();
        assert!(urls.issue(&grant).is_err(), "nowhere to give a URL to yet");
        urls.serve_at("http://127.0.0.1:9400".into());
        let issued = urls.issue(&grant).unwrap();
        assert!(
            issued.url.starts_with(
                "http://127.0.0.1:9400/__encore/objects/a%20b.png?app=shop&namespace=default\
                 &bucket=avatars&key=team%2Fa%20b.png&expires="
            ),
            "{}",
            issued.url
        );
        let signature = signature_of(&issued.url);
        assert!(urls.redeem(&grant, &signature));

        // Not for writing, another object, another app, or saving.
        let other = [
            Grant {
                write: true,
                ..grant.clone()
            },
            Grant {
                key: "team/other.png".into(),
                ..grant.clone()
            },
            Grant {
                app_key: "blog".into(),
                ..grant.clone()
            },
            Grant {
                attachment: true,
                ..grant.clone()
            },
            Grant {
                expires: grant.expires + 1,
                ..grant.clone()
            },
        ];
        for other in other {
            assert!(!urls.redeem(&other, &signature), "{other:?}");
        }
        // Not once it has expired.
        let expired = Grant {
            expires: 1,
            ..grant.clone()
        };
        let signature = signature_of(&urls.issue(&expired).unwrap().url);
        assert!(!urls.redeem(&expired, &signature));
        // Nor with a signature that is not the daemon's.
        assert!(!urls.redeem(&grant, "bm90IGEgc2lnbmF0dXJl"));
        assert!(!urls.redeem(&grant, "%%%"));
        let elsewhere = ObjectUrls::ephemeral();
        elsewhere.serve_at("http://127.0.0.1:9400".into());
        let forged = signature_of(&elsewhere.issue(&grant).unwrap().url);
        assert!(!urls.redeem(&grant, &forged));
    }

    #[test]
    fn a_file_is_named_by_the_last_segment_of_its_key() {
        assert_eq!(file_name("team/a b.png"), "a b.png");
        assert_eq!(file_name("docs/"), "docs");
        for key in ["a/..", ".", "/"] {
            assert_eq!(file_name(key), "download", "{key:?}");
        }
    }

    #[test]
    fn the_key_is_kept_and_a_url_outlives_the_daemon() {
        let grant = grant();
        let dir = tempfile::tempdir().unwrap();
        let first = ObjectUrls::kept_in(dir.path()).unwrap();
        first.serve_at("http://127.0.0.1:9400".into());
        let signature = signature_of(&first.issue(&grant).unwrap().url);

        // The next daemon reads the same key, and so honours the URL.
        let next = ObjectUrls::kept_in(dir.path()).unwrap();
        assert!(next.redeem(&grant, &signature));
        let cert = std::fs::read_to_string(dir.path().join("cert.pem")).unwrap();
        assert!(cert.starts_with("-----BEGIN CERTIFICATE-----"), "{cert}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("key.pem"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // A key that cannot be read is replaced, and what it signed is not
        // honoured.
        std::fs::write(dir.path().join("key.pem"), "not a key").unwrap();
        let replaced = ObjectUrls::kept_in(dir.path()).unwrap();
        assert!(!replaced.redeem(&grant, &signature));
    }
}
