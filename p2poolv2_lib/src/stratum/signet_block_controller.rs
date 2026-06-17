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
//! After every N submitted blocks the bar is recomputed from the observed share
//! work rate (sum of share difficulties over time), so it seeds the right
//! difficulty in one window even when a far stronger miner joins, rather than
//! climbing toward it a few multiples at a time.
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
    /// Sum of share target difficulties observed this window (the difficulty-
    /// work done by miners). Divided by the window time it gives the work rate,
    /// from which the bar is computed directly---this is what lets the
    /// controller seed the right difficulty in one window instead of climbing.
    observed_work: f64,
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
            observed_work: 0.0,
            window_start: None,
        }
    }

    /// Decide whether a winning share -- one already meeting the network target,
    /// with true difficulty `truediff` -- should be submitted to the signet as a
    /// block. `network_difficulty` is the difficulty of the current network
    /// target and acts as the floor. Records the block and retargets as needed.
    /// `share_difficulty` is the difficulty the share was found at (the miner's
    /// target), used to accumulate the work rate that seeds the bar.
    pub fn should_submit(
        &mut self,
        truediff: f64,
        share_difficulty: f64,
        network_difficulty: f64,
        now: SystemTime,
    ) -> bool {
        // Accumulate observed work on EVERY network-meeting share (before the
        // bar check), not just submitted blocks. Shares arrive at the full
        // hashrate, so this measures the true work rate even while the bar is
        // too low and block submission is capped by the block-template cycle.
        if self.window_start.is_none() {
            self.window_start = Some(now);
        }
        self.observed_work += share_difficulty;

        // The bar never drops below the network target: a winning share already
        // clears the network target, so a lower bar would have no effect.
        let bar = self.block_difficulty.max(network_difficulty);
        if truediff < bar {
            return false;
        }

        self.blocks_since_retarget += 1;
        if self.blocks_since_retarget >= self.retarget_blocks {
            self.retarget(network_difficulty, now);
        }
        true
    }

    /// Recompute the block difficulty directly from the observed work rate.
    ///
    /// A share with difficulty `bar` arrives once per `bar / work_rate` seconds,
    /// so to target one block every `target_interval_secs` set
    /// `bar = work_rate * target_interval_secs`. Because `work_rate` is measured
    /// from shares (the full hashrate), not from submitted blocks (capped by the
    /// template cycle), this lands the right difficulty in a single window even
    /// when the miner is orders of magnitude stronger than the current bar.
    /// Floored at the network difficulty, below which the bar has no effect.
    fn retarget(&mut self, network_difficulty: f64, now: SystemTime) {
        let elapsed = now
            .duration_since(self.window_start.unwrap_or(now))
            .unwrap_or_default()
            .as_secs_f64()
            .max(1.0); // guard against a zero-length window
        let work_rate = self.observed_work / elapsed;
        let new_difficulty = (work_rate * self.target_interval_secs).max(network_difficulty);

        info!(
            blocks = self.retarget_blocks,
            elapsed_secs = elapsed,
            observed_work = self.observed_work,
            work_rate,
            old_difficulty = self.block_difficulty,
            new_difficulty,
            "Retargeting signet block difficulty"
        );

        self.block_difficulty = new_difficulty;
        self.blocks_since_retarget = 0;
        self.observed_work = 0.0;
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
        assert!(c.should_submit(NET, 1.0, NET, t));
        assert!(c.should_submit(NET * 100.0, 1.0, NET, t));
    }

    #[test]
    fn seeds_bar_from_work_rate_in_one_window() {
        // Target one block / 30s, retarget every 10 blocks. A strong miner
        // (share difficulty 1000) submits 10 blocks in 30s while the bar is 0.
        let mut c = SignetBlockController::new(30, 10);
        let start = SystemTime::now();
        for i in 0..10 {
            let now = start + Duration::from_secs(3 * i);
            // Huge truediff so each clears the (initially 0) bar and is submitted.
            assert!(c.should_submit(1e9, 1000.0, NET, now));
        }
        // One retarget seeds the bar from the work rate, not a 10x step:
        // observed_work = 10*1000 over ~27s -> bar ~ (10000/27)*30 ~ 11000.
        // A share at difficulty 1000 no longer clears it; a far harder one does.
        let now = start + Duration::from_secs(30);
        assert!(!c.should_submit(1000.0, 1000.0, NET, now));
        assert!(c.should_submit(1e9, 1000.0, NET, now));
    }

    #[test]
    fn low_work_rate_clamps_to_network_floor() {
        let mut c = SignetBlockController::new(30, 10);
        let start = SystemTime::now();
        // Ten tiny-difficulty shares spread over an hour -> work rate near zero
        // -> bar wants to drop below network and clamps to it.
        for i in 0..10 {
            let now = start + Duration::from_secs(360 * i);
            assert!(c.should_submit(1e9, 0.00001, NET, now));
        }
        let now = start + Duration::from_secs(3600);
        assert!(c.should_submit(NET, 0.00001, NET, now));
    }
}
