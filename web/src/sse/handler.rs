use crate::extractors::authenticated_user::AuthenticatedUser;
use ::sse::connection::ConnectionId;
use async_stream::stream;
use axum::extract::State;
use axum::response::sse::{Event, KeepAlive, Sse};
use futures::Stream;
use log::*;
use std::convert::Infallible;
use std::sync::Arc;
use tokio::sync::mpsc;

/// SSE handler that establishes a long-lived connection for real-time updates.
/// One connection per authenticated user, stays open across page navigation.
pub(crate) async fn sse_handler(
    AuthenticatedUser(user): AuthenticatedUser,
    State(app_state): State<crate::AppState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    info!("Establishing new SSE connection");

    let (tx, mut rx) = mpsc::unbounded_channel();

    // Register returns the connection_id (convert domain::Id to String)
    let connection_id = app_state
        .sse_manager
        .register_connection(user.id.to_string(), tx);

    // Unregisters when the stream is dropped. A client that goes away drops the stream
    // mid-`recv`, so code after the loop below never runs then; only a drop guard sees it.
    let registration = Registration {
        manager: app_state.sse_manager,
        connection_id,
    };

    // Create the stream - events arrive from the channel
    // The channel sends Result<Event, Infallible>, so we just pass them through
    let stream = stream! {
        let _registration = registration;
        while let Some(event) = rx.recv().await {
            yield event;
        }
        info!("SSE connection closed, cleaning up");
    };

    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// One open connection's place in the registry, given up when the connection's stream is
/// dropped.
struct Registration {
    manager: Arc<::sse::Manager>,
    connection_id: ConnectionId,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.manager.unregister_connection(&self.connection_id);
    }
}

#[cfg(test)]
#[path = "handler_sqlite_tests.rs"]
mod sqlite_tests;
