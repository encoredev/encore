//! OTLP/HTTP (protobuf) destination.

use std::time::Duration;

use async_trait::async_trait;
use prost::Message;

use super::auth::{Authorizer, RequestAuth, RequestContext, endpoint_url, static_headers};
use super::{Destination, DestinationConfigError, ExportError, OtlpBatch, Signal, tls};

/// Posts each signal to its own URL.
pub struct OtlpHttpDestination {
    http: reqwest::Client,
    auth: Authorizer,
    /// `None` when spans are not sent.
    traces_url: Option<reqwest::Url>,
    /// `None` when log records are not sent.
    logs_url: Option<reqwest::Url>,
    /// `None` when metrics are not sent.
    metrics_url: Option<reqwest::Url>,
    headers: reqwest::header::HeaderMap,
}

fn prepare(
    endpoint: &str,
    headers: impl IntoIterator<Item = (String, String)>,
    auth: Option<RequestAuth>,
) -> Result<(reqwest::Url, reqwest::header::HeaderMap, Authorizer), DestinationConfigError> {
    let base = endpoint_url(endpoint, auth.is_some())?;
    let map = static_headers(headers)?;
    let auth = Authorizer::new(auth, &base, &map, false)?;
    Ok((base, map, auth))
}
#[cfg(feature = "runtime-config")]
pub(super) fn validate_config(
    endpoint: &str,
    headers: impl IntoIterator<Item = (String, String)>,
    auth: Option<RequestAuth>,
) -> Result<(), DestinationConfigError> {
    prepare(endpoint, headers, auth).map(|_| ())
}

impl OtlpHttpDestination {
    /// `endpoint` without a path gets `/v1/traces`, `/v1/logs` and
    /// `/v1/metrics` appended per signal; a path is used as is for `signal`,
    /// and the other signals are not sent.
    pub fn new(
        endpoint: &str,
        headers: impl IntoIterator<Item = (String, String)>,
        signal: Signal,
    ) -> Result<Self, DestinationConfigError> {
        Self::new_with_auth(endpoint, headers, signal, None)
    }

    #[cfg(all(feature = "runtime-config", test))]
    pub(super) fn from_proto(
        config: &encore_runtimecfg::pb::OtlpHttp,
        signal: Signal,
    ) -> Result<Self, super::proto::ProtoError> {
        Self::from_proto_with_routing(config, signal, false)
    }

    #[cfg(feature = "runtime-config")]
    #[allow(deprecated)]
    pub(super) fn from_proto_with_routing(
        config: &encore_runtimecfg::pb::OtlpHttp,
        signal: Signal,
        pin_endpoint: bool,
    ) -> Result<Self, super::proto::ProtoError> {
        Self::new_with_routing(
            &config.endpoint,
            super::proto::resolve_headers(&config.headers, &config.public_headers)?,
            signal,
            super::proto::resolve_auth(config.auth.as_ref())?,
            pin_endpoint,
        )
        .map_err(Into::into)
    }

    /// Builds a destination with explicit request auth.
    pub fn new_with_auth(
        endpoint: &str,
        headers: impl IntoIterator<Item = (String, String)>,
        signal: Signal,
        auth: Option<RequestAuth>,
    ) -> Result<Self, DestinationConfigError> {
        Self::new_with_routing(endpoint, headers, signal, auth, false)
    }

    fn new_with_routing(
        endpoint: &str,
        headers: impl IntoIterator<Item = (String, String)>,
        signal: Signal,
        auth: Option<RequestAuth>,
        pin_endpoint: bool,
    ) -> Result<Self, DestinationConfigError> {
        let (base, map, auth) = prepare(endpoint, headers, auth)?;
        let (traces_url, logs_url, metrics_url) = if !matches!(base.path(), "" | "/") {
            match signal {
                Signal::Traces => (Some(base), None, None),
                Signal::Logs => (None, Some(base), None),
                Signal::Metrics => (None, None, Some(base)),
            }
        } else {
            (
                Some(with_path(&base, "/v1/traces")),
                Some(with_path(&base, "/v1/logs")),
                Some(with_path(&base, "/v1/metrics")),
            )
        };
        let mut http = reqwest::Client::builder();
        if pin_endpoint {
            http = http.no_proxy();
        }
        Ok(OtlpHttpDestination {
            http: http
                .tls_backend_preconfigured(tls::http_config())
                .redirect(if pin_endpoint || auth.authenticated() {
                    reqwest::redirect::Policy::none()
                } else {
                    reqwest::redirect::Policy::default()
                })
                .build()
                .map_err(|err| DestinationConfigError::Endpoint {
                    endpoint: endpoint.to_string(),
                    reason: err.to_string(),
                })?,
            auth,
            traces_url,
            logs_url,
            metrics_url,
            headers: map,
        })
    }

