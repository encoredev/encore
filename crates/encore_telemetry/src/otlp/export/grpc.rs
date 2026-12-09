//! OTLP/gRPC destination.

use std::time::Duration;

use async_trait::async_trait;
use prost::Message;
use tonic::codegen::http::{Uri, uri::Scheme};
use tonic::metadata::{Ascii, MetadataKey, MetadataValue};
use tonic::transport::{Channel, Endpoint};
use tower::ServiceExt;

use super::auth::{Authorizer, RequestAuth, RequestContext, endpoint_url, static_headers};
use super::{Destination, DestinationConfigError, ExportError, OtlpBatch, tls};
use crate::otlp::collector::logs::v1::logs_service_client::LogsServiceClient;
use crate::otlp::collector::metrics::v1::metrics_service_client::MetricsServiceClient;
use crate::otlp::collector::trace::v1::trace_service_client::TraceServiceClient;

/// Sends every signal to one endpoint over one connection, reconnecting
/// after a failure.
pub struct OtlpGrpcDestination {
    endpoint: Endpoint,
    url: Option<reqwest::Url>,
    auth: Authorizer,
    /// `Some` for `https` endpoints.
    tls: Option<tls::GrpcConnector>,
    headers: Vec<(MetadataKey<Ascii>, MetadataValue<Ascii>)>,
    channel: tokio::sync::Mutex<Option<Channel>>,
}

struct Prepared {
    ep: Endpoint,
    url: Option<reqwest::Url>,
    auth: Authorizer,
    headers: Vec<(MetadataKey<Ascii>, MetadataValue<Ascii>)>,
}
fn prepare(
    endpoint: &str,
    headers: impl IntoIterator<Item = (String, String)>,
    auth: Option<RequestAuth>,
) -> Result<Prepared, DestinationConfigError> {
    let uri = if endpoint.contains("://") {
        endpoint.to_string()
    } else {
        format!("https://{endpoint}")
    };
    let invalid = |err: &dyn std::fmt::Display| DestinationConfigError::Endpoint {
        endpoint: endpoint.to_string(),
        reason: err.to_string(),
    };
    let url = auth
        .as_ref()
        .map(|_| endpoint_url(&uri, true))
        .transpose()?;
    let map = static_headers(headers)?;
    let auth = match &url {
        Some(url) => Authorizer::new(auth, url, &map, true)?,
        None => Authorizer::None,
    };
    let ep = Endpoint::from_shared(uri).map_err(|err| invalid(&err))?;
    let headers = map
        .iter()
        .map(|(k, v)| {
            let key = k
                .as_str()
                .parse::<MetadataKey<Ascii>>()
                .map_err(|_| DestinationConfigError::Header(k.to_string()))?;
            let mut value = v
                .to_str()
                .map_err(|_| DestinationConfigError::Header(k.to_string()))?
                .parse::<MetadataValue<Ascii>>()
                .map_err(|_| DestinationConfigError::Header(k.to_string()))?;
            value.set_sensitive(true);
            Ok((key, value))
        })
        .collect::<Result<_, _>>()?;
    Ok(Prepared {
        ep,
        url,
        auth,
        headers,
    })
}
#[cfg(feature = "runtime-config")]
pub(super) fn validate_config(
    endpoint: &str,
    headers: impl IntoIterator<Item = (String, String)>,
    auth: Option<RequestAuth>,
) -> Result<(), DestinationConfigError> {
    prepare(endpoint, headers, auth).map(|_| ())
}

impl OtlpGrpcDestination {
    /// `endpoint` is `http(s)://host:port`; without a scheme, `https`.
    pub fn new(
        endpoint: &str,
        headers: impl IntoIterator<Item = (String, String)>,
    ) -> Result<Self, DestinationConfigError> {
        Self::new_with_auth(endpoint, headers, None)
    }

    #[cfg(feature = "runtime-config")]
    #[allow(deprecated)]
    pub(super) fn from_proto(
        config: &encore_runtimecfg::pb::OtlpGrpc,
    ) -> Result<Self, super::proto::ProtoError> {
        Self::new_with_auth(
            &config.endpoint,
            super::proto::resolve_headers(&config.headers, &config.public_headers)?,
            super::proto::resolve_auth(config.auth.as_ref())?,
        )
        .map_err(Into::into)
    }

