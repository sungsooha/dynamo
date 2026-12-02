// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Worker-local accounting before the routing normalizer drops groups and tiers.
//! Incremental reports count copies; idempotent sources only announce residency.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use dynamo_kv_events::residency::StorageTier;
use dynamo_kv_events::zmq_wire::{KvEventBatch, KvEventOwnership, Locality, RawKvEvent};
use prometheus::{Histogram, IntCounter, IntGauge};

use crate::kv_router::metrics::{KvPublisherMetrics, kv_publisher_metrics};

const STORED: usize = 0;
const REMOVED: usize = 1;
const REMOVED_WITHOUT_STORE: usize = 2;
const CLEARED: usize = 3;
const INVALID_TIMESTAMP: usize = 4;

const OUTCOMES: [&str; 5] = [
    "stored",
    "removed",
    "removed_without_store",
    "cleared",
    "invalid_timestamp",
];

pub(super) struct CopyLifetimeTracker {
    metrics: Option<Arc<KvPublisherMetrics>>,
    idempotent_stores: bool,
    series: HashMap<(u32, StorageTier, Option<u32>), CopySeries>,
}

struct CopySeries {
    stores: HashMap<u64, VecDeque<f64>>,
    lifetime: Histogram,
    resident: IntGauge,
    outcomes: [IntCounter; 5],
}

impl CopySeries {
    fn clear(&mut self) {
        let count: usize = self.stores.drain().map(|(_, starts)| starts.len()).sum();
        self.resident.sub(count as i64);
        self.outcomes[CLEARED].inc_by(count as u64);
    }
}

impl Default for CopyLifetimeTracker {
    fn default() -> Self {
        Self::new(kv_publisher_metrics())
    }
}

impl CopyLifetimeTracker {
    pub(super) fn new(metrics: Option<Arc<KvPublisherMetrics>>) -> Self {
        Self {
            metrics,
            idempotent_stores: false,
            series: HashMap::new(),
        }
    }

    pub(super) fn with_idempotent_stores(mut self, idempotent_stores: bool) -> Self {
        self.idempotent_stores = idempotent_stores;
        self
    }

    pub(super) fn observe(&mut self, batch: &KvEventBatch, rank: u32) {
        let Some(metrics) = self.metrics.clone() else {
            return;
        };
        for event in &batch.events {
            // Cache-owner placements have a different lifetime domain. Do not
            // pair them with framework stores that happen to use the same hash.
            if !matches!(event.ownership(), Ok(KvEventOwnership::Framework)) {
                continue;
            }
            let (hashes, group, stored) = match event {
                RawKvEvent::BlockStored {
                    block_hashes,
                    group_idx,
                    ..
                } => (block_hashes, *group_idx, true),
                RawKvEvent::BlockRemoved {
                    block_hashes,
                    group_idx,
                    ..
                } => (block_hashes, *group_idx, false),
                RawKvEvent::AllBlocksCleared { .. } => {
                    self.clear(rank);
                    continue;
                }
                RawKvEvent::Ignored => continue,
            };
            // Match the normalizer's legacy default, but never invent a tier for
            // an unknown medium. Remote placements are not worker-local copies.
            if event.locality().is_some_and(|l| l != Locality::Local) {
                continue;
            }
            let Some(tier) = event
                .medium()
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
            for hash in hashes {
                let hash = hash.into_u64();
                if stored {
                    let starts = series.stores.entry(hash).or_default();
                    if self.idempotent_stores && !starts.is_empty() {
                        continue;
                    }
                    starts.push_back(batch.ts);
                    series.resident.inc();
                    series.outcomes[STORED].inc();
                } else {
                    let Some(starts) = series.stores.get_mut(&hash) else {
                        series.outcomes[REMOVED_WITHOUT_STORE].inc();
                        continue;
                    };
                    let start = starts.pop_front().expect("empty queues are removed");
                    if starts.is_empty() {
                        series.stores.remove(&hash);
                    }
                    series.resident.dec();
                    let lifetime = batch.ts - start;
                    if lifetime.is_finite() && lifetime >= 0.0 {
                        series.outcomes[REMOVED].inc();
                        series.lifetime.observe(lifetime);
                    } else {
                        series.outcomes[INVALID_TIMESTAMP].inc();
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
