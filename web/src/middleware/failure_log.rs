//! Names the request behind every error response in the log.

use axum::{extract::Request, middleware::Next, response::Response};
use log::{info, warn};

/// Logs `request`'s method and path when its response is an error, so an error logged deeper in
/// can be traced to the route that hit it: a server error as a warning, a client error at info.
/// The query string is left out: it can carry codes and tokens.
pub async fn log_failures(request: Request, next: Next) -> Response {
    let (method, uri) = (request.method().clone(), request.uri().clone());
    let response = next.run(request).await;
    let status = response.status();
    if status.is_server_error() {
        warn!("{method} {} answered {status}", uri.path());
    } else if status.is_client_error() {
        info!("{method} {} answered {status}", uri.path());
    }
    response
}