    /// Builds a destination with explicit request auth; SigV4 requires HTTP.
    pub fn new_with_auth(
        endpoint: &str,
        headers: impl IntoIterator<Item = (String, String)>,
        auth: Option<RequestAuth>,
    ) -> Result<Self, DestinationConfigError> {
        let Prepared {
            ep,
            url,
            auth,
            headers,
        } = prepare(endpoint, headers, auth)?;
        let invalid = |err: &dyn std::fmt::Display| DestinationConfigError::Endpoint {
            endpoint: endpoint.to_string(),
            reason: err.to_string(),
        };
        let (ep, tls) = if ep.uri().scheme_str() == Some("https") {
            let origin = ep.uri().clone();
            let mut parts = origin.clone().into_parts();
            parts.scheme = Some(Scheme::HTTP);
            // The custom connector owns TLS; Tonic must not require its own.
            let ep =
                Endpoint::from(Uri::from_parts(parts).map_err(|err| invalid(&err))?).origin(origin);
            (
                ep,
                Some(tls::grpc_connector().map_err(|err| invalid(&err))?),
            )
        } else {
            (ep, None)
        };
        Ok(OtlpGrpcDestination {
            endpoint: ep,
            url,
            auth,
            tls,
            headers,
            channel: tokio::sync::Mutex::new(None),
        })
    }

    async fn channel(&self) -> Result<Channel, tonic::transport::Error> {
        let mut guard = self.channel.lock().await;
        if let Some(channel) = guard.as_ref() {
            return Ok(channel.clone());
        }
        let channel = match &self.tls {
            Some(connector) => {
                let connector = connector.clone().map_request(|uri: Uri| {
                    let mut parts = uri.into_parts();
                    parts.scheme = Some(Scheme::HTTPS);
                    Uri::from_parts(parts).expect("the endpoint URI accepts the HTTPS scheme")
                });
                self.endpoint.connect_with_connector(connector).await?
            }
            None => self.endpoint.connect().await?,
        };
        *guard = Some(channel.clone());
        Ok(channel)
    }

    fn accepts_explicit_bearer(&self) -> bool {
        self.tls.is_some()
            || self.endpoint.uri().host().is_some_and(|host| {
                host.trim_start_matches('[')
                    .trim_end_matches(']')
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
            })
    }

    async fn request<T>(
        &self,
        message: T,
        bearer: Option<&MetadataValue<Ascii>>,
    ) -> Result<tonic::Request<T>, ExportError> {
        let mut request = tonic::Request::new(message);
        for (key, value) in &self.headers {
            request.metadata_mut().insert(key.clone(), value.clone());
        }
        if let Some(value) = bearer {
            if !self.accepts_explicit_bearer() {
                return Err(super::AuthError::Permanent.into());
            }
            let mut value = value.clone();
            value.set_sensitive(true);
            request.metadata_mut().insert("authorization", value);
            return Ok(request);
        }
        let Some(url) = &self.url else {
            return Ok(request);
        };
        let headers = self
            .auth
            .authorize(RequestContext {
                method: "POST",
                url,
                headers: &request.metadata().clone().into_headers(),
                body: &[],
            })
            .await?;
        for (key, value) in headers.iter() {
            let key = key
                .as_str()
                .parse::<MetadataKey<Ascii>>()
                .map_err(|_| super::AuthError::Permanent)?;
            let mut value = MetadataValue::<Ascii>::try_from(value.as_bytes())
                .map_err(|_| super::AuthError::Permanent)?;
            value.set_sensitive(true);
            request.metadata_mut().insert(key, value);
        }
        Ok(request)
    }

