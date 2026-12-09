//! OTLP/HTTP protobuf, sharing gRPC's authenticated admission and ingest pipeline.

use super::*;
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, FromRequest, Request, State},
    response::{IntoResponse, Response},
    routing::post,
};
use http::{StatusCode, header};
use std::io::Read;

const PROTOBUF: &str = "application/x-protobuf";
const MAX_MESSAGE: usize = 4 * 1024 * 1024;
pub(super) const TRACE_PATH: &str = "/v1/traces";
pub(super) const LOGS_PATH: &str = "/v1/logs";

pub(super) fn routes(service: Arc<OtlpGrpcService>) -> Router {
    Router::new()
        .route(TRACE_PATH, post(traces))
        .route(LOGS_PATH, post(logs))
        .route(
            "/v1/{*signal}",
            axum::routing::any(|| async { StatusCode::NOT_FOUND }),
        )
        .layer(DefaultBodyLimit::max(MAX_MESSAGE))
        .with_state(service)
}

async fn traces(State(service): State<Arc<OtlpGrpcService>>, request: Request) -> Response {
    match decode(request).await {
        Ok(request) => reply(TraceService::export(&*service, request).await),
        Err(error) => error.into_response(),
    }
}

async fn logs(State(service): State<Arc<OtlpGrpcService>>, request: Request) -> Response {
    match decode(request).await {
        Ok(request) => reply(LogsService::export(&*service, request).await),
        Err(error) => error.into_response(),
    }
}

struct DecodeError(StatusCode, tonic::Code, &'static str);

impl DecodeError {
    fn invalid(message: &'static str) -> Self {
        Self(
            StatusCode::BAD_REQUEST,
            tonic::Code::InvalidArgument,
            message,
        )
    }

    fn unsupported(message: &'static str) -> Self {
        Self(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            tonic::Code::InvalidArgument,
            message,
        )
    }

    fn too_large() -> Self {
        Self(
            StatusCode::PAYLOAD_TOO_LARGE,
            tonic::Code::ResourceExhausted,
            "body exceeds limit",
        )
    }
}

impl IntoResponse for DecodeError {
    fn into_response(self) -> Response {
        failure(self.0, self.1, self.2)
    }
}

async fn decode<T: Message + Default>(
    mut request: Request,
) -> Result<tonic::Request<T>, DecodeError> {
    let Some(admission) = request.extensions_mut().remove::<VerifiedAdmission>() else {
        return Err(DecodeError(
            StatusCode::UNAUTHORIZED,
            tonic::Code::Unauthenticated,
            "missing admission",
        ));
    };
    let media_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(str::trim);
    if !media_type.is_some_and(|v| v.eq_ignore_ascii_case(PROTOBUF)) {
        return Err(DecodeError::unsupported("expected application/x-protobuf"));
    }
    let mut encodings = request.headers().get_all(header::CONTENT_ENCODING).iter();
    let gzip = match (encodings.next(), encodings.next()) {
        (None, None) => false,
        (Some(encoding), None) if encoding.as_bytes().eq_ignore_ascii_case(b"identity") => false,
        (Some(encoding), None) if encoding.as_bytes().eq_ignore_ascii_case(b"gzip") => true,
        _ => {
            return Err(DecodeError::unsupported(
                "expected identity or gzip encoding",
            ));
        }
    };
    let body = Bytes::from_request(request, &())
        .await
        .map_err(|rejection| {
            if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                DecodeError::too_large()
            } else {
                DecodeError::invalid("cannot read body")
            }
        })?;
    let message = if gzip {
        let mut bytes = Vec::new();
        flate2::read::MultiGzDecoder::new(&body[..])
            .take((MAX_MESSAGE + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| DecodeError::invalid("invalid gzip body"))?;
        if bytes.len() > MAX_MESSAGE {
            return Err(DecodeError::too_large());
        }
        T::decode(bytes.as_slice())
    } else {
        T::decode(body)
    }
    .map_err(|_| DecodeError::invalid("invalid protobuf body"))?;

    let mut request = tonic::Request::new(message);
    request.extensions_mut().insert(admission);
    Ok(request)
}

fn reply<T: Message>(result: Result<tonic::Response<T>, tonic::Status>) -> Response {
    match result {
        Ok(response) => protobuf(StatusCode::OK, response.into_inner()),
        Err(status) => error(status),
    }
}

fn protobuf(status: StatusCode, message: impl Message) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, PROTOBUF)],
        message.encode_to_vec(),
    )
        .into_response()
}

// The code and message fields of google.rpc.Status.
#[derive(Message)]
struct ErrorBody {
    #[prost(int32, tag = "1")]
    code: i32,
    #[prost(string, tag = "2")]
    message: String,
}

fn failure(http: StatusCode, code: tonic::Code, message: &str) -> Response {
    protobuf(
        http,
        ErrorBody {
            code: code as i32,
            message: message.into(),
        },
    )
}

pub(super) fn error(status: tonic::Status) -> Response {
    use tonic::Code;
    let http = match status.code() {
        Code::Unauthenticated => StatusCode::UNAUTHORIZED,
        Code::PermissionDenied => StatusCode::FORBIDDEN,
        Code::Unavailable | Code::DeadlineExceeded => StatusCode::SERVICE_UNAVAILABLE,
        Code::ResourceExhausted if !status.details().is_empty() => StatusCode::TOO_MANY_REQUESTS,
        Code::ResourceExhausted => StatusCode::PAYLOAD_TOO_LARGE,
        Code::InvalidArgument | Code::AlreadyExists | Code::FailedPrecondition => {
            StatusCode::BAD_REQUEST
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let mut response = failure(http, status.code(), status.message());
    if matches!(
        http,
        StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS
    ) {
        let delay = encore_telemetry::otlp::export::ExportError::Grpc(status).retry_after();
        let seconds = delay.map_or(1, |d| {
            d.as_secs().saturating_add(u64::from(d.subsec_nanos() != 0))
        });
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, header::HeaderValue::from(seconds));
    }
    response
}
