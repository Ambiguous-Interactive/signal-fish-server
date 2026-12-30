use super::*;

#[test]
fn timestamp_display_preserves_wire_precision_and_suffix() {
    for (input, zulu, offset) in [
        (
            "2024-01-02T03:04:05Z",
            "2024-01-02T03:04:05Z",
            "2024-01-02T03:04:05+00:00",
        ),
        (
            "2024-01-02T03:04:05.1Z",
            "2024-01-02T03:04:05.100Z",
            "2024-01-02T03:04:05.100+00:00",
        ),
        (
            "1969-12-31T23:59:59.1234Z",
            "1969-12-31T23:59:59.123400Z",
            "1969-12-31T23:59:59.123400+00:00",
        ),
        (
            "2024-01-02T03:04:05.1234567Z",
            "2024-01-02T03:04:05.123456700Z",
            "2024-01-02T03:04:05.123456700+00:00",
        ),
    ] {
        let timestamp: Timestamp = input.parse().unwrap();
        assert_eq!(
            TimestampDisplay(timestamp, TimestampSuffix::Offset).to_string(),
            offset
        );
        let json =
            serde_json::to_string(&TimestampDisplay(timestamp, TimestampSuffix::Zulu)).unwrap();
        assert_eq!(json, format!("\"{zulu}\""));
        assert_eq!(serde_json::from_str::<Timestamp>(&json).unwrap(), timestamp);
    }
}
