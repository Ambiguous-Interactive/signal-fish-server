use super::*;

fn logging_from_json(json: &str) -> Result<LoggingConfig, serde_json::Error> {
    serde_json::from_str(json)
}

/// An unrecognized level string is a hard error naming the knob value —
/// the same treatment `logging.rotation` gets — never a silent revert to
/// the default level (the loader's present-but-invalid contract).
#[test]
fn invalid_log_level_string_is_a_hard_error() {
    let error = logging_from_json(r#"{"level":"warng"}"#)
        .expect_err("unknown level string is a hard error");
    assert!(
        error.to_string().contains("invalid log level"),
        "error must name the invalid level: {error}"
    );
}

/// A non-string level value is a type error, not a silent `None` with no
/// diagnostic.
#[test]
fn non_string_log_level_is_a_type_error() {
    logging_from_json(r#"{"level":7}"#).expect_err("numeric level is a type error");
    logging_from_json(r#"{"level":true}"#).expect_err("boolean level is a type error");
}

/// Case/whitespace tolerance and the documented aliases survive the
/// strict parse; absent and explicit `null` both stay `None`.
#[test]
fn log_level_aliases_and_case_are_still_accepted() {
    assert_eq!(
        logging_from_json(r#"{"level":" WARNING "}"#)
            .expect("trimmed alias parses")
            .level,
        Some(LogLevel::Warn)
    );
    assert_eq!(
        logging_from_json(r#"{"level":"err"}"#)
            .expect("err alias parses")
            .level,
        Some(LogLevel::Error)
    );
    assert_eq!(
        logging_from_json(r#"{}"#)
            .expect("absent level parses")
            .level,
        None
    );
    assert_eq!(
        logging_from_json(r#"{"level":null}"#)
            .expect("explicit null parses")
            .level,
        None
    );
}
