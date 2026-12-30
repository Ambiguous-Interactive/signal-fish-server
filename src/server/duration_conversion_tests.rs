use super::*;

#[test]
fn extreme_std_duration_saturates_without_panicking() {
    let converted = std::panic::catch_unwind(|| signed_duration_from_std(Duration::MAX));
    assert_eq!(converted.ok(), Some(jiff::SignedDuration::MAX));
}
