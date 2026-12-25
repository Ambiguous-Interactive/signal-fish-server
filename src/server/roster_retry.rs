//! The pause between two attempts of one room command.

use crate::coordination::ConnectionCloseSignal;
use tokio::time::{Duration, Instant};

const FIRST_PAUSE: Duration = Duration::from_millis(1);
const LONGEST_PAUSE: Duration = Duration::from_millis(50);

/// Limits how long a command tries again after the roster changed under it.
///
/// A publication that finds a dead or slow recipient removes its route and
/// reports a roster change. That player keeps the stored seat until its socket
/// teardown ends, so attempts continue for the longest teardown (#2165).
pub(super) struct RosterRetry {
    started: Option<Instant>,
    pause: Duration,
}

impl RosterRetry {
    pub(super) fn new() -> Self {
        Self {
            started: None,
            pause: FIRST_PAUSE,
        }
    }

    /// Wait for the next attempt without the room gate, which the teardown
    /// needs. The last attempt starts at the limit. `false` means that the time
    /// is over or the source is closing.
    pub(super) async fn wait(&mut self, source: &ConnectionCloseSignal) -> bool {
        let limit = crate::websocket::registered_connection_shutdown_settle_timeout();
        let remaining =
            limit.saturating_sub(self.started.get_or_insert_with(Instant::now).elapsed());
        if remaining.is_zero() {
            return false;
        }
        let pause = self.pause.min(remaining);
        self.pause = self.pause.saturating_mul(2).min(LONGEST_PAUSE);
        source.while_open(tokio::time::sleep(pause)).await.is_some()
    }
}
