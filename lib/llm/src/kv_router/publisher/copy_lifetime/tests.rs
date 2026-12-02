// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use super::*;

fn event(kind: &str, hashes: &[u64], medium: &str, group: u32) -> RawKvEvent {
    serde_json::from_value(serde_json::json!({
        "type": kind, "block_hashes": hashes, "medium": medium, "group_idx": group,
        "parent_block_hash": null, "token_ids": [], "block_size": 16
    }))
    .unwrap()
}

struct Harness {
    metrics: Arc<KvPublisherMetrics>,
    tracker: CopyLifetimeTracker,
}

impl Harness {
    fn new() -> Self {
        let metrics = Arc::new(KvPublisherMetrics::for_test());
        Self {
            tracker: CopyLifetimeTracker::new(Some(metrics.clone())),
            metrics,
        }
    }
    fn apply(&mut self, ts: f64, rank: u32, events: Vec<RawKvEvent>) {
        let batch = KvEventBatch {
            ts,
            events,
            data_parallel_rank: Some(rank as i32),
        };
        self.tracker.observe(&batch, rank);
    }
    fn series(&self, rank: u32, tier: StorageTier, group: u32) -> &CopySeries {
        &self.tracker.series[&(rank, tier, Some(group))]
    }
}

#[test]
fn oldest_copy_is_removed_first_including_zero_lifetime() {
    let mut h = Harness::new();
    h.apply(1., 0, vec![event("BlockStored", &[42], "GPU", 0)]);
    h.apply(4., 0, vec![event("BlockStored", &[42], "GPU", 0)]);
    h.apply(11., 0, vec![event("BlockRemoved", &[42], "GPU", 0)]);
    let s = h.series(0, StorageTier::Device, 0);
    assert_eq!(s.lifetime.get_sample_sum(), 10.);
    assert_eq!(s.stores[&42].front(), Some(&4.));
    h.apply(20., 0, vec![event("BlockRemoved", &[42], "GPU", 0)]);
    h.apply(20., 0, vec![event("BlockStored", &[42], "GPU", 0)]);
    h.apply(20., 0, vec![event("BlockRemoved", &[42], "GPU", 0)]);
    let s = h.series(0, StorageTier::Device, 0);
    assert_eq!(s.lifetime.get_sample_count(), 3);
    assert_eq!(s.lifetime.get_sample_sum(), 26.);
    assert_eq!(s.outcomes[STORED].get(), 3);
    assert_eq!(s.outcomes[REMOVED].get(), 3);
    assert_eq!(s.resident.get(), 0);
    assert!(s.stores.is_empty());
}

#[test]
fn observation_window_and_empty_hashes_do_not_invent_copies() {
    let mut h = Harness::new();
    h.apply(1., 0, vec![event("BlockRemoved", &[1], "GPU", 0)]);
    h.apply(2., 0, vec![event("BlockStored", &[], "GPU", 0)]);
    h.apply(2., 0, vec![event("BlockRemoved", &[], "GPU", 0)]);
    h.apply(3., 0, vec![event("BlockStored", &[2], "GPU", 0)]);
    let s = h.series(0, StorageTier::Device, 0);
    assert_eq!(s.lifetime.get_sample_count(), 0);
    assert_eq!(s.outcomes[REMOVED_WITHOUT_STORE].get(), 1);
    assert_eq!(s.outcomes[STORED].get(), 1);
    assert_eq!(s.resident.get(), 1);
}

#[test]
fn clear_is_rank_local_and_drop_preserves_other_listeners() {
    let mut h = Harness::new();
    for rank in 0..2 {
        for medium in ["CPU", "GPU"] {
            for group in [0, 3, 5] {
                h.apply(
                    1.,
                    rank,
                    vec![event("BlockStored", &[42, 42], medium, group)],
                );
            }
        }
    }
    h.apply(
        9.,
        0,
        vec![RawKvEvent::AllBlocksCleared { ownership: None }],
    );
    assert_eq!(h.tracker.series.len(), 12);
    for ((rank, _, _), s) in &h.tracker.series {
        assert_eq!(s.resident.get(), if *rank == 0 { 0 } else { 2 });
        assert_eq!(s.outcomes[CLEARED].get(), if *rank == 0 { 2 } else { 0 });
        assert_eq!(s.lifetime.get_sample_count(), 0);
    }
    let metrics = &h.metrics;
    let mut other = CopyLifetimeTracker::new(Some(metrics.clone()));
    other.observe(
        &KvEventBatch {
            ts: 1.,
            events: vec![event("BlockStored", &[99], "CPU", 0)],
            data_parallel_rank: Some(1),
        },
        1,
    );
    let resident = h.series(1, StorageTier::HostPinned, 0).resident.clone();
    let cleared = h.series(1, StorageTier::HostPinned, 0).outcomes[CLEARED].clone();
    drop(h.tracker);
    assert_eq!(resident.get(), 1);
    assert_eq!(cleared.get(), 2);
    drop(other);
    assert_eq!(resident.get(), 0);
    assert_eq!(cleared.get(), 3);
}

