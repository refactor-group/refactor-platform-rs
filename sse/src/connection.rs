use axum::response::sse::Event;
use dashmap::DashMap;
use log::*;
use std::collections::HashSet;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc::UnboundedSender;

// Type alias for user IDs (web layer converts domain::Id to String)
pub type UserId = String;

/// Unique identifier for a connection (server-generated)
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConnectionId(String);

impl ConnectionId {
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for ConnectionId {
    fn default() -> Self {
        Self::new()
    }
}

/// Connection information (no redundant connection_id)
#[derive(Debug, Clone)]
pub struct ConnectionInfo {
    pub user_id: UserId,
    pub sender: UnboundedSender<Result<Event, Infallible>>,
}

/// High-performance connection registry with dual indices for O(1) lookups
pub struct ConnectionRegistry {
    /// Primary storage: lookup by connection_id for registration/cleanup - O(1)
    connections: DashMap<ConnectionId, ConnectionInfo>,

    /// Secondary index: fast lookup by user_id for message routing - O(1)
    user_index: DashMap<UserId, HashSet<ConnectionId>>,

    /// Set by `close_all`; later registrations end at once.
    closed: AtomicBool,
}

impl ConnectionRegistry {
    pub fn new() -> Self {
        Self {
            connections: DashMap::new(),
            user_index: DashMap::new(),
            closed: AtomicBool::new(false),
        }
    }

    /// Register a new connection - O(1)
    pub fn register(
        &self,
        user_id: UserId,
        sender: UnboundedSender<Result<Event, Infallible>>,
    ) -> ConnectionId {
        let connection_id = ConnectionId::new();

        // Insert into primary storage
        self.connections.insert(
            connection_id.clone(),
            ConnectionInfo {
                user_id: user_id.clone(),
                sender,
            },
        );

        // Update secondary index
        self.user_index
            .entry(user_id)
            .or_default()
            .insert(connection_id.clone());

        // Checked after inserting, so either this sees the flag or close_all's
        // clear sees the connection.
        if self.closed.load(Ordering::SeqCst) {
            self.unregister(&connection_id);
        }

        connection_id
    }

    /// Unregister a connection - O(1)
    pub fn unregister(&self, connection_id: &ConnectionId) {
        // Remove from primary storage
        if let Some((_, info)) = self.connections.remove(connection_id) {
            let user_id = info.user_id;

            // Update secondary index
            if let Some(mut entry) = self.user_index.get_mut(&user_id) {
                entry.remove(connection_id);
            }

            // Clean up the user's entry if it is still empty. Checked under the map's own
            // lock: a `register` for the same user between the two steps (a reloaded tab)
            // has added to the set, and removing it unconditionally would drop that
            // connection from the index.
            self.user_index
                .remove_if(&user_id, |_, connections| connections.is_empty());
        }
    }

    /// Send message to specific user - O(1) lookup + O(k) send where k = user's connections
    pub fn send_to_user(&self, user_id: &UserId, event: &Event) {
        if let Some(connection_ids) = self.user_index.get(user_id) {
            for conn_id in connection_ids.iter() {
                if let Some(info) = self.connections.get(conn_id) {
                    if let Err(e) = info.sender.send(Ok(event.clone())) {
                        warn!(
                            "Failed to send event to connection {}: {}. Connection will be cleaned up.",
                            conn_id.as_str(),
                            e
                        );
                    }
                }
            }
        }
    }

    /// Drop every connection's sender, which ends each stream so its HTTP response
    /// completes. Clients reconnect on their own. Connections registered later
    /// end at once, so a request still authenticating can't hold shutdown open.
    pub fn close_all(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.connections.clear();
        self.user_index.clear();
    }

    /// The users with at least one open connection.
    pub fn connected_user_ids(&self) -> HashSet<UserId> {
        self.user_index
            .iter()
            .map(|entry| entry.key().clone())
            .collect()
    }

    /// How many connections are open, counting each tab separately.
    pub fn connection_count(&self) -> usize {
        self.connections.len()
    }

    /// Broadcast message to all connections - O(n) (unavoidable, but explicit)
    pub fn broadcast(&self, event: &Event) {
        for entry in self.connections.iter() {
            if let Err(e) = entry.value().sender.send(Ok(event.clone())) {
                warn!(
                    "Failed to send broadcast to connection {}: {}",
                    entry.key().as_str(),
                    e
                );
            }
        }
    }
}

impl Default for ConnectionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc::{self, error::TryRecvError};

    use super::*;

    #[test]
    fn close_all_ends_every_stream() {
        let registry = ConnectionRegistry::new();
        let (first, mut first_rx) = mpsc::unbounded_channel();
        let (second, mut second_rx) = mpsc::unbounded_channel();
        registry.register("coach".to_string(), first);
        registry.register("coachee".to_string(), second);

        registry.close_all();

        assert_eq!(first_rx.try_recv().unwrap_err(), TryRecvError::Disconnected);
        assert_eq!(
            second_rx.try_recv().unwrap_err(),
            TryRecvError::Disconnected
        );
    }

    #[test]
    fn a_connection_registered_after_close_all_ends_at_once() {
        let registry = ConnectionRegistry::new();
        registry.close_all();
        let (sender, mut receiver) = mpsc::unbounded_channel();

        registry.register("coach".to_string(), sender);

        assert_eq!(receiver.try_recv().unwrap_err(), TryRecvError::Disconnected);
    }

    #[test]
    fn connected_user_ids_counts_each_user_once() {
        let registry = ConnectionRegistry::new();
        let (first_tab, _first_rx) = mpsc::unbounded_channel();
        let (second_tab, _second_rx) = mpsc::unbounded_channel();
        let (other, _other_rx) = mpsc::unbounded_channel();
        registry.register("coach".to_string(), first_tab);
        registry.register("coach".to_string(), second_tab);
        registry.register("coachee".to_string(), other);

        assert_eq!(registry.connection_count(), 3);
        assert_eq!(
            registry.connected_user_ids(),
            HashSet::from(["coach".to_string(), "coachee".to_string()])
        );
    }

    #[test]
    fn a_user_whose_last_connection_closes_is_no_longer_connected() {
        let registry = ConnectionRegistry::new();
        let (first_tab, _first_rx) = mpsc::unbounded_channel();
        let (second_tab, _second_rx) = mpsc::unbounded_channel();
        let first = registry.register("coach".to_string(), first_tab);
        let second = registry.register("coach".to_string(), second_tab);

        registry.unregister(&first);
        assert_eq!(
            registry.connected_user_ids(),
            HashSet::from(["coach".to_string()])
        );

        registry.unregister(&second);
        assert!(registry.connected_user_ids().is_empty());
        assert_eq!(registry.connection_count(), 0);
    }
}
