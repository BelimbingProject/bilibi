//! Route handlers as the router should receive them.
use axum::{
    extract::{Request, State},
    handler::Handler,
    response::Response,
};
use futures_util::future::BoxFuture;

use crate::App;

/// Wraps a route handler for `get`, `post`, `any`, `on` and the fallbacks.
/// Every handler of this crate is registered through it.
///
/// A handler's future holds the futures of everything it awaits, and the
/// router needs that whole future to be `Send`. Given the handler itself, the
/// compiler proves that again for each layer the router puts around it, about
/// thirty times a handler, which was most of this crate's compile time. Given
/// this wrapper the router sees only a boxed future, and the proof is made
/// once. The request pays one small allocation for it.
pub(crate) fn boxed<H, T>(
    handler: H,
) -> impl Fn(State<App>, Request) -> BoxFuture<'static, Response> + Clone + Send + Sync + 'static
where
    H: Handler<T, App> + Sync,
    T: 'static,
{
    move |State(app), request| Box::pin(handler.clone().call(request, app))
}
