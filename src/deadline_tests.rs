use super::*;
#[cfg(signal_fish_repository_tests)]
use std::future::Future;

#[cfg(signal_fish_repository_tests)]
pub(crate) async fn park_before_first_tick<F: std::future::Future>(
    mut future: std::pin::Pin<&mut F>,
) {
    std::future::poll_fn(|cx| {
        loop {
            let consume = tokio::task::consume_budget();
            tokio::pin!(consume);
            if consume.poll(cx).is_pending() {
                break;
            }
        }
        assert!(future.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
}

#[test]
fn representable_durations_keep_their_exact_absolute_instant() {
    let start = Instant::now();
    assert_eq!(
        after(start, Duration::from_secs(30)),
        Some(start + Duration::from_secs(30))
    );
}

#[test]
fn unrepresentable_durations_never_invert_into_immediate_expiry() {
    let start = Instant::now();
    let unrepresentable = Duration::from_secs(u64::MAX);

    assert_eq!(
        after(start, unrepresentable),
        None,
        "an overflowed duration is beyond the process lifetime"
    );
    assert!(
        saturating_after(start, unrepresentable) > start,
        "saturation must not turn an overflow into an already-expired instant"
    );
}

#[tokio::test(start_paused = true)]
async fn periodic_cadence_matches_tokio_including_missed_ticks() {
    for behavior in [
        MissedTickBehavior::Burst,
        MissedTickBehavior::Delay,
        MissedTickBehavior::Skip,
    ] {
        for lateness in [0, 5, 6, 10, 250] {
            let mut checked = interval(Duration::from_millis(100));
            let mut reference = tokio::time::interval(Duration::from_millis(100));
            checked.set_missed_tick_behavior(behavior);
            reference.set_missed_tick_behavior(behavior);
            tokio::time::advance(Duration::from_millis(lateness)).await;
            for _ in 0..4 {
                let (actual, expected) = tokio::join!(checked.tick(), reference.tick());
                assert_eq!(
                    actual, expected,
                    "{behavior:?}, initial lateness {lateness} ms"
                );
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn nonrepeating_period_ticks_once_then_remains_cancellable() {
    for period in [Duration::ZERO, Duration::MAX] {
        for behavior in [
            MissedTickBehavior::Burst,
            MissedTickBehavior::Delay,
            MissedTickBehavior::Skip,
        ] {
            let start = Instant::now();
            let mut timer = interval(period);
            timer.set_missed_tick_behavior(behavior);
            tokio::time::advance(Duration::from_millis(10)).await;
            assert_eq!(timer.tick().await, start);
            assert!(timer.next.is_none());
            for _ in 0..2 {
                assert!(tokio::time::timeout(Duration::from_millis(1), timer.tick())
                    .await
                    .is_err());
            }
        }
    }
}

/// Restarting a timer counts its first tick from the restart, not from when
/// the timer was made.
#[tokio::test(start_paused = true)]
async fn restart_counts_the_period_from_the_restart() {
    let mut timer = interval(Duration::from_secs(1));
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    tokio::time::advance(Duration::from_millis(950)).await;
    let restarted = Instant::now();
    timer.restart();
    assert!(
        tokio::time::timeout(Duration::from_millis(900), timer.tick())
            .await
            .is_err()
    );
    assert_eq!(timer.tick().await, restarted + Duration::from_secs(1));
    let mut overflow = interval(Duration::MAX);
    overflow.restart();
    assert!(overflow.next.is_none());
}

#[tokio::test(start_paused = true)]
async fn cancelled_tick_preserves_its_scheduled_deadline() {
    let mut timer = interval(Duration::from_secs(1));
    let start = timer.tick().await;
    assert!(
        tokio::time::timeout(Duration::from_millis(10), timer.tick())
            .await
            .is_err()
    );
    tokio::time::advance(Duration::from_millis(990)).await;
    assert_eq!(timer.tick().await, start + Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn skipped_ticks_handle_elapsed_nanoseconds_beyond_u64() {
    let mut timer = interval(Duration::from_secs(1_000_000_000_000));
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let elapsed = Duration::from_secs(20_000_000_000);
    assert!(elapsed.as_nanos() > u128::from(u64::MAX));
    assert_eq!(
        skipped_delay(elapsed, timer.period),
        timer.period.checked_sub(elapsed)
    );
}

#[tokio::test(start_paused = true)]
async fn boundary_period_preserves_representable_skip_and_burst_deadlines() {
    let scheduled = Instant::now();
    let maximum = saturating_after(scheduled, Duration::MAX);
    let mut timer = interval(maximum.duration_since(scheduled));
    let delayed = scheduled + Duration::from_millis(10);
    for behavior in [MissedTickBehavior::Burst, MissedTickBehavior::Skip] {
        timer.set_missed_tick_behavior(behavior);
        assert_eq!(timer.next_deadline(scheduled, delayed), Some(maximum));
        assert_eq!(timer.next_deadline(maximum, maximum), None);
    }
    timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    assert_eq!(timer.next_deadline(scheduled, delayed), None);
}
