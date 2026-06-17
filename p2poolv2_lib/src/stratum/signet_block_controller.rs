// Copyright (C) 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// This file is part of P2Poolv2
//
// P2Poolv2 is free software: you can redistribute it and/or modify it under
// the terms of the GNU General Public License as published by the Free
// Software Foundation, either version 3 of the License, or (at your option)
// any later version.
//
// P2Poolv2 is distributed in the hope that it will be useful, but WITHOUT ANY
// WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS
// FOR A PARTICULAR PURPOSE. See the GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License along with
// P2Poolv2. If not, see <https://www.gnu.org/licenses/>.

//! Pool-global control of the signet block submission rate.
//!
//! On an OP_TRUE signet the network difficulty is pinned at the powLimit and
//! cannot retarget for a long time, so every share meeting the network target
//! becomes a block as fast as miners find them. This controller throttles that
//! to a configured rate by keeping its own block difficulty: a winning share is
//! only submitted to bitcoind when its true difficulty also clears that bar.
//! After every N submitted blocks the bar is retargeted toward the desired rate.
//!
//! The bar can only ever be harder than the network target -- a hash meeting the
//! network target trivially clears any lower bar -- so the controller can slow
//! block production but never force an invalid block.

use std::time::SystemTime;
use tracing::info;

/// Throttles signet block submission to a target rate via its own difficulty.
pub struct SignetBlockController {
    /// Desired seconds between submitted blocks.
    target_interval_secs: f64,
    /// Recompute the block difficulty after this many submitted blocks.
    retarget_blocks: u64,
    /// Current block difficulty (truediffone units). A winning share must clear
    /// this to be submitted. Starts at 0 (no extra throttle, i.e. the network
    /// target is the only bar) until the first retarget.
    block_difficulty: f64,
    /// Blocks submitted since the last retarget.
    blocks_since_retarget: u64,
    /// Start of the current retarget window.
    window_start: Option<SystemTime>,
}

impl SignetBlockController {
    /// Create a controller targeting one block every `target_interval_secs`,
    /// retargeting after every `retarget_blocks` submitted blocks.
    pub fn new(target_interval_secs: u64, retarget_blocks: u64) -> Self {
        Self {
            target_interval_secs: target_interval_secs as f64,
            retarget_blocks: retarget_blocks.max(1),
            block_difficulty: 0.0,
            blocks_since_retarget: 0,
            window_start: None,
        }
    }

    /// Decide whether a winning share -- one already meeting the network target,
    /// with true difficulty `truediff` -- should be submitted to the signet as a
    /// block. `network_difficulty` is the difficulty of the current network
    /// target and acts as the floor. Records the block and retargets as needed.
    pub fn should_submit(
        &mut self,
        truediff: f64,
        network_difficulty: f64,
        now: SystemTime,
    ) -> bool {
        // The bar never drops below the network target: a winning share already
        // clears the network target, so a lower bar would have no effect.
        let bar = self.block_difficulty.max(network_difficulty);
        if truediff < bar {
            return false;
        }

        if self.window_start.is_none() {
            self.window_start = Some(now);
        }
        self.blocks_since_retarget += 1;
        if self.blocks_since_retarget >= self.retarget_blocks {
            self.retarget(bar, network_difficulty, now);
        }
        true
    }

    /// Recompute the block difficulty from the rate observed over the window.
    ///
    /// `new = old * expected_time / actual_time`: blocks coming faster than
    /// desired raise the difficulty, slower lowers it. The change is
    /// deliberately uncapped. The result is floored at the network difficulty,
    /// below which the bar has no effect.
    fn retarget(&mut self, window_difficulty: f64, network_difficulty: f64, now: SystemTime) {
        let elapsed = now
            .duration_since(self.window_start.unwrap_or(now))
            .unwrap_or_default()
            .as_secs_f64()
            .max(1.0); // guard against a zero-length window
        let expected = self.retarget_blocks as f64 * self.target_interval_secs;

        let new_difficulty = (window_difficulty * expected / elapsed).max(network_difficulty);

        info!(
            blocks = self.retarget_blocks,
            elapsed_secs = elapsed,
            target_secs = expected,
            old_difficulty = window_difficulty,
            new_difficulty,
            "Retargeting signet block difficulty"
        );

        self.block_difficulty = new_difficulty;
        self.blocks_since_retarget = 0;
        self.window_start = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const NET: f64 = 0.00113; // an OP_TRUE signet network difficulty

    #[test]
    fn before_first_retarget_only_network_target_gates() {
        let mut c = SignetBlockController::new(30, 10);
        let t = SystemTime::now();
        // Any winning share (truediff >= network) is submitted while the bar is
        // still at its 0 initial value.
        assert!(c.should_submit(NET, NET, t));
        assert!(c.should_submit(NET * 100.0, NET, t));
    }

    #[test]
    fn too_fast_raises_difficulty() {
        // Target one block / 30s, retarget every 10 blocks -> expect 300s.
        let mut c = SignetBlockController::new(30, 10);
        let start = SystemTime::now();
        // 10 blocks in 30s (10x too fast) -> difficulty ~10x the network floor.
        for i in 0..10 {
            let now = start + Duration::from_secs(3 * i);
            assert!(c.should_submit(NET * 1000.0, NET, now));
        }
        // The next window's bar is now well above the network difficulty.
        let now = start + Duration::from_secs(30);
        assert!(!c.should_submit(NET, NET, now)); // a bare network-target share no longer qualifies
        assert!(c.should_submit(NET * 1000.0, NET, now)); // a much harder one still does
    }

    #[test]
    fn too_slow_clamps_to_network_floor() {
        let mut c = SignetBlockController::new(30, 10);
        let start = SystemTime::now();
        // 10 blocks but spread over 1 hour (way too slow) -> bar wants to drop
        // below network, so it clamps to network and a network-target share
        // qualifies again.
        for i in 0..10 {
            let now = start + Duration::from_secs(360 * i);
            assert!(c.should_submit(NET * 1000.0, NET, now));
        }
        let now = start + Duration::from_secs(3600);
        assert!(c.should_submit(NET, NET, now));
    }
}
