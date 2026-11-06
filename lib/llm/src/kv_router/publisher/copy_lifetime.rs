// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Worker-local accounting before the routing normalizer drops groups and tiers.
//! Incremental reports are required: another store of a live hash is another copy.

use std::collections::{HashMap, VecDeque};

use dynamo_kv_events::residency::StorageTier;
use dynamo_kv_events::zmq_wire::{KvEventBatch, RawKvEvent};
use prometheus::{Histogram, IntCounter, IntGauge};

use crate::kv_router::metrics::KvPublisherMetrics;

const OUTCOMES: [&str; 6] = [
    "stored",
    "removed",
    "stored_without_hash",
    "removed_without_store",
    "cleared",
    "invalid_timestamp",
];

#[derive(Default)]
pub(super) struct CopyLifetimeTracker {
    series: HashMap<(u32, StorageTier, Option<u32>), CopySeries>,
}

struct CopySeries {
    stores: HashMap<u64, VecDeque<f64>>,
    lifetime: Histogram,
    resident: IntGauge,
    outcomes: [IntCounter; 6],
}

impl CopySeries {
    fn clear(&mut self) {
        let count: usize = self.stores.values().map(VecDeque::len).sum();
        self.stores.clear();
        self.resident.sub(count as i64);
        self.outcomes[4].inc_by(count as u64);
    }
}

impl CopyLifetimeTracker {
    pub(super) fn observe(
        &mut self,
        batch: &KvEventBatch,
        rank: u32,
        metrics: &KvPublisherMetrics,
    ) {
        for event in &batch.events {
            // Cache-owner placements have a different lifetime domain. Do not
            // pair them with framework stores that happen to use the same hash.
            if !matches!(
                event.ownership(),
                Ok(dynamo_kv_events::zmq_wire::KvEventOwnership::Framework)
            ) {
                continue;
            }
            let (hashes, medium, group, stored) = match event {
                RawKvEvent::BlockStored {
                    block_hashes,
                    medium,
                    group_idx,
                    ..
                } => (block_hashes, medium, *group_idx, true),
                RawKvEvent::BlockRemoved {
                    block_hashes,
                    medium,
                    group_idx,
                    ..
                } => (block_hashes, medium, *group_idx, false),
                RawKvEvent::AllBlocksCleared { .. } => {
                    self.clear(rank);
                    continue;
                }
                RawKvEvent::Ignored => continue,
            };
            // Match the normalizer's legacy default, but never invent a tier for
            // an unknown medium. Remote placements are not worker-local copies.
            if event
                .locality()
                .is_some_and(|l| l != dynamo_kv_events::zmq_wire::Locality::Local)
            {
                continue;
            }
            let Some(tier) = medium
                .as_deref()
                .map_or(Some(StorageTier::Device), StorageTier::from_kv_medium)
            else {
                continue;
            };
            let series = self.series.entry((rank, tier, group)).or_insert_with(|| {
                let tier = match tier {
                    StorageTier::Device => "device",
                    StorageTier::HostPinned => "host_pinned",
                    StorageTier::Disk => "disk",
                    StorageTier::External => "external",
                };
                let group = group.map_or_else(|| "unknown".to_owned(), |g| g.to_string());
                let rank = rank.to_string();
                let labels = &[tier, group.as_str(), rank.as_str()];
                CopySeries {
                    stores: HashMap::new(),
                    lifetime: metrics.copy_lifetime_seconds.with_label_values(labels),
                    resident: metrics.copies_resident.with_label_values(labels),
                    outcomes: OUTCOMES.map(|outcome| {
                        metrics
                            .copy_events_total
                            .with_label_values(&[tier, &group, &rank, outcome])
                    }),
                }
            });
            if !batch.ts.is_finite() {
                series.outcomes[5].inc();
                // An untimed removal can consume any of this rank's copies.
                // Do not pair later removals across that missing history.
                self.clear(rank);
                continue;
            }
            if stored && hashes.is_empty() {
                // An event with no hash does not identify a reusable copy.
                series.outcomes[2].inc();
            }
            for hash in hashes {
                let hash = hash.into_u64();
                if stored {
                    series.stores.entry(hash).or_default().push_back(batch.ts);
                    series.resident.inc();
                    series.outcomes[0].inc();
                } else {
                    let start = series.stores.get_mut(&hash).and_then(VecDeque::pop_front);
                    if series.stores.get(&hash).is_some_and(VecDeque::is_empty) {
                        series.stores.remove(&hash);
                    }
                    if let Some(start) = start {
                        series.resident.dec();
                        series.outcomes[1].inc();
                        let lifetime = batch.ts - start;
                        if lifetime.is_finite() && lifetime >= 0. {
                            series.lifetime.observe(lifetime);
                        } else {
                            series.outcomes[5].inc();
                        }
                    } else {
                        series.outcomes[3].inc();
                    }
                }
            }
        }
    }

    /// Invalidate only this source rank. Missing history cannot prove a lifetime.
    pub(super) fn clear(&mut self, rank: u32) {
        for ((source_rank, _, _), series) in &mut self.series {
            if *source_rank == rank {
                series.clear();
            }
        }
    }
}

impl Drop for CopyLifetimeTracker {
    fn drop(&mut self) {
        // Metrics can outlive a listener. Subtract only this listener's copies.
        for series in self.series.values_mut() {
            series.clear();
        }
    }
}

#[cfg(test)]
mod tests;
