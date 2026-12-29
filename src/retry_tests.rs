use super::*;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc as StdArc;

#[tokio::test]
async fn test_successful_operation() {
    let executor = RetryExecutor::new(RetryConfig::default());

    let result = executor
        .execute("test", || async { Ok::<i32, anyhow::Error>(42) })
        .await;

    assert!(result.is_ok());
    assert_eq!(result.unwrap(), 42);
}

// Miri skips these executor paths: their interpreted cost is dominated
// by tokio timer/jitter machinery, not by anything they assert (plain
// Ok/Err outcomes over safe code). Native CI covers them.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn test_retry_until_success() {
    let counter = StdArc::new(AtomicU32::new(0));
    let executor = RetryExecutor::new(RetryConfig::fast());

    let counter_clone = counter.clone();
    let result = executor
        .execute("test_retry", move || {
            let counter = counter_clone.clone();
            async move {
                let attempt = counter.fetch_add(1, Ordering::Relaxed) + 1;
                if attempt < 3 {
                    Err(anyhow::anyhow!("unique_violation: test error"))
                } else {
                    Ok(attempt)
                }
            }
        })
        .await;

    assert!(result.is_ok());
    assert_eq!(result.unwrap(), 3);
    assert_eq!(counter.load(Ordering::Relaxed), 3);
}

// Miri skips these executor paths: their interpreted cost is dominated
// by tokio timer/jitter machinery, not by anything they assert (plain
// Ok/Err outcomes over safe code). Native CI covers them.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn test_max_attempts_exceeded() {
    let executor = RetryExecutor::new(RetryConfig {
        max_attempts: 2,
        ..RetryConfig::fast()
    });

    let result = executor
        .execute("test_fail", || async {
            Err::<i32, anyhow::Error>(anyhow::anyhow!("unique_violation: persistent error"))
        })
        .await;

    assert!(result.is_err());
}

// Miri skips these executor paths: their interpreted cost is dominated
// by tokio timer/jitter machinery, not by anything they assert (plain
// Ok/Err outcomes over safe code). Native CI covers them.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn test_non_retryable_error() {
    let executor = RetryExecutor::new(RetryConfig::fast());

    let result = executor
        .execute("test_non_retryable", || async {
            Err::<i32, anyhow::Error>(anyhow::anyhow!("validation error: not retryable"))
        })
        .await;

    assert!(result.is_err());
}

#[tokio::test]
async fn test_custom_retry_condition() {
    let counter = StdArc::new(AtomicU32::new(0));
    let executor = RetryExecutor::new(RetryConfig::fast());

    let counter_clone = counter.clone();
    let result = executor
        .execute_with_condition(
            "test_custom",
            move || {
                let counter = counter_clone.clone();
                async move {
                    let attempt = counter.fetch_add(1, Ordering::Relaxed) + 1;
                    if attempt < 2 {
                        Err(anyhow::anyhow!("custom retryable error"))
                    } else {
                        Ok(attempt)
                    }
                }
            },
            |error| error.to_string().contains("custom retryable"),
        )
        .await;

    assert!(result.is_ok());
    assert_eq!(result.unwrap(), 2);
}

#[test]
fn retry_delay_caps_the_complete_jittered_sleep() {
    let cases = [
        (
            "backoff reaches cap before jitter",
            RetryConfig {
                max_delay: Duration::from_secs(5),
                backoff_multiplier: 2.0,
                jitter_factor: 0.2,
                ..RetryConfig::persistent()
            },
            Duration::from_secs(4),
            1.0,
            Duration::from_secs(5),
        ),
        (
            "jitter consumes only remaining headroom",
            RetryConfig {
                max_delay: Duration::from_secs(1),
                backoff_multiplier: 1.0,
                jitter_factor: 1.0,
                ..RetryConfig::default()
            },
            Duration::from_millis(750),
            1.0,
            Duration::from_secs(1),
        ),
        (
            "jitter factor applies before remaining headroom cap",
            RetryConfig {
                max_delay: Duration::from_secs(5),
                backoff_multiplier: 1.0,
                jitter_factor: 0.2,
                ..RetryConfig::default()
            },
            Duration::from_secs(4),
            1.0,
            Duration::from_millis(4_800),
        ),
        (
            "ordinary jitter remains additive",
            RetryConfig {
                max_delay: Duration::from_secs(1),
                backoff_multiplier: 2.0,
                jitter_factor: 0.5,
                ..RetryConfig::default()
            },
            Duration::from_millis(100),
            1.0,
            Duration::from_millis(300),
        ),
        (
            "sub-millisecond precision is preserved",
            RetryConfig {
                max_delay: Duration::from_secs(1),
                backoff_multiplier: 2.0,
                jitter_factor: 0.0,
                ..RetryConfig::default()
            },
            Duration::from_micros(250),
            0.0,
            Duration::from_micros(500),
        ),
        (
            "fractional backoff may decrease a delay at the cap",
            RetryConfig {
                max_delay: Duration::from_secs(5),
                backoff_multiplier: 0.5,
                jitter_factor: 0.0,
                ..RetryConfig::default()
            },
            Duration::from_secs(5),
            0.0,
            Duration::from_millis(2_500),
        ),
        (
            "duration overflow saturates at cap",
            RetryConfig {
                max_delay: Duration::from_secs(5),
                backoff_multiplier: f64::MAX,
                jitter_factor: 1.0,
                ..RetryConfig::default()
            },
            Duration::MAX,
            1.0,
            Duration::from_secs(5),
        ),
    ];

    for (context, config, current, fraction, expected) in cases {
        assert_eq!(
            bounded_next_delay(&config, current, fraction),
            expected,
            "{context}"
        );
    }
}

#[test]
fn retry_initial_delay_respects_the_configured_maximum() {
    let config = RetryConfig {
        initial_delay: Duration::from_secs(6),
        max_delay: Duration::from_secs(5),
        ..RetryConfig::persistent()
    };
    assert_eq!(bounded_initial_delay(&config), Duration::from_secs(5));
}

#[test]
fn test_race_condition_detection() {
    let race_error = anyhow::anyhow!("unique_violation: room code already exists");
    assert!(is_race_condition_error(&race_error));

    let temp_error = anyhow::anyhow!("connection timeout");
    assert!(!is_race_condition_error(&temp_error));
    assert!(is_temporary_connection_error(&temp_error));
}
