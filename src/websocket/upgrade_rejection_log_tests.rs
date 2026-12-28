use super::*;
use std::net::{Ipv4Addr, Ipv6Addr};

fn ipv4(octets: [u8; 4]) -> IpAddr {
    IpAddr::V4(Ipv4Addr::from(octets))
}

fn ipv4_from_index(index: u32) -> IpAddr {
    IpAddr::V4(Ipv4Addr::from(index))
}

fn ipv6(segment: u16) -> IpAddr {
    IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, segment))
}

#[track_caller]
fn assert_emission(
    throttle: &UpgradeRejectionLogThrottle,
    peer_ip: IpAddr,
    outcome: &'static str,
    now: Instant,
    expected: Option<UpgradeRejectionLogEmission>,
    context: &str,
) {
    assert_eq!(
        throttle.record_at(peer_ip, outcome, now),
        expected,
        "{context}"
    );
}

/// Data-driven, sleep-free: one source emits its first rejection,
/// suppresses everything inside its quiet period (counting the
/// suppressions), summarizes them at the next boundary, and starts a
/// fresh quiet period.
#[test]
fn upgrade_rejection_throttle_emits_first_and_window_summaries() {
    let throttle = UpgradeRejectionLogThrottle::new();
    let start = Instant::now();
    let peer = ipv4([192, 0, 2, 7]);
    let step = UPGRADE_REJECTION_LOG_MIN_INTERVAL / 4;

    assert_emission(
        &throttle,
        peer,
        "rejected_origin",
        start,
        Some(UpgradeRejectionLogEmission::First),
        "the first rejection from a source is always emitted",
    );

    // Three suppressed rejections inside the quiet period...
    for offset in [1 * step, 2 * step, 3 * step] {
        assert_emission(
            &throttle,
            peer,
            "rejected_origin",
            start + offset,
            None,
            "rejections inside the quiet period must be suppressed",
        );
    }

    // ...then the boundary emission carries their count.
    let boundary = start + UPGRADE_REJECTION_LOG_MIN_INTERVAL;
    assert_emission(
        &throttle,
        peer,
        "rejected_origin",
        boundary,
        Some(UpgradeRejectionLogEmission::WithSuppressedCount { suppressed: 3 }),
        "the first post-window emission must summarize suppressed repeats",
    );

    // The quiet period restarts after a summary emission; an immediate
    // repeat is suppressed again rather than double-counted.
    assert_emission(
        &throttle,
        peer,
        "rejected_origin",
        boundary + Duration::from_secs(1),
        None,
        "the summary emission starts a fresh quiet period",
    );
    assert_emission(
        &throttle,
        peer,
        "rejected_origin",
        boundary + UPGRADE_REJECTION_LOG_MIN_INTERVAL,
        Some(UpgradeRejectionLogEmission::WithSuppressedCount { suppressed: 1 }),
        "the next boundary carries exactly the repeats since the summary",
    );
}

/// Distinct peers and outcomes each keep their own first warning: an
/// active attacker cannot merge victims or outcomes into one line, and
/// one noisy source cannot silence another.
#[test]
fn distinct_peers_and_outcomes_throttle_independently() {
    let throttle = UpgradeRejectionLogThrottle::new();
    let start = Instant::now();
    let attacker = ipv4([203, 0, 113, 10]);
    let victim_a = ipv4([198, 51, 100, 21]);
    let victim_b = ipv6(0x42);

    for (peer_ip, context) in [
        (attacker, "attacker emits the very first warning"),
        (
            victim_a,
            "a distinct peer emits its own first warning immediately",
        ),
        (
            victim_b,
            "an IPv6 peer also emits its own first warning immediately",
        ),
    ] {
        assert_emission(
            &throttle,
            peer_ip,
            "rejected_draining",
            start,
            Some(UpgradeRejectionLogEmission::First),
            context,
        );
    }

    assert_emission(
        &throttle,
        attacker,
        "rejected_token_binding_offer",
        start + Duration::from_secs(30),
        Some(UpgradeRejectionLogEmission::First),
        "a different outcome from the same peer keeps its own window",
    );
    assert_emission(
        &throttle,
        attacker,
        "rejected_draining",
        start + Duration::from_secs(31),
        None,
        "the attacker's original outcome stays throttled by the others",
    );
}

/// At capacity, expired windows are reclaimed before any live window is
/// evicted, so steady-state churn never disturbs actively warning sources.
// Miri skips the full-capacity (4096-source) eviction scenarios: they are
// pure safe-code HashMap bookkeeping whose cost under the interpreter is
// minutes each, with no unsafe or concurrency to check. Native CI runs
// them at production capacity.
#[test]
#[cfg_attr(miri, ignore)]
fn expired_windows_are_reclaimed_before_live_eviction() {
    let capacity =
        u32::try_from(UPGRADE_REJECTION_LOG_MAX_TRACKED_SOURCES).expect("capacity fits u32");
    let throttle = UpgradeRejectionLogThrottle::new();
    let start = Instant::now();
    for index in 0..capacity {
        assert_emission(
            &throttle,
            ipv4_from_index(index),
            "rejected_origin",
            start,
            Some(UpgradeRejectionLogEmission::First),
            "capacity fill emits one first warning per fresh source",
        );
    }

    // After the quiet period every stored window is expired, so inserting
    // one more source reclaims them instead of evicting a live neighbor.
    let after_expiry = start + UPGRADE_REJECTION_LOG_MIN_INTERVAL + Duration::from_secs(1);
    assert_emission(
        &throttle,
        ipv6(0xffff),
        "rejected_origin",
        after_expiry,
        Some(UpgradeRejectionLogEmission::First),
        "insertion past capacity succeeds via expired-window reclaim",
    );
    assert_emission(
        &throttle,
        ipv4_from_index(0),
        "rejected_origin",
        after_expiry + Duration::from_secs(1),
        Some(UpgradeRejectionLogEmission::First),
        "an expired source starts a fresh window instead of resuming suppression",
    );

    // Live windows are untouched: a surviving source still summarizes on
    // schedule even though two other sources were admitted around it.
    assert_emission(
        &throttle,
        ipv6(0xffff),
        "rejected_origin",
        after_expiry + UPGRADE_REJECTION_LOG_MIN_INTERVAL,
        Some(UpgradeRejectionLogEmission::WithSuppressedCount { suppressed: 0 }),
        "an unchallenged window summarizes zero suppressed repeats at its boundary",
    );
}

