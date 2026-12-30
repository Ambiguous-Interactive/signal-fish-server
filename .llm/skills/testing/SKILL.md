---
name: testing
description: >-
  Design comprehensive Rust tests, actionable assertions, CI coverage, property tests, fuzzing,
  benchmarks, and test tooling. Use whenever production or infrastructure behavior changes, a
  regression needs reproduction, or test quality is under review.
---

# Testing Core Patterns

Read [MSRV Error Message Example](references/example-msrv-error-message.md) when writing a
multi-source consistency assertion that must report actionable expected and observed values.

## When to Use

- Writing unit, integration, or end-to-end tests
- Choosing between test approaches (table-driven, data-driven)
- Setting up async test infrastructure
- Implementing mocks or test doubles
- Testing error paths and edge cases
- Debugging flaky or failing tests

---

## When NOT to Use

- Configuring testing tools or frameworks (see [Testing Tools And Frameworks](references/tools-and-frameworks.md))
- Production error handling (see [Error Handling Guide](../error-handling-guide/SKILL.md))
- Benchmark-specific setup (see [Rust Performance Optimization](../rust-performance-optimization/SKILL.md))
- CI config validation tests (see [Test Fixture Structure](../test-fixtures/SKILL.md))

---

## TL;DR

- Every change requires tests: happy path, error paths, edge cases, and concurrency.
- Use `#[tokio::test]` for async tests, table-driven tests for validation functions.
- Test names follow `test_<unit>_<condition>_<expected_behavior>` convention.
- Run tests with `cargo nextest` for parallel execution and better output.

> **Note:** In test code, `.unwrap()` and `.expect()` are acceptable — test panics indicate test failures.
> The strict anti-unwrap policy applies only to production code in `src/`.

---

