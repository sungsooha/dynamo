// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use super::*;

fn metrics() -> KvPublisherMetrics {
    KvPublisherMetrics::for_test()
}

fn event(kind: &str, hashes: &[u64], medium: &str, group: u32) -> RawKvEvent {
    serde_json::from_value(serde_json::json!({
        "type": kind, "block_hashes": hashes, "medium": medium, "group_idx": group,
        "parent_block_hash": null, "token_ids": [], "block_size": 16
    }))
    .unwrap()
}

fn apply(
    tracker: &mut CopyLifetimeTracker,
    metrics: &KvPublisherMetrics,
    ts: f64,
    rank: u32,
    events: Vec<RawKvEvent>,
) {
    tracker.observe(
        &KvEventBatch {
            ts,
            events,
            data_parallel_rank: Some(rank as i32),
        },
        rank,
        metrics,
    );
}

#[test]
fn oldest_copy_is_removed_first() {
    let metrics = metrics();
    let mut tracker = CopyLifetimeTracker::default();
    apply(
        &mut tracker,
        &metrics,
        1.,
        0,
        vec![event("BlockStored", &[42], "GPU", 0)],
    );
    apply(
        &mut tracker,
        &metrics,
        4.,
        0,
        vec![event("BlockStored", &[42], "GPU", 0)],
    );
    apply(
        &mut tracker,
        &metrics,
        11.,
        0,
        vec![event("BlockRemoved", &[42], "GPU", 0)],
    );
    let series = &tracker.series[&(0, StorageTier::Device, Some(0))];
    assert_eq!(series.lifetime.get_sample_count(), 1);
    assert_eq!(series.lifetime.get_sample_sum(), 10.);
    assert_eq!(series.resident.get(), 1);
    assert_eq!(series.stores[&42].front(), Some(&4.));
    apply(
        &mut tracker,
        &metrics,
        20.,
        0,
        vec![event("BlockRemoved", &[42], "GPU", 0)],
    );
    let series = &tracker.series[&(0, StorageTier::Device, Some(0))];
    assert_eq!(series.lifetime.get_sample_count(), 2);
    assert_eq!(series.lifetime.get_sample_sum(), 26.);
    assert_eq!(series.outcomes[0].get(), 2);
    assert_eq!(series.outcomes[1].get(), 2);
    assert_eq!(series.resident.get(), 0);
    assert!(series.stores.is_empty());
}

#[test]
fn missing_store_and_unhashed_store_do_not_invent_copies() {
    let metrics = metrics();
    let mut tracker = CopyLifetimeTracker::default();
    apply(
        &mut tracker,
        &metrics,
        10.,
        0,
        vec![
            event("BlockRemoved", &[42], "CPU", 0),
            event("BlockStored", &[], "CPU", 0),
        ],
    );
    let series = &tracker.series[&(0, StorageTier::HostPinned, Some(0))];
    assert_eq!(series.outcomes[2].get(), 1);
    assert_eq!(series.outcomes[3].get(), 1);
    assert_eq!(series.resident.get(), 0);
    assert_eq!(series.lifetime.get_sample_count(), 0);
}

#[test]
fn rank_tier_and_group_are_independent_and_clear_is_rank_local() {
    let metrics = metrics();
    let mut tracker = CopyLifetimeTracker::default();
    for rank in 0..2 {
        for medium in ["CPU", "GPU"] {
            for group in [0, 3, 5] {
                apply(
                    &mut tracker,
                    &metrics,
                    1.,
                    rank,
                    vec![event("BlockStored", &[42, 42], medium, group)],
                );
            }
        }
    }
    apply(
        &mut tracker,
        &metrics,
        9.,
        0,
        vec![RawKvEvent::AllBlocksCleared { ownership: None }],
    );
    assert_eq!(tracker.series.len(), 12);
    for ((rank, _, _), series) in &tracker.series {
        assert_eq!(series.resident.get(), if *rank == 0 { 0 } else { 2 });
        assert_eq!(series.outcomes[4].get(), if *rank == 0 { 2 } else { 0 });
        assert_eq!(series.lifetime.get_sample_count(), 0);
    }
    apply(
        &mut tracker,
        &metrics,
        10.,
        0,
        vec![event("BlockRemoved", &[42], "CPU", 0)],
    );
    assert_eq!(
        tracker.series[&(0, StorageTier::HostPinned, Some(0))].outcomes[3].get(),
        1
    );
}

#[test]
fn observation_window_does_not_invent_an_initial_store_or_final_remove() {
    let metrics = metrics();
    let mut tracker = CopyLifetimeTracker::default();
    apply(
        &mut tracker,
        &metrics,
        100.,
        0,
        vec![event("BlockRemoved", &[1], "GPU", 0)],
    );
    apply(
        &mut tracker,
        &metrics,
        110.,
        0,
        vec![event("BlockStored", &[2], "GPU", 0)],
    );
    let series = &tracker.series[&(0, StorageTier::Device, Some(0))];
    assert_eq!(series.lifetime.get_sample_count(), 0);
    assert_eq!(series.resident.get(), 1);
    assert_eq!(series.outcomes[3].get(), 1);
    drop(tracker);
    assert_eq!(
        metrics
            .copies_resident
            .with_label_values(&["device", "0", "0"])
            .get(),
        0
    );
}

