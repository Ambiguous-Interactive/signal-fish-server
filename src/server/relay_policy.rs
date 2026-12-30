use crate::auth::AppContext;

use super::EnhancedGameServer;

impl EnhancedGameServer {
    /// Determine whether an external relay integration should be selected.
    ///
    /// Signal Fish does not include such an external relay service, so this is
    /// always false. The authenticated WebSocket game-data fan-out remains the
    /// universal relay floor and is independent of legacy relay labels.
    pub fn should_use_relay(&self, _relay_type: &str) -> bool {
        false // No relay server in signal-fish-server
    }

    /// Apply per-application relay bandwidth overrides.
    /// Note: signal-fish-server does not include relay servers - this is a no-op.
    pub fn apply_app_bandwidth_policy(&self, _app_context: &AppContext) {
        // No-op: no relay server in signal-fish-server
    }

    /// Resolve the legacy integration label emitted for a game.
    ///
    /// This is protocol metadata only; it does not select, open, authenticate,
    /// or prove an active physical transport.
    pub(crate) fn resolve_relay_type(&self, game_name: &str) -> String {
        self.relay_type_config
            .game_relay_mappings
            .get(game_name)
            .cloned()
            .unwrap_or_else(|| self.relay_type_config.default_relay_type.clone())
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "relay_policy_tests.rs"]
mod tests;
