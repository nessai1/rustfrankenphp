//! Native routes: requests answered by Rust handlers before `php_server`
//! routing, so an application can move endpoints from PHP to Rust one path
//! at a time.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use http::{Method, Request, Response};
pub use hyper::body::Incoming;

use crate::body::Body;

type BoxFuture = Pin<Box<dyn Future<Output = Response<Body>> + Send>>;
type Handler = Arc<dyn Fn(Request<Incoming>) -> BoxFuture + Send + Sync>;

#[derive(Clone)]
struct Route {
    /// `None` matches every method.
    method: Option<Method>,
    path: String,
    handler: Handler,
}

/// Rust handlers matched by exact request path, in registration order.
/// They apply to every site, after the Mercure hub and before PHP.
#[derive(Clone, Default)]
pub struct NativeRoutes {
    routes: Vec<Route>,
}

impl NativeRoutes {
    pub fn new() -> Self {
        Self::default()
    }

    /// Handles `GET` (and `HEAD`) requests for `path`.
    pub fn get<F, Fut>(self, path: &str, handler: F) -> Self
    where
        F: Fn(Request<Incoming>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response<Body>> + Send + 'static,
    {
        self.add(Some(Method::GET), path, handler)
    }

    /// Handles requests for `path` with any method.
    pub fn any<F, Fut>(self, path: &str, handler: F) -> Self
    where
        F: Fn(Request<Incoming>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response<Body>> + Send + 'static,
    {
        self.add(None, path, handler)
    }

    /// Handles requests for `path` with `method`.
    pub fn route<F, Fut>(self, method: Method, path: &str, handler: F) -> Self
    where
        F: Fn(Request<Incoming>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response<Body>> + Send + 'static,
    {
        self.add(Some(method), path, handler)
    }

    fn add<F, Fut>(mut self, method: Option<Method>, path: &str, handler: F) -> Self
    where
        F: Fn(Request<Incoming>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response<Body>> + Send + 'static,
    {
        self.routes.push(Route {
            method,
            path: path.to_owned(),
            handler: Arc::new(move |req| Box::pin(handler(req))),
        });
        self
    }

    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }

    /// The handler of the first route matching `req`.
    pub(crate) fn find<B>(&self, req: &Request<B>) -> Option<RouteHandler> {
        let method = req.method();
        self.routes
            .iter()
            .find(|route| {
                route.path == req.uri().path()
                    && route
                        .method
                        .as_ref()
                        .is_none_or(|m| m == method || (m == Method::GET && method == Method::HEAD))
            })
            .map(|route| RouteHandler(route.handler.clone()))
    }
}

/// A matched native route.
pub(crate) struct RouteHandler(Handler);

impl RouteHandler {
    pub(crate) async fn call(self, req: Request<Incoming>) -> Response<Body> {
        let is_head = req.method() == Method::HEAD;
        let mut response = (self.0)(req).await;
        if is_head {
            *response.body_mut() = crate::body::empty();
        }
        response
    }
}