    #[cfg(test)]
    pub(super) fn test_all_signals(&mut self, url: &str) {
        let url = reqwest::Url::parse(url).unwrap();
        self.traces_url = Some(with_path(&url, "/v1/traces"));
        self.logs_url = Some(with_path(&url, "/v1/logs"));
        self.metrics_url = Some(with_path(&url, "/v1/metrics"));
    }

    async fn post<T: Message + Default>(
        &self,
        url: &reqwest::Url,
        body: Vec<u8>,
    ) -> Result<T, ExportError> {
        let mut request = self
            .http
            .post(url.clone())
            .headers(self.headers.clone())
            .header("content-type", "application/x-protobuf")
            .body(body)
            .build()?;
        if !request.headers().contains_key("accept") {
            request
                .headers_mut()
                .insert("accept", reqwest::header::HeaderValue::from_static("*/*"));
        }
        if !request.headers().contains_key("content-length") {
            let len = request
                .body()
                .and_then(|body| body.as_bytes())
                .map_or(0, <[u8]>::len);
            request.headers_mut().insert("content-length", len.into());
        }
        let headers = self
            .auth
            .authorize(RequestContext {
                method: request.method().as_str(),
                url: request.url(),
                headers: request.headers(),
                body: request
                    .body()
                    .and_then(|b| b.as_bytes())
                    .unwrap_or_default(),
            })
            .await?;
        request.headers_mut().extend(headers);
        let mut resp = self.http.execute(request).await?;
        let status = resp.status();
        if status.is_success() {
            const MAX_RESPONSE_BYTES: usize = 4 << 20;
            let mut body = Vec::new();
            while let Some(chunk) = resp.chunk().await? {
                if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
                    return Err(ExportError::Custom(Box::new(std::io::Error::other(
                        "OTLP response exceeds message limit",
                    ))));
                }
                body.extend_from_slice(&chunk);
            }
            return T::decode(body.as_slice()).map_err(|err| ExportError::Custom(Box::new(err)));
        }
        let retry_after = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()?.trim().parse().ok())
            .map(Duration::from_secs);
        Err(ExportError::HttpStatus {
            status,
            retry_after,
        })
    }
}

#[async_trait]
impl Destination for OtlpHttpDestination {
    fn name(&self) -> &str {
        "otlp-http"
    }

    /// A signal without a URL is dropped.
    async fn export(&self, batch: &mut OtlpBatch) -> Result<(), ExportError> {
        self.export_with_loss(batch, &mut super::ExportLoss::default())
            .await
    }

    async fn export_with_loss(
        &self,
        batch: &mut OtlpBatch,
        loss: &mut super::ExportLoss,
    ) -> Result<(), ExportError> {
        if !batch.traces.resource_spans.is_empty() {
            if let Some(url) = &self.traces_url {
                let response: crate::otlp::collector::trace::v1::ExportTraceServiceResponse =
                    self.post(url, batch.traces.encode_to_vec()).await?;
                if let Some(partial) = response.partial_success {
                    loss.spans += super::rejected(partial.rejected_spans, batch.spans());
                }
            } else {
                loss.unrouted += batch.spans() as u64;
            }
            batch.traces.resource_spans.clear();
        }
        if !batch.logs.resource_logs.is_empty() {
            if let Some(url) = &self.logs_url {
                let response: crate::otlp::collector::logs::v1::ExportLogsServiceResponse =
                    self.post(url, batch.logs.encode_to_vec()).await?;
                if let Some(partial) = response.partial_success {
                    loss.log_records +=
                        super::rejected(partial.rejected_log_records, batch.log_records());
                }
            } else {
                loss.unrouted += batch.log_records() as u64;
            }
            batch.logs.resource_logs.clear();
        }
        if !batch.metrics.resource_metrics.is_empty() {
            if let Some(url) = &self.metrics_url {
                let response: crate::otlp::collector::metrics::v1::ExportMetricsServiceResponse =
                    self.post(url, batch.metrics.encode_to_vec()).await?;
                if let Some(partial) = response.partial_success {
                    loss.data_points +=
                        super::rejected(partial.rejected_data_points, batch.data_points());
                }
            } else {
                loss.unrouted += batch.data_points() as u64;
            }
            batch.metrics.resource_metrics.clear();
        }
        Ok(())
    }
}

