use super::*;

#[test]
fn test_all_error_codes_have_descriptions() {
    let mut seen = std::collections::BTreeSet::new();
    for error_code in ErrorCode::ALL {
        assert!(
            seen.insert(format!("{error_code:?}")),
            "ErrorCode::ALL repeats ErrorCode::{error_code:?}"
        );
        let description = error_code.description();
        assert!(
            !description.is_empty(),
            "ErrorCode::{error_code:?} has empty description"
        );
        assert!(
            description.len() > 10,
            "ErrorCode::{error_code:?} has suspiciously short description: '{description}'"
        );
    }
    assert_eq!(seen.len(), ErrorCode::ALL.len());
    for code in ErrorCode::NON_EMITTED {
        assert!(
            seen.contains(&format!("{code:?}")),
            "ErrorCode::NON_EMITTED entry ErrorCode::{code:?} is missing from ErrorCode::ALL"
        );
    }
}

#[test]
fn non_emitted_error_codes_remain_serializable_and_decodable() {
    assert_eq!(ErrorCode::NON_EMITTED.len(), 6);
    for code in ErrorCode::NON_EMITTED {
        let wire = serde_json::to_string(code).unwrap();
        assert_eq!(serde_json::from_str::<ErrorCode>(&wire).unwrap(), *code);
    }
}

#[test]
fn test_display_uses_description() {
    let error = ErrorCode::RoomNotFound;
    let display_output = format!("{error}");
    let description_output = error.description();
    assert_eq!(display_output, description_output);
}

#[test]
fn test_sample_descriptions() {
    // Verify a few specific descriptions to ensure they're actionable
    assert!(ErrorCode::InvalidToken
        .description()
        .contains("authentication token"));
    assert!(ErrorCode::RoomFull.description().contains("maximum"));
    assert!(ErrorCode::RateLimitExceeded
        .description()
        .contains("Too many requests"));
    assert!(ErrorCode::AuthorityConflict
        .description()
        .contains("currently holds authority"));
}

#[test]
fn descriptions_name_every_audited_emission_cause() {
    for (code, fragments) in [
        (
            ErrorCode::Unauthorized,
            &["token-binding", "binary envelope"][..],
        ),
        (
            ErrorCode::UnsupportedGameDataFormat,
            &["falls back to JSON", "recipient's negotiated format"][..],
        ),
        (
            ErrorCode::UnsupportedTransport,
            &["signaling", "mesh promotion"][..],
        ),
        (
            ErrorCode::SignalTargetNotFound,
            &[
                "cannot signal yourself",
                "not in your room",
                "does not support WebRTC",
            ][..],
        ),
        (ErrorCode::AlreadyInRoom, &["player", "spectator"][..]),
        (
            ErrorCode::RoomFull,
            &["maximum player capacity", "sender-index"][..],
        ),
        (
            ErrorCode::MaxRoomsPerGameExceeded,
            &["game", "application", "server"][..],
        ),
        (
            ErrorCode::InvalidMaxPlayers,
            &["server limits", "application limit"][..],
        ),
        (ErrorCode::TooManyConnections, &["address", "server"][..]),
        (
            ErrorCode::ReconnectionFailed,
            &["reconnection may be disabled", "could not restore"][..],
        ),
        (
            ErrorCode::Kicked,
            &["4007", "reconnection is not offered"][..],
        ),
    ] {
        let description = code.description();
        for fragment in fragments {
            assert!(
                description.contains(fragment),
                "ErrorCode::{code:?} description must name `{fragment}`: {description}"
            );
        }
    }
}

#[test]
fn corrected_descriptions_match_their_emission_sites() {
    for (code, expected) in [
        (
            ErrorCode::AuthorityNotSupported,
            "The room was created with supports_authority: false, so no member can ever hold authority.",
        ),
        (
            ErrorCode::SpectatorNotAllowed,
            "You are seated in a player room. Leave the current player room before joining as a spectator.",
        ),
        (
            ErrorCode::SpectatorJoinFailed,
            "Failed to join as a spectator. The client is already spectating, the connection closed or was replaced, the join response could not be delivered, or admission failed unexpectedly.",
        ),
    ] {
        assert_eq!(code.description(), expected, "ErrorCode::{code:?}");
    }
}

#[test]
fn test_serialization_unchanged() {
    // Ensure adding descriptions doesn't change serialization
    let error = ErrorCode::RoomNotFound;
    let json = serde_json::to_string(&error).unwrap();
    assert_eq!(json, "\"ROOM_NOT_FOUND\"");
}

#[test]
fn invalid_delivery_class_uses_the_append_only_wire_token() {
    let encoded = serde_json::to_string(&ErrorCode::InvalidDeliveryClass).unwrap();
    assert_eq!(encoded, "\"INVALID_DELIVERY_CLASS\"");
    assert_eq!(
        serde_json::from_str::<ErrorCode>(&encoded).unwrap(),
        ErrorCode::InvalidDeliveryClass
    );
}