    async fn send(
        &self,
        batch: &mut OtlpBatch,
        loss: &mut super::ExportLoss,
        bearer: Option<&MetadataValue<Ascii>>,
    ) -> Result<(), ExportError> {
        let channel = self.channel().await?;
        if !batch.traces.resource_spans.is_empty() {
            let req = self.request(batch.traces.clone(), bearer).await?;
            let response = TraceServiceClient::new(channel.clone())
                .export(req)
                .await?
                .into_inner();
            if let Some(partial) = response.partial_success {
                loss.spans += super::rejected(partial.rejected_spans, batch.spans());
            }
            batch.traces.resource_spans.clear();
        }
        if !batch.logs.resource_logs.is_empty() {
            let req = self.request(batch.logs.clone(), bearer).await?;
            let response = LogsServiceClient::new(channel.clone())
                .export(req)
                .await?
                .into_inner();
            if let Some(partial) = response.partial_success {
                loss.log_records +=
                    super::rejected(partial.rejected_log_records, batch.log_records());
            }
            batch.logs.resource_logs.clear();
        }
        if !batch.metrics.resource_metrics.is_empty() {
            let req = self.request(batch.metrics.clone(), bearer).await?;
            let response = MetricsServiceClient::new(channel)
                .export(req)
                .await?
                .into_inner();
            if let Some(partial) = response.partial_success {
                loss.data_points +=
                    super::rejected(partial.rejected_data_points, batch.data_points());
            }
            batch.metrics.resource_metrics.clear();
        }
        Ok(())
    }
}

#[async_trait]
impl Destination for OtlpGrpcDestination {
    fn name(&self) -> &str {
        "otlp-grpc"
    }

    async fn export(&self, batch: &mut OtlpBatch) -> Result<(), ExportError> {
        self.export_with_loss(batch, &mut super::ExportLoss::default())
            .await
    }

    async fn export_with_loss(
        &self,
        batch: &mut OtlpBatch,
        loss: &mut super::ExportLoss,
    ) -> Result<(), ExportError> {
        self.send_and_reconnect(batch, loss, None).await
    }
}

impl OtlpGrpcDestination {
    /// Sends one batch with an explicit authorization value to an HTTPS or numeric loopback endpoint.
    /// The credential applies only to this call, never to the shared channel.
    pub async fn export_with_bearer(
        &self,
        batch: &mut OtlpBatch,
        loss: &mut super::ExportLoss,
        bearer: &MetadataValue<Ascii>,
    ) -> Result<(), ExportError> {
        if !self.accepts_explicit_bearer() {
            return Err(super::AuthError::Permanent.into());
        }
        self.send_and_reconnect(batch, loss, Some(bearer)).await
    }

    async fn send_and_reconnect(
        &self,
        batch: &mut OtlpBatch,
        loss: &mut super::ExportLoss,
        bearer: Option<&MetadataValue<Ascii>>,
    ) -> Result<(), ExportError> {
        let result = self.send(batch, loss, bearer).await;
        if result.is_err() {
            // Reconnect on the next attempt.
            *self.channel.lock().await = None;
        }
        result
    }
}

/// `google.rpc.Status`, the encoding of gRPC status details.
#[derive(Clone, PartialEq, Message)]
struct RpcStatus {
    #[prost(int32, tag = "1")]
    code: i32,
    #[prost(string, tag = "2")]
    message: String,
    #[prost(message, repeated, tag = "3")]
    details: Vec<prost_types::Any>,
}

/// `google.rpc.RetryInfo`.
#[derive(Clone, PartialEq, Message)]
struct RetryInfo {
    #[prost(message, optional, tag = "1")]
    retry_delay: Option<prost_types::Duration>,
}

const RETRY_INFO: &str = "type.googleapis.com/google.rpc.RetryInfo";

/// A status with `code` and `message` asking clients, through `RetryInfo`,
/// to retry after `delay`.
pub fn retry_status(code: tonic::Code, message: &str, delay: Duration) -> tonic::Status {
    let info = RetryInfo {
        retry_delay: delay.try_into().ok(),
    };
    let details = RpcStatus {
        code: code as i32,
        message: message.into(),
        details: vec![prost_types::Any {
            type_url: RETRY_INFO.into(),
            value: info.encode_to_vec(),
        }],
    };
    tonic::Status::with_details(code, message, details.encode_to_vec().into())
}

