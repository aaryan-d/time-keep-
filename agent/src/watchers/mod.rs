//! Local watchers ported from v1 `src/watchers/`: window (1 s cadence) + idle
//! (5 s cadence). Both emit through the agent's `Sink` (local cache merge +
//! offline forward queue) and stay silent while the server says paused.

pub mod idle;
pub mod window;