#[test]
fn invalid_durations_consume_copies_and_count_once_without_samples() {
    let mut h = Harness::new();
    h.apply(10., 0, vec![event("BlockStored", &[1, 2, 3, 4], "GPU", 0)]);
    h.apply(9., 0, vec![event("BlockRemoved", &[1], "GPU", 0)]);
    h.apply(f64::NAN, 0, vec![event("BlockRemoved", &[2], "GPU", 0)]);
    h.apply(
        f64::INFINITY,
        0,
        vec![event("BlockRemoved", &[3], "GPU", 0)],
    );
    h.apply(
        f64::NEG_INFINITY,
        0,
        vec![event("BlockRemoved", &[4], "GPU", 0)],
    );
    let s = h.series(0, StorageTier::Device, 0);
    assert_eq!(s.resident.get(), 0);
    assert_eq!(s.outcomes[REMOVED].get(), 0);
    assert_eq!(s.outcomes[INVALID_TIMESTAMP].get(), 4);
    assert_eq!(s.outcomes[CLEARED].get(), 0);
    assert_eq!(s.lifetime.get_sample_count(), 0);
}

#[test]
fn tier_aliases_match_and_nonlocal_or_other_ownership_is_excluded() {
    let mut h = Harness::new();
    let mut remote = event("BlockStored", &[1], "GPU", 0);
    if let RawKvEvent::BlockStored { locality, .. } = &mut remote {
        *locality = Some(Locality::Remote);
    }
    let mut owned = event("BlockStored", &[1], "GPU", 0);
    if let RawKvEvent::BlockStored { ownership, .. } = &mut owned {
        *ownership = Some("kvcr".to_string());
    }
    h.apply(
        1.,
        0,
        vec![remote, owned, event("BlockStored", &[1], "unrecognized", 0)],
    );
    assert!(h.tracker.series.is_empty());
    let mut local = event("BlockStored", &[1], "CPU", 0);
    if let RawKvEvent::BlockStored { locality, .. } = &mut local {
        *locality = Some(Locality::Local);
    }
    h.apply(1., 0, vec![local]);
    h.apply(11., 0, vec![event("BlockRemoved", &[1], "CPU_PINNED", 0)]);
    assert_eq!(
        h.series(0, StorageTier::HostPinned, 0)
            .lifetime
            .get_sample_sum(),
        10.
    );
}

#[test]
fn sglang_idempotent_stores_keep_first_timestamp_without_leaking() {
    let mut h = Harness::new();
    h.tracker = h.tracker.with_idempotent_stores(true);
    h.apply(1., 0, vec![event("BlockStored", &[42], "GPU", 0)]);
    h.apply(5., 0, vec![event("BlockStored", &[42], "GPU", 0)]);
    h.apply(9., 0, vec![event("BlockRemoved", &[42], "GPU", 0)]);
    let s = h.series(0, StorageTier::Device, 0);
    assert_eq!(s.lifetime.get_sample_count(), 1);
    assert_eq!(s.lifetime.get_sample_sum(), 8.);
    assert_eq!(s.resident.get(), 0);
    assert!(s.stores.is_empty());
    assert_eq!(s.outcomes[STORED].get(), 1);
    h.apply(100., 0, vec![event("BlockStored", &[42], "GPU", 0)]);
    h.apply(101., 0, vec![event("BlockRemoved", &[42], "GPU", 0)]);
    let s = h.series(0, StorageTier::Device, 0);
    assert_eq!(s.lifetime.get_sample_count(), 2);
    assert_eq!(s.lifetime.get_sample_sum(), 9.);
    assert_eq!(s.resident.get(), 0);
}