/// The delay a `RetryInfo` among `status`'s details asks for.
pub(super) fn retry_delay(status: &tonic::Status) -> Option<Duration> {
    let details = RpcStatus::decode(status.details()).ok()?;
    let info = details.details.iter().find(|d| d.type_url == RETRY_INFO)?;
    let delay = RetryInfo::decode(&info.value[..]).ok()?.retry_delay?;
    Duration::try_from(delay).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::otlp::collector::{logs::v1 as logs, metrics::v1 as metrics, trace::v1 as traces};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Receiver(Arc<Mutex<Vec<tonic::metadata::MetadataMap>>>);

    macro_rules! receiver {
        ($service:path, $request:ty, $response:ty) => {
            #[tonic::async_trait]
            impl $service for Receiver {
                async fn export(
                    &self,
                    request: tonic::Request<$request>,
                ) -> Result<tonic::Response<$response>, tonic::Status> {
                    self.0.lock().unwrap().push(request.metadata().clone());
                    Ok(tonic::Response::new(<$response>::default()))
                }
            }
        };
    }
    receiver!(
        traces::trace_service_server::TraceService,
        traces::ExportTraceServiceRequest,
        traces::ExportTraceServiceResponse
    );
    receiver!(
        logs::logs_service_server::LogsService,
        logs::ExportLogsServiceRequest,
        logs::ExportLogsServiceResponse
    );
    receiver!(
        metrics::metrics_service_server::MetricsService,
        metrics::ExportMetricsServiceRequest,
        metrics::ExportMetricsServiceResponse
    );

    #[tokio::test]
    async fn legacy_http_headers_reach_receiver() {
        if !super::super::test_support::subprocess(
            "otlp::export::grpc::tests::legacy_http_headers_reach_receiver",
            "legacy-grpc",
            &[
                ("ENCORE_OTLP_LEGACY_KEY", "environment-secret"),
                ("ENCORE_OTLP_LEGACY_EMPTY", ""),
                ("ENCORE_OTLP_LEGACY_SPACES", "   "),
            ],
        ) {
            return;
        }
        let receiver = Receiver::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = format!("http://{}", listener.local_addr().unwrap());
        let server = tonic::transport::Server::builder()
            .add_service(traces::trace_service_server::TraceServiceServer::new(
                receiver.clone(),
            ))
            .add_service(logs::logs_service_server::LogsServiceServer::new(
                receiver.clone(),
            ))
            .add_service(metrics::metrics_service_server::MetricsServiceServer::new(
                receiver.clone(),
            ))
            .serve_with_incoming(futures_util::stream::unfold(
                listener,
                |listener| async move {
                    Some((listener.accept().await.map(|(stream, _)| stream), listener))
                },
            ));
        let task = tokio::spawn(server);
        for config in super::super::test_support::legacy_configs(true) {
            // Both original endpoint messages have the same wire layout.
            let mut config =
                encore_runtimecfg::pb::OtlpGrpc::decode(config.encode_to_vec().as_slice()).unwrap();
            config.endpoint = local.clone();
            let destination = OtlpGrpcDestination::from_proto(&config).unwrap();
            let request = destination.request((), None).await.unwrap();
            assert!(request.metadata().get("x-key").unwrap().is_sensitive());
            assert!(request.metadata().get("x-env").unwrap().is_sensitive());
            let mut batch = OtlpBatch::default();
            batch.traces.resource_spans.push(Default::default());
            batch.logs.resource_logs.push(Default::default());
            batch.metrics.resource_metrics.push(Default::default());
            destination.export(&mut batch).await.unwrap();
        }
        for destination in [
            OtlpGrpcDestination::new(
                &local,
                [
                    ("x-key".into(), "literal-secret".into()),
                    ("x-env".into(), "environment-secret".into()),
                ],
            )
            .unwrap(),
            OtlpGrpcDestination::new_with_auth(
                &local,
                [
                    ("x-key".into(), "literal-secret".into()),
                    ("x-env".into(), "environment-secret".into()),
                    ("x-encore-test".into(), "legacy".into()),
                ],
                None,
            )
            .unwrap(),
        ] {
            let mut batch = OtlpBatch::default();
            batch.logs.resource_logs.push(Default::default());
            destination.export(&mut batch).await.unwrap();
        }
        {
            let requests = receiver.0.lock().unwrap();
            assert_eq!(requests.len(), 11);
            assert_eq!(requests[10].get("x-encore-test").unwrap(), "legacy");
            for headers in requests.iter() {
                assert_eq!(headers.get("x-key").unwrap(), "literal-secret");
                assert_eq!(headers.get("x-env").unwrap(), "environment-secret");
            }
        }
        receiver.0.lock().unwrap().clear();
        for config in super::super::test_support::legacy_blank_configs(true) {
            let mut config =
                encore_runtimecfg::pb::OtlpGrpc::decode(config.encode_to_vec().as_slice()).unwrap();
            config.endpoint = local.clone();
            let destination = OtlpGrpcDestination::from_proto(&config).unwrap();
            let request = destination.request((), None).await.unwrap();
            assert_eq!(request.metadata().get("x-empty").unwrap(), "");
            assert_eq!(request.metadata().get("x-spaces").unwrap(), "   ");
            assert!(request.metadata().get("x-empty").unwrap().is_sensitive());
            let mut batch = OtlpBatch::default();
            batch.logs.resource_logs.push(Default::default());
            destination.export(&mut batch).await.unwrap();
        }
        {
            let requests = receiver.0.lock().unwrap();
            assert_eq!(requests.len(), 5);
            for headers in requests.iter() {
                assert_eq!(headers.get("x-empty").unwrap(), "");
                assert_eq!(
                    headers.get("x-spaces").unwrap().to_str().unwrap().trim(),
                    ""
                );
            }
        }
        receiver.0.lock().unwrap().clear();
        for config in super::super::test_support::legacy_auth_configs(true) {
            let config =
                encore_runtimecfg::pb::OtlpGrpc::decode(config.encode_to_vec().as_slice()).unwrap();
            let mut destination = OtlpGrpcDestination::from_proto(&config).unwrap();
            destination.endpoint = Endpoint::from_shared(local.clone()).unwrap();
            destination.tls = None;
            let mut batch = OtlpBatch::default();
            batch.logs.resource_logs.push(Default::default());
            destination.export(&mut batch).await.unwrap();
            let mut insecure = config;
            insecure.endpoint = local.clone();
            assert!(OtlpGrpcDestination::from_proto(&insecure).is_err());
        }
        let requests = receiver.0.lock().unwrap();
        assert_eq!(requests.len(), 3);
        for headers in requests.iter() {
            assert_eq!(headers.get("authorization").unwrap(), "environment-secret");
        }
        task.abort();
    }

    #[tokio::test]
    async fn https_exports_every_signal_with_authorization() {
        if !super::super::test_support::subprocess(
            "otlp::export::grpc::tests::https_exports_every_signal_with_authorization",
            "https-grpc-headers",
            &[("ENCORE_OTLP_GRPC_TLS_KEY", "grpc-env-secret")],
        ) {
            return;
        }
        https_export(true).await;
    }

    #[tokio::test]
    async fn https_rejects_an_untrusted_certificate() {
        https_export(false).await;
    }

    async fn https_export(trusted: bool) {
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut server_config = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.cert.der().clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(cert.signing_key.serialize_der().into()),
            )
            .unwrap();
        server_config.alpn_protocols = vec![b"h2".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("https://{}", listener.local_addr().unwrap());
        let incoming =
            futures_util::stream::unfold((listener, acceptor), |(listener, acceptor)| async move {
                let stream = match listener.accept().await {
                    Ok((stream, _)) => acceptor.accept(stream).await,
                    Err(err) => Err(err),
                };
                Some((stream, (listener, acceptor)))
            });
        let receiver = Receiver::default();
        let uris = Arc::new(Mutex::new(Vec::new()));
        let received_uris = uris.clone();
        let server = tonic::transport::Server::builder()
            .layer(tower::ServiceBuilder::new().map_request(
                move |request: tonic::codegen::http::Request<tonic::body::Body>| {
                    received_uris.lock().unwrap().push(request.uri().clone());
                    request
                },
            ))
            .add_service(traces::trace_service_server::TraceServiceServer::new(
                receiver.clone(),
            ))
            .add_service(logs::logs_service_server::LogsServiceServer::new(
                receiver.clone(),
            ))
            .add_service(metrics::metrics_service_server::MetricsServiceServer::new(
                receiver.clone(),
            ))
            .serve_with_incoming(incoming);
        let task = tokio::spawn(server);
        use encore_runtimecfg::pb;
        let mut auth = super::super::test_support::header_map_auth();
        if trusted {
            let Some(pb::request_auth::Method::Header(h)) = &mut auth.method else {
                panic!("missing auth map")
            };
            h.headers.insert(
                "x-api-key".into(),
                pb::SecretData {
                    source: Some(pb::secret_data::Source::Env(
                        "ENCORE_OTLP_GRPC_TLS_KEY".into(),
                    )),
                    ..Default::default()
                },
            );
        }
        let config = pb::OtlpGrpc {
            endpoint: endpoint.clone(),
            public_headers: [
                ("x-dataset".into(), "grpc-dataset".into()),
                ("x-team".into(), "$env-is-literal".into()),
            ]
            .into(),
            auth: Some(auth),
            ..Default::default()
        };
        let mut destination = OtlpGrpcDestination::from_proto(&config).unwrap();
        let metadata = destination
            .request((), None)
            .await
            .unwrap()
            .metadata()
            .clone();
        for key in ["authorization", "x-api-key"] {
            assert!(metadata.get(key).unwrap().is_sensitive());
        }
        assert!(!format!("{metadata:?}").contains("second-secret"));
        assert!(!format!("{metadata:?}").contains("grpc-env-secret"));
        let mut roots = rustls::RootCertStore::empty();
        if trusted {
            roots.add(cert.cert.der().clone()).unwrap();
        }
        let client_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        // Add trust without replacing the production endpoint or channel.
        destination.tls = Some(
            hyper_rustls::HttpsConnectorBuilder::new()
                .with_tls_config(client_config)
                .https_only()
                .enable_http2()
                .build(),
        );
        let mut batch = OtlpBatch::default();
        batch.traces.resource_spans.push(Default::default());
        batch.logs.resource_logs.push(Default::default());
        batch.metrics.resource_metrics.push(Default::default());
        let result =
            tokio::time::timeout(Duration::from_secs(5), destination.export(&mut batch)).await;
        task.abort();
        let result = result.expect("TLS export timed out");
        if !trusted {
            let error = result.expect_err("an untrusted certificate must be rejected");
            assert!(matches!(error, ExportError::GrpcTransport(_)), "{error:?}");
            assert!(receiver.0.lock().unwrap().is_empty());
            assert!(!batch.traces.resource_spans.is_empty());
            return;
        }
        result.unwrap_or_else(|err| panic!("TLS export failed: {err:?}"));
        assert!(batch.traces.resource_spans.is_empty());
        assert!(batch.logs.resource_logs.is_empty());
        assert!(batch.metrics.resource_metrics.is_empty());
        let uris = uris.lock().unwrap();
        assert_eq!(uris.len(), 3);
        for uri in uris.iter() {
            assert_eq!(uri.scheme_str(), Some("https"));
            assert_eq!(
                uri.authority().unwrap().as_str(),
                endpoint.trim_start_matches("https://")
            );
        }
        let received = receiver.0.lock().unwrap();
        assert_eq!(received.len(), 3);
        for headers in received.iter() {
            assert_eq!(
                headers.get("authorization").unwrap(),
                "Basic complete-secret"
            );
            assert_eq!(headers.get("x-api-key").unwrap(), "grpc-env-secret");
            assert_eq!(headers.get("x-dataset").unwrap(), "grpc-dataset");
            assert_eq!(headers.get("x-team").unwrap(), "$env-is-literal");
        }
    }

    #[tokio::test]
    async fn header_and_google_auth_reach_every_rpc_and_refresh() {
        for google in [false, true] {
            let receiver = Receiver::default();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let local = format!("http://{}", listener.local_addr().unwrap());
            let incoming =
                tonic::transport::server::TcpIncoming::from(listener).with_nodelay(Some(true));
            let server = tonic::transport::Server::builder()
                .add_service(traces::trace_service_server::TraceServiceServer::new(
                    receiver.clone(),
                ))
                .add_service(logs::logs_service_server::LogsServiceServer::new(
                    receiver.clone(),
                ))
                .add_service(metrics::metrics_service_server::MetricsServiceServer::new(
                    receiver.clone(),
                ))
                .serve_with_incoming(incoming);
            let task = tokio::spawn(server);
            let auth = if google {
                RequestAuth::GoogleAccessToken
            } else {
                RequestAuth::Header {
                    name: "authorization".into(),
                    value: "Basic complete-secret".into(),
                }
            };
            let mut d = OtlpGrpcDestination::new_with_auth(
                "https://telemetry.googleapis.com",
                [("x-team".into(), "routing".into())],
                Some(auth),
            )
            .unwrap();
            let now = Arc::new(AtomicU64::new(1_440_938_160));
            let calls = Arc::new(AtomicUsize::new(0));
            if google {
                let clock = {
                    let now = now.clone();
                    Arc::new(move || {
                        std::time::SystemTime::UNIX_EPOCH
                            + Duration::from_secs(now.load(Ordering::SeqCst))
                    })
                };
                d.auth = super::super::auth::fake_authorizer(false, clock, calls.clone());
            }
            // Production validation remains bound to HTTPS Google telemetry.
            d.endpoint = Endpoint::from_shared(local.clone()).unwrap();
            d.url = Some(reqwest::Url::parse(&local).unwrap());
            d.tls = None;
            let request = d.request((), None).await.unwrap();
            assert!(
                request
                    .metadata()
                    .get("authorization")
                    .unwrap()
                    .is_sensitive()
            );
            assert!(!format!("{:?}", request.metadata()).contains("complete-secret"));
            for advance in [0, 1, 50] {
                now.fetch_add(advance, Ordering::SeqCst);
                let mut batch = OtlpBatch::default();
                batch.traces.resource_spans.push(Default::default());
                batch.logs.resource_logs.push(Default::default());
                batch.metrics.resource_metrics.push(Default::default());
                d.export(&mut batch).await.unwrap();
            }
            let received = receiver.0.lock().unwrap();
            assert_eq!(received.len(), 9);
            for (i, headers) in received.iter().enumerate() {
                assert_eq!(headers.get("x-team").unwrap(), "routing");
                let expected = if google {
                    if i < 6 {
                        "Bearer token-1"
                    } else {
                        "Bearer token-2"
                    }
                } else {
                    "Basic complete-secret"
                };
                assert_eq!(headers.get("authorization").unwrap(), expected);
            }
            assert_eq!(calls.load(Ordering::SeqCst), if google { 2 } else { 0 });
            task.abort();
        }
    }

    #[test]
    fn review_noauth_preserves_tonic_uri_acceptance() {
        let uri = "http://collector:otlp";
        assert!(Endpoint::from_shared(uri.to_string()).is_ok());
        assert!(OtlpGrpcDestination::new(uri, []).is_ok());
    }

    fn status(code: tonic::Code, delay: Option<prost_types::Duration>) -> tonic::Status {
        let info = RetryInfo { retry_delay: delay };
        let details = RpcStatus {
            code: code as i32,
            message: "busy".into(),
            details: vec![prost_types::Any {
                type_url: RETRY_INFO.into(),
                value: info.encode_to_vec(),
            }],
        };
        tonic::Status::with_details(code, "busy", details.encode_to_vec().into())
    }

    #[test]
    fn retry_info_gives_the_delay() {
        let delay = prost_types::Duration {
            seconds: 2,
            nanos: 500_000_000,
        };
        let s = status(tonic::Code::ResourceExhausted, Some(delay));
        assert_eq!(retry_delay(&s), Some(Duration::from_millis(2500)));
        let built = retry_status(tonic::Code::Unavailable, "busy", Duration::from_secs(1));
        assert_eq!(retry_delay(&built), Some(Duration::from_secs(1)));
        let err = ExportError::Grpc(s);
        assert!(err.is_retryable());
        assert_eq!(err.retry_after(), Some(Duration::from_millis(2500)));
    }

    #[test]
    fn resource_exhausted_without_retry_info_is_final() {
        let err = ExportError::Grpc(tonic::Status::resource_exhausted("full"));
        assert!(!err.is_retryable());
        assert!(ExportError::Grpc(tonic::Status::unavailable("down")).is_retryable());
        assert!(!ExportError::Grpc(tonic::Status::invalid_argument("bad")).is_retryable());
    }
}
