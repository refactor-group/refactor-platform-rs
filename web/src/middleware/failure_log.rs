//! Names the request behind every error response in the log.

use axum::{extract::Request, middleware::Next, response::Response};
use log::warn;

/// Logs `request`'s method and path when its response is a client or server error, so an error
/// logged deeper in can be traced to the route that hit it. The query string is left out: it can
/// carry codes and tokens.
pub async fn log_failures(request: Request, next: Next) -> Response {
    let (method, path) = (request.method().clone(), request.uri().path().to_owned());
    let response = next.run(request).await;
    let status = response.status();
    if status.is_client_error() || status.is_server_error() {
        warn!("{method} {path} answered {status}");
    }
    response
}
