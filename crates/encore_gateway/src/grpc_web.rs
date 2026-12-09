//! gRPC-Web for the gRPC APIs a gateway exposes (ADR 0011), as a browser
//! calls them: pingora's bridge, a downstream module, turns a gRPC-Web call
//! into gRPC and the answer back.
//!
//! The bridge rewrites the request's head before `request_filter` runs, so
//! routing, CSRF and the Middleware see a gRPC call. Its framing is gRPC's
//! already. On the way back it renames the content type and writes the
//! trailers as gRPC-Web's final frame. A call that may have come over
//! HTTP/1.1 goes on over HTTP/2, which gRPC's trailers need ([`bridged`]),
//! with the `te: trailers` gRPC servers may require ([`upstream_request`]).
//!
//! Only binary gRPC-Web (`application/grpc-web`, `+proto`) is bridged, not
//! `application/grpc-web-text`.

use pingora::http::RequestHeader;
use pingora::modules::http::HttpModules;
use pingora::modules::http::compression::ResponseCompressionBuilder;
use pingora::modules::http::grpc_web::{GrpcWeb, GrpcWebBridge};
use pingora::protocols::http::bridge::grpc_web::GrpcWebCtx;
use pingora::proxy::Session;

/// A gateway's downstream modules: pingora's default, disabled response
/// compression, and the bridge.
pub(crate) fn modules(modules: &mut HttpModules) {
    modules.add_module(ResponseCompressionBuilder::enable(0));
    modules.add_module(Box::new(GrpcWeb));
}

/// Lets the bridge translate `session`'s request, if it is gRPC-Web. Called
/// from `early_request_filter`, before the bridge sees the request.
pub(crate) fn enable(session: &mut Session) {
    if let Some(bridge) = session.downstream_modules_ctx.get_mut::<GrpcWebBridge>() {
        bridge.init();
    }
}

/// Whether `session`'s request is a gRPC-Web call the bridge translates,
/// which must go on over HTTP/2 however it came.
pub(crate) fn bridged(session: &Session) -> bool {
    session
        .downstream_modules_ctx
        .get::<GrpcWebBridge>()
        .is_some_and(|bridge| {
            matches!(
                **bridge,
                GrpcWebCtx::Upgrade | GrpcWebCtx::Trailers | GrpcWebCtx::Done
            )
        })
}

/// Puts back the `te: trailers` the bridge set on a bridged call, which
/// pingora strips, as a hop-by-hop header, from a request that came over
/// HTTP/1.1 before it is sent on. gRPC servers built on gRPC's C core
/// (grpcio, and gRPC for Ruby and C#) refuse a call without it.
pub(crate) fn upstream_request(
    session: &Session,
    upstream: &mut RequestHeader,
) -> pingora::Result<()> {
    if bridged(session) {
        upstream.insert_header(http::header::TE, "trailers")?;
    }
    Ok(())
}
