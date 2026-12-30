//! Formatting for timestamps already exposed by the server.

use std::fmt;

use jiff::{tz::Offset, Timestamp};
use serde::{Serialize, Serializer};

pub(crate) struct TimestampDisplay(pub Timestamp, pub TimestampSuffix);

pub(crate) enum TimestampSuffix {
    Zulu,
    Offset,
}

impl fmt::Display for TimestampDisplay {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let nanos = self.0.subsec_nanosecond();
        let precision = if nanos == 0 {
            0
        } else if nanos % 1_000_000 == 0 {
            3
        } else if nanos % 1_000 == 0 {
            6
        } else {
            9
        };
        match self.1 {
            TimestampSuffix::Zulu => write!(formatter, "{:.precision$}", self.0),
            TimestampSuffix::Offset => {
                write!(
                    formatter,
                    "{:.precision$}",
                    self.0.display_with_offset(Offset::UTC)
                )
            }
        }
    }
}

impl Serialize for TimestampDisplay {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

pub(crate) fn serialize_timestamp<S: Serializer>(
    timestamp: &Timestamp,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    TimestampDisplay(*timestamp, TimestampSuffix::Zulu).serialize(serializer)
}

pub(crate) fn serialize_optional_timestamp<S: Serializer>(
    timestamp: &Option<Timestamp>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    timestamp
        .map(|timestamp| TimestampDisplay(timestamp, TimestampSuffix::Zulu))
        .serialize(serializer)
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "wall_time_tests.rs"]
mod tests;
