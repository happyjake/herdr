//! The operator-declared route to a herdr server.
//!
//! Reach comes from `websocket_api.reach`: it is what another machine calls
//! this box when opening a shell, typically an ssh alias. The process cannot
//! infer that fact from its hostname or display name, so an absent or empty
//! value stays undeclared.

use std::sync::{Arc, PoisonError, RwLock};

use crate::config::WebSocketApiConfig;

/// The server's current declared reach, shared by both API transports.
#[derive(Debug, Clone)]
pub struct SharedServerReach {
    reach: Arc<RwLock<Option<String>>>,
}

impl SharedServerReach {
    pub fn from_config(config: &WebSocketApiConfig) -> Self {
        Self {
            reach: Arc::new(RwLock::new(config.reach.clone())),
        }
    }

    pub(crate) fn current(&self) -> Option<String> {
        self.reach
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_deref()
            .map(str::trim)
            .filter(|reach| !reach.is_empty())
            .map(str::to_owned)
    }

    /// Apply a reloaded `[websocket_api]` section. An absent, empty, or
    /// whitespace-only value clears the declaration. Returns whether reach
    /// changed.
    pub(crate) fn apply_reloaded_config(&self, config: &WebSocketApiConfig) -> bool {
        let reach = config.reach.clone();
        let mut current = self.reach.write().unwrap_or_else(PoisonError::into_inner);
        if *current == reach {
            return false;
        }
        *current = reach;
        true
    }

    // Ping historically trims whitespace. A reference requires the exact declaration.
    pub(crate) fn with_pane_reach<T>(&self, f: impl FnOnce(&str) -> T) -> Option<T> {
        self.reach
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_deref()
            .filter(|name| usable_reach(name))
            .map(f)
    }

    pub(crate) fn pane_ref(&self, id: &str) -> Option<String> {
        self.with_pane_reach(|name| format!("{name}/{id}"))
    }
}

pub(super) fn usable_reach(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}