## Unit Testing Patterns

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_code_validates_length() {
        assert!(RoomCode::new("ABC123").is_ok());
        assert!(RoomCode::new("AB").is_err());
        assert!(RoomCode::new("").is_err());
        assert!(RoomCode::new("ABCDEFGHIJ").is_err());
    }

    #[test]
    fn room_code_rejects_invalid_chars() {
        assert!(RoomCode::new("ABC 23").is_err());  // Space
        assert!(RoomCode::new("ABC!23").is_err());   // Punctuation
        assert!(RoomCode::new("ABC\n23").is_err());  // Newline
    }

    #[test]
    fn room_code_normalizes_to_uppercase() {
        let code = RoomCode::new("abc123").unwrap();
        assert_eq!(code.as_str(), "ABC123");
    }
}
```

### Test Naming Convention

```text
test_<unit>_<condition>_<expected_behavior>
```

```rust
#[test] fn room_code_empty_input_returns_invalid_length() { ... }
#[test] fn player_join_room_full_returns_room_full_error() { ... }
#[test] fn broadcast_no_recipients_succeeds_silently() { ... }
```

---

## Data-Driven / Table-Driven Tests

```rust
#[test]
fn test_room_code_validation() {
    let cases = [
        ("ABC123", true, "valid alphanumeric"),
        ("abc123", true, "lowercase normalized"),
        ("AB CD", false, "contains space"),
        ("ABC12", false, "too short"),
        ("", false, "empty"),
        ("ÄÖÜ123", false, "non-ascii"),
    ];

    for (input, expected_valid, desc) in cases {
        let result = RoomCode::new(input);
        assert_eq!(
            result.is_ok(), expected_valid,
            "Case '{desc}': input={input:?}, result={result:?}"
        );
    }
}
```

Include a `desc` string in every case for clear failure messages.

---

## Testing Async Code

```rust
#[tokio::test]
async fn test_websocket_message_handling() {
    let server = TestServer::start().await;
    let mut client = server.connect_ws().await;
    client.send(Message::text(r#"{"type":"ping"}"#)).await.unwrap();

    let response = tokio::time::timeout(Duration::from_secs(5), client.next())
        .await.expect("Timed out").expect("Stream ended").expect("WS error");
    assert_eq!(response, Message::text(r#"{"type":"pong"}"#));
}

// When filtering/skipping messages, use one absolute deadline for the whole
// wait, e.g. `timeout_at(deadline, client.next())` inside the loop. Do not
// restart a relative timeout after each unrelated frame.

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_concurrent_joins() {
    let server = TestServer::start().await;
    let room = server.create_room(4).await;

    let handles: Vec<_> = (0..4).map(|_| {
        let code = room.code.clone();
        let srv = server.clone();
        tokio::spawn(async move { srv.join_room(&code).await })
    }).collect();

    let results: Vec<_> = futures::future::join_all(handles).await
        .into_iter().map(|r| r.unwrap()).collect();
    assert!(results.iter().all(|r| r.is_ok()));
}
```

---

## Mocking and Test Doubles

```rust
struct MockDatabase {
    rooms: HashMap<String, Room>,
    should_fail: bool,
}

#[async_trait]
impl Database for MockDatabase {
    async fn find_room(&self, code: &str) -> Result<Option<Room>, DbError> {
        if self.should_fail { return Err(DbError::ConnectionFailed); }
        Ok(self.rooms.get(code).cloned())
    }
    async fn save_room(&self, _room: &Room) -> Result<(), DbError> {
        if self.should_fail { return Err(DbError::ConnectionFailed); }
        Ok(())
    }
}

#[tokio::test]
async fn test_join_room_db_failure() {
    let db = MockDatabase { rooms: HashMap::new(), should_fail: true };
    let server = GameServer::new(Box::new(db));
    assert!(matches!(server.join_room("ABC123").await, Err(JoinError::Internal(_))));
}
```

---

## Testing Error Paths and Edge Cases

```rust
#[tokio::test]
async fn test_join_after_room_deleted() {
    let server = TestServer::start().await;
    let room = server.create_room(4).await;
    server.delete_room(&room.code).await.unwrap();
    assert!(matches!(server.join_room(&room.code).await, Err(JoinError::RoomNotFound { .. })));
}

#[tokio::test]
async fn test_double_join_same_player() {
    let server = TestServer::start().await;
    let room = server.create_room(4).await;
    let player = server.create_player().await;
    server.join_room_as(&room.code, &player).await.unwrap();
    assert!(matches!(server.join_room_as(&room.code, &player).await, Err(JoinError::AlreadyJoined)));
}
```

Always test: empty collections, Unicode input, zero-value parameters, concurrent access.

---

## Test Organization

Unit tests: repository-only `*_tests.rs` files behind `#[cfg(all(test, signal_fish_repository_tests))]` and `#[path = "..."]`; no inline test modules in shipped `src/`.
Integration tests: `tests/` directory. Share utilities via `tests/common/mod.rs`.

---

## Testing Concurrent Code

```rust
#[tokio::test(flavor = "multi_thread")]
async fn test_no_data_race_on_room_state() {
    let server = Arc::new(TestServer::start().await);
    let room = server.create_room(100).await;
    let mut set = tokio::task::JoinSet::new();

    for _ in 0..50 {
        let (srv, code) = (Arc::clone(&server), room.code.clone());
        set.spawn(async move { srv.join_room(&code).await });
    }

    while let Some(result) = set.join_next().await {
        result.expect("Task panicked");
    }
}
```

---

## Script Output Assertion Specificity

For `must_not_contain` assertions, use error-line-specific prefixes (e.g.,
`"  - Cargo.lock"`) not bare substrings. See [CI CD Troubleshooting Scripts](../ci-cd-troubleshooting/references/scripts-and-tests.md).

---

## Regression Testing Discipline

```text
1. Bug reported → write a failing test FIRST
2. Fix the bug → test passes
3. Test stays forever → prevents regression
```

Pin every transition state: a rewrite that self-heals on run 2 can hide a run-1 data-loss window (PR #638).

```rust
// Regression test: Issue #142 — player count not updated on disconnect
#[tokio::test]
async fn regression_142_player_count_after_disconnect() {
    let server = TestServer::start().await;
    let room = server.create_room(4).await;
    let player = server.join_room(&room.code).await.unwrap();

    server.disconnect_player(&player.id).await.unwrap();

    let info = server.room_info(&room.code).await.unwrap();
    assert_eq!(info.player_count, 0, "Player count must be 0 after disconnect");
}
```

---

## Serial Test Isolation

Use `serial_test` (dev-dependency) with `#[serial]` for tests sharing global state.

---

## Agent Checklist

- [ ] Every change has tests: happy path, error path, edge cases
- [ ] `#[tokio::test]` for async tests
- [ ] Table-driven tests for validation/transformation functions
- [ ] Concurrent tests use `multi_thread` flavor
- [ ] Regression tests cite the issue number
- [ ] Test names follow `test_<unit>_<condition>_<expected>` convention
- [ ] Tests never depend on execution order
- [ ] `proptest!` tests carry `#[cfg_attr(miri, ignore)]` (too slow under Miri);
  wall-clock/entropy need none — the Miri job runs `-Zmiri-disable-isolation`
- [ ] Flaky tests are treated as bugs — not retried into silence

---

## Related Skills

- [Testing Error Message Quality](references/error-message-quality.md) — Writing actionable test failure messages
- [Testing CI Coverage](references/ci-and-coverage.md) — CI/CD smoke tests and config validation
- [Testing Tools And Frameworks](references/tools-and-frameworks.md) — Testing tools and coverage measurement
- [Error Handling Guide](../error-handling-guide/SKILL.md) — Testing error conditions
- [Defensive Programming](../defensive-programming/SKILL.md) — Edge cases to test
