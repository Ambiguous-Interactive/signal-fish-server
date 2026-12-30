use super::constant_time_eq;

#[test]
fn equal_strings_match() {
    assert!(constant_time_eq("s3cr3t-token", "s3cr3t-token"));
    assert!(constant_time_eq("", ""));
}

#[test]
fn different_content_same_length_does_not_match() {
    assert!(!constant_time_eq("abcdef", "abcdeg"));
    assert!(!constant_time_eq("abcdef", "zbcdef"));
}

#[test]
fn different_length_does_not_match() {
    assert!(!constant_time_eq("abc", "abcd"));
    assert!(!constant_time_eq("abcd", "abc"));
    assert!(!constant_time_eq("token", ""));
}
