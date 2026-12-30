use serde_json::json;

use super::*;

#[test]
fn delivery_class_and_gap_reason_tokens_are_stable() {
    let class_cases = [
        (DeliveryClass::Reliable, "reliable"),
        (DeliveryClass::Latest, "latest"),
        (DeliveryClass::Volatile, "volatile"),
    ];
    for (value, token) in class_cases {
        let encoded = serde_json::to_value(value).expect("serialize delivery class");
        assert_eq!(encoded, json!(token));
        assert_eq!(
            serde_json::from_value::<DeliveryClass>(encoded).expect("deserialize delivery class"),
            value
        );
    }

    let reason_cases = [
        (DeliveryGapReason::LatestSuperseded, "latest_superseded"),
        (DeliveryGapReason::LatestDroppedFull, "latest_dropped_full"),
        (DeliveryGapReason::VolatileDropped, "volatile_dropped"),
        (DeliveryGapReason::UnsupportedFormat, "unsupported_format"),
    ];
    for (value, token) in reason_cases {
        let encoded = serde_json::to_value(value).expect("serialize gap reason");
        assert_eq!(encoded, json!(token));
        assert_eq!(
            serde_json::from_value::<DeliveryGapReason>(encoded).expect("deserialize gap reason"),
            value
        );
    }
}

#[test]
fn delivery_report_round_trips_exact_ranges_and_all_terminal_buckets() {
    let report = DeliveryReportPayload {
        per_class: DeliveryCountersByClass {
            reliable: ReliableDeliveryCounters {
                delivered: 10,
                abandoned: 1,
                unsupported_format: 2,
            },
            latest: LatestDeliveryCounters {
                delivered: 20,
                superseded: 3,
                dropped_full: 4,
                abandoned: 5,
                unsupported_format: 6,
            },
            volatile: VolatileDeliveryCounters {
                delivered: 30,
                dropped: 7,
                abandoned: 8,
                unsupported_format: 9,
            },
        },
        gaps: vec![DeliveryGap {
            from_player: PlayerId::from_u128(1),
            epoch: 2,
            from_seq: 11,
            to_seq: 14,
            reason: DeliveryGapReason::LatestSuperseded,
        }],
    };

    let encoded = serde_json::to_value(&report).expect("serialize delivery report");
    assert_eq!(
        encoded,
        json!({
            "per_class": {
                "reliable": {
                    "delivered": 10,
                    "abandoned": 1,
                    "unsupported_format": 2
                },
                "latest": {
                    "delivered": 20,
                    "superseded": 3,
                    "dropped_full": 4,
                    "abandoned": 5,
                    "unsupported_format": 6
                },
                "volatile": {
                    "delivered": 30,
                    "dropped": 7,
                    "abandoned": 8,
                    "unsupported_format": 9
                }
            },
            "gaps": [{
                "from_player": "00000000-0000-0000-0000-000000000001",
                "epoch": 2,
                "from_seq": 11,
                "to_seq": 14,
                "reason": "latest_superseded"
            }]
        })
    );
    assert_eq!(
        serde_json::from_value::<DeliveryReportPayload>(encoded)
            .expect("deserialize delivery report"),
        report
    );
}

#[test]
fn reliable_is_the_default_and_empty_gap_list_is_omitted() {
    assert_eq!(DeliveryClass::default(), DeliveryClass::Reliable);
    let encoded =
        serde_json::to_value(DeliveryReportPayload::default()).expect("serialize default report");
    assert!(encoded.get("gaps").is_none());
}