/// When no window has expired, capacity eviction deterministically drops
/// the least recently useful live window and memory stays bounded.
// Miri skips the full-capacity (4096-source) eviction scenarios: they are
// pure safe-code HashMap bookkeeping whose cost under the interpreter is
// minutes each, with no unsafe or concurrency to check. Native CI runs
// them at production capacity.
#[test]
#[cfg_attr(miri, ignore)]
fn capacity_eviction_drops_the_oldest_live_window_when_none_expired() {
    let capacity =
        u32::try_from(UPGRADE_REJECTION_LOG_MAX_TRACKED_SOURCES).expect("capacity fits u32");
    let throttle = UpgradeRejectionLogThrottle::new();
    let start = Instant::now();
    for index in 0..capacity {
        assert_emission(
            &throttle,
            ipv4_from_index(index),
            "rejected_origin",
            start,
            Some(UpgradeRejectionLogEmission::First),
            "capacity fill emits one first warning per fresh source",
        );
    }

    // Every window is live, so this insertion must evict exactly the
    // oldest emitter (tie-broken by smallest source key) instead of
    // growing the map or panicking.
    assert_emission(
        &throttle,
        ipv6(0x1234),
        "rejected_origin",
        start + Duration::from_secs(1),
        Some(UpgradeRejectionLogEmission::First),
        "insertion past full capacity still emits a bounded first warning",
    );

    // The evicted oldest source lost its window entirely: it restarts
    // with a fresh first emission rather than a boundary summary.
    assert_emission(
        &throttle,
        ipv4_from_index(0),
        "rejected_origin",
        start + Duration::from_secs(2),
        Some(UpgradeRejectionLogEmission::First),
        "eviction resets the source instead of preserving stale suppression",
    );

    // A survivor keeps its window: its repeat is suppressed even though
    // two other sources were admitted around it.
    assert_emission(
        &throttle,
        ipv4_from_index(capacity - 1),
        "rejected_origin",
        start + Duration::from_secs(3),
        None,
        "non-evicted survivors remain throttled within their quiet period",
    );
}

/// Mixed live and expired windows at capacity: reclaiming expired
/// windows must spare a live neighbor that just crossed its boundary,
/// so an insertion-heavy flood cannot reset actively warning sources.
// Miri skips the full-capacity (4096-source) eviction scenarios: they are
// pure safe-code HashMap bookkeeping whose cost under the interpreter is
// minutes each, with no unsafe or concurrency to check. Native CI runs
// them at production capacity.
#[test]
#[cfg_attr(miri, ignore)]
fn mixed_capacity_reclaim_spares_refreshed_live_windows() {
    let capacity =
        u32::try_from(UPGRADE_REJECTION_LOG_MAX_TRACKED_SOURCES).expect("capacity fits u32");
    let throttle = UpgradeRejectionLogThrottle::new();
    let start = Instant::now();
    for index in 0..capacity {
        assert_emission(
            &throttle,
            ipv4_from_index(index),
            "rejected_origin",
            start,
            Some(UpgradeRejectionLogEmission::First),
            "capacity fill emits one first warning per fresh source",
        );
    }

    // Cross the quiet period, then re-emit exactly one source so its
    // boundary summary restarts a live 60-second window while every
    // other stored window ages out.
    let survivor = ipv4_from_index(capacity - 1);
    let after_expiry = start + UPGRADE_REJECTION_LOG_MIN_INTERVAL + Duration::from_secs(1);
    assert_emission(
        &throttle,
        survivor,
        "rejected_origin",
        after_expiry,
        Some(UpgradeRejectionLogEmission::WithSuppressedCount { suppressed: 0 }),
        "the refreshed source summarizes its unchallenged window at the boundary",
    );

    // Inserting a fresh source now must reclaim only the stale windows...
    assert_emission(
        &throttle,
        ipv6(0xabcd),
        "rejected_origin",
        after_expiry + Duration::from_secs(1),
        Some(UpgradeRejectionLogEmission::First),
        "the fresh source is admitted via expired-window reclaim",
    );

    // ...leaving the refreshed live window fully intact: its repeat
    // inside the new quiet period stays suppressed instead of restarting
    // as a first emission.
    assert_emission(
        &throttle,
        survivor,
        "rejected_origin",
        after_expiry + Duration::from_secs(2),
        None,
        "reclaim must not disturb the live window's quiet period",
    );

    // A reclaimed stale peer restarts cleanly rather than resuming its
    // pre-expiry suppression state.
    assert_emission(
        &throttle,
        ipv4_from_index(0),
        "rejected_origin",
        after_expiry + Duration::from_secs(3),
        Some(UpgradeRejectionLogEmission::First),
        "a reclaimed expired source starts a fresh first-emission window",
    );
}
