//! Calls of each kind, as an app makes them: what the generated clients
//! must keep compiling. Never run.

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use encore::clients::Stream;

use crate::encore_gen::clients::catalog;

/// Makes a call of each kind.
///
/// # Errors
///
/// The first call that fails, as the service answered it.
pub async fn calls() -> Result<(), encore::Error> {
    // An HTTP API: required arguments are the function's, optional ones the
    // call's methods, as are its own timeout and headers.
    let user = catalog::openapi::get_user(42).await?;
    let users = catalog::openapi::list_users()
        .limit(10)
        .status(catalog::openapi::Status::Active)
        .tags(vec!["a".to_string()])
        .timeout(Duration::from_secs(2))
        .header("x-tenant", "a")
        .await?;
    let created = catalog::openapi::create_user(catalog::openapi::CreateUserRequest {
        name: user.name,
        email: None,
        status: None,
    })
    .await?;
    catalog::openapi::delete_user(created.id).await?;
    let avatar = catalog::openapi::get_avatar(created.id).await?;
    catalog::openapi::upload_avatar(created.id, avatar).await?;

    // A failed call's code, to answer something else.
    let found = match catalog::openapi::get_user(created.id).await {
        Ok(user) => Some(user),
        Err(err) if err.code == encore::ErrCode::NotFound => None,
        Err(err) => return Err(err.into()),
    };

    // A client with settings of its own, kept.
    let mock = catalog::openapi::Client::new()
        .base_url("http://localhost:4000")
        .timeout(Duration::from_secs(1))
        .header("x-tenant", "a");
    let results = mock.search("q").await?;

    // A GraphQL API.
    let me = catalog::storefront::me().await?;
    let named = catalog::storefront::users()
        .filter(catalog::storefront::UserFilter::default())
        .first(10)
        .await?;
    let role =
        catalog::storefront::set_role(me.me.id.clone(), catalog::storefront::Role::Admin).await?;
    let _raw: encore::clients::generated::serde_json::Value =
        catalog::storefront::execute("query Me { me { id } }").await?;

    // A gRPC API: a module per service, a function per RPC.
    let request = catalog::grpc::GetProductRequest::default();
    let product = catalog::grpc::product_service::get_product(request).await?;
    let mut updates = catalog::grpc::product_service::watch_products(
        catalog::grpc::WatchProductsRequest::default(),
    )
    .await?;
    while let Some(update) = updates.message().await? {
        drop(update);
    }
    let uploaded =
        catalog::grpc::product_service::upload_products(One(Some(product.clone()))).await?;
    let chat = catalog::grpc::Client::new()
        .timeout(Duration::from_secs(2))
        .product_service()
        .chat(One(Some(catalog::grpc::ChatMessage::default())))
        .header("x-tenant", "a")
        .await?;
    let pong = catalog::grpc::admin_service::ping(catalog::grpc::PingRequest::default()).await?;

    drop((
        users, found, results, named, role, uploaded, chat, pong, product,
    ));
    Ok(())
}

/// A stream of at most one message.
struct One<T>(Option<T>);

impl<T: Unpin> Stream for One<T> {
    type Item = T;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<T>> {
        Poll::Ready(self.0.take())
    }
}