fn with_path(base: &reqwest::Url, path: &str) -> reqwest::Url {
    let mut url = base.clone();
    url.set_path(path);
    url
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::{
        Router,
        body::Bytes,
        extract::State,
        http::{HeaderMap, StatusCode},
        routing::post,
    };
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    type Received = Arc<Mutex<Vec<(HeaderMap, Bytes)>>>;

    async fn receive(
        State(received): State<Received>,
        headers: HeaderMap,
        body: Bytes,
    ) -> StatusCode {
        received.lock().unwrap().push((headers, body));
        StatusCode::OK
    }

    async fn receiver() -> (String, Received, tokio::task::JoinHandle<()>) {
        let received = Received::default();
        let app = Router::new()
            .route("/{*path}", post(receive))
            .with_state(received.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, received, task)
    }

    fn batch() -> OtlpBatch {
        let mut batch = OtlpBatch::default();
        batch.traces.resource_spans.push(Default::default());
        batch.logs.resource_logs.push(Default::default());
        batch.metrics.resource_metrics.push(Default::default());
        batch
    }

    // Only test requests can route an authenticated destination to plaintext localhost.
    fn route_local(d: &mut OtlpHttpDestination, local: &str) {
        let url = reqwest::Url::parse(local).unwrap();
        d.traces_url = Some(with_path(&url, "/v1/traces"));
        d.logs_url = Some(with_path(&url, "/v1/logs"));
        d.metrics_url = Some(with_path(&url, "/v1/metrics"));
    }

    #[tokio::test]
    async fn legacy_http_headers_reach_receiver() {
        if !super::super::test_support::subprocess(
            "otlp::export::http::tests::legacy_http_headers_reach_receiver",
            "legacy-http",
            &[
                ("ENCORE_OTLP_LEGACY_KEY", "environment-secret"),
                ("ENCORE_OTLP_LEGACY_EMPTY", ""),
                ("ENCORE_OTLP_LEGACY_SPACES", "   "),
            ],
        ) {
            return;
        }
        let (local, received, task) = receiver().await;
        for mut config in super::super::test_support::legacy_configs(false) {
            assert!(!format!("{config:?}").contains("literal-secret"));
            config.endpoint = local.clone();
            let destination = OtlpHttpDestination::from_proto(&config, Signal::Logs).unwrap();
            assert!(destination.headers["x-key"].is_sensitive());
            assert!(destination.headers["x-env"].is_sensitive());
            destination.export(&mut batch()).await.unwrap();
        }
        // Public constructors retain sensitive static headers and legacy names.
        for destination in [
            OtlpHttpDestination::new(
                &local,
                [
                    ("x-key".into(), "literal-secret".into()),
                    ("x-env".into(), "environment-secret".into()),
                ],
                Signal::Logs,
            )
            .unwrap(),
            OtlpHttpDestination::new_with_auth(
                &local,
                [
                    ("x-key".into(), "literal-secret".into()),
                    ("x-env".into(), "environment-secret".into()),
                    ("x-encore-test".into(), "legacy".into()),
                ],
                Signal::Logs,
                None,
            )
            .unwrap(),
        ] {
            assert!(destination.headers["x-key"].is_sensitive());
            destination.export(&mut batch()).await.unwrap();
        }
        {
            let requests = received.lock().unwrap();
            assert_eq!(requests.len(), 15);
            for (headers, _) in &requests[12..] {
                assert_eq!(headers["x-encore-test"], "legacy");
            }
            for (headers, _) in requests.iter() {
                assert_eq!(headers["x-key"], "literal-secret");
                assert_eq!(headers["x-env"], "environment-secret");
            }
        }
        received.lock().unwrap().clear();
        for mut config in super::super::test_support::legacy_blank_configs(false) {
            config.endpoint = local.clone();
            let destination = OtlpHttpDestination::from_proto(&config, Signal::Logs).unwrap();
            assert_eq!(destination.headers["x-empty"], "");
            assert_eq!(destination.headers["x-spaces"], "   ");
            assert!(destination.headers["x-empty"].is_sensitive());
            destination.export(&mut batch()).await.unwrap();
        }
        {
            let requests = received.lock().unwrap();
            assert_eq!(requests.len(), 15);
            for (headers, _) in requests.iter() {
                assert_eq!(headers["x-empty"], "");
                // HTTP field whitespace is trimmed by receivers.
                assert_eq!(headers["x-spaces"].to_str().unwrap().trim(), "");
            }
        }
        received.lock().unwrap().clear();
        for config in super::super::test_support::legacy_auth_configs(false) {
            let mut destination = OtlpHttpDestination::from_proto(&config, Signal::Logs).unwrap();
            route_local(&mut destination, &local);
            destination.export(&mut batch()).await.unwrap();
            let mut insecure = config;
            insecure.endpoint = local.clone();
            assert!(OtlpHttpDestination::from_proto(&insecure, Signal::Logs).is_err());
        }
        let requests = received.lock().unwrap();
        assert_eq!(requests.len(), 9);
        for (headers, _) in requests.iter() {
            assert_eq!(headers["authorization"], "environment-secret");
        }
        task.abort();
    }

    #[tokio::test]
    async fn header_auth_reaches_every_signal() {
        let (local, received, task) = receiver().await;
        let mut d = OtlpHttpDestination::new_with_auth(
            "https://customer.example",
            [("x-team".into(), "routing".into())],
            Signal::Logs,
            Some(RequestAuth::Header {
                name: "authorization".into(),
                value: "Basic complete-secret".into(),
            }),
        )
        .unwrap();
        route_local(&mut d, &local);
        d.export(&mut batch()).await.unwrap();
        let requests = received.lock().unwrap();
        assert_eq!(requests.len(), 3);
        for (headers, _) in requests.iter() {
            assert_eq!(headers["authorization"], "Basic complete-secret");
            assert_eq!(headers["x-team"], "routing");
            assert_eq!(headers["content-type"], "application/x-protobuf");
        }
        task.abort();
    }

    #[tokio::test]
    async fn proto_public_and_secret_headers_reach_distinct_signal_routes() {
        use encore_runtimecfg::pb;
        let received = Arc::new(Mutex::new(Vec::new()));
        let handler = {
            let received = received.clone();
            move |uri: axum::http::Uri, headers: HeaderMap| {
                received
                    .lock()
                    .unwrap()
                    .push((uri.path().to_owned(), headers));
                async { StatusCode::OK }
            }
        };
        let app = Router::new().route("/{*path}", post(handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for (signal, path, dataset) in [
            (Signal::Traces, "/v1/traces", "traces-dataset"),
            (Signal::Logs, "/v1/logs", "logs-dataset"),
            (Signal::Metrics, "/v1/metrics", "metrics-dataset"),
        ] {
            let config = pb::OtlpHttp {
                endpoint: format!("https://customer.example{path}"),
                public_headers: [
                    ("x-dataset".into(), dataset.into()),
                    ("x-team".into(), "$env-is-literal".into()),
                ]
                .into(),
                auth: Some(super::super::test_support::header_map_auth()),
                ..Default::default()
            };
            let mut d = OtlpHttpDestination::from_proto(&config, signal).unwrap();
            let local = Some(reqwest::Url::parse(&format!("{local}{path}")).unwrap());
            match signal {
                Signal::Traces => d.traces_url = local,
                Signal::Logs => d.logs_url = local,
                Signal::Metrics => d.metrics_url = local,
            }
            d.export(&mut batch()).await.unwrap();
        }
        let requests = received.lock().unwrap();
        assert_eq!(requests.len(), 3);
        for ((path, headers), (expected_path, dataset)) in requests.iter().zip([
            ("/v1/traces", "traces-dataset"),
            ("/v1/logs", "logs-dataset"),
            ("/v1/metrics", "metrics-dataset"),
        ]) {
            assert_eq!(path, expected_path);
            assert_eq!(headers["x-dataset"], dataset);
            assert_eq!(headers["x-team"], "$env-is-literal");
            assert_eq!(headers["authorization"], "Basic complete-secret");
            assert_eq!(headers["x-api-key"], "second-secret");
        }
        task.abort();
    }

    #[tokio::test]
    async fn https_transmits_public_utf8_and_multiple_resolved_secret_headers() {
        use encore_runtimecfg::pb;
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        if !super::super::test_support::subprocess(
            "otlp::export::http::tests::https_transmits_public_utf8_and_multiple_resolved_secret_headers",
            "https-http-headers",
            &[("ENCORE_OTLP_TLS_TEST_KEY", "second-secret")],
        ) {
            return;
        }
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let server_config = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.cert.der().clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(cert.signing_key.serialize_der().into()),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("https://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut received = Vec::new();
            for _ in 0..3 {
                let (stream, _) = listener.accept().await.unwrap();
                let stream = acceptor.accept(stream).await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut headers = Vec::new();
                loop {
                    let mut line = Vec::new();
                    assert!(stream.read_until(b'\n', &mut line).await.unwrap() > 0);
                    if line == b"\r\n" {
                        break;
                    }
                    headers.extend(line);
                }
                let headers = String::from_utf8(headers).unwrap();
                let length: usize = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .unwrap()
                    .parse()
                    .unwrap();
                let mut body = vec![0; length];
                stream.read_exact(&mut body).await.unwrap();
                received.push(headers);
                stream
                    .get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
                stream.get_mut().shutdown().await.unwrap();
            }
            received
        });
        let mut auth = super::super::test_support::header_map_auth();
        let Some(pb::request_auth::Method::Header(h)) = &mut auth.method else {
            panic!("missing auth map")
        };
        h.headers.insert(
            "x-api-key".into(),
            pb::SecretData {
                source: Some(pb::secret_data::Source::Env(
                    "ENCORE_OTLP_TLS_TEST_KEY".into(),
                )),
                ..Default::default()
            },
        );
        let config = pb::OtlpHttp {
            endpoint,
            public_headers: [
                ("x-dataset".into(), "public-dataset".into()),
                ("x-opaque".into(), "métriques-日本語".into()),
            ]
            .into(),
            auth: Some(auth),
            ..Default::default()
        };
        let mut destination = OtlpHttpDestination::from_proto(&config, Signal::Logs).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.cert.der().clone()).unwrap();
        let client_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        // Trust the receiver without changing the production endpoint or auth.
        destination.http = reqwest::Client::builder()
            .tls_backend_preconfigured(client_config)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), destination.export(&mut batch()))
            .await
            .unwrap()
            .unwrap();
        let received = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received.len(), 3);
        for (headers, path) in received
            .iter()
            .zip(["/v1/traces", "/v1/logs", "/v1/metrics"])
        {
            assert!(headers.starts_with(&format!("POST {path} HTTP/1.1\r\n")));
            for expected in [
                "x-dataset: public-dataset\r\n",
                "x-opaque: métriques-日本語\r\n",
                "authorization: Basic complete-secret\r\n",
                "x-api-key: second-secret\r\n",
            ] {
                assert!(headers.contains(expected));
            }
        }
    }

    #[tokio::test]
    async fn dynamic_auth_is_cached_refreshed_and_resigned_on_http() {
        for aws in [false, true] {
            let (local, received, task) = receiver().await;
            let now = Arc::new(AtomicU64::new(1_440_938_160));
            let calls = Arc::new(AtomicUsize::new(0));
            let clock = {
                let now = now.clone();
                Arc::new(move || {
                    std::time::SystemTime::UNIX_EPOCH
                        + Duration::from_secs(now.load(Ordering::SeqCst))
                })
            };
            let auth = if aws {
                RequestAuth::AwsSigV4 {
                    region: "us-east-1".into(),
                    service: "xray".into(),
                }
            } else {
                RequestAuth::GoogleAccessToken
            };
            let endpoint = if aws {
                "https://otlp.us-east-1.amazonaws.com"
            } else {
                "https://telemetry.googleapis.com"
            };
            let mut d = OtlpHttpDestination::new_with_auth(
                endpoint,
                [("x-team".into(), "routing".into())],
                Signal::Logs,
                Some(auth),
            )
            .unwrap();
            d.auth = super::super::auth::fake_authorizer(aws, clock, calls.clone());
            route_local(&mut d, &local);
            for advance in [0, 1, 50] {
                now.fetch_add(advance, Ordering::SeqCst);
                d.export(&mut batch()).await.unwrap();
            }
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            let requests = received.lock().unwrap();
            assert_eq!(requests.len(), 9);
            if aws {
                assert_eq!(requests[0].0["x-amz-security-token"], "session-1");
                assert_eq!(requests[6].0["x-amz-security-token"], "session-2");
                assert_ne!(
                    requests[0].0["authorization"],
                    requests[3].0["authorization"]
                );
                assert!(
                    requests[0].0["authorization"].to_str().unwrap().contains(
                        "content-length;content-type;host;x-amz-date;x-amz-security-token"
                    )
                );
                assert_eq!(requests[0].1, requests[3].1);
            } else {
                for (headers, _) in &requests[..6] {
                    assert_eq!(headers["authorization"], "Bearer token-1");
                }
                for (headers, _) in &requests[6..] {
                    assert_eq!(headers["authorization"], "Bearer token-2");
                }
            }
            task.abort();
        }
    }

    #[tokio::test]
    async fn production_aws_signature_matches_received_request_and_retry() {
        use aws_credential_types::Credentials;
        use aws_sigv4::http_request::{SignableBody, SignableRequest, SigningSettings, sign};
        use std::time::SystemTime;
        if !super::super::test_support::subprocess(
            "otlp::export::http::tests::production_aws_signature_matches_received_request_and_retry",
            "http-aws",
            &[
                ("AWS_ACCESS_KEY_ID", "offline-key"),
                ("AWS_SECRET_ACCESS_KEY", "offline-secret"),
                ("AWS_SESSION_TOKEN", "offline-session"),
            ],
        ) {
            return;
        }
        type Requests = Arc<Mutex<Vec<(axum::http::request::Parts, Bytes)>>>;
        async fn receive(
            State(received): State<Requests>,
            req: axum::extract::Request,
        ) -> StatusCode {
            let (parts, body) = req.into_parts();
            let body = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
            let mut received = received.lock().unwrap();
            received.push((parts, body));
            if received.len() == 1 {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::OK
            }
        }
        let received = Requests::default();
        let app = Router::new()
            .route("/{*path}", post(receive))
            .with_state(received.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let path = "/tenant%20one/a%2Fb/%E2%98%83/v1/logs";
        let mut d = OtlpHttpDestination::new_with_auth(
            &format!("https://logs.eu-west-1.amazonaws.com{path}"),
            [
                ("x-team".into(), "private-routing".into()),
                ("x-opaque".into(), "é".into()),
            ],
            Signal::Logs,
            Some(RequestAuth::AwsSigV4 {
                region: "eu-west-1".into(),
                service: "logs".into(),
            }),
        )
        .unwrap();
        let now = Arc::new(AtomicU64::new(1_440_938_160));
        d.auth.set_clock({
            let now = now.clone();
            Arc::new(move || {
                SystemTime::UNIX_EPOCH + Duration::from_secs(now.load(Ordering::SeqCst))
            })
        });
        // Only routing changes; credentials and signing scope come from configuration.
        d.logs_url = Some(reqwest::Url::parse(&format!("{local}{path}")).unwrap());
        let mut batch = batch();
        assert!(d.export(&mut batch).await.unwrap_err().is_retryable());
        now.fetch_add(1, Ordering::SeqCst);
        d.export(&mut batch).await.unwrap();
        let requests = received.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for (i, (parts, body)) in requests.iter().enumerate() {
            assert_eq!(parts.method, "POST");
            assert_eq!(parts.uri.path(), path);
            assert_eq!(parts.headers["x-team"], "private-routing");
            assert_eq!(parts.headers["x-opaque"].as_bytes(), "é".as_bytes());
            assert_eq!(parts.headers["x-amz-security-token"], "offline-session");
            assert_eq!(parts.headers["content-length"], body.len().to_string());
            let url = format!(
                "http://{}{}",
                parts.headers["host"].to_str().unwrap(),
                parts.uri
            );
            let headers = ["content-length", "content-type"]
                .map(|name| (name, parts.headers[name].to_str().unwrap()));
            let identity = Credentials::new(
                "offline-key",
                "offline-secret",
                Some("offline-session".into()),
                None,
                "test",
            )
            .into();
            let params = aws_sigv4::sign::v4::SigningParams::builder()
                .identity(&identity)
                .region("eu-west-1")
                .name("logs")
                .time(SystemTime::UNIX_EPOCH + Duration::from_secs(1_440_938_160 + i as u64))
                .settings(SigningSettings::default())
                .build()
                .unwrap()
                .into();
            let request = SignableRequest::new(
                parts.method.as_str(),
                url,
                headers.into_iter(),
                SignableBody::Bytes(body),
            )
            .unwrap();
            let (instructions, _) = sign(request, &params).unwrap().into_parts();
            let expected = instructions
                .headers()
                .find(|(name, _)| *name == "authorization")
                .unwrap()
                .1;
            assert_eq!(parts.headers["authorization"], expected);
            assert!(expected.contains("/eu-west-1/logs/aws4_request"));
        }
        assert_eq!(requests[0].1, requests[1].1);
        assert_ne!(
            requests[0].0.headers["authorization"],
            requests[1].0.headers["authorization"]
        );
        server.abort();
    }

    #[tokio::test]
    async fn authenticated_http_never_follows_redirects() {
        let (target, received, target_task) = receiver().await;
        let redirect = Router::new().route(
            "/v1/logs",
            post(move || async move {
                (
                    StatusCode::TEMPORARY_REDIRECT,
                    [("location", format!("{target}/v1/logs"))],
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = format!("http://{}", listener.local_addr().unwrap());
        let redirect_task =
            tokio::spawn(async move { axum::serve(listener, redirect).await.unwrap() });
        let mut d = OtlpHttpDestination::new_with_auth(
            "https://customer.example",
            [],
            Signal::Logs,
            Some(RequestAuth::Headers(vec![(
                "x-key".into(),
                "secret".into(),
            )])),
        )
        .unwrap();
        route_local(&mut d, &local);
        let error = d
            .post::<crate::otlp::collector::logs::v1::ExportLogsServiceResponse>(
                d.logs_url.as_ref().unwrap(),
                vec![],
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ExportError::HttpStatus {
                status: StatusCode::TEMPORARY_REDIRECT,
                ..
            }
        ));
        assert!(!error.is_retryable());
        assert!(received.lock().unwrap().is_empty());
        redirect_task.abort();
        target_task.abort();
    }

    #[tokio::test]
    async fn retries_reauthorize_but_forbidden_does_not_refresh() {
        for first_status in [StatusCode::SERVICE_UNAVAILABLE, StatusCode::FORBIDDEN] {
            let now = Arc::new(AtomicU64::new(1_440_938_160));
            let requests = Received::default();
            let handler = {
                let requests = requests.clone();
                let now = now.clone();
                move |headers: HeaderMap, body: Bytes| {
                    let mut requests = requests.lock().unwrap();
                    requests.push((headers, body));
                    let status = if requests.len() == 1 {
                        now.fetch_add(51, Ordering::SeqCst);
                        first_status
                    } else {
                        StatusCode::OK
                    };
                    async move { status }
                }
            };
            let app = Router::new().route("/v1/logs", post(handler));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let local = format!("http://{}", listener.local_addr().unwrap());
            let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut d = OtlpHttpDestination::new_with_auth(
                "https://otlp.us-east-1.amazonaws.com",
                [],
                Signal::Logs,
                Some(RequestAuth::AwsSigV4 {
                    region: "us-east-1".into(),
                    service: "xray".into(),
                }),
            )
            .unwrap();
            let calls = Arc::new(AtomicUsize::new(0));
            let clock = {
                let now = now.clone();
                Arc::new(move || {
                    std::time::SystemTime::UNIX_EPOCH
                        + Duration::from_secs(now.load(Ordering::SeqCst))
                })
            };
            d.auth = super::super::auth::fake_authorizer(true, clock, calls.clone());
            route_local(&mut d, &local);
            let exporter = super::super::Exporter::spawn(
                Arc::new(d),
                super::super::ExportConfig {
                    initial_backoff: Duration::from_millis(1),
                    ..Default::default()
                },
                Arc::default(),
            );
            let mut batch = OtlpBatch::default();
            batch
                .logs
                .resource_logs
                .push(crate::otlp::logs::v1::ResourceLogs {
                    scope_logs: vec![crate::otlp::logs::v1::ScopeLogs {
                        log_records: vec![Default::default()],
                        ..Default::default()
                    }],
                    ..Default::default()
                });
            exporter.send(batch);
            exporter.flush().await;
            let requests = requests.lock().unwrap();
            let retries = usize::from(first_status == StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(requests.len(), retries + 1);
            assert_eq!(calls.load(Ordering::SeqCst), retries + 1);
            assert_eq!(exporter.stats().retries, retries as u64);
            if retries == 1 {
                assert_eq!(requests[0].1, requests[1].1);
                assert_eq!(requests[0].0["x-amz-security-token"], "session-1");
                assert_eq!(requests[1].0["x-amz-security-token"], "session-2");
                assert_ne!(
                    requests[0].0["authorization"],
                    requests[1].0["authorization"]
                );
            }
            task.abort();
        }
    }

    type Urls<'a> = (Option<&'a str>, Option<&'a str>, Option<&'a str>);

    fn urls(d: &OtlpHttpDestination) -> Urls<'_> {
        (
            d.traces_url.as_ref().map(|u| u.as_str()),
            d.logs_url.as_ref().map(|u| u.as_str()),
            d.metrics_url.as_ref().map(|u| u.as_str()),
        )
    }

    #[test]
    fn urls_per_signal() {
        let all = (
            Some("http://h:4318/v1/traces"),
            Some("http://h:4318/v1/logs"),
            Some("http://h:4318/v1/metrics"),
        );
        for signal in [Signal::Traces, Signal::Logs, Signal::Metrics] {
            let d = OtlpHttpDestination::new("http://h:4318", [], signal).unwrap();
            assert_eq!(urls(&d), all);
            let d = OtlpHttpDestination::new("http://h:4318/", [], signal).unwrap();
            assert_eq!(urls(&d), all);
        }
        let custom = Some("http://h:4318/custom");
        let d = OtlpHttpDestination::new("http://h:4318/custom", [], Signal::Traces).unwrap();
        assert_eq!(urls(&d), (custom, None, None));
        let d = OtlpHttpDestination::new("http://h:4318/custom", [], Signal::Logs).unwrap();
        assert_eq!(urls(&d), (None, custom, None));
        let d = OtlpHttpDestination::new("http://h:4318/custom", [], Signal::Metrics).unwrap();
        assert_eq!(urls(&d), (None, None, custom));
    }

    #[test]
    fn rejects_bad_settings() {
        assert!(matches!(
            OtlpHttpDestination::new("not a url", [], Signal::Logs),
            Err(DestinationConfigError::Endpoint { .. })
        ));
        assert!(matches!(
            OtlpHttpDestination::new("http://h", [("bad key".into(), "v".into())], Signal::Logs),
            Err(DestinationConfigError::Header(_))
        ));
    }

    #[test]
    fn legacy_static_headers_keep_last_case_insensitive_value() {
        let d = OtlpHttpDestination::new(
            "http://localhost:4318",
            [
                ("X-Team".into(), "first".into()),
                ("x-team".into(), "last".into()),
            ],
            Signal::Logs,
        );
        assert_eq!(d.unwrap().headers["x-team"], "last");
    }

    #[test]
    fn retryable_statuses() {
        let err = |code: u16| ExportError::HttpStatus {
            status: reqwest::StatusCode::from_u16(code).unwrap(),
            retry_after: None,
        };
        for code in [429, 502, 503, 504] {
            assert!(err(code).is_retryable(), "{code}");
        }
        for code in [400, 401, 404, 500] {
            assert!(!err(code).is_retryable(), "{code}");
        }
    }
}