#[test]
fn invalid_times_do_not_enter_histogram() {
    let metrics = metrics();
    let mut tracker = CopyLifetimeTracker::default();
    apply(
        &mut tracker,
        &metrics,
        f64::NAN,
        0,
        vec![event("BlockStored", &[1], "GPU", 0)],
    );
    apply(
        &mut tracker,
        &metrics,
        10.,
        0,
        vec![event("BlockStored", &[1], "GPU", 0)],
    );
    apply(
        &mut tracker,
        &metrics,
        9.,
        0,
        vec![event("BlockRemoved", &[1], "GPU", 0)],
    );
    let series = &tracker.series[&(0, StorageTier::Device, Some(0))];
    assert_eq!(series.resident.get(), 0);
    assert_eq!(series.outcomes[5].get(), 2);
    assert_eq!(series.lifetime.get_sample_count(), 0);
}

#[test]
fn replay_synthetic_batches() {
    let metrics = metrics();
    let mut tracker = CopyLifetimeTracker::default();
    let fixture = include_str!("synthetic.jsonl");
    let mut batches = 0;
    for line in fixture.lines() {
        let batch: KvEventBatch = serde_json::from_str(line).unwrap();
        tracker.observe(
            &batch,
            batch.data_parallel_rank.unwrap_or(0) as u32,
            &metrics,
        );
        batches += 1;
    }
    assert_eq!(batches, 4);
    let cpu = &tracker.series[&(0, StorageTier::HostPinned, Some(3))];
    assert_eq!(cpu.lifetime.get_sample_count(), 2);
    assert_eq!(cpu.lifetime.get_sample_sum(), 700.);
    assert_eq!(cpu.resident.get(), 1);
    let gpu = &tracker.series[&(0, StorageTier::Device, Some(0))];
    assert_eq!(gpu.lifetime.get_sample_count(), 1);
    assert_eq!(gpu.lifetime.get_sample_sum(), 150.);
    assert_eq!(gpu.resident.get(), 0);
    assert_eq!(cpu.outcomes[0].get(), 3);
    assert_eq!(gpu.outcomes[3].get(), 1);
}

#[test]
fn gaps_invalidate_copies_and_listener_shutdown_preserves_other_sources() {
    let metrics = metrics();
    let mut a = CopyLifetimeTracker::default();
    let mut b = CopyLifetimeTracker::default();
    apply(
        &mut a,
        &metrics,
        0.,
        0,
        vec![event("BlockStored", &[1], "CPU", 0)],
    );
    apply(
        &mut b,
        &metrics,
        0.,
        0,
        vec![event("BlockStored", &[2], "CPU", 0)],
    );
    a.clear(0);
    apply(
        &mut a,
        &metrics,
        10.,
        0,
        vec![event("BlockRemoved", &[1], "CPU", 0)],
    );
    assert_eq!(
        a.series[&(0, StorageTier::HostPinned, Some(0))]
            .lifetime
            .get_sample_count(),
        0
    );
    drop(a);
    assert_eq!(
        metrics
            .copies_resident
            .with_label_values(&["host_pinned", "0", "0"])
            .get(),
        1
    );
    drop(b);
    assert_eq!(
        metrics
            .copies_resident
            .with_label_values(&["host_pinned", "0", "0"])
            .get(),
        0
    );
}

#[test]
fn tier_aliases_match_and_nonlocal_or_other_ownership_is_excluded() {
    let metrics = metrics();
    let mut tracker = CopyLifetimeTracker::default();
    let mut remote = event("BlockStored", &[1], "GPU", 0);
    if let RawKvEvent::BlockStored { locality, .. } = &mut remote {
        *locality = Some(dynamo_kv_events::zmq_wire::Locality::Remote);
    }
    let mut owned = event("BlockStored", &[1], "GPU", 0);
    if let RawKvEvent::BlockStored { ownership, .. } = &mut owned {
        *ownership = Some("kvcr".to_string());
    }
    apply(
        &mut tracker,
        &metrics,
        1.,
        0,
        vec![remote, owned, event("BlockStored", &[1], "unrecognized", 0)],
    );
    assert!(tracker.series.is_empty());
    apply(
        &mut tracker,
        &metrics,
        1.,
        0,
        vec![event("BlockStored", &[1], "CPU", 0)],
    );
    apply(
        &mut tracker,
        &metrics,
        11.,
        0,
        vec![event("BlockRemoved", &[1], "CPU_PINNED", 0)],
    );
    assert_eq!(
        tracker.series[&(0, StorageTier::HostPinned, Some(0))]
            .lifetime
            .get_sample_sum(),
        10.
    );
}

#[test]
fn invalid_timestamp_invalidates_source_history() {
    let metrics = metrics();
    let mut tracker = CopyLifetimeTracker::default();
    for rank in 0..2 {
        apply(
            &mut tracker,
            &metrics,
            1.,
            rank,
            vec![event("BlockStored", &[42], "GPU", 0)],
        );
    }
    apply(
        &mut tracker,
        &metrics,
        f64::NAN,
        0,
        vec![event("BlockRemoved", &[42], "GPU", 0)],
    );
    assert_eq!(
        tracker.series[&(0, StorageTier::Device, Some(0))]
            .resident
            .get(),
        0
    );
    assert_eq!(
        tracker.series[&(1, StorageTier::Device, Some(0))]
            .resident
            .get(),
        1
    );
    apply(
        &mut tracker,
        &metrics,
        20.,
        0,
        vec![event("BlockRemoved", &[42], "GPU", 0)],
    );
    let series = &tracker.series[&(0, StorageTier::Device, Some(0))];
    assert_eq!(series.lifetime.get_sample_count(), 0);
    assert_eq!(series.outcomes[3].get(), 1);
    assert_eq!(series.outcomes[4].get(), 1);
    assert_eq!(series.outcomes[5].get(), 1);
}
