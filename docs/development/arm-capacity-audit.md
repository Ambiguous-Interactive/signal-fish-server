# ARM capacity campaign: audit and experiment ledger

Campaign: [C0–C5 (#636)](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/636).
This ledger starts at `b24b5e13` (2026-09-27). It inventories code and
existing evidence. Inventory is **not** a correctness review or a capacity
measurement. Keep a row open until its invariants and missing cases have been
checked against the named revision.

## Audit method

Allowed states are **unreviewed**, **hypothesis**, **reproduced**, **fixed**,
and **deferred**. A deferred finding needs a linked issue. A reproduced finding
needs a deterministic test or equivalent direct proof. A fixed finding needs
the code revision and regression check. Existing green tests alone do not
advance a row. For each slice, inspect the named code, enumerate failure paths,
write a red test for any defect, sweep related paths, and record the green
result. Keep correctness findings separate from performance hypotheses.

Finding records use this form; assign IDs `ARM-C001`, `ARM-C002`, ... for
correctness and `ARM-P001`, `ARM-P002`, ... for performance:

| Field | Required content |
| --- | --- |
| ID, state, severity | Stable ID; one allowed state; critical/high/medium/low |
| Player impact | Concrete gameplay or resource effect; affected feature |
| Source and revision | Path, function/line, inspected commit |
| Invariant | Expected behavior and the observed violation or hypothesis |
| Confidence and reproduction | Direct proof or exact failing command, seed, setup, and output |
| Disposition | Fix/test commits or a linked issue with mitigation and owner |

No new finding is confirmed by this initial inventory.

## Correctness findings

### ARM-C001 — Spectator cap during room creation

| Field | Record |
| --- | --- |
| State, severity | Fixed, medium |
| Player impact | Spectators can enter a new room before its configured cap is set. This can exceed the cap and grow spectator fan-out. |
| Source and revision | `src/database/mod.rs` room creation and `src/server/room_service.rs` cap application; `src/server/spectator_service.rs::join_owned`, reviewed at `684ca906`. |
| Invariant | A spectator must see the configured cap before admission. The room row is visible with `max_spectators=None` while the creator still holds the room-code lock. The old spectator path read that row without the lock. |
| Confidence and reproduction | Deterministic paused-create test: `scripts/dev-loop.sh spectator_join_waits_for_creation_cap_before_admission` failed before the fix with `spectator admission must wait until creation applies its cap`. |
| Disposition | The spectator path now holds the room-code lock until it enters the room event lane, then reads the room again before admission. The paused-create and lock-failure tests pass. Fix revision: `38e2e42d`. |

### ARM-C002 — Spectator admission on a retired room code

| Field | Record |
| --- | --- |
| State, severity | Fixed, high |
| Player impact | A spectator can enter a room with its old code after the authority rotates that code. |
| Source and revision | `src/server/spectator_service.rs::join_owned` and `src/server/moderation.rs::handle_regenerate_room_code_operation`, reviewed at `5a48ee29`. |
| Invariant | Rotation must finish after any old-code admission already in progress. The spectator path releases the old-code lock once it enters the room event lane; the old rotation path changed the code without entering that lane. |
| Confidence and reproduction | Paused in-lane room read: `scripts/dev-loop.sh rotation_waits_for_in_flight_old_code_spectator_admission` failed before the fix with `rotation must wait for the admitted old-code spectator`. |
| Disposition | Rotation now holds the room event lane across the storage swap, after acquiring both code locks. The regression checks old-code refusal, new-code admission, roster, and lock release. Fix revision: `8a22035b`. |

### ARM-C003 — Rotation waits on its own or a busy code lock

| Field | Record |
| --- | --- |
| State, severity | Fixed, medium |
| Player impact | A generated code equal to the room's current code makes rotation wait on its own lock and fail. Two rotations can wait on each other's old codes. |
| Source and revision | `src/server/moderation.rs::handle_regenerate_room_code_operation`, reviewed at `5a48ee29`. |
| Invariant | Candidate selection must make bounded progress while the old-code lock is held. The old path waited for each candidate lock, including its own. |
| Confidence and reproduction | Scripted `OLDCOD`, then `NEWCOD`: `scripts/dev-loop.sh regenerate_skips_own_or_busy_code_before_waiting_for_a_second_lock` failed before the fix with `rotation must skip OLDCOD without waiting`. The test also holds a candidate lock to model the cross-rotation wait. |
| Disposition | Rotation skips its own code and busy candidate locks within the existing eight-attempt budget. Both scripted cases pass. Fix revision: `8a22035b`. |

### ARM-C004 — Spectator admission after shutdown drain

| Field | Record |
| --- | --- |
| State, severity | Fixed, medium |
| Player impact | A spectator can join during shutdown after waiting for a room lock or response capacity. The new role is short lived and can reach peers during teardown. |
| Source and revision | `src/server/spectator_handlers.rs::handle_join_as_spectator_operation` and `src/server/spectator_service.rs::join_owned`, reviewed at `1e42cf07`. |
| Invariant | Shutdown drain refuses new spectator roles. The handler checked drain only before the owned admission, which can wait at the room-code lock or baseline delivery. |
| Confidence and reproduction | The initial `spectator_join_waiting_on_room_code_refuses_shutdown_drain` test failed before the fix: the join returned `SpectatorJoined` after drain. Its deterministic replacement is `scripts/dev-loop.sh spectator_join_rechecks_drain_after_code_lock`; companion tests trigger drain after storage add and during a blocked baseline. |
| Disposition | The service rechecks drain inside the room lane, rolls back a durable add if drain starts during storage, and cancels a blocked baseline through the drain signal. The focused tests pass in this change (#647). |

### ARM-C005 — Reconnect admission after shutdown drain

| Field | Record |
| --- | --- |
| State, severity | Fixed, medium |
| Player impact | A reconnect can restore a seat and spend its one-time token after shutdown drain starts. The forced close then removes that short-lived seat. |
| Source and revision | `src/server/reconnection_service.rs::handle_reconnect_owned` and `src/server.rs::register_local_client_with_initial_message_async`, reviewed at `07952b86`. |
| Invariant | Drain refuses reconnects until the `Reconnected` baseline is queued. Rejection rolls back the seat and releases the token. A queued baseline commits the reconnect. |
| Confidence and reproduction | `reconnect_restoring_membership_refuses_shutdown_drain_and_releases_token` failed before the fix: a paused membership write resumed after drain and returned success. `reconnect_waiting_for_baseline_capacity_refuses_shutdown_drain` covers the blocked response queue. |
| Disposition | Reconnect rechecks drain after the room gate and durable add, cancels a blocked baseline when drain starts, and serializes baseline enqueue with the drain transition. Both regressions pass (#647). |

### ARM-C006 — Reconnect can restore a duplicate player name

| Field | Record |
| --- | --- |
| State, severity | Fixed, medium |
| Player impact | Another player can join with a disconnected player's name, then the old player can restore the same name through reconnect. |
| Source and revision | `src/server/room_service.rs` join name validation, `src/server/reconnection_service.rs` restore, and `src/database/mod.rs::add_player_to_room`, reviewed at `07952b86`. |
| Invariant | Seated player names must remain unique under the join path's canonical comparison. |
| Confidence and reproduction | `reconnect_name_taken_by_new_member_rejects_without_spending_token` failed before the fix: reconnect restored `Straße` beside a seated `STRASSE`. |
| Disposition | Reconnect now checks the saved name under the room event gate before restoring membership. A conflict returns `ReconnectionFailed` and leaves the token usable until its window expires (#647). Capacity and names are not reserved during disconnect. |

### ARM-C007 — Room creation can publish after shutdown drain

| Field | Record |
| --- | --- |
| State, severity | Fixed, medium |
| Player impact | A creator can receive `RoomJoined` after shutdown drain starts and enter a room that is about to close. |
| Source and revision | `src/server/room_service.rs::handle_join_room_owned` and its async baseline commit, reviewed at `fd18c6dc`. |
| Invariant | A new room must not commit its first join after drain starts. Existing-room joins remain allowed during drain. |
| Confidence and reproduction | `scripts/dev-loop.sh draining_room_creation_cancels_baseline_before_it_is_queued` failed before the fix: a paused baseline room read resumed after drain and delivered `RoomJoined`. The test covers explicit and generated room codes. |
| Disposition | Created-room baseline enqueue now shares the shutdown drain commit gate. A canceled baseline rolls back the unpublished room and returns `SERVER_DRAINING` (#647). |

### ARM-C008 — Creator name write failure can publish the placeholder name

| Field | Record |
| --- | --- |
| State, severity | Fixed, medium |
| Player impact | A room creator requesting a display name can receive `RoomJoined` with the stored placeholder `Creator` if the name write fails or reports a missing row. |
| Source and revision | `src/server/room_service.rs` creator admission and `src/database/mod.rs::update_player_name`, reviewed at `6877e4b0`. |
| Invariant | A successful creator join publishes the requested name. A failed name write refuses the join and releases the unpublished room and its code. |
| Confidence and reproduction | `creator_name_failure_refuses_creation_and_allows_retry` failed before the fix with `RoomJoined` and `Creator`; `creator_name_missing_row_refuses_creation_and_allows_retry` covers `Ok(false)`. Both verify room rollback and a successful retry with the requested name. |
| Disposition | Creator admission now requires a confirmed name write. On storage failure or missing row it rolls back the unpublished room and returns `ROOM_CREATION_FAILED` (#647). |

### ARM-C009 — Failed spectator-cap write can publish an unlimited room

| Field | Record |
| --- | --- |
| State, severity | Fixed, medium |
| Player impact | A storage failure while setting a new room's spectator cap can leave it unlimited despite a positive deployment cap. Spectators can then exceed the configured limit. |
| Source and revision | `src/server/room_service.rs` creation-time cap write and `src/database/mod.rs::set_room_max_spectators`, reviewed at `6d2b3eb2`. |
| Invariant | A creator join cannot publish a room with a cap different from the deployment policy. Explicit `0` is the unlimited opt-out. |
| Confidence and reproduction | `spectator_cap_write_failure_refuses_creation_and_allows_retry` failed before the fix with `RoomJoined`. The green test checks room/code rollback, retry, and one-spectator enforcement. `explicitly_unlimited_spectators_need_no_cap_write` covers the opt-out. |
| Disposition | A failed positive cap write refuses creation. The in-memory backend now hides the pending room and retries deletion if rollback fails (ARM-C013). Other backend and lifecycle cases remain in [#658](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/658). |

### ARM-C010 — Old peer metadata can overwrite a rejoined seat

| Field | Record |
| --- | --- |
| State, severity | Fixed, medium |
| Player impact | Peers can receive a former endpoint at game start after a player leaves and rejoins the same room. |
| Source and revision | `src/server/game_data.rs::handle_provide_connection_info` and `src/database/mod.rs::update_player_connection_info`, reviewed at `5345b9ec`. |
| Invariant | A metadata write from the old seat must finish before that player can leave and rejoin. The old handler read the room, then awaited storage without the client lifecycle gate. A new seat with the same player ID could receive the old write. |
| Confidence and reproduction | `scripts/dev-loop.sh old_connection_info_cannot_overwrite_rejoined_seat` failed before the fix: the rejoined row contained `Direct { host: "old-endpoint", port: 7777 }`. The deterministic pause is at the storage write. |
| Disposition | The handler now holds the client lifecycle gate through the metadata write. The regression passes with the new seat's metadata unset (#647). |

### ARM-C011 — Reconnect can restore an old Direct endpoint

| Field | Record |
| --- | --- |
| State, severity | Fixed, medium |
| Player impact | After a network change, peers can receive the disconnected socket's old Direct host endpoint in a new `SessionPlan`. |
| Source and revision | `src/reconnection.rs::register_disconnection_with_identity`, `src/server/reconnection_service.rs` restore, and `src/server/session_policy.rs` host selection; reviewed at `e615b0da`. |
| Invariant | A new socket must advertise its own peer endpoint. The old disconnect snapshot kept `PlayerInfo.connection_info`, and reconnect restored it unchanged. |
| Confidence and reproduction | `scripts/dev-loop.sh reconnect_preserves_join_time_but_clears_old_peer_endpoint` failed before the fix: the restored row retained `Direct { host: "old-network.example", port: 7777 }`. The test also checks the saved join time and name. |
| Disposition | Disconnect registration now clears the old socket's peer metadata while retaining identity and replay state. The reconnect and duplicate-registration regressions pass. Existing Direct host plan tests verify that a host without an endpoint is re-elected or falls back to relay (#647). |

### ARM-C012 — Old transport status can reach a rejoined seat

| Field | Record |
| --- | --- |
| State, severity | Fixed, medium |
| Player impact | Peers can receive a stale `PeerTransportStatus` after its sender leaves and rejoins. This can show an old direct or WebRTC path as live. |
| Source and revision | `src/server/message_router.rs::TransportStatusFanOut::deliver`, reviewed at `55a2b3a2`. |
| Invariant | A status from one membership generation must not publish in a later generation. The old fan-out rechecked recipients but not the sender. |
| Confidence and reproduction | `scripts/dev-loop.sh transport_status_delivery_does_not_block_concurrent_leave` failed before the fix with `old status reached the new seat` after a paused delivery resumed following leave and rejoin. |
| Disposition | Fan-out now checks the sender's room membership generation at recipient queue commit, after any capacity wait. A canceled event does not increment the fan-out counter. The focused regression and transport-status tests pass (#647). |

### ARM-C013 — A failed room rollback leaves a joinable unfinished room

| Field | Record |
| --- | --- |
| State, severity | Fixed for the in-memory backend, medium; broader #658 remains open |
| Player impact | If creator setup and deletion both fail, another player can join the unfinished room. A failed spectator-cap write then leaves that room unlimited. |
| Source and revision | `src/server/room_service.rs` unpublished admission rollback and `src/database/mod.rs` room lookup, reviewed at `c85ee60b`. |
| Invariant | A newly created room is invisible until its creator response commits. An abandoned room reserves its code until storage confirms deletion. |
| Confidence and reproduction | `scripts/dev-loop.sh failed_cap_write_and_delete_keep_unpublished_room_closed` failed before the fix: the next join received `RoomJoined` for the unfinished room. The green test checks a second server instance, spectator refusal, repeated repair failure, one deletion count, and code reuse after repair. Name-write and failed-read regressions cover sibling rollback paths. |
| Disposition | In-memory creation starts pending. The response builder publishes while holding the room code and mutation locks, before the queue commit; cancellation rolls back under both locks. Failed rollbacks are marked abandoned, and maintenance retries deletion by ID after checking that state again. The trait default now refuses server creation without a pending lifecycle and refuses direct protected creation without an atomic seal. Process-loss behavior and other #658 acceptance cases remain open. |

### ARM-C014 — A creator setup panic leaves a pending room outside repair

| Field | Record |
| --- | --- |
| State, severity | Fixed, medium |
| Player impact | A storage panic after room insertion can reserve its code and room quota until process exit. The room remains invisible, so creators cannot use that code. |
| Source and revision | `src/server/room_service.rs` creator cap and name setup, reviewed at `49497a44`. |
| Invariant | A failed creator setup must delete the pending room or mark it abandoned for repair before the creation lock is released. The outer panic supervisor lacks the room ID until setup returns. |
| Confidence and reproduction | `scripts/dev-loop.sh creator_setup_panic_keeps_pending_room_repairable` failed before the fix: injected cap-write panic left no abandoned room for cleanup. The green test covers cap and name panics followed by a delete failure. |
| Disposition | Creator setup catches a storage panic while it still owns the room ID, rolls back or marks the room abandoned, and returns a creation failure so the locks release. The focused regression checks the response, metrics, repair, and retry. Interrupted creation after insertion is covered by ARM-C015. |

### ARM-C015 — An interrupted creator reserves a hidden room indefinitely

| Field | Record |
| --- | --- |
| State, severity | Fixed for the in-memory backend, medium |
| Player impact | If the creator stops after the atomic pending insert and before rollback, its hidden room consumes quota and reserves the requested code until shutdown. |
| Source and revision | `src/database/mod.rs` pending creation and `src/server/maintenance.rs` repair, reviewed at `630b5d3e`. |
| Invariant | Repair may delete a Creating room only after its creator operation ends. A lost room-code lease alone does not prove the creator stopped. General room expiry must leave every unpublished room to the dedicated repair path. |
| Confidence and reproduction | `interrupted_creation_releases_hidden_room_and_reserved_code` failed before the fix because maintenance scanned only Abandoned rooms. The green test drops the creator token, lets its code lock expire, then checks deletion, quota, metrics, and code reuse. `pending_room_repair_preserves_active_creator_after_code_lease_expires` keeps the token alive past lock expiry and confirms publication succeeds. `generic_room_cleanup_keeps_unpublished_rooms_for_repair` covers both general reapers. |
| Disposition | The in-memory insert stores the original creator ID and a weak operation token under the same commit as the room, code, and pending marker. The response path holds the token through first publication. Repair takes the code lock and atomically rechecks the marker, owner liveness, and creator-only membership before deletion. A process restart drops all in-memory rooms and codes; durable adapters must provide their own process-loss recovery. |

### ARM-C016 — A creator insert panic leaves lifecycle counters unbalanced

| Field | Finding |
| --- | --- |
| State, severity | Fixed for the in-memory backend, low; broader #658 remains open |
| Player impact | Dashboards undercount rooms and joined players when storage inserts a pending room and panics before the server resumes. Later repair can count deletion without a matching creation or departure. |
| Source and revision | `src/database/mod.rs` pending insertion and deletion; `src/server/room_service.rs` admission rollback, reviewed on this branch. |
| Invariant | A committed pending insert counts one room and creator before another suspension point. Removing that room counts the creator leaving exactly once, including direct deletion and repeated repair. |
| Confidence and reproduction | `panic_after_pending_insert_balances_creation_metrics_once` failed before the fix with `rooms_created=0` after storage committed the pending room. It now covers failed then successful repair and all four counters. `direct_pending_room_delete_balances_creator_metrics_once` checks direct deletion and repeated leave accounting. |
| Disposition | The in-memory insert records creation and join while holding its commit guards. Rollback and deletion share one atomic accounting token for the departure. The trait compatibility default cannot provide the same guarantee for other backends; durable process-loss recovery remains in #658. |

### ARM-C017 — Kick loses a reconnected seat during a second disconnect

| Field | Finding |
| --- | --- |
| State, severity | Fixed, high |
| Player impact | A kicked player can retain a fresh reconnection record and restore the seat after the authority receives `PlayerKicked`. |
| Source and revision | `src/server/moderation.rs` disconnected-target eviction, reviewed at `3ed1c337`. |
| Invariant | A kick either removes the restored live seat while holding its current lifecycle gate or tombstones that room's pending record under the room event gate. A second disconnect cannot re-arm a restorable seat before removal, and the kick cannot revoke a newer credential for another room. |
| Confidence and reproduction | `kick_cannot_leave_a_fresh_reconnect_record_after_target_disconnect` failed before the fix with an untombstoned pending record. It pauses after kick validation, reconnects the target, then pauses after kick reads the restored route while the target disconnects. The green test verifies that disconnect cannot arm another record before removal and that no claimable record remains. `kick_does_not_tombstone_a_new_pending_record_in_another_room` checks a newer room B record against kick's stale room A validation. Existing active-kick and pending-seat tests remain green. |
| Disposition | Eviction rejects a stale target lifecycle guard after waiting, then rechecks the current lifecycle after its first tombstone. It holds a restored socket's lifecycle gate through removal, or rechecks and tombstones a pending record under the room gate if no socket exists. Both tombstone writes require a fresh same-room record check. |

### ARM-C018 — Cyclic moderation waits on lifecycle locks

| Field | Finding |
| --- | --- |
| State, severity | Fixed defensive lock-order gap; reachable player impact unconfirmed |
| Potential impact | If live authorities have cyclic stale storage rows, simultaneous kick or ban requests can wait forever on each other's lifecycle locks. |
| Source and revision | `src/server/moderation.rs::resolve_kick_style_target` and `evict_member_by_authority`, reviewed at `e4ae5526`. |
| Invariant | Moderation operations must not hold lifecycle locks in a wait cycle. A late reconnect can create the target lifecycle after initial validation, so both acquisition sites need the same coordination. |
| Confidence and reproduction | A synthetic cross-room stale-row test, `crossed_stale_seat_moderation_completes_without_lifecycle_deadlock`, failed before the fix: both authority locks were held and the first kick timed out after one second. It covers kick/kick and kick/ban pairs; a three-way test covers longer cycles. The shipped in-memory failure path does not establish this exact crosswise state: `leave_storage_error_preserves_membership_routing_and_reconnect_token` keeps the route, `disconnect_storage_error_forces_terminal_teardown_and_keeps_claim_reachable` leaves a room-bound reconnect record, and `disconnect_storage_error_retries_without_reconnection_support` checks repair. No observed player incident is claimed. |
| Disposition | One moderation lifecycle gate serializes kick and ban while they may hold two lifecycle locks, including the late target reacquisition. It releases before the terminal result send. The synthetic regression and existing moderation cases check completion and preservation of unrelated live memberships. Other client-lifecycle users take one lifecycle lock per operation. |

### ARM-C019 — Failed reconnect keeps an unrouted authority

| Field | Finding |
| --- | --- |
| State, severity | Fixed, high |
| Player impact | A failed reconnect can leave its unrouted player as room authority while storage removal is unavailable. Live members cannot take authority until detach repair succeeds. |
| Source and revision | `src/server/reconnection_service.rs::rollback_claimed_reconnect`, reviewed at `1be93b32`. |
| Invariant | A reconnect that cannot deliver its baseline must release any authority it gained, even if its restored membership row cannot yet be removed. |
| Confidence and reproduction | `cargo nextest run --lib -E 'test(failed_reconnect_rollback_does_not_leave_an_unrouted_authority)'` failed before the fix: the room retained `authority_player: Some(reconnecting)` after baseline delivery and rollback removal failed. |
| Disposition | Rollback now clears authority when membership removal fails and keeps the failed detach queued. The regression checks that a live member can claim authority before repair, repair removes the row, and the original token can retry (#647). |

### ARM-C020 — Stale terminal unroute deletes a newer route

| Field | Finding |
| --- | --- |
| State, severity | Fixed at the coordinator seam, medium |
| Potential player impact | If a stale room-A terminal unroute followed a move to room B, room B could stop receiving broadcasts. A move to the roomless lobby could lose directed responses. The reviewed shipped socket paths exclude this order. |
| Source and revision | `src/server.rs::unroute_local_client_with_tail` and `src/server/connection_manager.rs::clear_room_assignment_with_tail`, reviewed at `b7e11dea`. |
| Invariant | Refusal to clear a foreign room assignment must preserve the current room route or roomless delivery handle. The old coordinator swept every room route and removed the handle even when the assignment callback returned no terminal tail. |
| Confidence and reproduction | `cargo nextest run --lib -E 'test(stale_terminal_unroute_preserves_new_room_route)'` failed before the fix with `left: Some([]), right: Some([player_id])` after room A to B. The same test covers A to roomless after the fix. |
| Shipped-flow reachability at `8d47df25` | Excluded for the reviewed WebSocket paths. `leave_room_locked_operation` is the only server caller of terminal unroute. Explicit leave holds its source `ClientLifecycle` gate through that call; disconnect and kick/ban hold the same player's gate when they call leave. Join and spectator admission also hold that gate, so they cannot publish another role first. Disconnect removes the old connection only after terminal unroute; reconnect refuses a target ID while that entry exists. Owned tasks retain the gate if their caller is cancelled. Missing-room maintenance uses the same gate, and shutdown uses quiet unregister without terminal unroute. The room A to B/lobby order in the coordinator regression is built with lower-level test hydration APIs, not a shipped socket request. This proof does not cover direct embedder use of public test-hydration or no-lifecycle unregister APIs. |
| Disposition | A terminal unroute with no tail now removes only the named room route and leaves the direct delivery handle until explicit unregister. `stale_terminal_unroute_preserves_new_room_route` and `leave_from_old_socket_cannot_use_replacement_lifecycle` passed at `8d47df25`. The defensive coordinator fix stays in place; [#685](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/685) can close as a documented shipped-flow exclusion. |

### ARM-C021 — Removed socket leave departs a restored player

| Field | Finding |
| --- | --- |
| State, severity | Fixed at the server operation seam, high |
| Player impact | An old leave can remove a player's restored room seat and send a second departure event after reconnect. |
| Source and revision | `src/server/room_service.rs::leave_room_owned`, `src/server/message_router.rs`, and `src/websocket/connection.rs`, reviewed at `5b79ac98`. |
| Invariant | An old socket's leave must not act on a lifecycle later installed under the same player ID. The old missing-lifecycle fallback could reach the restored seat. A frame already in the receive task can also resume after its send task unregisters and capture the new lifecycle by ID. |
| Confidence and reproduction | `cargo nextest run --lib -E 'test(leave_from_removed_socket_cannot_depart_reconnected_lifecycle)'` failed before the fix: the old leave paused after observing no lifecycle, reconnect restored the seat, and the leave removed it (`left: None`, `right: Some(room_id)`). `leave_from_old_socket_cannot_use_replacement_lifecycle` checks the stale physical socket Arc through the owned transaction and both router leave forms. These are server tests; the WebSocket ordering follows from its independent send and receive tasks and the router's await before dispatch. |
| Disposition | The missing-lifecycle branch returns. WebSocket dispatch now carries its socket lifecycle to the router and the owned leave, which locks that exact Arc and verifies it still owns the player ID. The green tests check assignment, durable membership, routing, departure count, peer and player messages, and a valid leave from the new socket. ARM-C020 records the shipped-flow exclusion for [#685](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/685). [#686](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/686) tracks other old-socket operations. |

### ARM-C022 — Old socket moderates after authority reconnect

| Field | Finding |
| --- | --- |
| State, severity | Fixed for kick and ban, high |
| Player impact | A kick or ban from a removed socket can evict a peer after its authority reconnects on a new socket. |
| Source and revision | `src/server/message_router.rs` and `src/server/moderation.rs::resolve_kick_style_target`, reviewed at `330e25f7`. |
| Invariant | A moderation request must use the physical socket lifecycle that sent it. The old kick and ban handlers awaited the moderation gate, then looked up a lifecycle by player ID; reconnect could replace that lifecycle during the wait. |
| Confidence and reproduction | `cargo nextest run --lib -E 'test(old_socket_moderation_cannot_target_peers_after_authority_reconnect)'` failed before the fix: a paused old request resumed after authority reconnect and removed the target. The test covers both kick and ban, then verifies that moderation from the restored socket still works. |
| Disposition | The router passes the source lifecycle through both handlers. The resolver locks that Arc and rejects it if it no longer owns the player ID. [#686](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/686) remains open for other socket-bound operations. |

### ARM-C023 — Old socket relays as a restored sender

| Field | Finding |
| --- | --- |
| State, severity | Fixed for text and binary relay, high |
| Player impact | Peers can receive game data from a removed socket stamped as a player's restored connection. |
| Source and revision | `src/server/game_data.rs`, `src/server/connection_manager.rs::next_relay_stamp_in_room`, and `src/websocket/connection.rs`, reviewed at `330e25f7`. |
| Invariant | A relay frame may receive a sequence stamp only while its physical socket lifecycle owns the sender ID and room. The old text handler could resume after the router check, and the binary path bypassed that check. Both stamped the replacement lifecycle by player ID. |
| Confidence and reproduction | `cargo nextest run --lib -E 'test(old_socket_game_data_cannot_relay_after_reconnect)'` failed before the fix: peers received both old text and binary frames with the restored sender's epoch. The green test also verifies that the restored socket's own frames receive sequence 1 and 2. |
| Disposition | Both paths carry the source lifecycle and check it at entry and under the connection entry lock when assigning a relay stamp. The WebSocket receive task also stops frames from an already replaced socket before parsing. A frame that was in progress during replacement can still charge a byte budget before the final stamp rejects it; [#686](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/686) tracks remaining accounting and response effects. |

### ARM-C024 — Old socket changes restored authority's room policy

| Field | Finding |
| --- | --- |
| State, severity | Fixed for unban, authority transfer, room access, and code rotation; high |
| Player impact | A removed authority socket can lift a ban, transfer authority, seal a room, or rotate its join code after that authority reconnects on another socket. |
| Source and revision | `src/server/message_router.rs` and `src/server/moderation.rs`, reviewed at `2d104af8`. |
| Invariant | Every authority operation must hold the lifecycle of the physical socket that sent it through its room mutation, rather than look up the current socket by player ID after router dispatch. |
| Confidence and reproduction | `cargo nextest run --lib -E 'test(old_socket_cannot_change_room_authority_or_access_after_reconnect)'` failed before the fix: an old `UnbanPlayer` frame crossed the router check, the authority reconnected, and the old frame removed a seeded ban (`left: false, right: true`). The green test covers all four operations, unchanged storage and recipient queues for old frames, and successful operations from the restored socket. |
| Disposition | The router passes its source lifecycle into each operation. Each handler locks that exact lifecycle and rejects it if the player ID now maps to another socket. [#686](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/686) remains open for other dispatch paths and relay accounting. |

### ARM-C025 — Old socket changes restored state through direct message handlers

| Field | Finding |
| --- | --- |
| State, severity | Fixed for authority requests, readiness, game start, peer metadata, Signal, TransportStatus, and application Ping; high |
| Player impact | A frame paused after the router's connection check could resume after reconnect and use the restored player's current lifecycle, changing room state or sending peer-visible traffic. An old Ping could also charge the new socket's reply budget. |
| Source and revision | `src/server/message_router.rs`, `src/server/authority.rs`, `src/server/ready_state.rs`, `src/server/game_data.rs`, `src/server/signaling.rs`, and `src/server/heartbeat.rs`, reviewed at `da3b10f8`. |
| Invariant | Every socket-originated direct handler must lock the lifecycle of the physical socket that sent the frame and confirm it still owns the player ID before acting. |
| Confidence and reproduction | `old_socket_authority_request_cannot_release_restored_authority` failed before the fix: the old authority frame released the restored player's authority (`left: None, right: Some(...)`). Green paused-dispatch regressions cover authority, readiness, game start, metadata, Signal, TransportStatus, and Ping, plus valid frames from each replacement socket. |
| Disposition | The router carries its source lifecycle to all seven direct handlers. Each locks that exact lifecycle and checks the current mapping before mutation, fan-out, or budget charge. [#686](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/686) remains open for admission, transport control frames, and pre-stamp relay accounting. |

### ARM-C026 — Old spectator leave replies to a restored socket

| Field | Finding |
| --- | --- |
| State, severity | Fixed for plain and correlated spectator leave, medium |
| Player impact | An old `LeaveSpectator` request can send `NotASpectator` to the restored player's socket. Its room-operation form can also charge the restored socket's error budget during capability refusal. |
| Source and revision | `src/server/message_router.rs`, `src/server/spectator_handlers.rs`, and `src/server/spectator_service.rs`, reviewed at `38e5ccb5`. |
| Invariant | A spectator leave and its reply belong to the physical source socket. A stale request cannot use a replacement socket's lifecycle or reply budget. |
| Confidence and reproduction | `scripts/dev-loop.sh old_socket_spectator_leave_cannot_reply_to_restored_player` failed before the fix: an old leave sent a failure to the restored socket. The test covers plain and correlated forms after a paused dispatch. |
| Disposition | The handler and detach service carry the source lifecycle and check ownership before detach and reply. The router checks ownership while it reads room-operation capability and sends a capability failure. The correlated spectator test covers valid leave and rejects a mismatched source lifecycle. [#686](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/686) remains open for other admission, transport control, and relay accounting. |

### ARM-C027 — Old socket joins or reconnects under a restored identity

| Field | Finding |
| --- | --- |
| State, severity | Fixed for room join, spectator join, and connection-task reconnect; medium |
| Player impact | An old socket frame can resume after a replacement reconnects and send a room-join, spectator-join, or reconnect failure to that replacement. It can also enter admission using the replacement's lifecycle. |
| Source and revision | `src/server/room_service.rs`, `src/server/spectator_handlers.rs`, `src/server/spectator_service.rs`, `src/server/reconnection_service.rs`, and `src/websocket/connection.rs`, reviewed at `744a2080`. |
| Invariant | Each socket-originated admission transaction uses the physical source socket's lifecycle through its first state change and any failure reply. A replaced socket cannot adopt a current player ID. |
| Confidence and reproduction | `old_socket_join_cannot_reply_to_restored_player`, `old_socket_spectator_join_cannot_reply_to_restored_player`, and `old_socket_reconnect_cannot_reply_to_restored_player` each failed before the fix with an old failure delivered to the replacement. The tests cover plain and correlated forms. |
| Disposition | The router and WebSocket receive task pass the source lifecycle into owned join and reconnect transactions. Spectator join checks it before drain refusal and after a failed transaction. Positive room and spectator joins and correlated reconnect remain covered. [#686](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/686) remains open for transport control, relay accounting, and other lifecycle capture points. |

### ARM-C028 — Old control and invalid frames affect a restored socket

| Field | Finding |
| --- | --- |
| State, severity | Fixed for WebSocket receive control and refusal paths, medium |
| Player impact | An old socket can refresh a restored player's idle clock or send it an error and charge its reply budget after reconnect. |
| Source and revision | `src/websocket/connection.rs` receive loop, `src/server/heartbeat.rs`, `src/server/game_data.rs`, and `src/server/messaging.rs`, reviewed at `c0b3c8b0`. |
| Invariant | A socket-originated control frame or refusal can affect only the physical socket that sent it. The receive loop's first ownership check alone does not protect later awaited work. |
| Confidence and reproduction | `scripts/dev-loop.sh old_socket_receive_frame_cannot_affect_restored_player` failed with the old receive calls: malformed text reached the replacement, and Ping changed its heartbeat counter from 1 to 2. The green socket test covers malformed text, Ping, Pong, binary format refusal, and repeated Authenticate. A one-reply budget proves stale frames consume no replacement reply; a current refusal still succeeds. The helper regression also checks the idle clock and current activity. |
| Disposition | Ping/Pong liveness, receive-loop parse/size/encoding refusals, and game-data refusals now lock and verify the source lifecycle through their effects. Authenticate processing holds the source gate while it reads and changes connection policy. [#686](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/686) remains open for relay accounting before stamping and other lifecycle capture points. |

### ARM-C029 — Old relay charges a restored player's byte budget

| Field | Finding |
| --- | --- |
| State, severity | Fixed for relay budget admission, medium |
| Player impact | An old socket relay suspended at a budget wait could charge the restored player's sender and room byte windows for a frame the lifecycle-guarded stamp then rejected — a phantom charge that throttles the replacement's own game data. |
| Source and revision | `src/server/game_data.rs`, `src/coordination/mod.rs`, and `src/server.rs`, reviewed at `409482e5`. |
| Invariant | Relay budget admission, stamp allocation, and enqueue complete under the sender's source lifecycle gate; the gate releases before any backpressured fan-out completion, so a reconnect never waits on queue drains. Charged bytes and room delivery agree for every admitted frame. |
| Confidence and reproduction | `old_relay_budget_admission_serializes_restored_player_reconnect` failed with the gate disabled: the reconnect rekeyed while the old relay sat paused at each budget wait. The green table covers text and binary lanes at both budget waits, proves the rekey waits for admission, and checks the charged-byte count against the delivered frame plus the replacement's unthrottled follow-up relay. |
| Disposition | Both relay lanes hold the source gate across the budget waits and the coordinator start. A new `enqueue_relay_broadcast_after_contention` seam splits the coordinator contention fallback so its routing waits stay under the gate and only the drain awaits outside it. Budget rejections reply after the gate releases. [#686](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/686) remains open for the lifecycle-capture-point sweep. |

### ARM-C030 — MessagePack conversion decode had no wire-level depth contract

| Field | Record |
| --- | --- |
| State, severity | Hardened, low (defense-in-depth; no production abort reproduced) |
| Player impact | Before this change, the conversion path's recursion budget was an implementation detail of one dependency version: rmp-serde 1.3's internal 1024-level guard. A 60 KB sub-cap fixarray chain requests ~60k levels, so an upgrade or replacement dropping that internal guard would have turned a cross-format relay into a stack-overflow process abort. Payloads nested 129-1023 levels, which JSON game data could never reach at the same boundary, converted successfully; they now refuse. |
| Source and revision | `src/websocket/sending.rs::decode_binary_to_json` decoded attacker-supplied MessagePack into a recursive `serde_json::Value` with `rmp_serde::from_slice`, reviewed at `48bdc7fb`. The frame-size cap bounds bytes, not depth: one fixarray marker byte adds one nesting level. |
| Invariant | The MessagePack nesting the server decodes must sit under an explicit wire contract (128 levels, serde_json's own JSON limit), enforced before any recursive decode, not on the decoder's internal recursion counter. |
| Confidence and reproduction | `scripts/dev-loop.sh over_deep_message_pack_is_refused_before_decoder_recursion` runs the production decode on a 256 KiB stack: before the guard it aborted (`fatal runtime error: stack overflow`, SIGABRT), with the guard it returns the refusal (constant stack). On production 2 MB tokio worker stacks, guardless rmp-serde 1.3.1 stops at its internal 1024-level limit with a clean decoder error, so the abort class was latent, not live; the probe pins the guard against regressions on every platform. |
| Disposition | An iterative depth scanner (`msgpack_depth_within`, `MSGPACK_MAX_NESTING_DEPTH = 128`) walks the structure with an explicit stack before any recursive decode and refuses deeper trees as an undeliverable conversion, reusing the existing exact report and advisory accounting. The same scan guards the token-bound binary envelope (`parse_binary_message`). Malformed input stays a decoder error; the scanner only answers depth. The walk is allocation-free: its fixed-size sibling stack's capacity is the enforced limit itself, pinned by the #558 mixed-source allocation ceiling in `relay_serialization_allocations` (the first scanner draft cost one `Vec` allocation per relay and failed that ceiling on the per-PR lane). Differential review: a spec-faithful reference parser agreed with the scanner on 200k random well-formed payloads at limits {1, 2, 3, 4, 8, 128}, exhaustive 1- and 2-byte marker spaces, and all truncations; 100k mutation fuzz found no scanner-refused-but-decoder-accepted case. Pins: `depth_scanner_matches_the_limit_boundary`, `depth_scanner_counts_map_entries_as_two_slots`, `binary_json_fallback_respects_the_text_relay_payload_depth`, `depth_scanner_accepts_shallow_wires_and_skips_payload_bytes`, `depth_scanner_is_conservative_on_malformed_input`. JSON fallback conversion now applies the 125-level text relay payload limit (#2202), because the emitted `GameData` envelope uses two of serde_json's 128 container levels. The scan also reports the end of the first complete value, so JSON fallback conversion and the token-bound envelope refuse trailing bytes instead of letting `rmp_serde::from_slice` ignore them; pins: `scan_reports_the_end_of_one_complete_value`, `scan_has_no_value_end_for_empty_or_malformed_input`, `binary_json_fallback_refuses_message_pack_trailing_bytes`, `token_binding_refuses_binary_envelope_trailing_bytes`, and `message_pack_payloads_with_trailing_bytes_are_not_converted_to_json` (#2204). |

### ARM-C031 — The rejected app-ID warning echoed the raw client-supplied ID

| Field | Record |
| --- | --- |
| State, severity | Fixed, low (log forgery; once per rejected connection) |
| Player impact | None on the wire: the rejection, error code, and close are unchanged. Operator impact: a client could forge or distort operator-facing log lines precisely when its app ID was rejected — the `Public app ID rejected` warning printed the raw ID with a Display field in the arm where the log-safety gate had just refused it for control characters (newlines, ANSI escapes) or length. |
| Source and revision | `src/websocket/connection.rs` authentication error arm, reviewed at `dd37153b`. The gate (`app_id_is_log_safe`) rejects unsafe IDs at resolve time; the `Err` arm then logged `%app_id` unescaped. |
| Invariant | A field the log-safety gate has not vetted must never reach a log line through a Display (`%`) field; client-chosen text in anomalous-path warnings is Debug-escaped. |
| Confidence and reproduction | Direct code reading: the `Err` arm is reached by every resolve failure, each carrying the unvetted client-supplied ID — the gate-rejection `InvalidAppId` variant (which also serves unknown IDs), `RateLimitExceeded`, and the reserved app-status variants. The sibling anomalous-path warnings (`message_router.rs`, `room_service.rs` spans) already document and apply the Debug-escape rule for exactly this hazard. |
| Disposition | The field is now `?app_id` (Debug-escaped) with the rule restated at the site. Sweep: every remaining `%app_id` log site is gate-vetted (inside `Ok(info)` arms) or a typed UUID; the wire-level rejection contract stays pinned by `test_unloggable_app_id_fails_authentication_with_invalid_app_id`. |

### ARM-C032 — The undeliverable-relay warning fired per frame per recipient

| Field | Record |
| --- | --- |
| State, severity | Fixed, low (log flood; bounded harm, no delivery impact) |
| Player impact | None on delivery: reports, advisories, and drop counters are unchanged. Operator impact: one sender relaying an encoding a recipient cannot convert (e.g. rkyv into a JSON-only room) produced one `tracing::warn!` per frame per recipient with no throttle, so a single mismatched sender into a large room could flood the log sink (CPU/disk pressure) while the in-band advisory beside it was already limited to one per sender per second. |
| Source and revision | `src/websocket/sending.rs::notify_on_undeliverable`, reviewed at `dd37153b`. |
| Invariant | A per-event log on a hot path must share the rate limit of the response it describes; per-event accounting belongs to counters, not to unbounded log emission. |
| Confidence and reproduction | Direct code reading against the advisory limiter (`unsupported_notice`, one notice per sender per second with a suppressed count): every undeliverable conversion passed the unthrottled warn before any cadence check. |
| Disposition | The warning now rides the advisory cadence and carries the suppressed count; the fail-closed missing-metadata error log is unchanged apart from gaining the same `encoding`/`reason` fields the old warn carried. The per-event totals stay observable through the delivery ledgers and drop metrics pinned in the mixed-encoding and volatile-loss reviews. Per-sender cadence holds under any sender count; as with the pre-existing advisory limiter, total log volume scales with distinct offending senders, bounded by concurrent connections. |

These findings cover room-code rotation, player names, transport status, and spectator,
reconnect, room-creation drain, and terminal routing seams, plus the two log-bound
hardenings above. The rest of the C1 room and storage
rows remain unreviewed.

### C1 admission-limit review (2026-09-28)

At `46f840ab`, reviewed the in-memory room seat check and the server and
application room-count gates. `concurrent_joins_for_last_seat_admit_one_player`
parks the first seat write while a second player joins the same full-boundary
room. It checks one admission, one `ROOM_FULL` refusal, the stored roster, and
both routes. Existing barrier checks
`server_room_cap_is_atomic_across_games` and
`application_room_cap_is_atomic_across_games_and_independent_between_apps`
cover concurrent creation in different games at the server and application
limits. `join_racing_room_deletion_reports_room_not_found` now checks both
ordinary and `join_only` admission when a room vanishes before the membership
write. Both receive `ROOM_NOT_FOUND`. No violation was reproduced in these
paths. Other storage adapters, leave/disconnect races, and the remaining C1
cases are unreviewed.

### C1 leave/disconnect ordering review (2026-09-28)

At `56803cf0`, checked the socket lifecycle gate where an explicit leave
waits behind disconnect after the reconnect claim is armed, and where
disconnect waits behind a leave stalled on peer delivery. The regressions
`leave_queued_during_disconnect_cannot_consume_reconnect_or_repeat_departure`
and `disconnect_queued_during_leave_does_not_arm_a_reconnect` confirm one
absent durable row, one peer `PlayerLeft`, one departure count, and the expected
token outcome for each order. Neither interleaving reproduced a defect. Other
leave/disconnect races remain unreviewed.

### C1 reconnect and activity-reaper ordering review (2026-09-28)

At `24e1dafb`, checked the case where activity cleanup selects an expired
transient socket before reconnect moves that socket to the restored player ID.
`stale_reaper_snapshot_cannot_close_a_restored_reconnect` advances paused time,
captures the cleanup candidate, reconnects, then applies the stale candidate
through the farewell and fallback close paths. The test checks the restored
room seat, route, peer event, consumed token, and usable socket. No violation
was reproduced. The opposite order, where cleanup pins a close before the
reconnect claim, is covered by
`reconnect_on_a_reaper_pinned_socket_is_refused_and_preserves_the_token`.
Other stale-socket cleanup paths remain unreviewed.

### C1 reconnect claim expiry during restore (2026-09-28)

Reviewed the claimed reconnect while its membership write is paused across
the monotonic admission deadline. The unit regression
`reconnect_claim_survives_expiry_during_membership_restore` runs the server's
expired-record cleanup after the deadline, then releases the write. Cleanup
removes an expired unclaimed sibling but retains the claimed record and room
protection; the original seat, route, peer
event, and directed baseline complete, and the one-time token is consumed.
No violation was reproduced. The manager's existing
`expired_but_claimed_reconnection_survives_every_expiry_surface` test covers
claim release after expiry and subsequent cleanup. Other failed restore and
retry paths remain unreviewed.

### C1 lifecycle-capture-point sweep (2026-09-30)

Closes the last open row of
[#686](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/686)
at `8191ed60`. The sweep reviewed every site that captures or validates a
`ClientLifecycle` before one or more await points and then acts, across all 17
files that mention the type: `server.rs`, `server/{authority,connection_manager,
game_data,heartbeat,maintenance,message_router,messaging,moderation,ready_state,
reconnection_service,room_service,signaling,spectator_handlers,
spectator_service}.rs`, and `websocket/{connection,handler}.rs`. The rekey
mutates the shared lifecycle only from the gate-holding reconnect transaction
(`reconnection_service.rs:678` guards `reassign_connection` at `:1313`;
`set_player_id` has no other caller), so a held gate pins the identity. A site
is safe when it re-validates `player_id()` plus `lifecycle_matches` under the
gate after its last pre-act await, or when its act is keyed to state a rekey
removes.

Every lifecycle-resolving handler follows the fenced shape: authority, ready
state, start game, transport ping, signal dispatch, transport status, join,
leave, spectator join/detach, moderation (kick/ban/unban/access/transfer/
rotation, with guards carried through `ModerationTarget`), relay text/binary
admission (the stamp adds a second `ptr_eq` fence at the final touchpoint),
authenticate and receive-loop refusals, `assign_client_to_room`,
`cleanup_client_in_missing_room`, and the reconnect transaction itself.
Documented exclusions, each verified against the code:

- Ungated keyed-liveness lanes (`maybe_update_last_seen`, the router's
  pre-dispatch activity writes, the roomless binary branch): the stale id's map
  entry is gone after a rekey and unknown ids never take a throttle stamp, so
  the write lands nowhere or only on the retired identity; the router re-checks
  the source after the await before dispatching.
- Socket-keyed acts (probe state, farewell enqueues, close pins from the
  socket's own I/O tasks): the signal belongs to the physical socket and a
  rekey cannot redirect it.
- Post-release replies (moderation terminal results, relay budget refusals,
  spectator failure replies): keyed to an id whose route the rekey removes, or
  re-locked and re-validated before sending.
- Test-only entries: `handle_reconnect` with no lifecycle is unreachable from
  production dispatch; the socket path always forwards the source lifecycle.

No violation was reproduced. One defense-in-depth residual was found and
fixed: `charge_error_reply` pinned the `4006` close by map key after the
farewell await, so a rekey landing inside that await skipped the pin, and the
one-shot `report_exhaustion` never retried it until the window rolled over.
The window was unreachable (every charge site holds the charging player's own
lifecycle gate, which the rekey needs), but a future ungated charge site would
have reintroduced it. The close now pins the per-socket close signal captured
under the charge guard, so it follows a concurrent identity swap
([#697](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/697),
fixed by PR
[#699](https://github.com/Ambiguous-Interactive/signal-fish-server/pull/699),
regression
`error_reply_exhaustion_pins_the_close_through_a_rekey_inside_the_farewell_await`).
The same capture-under-fence pin hardened the authority kick's one-shot
`4007` close (`evict_member_by_authority`), the last same-class residual
found by the fix review.
With this sweep, [#686](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/686)
is closed: each path has a deterministic regression from PRs #687-#696 or a
documented exclusion here.

### C1 reconnect failed-restore and retry review (2026-09-30)

At `bdf8bddb`, reviewed every post-claim rejection in `handle_reconnect_owned`
(`src/server/reconnection_service.rs`): the pre-restore refusals (room full,
missing seat record, name conflict), the kicked, already-connected, banned,
and wrong-application-id rechecks inside the claimed window, the
membership-write storage fault and its room-missing reclassification, the
stale-endpoint clear failure, the drain refusal, the post-restore authority
grant, the room-readback faults, and the reassignment and
baseline-publication failures. The rejection
contract holds on every reviewed path: `reject_claimed_reconnect` rolls back
exactly the state the attempt made durable (restored membership row, granted
authority, taken-over detach retry with its application-claim provenance),
releases the claim unspent, and replies with the classified code. The
`Option<Option<_>>` detach-requeue arithmetic re-queues inherited provenance
unchanged when the rollback removal fails (promoting a bare inheritance to
an owed bare retry), and when removal succeeds retains only
ownership-carrying provenance — a bare inheritance then means nothing is
left to repair.

Evidence added:

- `reconnect_membership_restore_storage_error_releases_claim_for_retry` — a
  transient fault on the membership-restore write (new one-shot
  `fail_next_add_player_to_room_for_test` injection) replies
  `InternalError`, leaves the roster untouched, releases the claim, and the
  same token reconnects once storage recovers. Red-proofed by disabling the
  storage-error rollback.
- `reconnect_authority_grant_storage_failure_completes_degraded_and_recovers`
  — an authority-grant fault (new one-shot
  `fail_next_request_room_authority_for_test` injection) after membership
  restored completes the reconnect degraded: live member, vacant role, no
  presented authority, and the member's next reconnect re-runs the grant.
  Red-proofed by making the grant failure reject the attempt. Disposition:
  best-effort continuation is correct — the membership row is already
  durable when the grant runs, so rejecting would owe a removal to the
  storage that just failed; recovery is the client-driven reconnect any
  live was-authority member can perform.
- The room-deleted reclassification, room-full, name-conflict, drain,
  reassignment-failure, and baseline-failure rejections were already pinned
  by `reconnect_room_deleted_during_restore_is_classified_room_not_found`,
  `reconnect_room_full_failure_releases_claim_for_retry`,
  `reconnect_name_taken_by_new_member_rejects_without_spending_token`,
  `reconnect_during_shutdown_drain_is_rejected_with_server_draining`,
  `reconnect_reassign_failure_rolls_back_membership_and_releases_claim`, and
  `reconnect_baseline_delivery_failure_rolls_back_and_releases_claim_for_retry`.
- The bare-detach (`None` provenance) requeue branch is covered by
  derivation plus the ownership-provenance sibling
  `rejected_reconnect_requeues_the_ownership_rollback_it_inherited`; no
  dedicated `None`-provenance pin was added.
- The remaining gates carry recorded evidence or an explicit exclusion: the
  banned refusal is pinned end to end through `handle_reconnect`
  (`ErrorCode::Banned`, `moderation_tests.rs` ban-reconnect regression), the
  wrong-application-id refusal by
  `app_bound_room_owner_gates_seated_spectator_and_reconnect_admission`
  (wrong app → `RoomNotFound`), the claim-level kicked refusal by the
  moderation unit pin (`claim_reconnection` → `Err(Kicked)`), and the
  pre-claim already-connected refusal at the dispatch boundary
  (`reconnect_during_teardown_preserves_token_for_retry` and the H6
  duplicate-claim suite). The stale-endpoint clear failure, the pre- and
  post-restore room-readback faults, and the kicked/already-connected
  rechecks inside the claimed window are covered by derivation only: each
  exits through the same `reject_claimed_reconnect` seam whose storage-fault
  and rollback branches are red-proofed here, injects no state a later
  check trusts, and releases the claim through the same guard. No dedicated
  pins were added for them.

No violation was reproduced. Every post-claim rejection of the reconnect
restore has a recorded disposition: each gate is pinned end to end or
carries an explicit derivation exclusion in this section.

### C1 token rotation boundary review (2026-09-30)

At `562a63fb`, reviewed the rotation boundaries of the reconnect transaction
(`src/server/reconnection_service.rs`) against the concurrent-claim guards
(`src/reconnection.rs`). The invariant chain: `claim_reconnection` checks and
sets the claim under one write-lock hold with no awaits, so a second claimant
during the transaction gets `AlreadyInProgress` (pinned by
`test_reconnection_claim_is_single_use_under_concurrency`, the H6
duplicate-claim e2e, and the fuzz model's no-double-claim invariant). The
disconnect registration consumes the pre-issued join token, so no credential
exists for the identity between disconnect and rotation. Rotation mints the
fresh token as the last step of the `Reconnected` baseline builder, inside the
coordinator's registration critical section; completion removes the claimed
record only after that baseline is queued, so the token is never consumed
without a delivered baseline. The new token is unclaimable until the next
genuine disconnect arms it, and a retry presenting the consumed token after
a completed reconnect is refused — `NoRecord` while the consumed record
stays removed, and by token comparison once the next disconnect has armed
the fresh token.

Failure unwinding after rotation: a rejection once reassignment has occurred
runs `reject_after_reassigned_reconnect_failure`, which discards the freshly
rotated pre-issued token before restoring the transient identity and rolling
back, so a player who was never restored never holds an armed credential. The
panic supervisor repeats the same unwinding for the reassigned-but-not-committed
phase (`ReconnectAfterReassignment` regression) and, post-commit, completes the
claim and keeps the rotated token (`ReconnectAfterTerminal` regression pins the
consumed old token). `ReconnectionClaimGuard::drop` deliberately releases
nothing; only the supervisor's phase-aware completion or rollback may mutate
the claim.

Evidence added (extends
`reconnect_baseline_delivery_failure_rolls_back_and_releases_claim_for_retry`):

- A delivered retry must surface a rotated token on the wire (`Reconnected`
  payload token differs from the consumed one) and re-arm the pre-issued map
  for the next disconnect. Previously only the consumed old token was pinned;
  the fresh-credential side of the rotation was not.
- A failed baseline delivery leaves no pre-issued token for the unrestored
  identity.
- Boundary record: in that test's queue-full scenario the coordinator refuses
  at initial-slot reservation, before the baseline builder runs, so the
  rotation has not happened yet and the reject-path discard is a no-op there.
  The post-rotation failure windows (builder fault, commit channel-close,
  drain flip between builder and commit) share this discard line and the
  same unwinding as the pinned reassigned-failure path.
- Post-rotation drain-flip pin (issue #707, 2026-09-30): a new one-shot
  `get_room_players` pause seam parks the reconnect transaction inside the
  baseline builder, before the builder's final rotation step. Flipping the
  shutdown drain while parked makes the post-builder commit gate refuse with
  `DeliveryOutcome::Canceled` — the exact drain-flip window — so the reject
  path must discard the freshly minted token.
  `reconnect_drain_flip_after_baseline_rotation_discards_the_fresh_token`
  pins the full end state: `ReconnectionFailed(ServerDraining)` on the wire,
  no pre-issued token for the unrestored identity, restored transient
  identity, claim released for retry, and rolled-back membership. Red-proofed
  by removing the discard line: the fresh token survives armed and the test
  fails on the pre-issued-token assertion. The builder-fault and
  channel-close windows keep derivation-only status for their own arrival
  paths, but they exit through this same now-pinned discard line.

No violation was reproduced. The rotation ordering, concurrent-claim refusals,
both unwinding phases, and the post-rotation reject-path discard (through the
drain-flip window) carry pinned evidence.

### C1 allowlist and key reload boundary review (2026-10-01)

At `a6b6214e`, reviewed the SIGHUP reload seam end to end: the glue
`reload_allowed_apps_from_config` (`src/main.rs`), the allowlist swap
`AppIdAllowlist::reload` (`src/auth/middleware.rs`), the key and posture swap
`EnhancedGameServer::install_connect_token_key` (`src/server.rs`), the
handshake consumption point (`src/websocket/connection.rs` `Authenticate`),
and the configuration sources (`config::load` folds
`public_key_path` into `public_key` at load, so the reload reads the same
sources as startup and an unreadable key file is a load error, never a
keyless server).

The invariant chain: a config that fails to load or fails
`validate_config_security` applies nothing — the gate runs before both swaps,
and the two swaps are synchronous calls with no await between them, so a
partially applied reload is unreachable on the SIGHUP path. A valid SIGHUP
applies the allowlist swap and the key swap together: revoked apps stop
resolving for fresh handshakes, added apps resolve, and live connections keep
their resolved context by design (live revocation stays a restart-level
action). The install order is posture-before-key: arming briefly publishes
required-with-old-key (token-less handshakes refused — fail-closed), and the
reverse order is the only one that could open a required-but-unenforced
window. A presented token with no key installed is refused `NoKeyConfigured`,
so removing the key refuses closed, and every mixed state refuses closed.
`install_connect_token_key` re-parses the
key, but `validate_config_security` parses the same key first, so a
corrupt-key SIGHUP is rejected before either swap and cannot regress below
the gate.

Evidence added (binary `connect_token_reload_tests`, through the SIGHUP
glue; the allowlist state is observed with a public diff probe — re-applying
a set reports an empty diff exactly when it is the running set):

- `sighup_security_invalid_config_keeps_the_running_allowlist_and_key`:
  duplicate app IDs (carrying an armed posture and a fresh key), and a
  `require_connect_token=true` entry with the key block removed, each keep
  the running allowlist, the running key (old tokens verify; the rejected
  config's key does not install), and the running posture. Red-proofed by
  disabling the validation gate: with the gate gone, the duplicates config
  installs its key and arms the posture, and the test fails on key
  retention. The duplicates variant is additionally defended in depth by
  the swap's own entry validation (`AppIdAllowlist::reload` rejects it
  again); the no-key variant isolates the glue gate alone.
- `sighup_reload_applies_allowlist_and_key_swaps_together`: one valid SIGHUP
  revokes app-a, adds app-b, and rotates the key; the swapped set is live,
  fresh-key tokens verify, and old-key tokens stop verifying in the same
  pass. Red-proofed by disabling the allowlist swap: the probe fails on the
  swapped-set assertion.

No violation was reproduced. The reload boundary — key/allowlist swap order
and invalid reload — carries pinned evidence through the SIGHUP glue.

### C1 identity-slice completion review (2026-10-01)

At `81cc153a`, closed the three remaining identity and membership case
families of [#647](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/647):
spectator transitions, kick/ban races, and application isolation.

**Spectator transitions.** Every role-mutating path serializes on the
player's `ClientLifecycle` gate: a voluntary leave locks it through
`detach_expected` and validates ownership after the wait; the disconnect
teardown holds it across `unregister_client_locked`, whose spectator
`detach_if` runs inside that hold; join, moderation, and reconnect admission
carry their source lifecycle (ARM-C021/C026/C027). The owned detach
re-validates the player→room mapping under the room mutation gate (the
issue-241 TOCTOU fence), is idempotent on an absent entry, and the prune
path refuses a moved or gone session through `expected_room`. Kick and ban
refuse spectator targets by contract (`KickTargetNotFound` — the authority
documentation scopes both operations to seated players; no `Kicked`
spectator reason exists). The one unpinned interleaving — voluntary leave
racing the disconnect teardown — is now pinned in both orders
(`spectator_leave_wins_disconnect_race_with_exactly_one_voluntary_detach`,
`spectator_disconnect_wins_race_and_the_late_leave_detaches_nothing`):
exactly one detach wins, room events carry the winner's reason, the loser
is inert (no second event, `StorageError` without state change), and the
roster, local role, and retry backlog end clean. Red-proofed by disabling
both serialization fences (the `detach_expected` lifecycle fence and the
`detach_owned` room-gate re-validation): the leave-wins order publishes a
phantom second spectator event, and the disconnect-wins order lets the
losing leave report success; the tests fail on those assertions. A losing
leave whose pre-gate `is_spectating` probe predates a completed detach
replies `StorageError` to a socket the disconnect already removed — the
reply has no route and no state changes, so it is inert by derivation.

**Kick/ban races.** The ban write serializes on the room mutation gate
ahead of the eviction, and the reconnect claim re-reads the room
gate-fresh and refuses a recorded ban (issue #525 pins both orders). A kick
of a disconnected target tombstones under the room gate and fences the
second-disconnect re-arm (ARM-C017); moderation serializes through one
lifecycle gate against lock cycles (ARM-C018); old-socket kick, ban,
unban, transfer, access, and rotation are fenced at the source lifecycle
(ARM-C022/C024). A kick that races a voluntary leave waits on the target's
lifecycle gate, then re-reads storage truth under it
(`resolve_kick_style_target` revalidation): the seat is either still held
and evicted, or already gone and refused `KickTargetNotFound` — no
intermediate state is observable. Covered by derivation from the fenced
validation ordering.

**Application isolation.** The app-owner gate covers every admission
perimeter in both allowlist and open modes: fresh `JoinRoom`
(non-enumerating `RoomNotFound`), `JoinAsSpectator`, and reconnect
(`app_bound_room_owner_gates_seated_spectator_and_reconnect_admission`,
including persistence-based authorization after a cache loss and
token-preserving wrong-app refusals), plus open-policy scoping
(`open_policy_rooms_are_scoped_to_their_application`), atomic application
room-cap claims, and per-app player caps. Moderation is room-scoped by
resolution (the target must be a member of the authority's own room), so
no cross-app moderation path exists. No violation was reproduced.

With this review, every case family in the identity and membership slice
has a recorded disposition: pinned end to end, or derived from a fenced
ordering with named evidence. The slice is complete.

### C1 gameplay-transitions review (2026-10-01)

At `9e553041` (main after #712), reviewed the gameplay-transitions case
families of [#647](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/647):
ready-state invalidation on membership change, start/leave races, authority
election and loss, host/direct readiness, v2/v3 negotiation, transport
capability intersections, stale transport reports, reconnects with changed
encoding or capabilities, and the publication order of room snapshots,
session plans, and gameplay events. Every family already carries pinned or
derived evidence; the review found one unrecorded fail-closed coupling and
pinned it.

**Start authorization trusts room assignment.** The coordinator's
`handle_start_game_with_publication` authorizes "the designated authority,
otherwise any member" but never re-checks that the sender is a seated member
under the room mutation gate; the handler-level `get_client_room` lookup is
the only membership evidence ("the sender is already known to be in this
room"). The shipped dispatch paths keep that trust sound: a spectator's
connection is never assigned a room (`join_owned` requires
`get_client_room(..).is_none()` and never assigns one), so a spectator's
`StartGame` refuses `NOT_IN_ROOM` before the coordinator; a departing
player's leave serializes on the sender's own `ClientLifecycle` gate, which
the start handler holds from dispatch through the coordinator call, so no
leave can interleave between the room lookup and the gate acquisition. The
soundness is one refactor away from breaking: giving spectator connections a
room assignment (for example to deliver snapshots or broadcasts — the gap
`spectator-mode.md` records as a known limitation) would let a spectator
finalize any authority-less room whose players are all ready. The coupling
is now pinned (`spectator_start_game_cannot_finalize_the_lobby`):
dispatching `StartGame` from a joined spectator through the real router
against a fully ready authority-less lobby requires the `NOT_IN_ROOM`
refusal with the lobby still open and the ready set intact. Red-proofed by
performing that exact refactor in a probe (assigning the spectator's
connection to the room): the start then finalizes the lobby and the test
fails on the refusal assertion. `spectator-mode.md`'s "What Spectators
Cannot Do" now lists `StartGame` explicitly.

**Case-family dispositions** (reviewed at `9e553041`; no new violations):

- **Ready-state invalidation on membership change.** Joins deliberately
  break a cached `all_ready` without a corrective broadcast; the
  authoritative `StartGame` gate recomputes readiness over routed membership
  under the room gate (#447 F1 decision b,
  `join_breaks_cached_all_ready_without_a_corrective_broadcast`). Rejoining
  does not restore stale readiness; a reconnect into a finalized room
  restores that member's recorded readiness; room snapshots read the
  coordinator ready set through `snapshot_ready_players` (finalized rooms
  report their final readiness); departures prune the departing id directly
  and ready toggles prune non-members.
- **Start/leave races.** Finalization commits through
  `commit_room_messages_if_members` plus the `finalize_room_game` CAS on
  (members, authority, lobby state): a member leaving before the commit
  yields `RoutingChanged` (bounded retries, then the terminal-boundary
  fallback), and the storage-level ghost-row case is the documented
  `SnapshotChanged` deferral (session-193, #396). The exact-membership
  snapshot gate is pinned
  (`handle_player_ready_finalizes_with_member_snapshot_matching_game_starting_peers`,
  `start_game_builder_gates_each_plan_by_that_exact_members_version`), and
  old-socket lobby frames are lifecycle-refused
  (`old_socket_lobby_frames_cannot_toggle_ready_or_start_game`).
- **Authority election and loss.** `request_room_authority` is
  membership-gated (`NotAMember`) and refuses a held designation
  (`AlreadyHeld`); a departure that actually removed the authority clears
  the designation and every `is_authority` flag (no auto-reassign, per
  protocol); reconnect authority restore is live and replay-visible, never
  overrides a successor, degrades explicitly on storage failure, and rolls
  back without leaving an unrouted authority (pins in `signaling_tests`).
- **Host/direct readiness.** Host+Direct plans carry empty ICE, and a host
  without a validated endpoint falls back to the relay floor
  (`emit_host_direct_room_carries_empty_ice_even_with_turn_enabled`,
  `emit_host_direct_room_without_endpoint_falls_back_to_relay`).
- **V2/v3 negotiation and capability intersections.** The selection ladder
  is table-pinned rung by rung including every downgrade
  (`selection_table_resolves_each_rung_and_downgrade`); the finalized
  seat-fill gate demands v3 plus both sticky axes
  (`seat_fill_predicate_tracks_version_and_both_sticky_axes`); signal
  transport gates are v3+WebRTC on both ends
  (`signal_sender_must_be_v3_even_if_webrtc_transport_is_present`,
  `signal_to_v2_peer_reports_target_not_found`,
  `signal_to_v3_relay_only_peer_reports_target_not_found`).
- **Stale transport reports.** ARM-C012's post-leave/rejoin status fix is
  pinned by the transport-status cohort (dedup without re-fan-out, flap
  fan-out per transition, budget bounding, slow-peer sharing, non-v3
  ignored).
- **Reconnect with changed encoding or capabilities.** A downgraded
  incumbent keeps its seat but can never be named host: `host_invalid`
  flags the seated-but-incapable host (unit-pinned including the
  Direct-endpoint loss), the downgrade-reconnect re-election re-emits fresh
  plans end to end over real sockets
  (`host_downgrade_reconnect_reelects_and_empties_downgraded_plan`), a
  departure heals a wedged entry
  (`non_host_departure_heals_present_but_unpairable_host`), and an aborted
  re-plan retains the entry for the next event
  (`aborted_replan_transaction_retains_the_wedged_entry_for_the_next_event`).
- **Publication order.** The `StartGamePublisher::builder` mechanism
  queues `GameStarting` as phase zero and each per-recipient `SessionPlan`
  as phase one in one exact-membership transaction; finalized joins and
  reconnects queue the actor's plan ahead of incumbents' in two ordered
  phases (`actor_close_after_commit_does_not_suppress_incumbent_plan_phase`);
  signal dispatch shares the room fence with independent signals and excludes
  room mutations so no `Signal` can overtake a
  recipient's plan (`signal_dispatch_waits_for_room_plan_publication_gate`,
  `signal_waiting_on_plan_gate_cannot_cross_target_incarnations`).

With this review, the gameplay-transitions case families have recorded
dispositions. The coverage row moves to partially reviewed: the shared
`src/server.rs` state seams remain for later slices.

### C1 room-event duplicate-delivery disposition, #713 (2026-10-01)

[Issue #713](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/713)
reported that, while iterating on the spectator-start pin, two awaited
`handle_player_ready` toggles delivered each `LobbyStateChanged` twice per
member when per-frame `recv` awaits were interleaved between the operations,
and asked whether the room-event lane's lease/stall recovery re-runs a
completed publication when tokio's auto-advanced paused time trips a lease
deadline. Investigated at `97506b11` (main after #714). Disposition: **the
suspected mechanism does not exist and the doubling was not reproducible in
any arrangement; no defect is confirmed.**

- **The lane has no lease deadline and no re-run path.** The room-event
  mutation lease is a plain `tokio::sync::Mutex` guard
  (`RoomEventMutationLease`, `src/coordination/mod.rs`) with no TTL and no
  recovery; the ready-toggle publication takes no distributed lock. The
  slow-consumer delivery deadline arms only under per-recipient backpressure
  and, on expiry, disconnects that recipient — it never re-runs the
  publication (`reserve_one_if`, `src/server.rs`). `RoomEventLane::drain`
  executes each enqueued job exactly once: the queue pop removes the job, the
  mutex-guarded `running` flag keeps at most one live drain per lane, and the
  completion resolves only after the job's sends finish. A completed
  publication cannot re-run.
- **The reported arrangement cannot advance the paused clock.** After an
  awaited toggle, every broadcast frame is already queued, so interleaved
  `recv` expects never park and tokio's auto-advance never fires. No
  timer-driven mechanism can intervene between the operations at all.
- **Non-reproducibility sweep.** Five mechanically distinct arrangements
  delivered exactly one `LobbyStateChanged` per toggle per member: awaited
  toggles with interleaved expects (paused), the same with a spectator join
  and a router-dispatched `StartGame` refusal interleaved (paused), spawned
  non-awaited toggles with interleaved expects (paused), a fully idle 30 s
  auto-advance window between awaited toggles (paused), and real time without
  `start_paused`. All clean. The original scratch test was not retained, and
  a single-run observation remains unexplained; if the pattern reappears,
  capture the exact test.
- **Pinned invariant.**
  `interleaved_awaits_deliver_each_lobby_broadcast_exactly_once`
  (`src/server/ready_state_tests.rs`) encodes the report's detection recipe:
  interleaved expects consume one copy per toggle, a fully idle window lets
  the paused clock auto-advance past any suspected deadline, and a final
  drain must find no second copy. Red-proofed by enqueueing the toggle
  publication twice in a probe: the pin fails on the duplicated frame. The
  probe was reverted byte-identically.
- **Test-authoring hazard recorded.** During the sweep, a parked idle window
  after a silently failed setup (a 5-character room code refused by the
  fixed `room_code_length` validation) surfaces a confusing
  `Error(NOT_IN_ROOM)` at the next expect. Tests that drain instead of
  expecting can hide such setup refusals; expect the first frame of a phase
  when its arrival is the phase's evidence.

### C1 cross-room stall fairness review (2026-10-01)

At `72d9188f` (main after #715), reviewed the delivery slice's
"slow-recipient isolation; healthy-room progress during another room's
stall" case families. The within-room half was already pinned
(`slow_consumer_no_cascade_e2e.rs`, `relay_backpressure_e2e.rs`: one stalled
recipient is evicted loudly while its own room keeps flowing); the cross-room
half — one room's stall must not strand an unrelated room — had no
executable pin. The coupling audit found no shared state a stalled recipient
can hold across its delivery wait, and the invariant is now pinned.

**Coupling audit** (each shared seam a stall could hold, with dispositions):

- **Room event lanes.** `RoomEventLane::drain` runs one job at a time per
  room; a lane job parked on a slow recipient delays only that room's later
  mutations. Other rooms get their own lanes; the sequencer registry stores
  weak handles only.
- **Backpressured data deliveries.** `BackpressuredDelivery` owns
  per-recipient state only. The routed fan-out paths
  (`start_routed_deliveries`, `start_routed_deliveries_with_shared`) are
  synchronous under the routing snapshot and drop the shared `room_players`
  and `local_clients` read guards before any capacity wait is awaited; the
  parked wait holds no shared lock across its slow-consumer deadline.
- **Concurrent waits and eviction.** `finish_deliveries` awaits all
  backpressured recipients concurrently (`join_all`), bounding one
  broadcast's latency to its slowest single recipient; the subsequent
  slow-consumer removal takes the evicted player's routing write gate and
  their rooms' gates briefly, with no await inside the critical section
  beyond lock acquisition.
- **Control-plane conditional deliveries.** `reserve_one_if`'s capacity wait
  likewise owns only per-recipient state; the caller drops the shared guards
  before awaiting the reservation.
- **No shared egress budget.** The delivery path contains no semaphore or
  per-app budget a stalled recipient could exhaust: the only semaphore-class
  primitives in `src/` are `#[cfg(test)]` scaffolding, and the distributed
  room-cap lock (room creation) is mutex-based, not a delivery-path permit.
- **Sender tasks.** A sender's connection task awaits its own room's fan-out
  (within-room ordering by design, bounded by the slow-consumer deadline);
  other rooms' connection tasks are independent tokio tasks.

**Pinned invariant.**
`stalled_room_does_not_strand_a_healthy_room`
(`tests/cross_room_stall_fairness_e2e.rs`) runs two independent rooms on one
server: room A holds a flooding sender and a never-reading recipient
(connected over a clamped 4 KiB receive buffer, so the wedge is deterministic
on every host), so its fan-out parks in backpressure until the slow-consumer
deadline evicts exactly that recipient; room B runs a continuous relay flood,
a member that joins while the stall-room flood is in flight, and two draining
recipients. When room A's sender observes the stalled peer's `PlayerLeft`,
room B must already have relayed frames through the whole grace window, the
join's `PlayerJoined` broadcast must have reached a room-B recipient, and no
fair-room member may ever observe a `PlayerLeft`, an `Error`, or a socket
close; the fair-room relay's longest inter-frame gap must stay under half the
stall window (a bare frame count is not enough — early frames before the
wedge would satisfy it); and exactly one slow-consumer eviction with
abandoned-frame drops must be counted. Red-proofed by holding a shared gate
across the game-data dispatch in a probe: room B's relay went silent for the
full stall window and the pin failed on the gap oracle; the probe was
reverted byte-identically.

**Pin-authoring notes.** Wedging a recipient deterministically requires (a)
frames under the 64 KiB inbound `max_message_size` — larger frames are
refused before fan-out and wedge nothing; (b) the heartbeat Pong deadline
above the delivery deadline — otherwise the heartbeat reaper evicts the
stalled peer first and `websocket_slow_consumer_disconnects` stays zero; and
(c) a clamped receive buffer on the stalled peer's socket (the repo-standard
`connect_with_small_recv_buffer` helper) — unclamped loopback autotuning can
absorb tens of MiB, the writer never parks, and no `Full` is ever reported.

With this review, the delivery slice's cross-room fairness family has a
recorded disposition. The coverage row for relay routing moves to partially
reviewed: mixed conversion refusal remains.

### C1 reconnect epoch and sequence review (2026-10-01)

At `a096bf33` (main after #716), reviewed the delivery slice's "reconnect
epoch and sequence changes" case families. Disposition per family; no
violation was reproduced.

- **Resumed epoch without a provisional value.** The reconnect path folds
  `last_epoch + 1` (the pre-disconnect epoch survives in the reconnection
  record) into the reassignment itself, so the first metadata read already
  observes the final incarnation and no transient-socket epoch is ever
  visible. Pinned (`reassign_connection_applies_the_resumed_epoch_immediately`,
  `src/server/connection_manager.rs`; e2e
  `reconnecting_sender_bumps_epoch_and_stamps_it_on_game_data`).
- **Recipient-visible stream ordering.** A recipient that never left sees the
  sender's `(epoch, seq)` stream strictly increase across reconnect (epoch
  bump, seq restart at 1), rejoin (self-describing epoch jump), and room
  switch (epoch carries forward, seq restarts). Pinned
  (`sender_leave_and_rejoin_restarts_seq_at_one`,
  `epoch_carries_across_a_room_switch_not_reset_to_one`); the recipient's
  epoch attribution rides `PlayerReconnected.epoch` (golden
  `golden_player_reconnected_with_epoch`) and the room snapshots (e2e
  `v3_room_snapshots_carry_epoch_pre_v3_omit_it`).
- **Stale-sender dispatch racing the rekey.** The reconnect rekey waits on
  the sender's lifecycle gate, which is held across the budget charge, the
  stamp, and the enqueue (issue-#686 fence,
  `src/server/game_data.rs`); a stale socket's frame is dismissed with no
  charge. Dispositioned by the completed lifecycle-capture-point sweep
  (ARM-C030); the gate is released before backpressured fan-out completion,
  so the rekey never waits on a queue drain.
- **Epoch saturation.** Both bump paths (`prepare_client_to_room`, the
  reconnect resume) use `saturating_add`, can never regress an epoch, and log
  loudly at `u32::MAX` (`src/server/connection_manager.rs`,
  `src/server/reconnection_service.rs`). The terminal-incarnation reuse is
  unreachable in practice (~2^32 incarnations of one sender) and is reviewed
  by inspection; no pin.
- **Failed-restore rollback.** `restore_reassigned_connection` resets the
  roomless transient identity's stamp state to 0, dominated by the
  reconnect-path epoch resume on the retry. Dispositioned by the
  failed-restore and retry review above (2026-09-30).
- **Cross-epoch exact gap accounting.** Each incarnation restarts `seq` at 1,
  so a sender's loss ranges from different epochs overlap numerically; a
  merge that ignored `epoch` would swallow the newer incarnation's loss
  record into the older epoch's range and the client would never learn of
  the newer loss. The single merge rule
  (`gaps_merge`, `src/coordination/outbound_queue.rs`) requires epoch
  equality and is shared by the queue's gap reports and the writer's
  pending unsupported-format report, so one clause guards both. Now pinned
  (`cross_epoch_gaps_of_one_sender_stay_distinct_ranges`): epoch-4 and
  epoch-5 supersession losses of one sender must surface as two distinct
  ranges, each carrying its own epoch. Red-proofed by removing the
  epoch-equality clause in a probe: the ranges collapsed into one
  epoch-4 range and the pin failed; the probe was reverted byte-identically.
- **Old-epoch frames queued across the reconnect.** Fan-out appends in stamp
  order and the data lanes drain FIFO, so a recipient's undelivered
  old-epoch frames precede every new-epoch frame and no spurious gap is
  reported for them; per-epoch loss attribution is the pinned merge rule
  above, and cross-epoch supersession attribution is pinned
  (`latest_key_spans_sender_epochs_and_reports_the_replaced_epoch`).

With this review, the delivery slice's reconnect epoch/sequence family has a
recorded disposition. The coverage rows for reconnection and coordination
gain the new evidence; their remaining items are unchanged.

### C1 latest coalescing keys and generations review (2026-10-01)

At `b851bf50` (main after #717), reviewed the delivery slice's "latest
coalescing keys and generations" case families. Disposition per family; no
violation was reproduced. One explicit-pin gap was closed.

- **Key composition `(from_player, room_id, key)`.** An equal application
  key from a different sender, routed through a different room, or carrying
  a different key value is an independent stream. Owner and room isolation
  are pinned (`latest_supersede_requires_matching_stream_owner_and_room`);
  the key value now has its own pin
  (`latest_supersede_requires_the_matching_key_value`): two keys of one
  sender in one room both deliver in enqueue order with no supersession
  counter movement and no gap report. Red-proofed by probing `latest_key()`
  to a constant key: the second value superseded the first (`losses: 1`)
  and the pin failed on the enqueue outcome; the probe was reverted
  byte-identically. Cross-epoch, the key deliberately excludes `epoch` so
  one logical stream continues across a sender's reconnect; the
  supersession report carries the replaced (older) incarnation's epoch
  (`latest_key_spans_sender_epochs_and_reports_the_replaced_epoch`).
- **Class/key contract at dispatch.** A v3 `latest` frame without `key`, a
  `reliable`/`volatile` frame with one, and any class/key on a pre-v3
  sender are refused `InvalidDeliveryClass` before the payload cap and the
  relay-budget charge, before fan-out, and without consuming a relay
  sequence (pinned e2e `invalid_delivery_class_does_not_consume_a_relay_sequence`
  over all four illegal pairings;
  `pre_v3_sender_with_delivery_metadata_rejects_invalid_delivery_class`;
  v2 wire tests). The queue's `InvalidMetadata` fail-closed guard is
  defense in depth behind the dispatch gate
  (`queue_rejects_control_data_and_mismatched_delivery_metadata`).
- **Generation shielding.** After a room transition, the coalescing scan
  and the volatile-eviction scan match only current-generation rows: a
  stale-generation same-key row is neither superseded nor evicted, stale
  rows drain in fence order before the transition barrier, and a
  dropped-full report lands after the barrier
  (`room_transition_shields_stale_generation_rows_from_latest_scans`).
  A stale-scope arrival is canceled by `scope_matches` before any scan.
- **Supersession mechanics.** Each supersession removes the exact
  predecessor, emits its causal `LatestSuperseded` gap carrying the
  predecessor's `(from_player, epoch, seq)`, and enqueues the successor
  with the key's original pendency time, so a continuously superseded key
  neither extends its coalesce deadline nor loses its causal report
  (`latest_supersession_appends_successor_and_reports_exact_predecessor`;
  e2e `latest_coalescing_reports_exact_gap_before_successor`; the
  anti-starvation bound is pinned by
  `continuously_superseded_latest_key_still_reaches_the_socket`).
- **Saturation paths.** A latest arrival at a full data lane evicts the
  oldest current-generation volatile with a causal `VolatileDropped`
  report, never a reliable row; with no eligible victim the arrival drops
  with `LatestDroppedFull` (`full_latest_evicts_oldest_volatile_before_dropping_arrival`,
  `volatile_replaces_oldest_volatile_but_never_reliable`,
  `sustained_latest_overload_coalesces_reports_without_fail_close`); an
  unreportable loss fails closed
  (`lossy_change_fails_closed_when_report_lane_is_full`).
- **Coalescing window.** Only a `Latest` front arms the batch window and it
  releases on window elapse, batch threshold, or queue progress; an
  interleaved control pop never consumes the armed budget; the pre-v3
  legacy lane never coalesces and fails closed on a `Some(Latest)` row
  (`regression_198_latest_behind_reliable_still_coalesces`,
  `interleaved_control_pop_preserves_armed_latest_batch_budget`,
  `pre_v3_data_never_arms_latest_coalescing_deadline`,
  `latest_row_on_legacy_lane_fails_closed_as_accountability_breach`).
- **Counter conservation.** Per-class counters conserve every terminal
  outcome, including latest supersession
  (`per_class_metrics_conserve_every_terminal_outcome`).

With this review, the delivery slice's latest coalescing keys/generations
family has a recorded disposition. The coordination and queues coverage row
gains the new evidence and moves to partially reviewed: its delivery-side
queue families are dispositioned, while the reservation/commit
cancellation and panic seam of `RoomMessageTransaction` still needs its own
review.

### C1 mixed encoding and unsupported conversion review (2026-10-02)

At `3b83e00e` (main after #720), reviewed the delivery slice's "mixed
encodings and unsupported conversions" case families. Disposition per
family; no violation was reproduced. One explicit-pin gap was closed: the
pre-v3 recipient side of an opaque refusal had no end-to-end evidence.

- **Negotiation boundary.** A requested `game_data_format` outside the
  deployment's supported set is refused with a budget-charged
  `UnsupportedGameDataFormat` error and downgrades to JSON, the universal
  text floor (`test_rkyv_game_data_format_request_falls_back_to_json_and_is_not_advertised`,
  `test_opt_in_rkyv_and_protobuf_negotiate_and_advertise`). Format
  negotiation is protocol-version-agnostic.
- **Same-format and lossless cohorts.** A JSON sender reaches every
  recipient as text; a MessagePack payload reaches same-format recipients
  as a direct binary cohort and JSON recipients through a lossless
  MessagePack-to-JSON decode, with no error amplification
  (`mixed_json_and_message_pack_relay_without_error_amplification`).
- **Opaque refusal.** rkyv and protobuf payloads carry no schema the
  server can convert, so every cross-format recipient is skipped instead
  of receiving a lossy guess (`decode_binary_to_json` refuses both). A
  same-format peer still receives byte-identical strict-v3 envelopes;
  cross-format v3 peers receive an exact `UnsupportedFormat` gap report
  before any later frame plus the per-sender rate-limited advisory
  (`opaque_opt_in_encodings_relay_directly_and_report_cross_format`).
  The refusal is pair-complete: every directed pair from an opaque source
  is unsupported, and the preflight unit matrix pins the same decision per
  pair (`unsupported_binary_fallback_preflight_is_exact`).
- **Pre-v3 recipients (new pin).** A v2 queue never accumulates a pending
  unsupported report (`record_unsupported_format` refuses non-v3 queues)
  and the report writer keeps its own v3 gate, so a `DeliveryReport` can
  never leak onto a v2 wire. The omission is still counted
  (`websocket_messages_dropped`, per-connection `dropped_for_you`) and the
  recipient still receives the rate-limited advisory, now pinned by
  `v2_recipients_of_opaque_payloads_get_advisories_without_v3_reports`:
  a v2 JSON and a v2 MessagePack recipient of one opaque rkyv frame each
  observe no payload frame, one advisory, no report, and a control plane
  that keeps flowing through the sender's leave. Red-proofed by probing
  the opaque refusal into a lossy JSON fabrication: both v2 recipients
  received the fabricated `GameData` frame and the pin failed; the probe
  was reverted byte-identically.
- **Oversized fallback.** A cross-format payload whose decoded JSON would
  exceed the outbound cap is refused by the preflight before cache
  allocation and accounted as an omission
  (`binary_fallback_decode_budget_rejects_compact_tree_before_cache_allocation`).
- **Amplification under load.** The throttled unsupported-format storm
  scenario (a weaker recipient must not be evicted; advisories only) is
  pinned by the nightly-only
  `unsupported_message_pack_fallback_does_not_flap_weaker_recipient` and
  the report/advisory ordering conformance tests
  (`conformance_gap_counters_are_causal_with_rate_limited_unsupported_advisories`,
  `conformance_unsupported_advisory_requires_prior_report_but_not_adjacency`);
  the storm cohort stays out of the default CI run by design.

With this review, the delivery slice's mixed encodings and unsupported
conversions family has a recorded disposition. The relay-routing coverage
row is fully reviewed.

### C1 permitted volatile loss and exact gap/report accounting review (2026-10-02)

At `b4d30b1a` (main after #723), reviewed the delivery slice's "permitted
volatile loss" and "exact gap/report accounting" case families. Disposition
per family; no violation was reproduced. Two composed-path pin gaps were
closed with one real-socket pin.

- **Queue-level lossy drops.** Supersession, full-lane volatile eviction,
  and dropped-full arrivals each drop at most one row per lossy enqueue and
  emit a causal exact gap (`try_enqueue_latest`, `try_enqueue_volatile`):
  the matrix is pinned at queue level
  (`latest_supersession_appends_successor_and_reports_exact_predecessor`,
  `full_latest_evicts_oldest_volatile_before_dropping_arrival`,
  `volatile_replaces_oldest_volatile_but_never_reliable`,
  `room_transition_shields_stale_generation_rows_from_latest_scans`,
  `sustained_latest_overload_coalesces_reports_without_fail_close`), and the
  supersession half is pinned end to end
  (`latest_coalescing_reports_exact_gap_before_successor`). An unreportable
  loss never drops silently: `fail_accountability` fails the whole queue
  closed (`lossy_change_fails_closed_when_report_lane_is_full`), so loss can
  never outrun its report capacity.
- **Coordinator fan-out drops.** Accounted drops land in both the server-wide
  counter and the per-connection ledger (`record_queue_outcome`);
  accountability-unavailable closes the connection loudly; a cancelled park
  resolves attempted+abandoned without closing (the recipient is not at
  fault, and latest/volatile loss is part of the delivery model).
- **Teardown and writer abandonment.** Abandonment counts per class from the
  queue and batcher, and the abandoned-in-flight fence abandons the remainder
  rather than write a hole no report covers
  (`close_flush_never_writes_the_queue_behind_an_abandoned_write`): the
  observable stream stays a gap-free prefix plus exact reports.
- **Generation fences.** A stale-scope lossy arrival is canceled
  (CANCELED, `websocket_deliveries_canceled`), not dropped-and-reported: the
  epoch bump plus transition barrier make the boundary self-describing, and
  stale rows drain before the barrier.
- **Report exactness mechanics.** Lossy enqueues reserve causal report
  capacity before mutating the data lane (`can_record_gap`); the single merge
  rule requires epoch equality (`cross_epoch_gaps_of_one_sender_stay_distinct_ranges`);
  frontier stamps clamp to what was written and commit only after flush;
  exact ranges are never throttled while the advisory prose is limited to 1/s
  per sender; the 256-range bound rolls over; the v3-only gates hold at
  record and write time. Each is pinned (queue and writer unit tests, the
  conformance auditor's counter-delta/range-validity oracles, and the golden
  wire tests).
- **Persistence across reconnect.** Reports do not persist across reconnect
  by design: a resumed recipient is baselined by authoritative
  `SenderWatermark`s, and the cumulative per-connection ledger survives a
  rekey. Permitted silent drops are limited to advisory `RelayStats` frames
  on a full control queue (cumulative counters; the teardown is the signal)
  and the farewell advisory skip on a connection that is closing anyway.
- **New pin (closes both composed-path gaps).** No PR-lane test had observed
  a real volatile eviction over a socket, and no test had observed the
  per-connection `dropped_for_you` ledger move off zero.
  `flooded_nonreading_recipient_observes_exact_volatile_gaps_and_dropped_for_you`
  (`tests/v3_game_data_sequencing_e2e.rs`) floods 2,000×16 KiB volatile
  frames at a silent recipient whose data lane is two slots: the sender is
  never backpressured and the recipient is never closed; the observed seqs
  plus the exact disjoint `VolatileDropped` ranges must cover the whole
  offered stream; the cumulative `volatile.dropped` counters (wire report
  and class ledger) must equal the missing count; `dropped_for_you` must be
  non-zero in both the `RelayStats` frame and the server-side connection
  ledger; and a marker frame must arrive with the stream's next seq.
  Red-proofed by suppressing the causal gap report at the volatile-eviction
  site: coverage never closed (`delivered=19, gaps=[]` with 1,981 counted
  drops) and the pin failed; the probe was reverted byte-identically. The
  class-ledger conservation read settles before asserting equality: the
  writer records a delivered row after its socket write resolves, so the
  ledger can lag the recipient's observation by a scheduling beat (first
  CI run caught exactly that sampling race, 18 counted vs 19 observed).

With this review, the delivery slice's permitted-volatile-loss and
gap/report-accounting families have recorded dispositions. Reviewed by
inspection with no separate pin: the advisory limiter's oldest-sender
eviction at its 256-sender cap (the bound itself is pinned by
`unsupported_notice_limiter_bounds_sender_state`), and the metadata-less
`record_unsupported_class` branch that sits behind the fail-closed arm.

### C1 transaction reservation/commit cancellation and panic review (2026-10-02)

At `9e07ecd7` (main after #724), reviewed the recovery slice's opening seam:
cancellation and panic at `RoomMessageTransaction` reservation and commit
(`commit_room_messages_if_members_with_hook` and its sibling
`broadcast_to_room_if_with_hook`). One defect class was reproduced and fixed;
every case family now carries a disposition.

- **Structured cancellation at the transaction's awaits.** Every pre-hook
  terminal path (batch canceled, slow consumer, channel closed, routing
  change, hook rejection, hook error) already recorded each reserved frame
  and retried or returned explicitly; the lane's spawned jobs cannot be
  dropped by a caller (detached-job pin at the lane level), so the only
  caller-visible cancellation is process teardown (drain row).
- **Red-first defect: panic released reservations without accounting.** A
  panic inside the commit hook, the phase callback, or the broadcast replay
  hook unwound through its publication path and dropped every held permit
  silently: no `websocket_deliveries_canceled` movement, while the same
  terminal paths reached by `Err`/`false` each count exactly once. Red
  evidence: `panicking_commit_hook_releases_and_accounts_every_reservation`
  failed with `left: 0, right: 4` and
  `panicking_phase_callback_accounts_remaining_frames_and_never_delivers_phase_one`
  failed with `left: 0, right: 1` on the unfixed code; the broadcast
  replay-hook pin was red-probed against the fixed code by disabling
  `ConditionalReservationGuard`'s accounting flag (`left: 0, right: 2`);
  the probe was reverted byte-identically.
- **Fix (class sweep).** Reservation ownership on both publication paths now
  flows through drop-accounting guards (`RoomBatchReservationGuard` and a
  sibling `ConditionalReservationGuard` of the same design) that count each
  still-undelivered reserved frame exactly once on any exit that is not an
  explicit, accounted terminal path. The two explicit helper functions and
  all twelve manual call sites were removed; the guards cover the window
  from guard arm (immediately after the batch reservation resolves) through
  commit, so a missed accounting exit is unreachable there, including for
  future early returns. The commit loop consumes permits through the guard,
  so its own per-frame accounting never double-counts.
- **New pins (one per fixed seam).** The three pins (two red-first, one
  red-probed) cover each fixed seam. `panicking_commit_hook_releases_and_accounts_every_reservation`:
  a panicking commit hook delivers no frame, counts all four reserved frames
  exactly once, releases recipient capacity (a follow-up transaction's worth
  of `try_send` succeeds), and surfaces as the job's panic.
  `panicking_phase_callback_accounts_remaining_frames_and_never_delivers_phase_one`:
  a panicking phase callback delivers phase zero exactly once, never
  delivers phase one, counts the unpublished phase-one frame, and releases
  its capacity.
  `panicking_broadcast_replay_hook_releases_and_accounts_every_reservation`:
  a panicking broadcast replay hook delivers no frame, counts both reserved
  frames, and releases their capacity. All three bind the observed panic to
  its sentinel message, not just to `is_panic`.
- **Panic recovery shape (by inspection, no new pin).** Each panic surfaces
  as the room-event job's `JoinError`, which the lane isolates (pinned,
  `panicking_room_event_isolated_from_the_next_job`) and converts to a
  caller error, so each caller's existing publication-failure arm (for
  example the join fallback) runs unchanged. A panic after the hook's
  durable mutation commits leaves phase zero or nothing published; the
  reconnect baseline is the client-driven recovery path, matching the
  recorded degraded-restore disposition. The broadcast pin drives
  `broadcast_to_room_if_members_with_hook`, whose wrapper differs from the
  production replay-hook callers only in membership filtering before the
  same guarded core.
- **Sibling sweep.** `broadcast_to_room_if_with_hook` had the same silent
  window inside its replay hook; its reservations now flow through a sibling
  guard of the same design, and its drain/continue/rejection paths keep
  their exact prior accounting semantics. `reserve_one_if`'s parked waits
  were already fenced (`ParkedWaitAccounting`, #417).

With this review, the coordination and queues coverage row is fully
reviewed: its remaining reservation/commit cancellation and panic families
carry pinned evidence and the row moves to reviewed. The recovery slice
continues with deadlines, wall-clock versus monotonic expiry, drain/shutdown
with queued data, and process-loss behavior (admin/shutdown coverage row).

### C1 maintenance and deadlines expiry boundary review (2026-10-02)

At `98d86306` (main after #725), reviewed the recovery slice's
deadlines-at-boundary and wall-clock-versus-monotonic families across
`src/server/maintenance.rs`, `heartbeat.rs`, `dashboard_cache.rs`, and
`src/deadline.rs`. No defect was found; the one unpinned player-visible
boundary now carries a pin, and every family carries a disposition.

- **The activity-reaper pair flips once at the boundary (new pin).**
  `collect_expired_clients` and `request_activity_timeout_if_expired` both
  read monotonic `tokio::time::Instant` and agree at exactly `ping_timeout`:
  the snapshot does not collect the client and the atomic revalidation
  refuses to pin the close, while one tick later both expire and the
  revalidation pins the `ActivityTimeout` close. The pairing is what lets a
  Pong arriving between the snapshot and the revalidation rescue the
  connection (the entry-guard exclusion documented on the revalidation).
  New pin `activity_reaper_expiry_flips_once_at_the_ping_timeout_boundary`
  (paused clock), red-proofed by flipping the snapshot comparison to `>=`
  and the revalidation to `<`: the pin failed at the exactly-at survival
  assertion; the probe was reverted byte-identically.
- **Zero timeout disables the reaper end to end (pinned, existing).** The
  cleanup task's `ping_timeout.is_zero()` guard short-circuits the snapshot,
  pinning the documented "`0` disables the activity reaper" contract
  (`zero_ping_timeout_disables_activity_reaper`). The revalidation predicate
  has no internal zero guard by design; its only production callers sit
  inside that guarded loop.
- **Monotonic decision paths (pinned, existing).** Reaper, throttle,
  reconnect window, room GC, dashboard staleness, and the cleanup-claim
  window all decide on the runtime clock, and `tests/clock_source_scan.rs`
  walls production time reads behind injectable or tokio seams. Boundary
  pins: `should_update_last_seen_throttles_until_threshold_elapses`
  (inclusive by design for the last-seen database-write throttle),
  `reconnect_eligibility_flips_once_at_the_monotonic_deadline` (strict),
  `wall_clock_step_cannot_reap_monotonic_fresh_occupied_room`,
  `monotonic_idle_rooms_are_reaped_despite_fresh_wall_stamps`,
  `every_activity_path_refreshes_monotonic_liveness`,
  `cleanup_claim_and_prune_boundaries_run_on_monotonic_time`, and
  `staleness_gate_decides_on_monotonic_elapsed_time` (strict).
- **Wall-clock changes cannot open or close a monotonic deadline.**
  Reconnect records capture both clocks at the same moment; a wall-clock
  jump rewrites every stored UTC field but not the decision deadline
  (`wall_clock_jumps_cannot_open_or_close_the_reconnect_window`). Room rows
  pair the wall `last_activity` stamp with the monotonic liveness stamp, and
  the wall fallback exists only so a foreign row insertion cannot become an
  immortal room. The drain's advertised wall-clock deadline is clamped by
  one grace period for later observers (`wait_before_close_since`), so an
  overflowed sentinel or a backwards step cannot stretch the drain
  (in-file pins). The public `ReconnectionToken::is_expired`/`is_valid`
  wall-clock answers are embedder conveniences documented as not the
  admission decision; verified to have no server-internal caller.
- **Deadline overflow never inverts into immediate expiry (pinned,
  existing).** `deadline::after`/`saturating_after`/`wait_until` are pinned
  in file and consumed by the backpressure, reconnect-window, ping-write,
  and shutdown-wait seams; the shutdown deadline arithmetic saturates, and
  the dashboard's staleness conversion saturates
  (`chrono::Duration::from_std(..).unwrap_or(chrono::Duration::MAX)`).
- **Sibling sweep of expiry predicates (recorded dispositions).**
  Rate-limit window (inclusive,
  `window_admits_up_to_limit_then_expires_at_the_inclusive_boundary`),
  batching write deadline (inclusive,
  `selected_write_expires_at_or_after_deadline_without_completing_accounting`),
  room-state expiry at caller-injected now
  (`is_expired_at_times_windows_off_last_activity_at_the_callers_now`), and
  the database room-idle comparisons (strict, consistent with the in-memory
  reaper) are each pinned or inspected-consistent. The
  `InMemoryDistributedLock` lease predicates uniformly read `expires_at >
  now` with no dedicated fail-open/fail-closed branch; covered off-boundary
  by real-time tests and recorded here by inspection, since an exactly-at
  early expiry errs toward releasing a lease, the safe direction for a
  coordination lock and not player-visible.

The maintenance and deadlines coverage row moves to partially reviewed: the
expiry-boundary and clock-source families are reviewed and pinned, while
churn growth and dashboard cost remain measurement work for C3/C5. The
recovery slice continues with drain/shutdown racing active reconnect claims
and queued data, cleanup racing join/reconnect, and process-loss behavior.

### C1 drain/shutdown with queued data and active reconnect claims review (2026-10-03)

At `54feb610` (main after #726) with this review's fix, reviewed the
recovery slice's drain/shutdown family across `src/server/shutdown.rs`,
`connection_manager.rs`, `reconnection_service.rs`, `room_service.rs`,
`spectator_service.rs`, the coordinator's initial-transition registration
(`src/server.rs`), and the per-connection close path
(`src/websocket/connection.rs`). Two accounting defects were found and
fixed; every family carries a disposition.

- **A committed reconnect claim always reaches the close fan-out
  (fence verified).** `begin_shutdown_drain` takes
  `shutdown_drain_commit_gate` before flipping the drain atomic, so a
  baseline commit either finishes under the gate before the flip or sees
  `should_commit() == false` and refuses. The restored identity is inserted
  into `connection_manager` before the coordinator commit, so the later
  `close_connections_for_shutdown` iteration sees it; a fan-out that ran
  before the swap pins the transient socket, and the `Shutdown` reason is
  classified as crossing the identity swap and is carried into the restored
  connection's close signal (pinned,
  `reassign_still_adopts_entry_pinned_for_shutdown`). New upgrades are
  refused while draining, with a post-registration recheck pinning the
  inline 4000 if the flip races the insert. The committed-claim end state —
  `Reconnected` baseline, then the coded 4000 — is therefore guaranteed and
  is pinned piecewise: the wire shape by
  `shutdown_drain_sends_goingaway_and_closes_4000_without_reconnect_record`
  and the swap-crossing pin above.
- **A drain flip during a parked baseline reservation was misaccounted
  (fixed, new pin).** The initial-transition reservation's backpressure
  park had no drain arm, so the outer drain race dropped the parked future
  and the parked-wait guard resolved the attempt as
  `websocket_messages_dropped` — the sibling conditional-delivery park
  records the identical event as `websocket_deliveries_canceled` with an
  explicit not-a-drop pin. The reservation park now carries the same biased
  drain arm (cancellation precedence over capacity and expiry), and the
  pre-attempt refusal moved into the reservation itself (pinned by
  `pre_flipped_drain_refuses_the_initial_transition_before_counting`). New
  pin `drain_flip_during_initial_transition_park_cancels_instead_of_dropping`,
  red-proofed by reverting the fix: the flip counted a dropped message and
  left the cancellation ledger untouched.
- **Two silent releases of a reserved baseline (fixed, new pins).** A
  failed baseline build and a drain-gated commit refusal each released the
  reserved initial frame with no paired outcome for the counted attempt —
  the same class the #725 panic-accounting fix closed for transaction
  hooks. Reservation ownership now flows through
  `InitialTransitionReservationGuard`, defused only when the commit
  resolves the attempt. `drain_gated_commit_refusal_accounts_the_reserved_baseline`
  and `failed_baseline_builder_accounts_the_reserved_transition` and
  `dropped_registration_between_reservation_and_commit_accounts_the_attempt`
  (external cancellation mid-build) are red-proven against the unfixed
  revision;
  `committed_initial_transition_resolves_its_attempt_exactly_once` pins the
  no-double-count property on the committed path. Release-path pins assert
  the freed queue slot with a follow-up send on a one-slot channel.
- **Close ordering and queued data (contract-consistent, pinned
  piecewise).** The close frame is written by the per-connection send task
  after a bounded flush (one second per close step), so a coded 4000 never
  overtakes queued frames; a remainder past the budget is abandoned and
  counted, never written late. A cancelled mid-write frame makes the
  remainder abandoned instead of flushed (a gap-free prefix that stops
  early; a hole never). Per the protocol contract, messages abandoned
  during close need no gap records because the recipient's own disconnect
  terminates the observable stream; the conservation identity
  `attempted = delivered + abandoned + unsupported` holds per class, and a
  pending unsupported-format report is flushed before the close frame.
- **Shutdown closes are terminal for reconnection state (pinned,
  existing).** A draining unregistration skips the reconnection record,
  discards the pre-issued token, and hard-removes the room row; a record
  registered just before the flip is discarded when the removal observes
  the `Shutdown` reason
  (`draining_unregister_discards_reconnect_when_drain_starts_during_leave`,
  `shutdown_drain_sends_goingaway_and_closes_4000_without_reconnect_record`).
  Replay rings are instance-local memory, so a restart cannot resume them;
  the restart-invalidates-tokens behavior is pinned in the multiprocess
  suite.
- **Shutdown-close observability (recorded disposition).** The drain's
  close fan-out is logged but there is no exported counter distinguishing
  code 4000 closes; upgrade refusals during drain are counted
  (`websocket_upgrades_rejected_draining`) and abandoned queue frames are
  counted per class. A dedicated 4000-close counter is filed as follow-up
  observability work (#727), not a correctness defect.

The admin and shutdown coverage row moves to partially reviewed: the drain
choreography, its commit fence, queued-data close ordering, and reconnect
interactions are reviewed and pinned or fixed, while distinct-metric
export remains follow-up work. The recovery slice continues with cleanup
racing join/reconnect and process-loss behavior versus documented limits.

### C1 authentication admission boundary review (2026-10-03)

The tolerated source-charge race below is superseded by
[F15 in the production correctness audit](production-correctness-audit.md#f15-concurrent-handshake-rejection-consumes-a-source-retry-budget).
The earlier experiment established ceiling conservation, not rejected-source
retry availability.

At `d70867db` (main after #734), reviewed the resource-and-input-safety
slice's unauthenticated-admission families across `src/auth/middleware.rs`,
`src/auth/rate_limiter.rs`, the room-side budgets in `src/rate_limit.rs`,
and the connection receive loop's handshake handling
(`src/websocket/connection.rs`). No defect was found; every family carries
a disposition and the two named remaining cases are now pinned.

- **Unauthenticated flood posture (verified).** Every `Authenticate`
  spends the app's handshake windows before credential verification
  (`resolve_app_id` precedes `verify_connect_token`), and any resolution
  or token refusal breaks the receive loop and closes the socket — a
  refused peer cannot retry on the same connection. Pre-handshake
  application frames are refused `MISSING_APP_ID` and close the
  connection; the log-safety gate rejects hostile app IDs before any
  policy path; app-ID length is capped (`MAX_APP_ID_LENGTH`).
- **Auth timeout boundary is absolute (pinned,
  `pre_handshake_activity_does_not_extend_the_auth_deadline`; red-proofed
  by making the deadline slide per read).** The pre-handshake deadline is
  frozen at `connection_start + auth_timeout_secs`; protocol-level
  keep-alives and other inbound frames neither extend it nor reclassify
  the cut as idle. The cut keeps code 4001 / `auth_timeout`, and a cut
  with received frames correctly stays out of the zero-frame disconnect
  counter. Config bounds (5–60s, no disable) were already pinned; the
  deadline is the only admission-bound deadline in the receive loop (the
  ping-write and pong deadlines are per-operation caps by contract, and
  the idle window is intentionally activity-reset).
- **Concurrent admission conserves the ceiling (pinned,
  `concurrent_handshakes_conserve_the_app_ceiling_and_count_every_rejection`;
  red-proofed by disabling app-window enforcement).** 8 sources × 2
  racing handshakes against a ceiling of 4 admit exactly 4 under the
  worst-case probe/commit race; each of the 12 rejections increments the
  aggregate and auth rejection counters exactly once. The enforcement rests
  on the commit-time re-check under the limiter entry lock
  (`concurrent_rate_limit_enforcement` pins the primitive); a rejection
  never charges the other window, and the documented worst case is one
  wasted stamp in the offending source's own window under a probe/commit
  race (the #502 split-budget pin covers the sequential composition; this
  pin covers the concurrent one).
- **Room-side budgets (verified, previously reviewed).** The room
  creation/join/signal/relay budgets check-and-charge atomically under
  the entry lock (`try_*`/`charge` on `RateLimitEntry`), the error-reply
  gate charges under the connection's own serialization, and the
  budget/refusal accounting pins from the earlier budget and error-reply
  sessions hold. `PlayerRejectionStats` forensics are saturated-add and
  reset with the window.

The Authentication coverage row moves to reviewed: unauthorized traffic
cannot enter a room, limits count refusals exactly once, concurrent
admission conserves the ceiling, and the auth timeout boundary is
absolute and activity-immune. The resource-and-input-safety slice
continues with queue/replay bounds, parser boundaries, and metrics label
cardinality.

### C1 metrics label cardinality review (2026-10-03)

At `85abff77` (main after #735), reviewed the resource-and-input-safety
slice's metrics-label-cardinality family across `src/metrics.rs`, the
Prometheus renderer (`src/websocket/prometheus.rs`), and the bounded
`/metrics` dashboard snapshot (`src/websocket/metrics.rs`). No defect was
found; every label surface carries a documented bound with a pin or tested
lifecycle wiring.

- **Per-connection ledgers are registration-scoped (verified, pinned).**
  `connection_delivery_stats` and `slow_consumer_eviction_attributions`
  key by live player id: registered at connection registration
  (`src/server/connection_manager.rs`), re-keyed in both directions across
  a reconnection identity swap, and removed at unregistration.
  `attribution_ledgers_accumulate_rekey_and_unregister` pins the
  accumulate/rekey/unregister/no-resurrection lifecycle, including the
  zero-ledger-exists-only-for-bounding rule.
- **Per-app relay attribution is allowlist-bounded (verified, pinned).**
  `app_relay_bytes` records only senders with an app policy
  (`check_and_charge_relay_bytes` charges under `if let Some(policy)`), so
  open-mode client-chosen app IDs never create series and the map is
  bounded by the allowlist.
  `allowlist_reload_prunes_revoked_app_relay_series` pins the #552
  pruning of a revoked tenant's series on allowlist reload.
- **Client-chosen game-name maps are response-bounded (verified).**
  `roomsByGame` and `gamePercentiles` are derived from the dashboard view
  per request and truncated by `bound_response_game_map` on both the
  current view and every history sample (issue #518); nothing accumulates
  them server-side.
- **Shutdown closes are counted at the coded close fan-out (new, #727).**
  `websocket_shutdown_disconnects` counts registered connections torn down
  with the server-initiated 4000 close, classified at the semantic close
  step after every reason override, so the drain close fan-out is
  observable without log scraping. The drain pin proves one closed
  connection counts exactly once, and the activity-reaper pin proves a
  non-shutdown close cannot land in the counter
  (`tests/close_code_semantics_e2e.rs`). A late registration refused
  during a drain never registered, so it stays under
  `websocket_upgrades_rejected_draining`.

The metrics label cardinality family is closed with bounded-series
dispositions. The resource-and-input-safety slice continues with
queue/replay bounds and parser boundaries.

### C1 parser boundaries and queue/replay bounds review (2026-10-03)

At `48bdc7fb` (main before this change), reviewed the
resource-and-input-safety slice's parser-boundary families (depth, size,
malformed frames, Unicode, numeric boundaries) across the ingress parsers
(`src/websocket/token_binding.rs`, `src/protocol/binary.rs`, `serde_json`
typed envelope decodes) and the conversion path
(`src/websocket/sending.rs`). One hardening was landed with differential
evidence: ARM-C030.

- **Depth (hardened).** rmp-serde decode into a recursive target leaned on
  that dependency's internal 1024-level guard, not a wire contract; the
  boundary is now an explicit 128-level scan before any recursive decode
  (ARM-C030 for the rationale, differential evidence, and pins). The same
  class was swept: the v3 binary envelope decodes through flat `rmp::decode`
  field reads, the JSON envelope decodes under serde_json's 128-level limit,
  and the token-bound binary envelope shares the scanner. rkyv and protobuf
  payloads are opaque to the server by design and are never decoded. On
  production 2 MB stacks no abort was reachable through the locked
  rmp-serde 1.3.1; the hardening removes the dependency-version dependence.
- **Size.** The transport caps inbound frames at `2 × max_message_size` and
  the receive loop re-checks `max_message_size` before parsing; per-encoding
  payload ceilings (`security.max_game_data_bytes`, #634) gate game data at
  admission; the conversion preflight bounds the decode input against the
  outbound budget before any allocation
  (`binary_fallback_decode_budget_rejects_compact_tree_before_cache_allocation`).
- **Malformed frames and numeric boundaries.** Every malformed JSON,
  MessagePack, and binary envelope returns a classified parse error with a
  budget-charged refusal; fatal classes disconnect with a farewell, other
  classes keep the connection. MessagePack integers outside the value domain
  and non-UTF-8 strings are decoder errors; the strict v3 envelope pins
  exact field types (`src/protocol/binary.rs` tests).
- **Unicode.** Player names canonicalize through `icu_casemap` and
  `unicode-normalization` with length caps (identity slice); wire strings
  are UTF-8-validated by both decoders before use.
- **Queue and replay bounds.** The delivery-side queue families (bounds,
  saturation, coalescing, counter conservation) carry their dispositions in
  the delivery reviews above; the reconnect replay ledger is bound by the
  reconnect epoch/sequence review (2026-10-01) and the drain review
  (2026-10-03). No new violation was reproduced this review.

With this review, the parser-boundary families have recorded dispositions.
The resource-and-input-safety slice continues with inactive records, pending
detach/claim retention, task ownership, rate-limit rejection accounting, and
error and logging paths under pressure.

### C1 inactive records, pending detach/claim retention, and task ownership review (2026-10-04)

At `dd37153b` (main after #737), reviewed the resource-and-input-safety
slice's inactive-record, pending detach/claim retention, and task-ownership
families across the connection manager, reconnection service and manager,
maintenance sweeps, spectator service, moderation, the WebSocket connection
loop, and the shutdown/drain paths. No defect was found; every audited
record and task carries a verified removal or abort on all exit paths.

- **Inactive records (verified clean).** Every audited map is bounded by a
  paired lifecycle: connection admission slots release exactly once on
  unregistration (with a loud saturated underflow guard); coordinator
  routing maps prune empty room sets and re-sync the active set on every
  mutation; client-supplied labels never key a server-side map (session
  plans, ready sets, room applications, and app relay series are
  server-keyed with maintenance prunes or allowlist-bounded; the
  upgrade-rejection log evicts deterministically). The reconnection
  replay/release families carry their dispositions in the delivery,
  epoch/sequence, and drain reviews above.
- **The pre-issued-token teardown branches are covered by layered
  discards (hypothesis falsified).** The teardown chain in
  `unregister_client_locked` handles draining, snapshot-registration, and
  no-room discards, and its snapshot-unavailable branches
  (`Ok(None)`, roster miss, storage error) fall through with no explicit
  discard. A review hypothesis claimed each such exit leaks the
  pre-issued token past teardown. The hypothesis is false: the same
  unregister flow always reaches the room-removal path, which discards the
  pre-issued token after the player leaves the room
  (`room_service.rs`), and the maintenance sweep independently cleans up
  clients whose room is missing. The pin
  (`unregister_snapshot_failure_creates_no_broken_reconnect_record`)
  already asserts both the pending-record absence and the pre-issued-token
  discard under a snapshot storage fault.
- **Pending detach/claim retention (verified clean).** Every
  `pending_durable_player_detaches` insert has a removal: direct
  resolution, reconnect reclaim, or the maintenance retry sweep (storage
  success, room deleted, or live reclaim). Spectator
  `pending_unpublished_detaches` entries resolve through owned rollback,
  republished-identity checks, or the retried sweep, and re-queue on read
  failure. Claim records are single-owner with `claim_id` verification on
  every mutation; every expiry surface filters out claimed records so an
  in-flight claim cannot be swept, and every rejection path funnels
  through the claim rollback.
- **Task ownership (verified clean; the one theoretical residual is now
  fixed).** Per-socket
  send/receive tasks are joined; the ping and relay-stats tickers exit on
  the socket close signal that every unregistration requests. Server-level
  tasks are owned: the drain task is joined or aborted at shutdown, the
  cleanup loop is aborted on cancellation via a task-abort guard, the
  dashboard-cache and rate-limiter sweeps hold `Weak` owners and
  self-terminate, and lease renewal aborts on drop. The theoretical owned
  reconnect-transaction residual (#738, ARM-C037 below) is fixed: the
  in-task unwind supervisor is itself `catch_unwind`-guarded with a direct
  claim-release fallback, pinned by
  `supervisor_panic_still_releases_the_reconnect_claim_for_a_fresh_retry`.

With this review, the inactive-record, pending detach/claim retention, and
task-ownership families have recorded dispositions.

### ARM-C037 — A supervisor panic could strand the reserved reconnect claim

| Field | Record |
| --- | --- |
| State, severity | Fixed, low (theoretical: required a second-order unwind that production code could not produce; filed as #738 from the 2026-10-04 task-ownership review) |
| Player impact | If reached, permanent: a claimed reconnect record is exempt from every expiry surface (`expired_cleanup_candidates`, `remove_expired_reconnection`, `cleanup_expired` all filter `record.claim.is_none()`), so the disconnected player's every reconnect attempt would answer `AlreadyInProgress` until process restart — a stuck seat plus a consumed one-time token. |
| Source and revision | `src/server/reconnection_service.rs::spawn_reconnect_transaction`, reviewed at `dd37153b`. The transaction's `catch_unwind` covered `handle_reconnect_owned`, but the in-task unwind supervisor arm that handles its panic ran OUTSIDE that guard while the recovery snapshot (`ReconnectPanicRecovery`) may already hold the reserved claim — the sole claim reservation sits inside `handle_reconnect_owned`. An adversarial falsification pass confirmed the pre-supervisor region is panic-free and nothing aborts the inline-awaited `JoinHandle`, so no production path reached the strand today; the invariant was hygiene-by-convention across the supervisor's callee tree, not a structural property. The join seam's stranded creation lock self-heals via the distributed TTL lease (`src/distributed.rs`); the leave seam reserves nothing — the reconnect claim was the only permanent-strand surface. |
| Invariant | A panic anywhere in an owned transaction's recovery path must not leave reserved, expiry-exempt state stranded; the recovery layer is part of the panic surface it manages. |
| Confidence and reproduction | Red-first: a one-shot test seam (`panic_owned_room_supervisor_for_test`) fires at the top of the supervisor body while `ReconnectAfterReassignment` has already populated the snapshot's claim. Pre-fix, the supervisor panic escaped as a `JoinError`, the log-only arm returned, and the fresh-retry `claim_reconnection` failed (`supervisor_panic_still_releases_the_reconnect_claim_for_a_fresh_retry` red at the retry expect). An earlier outer-`JoinError`-arm recovery shape was rejected: holding the snapshot `Arc` across `task.await` extends the snapshot's `RoomEventMutationGuard` hold past the task boundary and deterministically broke `correlated_reconnect_panic_after_terminal_does_not_send_a_second_result` — recovery must stay inside the task. |
| Disposition | The supervisor body is now wrapped in its own `AssertUnwindSafe(..).catch_unwind()`. On a supervisor panic it logs `Owned reconnect transaction unwind supervisor panicked` and resolves the record by the transaction's commit state, mirroring the supervisor's own branch: a committed terminal response consumed the one-time token, so the record is completed (consumed); an uncommitted transaction leaves the token unspent, so the record is released for a fresh retry. Both manager actions are claim-id-checked with warn no-ops when the supervisor already acted before panicking. The full rollback is deliberately not retried — code that just panicked can panic again — and the record actions are panic-free (tokio-lock based, poison-tolerant snapshot read). The outer `task.await` error arm stays log-only: with the supervisor guarded, reaching it requires runtime-shutdown cancellation, where all in-memory claim state dies with the process. PR #743 review (Cursor Bugbot) caught the fallback's first shape releasing unconditionally, which would have reopened a delivered token; red-proven by `supervisor_panic_after_terminal_consumes_the_delivered_token` beside the fresh-retry pin. Pre-existing residual noted, not introduced here: a panic between `complete_claimed_reconnection` and the `opening_accounted` swap skips the `players_joined` increment; left to the metrics row. |

### C1 rate-limit rejection accounting review (2026-10-04)

At `dd37153b` (main after #737), reviewed the resource-and-input-safety
slice's rate-limit rejection accounting family across
`src/rate_limit.rs`, the auth sliding windows, the error-reply gate, the
join/spectator/signal lanes, relay byte charging, and connection admission.
No defect was found: every refusal path charges exactly once, every counter
lands on the budget that refused, and no path double-charges or inflates.

- **Charges and counters are paired exactly once (verified).** The compound
  room-creation charge is both-or-neither; the relay charge is all-or-nothing
  per budget with the room-ceiling rejection deliberately retaining the
  sender charge (pinned); the signal preflight never consumes and records a
  rejection only when it owns the drop; every retryable handshake, parse,
  moderation, authority, and drain refusal charges the error-reply gate
  exactly once via the charged helpers, and farewell/terminal refusals never
  charge. Auth windows keep rejections free via probe-before-commit, with
  the documented one-self-tightening race still counting every rejection
  (pinned). Admission refusals consume no slot, so no budget is consumed
  unaccounted.
- **The drain-window creation refusal is deliberately budget-free (now
  pinned).** The create-while-draining fast-path runs before the
  join/creation budget charge, while everything else refused in the same
  window spends its bucket. The drain comment shows the choice is
  deliberate: the drain-window flood bound is the charged error-reply gate
  (issue #518), not the join bucket. The asymmetry is now pinned by
  extending `draining_server_rejects_room_creation_without_consuming_join_locks`:
  the drain-window creation refusal creates no budget entry, and an
  existing-room join admitted in the same window spends exactly one join
  attempt.

With this review, the rate-limit rejection accounting family has a recorded
disposition.

### C1 error and logging paths under pressure review (2026-10-04)

At `dd37153b` (main after #737), reviewed the resource-and-input-safety
slice's error/logging-under-pressure family across the WebSocket hot loop,
the relay send path, heartbeat, the messaging helpers, and the subscriber
in `src/logging.rs`. Two hardenings landed with this review (ARM-C031,
ARM-C032); everything else is verified bounded or charged.

- **Rejected app-ID log forged log lines (fixed, ARM-C031).** The
  `Public app ID rejected` warning logged the raw client-supplied app ID
  with a Display field in exactly the arm where the log-safety gate had
  rejected it, so control characters in a rejected ID could forge operator
  log lines. The ID is now Debug-escaped, matching the pre-gate escaping
  pattern already used at the sibling anomalous-path warnings. A sweep of
  every remaining `%app_id` log site found only gate-vetted or typed-UUID
  fields.
- **Undeliverable-relay warning flooded logs (fixed, ARM-C032).** The
  per-recipient warning in `notify_on_undeliverable` fired once per
  undelivered frame per recipient with no throttle, while the in-band
  advisory it accompanies was already rate-limited to one per sender per
  second; one sender with an unsupported encoding into a large room could
  flood operator logs. The warning now rides the advisory cadence and
  carries the suppressed count. Delivery reports, advisories, and drop
  counters are unchanged.
- **Error-reply amplification (verified clean).** Every polite per-frame
  reply charges the per-connection budget and exhausts to one `4006`
  close; relay error branches drop the lifecycle gate before re-acquiring
  it in the refusal reply; teardown writes are deadline-bounded and
  first-wins.
- **Log content and volume (verified clean, one disposition).** No
  hot-path log includes raw frame bodies, payloads, or credentials; parse
  violations log decoder errors without content; upgrade and metrics
  rejections use per-source quiet periods. The heartbeat
  persistence-failure warnings fire inside the per-player heartbeat
  throttle (default 30 s cadence); the documented `Duration::ZERO`
  "update every message" mode combined with a persistently failing
  database would warn per frame. This is accepted: the mode is explicit
  operator configuration, the default cadence bounds the warnings, and the
  failure itself is loud by design. The subscriber in `src/logging.rs` is
  a cold path — filter selection, JSON/text formatting, and a rolling
  file appender that fails open to stdout (pinned by
  `file_appender_init_failure_falls_back_without_panicking`, guard
  deliberately leaked for process lifetime) — and carries no payload
  content, so the call-site review above covers the family.

With this review, the error and logging paths under pressure family has
recorded dispositions. The resource-and-input-safety slice closes with one
carry-over: its configuration-validation family is half dispositioned —
reload consistency carries the 2026-10-01 allowlist/key reload review,
while default coherence and validation breadth (malformed documents,
env-override interactions) remain with the Config and reload coverage row
below.

### C1 client and deployment boundaries review (2026-10-04)

At `a0af63b1` (main after #739), reviewed the C1 slice's client and
deployment boundary families: the four shipped reference clients
(`clients/browser`, `clients/native`, `clients/fortress`,
`clients/fortress-wasm`) against the reconnect/report/fallback/negotiation
contract, and the plain/TLS listener boundary with the optional features.
Four parallel audits; one reproduced defect class fixed; every family
carries a disposition.

- **Reference-client downgrade abort (fixed, ARM-C033).** The server
  refuses an unsupported requested `game_data_format` with a budget-charged
  `Error` enqueued BEFORE `Authenticated` (pinned wire order, server
  `tests/e2e_tests.rs`) and downgrades the session to JSON. Both the native
  and the browser reference client kept a first-frame gate that accepted
  only `Authenticated`/`AuthenticationError`, so an opaque request against
  a default (knob-off) deployment aborted a viable, contract-conformant
  session: native exit 2 `expected Authenticated, got Error` (reproduced
  live against a default-config server), browser the same fatal at the
  equivalent gate. The intended pre-room `ProtocolInfo.game_data_formats`
  diagnostic was unreachable in both clients for this ordering. Both
  clients now consume exactly one downgrade notice, adopt JSON for every
  post-handshake wire decision (send shape, inbound classifier, format
  gate), emit a non-fatal notice event, and stay fatal for repeat notices,
  other error codes, and authentication refusals. Native pins:
  `handshake_downgrade_error_adopts_json_and_continues`,
  `handshake_stays_fatal_for_other_frames_and_repeat_notices`. Browser pin:
  the `advanceAuthenticateHandshake` block in `orchestrator.test.ts`.
- **Native downgrade live cells (session 362, #741 item 1).**
  `unsupported_opaque_requests_downgrade_to_json_and_relay_between_reference_clients`
  runs rkyv and protobuf requests against a real server with default encoding
  knobs. Each cell runs two native client processes. Both must consume one
  downgrade notice
  before `Authenticated`, negotiate v3, reach the shared success barrier,
  and exit successfully. Each peer must receive exactly the other's JSON
  payload with the sender UUID and v3 delivery stamps. This extends the
  ARM-C033 unit controls to the handshake, format adoption, relay, and
  process completion paths. A temporary mutation that retained the refused
  encoding failed before room creation. The restored client passed both
  cells. Restore exercisability remains open in #741.
  The staged changelog check rejected this test-only work (#797). The checker,
  hook, and CI dependency detector now exempt the test directories under the
  four known client roots. Literal roots keep nested runtime `src/tests`
  paths outside the exemption. Data-driven controls cover both classes and
  mixed test/runtime changes. No runtime change or changelog entry is needed.
- **Native cross-format accountability live cell (session 364, #741 item 2).**
  The opted-in rkyv interop scenario keeps its native-to-native relay wave,
  then starts a native JSON recipient and a raw rkyv WebSocket peer on the
  same server. The peer sends one opaque payload and a valid JSON continuation.
  The recipient must consume the exact `UnsupportedFormat` gap report before
  its advisory, receive only the continuation with the sender UUID and v3
  stamps, meet its normal success criteria, and exit successfully. This
  exercises the shared native accountability path for opaque refusals. It
  does not add a protobuf cross-format cell. The follow-up wave has one
  absolute deadline and leaves the existing healthy wave's deadlines intact.
  Removing native report validation made the process reject the advisory
  for lacking a prior causal report. The restored source passed the live cell.
- **Native Fortress negative control (session 366, #741 item 6).**
  Two native game processes drive 600 active callbacks with at most one
  admission per callback. They then drain their outbound queues and complete the
  existing final acknowledgement exchange. The healthy validator must reject
  both reports for completed-send rate and sends per callback. The control
  also requires a substantial workload, matching delivery ledgers, zero relay
  faults, and successful process exits. Active traffic metrics freeze before
  final drain so drain writes cannot inflate the measured rate.
  Disabling the shared throughput checks made the live negative cell fail.
  The restored validator passed both live cells. A mutex isolates their timed
  workloads under the hosted runner's normal parallel test settings.
  The final healthy run exposed zero rollback on one peer despite clean
  delivery and checksum gates (#804). The healthy socket holds gameplay inputs
  from startup until the local game reaches frame four. Synchronization controls
  still flow. This prevents a startup backlog from bypassing prediction and
  forces repair within the existing eight-frame window. The socket releases
  retained inputs in order, then returns to its normal delivery path.
  Fortress source is private compatibility-fixture code. The changelog gate
  now classifies the two literal Fortress source roots as internal (#803).
  Native and browser reference-client runtime changes still need release notes.
- **Native Fortress drain and restart (session 367, #741 item 7 slice).**
  A Unix-only cell waits for both native peers to publish atomic gameplay
  checkpoints. Each checkpoint proves an unfinished game at or beyond frame 120,
  rollback repair, matching checksums, bidirectional traffic, and zero relay
  faults. The harness verifies both peers are alive before it sends SIGTERM
  to the real server with a one-second drain grace.
  Both peers must fail within one shared bound. Each failure must include
  the shutdown advisory and the server's coded 4000 `server_shutdown` close.
  A successful report, an unrelated error, a panic, or the normal process
  deadline cannot satisfy this control. The server must exit successfully
  within the separate drain bound.
  The harness starts a new server on the same port. Fresh peers with new
  identities must complete the full healthy workload and delivery gates.
  This proves service after restart, not restoration of the interrupted game.
  Suppressing the disconnect abort made the live cell fail on an unrelated
  send error despite receiving the shutdown advisory. The restored fixture
  passed the drain cell and both existing live workloads.
  Process and file guards clean owned resources on assertion failure.
  Inbound overflow and restore exercisability remain open in #741.
  This cell does not cover WASM shutdown behavior.
- **Native Fortress handshake close (session 368, #741 item 7 slice).**
  A Unix-only cell allows the first typed synchronization reply through the
  relay and retains later replies in its existing bounded FIFO. Requests and
  other controls still flow. Both peers must publish an atomic checkpoint
  after a successful partial synchronization step, with zero gameplay frames
  and positive completed traffic in both directions.
  The harness then sends SIGTERM to the real server. Both peers must receive
  the shutdown advisory and coded 4000 `server_shutdown` WebSocket close,
  then exit normally with code one within the shared fault bound.
  Each peer reports its phase again when it handles the close. The harness
  checks the same identity, partial synchronization, zero gameplay frames,
  and bidirectional traffic at the close. An earlier checkpoint cannot substitute
  for this close-time proof.
  Disabling the reply gate made the live cell fail because a peer had reached
  `Running` at the close. The source was restored before final validation.
  Healthy peers and the WASM fixture keep their normal reply delivery.
  Inbound overflow, restore exercisability, and WASM fault cells remain open
  in #741.
- **Native Fortress inbound overflow (session 369, #741 item 7 slice).**
  Both real peers first demonstrate healthy gameplay, rollback, and matching
  checksums. The harness stops both game consumers at explicit file barriers
  while transport polling continues. The creator sends genuine captured
  Fortress inputs in fresh, contiguous relay envelopes. The queue limit
  remains 256 frames. The receiver must retain exactly 256 frames, identify
  the first rejected application sequence and server sequence/epoch, and
  exit with code one within ten seconds. The sender observes the departure;
  the server remains live. No healthy report, panic, or deadline expiry is
  accepted. Replacing the overflow error with silent dropping makes the live
  cell fail its bounded-exit assertion. The shared native/WASM adapter now
  returns overflow evidence; both owners propagate the error immediately.
  Native unit coverage pins the admission boundary with valid codec bytes.
  Restore exercisability and WASM fault cells remain open in #741.
- **WASM Fortress active-game drain (session 370, #741 item 7 slice).**
  The browser harness waits for a Rust-origin `Running` checkpoint from each
  no-thread Godot runtime. Each checkpoint requires confirmed gameplay,
  rollback, matching checksums, and completed bidirectional relay traffic.
  It then sends SIGTERM to the real server. Both runtimes must stop within
  ten seconds with the shutdown advisory and coded 4000 `server_shutdown`
  close. The advisory stops new gameplay while transport polling continues
  until each peer receives its own close. Final reports retain the same
  identities and unfinished gameplay;
  healthy completion, unrelated failures, panic, and deadline expiry refuse
  acceptance. The server must exit normally. Existing healthy and capped
  admission cells retain their exact delivery-ledger checks. Interrupted
  games allow in-flight frames at shutdown. Validator controls reject the
  wrong close code, wrong cause, missing advisory, and vacuous checkpoints.
  WASM restart, partial-handshake close, inbound overflow, and reference
  restore exercisability remain open in #741.
- **WASM Fortress restart (session 371, #741 item 7 slice).**
  The runner first requires the active-game drain proof above. It closes
  both old browsers and waits for the server to exit normally. It then
  starts the same binary on the same port. Two fresh no-thread Godot peers
  must pass every released healthy, runtime-identity, and exact delivery-ledger
  gate. The harness keeps separate drain and restarted-game artifacts, with
  the binary, build, port, process, and peer identities in a restart record.
  Identity controls reject reuse across either peer role. Partial-handshake
  close, inbound overflow, and restore exercisability remain open in #741.
- **WASM Fortress partial-handshake close (session 372, #741 item 7 slice).**
  The `sync-close` cell waits for both Rust runtimes to report an actual
  `Synchronizing` event with nonzero, incomplete progress and bidirectional
  handshake traffic. The relay releases one sync reply and retains later
  replies, so a retry backlog cannot finish the handshake in one poll.
  Each runtime freezes Fortress progression at that point
  and continues polling the real signaling transport. The harness drains the
  server and requires both peers to report its advisory and coded 4000 close
  within ten seconds, with no gameplay or unrelated relay fault. It keeps
  each pre-close checkpoint and terminal report. Validator controls reject
  empty or completed handshakes, early gameplay, missing traffic, and wrong
  close causes. Healthy and drain cells hold startup inputs through local
  frame four, as the native fixture does, to force a real prediction and
  correction before requiring rollback evidence (#815). A paired-session
  control covers smooth delivery with zero rollbacks and the configured
  correction path. Failure artifacts retain periodic Rust-origin probe
  metrics and active/sync checkpoints. WASM inbound overflow and reference
  restore remain in #741.
- **WASM Fortress inbound overflow (session 375, #741 item 7 slice).**
  The browser cell requires two healthy active-game checkpoints before the
  fault. Both Rust runtimes freeze Fortress consumption while real Godot
  transport polling continues. The harness waits for existing writes to
  settle, then releases a bounded creator replay of genuine captured inputs
  in fresh relay envelopes. The receiver must stop within ten seconds at
  the unchanged 256-frame limit. Its terminal report identifies the first
  rejected application sequence, sender, server sequence, epoch, and retained
  queue. Exact counter and ledger deltas distinguish accepted frames from
  the rejected frame. Gameplay cannot progress after the freeze. The server
  stays live; unrelated errors and healthy completion refuse acceptance.
  A paired-session control reaches healthy rollback and then fills the
  real adapter with valid inputs. Moving the capacity rejection past frame
  256 makes that control fail. Browser oracle controls reject missing or
  incorrect fault evidence, ledger deltas, traffic, and continued gameplay.
  Live producer identity comes from its Rust snapshot; receiver identity
  comes from its terminal report. Healthy and capped-admission cells retain
  their existing gates. The controlled restore cells below close the final
  reference-client gap in #741.
- **Native controlled restore (session 376, #741 item 4).**
  Repeated release-file controls exercise real v3 reconnects. The client
  captures the private room token, keeps the player and room identity,
  requires token rotation and replay status, and replaces membership,
  readiness, delivery cursors, and connection counters from the snapshot.
  Old engine callback channels and physical pair state are discarded.
  A finalized restore waits for a fresh plan. Logical exchange debt survives,
  but current members require fresh sends and receipts. Incumbents reset
  exchange evidence when the restored incarnation is announced.
  The relay cell sends traffic during two confirmed absences, checks exact
  nonzero watermarks, and receives the next stamped packet after each
  restore. Missed gameplay never becomes a receipt. A live mesh cell sends
  reliable data before restore, then requires fresh reliable and unreliable
  exchanges after rebuilding both data channels. The Unix drain cell holds
  an already-open replacement socket, starts the real server drain, and
  requires a bounded `SERVER_DRAINING` refusal with no restore or success.
  State-machine controls cover malformed identity/token/replay snapshots,
  stale membership and readiness, callback replacement, and old exchange
  evidence. Only `PLAYER_ALREADY_CONNECTED` retries, within a bounded
  teardown window and the run deadline. Automatic reconnect and game-state
  resync remain outside this reference client's scope. Browser and released
  Fortress fixtures do not gain reconnect initiation.
- **Opaque over a v2 negotiation (fixed with the same sweep).** The native
  client validated an opaque request against the requested version only;
  the `ProtocolInfo` `None`-version (v2) arm skipped every format check,
  and the browser's advertisement gate is version-blind. `game_data_formats`
  is not version-gated on the wire, so a v2-capped deployment advertising
  rkyv would have carried the clients' attribution-less binary shape over
  v2, violating the reference clients' own v3-only opaque constraint
  (#627). Both clients now refuse an opaque request on a sub-v3
  negotiation (`opaque_request_on_a_v2_negotiation_is_refused` native; the
  `negotiated < 3` guard browser-side).
- **Docs drift (fixed, ARM-C034).** `clients/README.md` still said the
  Fortress fixtures pin released client 0.8.0/0.9.0; both fixtures pin
  `=0.13.0` since #588. The browser README described the runtime as
  JSON-only, which stopped being true when opaque negotiation landed.
  Both corrected.
- **Sound families (verified, no defect).** Browser: delivery reports
  (exact gaps, counter deltas, advisory causality, `RelayStats`),
  fallback (plan replacement, ICE loss, `PeerTransportStatus`), and
  version/format selection match the server; reconnect initiation is
  absent by documented scope (`clients/browser/README.md`), with the
  inbound `Reconnected`/watermark arms correct at unit level. Native:
  accountability model, transport fallback (cripple, TURN bad-secret,
  host-star, Direct rejection), and negotiation happy paths match and are
  pinned. The initial C1 review found no native reconnect initiation or
  restore exercisability; session 376 adds the controlled restore cells
  described above. Automatic recovery remains outside the documented scope.
  Fortress fixtures: the
  "without silent loss" invariant is substantiated by executable CI gates
  on both stacks (cross-peer ledger equality, contiguity, queue-age and
  checksum gating; both families add an asserted expected-negative
  control); they are WebSocket-only, so they evidence no
  ICE-fallback claim.
- **Deployment boundaries (verified, gaps filed).** The listener cannot
  half-start: every fallible startup step precedes the bind, the listener
  socket exists only inside `bind_tcp_listener`, and start logs follow the
  bind on both paths. TLS cannot be silently enabled (validation refuses a
  `tls.enabled` config on a non-TLS binary, pinned + CI lane) and TLS-on
  fails closed pre-bind on invalid material; mTLS token binding is pinned
  e2e over the real binary. `legacy-fullmesh` is binary-local, spawns a
  separate unauthenticated plane on port+1 with a loud warning and a
  collision guard, and cannot be reached from the main router.
  `trace-validation` and `allocation-tracking` are inert dev seams.
  The ARM-C035 and ARM-C036 coverage gaps are closed (issue #740): the
  drain→4000 close path over TLS and the failure-after-partial-startup
  regressions are pinned over the real binary in
  `tests/tls_deployment_boundaries_e2e.rs`. The Fortress native harness
  gaps are closed by the live cells recorded above (#741).

The client and deployment boundary slice has recorded dispositions. The
reference-client gaps in #741 and deployment gaps in #740 are closed.
External-platform acceptance remains separate from this code and live-test
evidence.

### ARM-C044 — Reference-client error diagnostics exposed room tokens

| Field | Record |
| --- | --- |
| State, severity | Fixed, low |
| Player impact | A malformed server snapshot could copy its reconnect bearer token into native and browser client error output. Unexpected snapshot diagnostics could expose it too. |
| Source and revision | `clients/native/src/wire.rs::next_server_message` and `client.rs` text/binary decoder and unexpected-handshake diagnostics, and the browser wire decoder, delivery-class validator, and handshake gates, reviewed at `78ef4936` during session 376 (#819). |
| Invariant | Protocol failures stay fatal without emitting room tokens, raw frames, or invalid field values. |
| Confidence and reproduction | Red-first malformed `RoomJoined` and `Reconnected` snapshots contain a valid token and an invalid lifecycle value. The handshake and active-session controls fail when either the raw frame or serde error text reaches the error event. Binary controls use token-bearing metadata keys and encoding values; the browser controls use a token-bearing message tag and delivery class. |
| Disposition | Both text paths share a safe decoder. Errors retain frame bytes, error category, line, and column. Unexpected handshake diagnostics omit snapshot payloads. Browser envelope errors and JavaScript parser excerpts also omit input contents. Binary diagnostics omit untrusted decoder text and metadata keys. Token controls cover native handshake/runtime paths, browser classifiers, delivery validation, and the public browser join flow. |

### ARM-C033 — Reference clients aborted the server's JSON downgrade handshake

| Field | Record |
| --- | --- |
| State, severity | Fixed, medium |
| Player impact | On any deployment without the opaque-encoding knobs (the defaults), a reference client requesting `rkyv`/`protobuf` could not join at all: the session died at the handshake with `expected Authenticated, got Error` instead of continuing on the JSON floor the protocol guarantees. |
| Source and revision | `clients/native/src/client.rs` `authenticate` first-frame gate and `clients/browser/src/page/orchestrator.ts` `authenticate` gate, reviewed at `a0af63b1`; server side `src/websocket/connection.rs` (Error enqueued before `Authenticated`, session downgraded to JSON). |
| Invariant | A refused `game_data_format` downgrades the session to JSON; a client must consume the pinned notice and continue on the downgraded negotiation. |
| Confidence and reproduction | Native reproduced live: default-config server + `--protocol-version 3 --game-data-format rkyv --create-room` → exit 2 with `expected Authenticated, got Error`. Browser identical by code reading (same gate shape, same pinned server order). |
| Disposition | Both clients consume exactly one downgrade notice and adopt JSON for every post-handshake wire decision; repeat notices, other error codes, and auth refusals stay fatal. Pins listed in the review section above. |

### ARM-C034 — Client documentation described stale pins and a JSON-only runtime

| Field | Record |
| --- | --- |
| State, severity | Fixed, low |
| Player impact | None on the wire; client authors were told the Fortress fixtures validate SDK 0.8.0/0.9.0 (actual pin `=0.13.0` since #588) and that the browser runtime never accepts binary frames (opaque negotiation does). |
| Source and revision | `clients/README.md:20,21,58` and `clients/browser/README.md` binary-frame paragraph, reviewed at `a0af63b1`. |
| Invariant | Shipped documentation describes the shipped flag surface and pin set. |
| Confidence and reproduction | Direct file comparison against `clients/fortress/Cargo.toml` / `clients/fortress-wasm/Cargo.toml` and `wire.ts`'s format-conditional classifiers. |
| Disposition | Both documents corrected in this change. |

### ARM-C035 — The drain→4000 close path over TLS has no test

| Field | Record |
| --- | --- |
| State, severity | Fixed, medium (coverage gap closed 2026-10-04, issue #740) |
| Player impact | A regression in the TLS shutdown wiring or rustls close would give wss players abrupt closes without the coded `4000 server_shutdown`, undetected by CI; the plain-socket contract is pinned, the TLS path was not. |
| Source and revision | `src/main.rs` TLS serve/shutdown wiring; plain-only contract test `tests/close_code_semantics_e2e.rs`; reviewed at `a0af63b1`. |
| Invariant | The drain choreography (GoingAway advisory, coded 4000, bounded exit) holds identically over TLS. |
| Confidence and reproduction | Direct proof of absence: the mTLS e2e spawns the real TLS binary but never exercises shutdown; no TLS drain test existed. No defect claimed. |
| Disposition | `tests/tls_deployment_boundaries_e2e.rs::shutdown_drain_over_tls_advises_then_closes_4000_and_exits_bounded` spawns the real TLS binary, seats a v3 client over wss, delivers SIGTERM, and pins the advisory (deadline anchored at the drain, `retry_after` mirroring the configured grace), the `4000 server_shutdown` close, and a clean bounded process exit. Unix-only (the drain trigger is a signal); Windows keeps the plain-socket pin. Red-proven: with the configured 1 s grace replaced by the 30 s default, the deadline/retry-after assertions fail loudly. |

### ARM-C036 — Failure after partial startup has no regression coverage

| Field | Record |
| --- | --- |
| State, severity | Fixed, low (coverage gap closed 2026-10-04, issue #740; invariant verified holding at `a0af63b1`) |
| Player impact | None today; a future regression could ship a half-started or falsely-announced server unnoticed. |
| Source and revision | `src/main.rs` startup order and `src/websocket/routes.rs::bind_tcp_listener`, reviewed at `a0af63b1`. |
| Invariant | A fallible startup step after background-task spawn (bind conflict, invalid TLS material) must abort with no listener and no "Server started" announcement. Holds by construction: every `?` precedes the bind and logs follow it. |
| Confidence and reproduction | Direct proof of absence: no EADDRINUSE / invalid-PEM / log-ordering test existed. |
| Disposition | Two regressions in `tests/tls_deployment_boundaries_e2e.rs` pin the invariant (unix-only; Windows keeps the in-process order verification): `port_bind_conflict_exits_nonzero_without_start_announcement` (an occupied port must exit non-zero, attribute the abort to the address-in-use error, and announce no start) and `invalid_tls_pem_exits_nonzero_without_announcement_or_listener` (invalid PEM must exit non-zero, attribute the abort to the TLS material, announce nothing, and leave no listener reachable on the port). |

### C1 config and reload coverage review (2026-10-04)

At `a479d3a4` (main), reviewed the last two open families of the Config and
reload coverage row: default coherence and validation breadth (malformed
documents, env-override interactions). Three parallel audits (defaults
coherence, malformed documents, env-override interactions), every candidate
defect reproduced against the real binary before the fix, five defect classes
fixed (ARM-C038..ARM-C042 below), one default-coherence defect fixed
(ARM-C043), and every family carries a disposition.

- **Non-object JSON source silent revert (fixed, ARM-C038).** A JSON source
  whose root was not an object replaced the whole merged document
  (`merge_values` catch-all), so a truncated write leaving `null` in a
  mid-precedence `config.json` silently discarded every lower-priority source
  and booted on compiled defaults plus whatever the higher sources set —
  exit 0, process healthy (reproduced live: `null` cwd file + inline
  `{"port":1234}` → port 1234, all other knobs default). Position-dependent:
  the same `null` in the highest source hard-errored. Now any present source
  with a non-object root is a hard error naming the source and the root kind,
  at every precedence position
  (`non_object_json_source_is_a_hard_error_naming_the_source`).
- **`logging.level` silent revert (fixed, ARM-C039).** The custom
  `LoggingConfig` deserializer downgraded an unrecognized level string to a
  stderr note and a wrong-typed value (number/bool/object) to a silent
  `None` — the only knob where a present-but-invalid value did not fail
  `load()`, contradicting the loader contract and the sibling
  `logging.rotation` treatment (reproduced live: `level:7` → exit 0,
  `level: null`, no diagnostic). The field now parses through `LogLevel`'s
  own strict deserializer; case/whitespace tolerance and the
  `warning`/`err` aliases survive, unknown strings and non-string values are
  hard errors (`invalid_log_level_string_is_a_hard_error`,
  `non_string_log_level_is_a_type_error`,
  `log_level_aliases_and_case_are_still_accepted`).
- **Stat-failing config file treated as absent (fixed, ARM-C040).**
  `read_file_source` gated on `Path::exists()`, which reports `false` for a
  broken symlink, symlink loop, or unsearchable parent, so a configured file
  that could not be stat'ed was silently skipped in favor of lower-priority
  sources (reproduced live: `SIGNAL_FISH_CONFIG_PATH` at a symlink loop →
  defaults, exit 0; a dangling symlink behaved identically). Now the source's
  directory entry is checked without following the final symlink
  (`symlink_metadata`): `NotFound` there is the one tolerated outcome, and
  every present-but-unreadable shape — dangling symlink, symlink loop,
  permission errors — is a hard error naming the path
  (`config_file_that_fails_stat_is_a_hard_error_naming_the_path`, covering
  both symlink shapes).
- **Env override key depth overflow (fixed, ARM-C041).** `set_nested_value`
  and the resulting `Value`'s recursive drop recursed once per `__` segment
  with no cap; `std::env` permits far deeper keys than any config path.
  Reproduced live: a 40k-segment `SIGNAL_FISH__A__A__…` variable aborted the
  process at startup with a stack overflow (SIGABRT). Overrides beyond 16
  segments (`MAX_ENV_OVERRIDE_DEPTH`; the deepest canonical path is 4) now
  fail with a named error
  (`env_override_deeper_than_the_segment_cap_is_a_hard_error`). The same
  class was already closed on the document path: serde_json's 128-level
  recursion limit bounds every JSON source and env JSON value, now pinned for
  the config path (`deeply_nested_config_source_is_a_parse_error_not_a_crash`).
- **Order-dependent case-variant duplicate env overrides (fixed, ARM-C042).**
  Two case variants of one override name (`SIGNAL_FISH__PORT` and
  `SIGNAL_FISH__port`) map to one knob; resolution was first-in-iteration
  (unspecified `std::env::vars()` order) behind a misleading
  "canonical and legacy" warning (reproduced live). Same-class duplicates now
  hard-error naming both variables; true canonical-vs-legacy alias pairs keep
  their pinned order-independent canonical-wins resolution
  (`duplicate_case_variant_env_overrides_are_a_hard_error_naming_both_vars`;
  existing `canonical_app_access_env_keys_win_over_legacy_keys_in_either_order` /
  `canonical_app_list_env_wins_over_legacy_list_in_either_order` re-run green).
- **Default per-IP budget equaled one default roster (fixed, ARM-C043).**
  `default_max_connections_per_ip` (24) equaled exactly one fully seated
  default room (8 players + auto-derived 2× spectators = 16), leaving zero
  per-IP slack for reconnect churn behind one NAT, while its own comment
  claimed 16-player headroom (arithmetically 48 seats). The default is 64
  with a corrected comment, pinned by a data-driven coherence test
  (`default_per_ip_budget_admits_a_full_nat_roster_with_churn_slack`); the
  config-reference drift guard and docs were updated with it.

Clean dispositions:

- **Defaults vs guards:** with the documented-by-design metrics-credential
  gate satisfied, `Config::default()` passes every numeric, cross-field,
  protocol-window, transport, TURN, session, metrics, logging, and rate
  guard (guard-by-guard trace recorded in the session notes); enum defaults
  round-trip through the loader's serialize→merge→deserialize pipeline.
- **Malformed documents:** unparsable JSON, wrong types at any depth (file
  side now pinned beside the pinned env side:
  `wrong_typed_file_value_is_a_hard_error_naming_the_knob`), u8/u64
  overflow, floats on integer knobs, invalid UTF-8, BOM, trailing garbage,
  directory-at-path, and permission errors all hard-error with source or
  knob attribution. Duplicate JSON keys are last-wins by serde semantics;
  legacy normalization runs post-dedup and cannot be confused by them.
- **Unknown keys:** the deny-strict-security / tolerate-elsewhere split is
  deliberate, structurally pinned, and operator-documented; removed-key
  tolerance is pinned. The one credential-bearing structure outside the
  security subtree (`session.ice_servers` entries) tolerates unknown keys by
  the same documented policy, and a missing TURN username/credential is
  warned at validation with the entry index.
- **Env interactions:** precedence (env over every JSON source, source order
  1→6 as documented), scalar/JSON/comma-array value parsing, empty-value
  refusals, secret redaction (`REDACTED_SECRET` + legacy discard paths hard-
  error or strip on every intake path), the app-registry merge (append, not
  replace, with downstream duplicate rejection), and the connect-token
  inline-vs-path conflict are all pinned or dispositioned. The SIGHUP reload
  re-runs the identical load pipeline (sources, env, folds, validation), so
  startup and reload accept/reject identically.
- **Docs vs code:** the ~70-row configuration reference matches the code
  defaults; the audit's three documentation drift findings (run-modes rows
  whose "exact command" fails under the fail-closed metrics gate, the
  development snippet missing `require_metrics_auth`, the README Docker
  trial missing the CORS override its browser-console step needs) are fixed
  in this change.

### ARM-C038 — A non-object JSON config source silently discarded lower-priority sources

| Field | Record |
| --- | --- |
| State, severity | Fixed, medium |
| Player impact | A corrupted/truncated write leaving `null` (or a hand edit leaving an array/scalar) in a mid-precedence `config.json` reverted every lower-priority operator setting (allowlists, caps, timeouts) to compiled defaults while the process appeared healthy; under the documented README posture where env carries the security knobs, the silent revert was fully invisible. |
| Source and revision | `src/config/loader.rs` `parse_json_document` (accepted any JSON root) and `merge_values` catch-all (non-object source replaced the accumulated document), reviewed at `a479d3a4`. |
| Invariant | A config source that is present but invalid is a hard error naming the source, at any precedence position — never a silent substitution of defaults. |
| Confidence and reproduction | Reproduced live at `a479d3a4`: cwd `config.json` containing `null` + `SIGNAL_FISH_CONFIG_JSON='{"port":1234}'` → exit 0, port 1234, every other knob at compiled defaults. |
| Disposition | `parse_json_document` requires an object root and errors naming the source and root kind (`non_object_json_source_is_a_hard_error_naming_the_source`); the loader contract doc lists the non-object case explicitly. |

### ARM-C039 — An invalid `logging.level` silently reverted to the default

| Field | Record |
| --- | --- |
| State, severity | Fixed, low |
| Player impact | None directly; an operator typo (`"warng"`) or wrong-typed value (`7`) started the server on the default log level — on a deploy expecting `trace` or `error`, diagnostics were silently thinner than configured. |
| Source and revision | `src/config/logging.rs` custom `LoggingConfig` deserializer (`Option<serde_json::Value>` + lenient coercion), reviewed at `a479d3a4`. |
| Invariant | A present-but-invalid config value fails `load()` — the same treatment every other knob gets — instead of silently reverting. |
| Confidence and reproduction | Reproduced live at `a479d3a4`: `SIGNAL_FISH_CONFIG_JSON='{"logging":{"level":7}}'` → exit 0, `level: null`, zero diagnostics; `"warng"` → exit 0 with only an unspecific stderr note. |
| Disposition | The field is `Option<LogLevel>`, parsed by `LogLevel`'s strict deserializer (case/whitespace-tolerant, `warning`/`err` aliases kept); unknown strings and non-string values are hard errors. Pins: `invalid_log_level_string_is_a_hard_error`, `non_string_log_level_is_a_type_error`, `log_level_aliases_and_case_are_still_accepted`. |

### ARM-C040 — A stat-failing config file was silently treated as absent

| Field | Record |
| --- | --- |
| State, severity | Fixed, low |
| Player impact | None directly; a deployment whose `SIGNAL_FISH_CONFIG_PATH` (or cwd `config.json`) resolved to a broken symlink or symlink loop silently ran on lower-priority sources — the exact revert-on-provisioning-failure shape the app-registry fold is fail-closed against. |
| Source and revision | `src/config/loader.rs` `read_file_source` `Path::exists()` gate, reviewed at `a479d3a4`. |
| Invariant | `NotFound` on the source's directory entry (checked via `symlink_metadata`, not following the final symlink) is the one tolerated file outcome; every present-but-unreadable shape — dangling symlink, symlink loop, permission errors — is a hard error naming the path. |
| Confidence and reproduction | Reproduced live at `a479d3a4`: `SIGNAL_FISH_CONFIG_PATH` at a self-referential symlink → defaults, exit 0, no log; a dangling symlink behaved identically (verified during adversarial review of the first fix, which only covered the loop). |
| Disposition | The `exists()` gate is replaced by `symlink_metadata` (entry existence without following the final symlink); `NotFound → Ok(None)`, everything else the path-naming hard error (`config_file_that_fails_stat_is_a_hard_error_naming_the_path`, pinned for both the loop and the dangling-symlink shapes). |

### ARM-C041 — A deep env override key crashed the process via stack overflow

| Field | Record |
| --- | --- |
| State, severity | Fixed, medium (robustness; input requires control of the process environment or a corrupted launcher script) |
| Player impact | A hostile, corrupted, or buggy launcher environment variable (`SIGNAL_FISH__A__A__…`) aborted the whole server at startup or SIGHUP — every room's signaling dropped — with no diagnostic beyond the runtime's stack-overflow abort. |
| Source and revision | `src/config/loader.rs` `set_nested_value` recursion and the recursive `Drop` of the built `Value`; no depth cap on `__`-separated override keys, reviewed at `a479d3a4`. |
| Invariant | Recursion over external input is bounded by a named limit (the same class as the wire-decoder depth walls; cf. ARM-C030). |
| Confidence and reproduction | Reproduced live at `a479d3a4`: 40k-segment key → `fatal runtime error: stack overflow`, SIGABRT (exit 134), on the main thread at startup. |
| Disposition | Overrides beyond `MAX_ENV_OVERRIDE_DEPTH` (16; deepest canonical path is 4) fail with a named error (`env_override_deeper_than_the_segment_cap_is_a_hard_error`). The document path was already bounded by serde_json's 128-level recursion limit, now pinned for the config path (`deeply_nested_config_source_is_a_parse_error_not_a_crash`). |

### ARM-C042 — Case-variant duplicate env overrides resolved by unspecified iteration order

| Field | Record |
| --- | --- |
| State, severity | Fixed, low |
| Player impact | None directly; two case variants of one override (`SIGNAL_FISH__PORT` vs `SIGNAL_FISH__port`) silently resolved by unspecified `std::env::vars()` order behind a misleading "canonical and legacy" warning, making the effective config launcher-order-dependent. |
| Source and revision | `src/config/loader.rs` env-override `Occupied` entry arm, reviewed at `a479d3a4`. |
| Invariant | An ambiguous override is refused deterministically; the canonical-vs-legacy alias warning is factually accurate and keeps its order-independent resolution. |
| Confidence and reproduction | Reproduced live at `a479d3a4`: both variants set → legacy-conflict warning (false) and first-iteration winner. |
| Disposition | Same-class duplicates hard-error naming both variables and the knob path; cross-class alias pairs keep canonical-wins with an accurate warning including both names (`duplicate_case_variant_env_overrides_are_a_hard_error_naming_both_vars`; existing either-order alias pins re-run green). |

### ARM-C043 — The default per-IP connection budget equaled exactly one default room roster

| Field | Record |
| --- | --- |
| State, severity | Fixed, low (default coherence) |
| Player impact | A fully seated default room behind one NAT (8 players + auto-derived 16 spectators = 24 registrations, every seat through the per-IP limiter) consumed the default `security.max_connections_per_ip` exactly, so the first reconnect churn or extra tab from that NAT was refused `IpLimitExceeded`; the default's own comment promised 16-player headroom (arithmetically 48 seats) that did not exist. |
| Source and revision | `src/config/defaults.rs` `default_max_connections_per_ip` (24) vs `src/server/room_service.rs` auto spectator capacity (2× player ceiling) and the `connection_manager` per-IP registration gate, reviewed at `a479d3a4`. |
| Invariant | Compiled defaults compose: the documented NAT/LAN use case (16 players + 32 auto spectators) fits inside the default per-IP budget with reconnect churn headroom. |
| Confidence and reproduction | Static roster arithmetic over the registration path (all registrations — players, spectators, reconnects — consume a per-IP slot in `register_delivery`). |
| Disposition | Default raised 24 → 64 with a corrected comment; pinned by `default_per_ip_budget_admits_a_full_nat_roster_with_churn_slack` (data-driven over the roster formula). The parallel `ServerConfig::default()` literal in `src/server.rs` now derives from the same `default_max_connections_per_ip()` instead of a divergent hardcoded 24. Config-reference table, deployment docs, checklist, and example configs updated to the new default. |

### ARM-C045 — Weak tenant keys accepted forged connect tokens

At `49731ecb` (2026-10-08), the connect-token key loader accepted low-order
Ed25519 public keys. Permissive verification accepted `R = identity, S = 0`
under the identity key for arbitrary tenant claims without a signing key.
This requires an operator-configured weak key; generated signing keys are
not affected. See [#821](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/821).

- **Red evidence:** `weak_verification_keys_are_refused_in_every_config_encoding`
  accepted the identity key, and
  `identity_key_cannot_accept_a_signature_forged_without_a_private_key`
  accepted the forged tenant claim against unchanged production code.
- **Fix:** the shared key constructor refuses low-order points and credential
  verification uses `verify_strict`. Configuration validation, startup,
  direct key installation, and SIGHUP all use that constructor.
- **Controls:** identity and order-two keys across all supported base64
  encodings; arbitrary forged claims; startup validation; SIGHUP rejection
  preserving the running allowlist, key, and enforcement posture. Existing
  RFC key, valid-token, expiry, TTL, app-ID, and rotation controls remain.
- **Scope:** this closes weak-key admission. The claim-boundary review below
  closes the remaining connect-token audit. The weak-key finding is ARM-C045;
  ARM-C044 identifies the earlier client diagnostic finding.

### ARM-C046 — Signed connect-token arrays bypassed the object contract

At `4c26fb23` (2026-10-08), a correctly signed JSON array
`["app",1300,"n"]` passed verification. Derived struct deserialization
accepted positional claims despite the documented object format. This needs
a trusted signing key; it is not a signature bypass. See
[#823](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/823).

- **Red evidence:** `signed_claims_require_a_json_object` failed on unchanged
  production because the signed array was accepted.
- **Fix:** after signature verification, require an object before typed
  parsing. Valid JSON whitespace and extension fields remain accepted.
- **Controls:** signed arrays and scalar shapes; duplicate claims, including
  escaped field names; non-integer and out-of-range expiry; malformed and
  trailing JSON; signature-before-claims ordering; exact decoded app identity;
  Unicode nonce byte limits; replay and clock changes. All 21 token unit
  controls pass. The real-socket
  `signed_claim_array_is_refused_without_committing_admission` control proves
  refusal with `CONNECT_TOKEN_INVALID` and valid retry on the same socket.

### C1 connect-token claim-boundary review (2026-10-08)

Reviewed `src/security/connect_token.rs`, the key install and verification
wrappers in `src/server.rs`, and admission in `src/websocket/connection.rs`.
Encoding and total length precede strict signature verification. Object
shape, required typed fields, duplicate known fields, empty identity, and
nonce byte length precede expiry and remaining validity. App binding compares
the decoded identity exactly; no Unicode normalization or case folding occurs.
Existing controls cover token size, missing fields, empty values, unknown
extensions, signature tampering, expiry, TTL, key rotation, and removal.
The new raw-payload controls close the claim ambiguity gaps above.

Admission resolves and charges the app budget before credential checks, then
verifies before capability negotiation or handshake state commit. Every token
refusal uses the charged error-reply path and remains retryable. Existing
real-socket controls cover app mismatch, missing key, expiry, invalid signature,
and global/per-app enforcement; the new shape control covers malformed signed
claims on that same path. Errors contain no claim or credential bytes.

Intentional exclusions: verification uses the current key snapshot and server
wall clock; clock changes can change validity. The TTL ceiling bounds remaining
validity at admission, not lifetime since minting. No issue-time claim exists.
Replay is accepted until expiry, nonce consumption belongs to the operator's
edge, and expiry does not revoke an admitted session. Unknown extension fields
are tolerated. These policies are documented; no further claim defect was
found. Independent adversarial review found no remaining issue in this slice.

### C1 protocol subsystem review (2026-10-05)

At `8f80cc6e` (main after #746), reviewed the protocol coverage row across
`src/protocol/**` and `src/trace_validation.rs` against the row invariant
"V2/V3 decoding, wire bytes, and delivery class match contract", with the
named missing cases (malformed/deep frames, mixed format boundaries) and
the fuzz target `fuzz/fuzz_targets/decode_protocol.rs`. No defect was
found; every hazard family carries a recorded disposition and the two
previously undocumented decode behaviors are now pinned.

- **Delivery-class decode carries explicitly (verified).** `class`/`key`
  are `Option` fields decoded through `deserialize_present_optional`:
  omission is `None`, an explicit `null` fails decode, and no present
  value is ever defaulted at decode. The `None → reliable` floor is a
  relay-layer rule exactly where the documented "omitted class means
  reliable" lives, binary frames are hardwired reliable by contract, the
  v2/v3 gate admits exactly the documented pairings, and the
  `INVALID_DELIVERY_CLASS` before size/seat ordering matches the
  documented validation order (all previously pinned).
- **Strict v3 binary envelope (verified, previously pinned).** The
  reference decoder rejects duplicate/unknown fields, trailing bytes,
  non-UUID senders, and out-of-range stamps without truncation; boundary
  stamps decode verbatim; per-frame encoding is negotiated, never
  sender-controlled; unsupported formats fail with the exact gap plus the
  throttled advisory (ARM-C032 cadence).
- **Depth and size limits are symmetric across paths (verified).** The
  JSON command path leans on serde_json's 128-level recursion limit
  (documented at the scanner constant), the MessagePack ingress and
  fallback conversion run the shared iterative 128-level scanner first
  (ARM-C030), frame and payload caps precede decode on both lanes, and
  the deep-nesting probes pin clean `Err` behavior on both formats
  (`tests/protocol_fuzz_hardening.rs`).
- **Enum and tag handling is fail-closed (verified).** Unknown class,
  encoding, transport, topology, `type`, or error tokens and explicit
  `null` metadata fail decode with `INVALID_INPUT` and the connection
  kept open; `ErrorCode` has no catch-all variant, so unknown codes are
  never silently coerced.
- **Duplicate members have pinned precedence (new pins).** The plain
  JSON lane rejects duplicate members at every typed envelope level —
  tag, content member, and content fields (`duplicate field …` decode
  error) — matching the token-bound lane's frame-wide
  pre-verification rejection; only opaque payload values collapse,
  deterministically last-wins, which is the only representable outcome
  once a never-inspected payload is decoded into a JSON value map (the
  MessagePack path and the Json-in-binary fallback decode
  `decode_binary_to_json` share the same `Value` semantics, so they
  collapse the same way). Pinned by
  `json_duplicate_members_have_pinned_precedence`.
- **Numeric literals have pinned fidelity (new pins).** Integer literals
  inside the `i64`/`u64` range relay exactly; literals outside it take
  serde_json's f64 path and relay as the nearest f64's shortest text
  (2^64 + 1 drifts to f64-exact 2^64 — the documented, bounded float
  approximation class, not a new defect; integer literals outside the
  `i64`/`u64` range are the pinned exception to the unqualified
  "relayed verbatim" payload guarantee, and clients needing exact large
  integers have the signed lane's interoperable range as the normative
  contract); literals beyond the f64 range fail
  decode cleanly instead of relaying an infinity or `null`; `-0`
  re-renders value-equal in float form. The exact-text pins make any
  serde_json number-handling change a loud wire-contract event. Pinned by
  `json_integer_literals_relay_within_the_pinned_fidelity_contract` and
  `json_out_of_range_float_literals_fail_decode_cleanly` in
  `tests/v3_wire_properties.rs`.
- **#1929 update (2026-12-08).** On a connection without token binding,
  the server now keeps the payload of a `GameData` frame with `type`
  before `data` as the client sent it. Integer literals of every size and
  `-0` now relay as sent. Literals beyond the f64 range still fail: the
  fast parse refuses them and the typed parse rejects them. A payload
  object that repeats a key still collapses last-wins, because the fast
  parse declines it and the typed parse decodes it. A client that refuses
  repeated keys, such as the Godot client, therefore never gets one.
  Token-bound connections and `data`-first frames keep the decoded form.
  The same tests pin this now through the production parse.
- **`trace_validation.rs` is a recorder, not a validator (verified).** No
  wire frame passes through it, so no decode bypass exists; its
  fail-closed divergence labeling and queue-close races are pinned
  in-module, and its two documented silent drops stay documented.

The Protocol coverage row moves to reviewed: wire bytes, delivery class,
and depth/size behavior match the contract on every decode path — with
the pinned out-of-i64/u64 integer-literal exception recorded above — and
the remaining numeric/member behaviors are pinned with recorded
dispositions.

## Coverage ledger

All rows were inventoried at `b24b5e13`; the review state of each row is
recorded in its State column below. Paths identify the review seam;
listed tests, models, and fuzz targets are leads, not completed reviews.
Check default, `tls`, `legacy-fullmesh`, `trace-validation`, and
`allocation-tracking` feature combinations where applicable (`Cargo.toml`).
The library modules exported by `src/lib.rs`, the binary, and shipped reference
clients are covered below.

Public entry points to check: `src/main.rs` builds the root listener, including
`/v2` routes, `/v3/client-config`, `/health`, `/readyz`, and metrics endpoints.
`src/websocket/routes.rs` builds `/ws`, `/client-config`, `/health`, `/readyz`,
`/metrics`, `/metrics/prom`, `/v3/ws`, and `/v3/client-config`; its router is
nested under `/v2` by the binary. The binary also has a legacy listener path.
The library API surface is the public modules exported from `src/lib.rs`:
`auth`, `config`, `coordination`, `database`, `distributed`, `logging`,
`metrics`, `protocol`, `rate_limit`, `reconnection`, `retry`, `security`,
`trace_validation`, `server`, and `websocket`. Each row's review state is
recorded in the coverage table below.

Feature coverage also starts unreviewed. Exercise `default=[]`, `tls`,
`legacy-fullmesh`, `tls,legacy-fullmesh`, and `--all-features`. The legacy path
is for local interop and has a separate security posture. `trace-validation`
is an internal verification seam; `allocation-tracking` is a development
benchmark seam. Check those two in the relevant tests and all-feature build;
neither is a deployed capacity preset.

| Subsystem and paths | Invariant to check | Existing evidence lead | Missing cases / next check | State |
| --- | --- | --- | --- | --- |
| Startup and CLI: `src/main.rs`, `src/lib.rs` | Startup rejects bad config; startup failure leaves no listener | `tests/config_and_endpoints_tests.rs`, `tests/tls_deployment_boundaries_e2e.rs`; C1 client and deployment boundaries review above | Startup order verified: every fallible step precedes the bind and start logs follow it, so no half-started server is reachable; the failure-after-partial-startup regressions (bind conflict, invalid PEM post-spawn) are pinned over the real binary (ARM-C036 closed) | Reviewed |
| Config and reload: `src/config/**` | Defaults, validation, and reload preserve one coherent policy | `tests/config_and_endpoints_tests.rs`, `tests/config_validation_coverage_scan.rs`; C1 allowlist and key reload boundary review and C1 config and reload coverage review above | SIGHUP key/allowlist swap order and invalid reload reviewed and pinned; default coherence verified guard-by-guard against `Config::default()`; malformed-document and env-override breadth reviewed with five fixed defect classes (ARM-C038..ARM-C042) and the per-IP default-coherence fix (ARM-C043), all red-proven and pinned | Reviewed |
| Authentication: `src/auth/**`, `src/rate_limit.rs` | Unauthorized traffic cannot enter a room; limits count refusals | `tests/auth_integration_tests.rs`, `formal/tla/RateLimitWindow.tla`; C1 authentication admission boundary and rate-limit rejection accounting reviews above | Flood posture, budget-before-credential ordering, refusal closes, the absolute activity-immune auth deadline (`pre_handshake_activity_does_not_extend_the_auth_deadline`), concurrent ceiling conservation (`concurrent_handshakes_conserve_the_app_ceiling_and_count_every_rejection`), and every refusal path's exact-once charge/counter pairing (the drain-window creation refusal's deliberate budget-free shape is now pinned) are reviewed and pinned | Reviewed |
| Security: `src/security/**`, `src/websocket/token_binding.rs` | Token, origin, TLS, and TURN credential checks fail closed | `tests/mtls_token_binding_e2e.rs`, `tests/tls_deployment_boundaries_e2e.rs`, `fuzz/fuzz_targets/fuzz_reconnect_tokens.rs`; C1 token rotation boundary and client/deployment boundaries reviews above | Rotation ordering and concurrent-claim refusals are reviewed and pinned; the TLS-variant posture is verified (silent enable impossible, cert/key fail closed pre-bind, mTLS binding pinned e2e over the real binary) and the drain close path over TLS is pinned over the real binary (ARM-C035 closed); weak-key admission (ARM-C045) and signed object shape (ARM-C046) are fixed; connect-token claim boundaries are reviewed and pinned with the explicit policies above | Reviewed |
| Protocol: `src/protocol/**`, `src/trace_validation.rs` | V2/V3 decoding, wire bytes, and delivery class match contract | `tests/v2_wire_golden.rs`, `tests/v3_wire_properties.rs`, `fuzz/fuzz_targets/decode_protocol.rs`; C1 protocol subsystem review above | Malformed/deep frames, mixed format boundaries, delivery-class carry, enum/tag fail-closed behavior, duplicate-member precedence, and numeric-literal fidelity are reviewed and pinned (or previously pinned); the recorder-only `trace_validation.rs` has no decode seam | Reviewed |
| Room and player storage: `src/database/**` | Membership and room limits stay atomic and app isolated | `tests/integration_tests.rs`, `tests/model_based_state_machines.rs`; C1 admission-limit review above | Other adapters, rollback, and leave/disconnect races remain | Unreviewed |
| Room lifecycle and moderation: `src/server/room_service.rs`, `moderation.rs`, `spectator_service.rs`, `spectator_handlers.rs` | Join, leave, kick, ban, spectator state and ownership agree | `tests/lobby_integration_tests.rs`, `src/server/room_service_tests.rs`; C1 admission-limit, leave/disconnect ordering, and identity-slice completion reviews above | ARM-C001–C004 fixed in spectator and room-code seams; identity cases (concurrent limits, join-only, leave/disconnect, spectator transitions, kick/ban races, application isolation) reviewed and pinned or derived; storage-fault interleavings on other adapters remain | Partially reviewed |
| Readiness and gameplay: `src/server/ready_state.rs`, `authority.rs`, `session_policy.rs`, `signaling.rs` | Membership and transport changes invalidate stale plans/readiness | `tests/v3_session_plan_e2e.rs`, `formal/tla/SignalFishSession.tla`; C1 gameplay-transitions review above | Start/leave, authority loss, v2/v3 negotiation, capability intersections, stale reports, downgrade reconnects, and publication order are reviewed and pinned (including the spectator start-authorization coupling); shared `src/server.rs` state seams remain | Partially reviewed |
| Relay routing: `src/server/game_data.rs`, `message_router.rs`, `messaging.rs`, `relay_policy.rs` | Each permitted message reaches only valid peers with correct sequence/class | `tests/v3_game_data_sequencing_e2e.rs`, `tests/mixed_encoding_relay_e2e.rs`; C1 cross-room stall fairness, mixed encoding/unsupported conversion, and permitted volatile loss reviews above | Slow-recipient isolation, cross-room stall fairness, the mixed encoding/unsupported conversion matrix (direct cohorts, lossless fallback, opaque refusal with exact gap plus advisory, pre-v3 advisory-only wire), and real-socket volatile eviction with exact reports plus a non-zero per-connection `dropped_for_you` (`flooded_nonreading_recipient_observes_exact_volatile_gaps_and_dropped_for_you`) are reviewed and pinned | Reviewed |
| Coordination and queues: `src/coordination/**`, `src/distributed.rs`; the in-memory coordinator seams in `src/server.rs` | Transaction and queue failure is explicit; one room cannot strand another | `tests/relay_backpressure_e2e.rs`, `formal/tla/RoomMessageTransaction.tla`; C1 room-event duplicate-delivery, latest coalescing keys/generations, and transaction reservation/commit cancellation/panic reviews above | Lane job exactly-once and no lease re-run are dispositioned and pinned (`interleaved_awaits_deliver_each_lobby_broadcast_exactly_once`); cross-epoch gap ranges stay distinct per epoch (`cross_epoch_gaps_of_one_sender_stay_distinct_ranges`); latest key composition, generation shielding, supersession, saturation, and counter conservation are reviewed and pinned; cancellation/panic at reservation and commit are reviewed, the silent panic-accounting class is fixed, and all three fixed seams are pinned (`panicking_commit_hook_releases_and_accounts_every_reservation`, `panicking_phase_callback_accounts_remaining_frames_and_never_delivers_phase_one`, `panicking_broadcast_replay_hook_releases_and_accounts_every_reservation`); other `src/server.rs` state seams remain with their own rows | Reviewed |
| WebSocket ingress and egress: `src/websocket/**` | Bounded frames, priority control, close and drain semantics hold | `tests/transport_frame_limits_e2e.rs`, `tests/slow_consumer_no_cascade_e2e.rs`, `tests/tls_deployment_boundaries_e2e.rs`; C1 parser-boundary, error/logging pressure, and client/deployment boundaries reviews above (ARM-C030 bounded-depth MessagePack decode; ARM-C031/ARM-C032 log hardenings) | Slow reader, batching age; the drain→4000 close path over TLS is pinned over the real binary (ARM-C035 closed) | Partially reviewed |
| Reconnect and retry: `src/reconnection.rs`, `src/retry.rs`, `src/server/reconnection_service.rs` | Claims have one owner; replay and stale routes cannot leak or misroute | `tests/reconnect_window_races_e2e.rs`, `formal/tla/ReconnectionClaimLifecycle.tla`; C1 reaper-ordering, claim-expiry, failed-restore, token-rotation, reconnect epoch/sequence, and inactive-record/claim-retention reviews above | Simultaneous claim, expiry during claim, failed restore/retry, rotation boundaries, reconnect epoch/sequence transitions (including cross-epoch gap accounting), the pre-issued-token teardown discards (layered, hypothesis falsified), claim/pending-detach retention lifecycles, and the owned-task supervisor-panic strand (ARM-C037 fixed with a red-proven pin) are reviewed and pinned; `src/retry.rs` backoff seams and multi-failure detach accounting on failing backends remain | Partially reviewed |
| Maintenance and deadlines: `src/server/maintenance.rs`, `heartbeat.rs`, `dashboard_cache.rs`, `src/deadline.rs` | Expiry and cleanup are bounded; live state survives sweeps | `formal/tla/RoomLifecycleGC.tla`, `tests/clock_source_scan.rs`; C1 maintenance and deadlines expiry boundary review above | Expiry boundaries and clock sources are reviewed and pinned (reaper pair boundary, zero-timeout disable, monotonic windows, wall-clock-step immunity, overflow); churn growth and dashboard cost remain measurement work | Partially reviewed |
| Metrics and logging: `src/metrics.rs`, `src/logging.rs`, `src/websocket/metrics.rs`, `prometheus.rs` | Counters report outcomes; labels and logs stay bounded and safe | `tests/config_and_endpoints_tests.rs`, `tests/websocket_test_helpers/prometheus_scrape.rs`; C1 metrics label cardinality and error/logging pressure reviews above (ARM-C031/ARM-C032 fixed the rejected-ID log forgery and the unthrottled undeliverable-relay warning) | Cardinality is bounded with pinned lifecycles; hot-path log content, amplification, and throttle cadences are reviewed and pinned or dispositioned | Reviewed |
| Admin and shutdown: `src/server/admin.rs`, `shutdown.rs`, `connection_manager.rs` | Drain closes all owned tasks and reports queued work accurately | `tests/close_code_semantics_e2e.rs`, `formal/tla/ConnectionTeardown.tla`; C1 drain/shutdown review above | The drain choreography, the reconnect-commit fence, close ordering with queued data, and the drain reservation accounting are reviewed, fixed where defective, and pinned; a distinct 4000-close counter remains follow-up observability | Partially reviewed |
| Browser client: `clients/browser/src/**` | Reconnect, delivery reports, fallback, and negotiation match server | `clients/browser/src/page/*.test.ts`; C1 client and deployment boundaries review above | Reports, fallback, and negotiation verified and pinned (plus the ARM-C033 downgrade fix and its pin); reconnect initiation absent by documented scope with inbound arms unit-pinned; a live browser accountability cell, loss→recovery transitions, and browser-as-host remain | Partially reviewed |
| Native client: `clients/native/src/**` | Same client contract across native sockets | `clients/native/tests/interop_e2e.rs`; C1 client and deployment boundaries review above | Accountability model, fallback (cripple/TURN/host-star/Direct rejection), and negotiation verified and pinned (plus the ARM-C033 downgrade fix, the v2-opaque guard, and their pins); native downgrade and cross-format advisory consumption now have live cells; the MessagePack cohort is pinned; controlled v3 JSON relay restores, rotated-token reuse, fresh WebRTC exchange, and Unix drain refusal have live cells; automatic recovery and game-state resync remain outside shipped scope | Reviewed |
| Fortress clients: `clients/fortress/src/**`, `clients/fortress-wasm/src/**` | Reference peers handle relay without silent loss | `clients/fortress/tests/multiprocess.rs`, `clients/fortress-wasm/harness.mjs`, both interop workflows; C1 client and deployment boundaries review above | Silent-loss detection substantiated by executable CI gates on both stacks (contiguity, cross-peer ledger equality, queue-age/checksum gating; both families add an asserted expected-negative control); fixtures are WebSocket-only and evidence no ICE-fallback claim; Unix native drain/restart and partial-handshake close cells prove bounded causal failures; fresh healthy games pass after restart; WASM drain/restart and partial-handshake close cells check bounded causal failures and fresh healthy games on the same port; native and WASM inbound-overflow cells check the real queue boundary and first rejected frame; these released fixtures do not initiate reconnects, while native reference restore is covered above | Partially reviewed |

`src/server.rs` owns shared server state across the server rows. `src/websocket/routes.rs`
and `src/main.rs` own the plain/TLS listener boundary. `src/config/coordination.rs`
and `src/distributed.rs` provide local coordination seams; they do not establish
cross-node room replication. External mobile/Steam clients, operated TURN, and
AWS hardware are outside this code inventory and need separate evidence.

## Existing measurement evidence and limits

- `tests/websocket_test_helpers/delivery_ledger.rs` checks exact receiver,
  sender, and sequence outcomes or an explicit disconnect. The V3 tests and
  `tests/multiprocess_delivery_e2e.rs` provide real-socket regression leads.
  `formal/tla/**`, `formal/z3/**`, and `fuzz/fuzz_targets/**` explore related
  state spaces. None substitutes for an executable regression at a found seam.
- `tests/load_tests.rs` runs in-process smoke workloads. The shared-process
  H2 numbers in [Scaling](../architecture/scaling.md#size-the-relay-floor)
  include the generators on the same runner. Neither measures the standalone
  ARM server ceiling or proves scheduled-send latency under overload.
- `benches/relay_allocations.rs`, `relay_serialization_allocations.rs`, and
  `relay_serialization_runtime.rs` isolate relay costs and preserve exact-wire
  and delivery checks. They do not include full socket, TLS, kernel, or
  standalone-server costs. Keep their exact-byte and ledger checks in later
  comparisons.
- [#207's allocation profile](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/207#issuecomment-5489028363)
  found 0 queue allocations and 1 fan-out core allocation per relay in its
  measured layers. Its stored-baseline Criterion deltas had about 25% noise.
  Neither result is a whole-server ceiling.
- [#636's follow-up](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/636#issuecomment-5843564707)
  rejected extra JSON buffer reservation, cache-hit clone changes, and
  recipient-vector work without new hot-path evidence. Its
  [arm64 microprofile](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/636#issuecomment-5851524523)
  used a 12-core host and 1,024-relay microbench; socket and syscall costs
  were outside that scope. [PR #644's result](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/636#issuecomment-5852268752)
  already reduced mixed-room duplicate JSON body encoding from two passes to
  one. Do not register that candidate again as pending work. These are
  historical findings, not measurements from this ledger revision.

## Experiment contract

Register an immutable record **before** each measured comparison. Store the
record and raw artifacts under a run ID outside the source tree; link them from
the finding or campaign issue. A result without the manifest, complete attempts,
and outcome ledger is provisional.

| Field | Required value |
| --- | --- |
| Identity | Run ID, schema version, hypothesis, decision owner, registration time |
| Revisions | Baseline and candidate SHAs, binary/config hashes, features, toolchain |
| Workload | Endpoint, seed, protocol/encoding mix, room/player counts, payload bytes, per-sender rate, delivery classes, warm-up, duration, churn/reconnect schedule |
| Environment | ARM CPU model, kernel, two-CPU affinity and quota, 4-GiB cgroup limit, swap policy, socket limits, TLS path, generator host/resources and network path |
| Primary measure | Scheduled application send to recipient receipt p99; pass at <= 50 ms for relay cells |
| Safety and validity | Exact delivery-class outcomes, all offered work, queue bounds, generator lag, clock error or same-clock method, memory limit, disconnects |
| Comparison | Predeclared run order, all attempts, raw interval/histogram/log artifacts, paired result, uncertainty, accept/reject/defer reason |

Measure idle density, churn, active relay, and mixed loads separately. Never
compare unsynchronized host timestamps to the one-way 50-ms target. Increase
load only after generator negative controls pass. Keep load generators outside
the server's CPU and memory limits. Record unavailable counters and invalid
runs; do not omit them. AWS validation remains required for deployment claims.

## Next PR contract

**C1 first slice: identity and membership ([#647](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/647)). COMPLETE**
(2026-10-01, five slices through 2026-10-04; see the review records above and
the client-row follow-ups in #741.)

**C2 runner foundation: LANDED.** The standalone delivery-aware runner lives
at `tests/capacity_runner/` (issue #648, first runner PR). It accepts the full
contract input set (endpoint, seed, room/player count, protocol/encoding,
payload bytes, sender rate, delivery class, warm-up, duration, churn/reconnect
schedule, output directory; `CAPACITY_RUNNER_*` environment variables for
standalone capacity-host use), spawns the release server binary as a separate
process or connects to an external endpoint, schedules offered traffic
independently of response completion with a generator-lag bound, measures
scheduled send to same-clock recipient receipt on one monotonic run epoch,
and writes versioned artifacts: `manifest.json` (schema, run ID, config,
binary/config overlay hashes, toolchain, host, features, clock method),
`deliveries.jsonl` (tagged sends/receipts/gap reports/disconnects/faults
since schema 2),
`intervals.jsonl` (scraped delivery counters, server RSS, server and
generator CPU time, cgroup memory,
generator RSS, with unavailable counters recorded as null or explicit
scrape errors), `summary.json` (the oracle outcome), and
`latency-histogram-v2.hdr`. A replay
of the raw events reproduces the outcome summary exactly (`artifacts::replay`).
The small reliable relay scenario passes and every registered negative
control invalidates with its explicit reason: missing, duplicate, misrouted,
and out-of-order deliveries (deterministic oracle controls), a paused
generator (lag lands in scheduled-send latency, not reduced offered load),
generator saturation (explicit reason with worst lag and unsent work), server
termination (declared fault, gap-free prefixes preserved), and a slow reader
(eviction recorded and accounted by the server's
`websocket_slow_consumer_disconnects_total` counter).

**C2 next runner PR: latest/volatile delivery classes — LANDED** (second
runner PR, 2026-10-05). `DeliveryClass` carries the full lossy-class
contract: `latest` (keyed newest-value; `latest_keys_per_sender` selects
newest-value or key isolation) and `volatile`. Every omission must arrive
as an exact server-stamped gap report (`latest_superseded`,
`latest_dropped_full`, or `volatile_dropped` — a reason the class cannot
produce is a violation), gaps may not overlap each other or a delivery,
ranges may not reach beyond the sender's relay stream or below the first
1-based sequence, and reliable runs reject any gap at all. The oracle
validates coverage per recipient (uncovered holes are `MissingDeliveries`;
only the loud disconnect tail may stay uncovered) and the summary now
carries per-recipient latency tails plus `gap_covered` totals, and records
the run class's seven accountable server outcomes in every interval sample.
The pressure control runs both classes over real sockets. Each cell offers
16-KiB application payloads at 200 sends/s with a three-second read pause,
a 3.5-second measurement, a clamped receive buffer, and a tiny server send
queue. The pause still spans about 600 offered frames per sender. The lower
instantaneous rate reduces generator load while the longer pause retains
the declared byte pressure. The generator lag bound stays at 500 ms.
This byte volume replaces the old 96-byte control's fixed frame-absorption
estimate (#783).
Each run must stay valid, cover at least 100 omissions with exact gaps, and
match the server's per-class counter. The artifacts must replay exactly.
These large payloads are declared fault-control inputs. The C3 relay cells
still use 96-byte and 1-KiB payloads. Key isolation is pinned: distinct keys
coalesce nothing. Artifacts bumped to schema 2 (gap-report event kind,
class-aware summary). The e2e cells exposed one runner defect during the
red run: a peer's join snapshot can miss the member that joined
concurrently, so receivers now track `PlayerJoined`/`PlayerLeft` to resolve
gap senders.

Live runner cells share a test lock under plain `cargo test`. The coverage
and MSRV suites can otherwise run many generators at once and exhaust a
cell's lag bound. The lock matches nextest's process-spawning isolation;
the workload and validation limits stay the same.

Each connection polls reads alongside one persistent scheduled write. Ready
reads and writes take turns, so overdue sends cannot starve receipts. Sender
pauses hold only the write future. Reader resumption, churn, and quiescence
wake independently of a pending write. Churn drops the old write and both
socket halves before rejoining. The runner cancels and awaits its owned
tasks before artifact capture. One immutable interval snapshot supplies
both the published samples and the returned final counters (#783).

Windows CI exposed a failed-write termination race (#799) in session 362.
After the declared server kill, a socket write could fail before read EOF.
The runner stopped without disconnect evidence, so the oracle classified
one cutoff-tail delivery as missing. Transport write failures now stop
outbound work and drain buffered receipts with the existing read hooks and
quiescence deadline. Only EOF, close, or read error records a disconnect.
A pending drain produces a deadline fault. Ordinary write failures keep
`SendFailed`; the declared kill keeps `ServerTerminated`. Generator stops
retain their existing outcome. A deterministic failed-write control was
red when queued receipts were discarded. The fixed control covers terminal
and deadline paths, exact disconnected prefixes, interior holes, and
serialized evidence. The live termination cell checks artifact replay.
No oracle rule, artifact schema, or workload limit changed.

The runner builds its metrics client and prepares every peer before arming.
Each peer registers its initial identity and reports readiness. Only then
does the runner publish one shared measurement epoch. Setup consumes no
send-lag budget. Scheduling delays after arming still count against the
declared bound. Deterministic controls cover delayed setup and delayed
traffic. Invalid pressure runs print recent send and sample timestamps.

[PR #789](https://github.com/Ambiguous-Interactive/signal-fish-server/pull/789)
landed the readiness gate. [Fresh main CI](https://github.com/Ambiguous-Interactive/signal-fish-server/actions/runs/37610558591)
on `af9616a8` passed Linux, macOS, Windows, MSRV, and coverage verification.
C3 capacity measurements remain pending.

**C2 next runner PR: churn/reconnect schedules — LANDED** (third runner
PR, 2026-10-05). `ChurnSchedule` carries the reconnect-burst storm (the C3
reconnect cell): at `start`, the seed-chosen `fraction_percent` of peers
disconnect; each rejoins at a seed-staggered instant inside `[start,
start + window)`, and every victim's post-disconnect sends shift by its
offline window (a scheduled gap is workload shape, never generator lag).
The stream identity across a storm is the runner's own incarnation index —
one join per connection, registered per `PlayerId` in a shared sender
registry that receiving tasks resolve every inbound frame and gap report
through — because the server's relay stamps are per connection and a fresh
rejoin is a new member whose `(epoch, seq)` restarts at `(1, 1)`. The
oracle validates per `(recipient, sender, incarnation)` streams: rejoin
snapshots' per-member `(id, seq tail)` stamps raise each stream's owed
floor (the loud away window), stale-epoch deliveries after a sender's
rejoin and below-tail deliveries after a recipient's rejoin are misroutes,
and a planned storm that never fires invalidates the run. Artifacts bumped
to schema 3 (receipts carry the sending incarnation and per-connection
server sequence, sends carry their incarnation, churn events record the
disconnect/rejoin cycle with the rejoin snapshot tails). One real-socket
storm cell (50% of a four-peer room, reliable) passes with replay
equality; deterministic controls pin each new permitted outcome, and the
red proof neuters the stale-epoch check (the control fails). A schedule
control pins the offline-window shift exactly (moved sends land at or
after their reconnect instant with count and spacing preserved,
non-victims untouched), and adversarial-review hardening keeps snapshot
floors authoritative over later rejoin events, requires the rejoin half
of every planned cycle, keeps the stagger window below the generator-lag
bound, and refuses run-level fault hooks in churn cells. The bot review
round hardened identity further: rejoin snapshot tails are recorded
UNRESOLVED and resolved against the registry recorded at end of run (the
per-frame registry lookups are race-free because a peer registers its id
before its first send; the per-tail lookups were not, and a wrong guess
floored the wrong incarnation), a member omitted from a rejoin snapshot
(the documented join-snapshot race under concurrent rejoins) is neither
closed nor unfloored — its away window is derived from the sends that
completed at or before the rejoin instant, a rule that errs safe —
derived floors are bookkeeping only (only snapshot tails are
server-enforced watermarks, so only they turn a redelivery into a
misroute), closed streams are finished (nothing further owed, arrivals
still misroute), and the default burst window (200 ms) sits strictly
below the default generator-lag bound (250 ms) so the default env config
runs. Churn runs require the v3 wire and exclude the socket-owning and
generator-latency hooks.

**C2 next runner PR: room-replacement churn — LANDED** (fourth runner
PR, 2026-10-05). `ChurnSchedule` carries the room-replacement shape (the
C3 churn cell): on every wave `start + k * interval` — while the wave fits
the scheduled-send span — a seed-chosen `fraction_percent` of whole ROOMS
cycles: every member disconnects at the wave instant and rejoins, seeded-
staggered inside the window, into the room's NEXT generation. The
generation is a fresh six-character alphanumeric room code
(`RunConfig::room_code_for_generation`: generation 0 keeps the decimal
`{prefix}{room:03}` code; generation g ≥ 1 is
`{prefix}{letter}{room in two base-36 digits}` — the leading lowercase
letter is a character class the decimal generation-0 suffixes never start
with, so the classes are structurally disjoint, `(letter, room)` is
injective for rooms below 36², and the alphabet caps a room at 26
generations), so the replacement creates a genuinely new room and the
now-empty old room tears down — room creation/destruction churn, not a
rejoin. Because the whole room moves together, the member roster per room
is unchanged, so the oracle's static co-room checks and
per-`(recipient, sender, incarnation)` stream machinery validate
replacement runs unchanged; the member set a seat expects never changes,
only the code. Replaced-room stream identity, fresh-room rejoin snapshots
(the first seat's snapshot is empty — the room starts fresh; a later
seat's snapshot tails the members that rejoined before it), and the
derived-floor rule for members a snapshot omits all ride the existing
controls. The multi-wave shift composes correctly: a send moves by the
offline duration of exactly the waves whose disconnect it was originally
due past (the comparison runs on the original timeline, so a send due
between two waves does not inherit the later wave's shift), pinned per
send. Coherence refusals: the window stays below the interval (waves
never overlap, so a room is whole again before the next selection), the
first wave and every wave must fit the scheduled-send span, a room's
deterministic victimization count stays within its code space (the cap
rides the built plan's per-room count, not the wave count, so the C3
wide-low-fraction shape is never refused for a bound no room reaches),
and clock overflow is a refusal, not a panic; the
lag-bound refusal now covers every churn shape's window, and the
rejoin-half requirement counts one rejoin per planned victimization (a
two-wave plan with one rejoin per member is named invalid per member).
Two real-socket cells pass with replay equality: a two-room run where
half the rooms are replaced per wave (whole rooms cycle to new
incarnations while the other rooms keep serving, no cross-room leakage)
and the burst storm cell; deterministic controls pin the replacement
plan shape (whole-room victim sets, wave instants, in-window stagger,
determinism), the composed shift, generation-code uniqueness over the
full enforced room range plus the structural class disjointness, the C3
shape admission, and the three outcome families (valid replacement,
missing rejoin half, stale-generation misroute). Red proofs: the
missing-rejoin control fails when the per-victimization count is
weakened to any-rejoin, and the plan control plus the e2e cell fail when
the replacement plan builder is neutered to an empty plan; the
stale-generation control rides the stale-epoch check the third PR
red-proved. An adversarial review round caught the first encoding draft
(`g * 1000 + room` in three base-36 digits) aliasing live generation-0
codes — base-36 values at and past 36² can be all-decimal, so
`(room 296, gen 1)` collided with room 100's initial code; the
letter-first encoding replaced it, and the uniqueness control now sweeps
every room 0..999 × generation 0..=26 instead of sampled rooms.

**C2 next runner PR: richer resource counters — LANDED** (fifth runner PR,
2026-10-05). Every interval sample now carries the resource counters the C3
capacity claims are read from, beside the delivery counters: the
ingress/egress byte pair and the queue-posture gauges.
`signal_fish_websocket_egress_bytes_total` counts the application payload
length of every successfully written frame — charged at the write leaf after
the sink accepted the frame, so an egress byte is a byte that reached the
connection; ping/pong/close carry no application payload and are not counted,
mirroring the sender-side `signal_fish_relay_bytes_total` admission counter.
`signal_fish_websocket_queue_depth` (items resident across every live
classified outbound queue) and
`signal_fish_websocket_queue_oldest_age_milliseconds` (age of the oldest
resident item against the scrape instant) are walked over live connections
at scrape time — the runner samples them exactly when the endpoint is hit,
and nothing on the write path maintains them. Unavailable counters stay
recorded-as-null; the spawned binary exposes all four, so the acceptance
scenario now pins per-sample presence, byte-counter progress, and fan-out
amplification (egress strictly above ingress for the four-peer room). Red
proofs: neutering the write-path increment failed the exact-egress socket
test (counter must equal the payload bytes the client observed); neutering
the queue walk failed the connection-manager sample test (depth, oldest-item
stamp, and scrape-instant age); renaming the rendered series failed the
gauge render test.

**C2 next runner PR: server and generator CPU-time accounting — LANDED**
(sixth runner PR, 2026-10-06). Every interval sample now carries
`server_cpu_seconds` and `generator_cpu_seconds` beside the RSS pair:
cumulative `utime + stime` from `/proc/<pid>/stat` at the kernel's fixed
`USER_HZ = 100` stub, read off-path at scrape time for the spawned server
PID and the runner process itself. This is the C2 resource-collection
remainder's CPU pair — the C3 comparison of generator cost against server
saturation needs both processes' consumed CPU, and the runner's own cost
must be distinguishable from the server's. Unavailable values stay recorded
as null (off-Linux hosts). Artifacts bumped to schema 4 (additive interval
fields; a manifest naming schema 3 or older is refused by the validator).
Red proof: neutering the sampler wiring failed the acceptance scenario's
per-sample presence pin; the fixture parser test pins the spaced-comm field
positions, and the live-sampler test pins strict advancement under real CPU
work with absent PIDs recorded as null.

**C2 next runner PR: unsupported-format contract-experiment cells — LANDED**
(seventh runner PR, 2026-10-06). The runner gains a labeled `Experiment`
input (`unsupported-format`): peer 0 of every room negotiates opaque `rkyv`
(overlay knob `protocol.enable_rkyv_game_data`, refused at config time if
absent and re-verified against the server's advertised `ProtocolInfo` list
so a silent downgrade cannot hollow the cell) and sends raw binary frames;
every other peer stays JSON. The oracle validates the cross-format refusal
family per the delivery contract instead of reliable semantics: the opaque
stream must reach NO recipient as a payload (any arrival, or any binary
frame anywhere, is the `unsupported_format_leak` class), every omission must
be covered by exactly one exact `unsupported_format` gap report (a hole
without its report is `missing_deliveries`), a foreign reason on the opaque
stream is invalid, the gap contract stays closed on the text streams, and
the rate-limited advisories are recorded evidence bounded at one per opaque
sender per second (`unsupported_notice_flood` names the exact count and
bound). Inbound classification is exact: advisories at cross-format
observers are notices, the same advisory at the opaque sender (and any other
error code) stays a rejection. The run is refused outside v3/reliable/
churn-free shapes; binary frames carry no delivery class. Summary and
manifest carry the experiment label, notices are summed in the summary, and
artifacts bump to schema 5 (new event kind `unsupported_notice`, additive
summary fields; older schemas refused by the validator). The real-socket
cell (1 room, 1 opaque + 3 JSON observers) pins contract legality, exact
coverage (`gap_covered == observers × sends`), zero opaque receipts, the
labeled replay, and exact server-counter agreement
(`class_outcome_unsupported_format == observers × sends`, now sampled for
experiment runs too). Six deterministic controls carry red proofs: the
leak rule, the opaque-stream coverage rule, the foreign-reason scope, the
text-stream scope, the notice-cadence bound, and the inbound
classification each fail their control when neutered. Remaining
unsupported-format ground (tracked for later cells, not silently skipped):
v2 observer cohorts (advisory-only, no reports to validate), same-format
opaque twins (binary-envelope decoding), and churn × experiment composition.

**C2 next runner PR: live-state, backlog, maintenance, and socket-memory
resources — LANDED** (eighth runner PR, 2026-10-07). The resource-collection
remainder is closed; every interval sample now carries the four missing
resource families beside the delivery counters and the RSS/CPU/cgroup set:

- **Live objects** (scrape-time, never write-path): `signal_fish_rooms_live`,
  `signal_fish_room_occupants_live`, `signal_fish_reconnection_pending`,
  `signal_fish_replay_rooms_retained`, and
  `signal_fish_replay_events_retained`, read under short read locks when
  the endpoint is hit (`GameDatabase::live_room_counts`, default `None` for
  embedder backends that cannot answer cheaply, and
  `ReconnectionManager::replay_sample`). An unavailable count renders no
  series — absence stays distinguishable from a fabricated zero.
- **Cleanup backlog**: `signal_fish_cleanup_pending_publications`, the
  rooms in the pending-publication lifecycle at scrape time (in-flight
  creation or awaiting repair; maintenance drains the abandoned ones).
- **Maintenance cost**: `signal_fish_maintenance_sweeps_total` (completed
  sweeps) and `signal_fish_maintenance_last_duration_milliseconds` (the
  most recent completed sweep's monotonic wall duration) — the C3
  maintenance-complexity signal. Drain-aborted passes are not counted.
- **Socket memory**: `server_socket_tcp_mem_pages` and
  `server_socket_udp_mem_pages` in every interval sample — TCP+TCP6 and
  UDP+UDP6 `mem` from `/proc/<pid>/net/sockstat`, in kernel memory pages
  (the page size is a capacity-host environment fact), `null` off-Linux.
  A `FRAG:` line's `memory` field is never swept into the totals.

Artifacts bumped to schema 6 (additive interval fields). Red proof:
neutering the sweep recording call fails
`maintenance_sweep_accounting_records_every_completed_sweep` (the counter
never advances). Presence pins: the spawned binary's run asserts all eight
new series as u64 in every interval sample on every platform, and the
socket-memory pair as recorded on Linux (null elsewhere, mirroring the
CPU-pair contract); renaming any rendered series fails the render pins.

## C3 measurement prerequisite review — 2026-10-07

In the runner shipped by
[PR #768](https://github.com/Ambiguous-Interactive/signal-fish-server/pull/768),
the latency oracle subtracted completed socket-send time from receipt time.
This excluded generator lag and socket-send wait from the
scheduled-send SLO. Both histogram paths also clipped samples above 60 seconds.
[#774](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/774)
fixes this measurement defect. No server runtime defect is claimed.

Schema 7 uses intended send time for aggregate, per-recipient, and histogram
latency. Histogram bounds cover the observed range; the summary maximum is
exact. Replay rejects earlier schemas so historical results cannot silently
acquire corrected semantics. The deterministic control covers all three delivery
classes, warm-up exclusion, delayed sends, receipt before completed send, and
70-second stalls. The real-socket pause control requires the delay in each
recipient's latency and verifies replay equality. The deterministic test failed
on the old calculation before the fix.

Large C3 runs remain gated on
[#775](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/775)
(generator memory) and
[#776](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/776)
(effective configuration and payload-size provenance). Required encoding and
idle-lobby cohorts, constrained-host setup, and external-host resource collection
also remain. No capacity point or deployment claim is accepted by this review.

## C3 generator latency memory experiment — 2026-10-07

The first part of [#775](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/775)
removes per-delivery recipient clones and latency vectors. The oracle now feeds
aggregate and recipient HDR buckets in one pass. The artifact writer also
streams samples. Recipient buckets are allocated only when measured receipts
arrive. Schema 7, exact maximum latency, delivery verdicts, and replay stay the
same.

The registered experiment compared main after
[PR #777](https://github.com/Ambiguous-Interactive/signal-fish-server/pull/777)
with this change. Both debug test binaries used the same synthetic complete
reliable fan-out: 16 peers, with 100, 1,000, or 5,000 sends per peer. Each cell
ran three times in a fresh process, baseline first, then candidate. Linux
`os.wait4` supplied peak child RSS in KiB. The initial GNU time method was
replaced before measurements because that tool was absent. All attempts were
retained. Full summary JSON matched the baseline for every candidate run.

| Receipts | Baseline median KiB (range) | Candidate median KiB (range) | Reduction |
| --- | --- | --- | --- |
| 24,000 | 15,364 (15,360–16,676) | 14,052 (14,048–14,052) | 8.5% |
| 240,000 | 68,692 (68,560–68,764) | 52,276 (52,020–52,336) | 23.9% |
| 1,200,000 | 312,756 (312,756–312,824) | 223,852 (223,832–223,960) | 28.4% |

The host used ARM64 Linux under WSL2 and rustc 1.91.0. These numbers measure
synthetic generator memory in the debug profile. They establish no server
capacity point. The generator had no CPU or memory constraint.

To repeat, build `cargo test --test capacity_runner --no-run` and run its
executable in a fresh process under a peak-RSS profiler:

```sh
CAPACITY_MEMORY_PROBE_SENDS=5000 <test-executable> \
  generator_memory_profile_on_complete_fanout --exact --ignored --nocapture
```

Use send counts 100, 1000, and 5000. The ignored probe prints the complete
summary, collection RSS, and oracle time. Registrations, raw outputs, resource
records, and comparisons are retained locally in
`/tmp/signal-fish-c3-generator-memory-20261007/`.

Raw event storage, sender schedules, and delivery-validation indexes still
grow with the workload. Issue #775 still requires those structures to stream
or stay bounded before the required long C3 cells can run.

## C3 spawned-server configuration provenance — 2026-10-07

The configuration part of
[#776](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/776)
now records the full typed settings for each spawned server. Schema 8 retains
compiled defaults, the harness base, the declared overlay, the final effective
configuration, and its SHA-256 over compact JSON. The manifest also hashes the
actual launched binary. The overlay hash remains a hash of declared input.

The harness launches a hard-linked binary, or a copy when linking fails, in its
isolated temporary directory. This prevents a `config.json` beside the build
output from contributing unrecorded map entries. The child environment removes
inherited `SIGNAL_FISH*` variables. The reserved port overrides any overlay
port. Legacy app-access keys retain the production loader's meaning.

Capacity runs reject file-backed app registries and connect-token public keys
before starting. Those sources change configuration after JSON merging; their
contents are not yet recorded. Use inline values for these runs. Replay checks
config hashes, layer reconstruction, port agreement, and server identity. These
checks detect inconsistent artifacts; they are not signatures.

External endpoints without supplied evidence are labeled `unknown_external`.
Their delivery results can remain valid and replay exactly, but they cannot
support an accepted capacity point. Schema 10 adds the
[external host evidence intake](#external-host-evidence). Schema 9's exact
application and encoded frame-body size evidence is described below.

The real-binary regression compares the snapshot with the production
`--print-config` loader under the same isolated configuration and environment.
It pins defaults, harness overrides, legacy keys, and the reserved port.
Additional controls reject malformed overlays, conflicting aliases, file-backed
sources, altered hashes or layers, and old schema 7 artifacts. The manifest
presence check failed against the previous runner before acceptance.

### External host evidence

Issue [#776](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/776)
requires external-host config and binary identity before capacity acceptance.
Schema 10 embeds an operator capture as `external_host_declared`. Runs without
this capture retain `unknown_external`. The delivery oracle's verdict remains
separate from provenance and from the capacity acceptance gates.

On the server host, use the deployment's user, working directory, environment,
and exact binary. Freeze config, referenced files, and the binary for capture
and the entire run. For stdin-based deployments, preserve the same inputs in a
config file first. The
[capture sample](../../.llm/code-samples/capacity/capture-host-evidence.py)
validates settings, invokes `--print-config-evidence`, hashes the binary, and
hashes referenced app-registry, connect-token key, and active TLS files.
It refuses to overwrite an earlier capture.

```sh
python3 .llm/code-samples/capacity/capture-host-evidence.py \
  --binary /srv/signal-fish-server \
  --endpoint ws://capacity-host:3536 \
  --deployment immutable-deployment-1 \
  --output /tmp/host-evidence.json
```

Copy that file to the generator. Set `CAPACITY_RUNNER_ENDPOINT` to the exact
endpoint in the capture and `CAPACITY_RUNNER_EXTERNAL_HOST_EVIDENCE` to the
file path. The endpoint must be a `ws` or `wss` origin with an explicit port
and no path, credentials, query, or fragment. Proxy listener ports may differ
from the backend config's port.

The runner checks complete canonical redacted settings, the snapshot hash,
SHA-256 formats, a positive binary size, host and deployment identifiers,
the collection timestamp, and exact referenced-file hash coverage. It embeds
the document in the run inputs and server provenance. The original host file
is not needed for replay. Invalid evidence fails before output or connections.
Replay also checks endpoint, binary identity, and input/provenance agreement.
Earlier schemas are rejected.

The snapshot hash covers the redacted config. The loaded-config hash covers
all loaded values, including secrets and file-loaded app and key values.
File hashes identify referenced authentication and active TLS material without
archiving its contents. Keep captures and fingerprints private. Neither hashes
nor a second loader invocation authenticate the live remote process. The
operator must verify that the captured deployment serves the endpoint and
does not reload or change during the run. Capture again for a changed deployment.
`has_config_evidence` reports evidence presence, not accepted capacity.

Controls cover a real host binary and collector, source-file removal before
the run, exact delivery replay, unknown-host replay, endpoint and identifier
boundaries, secret redaction and rotation fingerprints, file-hash coverage,
malformed inputs, inconsistent archived identities, and schema rejection.
This intake establishes no capacity point. The generator-memory and macOS
delay requirements in #775 and #795 remain open.

## C3 exact application and encoded frame-body sizes — 2026-10-07

The payload part of
[#776](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/776)
now uses exact application byte counts. `payload_bytes` includes the compact
JSON bytes of the complete ledger document: sender, sequence, JSON keys, and
padding. Padding shrinks as sequence numbers gain digits. A run is refused
before artifacts, connections, or child processes when its target cannot hold
the largest scheduled metadata document.

Schema 9 records application bytes and actual encoded WebSocket message-body
bytes on every completed send and observed ledger receipt. Encoded bytes include
protocol envelopes, class/key fields, sender IDs, and server stamps. They exclude
WebSocket headers and masking, TCP, and TLS. The opaque experiment sends the
ledger document directly, so its ingress application and body sizes are equal.

The summary separates warm-up and measured ingress/egress. Unknown keys and
unidentified GameData remain in unmatched egress. Each population records count,
total bytes, and minimum/maximum sizes. Duplicate arrivals still contribute
bytes. Missing or forged ledger identities produce structured faults with their
observed sizes. Every observed application size must match the configured target;
invalid body sizes and total overflow invalidate the run. Overflow totals saturate
with an explicit fault so JSON serialization remains exact.

Receipt time is captured when the runner receives the frame, before decoding and
byte measurement. Scheduled-send latency still includes generator and socket
wait. Schema 9 identifies this receipt-boundary change and the byte evidence;
replay rejects earlier schemas and reconstructs the same summary from raw events.
Hashes and counters do not replace the recorded per-frame sizes.

The baseline real-socket control observed 141 application bytes in a declared
96-byte cell and failed the exact-size assertion. The corrected eight-cell
control covers 96 and 1,024 bytes for v2 reliable JSON and v3 reliable/latest/
volatile JSON. It verifies exact application sizes, encoded ingress/egress
lengths including metadata, phase totals, and replay equality. Deterministic
controls cover decimal sequence boundaries, escaped sender names, maximum ledger
sequence, an initial sequence that fits but later metadata that does not, wrong
warm-up sizes, duplicate and unknown arrivals, unidentified frames, and overflow.
Pressure and unsupported-format controls retain their delivery contracts.

External-host configuration and binary evidence intake remains in #776.
Generator memory, encoding cohorts, resource constraints, and the long capacity
cells remain separate prerequisites. No server capacity point is claimed here.

### C3 generator schedule memory — registered experiment

Issue #775 remains open. This experiment isolates schedule construction. It
compares main `735734ca` with compact schedules using the same ignored
`generator_schedule_memory_profile` probe. Each size runs in three fresh Linux
processes. Python `os.wait4` records peak child RSS in KiB. Record every attempt,
exit status, raw output, and wall time. Do not retry failed trials silently.

Use seed 1, two rooms, 16 players per room, 60 sends/s, 120 seconds of warm-up,
and measured durations of 60, 600, and 3,600 seconds. The workload uses the
runner's integer-microsecond period. Compare full schedule counts, a checksum
of every scheduled event, and exact first, phase-boundary, and final events for
every sender. Require identical output between baseline and candidate.

Then build the candidate's 999-room, 16-player shape with 120 seconds of
warm-up and 600 seconds of measurement. Sample the same event positions and
record its count and RSS. This constructs a ten-minute schedule; it does not
send traffic or prove a ten-minute live capacity cell. Event retention, oracle
indexes, replay inputs, and churn plans require separate memory controls.

The experiment ran on ARM64 Linux under WSL2 with rustc 1.91.0 in the debug
test profile. All 21 processes exited successfully. Each paired size produced
identical probe output in all six baseline/candidate runs.

| Scheduled sends | Baseline median KiB (range) | Compact median KiB (range) | Reduction |
| --- | --- | --- | --- |
| 345,632 | 16,608 (16,352–16,608) | 8,904 (8,848–8,904) | 46.4% |
| 1,382,464 | 40,916 (40,912–40,928) | 9,272 (9,068–9,480) | 77.3% |
| 7,142,688 | 175,840 (175,840–175,840) | 9,868 (9,676–10,148) | 94.4% |

The larger candidate shape contains 690,540,768 scheduled sends. Three fresh
processes had median peak RSS of 201,916 KiB (range 201,872–201,924). The probe
retains and serializes four sampled events per sender. Peak RSS includes this
artifact buffer and process overhead; it is not a count of schedule bytes.
The integer-microsecond period produces 43,202 sends per sender for this shape.
Raw outputs, resource records, and binary hashes remain under
`/tmp/signal-fish-c3-schedule-memory-20261007/`.

Each sender now stores scalar schedule inputs and its churn windows. Indexed
SplitMix access preserves the original timestamp and phase at every sequence.
Churn shifts compare against the original timestamp. Payload-size validation
and first-measured-send lookup use direct indexed access. Invalid clock and
peer inputs fail before plans are built. Impossible replacement-wave shapes
fail before wave allocation.

An independent frozen eager reference covers seeded jitter, warm-up boundaries,
partial periods, indexed access, and churn. It rejected an intentional PRNG
index mutation. Fifteen focused controls passed, including real-socket pressure,
reconnect, replacement, exact payload sizes, and artifact replay. Retained events,
oracle indexes, replay memory, and the ten-minute live cell remain open in #775.

### C3 replay input memory — registered experiment

Issue #775 remains open. This experiment isolates JSONL input buffering. Compare
main `5414c7fe` with streaming readers using the same ignored
`generator_memory_profile_on_complete_fanout` probe. Generate each input artifact
once, outside the measured reader processes, from 16 peers with 100, 1,000, and
5,000 sends each. The files contain 24,000, 240,000, and 1,200,000 receipts plus
the corresponding sent events. Record file sizes and SHA-256 hashes.

For each input, run three fresh baseline readers, then three candidate readers.
Use Python `os.wait4` to record peak child RSS in KiB. Each reader rebuilds the
same compact plans, reads the same artifact, and runs the exact oracle. Require
full summary JSON equality across all paired runs. Retain every attempt, exit
status, raw output, and wall time. Do not retry failed trials silently.

The input is synthetic reliable fan-out. No server traffic or capacity point is
measured. Streaming removes the whole-file byte buffer; retained records, oracle
indexes, and the largest JSONL line remain separate memory costs.

The experiment ran on ARM64 Linux under WSL2 with rustc 1.91.0 in the debug
test profile. All three fixture producers and all 18 measured readers exited
successfully. Every reader reproduced the producer's full summary JSON.

| Receipts | Input bytes | Baseline median KiB (range) | Streaming median KiB (range) | Reduction |
| --- | --- | --- | --- | --- |
| 24,000 | 4,270,383 | 16,712 (16,572–16,712) | 15,864 (15,736–15,864) | 5.1% |
| 240,000 | 43,421,095 | 90,056 (89,928–90,312) | 57,400 (57,344–57,408) | 36.3% |
| 1,200,000 | 220,485,095 | 419,912 (419,896–420,040) | 243,568 (243,552–243,956) | 42.0% |

Input hashes, binary hashes, producer records, raw reader output, and every
measured attempt remain under `/tmp/signal-fish-c3-replay-memory-20261007/`.
Both JSONL readers now reuse one line buffer. The parsing rules, event order,
arrival order, and schema remain unchanged. The buffer retains the capacity of
the largest line; parsed records and oracle indexes still grow with workload.

Controls cover all event kinds, empty lines, CRLF, a final line without a
newline, repeated registry entries, duplicate JSON keys, malformed events,
large Unicode lines, and late read errors. A mutation that reads the whole file
failed the malformed-prefix control because it read the protected tail.
Real-socket payload, churn, and replay controls also passed. No live ten-minute
cell or accepted server capacity point is proved by this experiment.

The same I/O review found [#793](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/793):
both JSONL writers could hide a final buffered write failure. A Linux `/dev/full`
control showed both writers returning success before the fix. Both now flush
explicitly and report errors with the artifact path. The repository sweep found
two other Rust buffered writers, both already flushing. The failure control and
real-socket artifact/interval replay control passed after the fix.

### C3 compact oracle coverage — #775

The oracle expanded each inclusive gap report into one set entry per omitted
sequence. It then copied covered positions above the recipient's rejoin floor
into a second set. A single long gap could therefore require large temporary
storage even when the report itself was small.

Coverage now uses disjoint inclusive ranges. Adjacent ranges merge. An
intersecting report contributes no coverage, including its non-overlapping
remainder. The oracle counts covered positions and holes above the rejoin
floor directly from range boundaries. Missing counts and the first missing
sequence retain the same meaning. Duplicate and arrival-order checks still
use the original receipt stream.

The registered experiment compared the original position-set algorithm with
the range algorithm in two isolated standard-library test harnesses. Both used
rustc 1.94.0 on ARM64 Linux under WSL2 without optimization. Each harness inserted
one gap and evaluated coverage above the one-tenth floor. Sizes were 10,000,
100,000, and 1,000,000 positions. Each size ran in three fresh baseline processes,
then three candidate processes. Python `os.wait4` measured peak child RSS.
All 18 processes exited successfully. Paired covered counts, hole counts,
first holes, and highest covered positions matched exactly.

| Gap positions | Position-set median KiB (range) | Range median KiB (range) |
| --- | --- | --- |
| 10,000 | 8,500 (8,468–8,500) | 8,464 (8,436–8,464) |
| 100,000 | 8,500 (8,500–8,520) | 8,464 (8,464–8,464) |
| 1,000,000 | 22,304 (22,176–22,556) | 8,468 (8,468–8,468) |

The child RSS includes the Python fork's initial memory high-water mark.
Small results therefore include a measurement floor. These numbers isolate
coverage scratch; they do not measure the full oracle or server capacity.
The baseline harness retains one set, so it excludes the old oracle's second
owed-position set. Source harnesses, binary hashes, logs, and every attempt
remain under `/tmp/capacity-coverage-profile/`. The initial repository-binary
baseline used rustc 1.91.0 before the dependency update changed the toolchain.
It remains recorded, but is excluded from this paired comparison.

The million-position control failed before the change because it retained
1,000,000 entries. It now retains one range. An independent position-set
reference checks all triples of ranges in a five-position domain, every
insertion result, and every floor from zero through six. Boundary controls
cover empty coverage, adjacent bridges, rejected partial overlaps, and
`u64::MAX`. The ignored `compact_gap_coverage_memory_profile` test can repeat
the candidate probe with `CAPACITY_COVERAGE_PROBE_POSITIONS`.

Issue #775 remains open. Live events, arrival indexes, sender indexes, and
replay records still grow with offered work. The required ten-minute live
cell has not been demonstrated. No accepted capacity point is claimed.

### C3 receipt-index and arrival-state memory — #775

The oracle copied three integers per receipt into its arrival index, cloned
one stream at a time, and built a unique-arrival vector plus a position set.
It now indexes borrowed receipts and checks distinct arrivals and arrival
order directly with compact coverage ranges. Duplicate arrivals do not change
the previous unique arrival. Sequence zero still participates in duplicate
and order checks, but cannot cover an owed one-based sequence.

The registered experiment used the existing ignored
`generator_memory_profile_on_complete_fanout` probe with 16 peers and 100,
1,000, and 5,000 sends per peer. Each size ran in three fresh baseline
processes, then three fresh candidate processes. The baseline was commit
`d503f04d`; the candidate changed only the oracle algorithm for this probe. Both binaries used rustc 1.94.0 on ARM64 Linux
under WSL2 with the debug test profile. Python
`os.wait4` measured peak child RSS, including event collection and the full
oracle. All 18 attempts passed. Full summary JSON matched exactly across
all six processes at each size.

| Receipts | Baseline median KiB (range) | Candidate median KiB (range) |
| --- | --- | --- |
| 24,000 | 18,120 (18,116–18,248) | 17,664 (17,472–17,728) |
| 240,000 | 59,652 (59,636–59,788) | 55,560 (55,464–55,672) |
| 1,200,000 | 247,368 (247,304–247,432) | 228,352 (228,316–228,416) |

A follow-up registered check ran five alternating baseline/candidate pairs
at 1,200,000 receipts, as required by the C4 paired-performance plan. All ten
attempts passed, and their full summary JSON matched exactly. Baseline median
peak RSS was 246,416 KiB (246,380–246,536); candidate median was 227,672 KiB
(227,532–227,832), a 7.6% reduction. The initial 18 attempts remain recorded.
These are synthetic generator results. They do not establish server capacity.
Raw output, every attempt, measurement/comparison scripts, and binary hashes
remain under `/tmp/session456-capacity/`. The two new controls compare all 4,096
six-arrival streams over zero, one, two, and `u64::MAX` against independent
position-set and unique-window rules, and require a 100,000-message ordered
stream to retain one range. The focused 28-control run passed, including
exact gap accounting, pressure replay, churn floors, and invalid arrivals.

Issue #775 remains open. The arrival index still retains one reference per
receipt. Live and replay records and sender indexes still grow with offered
work. Sparse or reordered arrivals can retain one range per distinct
sequence. The ten-minute live demonstration and workload-wide memory bounds
remain unfinished.

### C2 generator delay investigation — #795

The scheduled main run
[37619144139](https://github.com/Ambiguous-Interactive/signal-fish-server/actions/runs/37619144139)
failed the macOS payload-cell test on commit `5414c7fe`. The
`V3Json / Volatile / 1024` cell recorded 417,628 microseconds of generator lag
against a 250,000-microsecond limit. The test rejected the run. Its temporary
artifacts did not survive the test failure.

The full PR run
[37621168700](https://github.com/Ambiguous-Interactive/signal-fish-server/actions/runs/37621168700)
and the main run for commit `38b76ee8`
[37623685271](https://github.com/Ambiguous-Interactive/signal-fish-server/actions/runs/37623685271)
passed the same test on macOS. These passes do not explain or fix the earlier
delay. [#795](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/795)
remains open.

Two independent source reviews found no confirmed cause. The task readiness
gate precedes the shared epoch. Read and write polling alternates, and lifecycle
deadlines take precedence. The nextest process group already isolates capacity
tests. On macOS, in-run CPU and RSS probes return unavailable values; manifest
subprocesses and binary hashing finish before the epoch.

The old failure message cannot distinguish the runner's rejection before a
write from the oracle's rejection after a completed send. Both report
`GeneratorSaturated`. The runner now emits structured stderr evidence at both
paths. It records sender, sequence, phase, intended time, observed time, and
bound. Completed writes also record preparation and write elapsed times. Write
elapsed time includes task scheduling; it does not prove socket backpressure.

Before artifact I/O, an invalid result emits the run identity, workload, runtime
worker count, declared fault hooks, fault and reason counts, and bounded context. It keeps the first,
last, and worst completed send for every configured peer, including peers with
no completed sends. It keeps the largest sampler gap and three recent samples.
Unavailable CPU and RSS values stay null. Fault and reason previews contain at
most 16 entries each, with total counts to make truncation explicit. Endpoint,
server config overlay, and full counter maps are excluded. Free-form error
details are omitted from diagnostic previews. Join errors keep their count,
and samples report scrape failure as a flag. The artifacts retain full errors.

The lag limit, offered schedule, invalid-run checks, payload assertions, replay
results, and schema remain unchanged. This evidence supports investigation;
it does not establish a cause.

Six data-driven controls cover both timing paths, every configured peer,
empty peers, unavailable resources, sampler gaps, preview bounds, and declared
hooks. A mutation that read only the final eight sent records failed the
all-peer control. The old binary passed the stall and replay control but emitted
no timing evidence; the new binary captured all three stalled peers.

A temporary 600-ms delay before the final socket write captured four completed
write observations. No raw runner fault was recorded; the oracle rejected the
completed-send lag against the unchanged 250-ms limit. The source was restored
byte for byte. All eight healthy payload and replay cells passed and emitted no
failure diagnostics. These controls prove capture and validation, not the
cause of the earlier macOS delay. Raw proof files remain under
`/tmp/session361-*.log` and `/tmp/session361-*-proof.json`.

### C2 inbound evidence after generator stop — #814

The runner returned from the peer task when scheduled-send lag or frame
preparation stopped outbound work. This dropped both socket halves before
quiescence. The oracle still treated that recipient as connected because no
termination was observed. This could truncate receipt evidence; it does not
establish a server delivery defect.

The peer now stops outbound work for its entire lifetime. It keeps the socket,
normal inbound handling, read pauses, and declared churn until shared
quiescence or observed termination. A rejoin keeps the stop state. Transport
write failures retain their existing drain and termination deadline.

The sweep covers lag refusal, application-data preparation, key conversion,
and frame encoding. Completed writes still record their send and size data.
The offered schedule, unsent accounting, generator invalidation, receipt
clock, artifact schema, and oracle rules remain unchanged.

A real-socket peer-task control fails before the fix at the session-lifetime
assertion. Six cases cover preparation failure and saturation with normal
quiescence, server close, and rejoin. They retain held and later receipts,
exact gap reports, and server rejections. They check original-clock receipt
times, stopped sends after rejoin, unchanged saturation lag, and event-artifact
round trips. Existing saturation and termination cells check full replay.

Test progress reads event counts without taking the evidence. The former
`snapshot` method now has the name `take_records`, which makes its ownership
transfer explicit. The final capture still transfers each record once after
all tasks finish.

### C3 stream-observation memory

At `560ec0df`, the capacity oracle retained one pointer per receipt, then
scanned each stream for distinct arrivals, order, and completeness. It now
accumulates each stream's compact coverage, counts, and first offending
sequences in one arrival pass. Stream lifetime boundaries are resolved once.
The completeness pass consumes that stream's coverage and applies the same
exact gap rules. Raw events remain unchanged for artifact replay and latency.
The accompanying identity repairs are recorded in production audit F70.

The experiment used 16 peers and 100, 1,000, and 5,000 sends per peer. Each
size ran five alternating baseline/candidate pairs in fresh processes, using
the existing ignored `generator_memory_profile_on_complete_fanout` control.
Python `os.wait4` recorded peak child RSS, including event collection and the
full oracle. Both variants used rustc 1.94.0, the debug test profile, and the
same ARM64 Linux host under WSL2. All 30 trials passed. The complete summary
JSON matched across every trial at each size.

| Receipts | Baseline median KiB (range) | Candidate median KiB (range) |
| --- | --- | --- |
| 24,000 | 17,804 (17,468–17,868) | 17,892 (17,764–17,956) |
| 240,000 | 55,876 (55,748–55,940) | 54,300 (54,108–54,364) |
| 1,200,000 | 228,428 (228,428–228,556) | 217,756 (217,572–217,892) |

The largest shape reduces median peak RSS by 4.7%. Small runs use slightly
more memory. Median oracle times at the three sizes were 98,751/92,348,
1,119,676/1,150,648, and 6,284,484/6,218,053 microseconds for baseline/candidate.
These times include the new identity checks. They do not establish a general
speed improvement or server capacity.

After the opaque-coverage correction, five further alternating pairs at
1,200,000 receipts pass with identical full summaries. Median peak RSS is
228,428 KiB (228,312–228,556) for baseline and 217,904 KiB (217,732–218,032)
for the corrected candidate, a 4.6% reduction. All 40 ordered-workload trials
remain recorded. The correction keeps opaque leaks in coverage, duplicate,
and ordering checks; it changes no reliable-workload observations.

A separately registered fragmented-arrival check replays 240,000 receipts,
placing every stream's odd positions before every stream's even positions.
Five alternating pairs each reject the exact 240 first inversions. Neither
variant reports a missing, duplicate, or misrouted receipt. The expected
nonzero test exits are retained, not discarded trials. Median peak RSS is
97,400 KiB (97,064–97,548) for baseline and 97,364 KiB (97,132–97,528) for the
candidate. This does not establish a memory gain for fragmented arrivals.
Concurrent fragmented coverage can still retain one range per distinct
sequence. Parsed records, sender indexes, and gap indexes also grow with
workload. Issue #775 remains open for workload-wide bounds and long live cells.

Registration scripts, all raw trial output, fixture streams, complete summary
comparisons, and executable hashes remain under `/tmp/session457/`. The
stream-observation counter test independently checks all 4,096 six-arrival
histories and the one-range ordered-stream shape. Existing real-socket lossy,
churn, payload, and replay controls verify the surrounding delivery contract.

### C3 Linux long-run generator stalls

Two registered #775 attempts use one room, 16 players, 60 sends/s per player,
96-byte reliable v3 JSON data, seed 1, 120 seconds of warm-up, and 600 seconds
of measurement. Each schedules 691,232 sends and 10,368,480 recipient deliveries.
Both use the same fixed initial candidate and server on the shared ARM64 WSL2
host. The later opaque-leak correction does not affect this reliable-only cell.
These runs are separate from final-head hosted validation.

| Attempt | Max observed lag us | Completed sends | Unsent sends | Receipts | Peak child KiB |
| --- | --- | --- | --- | --- | --- |
| With other agent work | 618,958 | 129,480 | 561,752 | 1,942,200 | 476,144 |
| Without agent builds or tests | 490,648 | 475,376 | 215,856 | 7,130,640 | 1,690,784 |

Both runs are invalid against the unchanged 250,000 us generator-lag bound.
Both retain zero outstanding deliveries and reproduce their complete summaries
through artifact replay. The second summary also retains the completed-send
lag of 386,245 us. A successful test-process exit means replay matched; it does
not make either capacity verdict valid. Each peak covers a partial workload,
so neither bounds memory for all scheduled work.

The second recurrence excludes agent builds as a necessary condition for every
observed stall. The host remains shared and unconstrained, and the cause is
unknown. [Issue #1009](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/1009)
tracks the required scheduling, CPU, allocator, and host-clock investigation.
Keep the original offered work, lag bound, and full failed histories. No valid
ten-minute capacity cell or workload-wide memory bound is established here.

### C3 receipt identity storage experiment — not landed

At `16eff7ff`, each retained receipt owned separate sender and recipient strings.
The unlanded pooling experiment at `9a88737a` shared exact names during
collection and replay. Stored names used one pointer each. The collector
performed two tree lookups under its existing log mutex. The pool reset when
the log transferred its records. Unknown names, Unicode, escaped text,
duplicate arrivals, arrival order, and JSON string values stayed intact.
Pooling failed default-path live qualification and was removed from the
delivery change. The final source keeps the original String receipt storage.

The existing ignored `generator_memory_profile_on_complete_fanout` probe used
16 peers with 100, 1,000, and 5,000 sends each. Separate collection and replay
cohorts alternated fixed baseline and candidate executables. Each small size had
three pairs per cohort; the largest had five. All 44 measured processes exited
zero and reproduced the same complete summary. The two fixture producers at
each size also emitted byte-identical JSONL artifacts. Linux child procfs measured
RSS after collection or reading, before oracle evaluation:

| Receipts | Collection median KiB before / after | Replay median KiB before / after |
| --- | --- | --- |
| 24,000 | 14,432 / 11,036 | 15,988 / 12,124 |
| 240,000 | 49,640 / 26,052 | 51,184 / 27,144 |
| 1,200,000 | 206,768 / 93,052 | 208,048 / 94,148 |

At 1.2 million receipts, `wait4` median peak RSS fell from 217,460 to
102,876 KiB for collection and 217,444 to 103,136 KiB for replay. This was about
53% less peak memory in the synthetic pooling experiment. It is not a memory
gain in the final source. The host was shared ARM64 Linux under WSL2, with Rust 1.94
and the debug test profile. An earlier cohort inherited the controller's large
RSS after whole-file hashing; its peak observations are excluded. Its logs and
all later attempts remain under local `/tmp/capacity-intern-evidence/`.
The corrected controller hashed files in chunks. A brief Markdown check overlapped
profiling; no local Rust builds overlapped the measured cohort.

The experimental memory savings had a processing cost. At the largest size,
median process wall time minus the probe's oracle time rose from 0.569 to 1.325 seconds for
collection and 11.370 to 12.937 seconds for replay. These residuals include
startup, teardown, output, and input work; they are not isolated collection
CPU time. Shared-host timing variation prevents a throughput or stall-cause
claim. The experiment added no new mutex but performed its lookups under the
existing log mutex.

The experimental sharing control failed against the original collector and
passed with pooling. It checked collection and replay sharing across both identity
roles, exact JSON strings, unknown/escaped names, retained duplicates, inline
receipt size, and pool release between collections. Independent review found
no correctness defect in that implementation. Those controls did not establish
acceptable live processing cost. Pooling and its sharing control are not in
the final source.

These measurements advance the investigation in
[#775](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/775).
The final source does not reduce receipt-name memory or impose a workload-wide
memory budget. Retained events, sent indexes, and validation state still grow
with offered work. The historical #1009 stall cause remains unknown.

### C3 fixed-binary long-run comparison

The first four registered trials used the same planned 16-player workload as #1009:
one room, 60 sends/s per player, 96-byte reliable v3 JSON data, seed 1,
120 seconds of warm-up, and 600 seconds of measurement. Each offers 691,232
sends and 10,368,480 recipient deliveries. The generator has four runtime
workers. Generator and server inherit CPUs 0–7; external observers use CPUs
8–11. CPU and memory cgroup limits are unlimited. The ARM64 WSL2 host remains
shared. No local Rust builds or tests overlap these trials.

| Fixed binary | Verdict | Sent | Unsent | Receipts | Max observed lag us | Peak child KiB |
| --- | --- | --- | --- | --- | --- | --- |
| Initial original collector | Valid | 691,232 | 0 | 10,368,480 | 66,462 | 2,453,272 |
| Initial shared receipt names | Invalid | 341,448 | 349,784 | 5,121,720 | 973,809 | 422,428 |
| Reverse shared receipt names | Invalid | 369,429 | 321,803 | 5,541,435 | 487,872 | 454,104 |
| Reverse original collector | Invalid | 115,049 | 576,183 | 1,725,735 | 483,637 | 425,572 |

All trials retain zero outstanding deliveries and reproduce their complete
summaries through exact artifact replay. The initial candidate records completed
send lag of 290,025 us. Its first pre-write violation is 271,164 us near ledger
sequence 21,340; further delayed sends reach the table's maximum. The original
250,000 us lag bound remains unchanged. The candidate stops sending early, so
its partial-run peak must not be compared with the baseline's full-run peak.
A successful test-process exit means replay matched; it does not validate the
candidate workload.

The reverse pair keeps the same binaries, workload, and limits. Both reverse
trials add the same external per-thread observer. The shared-name repeat first
exceeds the bound for one sender near runner second 149, then for the remaining
senders near second 400. The original collector exceeds it near second 120.
Their maximum completed-send lags are 331,587 and 357,399 us. These failures
show that pooling is not necessary for this failure class. They do not show
that pooling adds no cost. Neither candidate in this first four-trial cohort
completed the full offered work.

External observations during the failure show a server CPU burst of 6.547 CPU
seconds over 0.900 seconds, with stable RSS and no new page faults. Generator
workers continue some execution. At the stall, observer gaps stay below 84 ms
and monotonic/raw clocks show no one-second step. This excludes a shared
one-second observation pause in those traces, but does not identify sender
waits or attribute the failure to receipt sharing. The full candidate trace
also retains a later 584 ms observer gap. The server log has no entry at the
stall. Timestamp alignment from the last warning's file time is approximate.

The original main-thread child lookup missed server startup observations.
A supplemental observer finds the server under the libtest worker thread and
retains both complete server logs. Startup scheduler coverage is incomplete;
generator and host samples remain available throughout. All registrations,
raw events, manifests, logs, summaries, executable hashes, and observations stay
under local `progress/session-474/long-{before,after,before-repeat,after-repeat}`.
The initial baseline completes in 1,132.202 seconds and the candidate in
1,068.902 seconds. The reverse candidate takes 1,011.352 seconds; the reverse
baseline takes 806.852 seconds. All times include replay. Binary hashes match
their registrations after every trial. These binaries precede the optional
receipt-stage diagnostics below.
These are debug-binary qualification histories, not server capacity points.

The memory reduction is measured separately by the matched synthetic cohorts.
The four histories leave a possible live-performance regression unresolved.
Existing uninterned failures in #1009 also predate this change. Neither fact
establishes a cause. Further fixed-binary qualification and attribution belong
to [#1009](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/1009);
[#775](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/775)
remains open for workload-wide memory bounds. A later passing repetition must
not be called a repair of this failed history.

### C3 additional pooling qualification

The later registered pair retained the same workload and lag bound with
diagnostics enabled. These historical binaries reported four stages, including
the experimental name-sharing boundary. They precede the final three-stage
source below.

| Fixed binary | Verdict | Sent | Unsent | Receipts | Max observed lag us |
| --- | --- | --- | --- | --- | --- |
| Shared receipt names, diagnostics on | Valid | 691,232 | 0 | 10,368,480 | 64,727 |
| Original collector, diagnostics on | Invalid | 323,890 | 367,342 | 4,858,350 | 626,987 |
| Shared receipt names, diagnostics off | Invalid | 387,722 | 303,510 | 5,815,830 | 620,414 |

All three trials retained zero outstanding and gap-covered deliveries and
reproduced their summaries through exact replay. Maximum completed-send lags
were 64,727, 293,672, and 263,257 us, respectively. Binary and controller hashes
matched their registrations. The default-OFF candidate crossed the unchanged
250,000 us bound near runner second 404. It completed its original observation
window and replay; its successful test-process exit did not make the workload
valid. Pooling was deferred. The diagnostic-ON pass did not clear this failure
or explain the historical stalls.

The original collector's first accepted lag-prefix capture took 4 us from
request to acquisition. This measured capture delay after the lag breach.
It did not measure the earlier stalled interval or identify its cause.
During the candidate's runner seconds 0–720, the largest observer gap was
78.935 ms, with zero skipped sample slots. Its global maximum of 536.525 ms
occurred after the workload. In the baseline's incident window of plus or minus
one second, the largest gap was 242.780 ms, with nine skipped slots. Its global
maximum of 412.897 ms occurred near workload second 20.826. These different
windows must not be treated as equivalent coverage. Sequential external
samples and incomplete observation limit scheduling attribution.

The first diagnostic-OFF short overhead control exceeded the lag bound. It
completed 19,106 of 24,016 sends and retained 286,590 receipts. Its raw maximum
lag was 2,098,986 us. The cohort stopped, so it produced no overhead estimate.
A separate diagnostic-ON startup control completed all 24,016 sends and
360,240 receipts, with maximum lag of 6,538 us. That short pass did not qualify
the default path or measure instrumentation overhead.

All registered histories remain under local `progress/session-475/`, including
`attempt-comparison.json`, the long-run artifacts, and external observations.
These are shared-host debug-binary qualification histories. The valid full
candidate and invalid partial baseline are not a matched full-work memory
comparison. The final source retains the original collector; these pooled
executables do not qualify the restored source. Issues #775 and #1009 remain
open. No historical stall repair is claimed.

### C3 opt-in receipt stage diagnostics

`CAPACITY_RUNNER_RECEIPT_TIMINGS=1` enables a separate `receipt-timings.json`
report. The runner writes it after evidence producers stop and ordinary
artifacts are written. It measures receipt-log acquisition (`acquire_wait`),
receipt-vector insertion (`receipt_push`), and part of the lock hold
(`measured_lock_hold`). Aggregates cover every receipt. The final collector
keeps original String names and reports no name-sharing stage. Retained rows
are bounded to the first 64 slow observations and three final stage maxima.
They keep sequence, clock offset, and vector size/capacity.
The shared armed epoch and a bracketed wall-clock anchor support alignment.
Collection retains scalar receipt positions. The runner resolves exact names
after producers stop, so stored-name types add no diagnostic copying cost
during ingestion. A single lag-prefix snapshot retains counters and three stage
maxima before warning formatting or output. At most 70 observation rows remain.
The snapshot records request and capture offsets. It is the first accepted
capture under the log mutex, which may differ from the earliest request or
exact crossing. Capture work starts after a confirmed breach and can affect
later failure history. The prefix stays fixed while final maxima keep updating.

All durations are elapsed wall time and include descheduling. Acquisition
time cannot distinguish mutex contention from scheduling delay. The measured
hold excludes its final counter update, row finalization, and mutex unlock.
Enabled observations add clock reads and bookkeeping. They do not identify
socket readiness or a stall cause. Ordinary runs omit the option from config
JSON and allocate no observation buffer. Delivery records and replay stay
unchanged. Compare matched instrumented binaries before attributing a delay.

### C3 borrowed send indexes

Session 488 addresses part of
[#775](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/775)
and [#636](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/636).
The payload-size and latency joins each built a tree entry per completed send.
Canonical records already have sender/sequence order. The joins now borrow
that slice and search it directly. Unsorted artifacts use a stable vector of
borrowed pointers. Duplicate keys retain the last original event, including
its phase and intended time. Raw sends, receipts, and replay verdicts do not
change. An unsorted artifact still requires storage proportional to sends.

The registered synthetic profile uses 16 peers and 100, 1,000, or 5,000 sends
per peer. It evaluates the complete reliable fan-out oracle without sockets.
Each size has three fresh pairs. The first and third run the baseline first;
the second runs the candidate first.
All 18 processes succeeded. Every paired full summary is identical.

| Recipient receipts | Baseline median peak RSS KiB | Candidate median peak RSS KiB |
| --- | ---: | ---: |
| 24,000 | 15,376 | 15,456 |
| 240,000 | 51,720 | 51,148 |
| 1,200,000 | 215,248 | 209,512 |

The largest cohort reduces median peak RSS by 5,736 KiB (2.7%). Its median
user CPU time changes from 7.543 to 6.520 seconds and wall time from 7.756 to
7.266 seconds. The host is shared, and scoped lint overlaps later trials.
These timings describe this cohort; they do not establish a timing bound or
identify the live scheduling cause in
[#1009](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/1009).
The smallest cohort increases peak RSS by 80 KiB; no universal memory decrease
is claimed. Both executables use the existing debug synthetic probe.
Baseline SHA-256 is
`cf4d3bc8d4c86faf524d575947a830c6e6910bd92907c9dc54d99ec96d74c512`;
candidate SHA-256 is
`48196a34b7b5bfb72bc95416329035d9ba347494eebc33d9ba07fff6ca4242a7`.
Registration, all attempts, the controller, and raw outputs remain local under
`progress/session-488/capacity-send-index/`.

Focused controls compare arbitrary ordering, duplicate keys, warm-up and
measured phases, unknown sends, and empty inputs with independent tree-based
references. Existing exact missing, duplicate, ordering, misroute, gap, and
replay checks remain. Six final controls pass in `0799a076`, including real
reliable relay, lossy pressure, and room replacement with exact replay.
This change does not alter the live collector, workload, lag bound, or run
duration. It does not bound all retained records or demonstrate the planned
ten-minute cell. Issues #775 and #1009 remain open.

### C3 receipt names shared at the source

Session 489 changes the collection seam for
[#775](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/775).
Each peer task creates one shared receipt name before arming. The sender
registry holds the same name. Each receipt clones the task's recipient name
and its resolved registry sender name. The log stores those names directly.
It adds no name-pool lookup, duplicate-string cleanup, or lock. This differs
from the deferred collector-pooling experiment above. Replay alone pools exact
names, including unknown names and escaped Unicode. The artifact fields and
arrival order stay unchanged.

The source-sharing control first fails on the original String collector.
It then checks that each receipt uses the task and registry string storage.
Other controls check separate replay pools, retained duplicate and unknown
names, exact String serialization, and release after record transfer. Raw
records and other oracle state still grow with offered work. This change
alone does not establish a workload-wide memory bound or explain the historical
stalls in [#1009](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/1009).

A preceding fixed-chunk experiment was rejected. It retained all receipt
addresses and capped unused receipt slots below 4,096. It did not reduce
measured RSS. Three fresh pairs per size and mode used 24,000, 240,000, and
1,200,000 receipts, with collection and replay in separate processes. All 42
processes, including six fixture producers, succeeded. Full summaries matched.
Fixture JSONL bytes matched at every size. At 1,200,000 receipts, median peak
RSS changed from 209,516 to 210,628 KiB for collection and from 209,328 to
210,536 KiB for replay. The smallest peaks reached the controller's inherited
high-water floor near 17,256 KiB and do not support a small-workload comparison.
The shared ARM64 WSL2 host ran debug binaries without local builds or tests
during that cohort. Registration, all attempts, fixtures, hashes, and the
rejected patch remain local under `progress/session-489/capacity/`.

The new source-sharing profile uses the original String binary and a separate
fixed candidate. Both collection fixtures create the same 16-peer reliable
fan-out. The candidate shares one source name per peer before appending
receipts. These fixtures exclude socket decoding and admission. Each size has
separate fresh collection and replay processes. The 24,000- and 240,000-receipt
sizes use three pairs each. The 1,200,000-receipt size uses five pairs. Pair
order alternates. All 50 processes succeed, including six fixture producers.
All 22 measured full-summary pairs match. Fixture JSONL bytes match at all
three sizes. No local builds or tests overlap these shared-host debug runs.

| Receipts | Collection RSS KiB, original → shared | Replay RSS KiB, original → shared |
| --- | ---: | ---: |
| 24,000 | 12,488 → 10,540 | 13,468 → 12,076 |
| 240,000 | 47,764 → 25,556 | 48,800 → 27,092 |
| 1,200,000 | 204,764 → 92,552 | 205,792 → 94,096 |

These medians measure Linux resident memory after collection or reading,
before the oracle. At 1,200,000 receipts, median `wait4` peak RSS changes from
209,380 to 97,276 KiB for collection and from 209,328 to 96,868 KiB for replay.
Candidate ranges are 97,164–97,276 and 96,788–97,132 KiB. The 24,000-receipt
`wait4` peaks reach the inherited controller floor at 17,184 KiB; they do not
measure the small-workload peak reduction.

| Largest mode | Process wall seconds, original → shared | Process CPU seconds, original → shared |
| --- | ---: | ---: |
| Collection | 5.210 → 5.489 | 5.071 → 5.383 |
| Replay | 28.345 → 31.394 | 21.597 → 23.514 |

These process medians include startup and the oracle. They are not isolated
receipt-ingestion costs. Replay retains a memory/CPU tradeoff. Shared-host
variation and five pairs do not establish a throughput or overhead bound.
Original binary SHA-256 is
`b5c3fadf3f2be0f9de9aa0cb603f846e882c225eef4ab3cbf25df99cd0651f46`.
Candidate SHA-256 is
`eea4af294e30779c084e635f5b8a771154fec531742855025b025d296502b1d3`.
Both hashes remain unchanged after the cohort. Registration, every attempt,
fixture hashes, and raw results remain local under
`progress/session-489/capacity/source-sharing/`. The synthetic result does not
qualify the full default-path long workload. That requires its original
120-second warm-up, 600-second measurement, and 250,000 us lag bound.

Follow the matching long-run evidence in
[#775](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/775).
The registered order is shared-name candidate, then original collector. Each
uses the original 16-player reliable v3 JSON workload: 60 sends/s per player,
96 application bytes, seed 1, 120 seconds of warm-up, 600 seconds of measurement,
a 250 ms generator-lag bound, and one-second metrics samples. Receipt timing
instrumentation stays off. Each owes 691,232 sends and 10,368,480 deliveries.
Generator and server use CPUs 0–7; the external observer uses CPUs 8–11. No local
builds or tests overlap either attempt. Both attempts, failed or valid, remain
recorded. A successful test exit proves replay equality, not workload validity.

The original pair and one final candidate attempt completed with exact replay
and unchanged generator/server hashes. The final attempt was registered at
04:41:36 UTC, before the baseline outcome, with the same workload and no extra
retries. All three histories remain recorded:

| Attempt | Workload result | Sent | Unsent | Receipts |
| --- | --- | ---: | ---: | ---: |
| First shared candidate, `3e53637f-3412-4d6b-b9b7-c93993a7332d` | Invalid: generator lag | 97,619 | 593,613 | 1,464,285 |
| Original collector, `c14fbdea-0fa6-479f-bcb5-fd9eab84c7cb` | Valid | 691,232 | 0 | 10,368,480 |
| Final shared candidate, `8cf0fac7-6bf0-4222-8a49-2427fc4f65a5` | Valid | 691,232 | 0 | 10,368,480 |

Each run has zero outstanding deliveries and gap coverage. The first candidate
crosses the 250,000 us lag bound near second 101.7, with a 1,030,410 us maximum.
Its partial memory result is excluded from comparison. The valid baseline and
final candidate have maximum send lags of 245,331 and 178,668 us.

For the two complete valid runs, `wait4` peak RSS changes from 2,428,800 to
789,612 KiB, a 67.49% reduction. Process wall time changes from 1,239.238 to
1,170.714 seconds and CPU time from 1,288.634 to 1,226.872 seconds. These are
one full-work sample each on the shared debug host. They include artifact and
oracle work, and owned-server work in the resource totals. They do not prove
a throughput gain or an isolated receipt-ingestion cost.

Source sharing passes this full-work qualification. One of two candidate
attempts is valid; this does not establish a stall repair or a reliability
bound. The failed candidate has a concurrent server CPU burst. The valid
baseline also has a smaller burst. One-second samples cannot establish a
cause; [#1009](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/1009)
remains open. Retained records still grow with offered work, so
[#775](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/775)
also remains open. Full registrations, all five artifact hashes per run, and
raw results remain under the local source-sharing experiment directories.

### Borrow canonical oracle ledgers instead of copying each send

Session 491 continues [#775](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/775)
from `de067ca8`. The oracle copied one ledger sequence and one completion
time per send after the collector had already sorted the original sends.
The new relay blocks borrow contiguous sender/epoch slices. Arbitrary
artifact order uses sorted references. Completion floors read the same events,
so the second per-send copy is removed in both layouts.

The focused regression uses the real collection and artifact round trip.
An independent exhaustive comparison covers 4,096 interleaved stream layouts,
duplicate and gapped ledger values, extreme integers, and completion times
that disagree with sequence order. Existing delivery and churn checks remain.

A registered fixed-binary cohort runs 16 senders at 100, 1,000, and 5,000
sends each, with full fan-out. Three alternating baseline/candidate pairs at
each size produce 18 successful processes. All nine complete summary pairs
match exactly. Median process peak RSS is:

| Recipient receipts | Baseline KiB | Candidate KiB |
| --- | ---: | ---: |
| 24,000 | 13,388 | 13,456 |
| 240,000 | 28,840 | 28,524 |
| 1,200,000 | 97,380 | 96,040 |

The largest cell reduces median peak RSS by 1.38%. Its median resident bytes
after oracle evaluation change from 99,831,808 to 98,336,768. The smallest cell
shows the measurement floor. Shared-host timings are mixed; this is no speed
claim. The registration, all attempts, hashes, and raw samples remain in
`/tmp/capacity-ledger-evidence/` for this session. This cohort does not repeat
the full ten-minute workload or establish a generator-stall cause. Retained
records still grow with offered work; #775 and #1009 remain open.

### Planned record admission and direct replay decoding

Session 492 continues [#775](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/775)
and [#636](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/636)
from `76a372fb`. The runner now checks the full planned send count plus
same-room recipient deliveries before allocating peer plans, writing artifacts,
or opening connections. Warm-up traffic counts toward the budget. The default
`planned_record_budget` is 32,000,000 records. Set
`CAPACITY_RUNNER_PLANNED_RECORD_BUDGET` to a positive integer to select another
budget for a provisioned host. A refusal prints the required count and selected
budget. It does not trim the offered workload.

The unchanged one-room, 16-player, 60-send/s, 120-second warm-up plus 600-second
measurement shape needs 11,059,712 planned records and fits the default. The
999-room shape needs 11,048,652,288 and is refused. Controls compare the cost
with the actual lazy schedules, exercise exact admission boundaries, and reject
count overflow and invalid clocks. Removing the budget guard fails the boundary
control. A runner control reserves an ephemeral listener and proves that
budget refusal opens no connection and creates no output directory. Old
manifests omit the default field and keep their serialized bytes. Custom
budgets round-trip in the config.

This is an explicit workload budget, not an RSS limit or a bound on unexpected
receipts and other events. Raw records and validation state still grow with
accepted work. Hosts must choose a budget that fits their memory. Streaming
retention and the large-workload memory qualification remain open in #775.

Replay now decodes normal event lines directly into their typed event. It
avoids the intermediate JSON object tree. A fallback keeps historical
last-key-wins behavior and error messages. All nine event kinds retain their
wire representation. Unknown and Unicode identities, duplicate receipts, raw
arrival order, malformed lines, and exact live reliable/lossy replay remain
covered. Collection, schedules, offered work, lag bounds, and oracle verdicts
are unchanged by this decoder change.

A final fixed-binary cohort retained all 18 measured replay processes and six
fixture producers. Three alternating pairs ran at each size with 16 senders.
All nine full-summary pairs matched. Baseline and candidate producer JSONL
bytes matched at all three sizes. The fixtures were hashed in chunks and
reused read-only. Executable hashes matched before and after the cohort.

| Receipts | Baseline / candidate wall, s | Baseline / candidate CPU, s | Baseline / candidate peak RSS, KiB |
| --- | ---: | ---: | ---: |
| 24,000 | 0.268 / 0.200 | 0.268 / 0.199 | 13,840 / 14,696 |
| 240,000 | 3.289 / 2.462 | 3.277 / 2.438 | 28,944 / 29,804 |
| 1,200,000 | 16.751 / 12.364 | 16.740 / 12.323 | 96,452 / 97,140 |

At 1.2 million receipts, median whole-process wall time fell 26.2% and CPU
time fell 26.4%. Peak RSS increased 688 KiB. This is a replay-cost improvement,
not a retained-memory reduction. Times include startup, reading, oracle
evaluation, and output. The shared ARM64 WSL2 host and debug profile limit
transfer to production. No local builds or tests overlapped measured replays.
Fixture creation overlapped native validation; the controller was held before
the first measured replay until validation finished.

The initial cohort remains under `/tmp/session492-replay/`. It used the replay
change before the independent workload-budget addition. Its 18 measured
processes also passed, with all full summaries and fixture bytes equal. The
final complete candidate cohort, registration, all raw observations, hold
record, and fixture hashes remain under `/tmp/session492-replay-final/`.
These synthetic cohorts do not repeat a live long cell. Neither cohort
resolves #1009 or qualifies a server capacity point. Both #775 and the broader #636 campaign remain open.

Final-cohort executable SHA-256:

- baseline: `e0610fe7ba6908e088b44a8f690ff0d00d6517c34d7a580432739b8fca947a4e`.
- candidate: `e7ca09e6b0094caf3dec4c0b6b81a41cd416c3d3197b16684ce331e732354961`.

A separate single full-workload qualification attempt is registered under
`progress/session-492/long/`. It retains the unchanged long shape, lag bound,
diagnostics-OFF path, and 1-Hz internal samples. The planned record budget is
32,000,000. The fixed generator and owned server use cores 0–7. A separate
1-Hz observer on cores 8–11 records process and thread scheduling counters,
wait channels, clock samples, and host pressure. The host remains shared.
There is no replacement attempt or matched baseline comparison. The complete
outcome and any overlap are recorded on #775 and #1009; a pass cannot explain
the historical stalls.

### Share retained send identities

Session 493 continues [#775](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/775)
and [#636](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/636)
from `dac8e4ae`. Each retained send still owned a separate sender `String`.
The collector now clones its existing shared peer identity. Replay interns
send and receipt names in the same run-local pool. Its sender handle shrinks
from 24 to 8 bytes on this ARM64 build and no longer retains its own name buffer.
The JSONL schema and arbitrary identity evidence remain unchanged.

A storage regression fails on the old record size. A real WebSocket peer-task
control verifies that actual outbound sends share the registry identity.
Replay controls preserve unknown Unicode names, duplicate sends across epochs,
send/receipt identity sharing, independent runs, and allocation release.
All 24 selected capacity controls pass, including reliable, lossy, and
room-replacement socket histories. Independent review reports no open finding.

The registered cohort uses 16 senders and three alternating baseline/candidate
pairs at each size. All 18 measured processes exit successfully. All nine full
summary pairs match. All three separately produced fixture pairs have identical
JSONL bytes. Frozen executable and fixture hashes match after the cohort.
Measurements start only after local builds, tests, and live interop end.

| Receipts | Baseline / candidate wall, s | Baseline / candidate CPU, s | Baseline / candidate peak RSS, KiB |
| --- | ---: | ---: | ---: |
| 24,000 | 0.320 / 0.320 | 0.310 / 0.315 | 14,588 / 14,476 |
| 240,000 | 2.833 / 3.194 | 2.822 / 3.146 | 29,552 / 28,952 |
| 1,200,000 | 15.761 / 16.103 | 15.634 / 16.036 | 97,020 / 93,328 |

Values are medians of three fresh processes. At 1.2 million receipts, peak RSS
falls 3,692 KiB (3.8%). Wall time increases 2.2% and CPU increases 2.6%.
The smaller cohort also shows a larger time cost. This is a retained-memory
improvement with a measured replay-time tradeoff, not a throughput gain.
Times include startup, decoding, oracle evaluation, and output. The shared
ARM64 WSL2 host and debug builds limit interpretation. This synthetic replay
cohort does not bound live collection RSS, unexpected-event state, or the full
long workload. It does not identify the historical #1009 stalls or qualify a
server capacity point. Both campaigns remain open.

Registration, release marker, raw process observations, summaries, fixture
hashes, and comparison results remain under `/tmp/capacity-send-sharing/`.
Executable SHA-256:

- baseline: `c94afacd796bdc081ed409037c71c1f242d4dae85973b1b153ac7f7c1aac21d0`.
- candidate: `71d46b551425e9d261849ff71c7404313e8a54ba40c5c85616fa8ab304801769`.

### Borrow replay identities before pooling

Session 494 continues [#775](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/775)
and [#636](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/636)
from `26b80054`. Replay still allocated temporary sender and recipient strings
for each receipt before finding their existing pooled identities. The decoder
now borrows plain names from its current JSONL line. The pool copies each
new identity once. Escaped JSON names still need a temporary decoded string.
Stored events own shared identities before the line buffer is reused.

The borrowing control fails when decoding owns every name. Its restored form
covers plain text, Unicode, explicit JSON Unicode escapes, quotes, backslashes,
and newlines. Existing controls preserve all nine event kinds, duplicate fields
with last-value behavior, malformed-input diagnostics, exact arrival order,
unknown identities, and independent run lifetimes. All 21 selected artifact and
replay controls pass, including live reliable and lossy socket histories. The
final extended decoder and storage controls pass all eight cases. Independent
review has no open finding.

The registered cohort uses 16 senders and three alternating pairs at each
size. All 18 measured processes pass. All nine full-summary pairs match.
All three independently produced fixture pairs have identical JSONL bytes.
Executable and fixture hashes match after measurement. No other builds or
tests run during measured replay; an unrelated native build is paused for the cohort.

| Receipts | Baseline / candidate wall, s | Baseline / candidate CPU, s | Baseline / candidate peak RSS, KiB |
| --- | ---: | ---: | ---: |
| 24,000 | 0.343 / 0.331 | 0.334 / 0.328 | 14,488 / 14,728 |
| 240,000 | 3.072 / 3.023 | 3.068 / 3.003 | 28,952 / 29,192 |
| 1,200,000 | 15.809 / 15.508 | 15.733 / 15.435 | 93,144 / 93,448 |

Values are medians of three fresh processes. The largest cell replaces
2,480,000 temporary owned name fields with borrowed text. Its median wall
and CPU time fall 1.9%, while peak RSS rises 304 KiB. One candidate process
takes 16.761 seconds, slower than every baseline process in that cell; it
remains in the cohort. These small timing differences on the shared ARM64
WSL2 debug host do not establish a throughput gain. This change removes
repeated plain-name allocations; it does not reduce retained event storage.
Escaped names still allocate during decoding. Times include startup, reading,
oracle evaluation, and output. No live capacity point, long-run memory bound,
or historical stall cause is established. Both campaigns remain open.

Registration, all attempts, raw summaries, release evidence, negative control,
and fixture hashes remain under `/tmp/capacity-borrowed-replay/`.
Executable SHA-256:

- baseline: `71d46b551425e9d261849ff71c7404313e8a54ba40c5c85616fa8ab304801769`.
- candidate: `242ac8deb75ce83e69458d821249b0f1ea47eebd486ab23fd2ec81dd5d1485cb`.

### Keep contiguous oracle coverage inline

Session 495 advances [#775](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/775)
and [#636](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/636)
from `b84508f7`. The oracle now keeps one contiguous coverage range inline.
It uses a tree only when a stream has separate ranges. It extends existing
ranges in place and restores inline coverage when a repaired hole leaves one
range. It retains the empty tree root for reuse if another hole appears.
Duplicate, overlap, ordering, floor, and first-hole rules stay exact.

An isolated allocation counter runs the extracted baseline and candidate
`StreamCoverage` code with `rustc --edition=2021 -O`. For 240 ordered streams
with 5,000 receipts each, tree allocations fall from 240 to zero, and allocated
bytes fall from 46,080 to zero. The baseline reuses its tree root; it does
**not** allocate once per receipt. Each coverage value grows from 24 to 48
bytes on this ARM64 host. A stream that never fragments saves 168 bytes
after that cost.
For 100,000 streams with 16 receipts each, tree allocations fall from 100,000
to zero, saving 16.8 MB after the larger coverage values. A separate control
leaves a low hole in every stream: both versions allocate 46,080 tree bytes
for 240 streams, and the candidate costs 24 more inline bytes per stream.
A review control repeats 5,000 fragment/repair cycles on 240 streams. Both
baseline and final candidate allocate 240 roots (46,080 bytes). An earlier
candidate released each empty root; that version allocated 1,200,000 roots
(230,400,000 bytes). The final candidate retains the root and avoids this
regression. A healed stream keeps that allocation and the extra inline bytes.
These counters measure coverage state only. They do not measure process RSS.

The registered full-oracle cohort uses 16 senders, 80,000 sends, and
1,200,000 receipts. Three fresh-process pairs alternate baseline/candidate,
candidate/baseline, and baseline/candidate. Builds and other tests finish
before measurement. All six processes pass, and all complete summaries match.
Source and executable hashes match before and after the cohort.

| Metric | Baseline median | Candidate median |
| --- | ---: | ---: |
| Oracle evaluation, s | 4.705 | 3.644 |
| Process wall time, s | 4.974 | 3.930 |
| Process CPU time, s | 4.966 | 3.922 |
| Process peak RSS, KiB | 95,156 | 94,780 |

Oracle time falls 22.6% in this cohort. Peak RSS falls only 376 KiB (0.40%);
this small difference does not establish a material process-memory gain.
These debug processes collect synthetic events and run the oracle. They do
not decode replay files or exercise a live server. The shared ARM64 WSL2
host limits timing claims. The isolated counters prove the range-storage
change, not a long-run generator memory bound or a server capacity point.
The historical #1009 stalls and the full #775 long workload remain unproven.
Both campaigns remain open.

The focused suite passes 13 coverage, send-index, and latency controls.
A new control covers 100,000 ascending and descending receipts, rejected
overlaps, fragmentation, a long stream with a low hole, and 2,000 repeated
fragment/repair cycles. Existing exhaustive controls compare exact coverage
with independent sets,
including zero and sequence limits. Independent review has no open finding.

Registration, all six process observations and summaries, source copies,
allocation harnesses, counters, and focused-test output remain under
`/tmp/capacity-495/`. The final registered cohort is in `final-cohort/`.
The first six-process cohort remains in the parent directory; it measures
the discarded root-release candidate and is excluded from the final claim.
The next six-process cohort remains in `retained-cohort/`; it predates a
comment-only source change and is also excluded from the final claim.
Two earlier exploratory full-oracle runs remain there as `fanout-before.txt`
and `fanout-after.txt`; they are excluded from the
registered cohort. Exploratory allocation timing observations are not used
for the timing claim. Baseline source SHA-256:
`29a71361e49629604dcdfff576dd41fe309ffbbb0f42a7e35b2835e97bb3aed2`.
Candidate source SHA-256:
`07e76e57a5004ef9b823a3cd05a03cf76b9ab953c3783557271d04a7a8509736`.
Executable SHA-256:

- baseline: `242ac8deb75ce83e69458d821249b0f1ea47eebd486ab23fd2ec81dd5d1485cb`.
- candidate: `a6b463bfbeb15b901307cf61d13612fd2f7a8f524383d8b5ce415e1f0b1f9679`.

### Index contiguous sender ledgers by sequence offset

Session 496 advances [#636](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/636)
and the oracle evaluation work in [#775](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/775)
from `47236332`. Each payload and latency receipt lookup previously searched
all sends by sender and sequence. Canonical ledgers now borrow one block per
sender. The index checks that each block has consecutive sequences before
using a checked sequence offset. Sparse or repeated sequences use binary
search. Unordered artifacts retain the stable pointer sort and last-key-wins
lookup. Raw events, offered work, budgets, and all delivery rules stay the same.

This cohort measures the index-only stage. The final combined-source cohort
appears below and supplies the final executable comparison.

The registered ARM64 Linux debug cohort uses 16 senders, 80,000 sends, and
1,200,000 receipts per process. Its order is baseline, candidate, candidate,
baseline, baseline, candidate. All six complete summary JSON values match.
The medians are:

| Measure | Baseline | Candidate |
| --- | ---: | ---: |
| Oracle time | 3.283446 s | 2.445362 s |
| Process wall time | 3.624131 s | 2.906843 s |
| Process peak RSS | 92,048 KiB | 91,980 KiB |

Oracle time falls 25.5% in this cohort. The index adds 24 bytes per sender
on this host, plus one vector header. The 68 KiB RSS difference does not
show a material memory reduction. Processes collect synthetic events and
run the full oracle. They do not use sockets or decode replay artifacts.
The shared host limits timing claims. This change does not prove a live
capacity point or bound retained event memory for the long workload.
Both issues remain open.

Seven focused send-index, payload, and latency controls pass. The new control
compares 125 three-sequence ledgers with an independent map. It checks holes,
duplicates, zero, sequence limits, unknown names, and empty and Unicode sender
names. The existing arbitrary-order control checks the exact selected event.
Scoped strict clippy passes. Independent source review has no open finding.
The baseline measurements establish the performance comparison; the existing
semantics have no failing baseline correctness control.

Registration, six raw process outputs, complete summaries, source copies, and
focused-check logs remain under `/tmp/capacity-496/`. Two exploratory process
runs are retained separately and excluded from the registered medians.
Source SHA-256:

- baseline: `07e76e57a5004ef9b823a3cd05a03cf76b9ab953c3783557271d04a7a8509736`.
- candidate: `5faa16a006b4bbfbca9194211e0ddd3d033655442691651c545e09487206ca3c`.

Executable SHA-256:

- baseline: `a6b463bfbeb15b901307cf61d13612fd2f7a8f524383d8b5ce415e1f0b1f9679`.
- candidate: `54ae58a842391121874fd4aa188a0c277540f552579997150a85567e8c970fb0`.

### New original-shape Linux generator stall

Session 496 records a new [#1009](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/1009)
history before the planned-event reservation change. The earlier session 492
already completed this workload; this attempt is a new failure observation,
not its first qualification.

Run `f9c81149-feb8-4bb0-8fa0-0c6a89f34085` uses one room, 16 players,
60 sends/s per player, 96-byte application data, seed 1, reliable v3 JSON,
120 seconds of warm-up, and 600 seconds of measurement. Four runtime workers,
the 250,000 us lag bound, diagnostics-off collection, and 1 Hz internal samples
stay unchanged. The 32M planned-record budget admits the full offered work.
No local build or test overlaps collection, artifact writing, or replay.
The WSL2 ARM64 host remains shared and unconstrained.

| Result | Observed value |
| --- | ---: |
| Scheduled sends | 691,232 |
| Completed sends | 349,178 |
| Unsent sends | 342,054 |
| Receipts | 5,237,670 |
| Outstanding deliveries | 0 |
| Largest raw before-write lag | 738,551 us |
| Largest completed-send lag | 334,008 us |
| Process wall time, including artifacts and replay | 936.413 s |
| Wait4 peak RSS | 384,220 KiB |

The two lag reasons invalidate the run. All completed sends have their 15
expected receipts. Exact full-summary replay passes; exit zero only confirms
that replay check and does not make this a valid capacity result. Eighteen
raw lag records retain the observed wake and write boundaries around workload
363.7 seconds. The summary's completed-send lag excludes before-write refusals;
the raw refusal maximum stays in its separate invalidation reason.

A separate 100 ms observer retains generator process and thread scheduling
counters, CPU/RSS, and host CPU/memory pressure. Sampling and worker CPU
activity continue in the broad observed stall window. There is no exact
workload-epoch anchor in this diagnostics-off attempt. The samples do not
prove a process-wide pause, allocator stall, lock delay, or runtime cause.
The failed history remains unresolved. A partial run's RSS does not bound
the full workload.

Registration, raw lag output, process samples, artifacts, and replay evidence
remain in local `progress/session-496/`. The generator is
`54ae58a842391121874fd4aa188a0c277540f552579997150a85567e8c970fb0`;
the server is
`019fd6d4677bd0b7748792962e03f59d41112325f3505efe38a8b2e9048c14e5`.
Both executable hashes stay unchanged through completion. This is no server
capacity point or repair of the historical generator stalls.

### Reserve the admitted raw-event workload before connecting

Session 496 also advances [#775](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/775)
by reserving the planned send and receipt vectors before creating the output
directory or starting the server and clients. The runner computes checked
counts from the actual schedules and each room's roster. It uses fallible
exact reservations. A reservation error stops the attempt before networking.
Expected appends need no vector growth. Extra deliveries, unknown names,
duplicates, and faults remain raw evidence. Extra events can still grow the
vectors. Lossy or aborted runs can leave more unused space early in a run.
This change does not impose a strict process memory bound.

Two registered three-pair cohorts use the same 80,000 sends and 1,200,000
receipts as the index-only stage. Each process collects through `EventLog`
and runs the complete oracle. All full summary JSON values match within
and across both cohorts. Source changes were frozen before these cohorts.
The final combined comparison uses the original baseline and the final
executable with reservations enabled:

| Median measure | Original baseline | Final candidate |
| --- | ---: | ---: |
| Oracle time | 3.797522 s | 2.975124 s |
| Process wall time | 4.170876 s | 3.379875 s |
| Process peak RSS | 92,140 KiB | 92,392 KiB |

The median oracle time is 21.7% lower. One candidate process takes 4.289501 s
in the oracle, which is slower than all three baseline processes. The shared
host and this spread limit the timing claim to the recorded cohort.
The earlier index-only cohort is separate and is not pooled into this result.

The second cohort uses the same final executable with only the synthetic
probe's planned-capacity selector changed. Its unreserved/reserved order is
unreserved, reserved, reserved, unreserved, unreserved, reserved. The selector
affects collection only; live runs always reserve their planned capacity.
Every process records these vector capacities:

| Retained raw-event allocation | Unreserved | Reserved |
| --- | ---: | ---: |
| Send slots | 131,072 | 80,000 |
| Receipt slots | 2,097,152 | 1,200,000 |
| Slot bytes | 142,606,336 | 81,920,000 |

Reservations reduce allocated vector slot bytes by 60,686,336 bytes (42.6%)
for this complete workload. This measure excludes names, allocator overhead,
oracle state, and server state. Median peak RSS changes from 92,348 to
92,428 KiB. Unused vector slots need not occupy resident pages, so this
experiment shows no physical RSS gain. It does not prove a long live memory
bound or explain historical generator stalls.

Ten focused controls and scoped strict clippy pass. With reservations bypassed,
the new planned-capacity control fails before collection because the vectors
have no reserved slots. The restored code passes empty, single-player,
split-room, receipt-timing, excess-event replay, and impossible-capacity cases.
The excess-event control keeps duplicates, unknown recipients, and fault
records byte-for-byte through replay.

Final executable SHA-256:
`278bae5df84397fa51bb1065241e89bc284b8e9df78dec6548634ae7073b4889`.
The baseline executable is the same `a6b463bf` binary identified above.
Registrations, all twelve raw process outputs and summaries, exact source
hashes and copies, and red-green and lint logs remain under
`/tmp/capacity-496/final-combined/`, `/tmp/capacity-496/reservation-isolated/`,
and their parent directory. The full long workload already passed in session
492. These new synthetic results do not repeat or extend that qualification.

### Final reservation workload attempt remains generator-limited

The final frozen reservation executable attempts the same complete workload
in run `1a6cecda-4191-45b5-8ce2-e54882a14263`. This is a separate qualification attempt,
not a controlled causal comparison with the first run. No local build or test
overlaps collection, artifact writing, or replay. The server executable and
all registered workload inputs remain unchanged.

| Result | Observed value |
| --- | ---: |
| Scheduled sends | 691,232 |
| Completed sends | 679,460 |
| Unsent sends | 11,772 |
| Receipts | 10,191,900 |
| Outstanding deliveries | 0 |
| Raw before-write refusal lag | 256,218 us |
| Largest completed-send lag | 247,926 us |
| Process wall time, including artifacts and replay | 1,154.690 s |
| Wait4 peak RSS | 724,952 KiB |

One sender refuses sequence 31,430 at workload 523.834 seconds because its
wake exceeds the original 250,000 us lag bound. The run remains invalid.
All completed sends have their 15 expected receipts. Exact full-summary
artifact replay passes. Both executable hashes stay unchanged. This result
does not complete the original workload or establish a full process memory
bound. It shows that planned vector reservation alone does not remove
generator saturation.

The external 100 ms observer adds clock samples, task wait channels, and file
size and modification times to its process and host data. These observations
do not establish an allocator, lock, runtime, or host cause. No further attempt
runs in this session. Both failed histories remain authoritative and
[#1009](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/1009)
stays open. Registration, raw samples, all artifacts, and replay evidence
remain under local `progress/session-496/reserved/`.

### Session 497: seek directly to each recipient's arrival streams

Session 497 advances [#636](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/636).
The oracle previously scanned all remaining arrival streams for each recipient.
It now seeks to that recipient's first key in the existing ordered map and stops
at the next recipient. The lower bound includes empty sender names and epoch
zero. The oracle retains all malformed, stale, duplicate, and foreign-stream
evidence in its original order.

A synthetic complete-fanout probe runs the full oracle in 36 fresh processes.
Each workload has six baseline and six candidate trials. Trial order alternates
baseline/candidate, then candidate/baseline. All full summary JSON values match
exactly within each workload. The oracle removes owed streams during each run,
so this comparison includes the shrinking-map behavior.

| Peers | Sends per peer | Receipts | Baseline median (range), us | Candidate median (range), us |
| ---: | ---: | ---: | ---: | ---: |
| 16 | 100 | 24,000 | 60,308 (59,006–61,269) | 61,184 (57,985–66,969) |
| 64 | 5 | 20,160 | 107,813 (104,999–120,765) | 100,694.5 (95,571–104,057) |
| 128 | 2 | 32,512 | 416,915 (363,683–451,578) | 302,403.5 (264,111–336,645) |

The median oracle time is 27.5% lower for 128 peers. The 16-peer result overlaps
and shows no improvement. These are unoptimized test binaries on the shared
ARM64 host. Other session checks can run on this host. This measures oracle
work only. It establishes no server throughput, long-run memory bound, or repair
of historical generator saturation.

Build with `cargo test --test capacity_runner --no-run`. For each row, set
`CAPACITY_MEMORY_PROBE_PLAYERS` and `CAPACITY_MEMORY_PROBE_SENDS` to the table
values, then run the copied binary with:

```bash
/tmp/capacity497-candidate --exact generator_memory_profile_on_complete_fanout \
  --ignored --nocapture
```

The baseline is commit `2e1a01e73b311bc86c4629f7e0b8121415ccfa79` with only
the probe's peer-count selector added. The candidate uses recipient range lookup.
Both probes collect events in memory; neither runs the artifact-reader path.
Binary paths and SHA-256 values are:

- `/tmp/capacity497-baseline`:
  `52fccd5307c919ba0ddf85205c43ae8f17eee45ba2f825210cfc188a202cb469`.
- `/tmp/capacity497-candidate`:
  `23ecf2f8e90ffbf3a2c809ecf1fd9da23134665d2bef0d118ec6250e485eded5`.

All 36 raw outputs and `cohort.json` remain in local
`progress/session-497/capacity/`. The independent lookup control compares exact
keys, order, and stream identity against a full scan. It covers empty names,
prefix names, Unicode, epoch limits, absent recipients, and retained stale or
foreign streams after removals. Scoped strict clippy passes.

### Session 497: reject a replay reservation experiment

Session 497 also tests a new idea for [#775](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/775).
A temporary reader counts actual send and receipt rows in a first pass, then
reserves exact vector capacity before decoding them. It uses a small typed
record to skip other JSON fields. It does not reserve from the configured plan.
The shipped reader keeps its existing single pass because the experiment
reduces spare capacity without reducing measured process memory.

Six fresh processes replay the same 16-peer fixture with 5,000 sends per peer
and 1,200,000 receipts. Trial order is baseline, candidate, candidate, baseline,
baseline, candidate. Both binaries use the same recipient-range oracle and
profile code. Every full summary JSON value matches exactly.

| Metric, median of three trials | Single pass | Count then decode |
| --- | ---: | ---: |
| Retained event vector capacity, bytes | 142,606,336 | 81,920,000 |
| Collection time, us | 18,270,425 | 43,501,955 |
| Whole process wall time, seconds | 21.436 | 46.774 |
| Collected RSS, bytes | 93,478,912 | 93,339,648 |
| Wait4 peak RSS, KiB | 92,716 | 92,808 |

Reserved capacity falls 42.6%, but peak RSS does not improve. Median collection
time rises 138.1%. These are unoptimized test binaries on the shared ARM64 host.
Some builds overlap early trials, so the timings are descriptive. All three
candidate collection times exceed all three baseline times. This result does
not establish a physical memory benefit or a long-run memory bound. No two-pass
reader or specialized JSON prefix counter ships. The probe retains collection
time as a separate metric for future experiments.

The baseline binary SHA-256 is
`cb38138293fdc324cc312f7641d1b2c1033a9297c187d855410a7b4db9925d26`.
The rejected candidate binary SHA-256 is
`499e11c9154ad0f9ac037c32f604c55f3c8c5b0280775022b22a25f5b7fcf3b2`.
The fixture SHA-256 is
`7a44fdbb0dab88e2e32c075c941cebc9a98de91b535d308210ebb2f92dee1991`.
The binaries, six raw outputs, medians, measured reader function, and rejected
follow-up patch remain under local `progress/session-497/`. The follow-up adds
first-error ordering controls and a prefix shortcut; it is not the measured
candidate and is also discarded. The baseline reader remains unchanged.

### Session 498: exact lag percentiles with bounded temporary memory

New work advances [#636](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/636)
and [#775](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/775).
The oracle previously copied every completed send's lag into a vector and
sorted it. It now finds the exact nearest-rank p99 with a 256-bucket radix
selection over borrowed sends. At most eight byte passes follow the extrema
scan. Temporary bucket storage stays fixed as the workload grows. Maximum
lag, saturating subtraction, and nearest-rank semantics remain exact, including
zero samples and full-width `u64` stalls. The rank calculation also avoids
multiplying the sample count by 99.

The isolated unoptimized ARM64 probe uses one million raw send events. Six
baseline and six candidate fresh processes run per distribution, with paired
trial order reversed on alternate trials. No agent build or test overlaps this
36-process cohort. The host remains shared. Every maximum and p99 pair matches.

| Lag distribution | Sort median, us | Radix median, us | Sort peak RSS median, KiB | Radix peak RSS median, KiB |
| --- | ---: | ---: | ---: | ---: |
| Two values, 0 and 5 | 77,451.5 | 20,391 | 79,772 | 71,904 |
| Seeded values below one million, plus zero | 431,614 | 27,420 | 79,772 | 71,904 |
| Seeded full-width u64 values, plus zero | 447,660.5 | 53,108 | 79,772 | 71,900 |

For the middle distribution, median lag evaluation time falls 93.6% and child
peak RSS falls about 7.7 MiB. A separate quiet growth cohort uses three trials
per implementation and size. It retains the same generator and distribution.

| Samples | Sort median, us | Radix median, us | Sort peak RSS median, KiB | Radix peak RSS median, KiB |
| ---: | ---: | ---: | ---: | ---: |
| 100,000 | 32,394 | 2,096 | 16,540 | 15,712 |
| 4,000,000 | 1,917,849 | 104,704 | 290,716 | 259,292 |

No agent builds or tests overlap those 12 growth trials. The earlier growth
attempts overlapped a scoped build and remain separate in local artifacts.
All attempts are retained. The maximum and p99 match in every paired cohort.
An additional 18 fresh processes compare complete full-fanout oracle summaries:
2 peers with 5,000 sends each, 16 peers with 1,000, and 64 peers with 100.
All six full summary JSON values match within each workload. Both implementations
include the same new send-plan validation; the comparison isolates lag selection.
It is not a comparison of all session changes against main.

Build the capacity test target and run the ignored
`oracle::coverage_tests::generator_lag_statistics_profile` test in a fresh
process. `CAPACITY_LAG_PROBE_COUNT` selects 1 through 4,000,000 samples;
`CAPACITY_LAG_PROBE_DISTRIBUTION` selects 0, 3, or 4 for the table rows.
The baseline replaces only `generator_lag_stats` with the previous collect,
sort, and exact-rank calculation. Binary SHA-256 values are:

- Baseline `/tmp/capacity498-sort`:
  `fbcc778d4c96c0661903c16ad169e8e3ab7ef7af05f132c07eab85785bcaee15`.
- Candidate `/tmp/capacity498-radix`:
  `380a6e018ee2d63297f76114f9cef9f925b86f192f51af330e58a6202e258413`.

Raw outputs, child `wait4` peak RSS, full summaries, cohort JSON, and source
snapshots remain under local `progress/session-498/`. Later controls add explicit
u64 extrema and common-prefix values; the measured selection function is
unchanged. The companion F119 finding in the production correctness audit
records the new send-plan and incarnation repairs.

These are generator validation measurements, not server throughput or a full
long-cell memory bound. Event retention and other validation structures still
grow with the workload. The original ten-minute offered workload, exact delivery
checks, and 250 ms generator bound remain required. #775 and #1009 stay open.

### Shared gap identity storage (session 499, #775)

Lossy cells still retained two owned names for every omission. The live gap
collector now clones the existing shared recipient and registry sender names.
Replay uses the same name pool as sends and receipts. A gap row shrinks from
72 to 40 bytes on this ARM64 host. The JSON fields, malformed ranges, unknown
names, duplicates, and arrival order remain exact. Live and replay tests verify
that gap names share their send or receipt identity storage.

The isolated debug probe retains exact synthetic gap vectors in fresh child
processes. The old representation uses `String`; the candidate uses shared
names. Both vectors have the same count and field values. Retained process RSS
includes the executable and allocator overhead. It does not measure oracle
scratch or the rest of a live capacity run.

| Gap records | Old retained RSS (bytes) | Shared retained RSS (bytes) |
| --- | ---: | ---: |
| 10,000 | 7,864,320 | 7,098,368 |
| 100,000 | 23,117,824 | 10,690,560 |
| 1,000,000 | 142,499,840 | 46,698,496 |

The one-million-row child retains about 67% less RSS. Raw measurements remain
in local `progress/session-499/gap-memory-debug.log`. Reproduce with
`CAPACITY_GAP_PROBE_EVENTS` and optionally `CAPACITY_GAP_PROBE_STRING_NAMES=1`
when running ignored `records::tests::generator_gap_memory_profile` in a fresh
capacity-runner test process. Exact gap/replay controls and the real lossy
pressure control pass in all-feature Nextest
`28da1fdc-6a95-4681-b48d-1d4be875a145`. Independent adversarial review has no
open finding.
The full ten-minute cell, historical generator stalls, and the complete
workload memory bound remain unproved. This result does not close #775 or
establish a server capacity point.

### Count JSON bytes without a temporary payload (session 500, #775)

The runner serialized each received JSON application value into a new byte
vector only to count its bytes. It also allocated temporary JSON for sender
metadata and envelope sizing. These paths now use the same canonical serializer
with a checked byte-counting writer. Actual outgoing frame serialization stays
in place. Exact application and frame lengths, escaped strings, nested values,
Unicode, noncanonical wire whitespace, and serializer errors remain covered.

A standalone allocation probe compares the previous `serde_json::to_vec` length
with the current counting helper. Fixture construction occurs before each
`stats_alloc` region. Both results must match, and the counting path must have
zero allocations or reallocations. The probe uses Rust 1.94.0 on ARM64 Linux,
`rustc -O`, and the same debug dependency artifacts for both paths. These are
allocation counts, not optimized runtime timings.

| Canonical application bytes | Previous allocations | Previous reallocations | Previous allocated bytes | Counting allocated bytes |
| ---: | ---: | ---: | ---: | ---: |
| 145 | 1 | 1 | 256 | 0 |
| 1,073 | 1 | 2 | 2,118 | 0 |
| 16,433 | 1 | 2 | 32,838 | 0 |
| 65,585 | 1 | 2 | 131,142 | 0 |
| 524,337 | 1 | 2 | 1,048,646 | 0 |

The counting path records zero allocation and reallocation operations in every
cohort. To repeat the comparison, construct one ledger-shaped JSON value outside
the measured region, count `serde_json::to_vec(&value).len()` in one region, and
call `runner::json_byte_count` in another. Local probe source, compiler command,
and raw output remain under `progress/session-500/capacity-json-count-probe*`.
Independent review confirms the probe isolates this helper and preserves byte
semantics. This removes the transient sizing buffer; the parsed value, actual
wire frames, retained records, and other oracle state still consume memory.
The full long-workload memory bound and historical stalls remain unproved.

### Average timing query cost (session 500, #636)

`ResponseTimeTracker::get_average` previously built a full latency summary and
then discarded its percentiles and range. It now computes only the same nonempty
histogram mean. The public Rust library method preserves missing, empty, and
unavailable histogram results, zero samples, clamping, and exact average values.
There are no in-tree production callers of this getter. This change does not
accelerate `ServerMetrics::snapshot`, dashboard refresh, or relay delivery.

The release comparison uses identical benchmark fixtures and actual exported
old/new getter methods. Only the getter implementation differs between the
binaries. Each cohort records 5,000 samples before measurement. Five alternating
A/B pairs run on CPU 0 with Criterion, 0.5 seconds of warm-up, one second of
measurement, and 40 samples. Medians of times and paired decreases are computed
separately. All five pairs show a lower getter cost in all three cohorts.

| Recorded range | Old median, us | New median, us | Median paired decrease |
| --- | ---: | ---: | ---: |
| 0–4,999 us | 13.755 | 10.477 | 18.85% |
| 0–499,900 us | 25.606 | 15.167 | 38.61% |
| 0–299,940,000 us | 41.296 | 21.519 | 47.70% |

The host remains shared. Unchanged full-summary controls vary: the combined
wide control has a median 10.94% increase, while an isolated five-pair repeat
has a median 5.30% decrease and two large increases. An isolated narrow full
summary has a median 5.03% increase. These observations do not establish strict
performance equivalence or a consistent cause for secondary timing changes.
They limit these results to observed getter savings; no server capacity or
throughput conclusion follows. Full-summary production code stays unchanged.

A prior candidate used the histogram's bulk percentile iterator. Longer pinned
comparisons did not establish a qualifying benefit, so that change was removed.
All initial, pinned, longer, exact-source, and partial attempts remain in local
`progress/session-500/performance/`, alongside the accepted getter comparison,
control results, source snapshots, commands, and binary hashes.

Rebuild with `cargo bench --locked --bench response_time_tracker --no-run`.
Run each saved binary with filter `response_time_tracker_average`, `--bench`,
`--noplot`, `--warm-up-time 0.5`, `--measurement-time 1`, and `--sample-size 40`.
The benchmark retains the old full-summary expression as a separate control.
The differential test compares exact getter results with that expression across
histogram states, precisions, and distributions. Broader #636 work remains open.

### Dashboard database allocation cost (session 501, #636)

Room-count and per-game percentile queries cloned each room's game name before
looking up its group. The queries now borrow names during aggregation and copy
only each distinct name into their owned results. Percentile queries also release
the room read guard after collecting counts, before sorting or building summaries.
The output fields, ranks, and empty-database behavior stay the same.

The database control in `relay_allocations` counts allocations around the actual public
`GameDatabase` methods. Fixture creation stays outside each measured region.
It uses four distinct names, including Unicode, at two room counts. The baseline
fails the retained repeated-name allocation ceilings. The candidate passes.

| Rooms | Query | Old allocations | New allocations | Old bytes | New bytes |
| ---: | --- | ---: | ---: | ---: | ---: |
| 16 | Room counts | 19 | 7 | 684 | 564 |
| 1,024 | Room counts | 1,027 | 7 | 10,764 | 564 |
| 16 | Per-game percentiles | 57 | 44 | 3,636 | 3,216 |
| 1,024 | Per-game percentiles | 1,065 | 44 | 21,780 | 11,280 |

Run `cargo bench --bench relay_allocations --features allocation-tracking`.
The local measurements use `--profile dev`; the hosted Linux allocation gate
runs the release benchmark. The candidate count query has zero reallocations.
The percentile query has four at 16 rooms and 28 at 1,024 rooms because its
necessary count vectors grow from one element. The baseline has zero and 24,
respectively. The control bounds allocation and reallocation calls for these
fixed game cohorts; it does not claim constant bytes or zero reallocation.
An earlier borrowed-map candidate added a second table and conversion vector.
Review replaced it with borrowed lookup in one owned table, which removes
that temporary storage. Both candidate measurements remain in local progress notes.
No server throughput or contention improvement is measured here. Exact-output
tests cover empty, mixed-game, Unicode, zero-player, and all six percentile keys.

### Stream oracle gap coverage (session 501, #775)

The oracle retained one pointer per raw gap report in a second stream index.
It now merges each validated gap into compact coverage as it reads the raw
records. Per-stream totals and first violations preserve summary order.
A separate gap-state map avoids adding state to reliable receipt-only streams.
Raw gap records remain unchanged for artifact export and replay.

The ignored `oracle::coverage_tests::generator_all_gap_oracle_memory_profile`
probe builds two exact all-gap streams in a fresh process. Set
`CAPACITY_GAP_ORACLE_PROBE_SENDS` to half the desired report count. Baseline and
candidate use the same records and exact summary assertions.

| Gap reports | Old peak RSS, KiB | New peak RSS, KiB | Decrease, KiB |
| ---: | ---: | ---: | ---: |
| 200,000 | 33,872 | 31,716 | 2,156 |
| 1,000,000 | 120,080 | 112,864 | 7,216 |
| 2,000,000 | 229,772 | 214,508 | 15,264 |

The growing saving matches removal of roughly eight bytes per report. At two
million reports, oracle elapsed time is 2.405 seconds before and 2.762 seconds
after, under concurrent build load. This does not establish a CPU improvement.
The diagnostic-order regression covers immediate versus deferred violations,
roster order, gap-only streams, receipt overlap, and artifact replay. Focused
checks also retain real lossy delivery and replay controls. Independent review
found no correctness issues.

Raw event memory still grows with offered work. These synthetic measurements
do not prove the planned ten-minute C3 workload, a full memory bound, or the
cause of historical generator stalls. Keep #775, #795, and #1009 open.

### Production JSON sizing allocations (session 502, #636)

The production `canonical_json_len` helper serialized JSON into a temporary
vector and discarded it after measuring its length. The replacement runs the
same serializer through a checked byte counter. Gameplay payloads, opaque
signaling values, and peer metadata retain the same byte sizes, limits, and
serialization-error result. This changes no wire schema or client API.

The retained `relay_allocations` control calls the actual production helper
through the existing allocation-tracking feature. Fixture creation stays
outside each measured region. The isolated comparison also uses exact source
extractions of the old and new helpers, with optimized serde_json 1.0.154,
Rust 1.94.0, and matching default serializer features on ARM64.

| Payload string bytes | Old allocated bytes per call | New allocated bytes per call |
| ---: | ---: | ---: |
| 96 | 256 | 0 |
| 1,024 | 2,072 | 0 |
| 16,384 | 32,792 | 0 |
| 65,536 | 131,096 | 0 |

Every old call makes one allocation and one or two reallocations. Every new
call makes zero allocations and reallocations. CPU measurements use a separate
uninstrumented driver: five fresh process pairs alternate old/new execution
order on CPU 0, with 100,000 calls per cohort. Timings remain mixed on this
shared host. The 16 KiB cohort has two slower pairs and a 0.51% increase in
its separately computed candidate median. Earlier instrumented timings can
inflate allocation costs and are retained only as exploratory evidence.
The allocation reduction is the primary result; these samples establish no
universal CPU speedup or server throughput improvement.
Reproduce the allocation gate with
`cargo bench --locked --bench relay_allocations --features allocation-tracking`.
Exact source snapshots, optimized probe source, raw process results, commands,
and initial attempts remain in local `progress/session-502/runtime/`.
Differential controls cover Unicode, escaping, scalars, nested and large values,
Direct and custom metadata, invalid map keys, and partial serializer failures.
Existing exact-limit and over-limit consumer controls retain accepted and
rejected gameplay, signaling, and metadata behavior. External Rust, .NET, and
Godot clients consume identical wire values and require no migration.

### Compact recipient latency histograms (session 502, #775)

The capacity summary retained a u64 HDR counter for every latency bucket of
every measured recipient. It now uses u32 counters when the largest complete
raw-arrival count at one roster peer fits u32. The existing arrival walk sums
all streams before validation exclusions, including duplicate, opaque,
unknown-sender, invalid-epoch, and misrouted records. This adds one scalar bound
and no event scan or map. Every per-peer bucket is bounded by that count.
Larger per-peer evidence retains u64 counters. The aggregate always uses u64.

The bound is per recipient, so it also applies when total fan-out exceeds
u32::MAX. The planned 999-room, 16-player, 60-send/s, 720-second shape owes
648,000 deliveries per recipient, despite its 10,357,632,000 total deliveries.
This is a bound calculation, not an execution of that workload.

The ignored `generator_recipient_latency_memory_profile` control constructs
1,000, 4,000, and 16,000 recipient accumulators in separate fresh processes.
Each records the same 4,096 samples from zero to 1,027,845 microseconds.
Wide and compact modes share one executable and preserve exact sample totals,
maxima, and percentile checksums. These are isolated histogram measurements;
raw event retention, socket load, and the full summary are outside this probe.

| Recipients | Old bucket bytes | New bucket bytes |
| ---: | ---: | ---: |
| 1,000 | 90,112,000 | 45,056,000 |
| 4,000 | 360,448,000 | 180,224,000 |
| 16,000 | 1,441,792,000 | 720,896,000 |

Reproduce with the capacity-runner test executable, `--ignored --exact
oracle::coverage_tests::generator_recipient_latency_memory_profile --nocapture`,
`CAPACITY_LATENCY_PROBE_PEERS`, and `CAPACITY_LATENCY_PROBE_COMPACT=0` or `1`.
Three fresh trials per width alternate in wide/compact/compact/wide/wide/compact
order. Median peak RSS falls from 106,812 to 59,544 KiB at 1,000 peers,
397,640 to 210,456 KiB at 4,000 peers, and 1,557,192 to 811,928 KiB at
16,000 peers. Raw attempts, script, executable hash, and process resource
measurements remain in local `progress/session-502/hdr-memory/`. Concurrent
builds limit CPU and whole-process memory comparisons; bucket byte counts
are exact for this cohort.

Differential controls compare compact and wide latency summaries and complete
verdicts, preserve raw records, and replay exported artifacts. They cover
empty and malformed histories, unmatched and duplicate sends, invalid arrivals,
per-peer tails, u32::MAX counts, and the wide fallback beyond that boundary.
The standalone runner changes no server message or external client API.
Rust, .NET, and Godot need no migration. Raw record memory still grows with
workload. The full ten-minute memory proof and historical stalls remain open.

### Send-sort memory after collection (session 505, #775, #636)

`EventLog::take_records` previously stable-sorted 64-byte send records.
It now groups their original positions by sender, sorts sequence numbers
only within disordered groups, and moves the records through permutation
cycles. Ordered sender streams need one index per send plus sender ranges.
Small inputs use the original sort. The grouping walk also falls back to
the original sort when sender count exceeds `max(16, sends / 16)`, dropping
its map before sorting. Disordered groups can need stable-sort scratch.
No universal allocator-size or peak-RSS bound is claimed.

The ignored `records::tests::generator_send_sort_memory_profile` control
compares both paths in the same executable. Each process creates the same
interleaved streams from 256 senders. Three fresh trials alternate execution
order per path and size. Final optimized measurements run without local
build or browser-test overlap on the shared ARM64 Linux host.

| Sends | Old peak RSS (KiB) | New peak RSS (KiB) | Old sort (µs) | New sort (µs) |
| ---: | ---: | ---: | ---: | ---: |
| 100,000 | 17,728 | 11,364 | 15,112 | 17,823 |
| 1,000,000 | 98,880 | 74,600 | 150,951 | 297,044 |
| 4,000,000 | 380,208 | 286,272 | 824,109 | 1,625,551 |

These are medians. At one and four million sends, peak RSS falls about 25%,
while post-run sorting takes about twice as long. This is a memory tradeoff,
not a server throughput or relay-latency improvement. The change cannot
explain the in-run stalls in #1009 or #795. Retained records still grow with
workload. This isolated probe does not qualify the full ten-minute cell.

This cohort uses the [initial session commit](https://github.com/Ambiguous-Interactive/signal-fish-server/commit/e14895832677286d51cfd0bf7295eff5b1ca64f7)
with Tokio 1.54.0. The synchronous sort does not start the async runtime.
The later 1.54.1 patch is validated separately.

Reproduce with the release capacity-runner executable and `--ignored --exact
records::tests::generator_send_sort_memory_profile --nocapture`, setting
`CAPACITY_SORT_PROBE_SENDS` and `CAPACITY_SORT_PROBE_COMPACT=0` or `1`.
Raw attempts, superseded experiments, commands, and final binary hashes
remain in local `progress/capacity-sort/`.

Differential controls compare all serialized fields with the original stable
sort across 4,096 duplicate and Unicode histories. They also cover sorted
input, zero and small inputs, high sender counts, duplicate evidence through
the real collector, unchanged receipt order, JSONL round-trip, and a second
empty drain. The runner changes no server behavior or external client API.

### Summary-write memory after collection (session 506, #775, #636)

The capacity runner now writes pretty JSON through a buffered file writer.
It no longer retains the complete encoded summary beside the raw records
and per-recipient outcomes. The same helper writes the manifest and optional
receipt-timing sidecar. It reports serialization, write, and final-flush errors.
Successful artifact bytes and replay inputs stay the same. Writes are
non-atomic. A serialization, write, or flush failure can leave a partial file
and fails the run; that file is not successful evidence.

The ignored `artifacts::tests::generator_summary_write_memory_profile`
control compares the former output vector with the streaming writer in one
executable. Its synthetic summary has 16 peers per room and 15 sender counters
per peer. Each sender counter holds 43,200 deliveries. This matches the
recipient-counter shape of the 720-second, 60-send/s capacity plan.
The fixture expands a small oracle summary; it does not execute or validate
that long workload. Raw records, sockets, and oracle peak memory are outside
this probe.

Three fresh trials per path alternate old/new/new/old/old/new for each size.
The release executable is the same for both paths. Final trials run without
local build, browser, or gameplay-test overlap on the shared ARM64 host.
A small native launcher reads each child's `wait4` resource usage. This avoids
inheriting a Python launcher's larger peak-RSS floor.

| Recipients | Summary bytes | Old peak RSS (KiB) | New peak RSS (KiB) | Old write (µs) | New write (µs) |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1,024 | 791,937 | 8,452 | 8,064 | 2,344 | 3,054 |
| 4,096 | 3,212,097 | 16,124 | 13,696 | 8,413 | 7,675 |
| 15,984 | 12,615,505 | 47,620 | 35,460 | 29,978 | 28,905 |

These are medians. At 15,984 peers, peak RSS falls by 12,160 KiB, about 26%.
Small-cohort RSS differences and write times remain sensitive to process and
host noise. This is a post-run artifact-memory improvement, not a relay-latency
or server-throughput result. Retained event memory still grows with workload.
The full ten-minute memory proof and historical stalls remain open.

Reproduce with the release capacity-runner executable and `--ignored --exact
artifacts::tests::generator_summary_write_memory_profile --nocapture`, setting
`CAPACITY_SUMMARY_PROBE_ROOMS` and `CAPACITY_SUMMARY_PROBE_STREAMING=0` or `1`.
All six processes per size produce the same artifact length and SHA-256.
Raw rows, native launcher, script, executable hash, and the invalidated
overlapping cohort remain in local `progress/session-506/summary-memory/`.

Regression controls preserve exact pretty-JSON bytes, including escaped and
Unicode strings, nested values, scalar bounds, and output larger than the
writer buffer. They cover file creation, serialization, buffered-write, and
final-flush failures. The live small reliable cell still replays to the exact
summary. The runner changes no server message or external client API.

### Root-cgroup memory samples (session 506, #1009)

The sampler previously reported unavailable memory for a unified cgroup at
`0::/`, even when `/sys/fs/cgroup/memory.current` was readable. It rejected
the empty relative path after removing the leading slash. The sampler now
reads the mount-root file for this path and keeps nested cgroup reads.
Only unified-hierarchy entries select this path. Missing, malformed, and
unreadable values remain unavailable. Legacy hierarchy behavior stays the same.

Fixture controls cover root, nested, hybrid, malformed, zero, and unavailable
values. The unchanged helper failed the root fixture with `None` instead of
`Some(123456)` before the repair. A live Linux control checks the calling
process when its unified cgroup file is readable. The repaired sampler
recorded 23,571,091,456 bytes on this host. This is shared cgroup usage,
not either process's RSS or an exclusive footprint. The sampler uses the
conventional v2 mount; it does not add v1 or nonstandard-mount support.
This repairs missing resource evidence. It does not identify the cause of
the stalls in #1009 or qualify a capacity limit.

### Sampler phase boundaries (session 507, #1009)

New interval samples include optional `timing` evidence on the workload's
monotonic clock. The fields record the planned slot, task wake, completed HTTP
headers, completed body, completed scrape processing, and completed process
resource reads. Subtract adjacent boundaries to locate observed delay. These
are elapsed task observations; they include descheduling and do not measure
pure socket wait, server CPU, or mutex contention. The body boundary includes
text decoding. The scrape boundary includes status validation, counter parsing,
and counter serialization. Resource reads remain sequential.

Failed scrapes keep each reached boundary. An incomplete body has a header
boundary and no completed-body boundary. Request failure has neither. Resource
sampling still runs after scrape failure. Old interval files omit `timing` and
remain readable. The delivery records, exact replay, offered traffic, sampler
schedule, and 250 ms lag bound stay unchanged. Bounded invalid-run diagnostics
include the same numeric boundaries beside their existing gap context.

A real HTTP fixture delays headers and body separately and checks the recorded
boundaries, counter content, and interval-file round trip. Error controls cover
an HTTP rejection, a truncated body, and invalid HTTP. These controls qualify
the evidence path; they do not identify the historical generator-stall cause
or establish an instrumentation overhead bound for the full long workload.

### Cgroup CPU evidence (session 508, #1009)

Interval samples and failure diagnostics now retain separate server and
generator `cgroup_cpu` records. Each record names its unified cgroup path and
records cumulative `usage_usec`, `nr_periods`, `nr_throttled`, and
`throttled_usec` from `cpu.stat`. Bandwidth counters remain null when absent.
Old interval files remain readable. Missing processes, unsupported hosts,
unreadable files, and malformed known counters produce no CPU record.

The [kernel contract](https://docs.kernel.org/admin-guide/cgroup-v2.html#cpu)
defines usage for the group and its descendants. Bandwidth counters describe
that group's own limit. They exclude throttling inherited from ancestors.
These are group counters, not process counters. A shared group includes other
work. Compare cumulative samples only within the same group lifetime and
mount namespace. Zero throttling does not exclude host scheduling pauses,
ancestor limits, socket waits, or allocator stalls.

The sampler uses the conventional `/sys/fs/cgroup` mount. Its existing resource
completion boundary includes these reads. Fixture controls cover root and
nested groups, disabled bandwidth accounting, zero values, unknown counters,
missing files, invalid numbers, duplicates, and old artifact round trips.
The live sampler control verifies resource and failure-report wiring.
This extends the evidence available for a future fixed-workload investigation;
it does not explain the historical stall or qualify the full long cell.

### Shared unchanged-room oracle views (session 507, #775, #636)

The oracle previously retained a separate room-membership and initial-epoch
tree for every recipient. Rooms without recorded churn now share one immutable
view. A room with any recorded churn keeps its exact per-seat event path.
Membership grouping also removes the full-roster scan from each seat's setup.
Raw sends, receipts, gaps, and artifact formats remain unchanged.

An isolated probe builds 1,000 rooms with 64 peers each and no raw events.
Three fresh processes per path alternate before/after using fixed default-test
executables. These are debug-build view-construction costs, not release server
results. The final six processes ran from 03:23:35 to 03:24:51 UTC without local
compilation. A 100 ms process monitor recorded no active compiler samples;
paused ASAN compiler processes stayed stopped. Each process records its UTC
start/end, retained RSS, and its own `wait4` peak RSS.

| Metric | Before median | After median |
| --- | ---: | ---: |
| Retained process RSS | 751,276,032 bytes | 34,349,056 bytes |
| Peak process RSS | 733,612 KiB | 33,320 KiB |
| View construction | 23,477,341 µs | 257,330 µs |

Retained process RSS fell by 95.4% in this fixture. It includes the process and
roster baseline. The probe measures this view cost only. It does not bound total
oracle memory, raw-event retention, or the full ten-minute capacity workload.
An earlier cohort overlapped local work and was excluded. A separate provenance
command also triggered the process monitor; that trial was excluded.

The deterministic regression compares shared views with forced per-seat
construction. It covers mixed changed/unchanged rooms, snapshot floors, closed
epochs, unresolved identities, Unicode names, and empty rosters. The oracle-only
suite passes 22 tests. Fifteen selected negative and artifact-replay controls
also pass. A complete 16-peer fixture with 100 sends per peer retains all 24,000
receipts and produces identical canonical summary JSON before and after.

Reproduce the current view probe with the capacity-runner test executable,
`--ignored --exact oracle::coverage_tests::generator_churn_view_memory_profile
--nocapture`, and `CAPACITY_VIEW_PROBE_ROOMS=1000
CAPACITY_VIEW_PROBE_PLAYERS=64`. Fixed executable hashes, source/probe copies,
raw trials, excluded cohorts, process snapshots, and exact summary outputs are
saved locally in `progress/session-507-capacity-memory/`.

### Shared summary sender names (session 508, #775, #636)

The oracle summary now shares each sender name across recipient count maps.
Each map owns a shared name handle, so the summary can outlive its raw records.
Names, counts, map order, and artifact JSON stay unchanged.

An isolated debug-build probe constructs the same count-map types with owned
strings and shared names. It uses 250 rooms with 64 peers each, or 1,008,000
map entries. Three fresh processes per path use one fixed executable and
alternate paths. Process lists before and after each run show no active Rust
builds. The probe reads its own RSS before writing JSON with a bounded writer.

| Metric | Owned strings median | Shared names median |
| --- | ---: | ---: |
| Retained process RSS | 86,724,608 bytes | 35,143,680 bytes |
| Name handle size | 24 bytes | 8 bytes |

Retained RSS falls by 59.5% in this fixture. All six outputs have 21,702,982
bytes and the same SHA-256 hash. This measures retained summary count maps.
It does not bound raw-event memory, whole-oracle peak memory, or server capacity.
It does not qualify the full ten-minute workload.

The regression checks shared storage, string-key lookup and order, empty and
Unicode names, common prefixes, empty rosters, record ownership, JSON round
trips, and exact artifact replay. The focused regression and the 23-test
oracle suite pass.

Reproduce with the capacity-runner test executable and
`--ignored --exact oracle::coverage_tests::generator_summary_sender_names_memory_profile
--nocapture`. Set `CAPACITY_SUMMARY_NAMES_ROOMS=250`. Set
`CAPACITY_SUMMARY_NAMES_STRINGS=1` for the owned-string path; omit it for shared
names. Fixed executable identity and all six raw trials are saved locally in
`progress/session-508/summary-names/`.

### Generator thread scheduling samples (session 509, #1009)

Linux intervals now retain `generator_scheduling` within the existing resource
timing boundary. Each thread record names its TID, start-time ticks, kernel
state, name, wait channel, and raw `schedstat` counters. The counters record
CPU runtime, runqueue wait in nanoseconds, and timeslices, per the
[kernel contract](https://docs.kernel.org/scheduler/sched-stats.html#proc-pid-schedstat).
Compare TID and start-time ticks together across samples. Threads can exit
between reads; unreadable fields remain null. Compare counters only when both
start-time values are known. The snapshot is not atomic.

The kernel's `sched_schedstats` switch is true, false, or unknown when absent.
Zero wait counters cannot exclude starvation when collection is off or unknown.
Kernel thread states and wait channels describe the read instant. They do not
identify the state of each Tokio task or prove the cause of an earlier stall.
HTTP scrape failures retain these records in intervals and bounded failure
evidence. Old artifacts and non-Linux hosts retain null.

Fixture controls cover disabled and missing switches, zero and malformed
counters, missing thread files, and start-time parsing. A live nonleader-thread
control took 1.952111 ms for 20 snapshots on this host. This small-process cost
does not bound full-workload overhead. Offered work and lag bounds stay unchanged.

### Smaller recipient counters (session 509, #775 and #636)

Recipient histograms now select u8, u16, u32, or u64 counters from the same
complete raw-arrival bound. The inclusive limits are 255, 65,535, and
4,294,967,295 arrivals per recipient. The aggregate retains u64 counters.
Duplicate, self-echo, and opaque arrivals remain in the bound before delivery
validation. Hot-bucket controls compare exact wide-counter summaries on both
sides of the u8 and u16 limits. The existing replay checks remain unchanged.

A fresh-process probe with 1,000 recipients and 4,096 samples per recipient
uses 45,056,000 bucket bytes with u32 and 22,528,000 with u16, a 50% reduction.
The two runs retain the same percentile checksum, 2,512,893,000. RSS falls from
60,321,792 to 35,991,552 bytes in these samples. This isolated histogram probe
does not measure whole-run memory or capacity. The full ten-minute cell has
more than 65,535 receipts per recipient and retains u32 counters.

Use the existing ignored `generator_recipient_latency_memory_profile` probe
with `CAPACITY_LATENCY_PROBE_PEERS=1000` and
`CAPACITY_LATENCY_PROBE_COUNTER_BYTES=4` or `2`. The earlier COMPACT setting
still selects u32 or u64. Raw process logs remain in local
`progress/session-509/latency-{4,2}-byte-counters.log`.

### Typed sender registry keys (session 511, #775 and #636)

The live generator now retains typed player UUIDs in its sender registry.
Receipt and gap lookups no longer format a UUID into a new string while
holding the shared registry lock. The completed registry still writes the
same string keys to artifacts. Old and new connection IDs retain their
separate incarnation values, even when both IDs name the same sender.

An isolated allocation probe compares 1,200,000 lookups across 1,000 player
IDs with the same mutex, ordered map, and shared name values. Three fresh
processes per path alternate in old/new/new/old/old/new order. Each old path
allocates 1,200,000 strings, or 43,200,000 bytes. Each typed path allocates
zero lookup bytes. All six checksums equal 7,454,400. Setup and map storage
are outside the measured boundary. This measures lookup allocations only;
it does not establish server capacity, full-run memory, or the cause of an
earlier generator stall. The workload schedule and lag bound stay unchanged.

The focused controls preserve receipt and gap incarnation mapping, canonical
byte accounting, unknown-player rejection, and shared sender names. Real
reliable and reconnect cells still replay their complete summaries exactly.
Raw probe source and six results are retained locally in
`progress/session-511/registry-lookups/`.

### Sender payload byte admission — session 512

Issue [#775](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/775)
now has a separate byte admission limit. Record counts alone admitted four
scheduled sends with 17,179,869,180 application bytes across four senders.
The runner reached networking instead of refusing this workload in the red
control. It now checks `rooms * players_per_room * payload_bytes` with checked
arithmetic before plans, output files, or connections.

`sender_payload_budget_bytes` defaults to 67,108,864 bytes (64 MiB). Set
`CAPACITY_RUNNER_SENDER_PAYLOAD_BUDGET_BYTES` to a positive integer to select a
budget for a provisioned host. The runner refuses excess work and prints the
required bytes and selected budget. It never trims a payload or sender count.
The sum covers one configured application payload per sender. It excludes
serialization copies, socket queues, server buffers, records, and validation
state. It is not an RSS limit. Retained and unexpected event bounds remain
open in #775.

The 999-room, 16-player, 96-byte shape requires 1,534,464 payload bytes and fits
this byte limit. Its record cost still exceeds the independent default record
limit. Exact boundaries, zero, arithmetic overflow, environment parsing, old
manifest bytes, and pre-network refusal are covered. Eight encoding, class,
and size cells retain exact live/replay results and explicit custom budget
values in their manifests. This does not establish a new server capacity or
explain a historical generator stall.

### Bounded binary identity reads — session 513

Startup provenance for #775 reads the server binary through an 8 KiB buffer.
The former path allocated the entire binary before hashing it. The digest and
recorded byte count still describe the bytes read, including empty files and
short reads. Interrupted reads retry; partial read failures remain errors.
The run schedule, retained events, and replay contract do not change.

Fresh-process probes compare the same fixed files with both implementations.
Linux child `ru_maxrss` records peak RSS, including temporary buffers freed
before the probe's final sample:

| Input bytes | Previous peak KiB | Bounded-read peak KiB |
| ---: | ---: | ---: |
| 1,048,576 | 10,864 | 10,300 |
| 16,777,216 | 26,288 | 10,300 |
| 51,597,736 | 60,336 | 10,300 |

Each pair returns the same digest and byte count. The largest input is a fixed
copy of the debug server, digest
`86e7f56553b8717f8b127f515a939f3f9de11d76fd5d7ab3330092735eeba257`.
The two smaller inputs contain zero bytes. Run the ignored
`diagnostics::tests::generator_binary_digest_memory_profile` control with
`CAPACITY_DIGEST_PROBE_FILE` and collect child peak RSS in a fresh process.
Raw paired logs and the launcher remain in local `progress/session-513/`.

This removes a startup allocation toward #775 and #636. It does not establish
full-run RSS bounds, bound unexpected event retention, or identify a past
Linux or macOS generator stall. Those issue requirements remain open.

### Borrowed churn-view names — session 514, #775 and #636

The oracle now borrows roster names in its recipient, adopted-epoch,
closed-epoch, and snapshot-floor maps. It no longer copies each spelling into
these internal maps or formats temporary names for stream lookups. Views stay
within summarization, while the immutable roster remains alive. Summary names
still own their storage. Raw records, arrival order, and artifact JSON stay the
same.

A synthetic debug-build probe uses 20 rooms with 64 peers each. Every peer has
one recorded rejoin at the same instant with an empty snapshot. It constructs
1,280 separate recipient views, including closed epochs and derived floors.
The unchanged default probe still measures rooms without churn. Three fresh
processes per path alternate before/after using fixed executables. The final
six processes ran from 00:33:08 to 00:33:19 UTC on 23 October 2026. Process lists
before each run contain no Rust compiler or build process. An earlier cohort
that overlapped compilation was excluded.

| Metric | Owned names median | Borrowed names median |
| --- | ---: | ---: |
| Retained process RSS | 44,789,760 bytes | 33,722,368 bytes |
| Peak process RSS | 43,672 KiB | 33,148 KiB |

Retained process RSS falls by 24.7% in this fixture. These numbers include the
process, roster, and raw churn baseline. They measure synthetic oracle views,
not whole-run memory or server capacity. They do not bound unexpected event
retention or qualify the full ten-minute workload. Those requirements remain
open in #775.

The new storage regression failed before the repair because the viewer name
was copied. It now checks roster-backed keys, Unicode names, registered
snapshot floors, and closed epochs. All 28 oracle controls pass, including
unknown identities, tied and shuffled churn, duplicate and arrival-order
violations, and exact artifact replay.

Reproduce with the capacity-runner test executable and `--ignored --exact
oracle::coverage_tests::generator_churn_view_memory_profile --nocapture`.
Set `CAPACITY_VIEW_PROBE_ROOMS=20`, `CAPACITY_VIEW_PROBE_PLAYERS=64`, and
`CAPACITY_VIEW_PROBE_CHURN=1`. Fixed executable hashes, source copies, paired
logs, child `wait4` peak RSS, and excluded trials remain local in
`progress/session-514-capacity-views/`.

### Stop runs when unexpected evidence exceeds retention limits

The live collector now bounds receive and control event retention for #775.
Its shared event limit is the planned recipient-delivery count plus 1,024
records and 128 records per peer. Receipts, gap reports, unsupported-format
notices, disconnects, churn actions, join failures, and retained faults share
that limit. Deduplicated faults consume no new record. Completed sends remain
in their separate, finite planned-send allocation.

The collector also limits serialized control evidence to 16 MiB. This covers
faults, notices, disconnects, churn actions, and join failures. Receipts and
gaps use fixed-size records and share names from the registered roster. The
collector retains the complete first event that crosses either limit. The
byte limit therefore permits one additional decoded frame. This is a bound
on retained evidence growth, not a process RSS limit. It excludes socket
buffers, the currently decoded frame, allocator overhead, the sender registry,
and oracle scratch space.

A crossing event wakes the runner. The runner cancels and joins all peer
tasks before taking the evidence snapshot. The current frame handler also
stops after recording its evidence. The artifact keeps the full declared
workload, every completed send, the retained receive prefix, and a
`generator_record_budget_exceeded` reason. This reason records both limits,
retained counts, the first crossing event kind, and the count of later record
attempts that could not be retained. The first crossing event is the final
retained nonterminal event of its kind. A reserve failure also stops collection and
records the allocation error and unretained attempt. Missing, duplicate,
ordering, misroute, and gap checks still evaluate the exact retained prefix.
A partial run cannot pass. Replaying these artifacts yields the same verdict.

Record vectors use fallible, exact reservations capped at the remaining
allowance. A full 100,000-receipt allocation grows to 101,281 slots on its
first excess receipt, instead of doubling. The fault vector keeps one spare
slot for the terminal reason.

A fresh-process synthetic probe cloned one shared receipt identity. It held
the offered plan fixed and increased unexpected receipt attempts:

| Attempts | Unbounded fixture: retained / capacity | Bounded collector: retained / capacity |
| --- | --- | --- |
| 1,000 | 1,000 / 1,024 | 1,000 / 1,536 |
| 10,000 | 10,000 / 16,384 | 1,585 / 1,585 |
| 100,000 | 100,000 / 131,072 | 1,585 / 1,585 |
| 1,000,000 | 1,000,000 / 1,048,576 | 1,585 / 1,585 |

At one million attempts, receipt capacity occupies 67,108,864 bytes in the
unbounded fixture and 101,440 bytes in the bounded collector. These are exact
vector-capacity measurements. Concurrent builds make the observed process
RSS unsuitable for a whole-run memory comparison. Reproduce with the
capacity-runner test executable and `--ignored --exact
records::tests::runtime_event_budget_memory_profile --nocapture`. Set
`CAPACITY_EVENT_BUDGET_PROBE_UNBOUNDED=1` for the unbounded fixture.

The regression first retained all 10,000 unexpected receipts before the fix.
Controls now cover every uncontrolled event kind, both timing modes, exact
limit boundaries, full crossing-frame retention, concurrent producers,
terminal notification, cancellation and joining, and exact artifact replay.
The scoped record and cancellation checks pass. This change does not bound
arbitrary artifact replay input or qualify the planned ten-minute cell.
Streaming retention, replay admission, and full-cell memory qualification
remain open in #775.

### Bound artifact replay input before retention (#775)

Replay now applies host limits that do not come from the archived manifest.
The defaults are 32,000,000 nonempty JSONL records per file, 4 GiB of input
bytes per JSONL file, and 16 MiB per JSONL line. The manifest must fit both
the byte and line limits. Blank lines consume bytes but do not consume a
record. Newline bytes consume the byte budget. A final line without a
newline follows the same rules.

The host can explicitly override these limits with
`CAPACITY_RUNNER_REPLAY_MAX_RECORDS`, `CAPACITY_RUNNER_REPLAY_MAX_BYTES`,
and `CAPACITY_RUNNER_REPLAY_MAX_LINE_BYTES`. Each value must be a positive
integer. The archived planned-record override cannot raise these limits.
Replay checks the planned send-plus-delivery count and the peer count against
the host record limit before building plans or the roster. Each JSONL reader
checks line bytes before extending its line buffer, and checks record count
before decoding and retaining the next record. A refusal returns an error;
it never validates or reports a successful truncated prefix. The same
per-file input limits apply when reading interval evidence.

The defaults admit the original session-511 long cell's 11,059,712 planned
send-plus-delivery records and 1,985,011,123-byte delivery artifact. An archive
that exceeds a limit needs an explicit host override. Neither a summary nor
a manifest can request that override. These limits bound admitted input,
not process RSS. They do not cover allocator expansion, parsed JSON object
costs, pooled identity maps, derived oracle structures, or every possible
workload shape. Full process memory qualification remains open in #775.

The red control accepted a second record despite a one-record limit before
the repair. Focused controls now cover exact count and byte boundaries,
fragmented UTF-8, CRLF, blank lines, final lines, large unread tails,
manifest limits, invalid host overrides, and a manifest that raises its own
planned budget. Missing, duplicate, misroute, arrival-order, and invalid-gap
histories retain identical raw events and full summary JSON after replay.
Historical duplicate-key decoding and malformed-input errors stay covered.
Run the capacity-runner target with the `artifacts::tests::replay_` and
`artifacts::tests::jsonl_` filters. These checks do not establish server
capacity or explain earlier generator stalls.

### Compact the index for sends recorded out of order (#775)

Artifact replay now indexes unordered sends with four-byte offsets when the
send count fits `u32`. The sort key includes the original offset, so duplicate
keys retain their raw order and lookup still selects the last recorded send.
The sort needs no separate stable-sort buffer. Canonical sorted sends still
borrow sender blocks. Larger explicitly admitted inputs keep the wide index.
Neither path changes raw events, epoch attribution, or artifact order.

A red control retained 136 index bytes for 17 sends before the change. It now
fits 68 bytes. The focused oracle and replay controls pass, including duplicate
keys with different phases and epochs, sparse and extreme sequences, unknown
senders, latency pairing, exact byte accounting, and full replay verdicts.
The wide fallback and canonical path retain their independent controls.

Seven fresh processes use one fixed executable and one million sends. The
fixture has 64 sender names, repeated keys, and three interleaved epochs. It
keeps the unchanged relay ledger index alive beside the send lookup index.
Three alternating old/new pairs produce the same order checksum:

| Measurement | Previous index | Compact index |
| --- | --- | --- |
| Send lookup index bytes | 8,000,000 | 4,000,000 |
| Unchanged relay index bytes | 12,582,912 | 12,582,912 |
| Median retained process RSS bytes | 94,552,064 | 90,746,880 |
| Median peak child RSS KiB | 99,668 | 88,164 |

The lookup index uses 50% less storage. Observed median peak RSS is 11.5% lower
in this synthetic cohort. All six unordered runs and the sorted control emit
checksum `1809168194542782856`. The canonical control retains only 1,536 lookup
index bytes. Its fixture first sorts raw sends, so its process peak is not a
comparable lookup-index measurement.

Reproduce with the capacity-runner test executable and `--ignored --exact
oracle::coverage_tests::generator_reordered_send_index_memory_profile
--nocapture`. Set `CAPACITY_SEND_INDEX_PROBE_KIND` to `legacy`, `compact`, or
`ordered`. `CAPACITY_SEND_INDEX_PROBE_COUNT` defaults to `1000000`. On Linux,
collect each fresh child's peak RSS with `wait4` resource usage.

Native compilation and tests overlapped this session's work. The host remains
shared; these observations do not establish a runtime bound or causal timing
improvement. This change measures lookup-index storage and one synthetic
process shape. It does not bound complete default-budget process memory,
stream retained records, qualify a long live cell on this change, explain
historical generator stalls, or establish server capacity. The broader #775
memory requirements remain open.

### Compact reordered relay ledgers (#775)

Unordered relay ledgers now keep four-byte raw offsets when the admitted send
count fits `u32`. The sort key includes the raw offset, so equal sequences keep
their original record order within each sender and epoch. Canonical blocks still
borrow their raw slices. Inputs above the compact range keep the wide pointer
fallback. Independent ledger checks cover interleaved epochs, duplicate
sequences, completion cutoffs, and the wide access path. Raw events and replay
verdicts do not change.

The red resource control retained 32 bytes for four sends against a 16-byte
bound. That single reversed block now fits the bound. This is not a universal
four-byte allocation bound: interleaved blocks retain vector spare capacity,
and the block descriptor is 16 bytes larger. Measurements below report actual
allocated index capacity, including that spare capacity.

The experiment registers three alternating baseline/candidate pairs at each
of 100,000, 1,000,000, and 4,000,000 sends. Fixed executable hashes identify the
two cohorts. All runs keep raw events and the already compact send lookup alive
beside the relay ledger. Local agent builds and tests pause during measurement.
The host remains shared. Peak RSS is a process observation, not an allocator
bound or a source-specific timing result.

All 18 trials complete with equal paired send-lookup checksums. Median Linux
peak RSS and retained relay allocation are:

| Sends | Previous relay bytes | Compact relay bytes | Previous peak RSS KiB | Compact peak RSS KiB |
| --- | --- | --- | --- | --- |
| 100,000 | 1,572,864 | 786,432 | 19,620 | 18,420 |
| 1,000,000 | 12,582,912 | 6,291,456 | 88,100 | 82,692 |
| 4,000,000 | 50,331,648 | 25,165,824 | 313,260 | 296,836 |

Relay index allocation falls 50% in all three cohorts. Observed median peak
RSS falls 5.24% in the four-million-send cohort. These are debug executables
on ARM64 Linux under WSL2 with Rust 1.94.0. The baseline executable SHA-256 is
`ed460afd96edce3ad1faada070e251a569835099b4ccd13bd2668d53ea79a200`;
the candidate is
`1f2801c557c31046616b39adc9a748b998ca3796d6501e72ff9aad9105cedcd2`.

Reproduce with the existing ignored
`oracle::coverage_tests::generator_reordered_send_index_memory_profile` control
in a fresh capacity-runner test process. Use
`CAPACITY_SEND_INDEX_PROBE_KIND=compact` and set
`CAPACITY_SEND_INDEX_PROBE_COUNT` to each registered count. Collect Linux peak
RSS with `wait4`. The probe checksum covers the unchanged send lookup visits;
it is not a full-summary replay comparison. Relay semantics are checked by the
independent ledgers and focused artifact and real-socket replay controls.

The relay allocation reduction does not bound complete default-budget process
memory, qualify the original long live workload, explain the generator stalls,
or establish server capacity. Those requirements remain open in #775.

### Bounded batched relay queue scans (#1155)

The receiver previously counted the entire current-generation data phase on
every batched pop. Draining 1,024 Reliable items visited 524,800 queue entries.
The receiver now scans only when it arms a Latest batch, and stops at the batch
size. Reliable and Volatile pops do not scan. Control priority, generation
barriers, payloads, order, and flush deadlines remain unchanged. Focused controls
cover these invariants and count actual predicate visits.

A fixed-source production receiver probe uses batch size 32, a 16 ms interval,
and prefilled queues. Setup and enqueue time are excluded. Three alternating
baseline/candidate pairs run for each class and depth: 72 fresh processes.
Local builds and tests pause during capture on shared ARM64 WSL2 Linux. Every
trial checks sequence, class, and checksum. The normal allocator is used and
test-only visit counters are absent. Median drain times are nanoseconds/item:

| Class | Depth | Previous | Bounded scan |
| --- | --- | --- | --- |
| Reliable | 64 | 1,067 | 883 |
| Reliable | 1,024 | 1,173 | 900 |
| Reliable | 4,096 | 2,530 | 842 |
| Volatile | 64 | 1,130 | 852 |
| Volatile | 1,024 | 1,083 | 823 |
| Volatile | 4,096 | 2,684 | 953 |
| Latest | 64 | 898 | 857 |
| Latest | 1,024 | 1,133 | 819 |
| Latest | 4,096 | 2,585 | 886 |
| Mixed | 64 | 972 | 786 |
| Mixed | 1,024 | 1,223 | 813 |
| Mixed | 4,096 | 2,851 | 891 |

All four 4,096-item cohorts have separated observed ranges. Small Latest and
Volatile cohorts have overlapping ranges. These measurements describe receiver
drain work with batching enabled; batching is disabled by default. They do not
measure server throughput, network latency, or capacity, and do not explain
historical gameplay stalls.

The baseline source is `eab03f41c6665f130c58aafa31fa043885adb1c0`. Executable
SHA-256 values are
`656d3b9b8707d5215159a58e21a1138aad526b18aba4ebfe4b2716cfc059565f`
(previous) and
`37d4280186e3f5ad50863fe23b3a6781dbbca4f364889610539646691723ac44`
(candidate). The probe lockfile SHA-256 is
`1bcaf5023e9bf8599fd024f8ccdb8793dc72485f30b3a3c5374c942dd33ac76f`.
The [issue](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/1155)
retains the exact portable probe, dependency lockfile, commands, registration,
and all raw trials. Both relay allocation benchmark targets also pass.

### Reusable browser receive sizing (#1157)

The browser reference client now measures normalized UTF-8 into reusable
storage. It previously allocated an encoded payload for every receipt. Storage
grows geometrically from 256 to 65,536 bytes per Engine. Empty receipts allocate
no scratch. A first 96-byte ASCII receipt retains 512 bytes instead of creating
a transient 96-byte payload. Scratch survives peer replacement. Encoding still
copies bytes; decoded strings and small result objects still allocate.

The fixed-bundle experiment runs the actual Engine receive callback in Chromium
156.0.8078.4 on shared ARM64 Linux. Physical channels are fake. Each cohort uses
three baseline-first pairs, 2,000 warmup receipts, and 5,000
measured receipts. Separate allocation runs use 1,000 receipts. Cold controls
use one receipt. Local builds and tests pause during capture. Every callback,
normalized byte charge, and checksum matches. Median times are milliseconds:

| Cohort | Previous | Reused storage |
| --- | --- | --- |
| 96-byte ASCII text | 16.8 | 9.1 |
| 96-byte ASCII binary | 18.3 | 10.6 |
| 4,096-byte ASCII text | 35.4 | 19.2 |
| 4,096-byte ASCII binary | 42.5 | 26.7 |
| 65,536-byte ASCII text | 621.2 | 161.0 |
| 65,536-byte ASCII binary | 767.5 | 197.7 |
| 65,536-byte UTF-8 text | 353.6 | 149.7 |
| 65,536-byte UTF-8 binary | 953.2 | 736.4 |
| 65,536-byte astral text | 538.8 | 329.1 |
| 65,535-byte normalized malformed binary | 581.6 | 348.3 |

At 1,000 maximum-size receipts, observed encoded-payload allocation falls from
65,536,000 transient bytes to one 65,536-byte retained scratch buffer. This
counts sizing storage only. It does not measure total heap, network throughput,
or end-to-end gameplay latency. Single cold-call timing is too coarse for a
latency claim. Fixed baseline-first execution can introduce order bias.
A JavaScript scalar-count alternative was slower and a fixed
64 KiB cold reservation was rejected before the final registered experiment.

The baseline bundle SHA-256 is
`6781ddc4ada3302f310c51915bd9789adb990977f9fe910e8e78c81edb0bb361`;
the candidate is
`d28d3d2966dfb4a37bf1a09a6a399a2194e5cf83441f8841bb47b0f9a48c3e48`.
The [issue](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/1157)
retains reproduction commands, harnesses, registration, and all 80 steady and
24 cold rows. Byte-boundary, malformed-input, reuse, growth, and cutoff controls
pass. These observations do not explain historical #853 or #889 failures.

### Scheduled completion boundary (#1162)

The oracle now rejects sends completed before their intended workload time.
A complete baseline archive with one send moved to intended_us minus one
microsecond previously remained valid. The new typed scheduled-send mismatch
keeps raw counts and leaves that offered send unsent. Equal-time and late
completions remain legal. Focused controls preserve exact archive replay.
This strengthens workload evidence under #775. It does not explain generator
stalls, qualify the long cell, or change the generator-lag bound.

### Reference-client delivery-report work (#1192)

On `060f7d19`, both validators sort a retained sender/epoch gap list after
each incoming gap and retry terminal retirement for each gap. A native
256-range report visits its unchanged incomplete terminal prefix 65,536 times.
Batching those steps per sender/epoch reduces that count to 256. Validation
still precedes mutation. This is client work, not a server capacity result.

The browser experiment runs the actual TypeScript validator bundled for Node
on shared ARM64 Linux. One departed sender owes a final reliable message after
all omission ranges. Singleton ranges alternate LatestSuperseded and
VolatileDropped, so the server cannot coalesce them. Reports contain at most
256 ranges. Only report processing is timed; the final exact tail is then
validated as stale. Every attempt succeeds. Seven attempts per source alternate
baseline-first and candidate-first order. Median elapsed times are milliseconds:

| Retained ranges | Previous | Batched |
| --- | --- | --- |
| 256 | 2.300 | 2.517 |
| 2,048 | 107.091 | 36.080 |
| 8,192 | 993.832 | 120.430 |

The smallest case is inconclusive. The larger histories show reduced local
validator cost; they do not measure Chromium scheduling, network throughput,
server capacity, or end-to-end gameplay latency. Baseline source SHA-256:
`1a7711926d233d1a3c67d864c019304b0a6810e7ca3596067243f44669d2830a`.
Candidate source SHA-256:
`19e1fc7d3e47a108c4d647f25239411bf979804e5140acc4d0aae533a5d8ecfb`.
The linked issue retains all attempts. Raw capture and reproduction script
remain in the ignored session-529 progress directory. The independent Rust
and .NET SDKs have lower retained-gap limits; these browser timings do not
qualify those SDKs. No historical #889, #853 or #1120 cause is established.

### Retained delivery-gap lookup and sorting (#1194)

On `4e4db8d0`, both reference validators scan every retained range for overlap
and contiguous GameData membership. Every report also sorts the full retained
sender/epoch backlog. The repair uses binary lookup, sorts the new ranges,
and appends or prepends groups that lie beyond the retained endpoints.
Interleaved additions retain full sorting. Prepending still shifts retained
storage; consuming a prefix still moves retained vector/array entries.

A fixed workload records 4,096 legal one-gap reports for even sequences.
The native workload then checks duplicate and boundary/interior rejection and
exact odd-sequence drain outside the timed region. The browser capture times
report admission only; its separate controls check rejection and exact drain.
All attempts pass. Each source runs twice in
baseline/candidate/candidate/baseline order on shared ARM64 Linux. The native
experiment compiles the actual validator modules as isolated unoptimized Rust
test executables against the same server library. It excludes Cargo rebuilds.
The browser experiment bundles the actual TypeScript validators for Node and
warms each workload before capture. Observed elapsed milliseconds:

| Client and report order | Previous attempts | Candidate attempts |
| --- | --- | --- |
| Native ascending | 125.324, 123.570 | 10.005, 7.815 |
| Native descending | 2453.017, 2464.688 | 17.823, 21.836 |
| Browser ascending | 336.221, 331.239 | 42.645, 18.693 |
| Browser descending | 344.398, 328.357 | 25.506, 17.030 |

These are local processing observations with two attempts per source. They do
not measure optimized native builds, Chromium scheduling, server throughput,
network latency, or a historical incident cause. Permanent 512-range controls
also cover interleaved arrivals and full-sort fallback. Existing sender/epoch,
terminal-tail, whole-report atomicity and counter controls remain in place.

Native captured baseline source SHA-256:
`2a347fc2fc531aeee9895d88278b9d60ebb99f999138fdb13bf9708654c8d3fb`.
Native captured candidate source SHA-256:
`0094cfa6e89fb810bdee935c64d364f0d6a87e96970fdfd969ce9a2fb49239d1`.
Captured sources include the same timed workload; permanent controls remove
timing output and use the smaller three-order history. The linked issue keeps
raw measurements and reproduction details. SDK follow-ups remain separate:
the independent Rust and .NET clients have lower retained-gap limits, so these
reference-client timings do not establish their cost.

Browser captured baseline source SHA-256:
`19e1fc7d3e47a108c4d647f25239411bf979804e5140acc4d0aae533a5d8ecfb`.
Browser captured candidate source SHA-256:
`43a142d6d33e7faa27e289bf1c2ea7a8e89c2d1289dfa89286439248c251d3ae`.

### Exact reordered relay offset capacity (#775)

Count sender/epoch blocks before allocating their offset vectors. This removes
geometric spare capacity from arbitrary replay order. Contiguous sorted blocks
still borrow raw events. The compact index now reserves four bytes per indexed
send; descriptors and allocator overhead remain separate. Wide overrides keep
the pointer fallback. A red resource control retained 5,376 offset bytes for
1,001 sends against a 4,004-byte budget. The repaired control passes for 3, 5,
17, 1,001, and 50,000 sends. Independent ledgers retain 4,096 layouts and exact
duplicate order, completion cutoffs, sequence limits, and Unicode names.

Three alternating fixed-binary pairs ran at each registered size while local
agent builds and tests paused. All 18 trials passed with equal paired send
lookup checksums. Median process peak RSS and total probe wall time are:

| Sends | Previous relay bytes | Exact relay bytes | Previous peak KiB | Exact peak KiB | Previous seconds | Exact seconds |
| --- | --- | --- | --- | --- | --- | --- |
| 100,000 | 786,432 | 400,000 | 18,728 | 18,376 | 0.297 | 0.329 |
| 1,000,000 | 6,291,456 | 4,000,000 | 83,360 | 81,596 | 4.249 | 4.687 |
| 4,000,000 | 25,165,824 | 16,000,000 | 297,384 | 292,348 | 26.954 | 34.491 |

At four million sends, allocated relay offsets fall 36.42% and observed median
peak RSS falls 1.69%. The two-pass construction does more work. Observed total
debug probe time rises 27.96% in that cohort. The unchanged send-index phase
also varied, so these shared-host timings do not isolate the counting cost.
This is a retained-memory tradeoff, not a throughput improvement.

The host is ARM64 Linux under WSL2 with Rust 1.94.0. Baseline executable SHA-256:
`bb072a5f3363113c3460937886c883bbb2c7d45bd90cf9162690b43226a7ba6a`.
Candidate executable SHA-256:
`2101004be93bbb936d3443e63e1ff77960240f2933280f20c365663b0cdcca3d`.
Reproduce with the existing ignored
`oracle::coverage_tests::generator_reordered_send_index_memory_profile` probe,
`CAPACITY_SEND_INDEX_PROBE_KIND=compact`, and the registered counts in
`CAPACITY_SEND_INDEX_PROBE_COUNT`. Run each trial in a fresh process and collect
Linux peak RSS through `wait4`. The checksum covers send lookup visits; the
independent ledger and artifact controls establish relay semantics.

This synthetic cohort retains raw sends, relay indexes, and send lookup indexes.
It has no live receipts. It does not bound whole-process memory, qualify the
planned ten-minute cell, explain historical stalls, or establish server capacity.
Those requirements remain open in #775.

### Reuse the send lookup index during capacity validation (#775, #636)

The summary previously built the same send lookup index for payload byte
accounting, scheduled-send validation, and recipient latency. Arbitrary replay
order required three complete offset sorts. The summary now shares one immutable
index across those passes. Standalone histogram output still builds its own
index. Canonical input keeps borrowed sender blocks. Duplicate keys still use
the last raw event; every raw send and receipt remains unchanged.

The complete-fan-out probe now accepts `CAPACITY_MEMORY_PROBE_REORDERED=1`.
It shuffles only the raw send vector, after collection and before summary timing,
with a fixed-state Fisher-Yates pass. The existing 16-player probe retains all
receipts and validates the complete summary. Each trial ran in a fresh process;
Linux `wait4` collected peak RSS. Local agent builds and tests paused during both
cohorts. The shared ARM64 Linux/WSL2 host remained externally uncontrolled.
These are debug Rust 1.94.0 results, not release throughput or live server capacity.

An initial candidate extracted one per-receipt helper. Three alternating pairs
ran at every shape below, first canonical then shuffled. All 36 trials passed.
Median summary time and process peak RSS were:

| Send order | Sends per player | Receipts | Baseline seconds | Initial seconds | Baseline peak KiB | Initial peak KiB |
| --- | --- | --- | --- | --- | --- | --- |
| Canonical | 100 | 24,000 | 0.065597 | 0.067859 | 14,624 | 14,624 |
| Canonical | 1,000 | 240,000 | 0.626882 | 0.653642 | 28,232 | 28,236 |
| Canonical | 5,000 | 1,200,000 | 2.403343 | 2.704320 | 92,208 | 92,212 |
| Shuffled | 100 | 24,000 | 0.063894 | 0.062042 | 14,624 | 14,624 |
| Shuffled | 1,000 | 240,000 | 0.738605 | 0.738495 | 28,488 | 28,492 |
| Shuffled | 5,000 | 1,200,000 | 4.816275 | 4.795804 | 92,848 | 92,932 |

That candidate did not establish a useful runtime gain. The final candidate
keeps the original latency iterator body and lets it own or borrow the index.
A second cohort used three alternating pairs at the largest shape in each order.
All 12 trials passed:

| Send order | Baseline seconds | Final seconds | Baseline peak KiB | Final peak KiB |
| --- | --- | --- | --- | --- |
| Canonical | 3.250106 | 3.264804 | 92,204 | 92,020 |
| Shuffled | 4.503435 | 4.262198 | 92,800 | 92,980 |

The final shuffled candidate was faster in each matched pair, with a 5.36%
lower median summary time. Canonical time changed by +0.45%. Different baseline
times between cohorts show host variation; these observations do not isolate
the cost of the first helper. Shuffled peak RSS rose 180 KiB in the final cohort.
This removes repeated index construction work; it does not establish a peak
memory reduction. The longer index lifetime spans churn and arrival validation,
and it still overlaps the relay index during latency, as the former final index did.

All 48 trials produce identical full-summary hashes within each workload size,
including both send orders and both candidates. The largest summary SHA-256 is
`3cd1f990305fca5542317debf462e2c168f17ef0c3c17505e28db94833f7afbb`.
The independent-map controls retain phase, byte, latency, unmatched-receipt,
duplicate-key, malformed-history, and exact artifact-replay checks.

Baseline executable SHA-256:
`0ed2bf949c8251a010a5de669d790034c913be4d96289ee8ac5cedf5205a94c8`.
Initial executable SHA-256:
`870df81530ee0bb3968e851aa8e30a361433cd5b7c23faa248579d8575ccca2b`.
Final executable SHA-256:
`f51a0352ed970d98ad9a9928f37e613a4c471b8a7f70ffe782bc37ef81f3e760`.
Reproduce with `generator_memory_profile_on_complete_fanout`,
`CAPACITY_MEMORY_PROBE_PLAYERS=16`, and `CAPACITY_MEMORY_PROBE_SENDS` set to
100, 1000, or 5000. Compare with and without the reordered flag in fresh
fixed-binary processes. Raw trials and reproduction scripts remain
in the ignored session-534 progress artifacts. This synthetic cohort does not
qualify the planned ten-minute cell, bound the complete process envelope,
explain generator stalls, or establish a server capacity point. Those
requirements remain open in #775 and #636.

### Sender-local lookup for reordered capacity sends (#636)

Reordered send indexes previously searched every send for each recipient receipt.
The index now records each sender's offset block. A block with exact contiguous
ledger sequences uses direct offset lookup. Sparse or duplicate sequences use
binary search inside that sender's block. Raw-order ties still select the last
send for a repeated key. Raw events, receipt order, and replay output do not change.
Canonical sends keep the existing borrowed index.

This trades one 24-byte descriptor per recorded sender on this ARM64 host for
less lookup work. Each raw send still uses one four-byte offset. The 16-player
cohort adds 384 retained bytes: at 80,000 sends, index storage rises from 320,000
to 320,384 bytes. This is a lookup improvement, not a memory reduction for #775.

Three alternating fresh-process baseline/candidate pairs ran at each shape,
first with canonical sends and then with shuffled sends. The existing complete
fan-out probe retains every receipt and validates the complete summary. Local
agent builds and tests paused during all 36 trials. The ARM64 Linux/WSL2 host
remained externally shared. Rust 1.94.0 debug-process median observations are:

| Send order | Sends per player | Receipts | Baseline seconds | Candidate seconds | Baseline peak KiB | Candidate peak KiB |
| --- | --- | --- | --- | --- | --- | --- |
| Canonical | 100 | 24,000 | 0.079416 | 0.081132 | 14,352 | 14,352 |
| Canonical | 1,000 | 240,000 | 0.631369 | 0.654367 | 27,800 | 27,904 |
| Canonical | 5,000 | 1,200,000 | 2.922613 | 2.913246 | 91,892 | 92,008 |
| Shuffled | 100 | 24,000 | 0.086747 | 0.079364 | 14,608 | 14,608 |
| Shuffled | 1,000 | 240,000 | 0.818966 | 0.758780 | 28,104 | 28,204 |
| Shuffled | 5,000 | 1,200,000 | 4.875426 | 4.105722 | 92,720 | 92,704 |

Shuffled median summary time falls 8.51%, 7.35%, and 15.79% across these sizes.
At the largest shape, each candidate is faster than its paired baseline.
Canonical median time changes by +2.16%, +3.64%, and -0.32%; that production
branch is unchanged. Shared-host variation and these synthetic debug workloads
limit attribution. Peak RSS does not establish a memory improvement. These
results do not measure optimized client/server throughput, qualify a long live
capacity cell, or explain historical generator stalls.

All 36 summaries have the same SHA-256 within each workload size, across source
and raw send order. The largest summary hash is
`a2405768a0f5ff8fdb256df1daffe0569c0662a931b7a6c38af9a5b9710b4fc5`.
Independent-map controls cover 1,024 shuffled sender layouts with contiguous,
sparse, duplicate, and maximum-u64 sequences; empty and Unicode names; distinct
epochs; missing-key lookup; exact last-key identity; and stable traversal order.
Existing phase, payload-byte, unmatched-receipt, latency, and artifact controls
remain in place.

Baseline executable SHA-256:
`f51a0352ed970d98ad9a9928f37e613a4c471b8a7f70ffe782bc37ef81f3e760`.
Candidate executable SHA-256:
`a2403ea71510a6f513010abfbf0d4514bf9ce4ba3cb353d37371bff85ea322ce`.
Reproduce with the existing ignored
`generator_memory_profile_on_complete_fanout` probe,
`CAPACITY_MEMORY_PROBE_PLAYERS=16`, and `CAPACITY_MEMORY_PROBE_SENDS` set to
100, 1000, or 5000. Compare canonical input with
`CAPACITY_MEMORY_PROBE_REORDERED=1`. Each trial uses a fresh fixed-binary process
and Linux `wait4` peak RSS. Raw results, source snapshots, and the measurement
script remain under the ignored `progress/session-536/capacity/` directory.

### Four-byte collector send-sort positions (#636/#775)

The collector's temporary permutation used one eight-byte position per send
on this 64-bit ARM host. It now uses four bytes for counts representable by
u32. Counts above that boundary keep the full-width stable-sort fallback.
Disordered sender groups sort by sequence and original position without
stable-sort scratch. Equal-key evidence keeps its original order.
The sorted-input fast path still allocates no positions.

The new resource control fails on the old position vector. The boundary
control checks representability without allocating billions of records.
Existing differential histories compare all fields across 4,096 layouts,
including duplicates, Unicode names, and maximum sequence values. Exact
collector output and artifact replay remain unchanged. All 26 scoped records
controls pass; three isolated profiling controls remain intentionally ignored.

Three alternating fresh-process pairs ran at each send count. Each uses 256
senders in interleaved order and the existing exact-event memory probe.
Native checks overlap the initial trials. Each sender's sequence remains
ordered in this cohort, so it measures the
position vector and permutation, not disordered-group sorting. The measured
Rust 1.94.0 debug-process medians on the shared ARM64 Linux host are:

| Sends | Baseline peak KiB | Candidate peak KiB | Baseline sort us | Candidate sort us |
| --- | --- | --- | --- | --- |
| 1,000,000 | 80,612 | 76,488 | 1,687,460 | 1,959,481 |
| 4,000,000 | 291,556 | 275,656 | 6,614,570 | 5,775,066 |

Position storage falls from 8n to 4n bytes, saving 4,000,000 and 16,000,000
bytes at these shapes. Peak RSS falls in every pair. Timing is mixed; the
one-million-send median is slower. These shared-host debug measurements do
not establish a speed improvement, complete generator memory bound, long
live workload qualification, or a server capacity point. #775 and #636 remain
open.

Reproduce with `generator_send_sort_memory_profile`,
`CAPACITY_SORT_PROBE_COMPACT=1`, and `CAPACITY_SORT_PROBE_SENDS` set to
1000000 or 4000000. Use each source's binary in a fresh process and capture
Linux `wait4` peak RSS. Raw trials, baseline source, and fixed binaries remain
under ignored `progress/session-537/sort/`.

Baseline executable SHA-256:
`97aa6a1767c7ce69dbb337a291780f306dd311d7e0566453770d09e9d4291ef7`.
Candidate executable SHA-256:
`09e386af54e7687baed87c1d3f9123dda2289c90d4cc5df739b0e44a1fb8e0cf`.

### Shared room-change event ordering (#636)

On `b8ae0549`, `churn_views` scans all recorded churn and stable-sorts one
room's events separately for each roster viewer. The candidate groups records
by room and sorts each room once. It visits equal-time groups with the
viewer's own events first, preserving the old stable tie order. Unknown
recipients remain excluded. Roster traversal and unresolved identity evidence
keep their original order. Raw events and replay formats do not change.

Nine focused controls pass. An independent old-sort oracle compares exact
record identities across 192 histories and 1,152 viewer comparisons, including
empty and Unicode names, unknown recipients, timestamp ties, and `u64::MAX`.
Existing reconnect, snapshot-tail, and room-replacement controls pass.

Fresh-process debug-binary observations on shared ARM64 Linux use 16 players
per room and one simultaneous rejoin per player. All attempts are retained:

| Attempt | Rooms | Baseline seconds | Candidate seconds | Peak KiB, baseline/candidate |
| --- | ---: | ---: | ---: | ---: |
| Initial | 500 | 72.370885 | 0.713751 | Not collected |
| Follow-up | 100 | 3.725227 | 0.215153 | 19,280 / 19,684 |
| Follow-up | 500 | 88.431278 | 0.858918 | 56,344 / 56,232 |

The initial pair may overlap a native build. Native builds paused during the
follow-up pairs, but a configuration check's embedded dependency audit
ran during the second 500-room baseline. Browser work and other host work
were not excluded. These observations support the source-level reduction in
repeated scans and sorts; they do not establish a general timing bound,
memory reduction, server capacity point, or the cause of generator stalls.
The new temporary room index retains references to all known churn events,
instead of only one viewer's room events. The broader #775 memory work remains
open.

Reproduce with the existing ignored
`oracle::coverage_tests::generator_churn_view_memory_profile` control,
`CAPACITY_VIEW_PROBE_CHURN=1`, `CAPACITY_VIEW_PROBE_PLAYERS=16`, and
`CAPACITY_VIEW_PROBE_ROOMS=100` or `500`, in separate processes.
Baseline binary SHA-256:
`09e386af54e7687baed87c1d3f9123dda2289c90d4cc5df739b0e44a1fb8e0cf`.
Candidate:
`e27d33014a58d1f47e836edd3acd91fa08cf4be2ebb39c9e62dbe4d0025d6dc4`.
The source baseline, binaries, logs, overlap notes, and measurement script
remain in ignored `progress/session-538/capacity/`.

## Session 539 — high-cardinality collector sorting (#775/#636)

The collector formerly abandoned compact positions when distinct sender names
exceeded `max(16, sends / 16)`. It then used stable full-event sorting. Each
`SentEvent` occupies 64 bytes on this ARM64 host. Stable sort can allocate
scratch for half those events. The candidate retains compact positions in this
branch and uses stable position sorting. This retains four position bytes per
send plus the position sort's temporary scratch, rather than full-event scratch.
The existing grouped path, small-input path, and wider-than-u32 fallback remain.

The exact original order breaks duplicate-key ties. Nine new sparse layouts
compare every position with an independent stable ordering and roundtrip the
complete records through JSONL. Existing full-event differential controls also
compare the final permuted records, including duplicates and Unicode names.
All 27 focused records controls pass. No record or summary contract changes.

Measurements use fresh debug processes on the shared ARM64 Linux host. Each
shape has eight sends per sender: one million sends / 125,000 names and four
million sends / 500,000 names. These synthetic collector shapes exercise the
fallback; they exceed the live room roster and are not live workload or server
capacity points. Every event retains its original position and is checked after
sorting. Three alternating old/new process pairs run at each size. The baseline
is main `a62f7885` with only the ignored probe's sender-count parameter added.
`os.wait4` supplies each child's peak RSS. The first measurement launcher could
not find `/usr/bin/time`; no child started. The retained launcher uses `wait4`.
Initial browser checks and final-cohort root lint can overlap these measurements.
The shared host and debug builds limit timing and whole-process conclusions.

### First candidate: unstable position sort

Baseline SHA-256: `3232208c73fa4bb73484049ea5f16f44ba357b17cc4014b54712c26613b15bea`
Candidate SHA-256: `7e706ffa01d320fb159a60a424d8ab6a70f5d7146ad06c12286d8ee1241c8157`

| Sends | Source | Sort time us, trials 0/1/2 | Peak RSS KiB, trials 0/1/2 | Process seconds, trials 0/1/2 |
| --- | --- | --- | --- | --- |
| 1,000,000 | baseline | 308552, 317135, 305617 | 115860, 115752, 115872 | 0.532891, 0.569376, 0.566545 |
| 1,000,000 | candidate | 1643023, 1688109, 1807666 | 91192, 91120, 91184 | 1.847977, 1.93997, 2.040339 |
| 4,000,000 | baseline | 1197165, 1655435, 1657817 | 435008, 435008, 434808 | 2.099894, 3.021776, 2.912724 |
| 4,000,000 | candidate | 10706823, 12744965, 10902638 | 328144, 328144, 328008 | 11.857822, 14.166829, 12.159606 |

### Final candidate: stable position sort

Baseline SHA-256: `3232208c73fa4bb73484049ea5f16f44ba357b17cc4014b54712c26613b15bea`
Candidate SHA-256: `233257ff68da6164527e031f76e39d3597865a9a443d85abe5abc4cc5f9147d8`

| Sends | Source | Sort time us, trials 0/1/2 | Peak RSS KiB, trials 0/1/2 | Process seconds, trials 0/1/2 |
| --- | --- | --- | --- | --- |
| 1,000,000 | baseline | 467392, 428326, 352180 | 115908, 115772, 115904 | 0.828991, 0.733386, 0.642751 |
| 1,000,000 | candidate | 1115613, 906203, 975385 | 92904, 93104, 92856 | 1.468336, 1.29045, 1.259639 |
| 4,000,000 | baseline | 1995428, 1424997, 1569107 | 435004, 435008, 435068 | 3.523838, 2.544891, 2.861391 |
| 4,000,000 | candidate | 5281104, 4301712, 4904972 | 335868, 335780, 335720 | 6.739228, 5.461679, 6.29726 |

The first candidate lowered peak RSS but had a large sorting cost. The final
candidate reduces that cost with stable sorting of positions. Final median peak
RSS falls from 115,904 to 92,904 KiB at one million sends and from 435,008 to
335,780 KiB at four million. Final median sort time rises from 428,326 to
975,385 us and from 1,569,107 to 4,904,972 us. This is an explicit memory/work
tradeoff for the high-cardinality branch, not a throughput improvement or a fix
for the historical generator stalls. The long live workload and whole-generator
memory requirements in #775 remain open.

Reproduce with the ignored `records::tests::generator_send_sort_memory_profile`
control in `capacity_runner`: set `CAPACITY_SORT_PROBE_COMPACT=1`,
`CAPACITY_SORT_PROBE_SENDS` to 1000000 or 4000000, and
`CAPACITY_SORT_PROBE_SENDERS` to one eighth of that count. Run the built binary
in a fresh process with these arguments:

```text
--exact records::tests::generator_send_sort_memory_profile --ignored --nocapture
```

Retain process peak RSS and the `SEND_SORT_PROFILE` row.
Raw logs and the measurement launcher remain in ignored
`progress/session-539/`. Both cohorts and all attempts are reported above.

### Indexed churn construction (#636/#775, session 541)

At `3e30142f`, churn shifting scans every wave's peer list for every sender,
then clones the full churn plan. The candidate indexes victim instants once,
moves each vector into its sender schedule, and returns the original plan.
The runner uses the schedule's same instants instead of repeating the scan.
Repeated names within a wave still count once. Missing reconnect entries,
cycle order, shift overflow checks, workload counts, and JSON data are preserved.

Fresh-process debug probes use 16 players per room, 60 sends per second,
120 seconds of warmup, 600 measured seconds, and 24 full-room replacement waves.
These are plan-construction probes. They do not send gameplay or qualify a live
capacity point. Baseline and candidate use the same probe. Each paired cohort
has identical sampled-send checksums and serialized churn sizes.

| Rooms | Source | Construction us | Sampled peak RSS KiB | Planned sends |
| --- | --- | --- | --- | --- |
| 64 | baseline, first | 390300 | 18536 | 44238848 |
| 64 | candidate, first | 135065 | 15836 | 44238848 |
| 64 | baseline, second | 301148 | 18556 | 44238848 |
| 64 | candidate, second | 162612 | 15784 | 44238848 |
| 128 | baseline | 946169 | 27376 | 88477696 |
| 128 | candidate | 259902 | 20672 | 88477696 |
| 999 | candidate only | 1851770 | 88376 | 690540768 |

RSS samples read the child process's `/proc` high-water mark at one-millisecond
intervals. They can miss a short peak. The process wait metric was inconsistent
under this launcher and is not used. The 999-room observation has no paired
baseline. Timing includes shared-host contention and debug code. No broad
throughput or ten-minute live-workload claim follows from these results.

The frozen schedule differential checks all scheduled sends on small shapes.
The added control covers repeated and unknown peers, missing reconnect entries,
and unsorted waves. Live reconnect-burst and room-replacement controls retain
exact stream validation. Raw logs and retained executables are local in
`progress/session-541/`. Reproduce the probe with the ignored
`schedule::tests::generator_churn_construction_profile` test; set
`CAPACITY_CHURN_PROBE_ROOMS` to the room count. Whole-generator memory and the
long live cell in #775 remain open.

## Session 544 — compact adopted epochs (#775/#636)

The oracle now stores each member's adopted epochs in a sorted vector instead
of a separate tree. Binary search preserves unique epoch order and membership.
Churn transitions also borrow epoch and member lists directly instead of
cloning them before updating the separate close and floor maps. Initial room
views still share their immutable state. Event records and artifact formats do
not change.

The isolated debug probe uses 16 players per room at 128 and 999 rooms.
Ordinary rooms have no churn. Churn rooms record one rejoin per peer with an
empty snapshot. Each cohort runs three fresh baseline/candidate process pairs
per shape, alternating pair order. Linux `os.wait4` reports child peak RSS.
Every process passes the same view-count and member-count assertions. Scoped
set-reference, epoch, snapshot, live reconnect, room replacement, and replay
controls pass. Sparse, repeated, reversed, zero, and maximum epochs retain
set order. Vector insertion can shift old epochs; ordinary increasing epochs
append. This does not establish a throughput improvement for arbitrary churn.

The initial candidate retained a temporary member-key vector during each own
rejoin. Its 24 attempts remain recorded. Median peak RSS KiB and construction
microseconds are shown as baseline -> candidate:

| Rooms | Churn | Peak RSS KiB | Construction us |
| --- | --- | --- | --- |
| 128 | no | 10996 -> 11240 | 15937 -> 13980 |
| 128 | yes | 22772 -> 21624 | 241217 -> 246362 |
| 999 | no | 15072 -> 14944 | 139144 -> 124087 |
| 999 | yes | 102836 -> 94528 | 2380974 -> 1920741 |

The next candidate removes that member-key vector. Its 24 attempts also pass;
at 999 churn rooms, median peak RSS changes from 102,836 to 94,588 KiB.
Those attempts remain recorded. The final source also applies an equivalent
membership-predicate lint correction. All 24 final attempts pass. Trials remain
in execution-pair order:

| Rooms | Churn | Source | Peak RSS KiB, trials 0/1/2 | Construction us, trials 0/1/2 |
| --- | --- | --- | --- | --- |
| 128 | no | baseline | 11124, 11108, 11124 | 58468, 34432, 14439 |
| 128 | no | candidate | 11132, 11068, 11068 | 15047, 13830, 16790 |
| 128 | yes | baseline | 22888, 22748, 22644 | 560732, 674972, 468123 |
| 128 | yes | candidate | 21496, 21628, 21560 | 366188, 289304, 278332 |
| 999 | no | baseline | 15204, 15292, 14948 | 193799, 130633, 133370 |
| 999 | no | candidate | 14640, 14628, 14780 | 117694, 104876, 118515 |
| 999 | yes | baseline | 102840, 102964, 102908 | 1689962, 1650993, 1954274 |
| 999 | yes | candidate | 94828, 94620, 94452 | 1356646, 1173620, 1390064 |

At 999 churn rooms, final median peak RSS falls from 102,908 to 94,620 KiB
(8.1%). Construction medians are 1,689,962 and 1,356,646 us. Other agent builds,
lint, and live checks overlap on this shared ARM64 Linux host; timing remains
an observation, not a controlled throughput claim. Ordinary-room differences
are small and vary between cohorts. These probes isolate oracle view storage.
They send no gameplay and do not bound whole-generator memory, qualify the
long live cell, identify historical stalls, or establish server capacity.
The remaining #775 requirements stay open.

Reproduce with the ignored
`oracle::coverage_tests::generator_churn_view_memory_profile` test in
`capacity_runner`. Set `CAPACITY_VIEW_PROBE_PLAYERS=16` and
`CAPACITY_VIEW_PROBE_ROOMS=128` or `999`; set `CAPACITY_VIEW_PROBE_CHURN=1`
for churn. Run each built binary in a fresh process. Baseline source is
`c6ee48b5`. SHA-256 hashes are:

- Baseline: `351abc8744a7e8ddf2434420bbc0bf0e139af9612aa29f3f83228f647c8679d9`.
- Initial candidate: `212af102d69e153dc027a453910269f9bf2e2fdb479302c3e51a26436dc54f4d`.
- Second candidate: `62a4b0682c41d5aee6777cd19229c3912e03ee98b585956f2a406f5d1cb66b2d`.
- Final candidate: `11a6858cf2ba528248d05236bf26f76095e29b6c6f71931700800a0def5fb6e8`.

The registration, launcher, every raw attempt, and focused validation logs remain
in ignored `progress/session-544-generator/`. Fixed executables remain in
`/tmp/session544-capacity-*`.

## Session 548: metrics names and arrival coordinates (#636, #775)

Baseline: `14b56e22`. Metrics game-name truncation copied and sorted every name
before keeping the first 256. The candidate keeps at most 256 borrowed names
in a heap, copies one cutoff, and removes later names in place. Selection does
not depend on the JSON map's iteration order. An independent full-sort control
checks exact keys, values, Unicode, empty input, and counts around the cap.

A matched ABBA cohort uses one debug binary in four fresh processes. Each
process creates the same 50,000 names of 1,029 bytes and checks every retained
key and value. The baseline branch uses the original full-copy algorithm.
Peak RSS in KiB is 117,792 / 66,548 / 66,500 / 117,836, in run order
baseline / candidate / candidate / baseline. The ignored
`websocket::metrics::tests::game_name_truncation_memory_profile` probe reproduces
the workload; set `METRICS_NAME_PREFIX_BASELINE=1` for the baseline branch.
Binary SHA-256: `78f031b43d9637b66c1b5275fcad6ae261413b0f304c632637d3444a1e51715e`.

Arrival evidence now uses its existing receipt count to distinguish an absent
first sequence from sequence zero. Previous-arrival state uses an explicit
presence bit beside the existing zero-seen bit. Full-width sequence values
remain valid evidence. The per-stream layout falls from 152 to 136 bytes.
Existing exhaustive differential sequence controls and exact artifact replay
pass. A new control checks zero and full-width first misroute keys.

The existing `generator_arrival_state_memory_profile` probe retains 239,760
streams at 999 rooms, with 100 distinct sequences each. A second cell adds
all three violation classes, including sequence zero. Each cell uses ABBA
fresh-process order. No offered workload or raw evidence limit changes.

| Stream cell | Baseline peak RSS KiB | Candidate peak RSS KiB |
| --- | --- | --- |
| Valid | 79,800 / 79,920 | 72,408 / 72,360 |
| Three violation classes | 94,896 / 94,904 | 87,720 / 87,856 |

Arrival binary SHA-256 hashes:

- Baseline: `fedc8e0516bf0b3e4eb40bf416868adf5325da8dd6e83c022c93c2d2e27b3ff5`.
- Candidate: `c121fbfe15bac8d4e3452ad8bce96f123866ad1bba3264812a4b054241df7dbe`.

All attempts remain in ignored `progress/session-548/`. An initial launcher
could not find `/usr/bin/time`. Its replacement first read all binary bytes
before spawning probes; inherited parent peak RSS made every child peak
140,872 KiB. Those peak values are invalid for comparison. The final cohort
uses a fresh low-memory launcher and `wait4` without reading binaries first.
It retains both peak and in-process RSS observations. Shared-host builds and
checks overlap some attempts. These are memory observations, not throughput
claims, whole-generator bounds, live capacity qualification, or repairs for
historical generator stalls. The planned long live workload remains open.

Final review also found #1243 in the unchanged unexpected-sender branch.
The per-recipient misroute count included every receipt, but the reason counted
each stream once. The first-key regression initially preserved that old count.
The corrected regression fails red with two receipts and reason count one.
The repair uses the existing weighted sequence accumulator to count all raw
receipts while retaining the first key. Controls cover unknown, self, and
cross-room senders; repeated arrivals; zero and full-width first sequences;
and all three delivery classes. Each case writes and reads raw delivery
artifacts and compares the complete recomputed summary and records.
The valid/invalid verdict and server routing do not change.

## Lazy sparse coverage and metrics history sizing (#775, #636)

On base `c5272199`, each arrival stream retains an empty tree header even when
its receipts form one contiguous range. The candidate stores that header only
after the first hole. Positive inline coordinates use `NonZeroU64`; zero is
still recorded separately for duplicate and ordering checks. A repaired hole
returns to inline coverage and retains the allocated tree for later reuse.
Arrival state falls from 136 to 112 bytes on this ARM64 host. Sparse streams
pay one extra allocation for their tree header.

Matched fresh debug processes use the same profiling fixture and run in
baseline/candidate/candidate/baseline order. Each cell retains 999 rooms,
239,760 streams, and 100 distinct arrivals per stream. The invalid cell adds
all three violation classes to every stream. The fragmented cell offers
only even sequences, retaining 100 ranges per stream. No workload, raw-event
budget, verdict, or replay rule changes.

| Cell | Baseline peak RSS KiB | Candidate peak RSS KiB |
| --- | --- | --- |
| Ordered | 72,648 / 72,808 | 61,996 / 62,572 |
| Three violation classes | 87,852 / 87,980 | 77,868 / 77,804 |
| 100 sparse ranges per stream | 967,596 / 967,852 | 965,348 / 965,228 |

The sparse case shows little total-memory benefit. All ranges remain exact;
the candidate does not discard holes to get its result. Ordered insertion
takes 1.51–1.70 seconds in the baseline and 1.54–2.25 seconds in the candidate.
Invalid insertion takes 1.43–1.97 versus 1.69–1.97 seconds. Fragmented insertion
takes 54.95–65.93 versus 47.83–51.61 seconds. Shared-host timing and debug code
limit these observations. This is a memory tradeoff, not a general speed claim.

Independent range-triple and position-set controls preserve overlap rejection,
adjacent bridges, zero and full-width sequences, duplicates, ordering, first
holes, and repeated fragment/repair cycles. The unexpected-sender matrix still
compares complete raw-artifact replay summaries. Whole-generator bounds and
the planned long live cell remain open under #775.

The metrics response path now sizes history from newest to oldest and stops
after the first excluded sample. It no longer sizes every discarded sample
or retains a sample-size vector. The initial full-response count and the
exact truncation policy remain. A still-oversized response reuses its final
count for the fallback marker. Independent serialized-suffix controls check
complete response equality, including escapes, Unicode, mixed values, near-cap
histories, and an oversized envelope.

The matched metrics fixture has 720 history samples with 65,536 padding bytes
each. Every arm retains the newest 15 samples, reports 705 dropped samples,
and produces 983,560 JSON bytes. Baseline truncation takes 4.438 / 3.479 seconds;
the candidate takes 1.669 / 1.610 seconds. Process peaks are 115,648 / 115,416
versus 114,776 / 115,024 KiB. These debug measurements show less sizing work
on this fixture. They do not establish live relay throughput or a meaningful
whole-response memory reduction.

Source and binary evidence:

- Baseline source: `c5272199` with the common isolated profiling fixtures.
- Arrival baseline SHA-256: `bbbddb8ee52d8e15026b4fef3579087edd8376e4e8e25b019539381827f77e8a`.
- Arrival candidate SHA-256: `b5754343c942d15ef58a3c12ef9bf154fbf0af5fbb4d38bea3d9a8669347ba4f`.
- Metrics baseline SHA-256: `f20d2ede74c7262fc14857517b895ab22df98417d57a84d117c19651a294d49a`.
- Metrics candidate SHA-256: `8a03894967d6840be8dd8db4444c16a3f1c6f5b10c1284f20da4418d49135eba`.

The qualified cohort uses a bounded-memory launcher and `wait4`. All attempts
remain in ignored `progress/session-549/`. The first launcher hashed whole
binaries into memory before spawning children; inherited peak RSS invalidates
its 140,120 KiB small-cell peaks. Those raw attempts remain retained. Initial
insertion times span 1.43–1.74 seconds for ordered streams, 1.66–1.90 seconds
for invalid streams, and 41.82–66.76 seconds for fragmented streams. Initial
history truncation takes 5.152–7.528 seconds in the baseline and 2.238–2.258
seconds in the candidate. No local cargo work overlaps either measurement
cohort. The host is shared; these are component experiments, not server
capacity qualification. External Rust, .NET, and Godot SDKs need no changes
for these internal metrics and capacity-tool changes.

## Borrowed stream contracts (#775, #636)

On base `18cadb5d`, each arrival record copies immutable churn closure and
snapshot floor values. Borrowing them from the summary's fixed churn views
reduces the ARM64 record from 112 to 96 bytes without another allocation.
The views outlive the arrival map. Invalid streams retain their separate
contract state. No coordinate, offered event, raw budget, or verdict changes.

The unchanged `generator_arrival_state_memory_profile` fixture runs in fresh
debug processes in baseline/candidate/candidate/baseline order. The ordered
and invalid cells retain 239,760 streams at 999 rooms. Each stream has 100
distinct positive arrivals; the invalid cell adds all three violation classes.
The fragmented cell retains 24,000 streams at 100 rooms with 100 separate
ranges per stream. The table reports in-process retained RSS, not peak RSS.

| Cell | Baseline retained bytes | Candidate retained bytes |
| --- | --- | --- |
| Ordered | 63,176,704 / 63,180,800 | 56,082,432 / 56,082,432 |
| Three violation classes | 78,659,584 / 78,655,488 | 71,618,560 / 71,622,656 |
| 100 sparse ranges per stream | 107,094,016 / 107,085,824 | 106,389,504 / 106,389,504 |

Ordered insertion takes 1.12–1.39 seconds on the base and 1.08 seconds on
the candidate. Invalid insertion takes 1.17–1.25 versus 1.15–1.17 seconds.
Fragmented insertion takes 3.67–5.07 versus 4.03–4.38 seconds. Shared-host
scheduling and debug code limit these timings. No live throughput claim follows.
The sparse cell's remaining range storage dominates its smaller saving.

Binary SHA-256 values:

- Baseline: `5b6b50a0f7785ab00972d051920d0dfc29ca48dcab032aae50cea71daee96f1a`.
- Candidate: `973aa685b3a14e42f61f29c58d50daeca9f1d025da4c709e05aa2bbfd71dc393`.

All attempts remain in ignored `progress/session-550/`. All 40 scoped oracle
controls pass, including exact replay, churn, malformed-stream classification,
duplicate/order checks, and full-width sequence cases. This isolates arrival
storage; it does not bound the whole generator, qualify the long live cell,
or explain the historical generator stalls.

## Retain first-arrival keys only for rejected streams (#775, #636)

Base `67725d67` stores the first raw sequence in every arrival record. Only
opaque and unexpected-sender classifications use that field. These streams now
record each rejection in the existing violation accumulator, which retains
its exact raw first key. Normal streams keep no extra first-key field.
The ARM64 record falls from 96 to 88 bytes. Ordered streams still allocate
no violation state. All raw evidence remains available for artifact replay.

The unchanged arrival-state fixture runs in fresh debug processes in
baseline/candidate/candidate/baseline order. Every cell retains 239,760 streams
at 999 rooms and 100 distinct positive arrivals per stream. The invalid cell
adds three violation classes. The sparse cell retains 100 ranges per stream.
These are in-process retained RSS observations, not peaks.

| Cell | Baseline retained bytes | Candidate retained bytes |
| --- | --- | --- |
| Ordered | 56,229,888 / 56,225,792 | 52,727,808 / 52,731,904 |
| Three violation classes | 71,766,016 / 71,757,824 | 68,272,128 / 68,268,032 |
| 100 sparse ranges per stream | 981,008,384 / 980,992,000 | 977,510,400 / 977,510,400 |

The sparse cell is larger than the prior session's 100-room cell; compare only
the matched rows above. Range storage dominates that cell. Compiler work and
other shared-host activity overlap parts of this cohort, so no timing or live
throughput conclusion follows. Binary SHA-256 values:

- Baseline: `973aa685b3a14e42f61f29c58d50daeca9f1d025da4c709e05aa2bbfd71dc393`.
- Candidate: `3367f2511e8709826f85cfa838657bf1224d4327bbdc45bb144088df9e78ed9b`.

The candidate also bounds completeness to the recorded sender tail (#1252).
That separate correctness repair preserves raw invalid arrivals and their
exact duplicate, ordering, and first-offender evidence. All 46 focused oracle
and artifact controls pass. The former unbounded accounting fails both new
full-summary controls; a full-width opaque sequence panics during aggregation.
This is component progress. It does not bound the whole generator, qualify the
planned long live workload, or explain the historical generator stalls.

## Derive receipt totals from exact arrival evidence (#775, #636)

Base `a3b34167` retains both total and unique receipt counts in each arrival
record. The exact duplicate accumulator already supplies their difference.
The oracle now derives each stream's total as unique plus duplicate arrivals.
Gap-only streams still have zero receipts. Zero, full-width, opaque, unknown,
and repeated coordinates retain their original classification and first keys.
Raw records and replay formats do not change.

The ARM64 arrival record falls from 88 to 80 bytes. The existing independent
arrival-order control also checks each derived total against its raw input
length. All 60 scoped oracle and artifact controls pass, including malformed
senders, gap-only streams, churn, receipt bounds, and exact summary replay.

The unchanged arrival-state fixture runs in fresh debug processes in
baseline/candidate/candidate/baseline order. Each cell retains 239,760 streams
at 999 rooms and 100 positive arrivals per stream. The invalid cell adds
three violation classes. The sparse cell retains 100 ranges per stream.
These are retained RSS observations, not peak or whole-generator bounds.

| Cell | Baseline retained bytes | Candidate retained bytes |
| --- | --- | --- |
| Ordered | 52,727,808 / 52,731,904 | 51,429,376 / 51,560,448 |
| Three violation classes | 68,268,032 / 68,272,128 | 67,297,280 / 67,235,840 |
| 100 sparse ranges per stream | 977,506,304 / 977,510,400 | 976,195,584 / 975,880,192 |

Binary SHA-256 values:

- Baseline: `3367f2511e8709826f85cfa838657bf1224d4327bbdc45bb144088df9e78ed9b`.
- Candidate: `7914419d74947cffd30499b3d4dcd3d690bf251523894dbf8a67242bd7281bac`.

All attempts remain in ignored `progress/session-552/`. Live gameplay probes
and compiler work overlap this cohort. No timing or throughput claim follows.
Sparse range storage still dominates the largest cell. Whole-generator memory
qualification and the planned ten-minute live workload remain open in #775.

## Size latency counters per recipient (#775, #636)

Base `e0ad4099` sizes every recipient histogram from the busiest recipient's
raw receipt count. One noisy peer can widen every histogram. The oracle now
uses each recipient's own raw count. Duplicates, malformed coordinates,
self-echoes, and opaque leaks still count toward that bound. Unknown recipients
still contribute to aggregate latency. Aggregate counters remain 64-bit.
Delivery-stream and churn-view scratch is released before histogram allocation.
Artifact formats and summary values do not change.

An independent 64-bit histogram control compares aggregate and per-recipient
statistics at 255, 256, 65,535, and 65,536 raw arrivals. Existing controls retain
warm-up, unknown senders, malformed receipts, full-width timestamps, exact
violation keys, and artifact replay. All 61 scoped oracle/artifact controls pass.

The new `generator_skewed_latency_memory_profile` retains 1,000 histograms.
One receives 65,536 samples; each other peer receives 255 samples. Both modes
receive identical samples. The uniform control uses 32-bit counters everywhere;
the candidate uses 32-bit counters for the busy peer and 8-bit counters elsewhere.
Fresh debug processes run control/candidate/candidate/control on ARM64:

| Observation | Uniform control | Per-recipient counters |
| --- | --- | --- |
| HDR bucket bytes | 45,056,000 | 11,297,792 |
| Retained RSS bytes | 60,682,240 / 60,686,336 | 24,580,096 / 24,580,096 |
| Statistics checksum | 3,585,597,281 | 3,585,597,281 |

Run the ignored profile with `CAPACITY_SKEW_PROBE_INDIVIDUAL=0` or `1`.
These are component retained-memory observations, not whole-generator peaks.
Other host work overlaps the cohort; no timing or throughput conclusion follows.
Raw send and receipt storage, sparse coverage, and long live qualification
remain open in #775. All attempts remain in ignored `progress/session-553/`.

## Promote latency buckets only when full (#775, #636)

Base `98a501fa` sizes each recipient histogram from its raw receipt count.
The new accumulator starts with 8-bit counters. It promotes the whole histogram
before an actual bucket fills, preserving every bucket and the exact raw maximum.
The aggregate stays 64-bit. The oracle no longer retains a separate recipient-count
map for histogram sizing. Raw events, invalidations, offered work, and replay stay unchanged.

Red-first hot-bucket controls expose saturation without promotion. The candidate
matches independent 64-bit statistics across 255/256 and 65,535/65,536 arrivals,
zero and full-width sample values, mixed buckets, and values sharing one HDR bucket.
A weighted control crosses the 32-bit boundary without billions of iterations.
All final oracle/artifact controls retain exact raw replay and delivery violations.

The ignored `generator_distributed_latency_memory_profile` retains 1,000 histograms.
Each receives 65,536 samples spread across 1,024 values. The static control selects
32-bit counters from the receipt total and writes without a saturation check.
The candidate retains 8-bit counters because no bucket fills. Four fresh ARM64
optimized processes run control/candidate/candidate/control:

| Observation | Static control | Adaptive counters |
| --- | --- | --- |
| HDR bucket bytes | 45,056,000 | 11,264,000 |
| Retained RSS bytes | 56,586,240 / 56,586,240 | 20,144,128 / 20,144,128 |
| Histogram fill seconds | 0.254 / 0.230 | 0.428 / 0.419 |
| Statistics checksum | 3,670,269,000 | 3,670,269,000 |

Set `CAPACITY_DISTRIBUTED_ADAPTIVE=0` or `1` to reproduce the component comparison.
The optimized binary SHA-256 is
`a600b508621356f7bb28625fe31a210d8998f1a2f117b9a7bd5fd1c004d0ed51`.
The additional bucket check costs CPU: this is a memory tradeoff, not a speed gain.
Earlier debug cohorts also show the extra cost; their initial control retained
the same saturation check as the candidate. All cohorts remain recorded.
Concentrated traffic still requires wider counters and briefly holds old and new
storage during promotion. These observations do not bound whole-generator peaks
or establish live throughput. The ten-minute live cell and raw-event growth
remain open. All attempts remain in ignored `progress/session-554/`.

## Reduce adaptive histogram work (#775, #636)

The adaptive accumulator now checks its exact raw maximum before calculating an
HDR equivalent range. Samples below that maximum keep the same bucket lookup.
Samples above it retain the equivalent-bucket guard, including full-width tails.
Promotion allocates the source histogram's range once before copying counts.
Counter widths, raw maxima, every bucket, and summary/replay rules stay unchanged.

A new independent 64-bit control compares every retained bucket after a low
bucket fills beneath sparse tails extending to `u64::MAX`. Existing controls
retain equivalent values, 8/16/32-bit promotion boundaries, malformed receipts,
exact delivery violations, and artifact replay. All 71 selected oracle, artifact,
scheduling, and lag-warning controls pass.

The unchanged distributed profile retains 1,000 histograms, each with 65,536
samples over 1,024 values. Fresh optimized ARM64 processes run baseline,
candidate, candidate, baseline:

| Observation | Baseline | Candidate |
| --- | --- | --- |
| Fill microseconds | 372,120 / 385,766 | 333,933 / 351,195 |
| HDR bucket bytes | 11,264,000 | 11,264,000 |
| Retained RSS bytes | 20,033,536 / 20,037,632 | 20,082,688 / 20,074,496 |
| Statistics checksum | 3,670,269,000 | 3,670,269,000 |

This measures component fill cost and retained storage. It does not measure live
throughput or remove the wider-counter memory/CPU tradeoff. Baseline binary:
`a600b508621356f7bb28625fe31a210d8998f1a2f117b9a7bd5fd1c004d0ed51`.
Measured candidate:
`fc5ec2fe9f79e1fb9dda2b0e6c07cbf27c2b56515e15c20b08c923b0d3f836ef`.
The later lag-worker diagnostics do not run in this ignored component profile.
Reproduce with `generator_distributed_latency_memory_profile` and
`CAPACITY_DISTRIBUTED_ADAPTIVE=1`. All cohorts remain in `progress/session-555/`.

## Retain the long-cell scheduling failure (#1009, #775)

Run `0549c651-e7d9-4de0-9457-d626e32b891d` keeps the original one-room,
16-player, 60 sends/s per sender, 96-byte, seed-1 v3 JSON reliable workload.
It uses release binaries, four generator workers, 120 seconds of warm-up,
600 seconds of measurement, and the original 250 ms lag bound. No local Cargo
build or test command overlaps collection. The ARM64 WSL2 host remains shared.

The attempt is invalid. It schedules 691,232 sends, completes 582,016, retains
109,216 unsent, and receives all 8,730,240 owed deliveries with zero outstanding.
All 16 senders stop before sequence 36,376, at observed times
607,021,881-607,022,725 us. Before-write lag reaches 758,373 us. Completed sends
have a separate maximum lag of 24,196 us; that statistic does not erase the
refused-send failure. Replay matches, and the independent streaming audit checks
every send and all 240 unique ordered recipient/sender prefixes.

The ledger is 1,670,182,448 bytes, SHA-256
`8492c7349226a4b89679f89c27ec2e28f693fc9650a38774c87e72721b7c5c98`.
Registered source snapshots and both binary identities match. The observed
child-process peak is 601,300 KiB. This is the completed prefix plus validation
and replay, not a bound for the full planned workload or a 999-room run.

The external observer retains 7,905 samples. Its largest gap is 5.786 seconds,
and no Cargo/rustc/clippy process is observed. CPU-tick alignment brackets the
workload epoch within 108.307 ms. The broad crossing window records 0.33 seconds
of generator CPU and a 785.810 ms runqueue-wait increase on one worker. Internal
samples at 605,046,612-607,023,126 us record only 0.06 seconds of generator CPU
and 0.17 seconds of server CPU. This attempt does not repeat the earlier observed
server CPU burst. The scheduler-enable switch remains unavailable. These raw
thread counters do not locate an individual async task or prove a cause.

New lag warnings capture the reporting Linux worker's TID, start-time ticks,
state, and scheduling counters. Off Linux they retain null. The snapshot runs
only after a confirmed lag breach; normal sends keep their previous path.
It identifies the worker executing the report, not that task's earlier worker
residency. Live controls match the reporting thread to the interval identity.
The original long attempt predates this added warning field. Its failed history
and all artifacts remain in `progress/session-555/release-long/`.

### Final-source attempt with reporting-worker evidence

Run `dc8f6a13-dd52-4075-9e7f-53e96e9eb3fd` repeats the original shape and bound
with the new warning fields. It is also invalid. It completes 375,549 sends,
retains 315,683 unsent, and receives all 5,633,235 owed deliveries with zero
outstanding. Replay and the independent streaming audit again match every raw
send and all 240 ordered recipient/sender prefixes. All registered source and
binary identities match. The run takes 793.974 seconds, including export/replay.

Ten before-write and two completed-write warnings span
194,150,214-194,260,075 us. The first before-write breach is 251,590 us for
`r0p8` sequence 11,633. Recorded lag later reaches 361,600 us. All four reporting
worker identities match collected interval snapshots by TID and start-time ticks.
The first reporting worker is TID 1595153. In the broad aligned crossing window,
it adds 132.391 ms of runtime and 77.263 ms of runqueue wait. These observations
do not establish where that async task waited. Snapshot and warning work follows
a confirmed breach and can affect later reports; its counters are not atomic with
`observed_us`.

The observer retains 7,603 samples, with a largest gap of 461.359 ms and no
observed Cargo/rustc/clippy process. CPU-tick alignment brackets the workload
epoch within 118.137 ms. Child peak RSS is 393,932 KiB. The two attempts retain
different completed prefixes, so their peaks do not prove a memory reduction.
Both preserve their original offered schedules and explicit unsent work.

The ledger is 1,075,370,640 bytes, SHA-256
`e0416ae85cb414b53b1927a10fb7ec8be1b80a6277ee229ddedfa2bb9f20ac01`.
Generator binary:
`b91bd568f07c36889279b3551769d402657eeb18d18b9e58510006be4d4e8688`.
Server binary:
`82dddf9125488a570943073b9f9cccbd706595c47030f31dd3abbc61d6717c68`.
All evidence remains in `progress/session-555/release-long-worker/`.
Neither attempt qualifies the full planned ten-minute cell. The physical stall
cause, task-level scheduling evidence, and whole-workload memory acceptance remain
open in #1009/#775.

## Borrow capacity receipt identities (#775, #636)

The capacity receiver previously copied `ledger_sender` from each parsed JSON
value, compared it with the shared sender registry, then dropped the copy. It
now borrows that field for the comparison. Recorded receipts still retain the
registry's shared identity. The owned ledger helper keeps its existing API.
The detector preserves unknown senders, malformed identities, incarnation
lookup, sequence limits, raw events, and exact replay.

A focused table compares the borrowed reader with the original algorithm and
checks that valid names point into the source value. Cases include malformed
fields, empty and Unicode names, escaped text, and `u64::MAX`. The existing
inbound control also checks forged senders, unknown players, absent ledger
fields, and v2 sequence overflow.

An isolated allocation probe calls the actual helper one million times with
three fixed parsed values. Each value supplies a valid name and sequence; the
probe uses the original owned extraction as its control. Each fresh process
checks the same checksum, 5,999,998. The probe uses `stats_alloc`, an optimized
probe body, and the existing debug dependency artifacts on the shared ARM64
WSL2 host. ABBA run order is owned, borrowed, borrowed, owned.

| Reader | Allocation calls | Allocated bytes | Elapsed us |
| --- | --- | --- | --- |
| Owned | 1,000,000 | 5,999,998 | 190,857 / 184,570 |
| Borrowed | 0 | 0 | 157,400 / 168,304 |

This measures field extraction only. It does not measure whole-frame parsing,
live relay throughput, whole-generator memory, or the cause of #1009 stalls.
The original planned workload owes 10,368,480 receipts; removing one transient
name copy per valid receipt does not prove that workload can finish. Offered
work, exact receipt requirements, durations, and the lag bound stay unchanged.

The probe source, executable, and all four observations remain in ignored
`progress/session-556/extract-profile{.rs,,-abba.log}`. Probe SHA-256 is
`3428ed236e578dc2ad923e5400abacb52bcb73acda94aac69d80e36478f0046c`.
Run `borrowed_ledger_fields_keep_exact_identity_without_copying` and
`unidentified_game_data_keeps_byte_evidence_without_invented_receipts` in the
`capacity_runner` target for the retained semantic controls.

## Matched full long-cell controls (#775, #1009)

Session 556 registered two sequential attempts: the retained owned-name baseline,
then the borrowed-name candidate. Both use one room, 16 players, 60 sends/s per
player, 96-byte application values, seed 1, v3 JSON reliable delivery, 120 seconds
of warm-up, and 600 seconds of measurement. The lag bound remains 250,000 us.
The original offer is 691,232 sends and 10,368,480 recipient deliveries.
The session ran no builds or other live workloads during either attempt.
The ARM64 WSL2 host remained shared and unconstrained.

Both attempts complete every scheduled send and receipt with no unsent work,
outstanding delivery, missing value, duplicate, misroute, or ordering defect.
Exact artifact replay and a separate full ledger scan pass for each attempt.
All 240 sender-recipient streams contain each expected sequence once, in order.
Peak generator RSS covers collection, analysis, export, and replay.

| Generator | Maximum lag us | Lag p99 us | Peak RSS KiB | Total seconds |
| --- | --- | --- | --- | --- |
| Owned baseline | 71,963 | 2,708 | 711,212 | 858.09 |
| Borrowed candidate | 241,407 | 2,252 | 710,980 | 861.26 |

The baseline generator SHA-256 is
`b91bd568f07c36889279b3551769d402657eeb18d18b9e58510006be4d4e8688`.
The candidate generator SHA-256 is
`0a64368fc42645ccc0caab53477ffc4f5fd6c546eaa7ec9ecea8fc354b23151b`.
The baseline delivery ledger SHA-256 is
`53df2281ce01af19dc1f631f666e81ff878df08f3ab140f9a9c7f41749b4c338`.
The candidate delivery ledger SHA-256 is
`93628657d6e239aa2381c623158aaf1ada7002621394ff50637400f377669741`.
Both attempts use server SHA-256
`82dddf9125488a570943073b9f9cccbd706595c47030f31dd3abbc61d6717c68`.
Registrations, source snapshots, process observations, exact ledgers, summaries,
and audits remain in ignored `progress/session-556/release-long-{baseline,borrowed}/`.

The final audit compares each actual manifest with the original workload and
server overlay. It excludes only the artifact destination and room-code prefix,
which the runner derives from each fresh run ID. It retains both identifiers.
The first audit stopped on that prefix difference; source inspection established
that it is a run identity rather than a change in offered work.

These observations do not identify the cause of the earlier stalls. The original
invalid attempts remain invalid. A completed one-room cell does not establish
multi-room server capacity or a causal throughput gain from borrowed extraction.
The candidate's maximum lag is higher, and the observed RSS difference does not
establish a whole-generator memory improvement.

## Direct capacity replay decoding (#775, #636)

Session 557 profiles the retained tagged-enum receipt decoder before changing it.
Serde buffers the fields of each internally tagged event. Canonical send,
receipt, and gap rows now decode directly from the remaining JSON map after
the first tag. The decoder retains no field buffer. Reordered tags, extensions,
duplicate fields, and malformed rows keep the historical decoding paths.
Artifact output, identity pooling, arrival order, budgets, and oracle checks
stay unchanged.

A fresh-process release profile decodes one million canonical receipt rows.
Each process checks the same checksum, 253,645,750,000. ABBA order compares
the retained baseline with the final candidate on the same shared ARM64 host.

| Decoder | First elapsed us | Second elapsed us |
| --- | --- | --- |
| Tagged baseline | 575,876 | 558,560 |
| Direct candidate | 292,727 | 287,747 |

Separate `libmemusage` runs count whole-process allocator calls. The baseline
records 1,000,684 malloc calls and 1,000,055 realloc calls. The candidate records
684 malloc calls and 55 realloc calls. Their allocated byte totals are
512,125,213 and 125,514. Both include the test harness and fixture setup.
This removes one million malloc calls and one million realloc calls in this
component profile. It does not establish a lower retained-event footprint,
whole-run peak RSS, live relay latency, or a cause for historical generator stalls.
An earlier two-pass candidate removed the allocations but had mixed timing;
the final candidate uses one pass on canonical rows.

Run `artifacts::tests::generator_replay_decoder_profile` in the release
`capacity_runner` binary with `--exact --ignored --nocapture`. Run the
compatibility controls `replay_direct_dispatch_preserves_historical_values_and_errors`,
`replay_names_borrow_plain_text_and_preserve_escaped_identities`, and
`jsonl_readers_preserve_every_event_and_arrival_order` in the same target.
The differential control caught an early candidate accepting `1e400` in an
unknown field. The final decoder preserves the historical rejection.
The profile records remain in ignored `progress/session-557/`.

## Clock anchors for capacity lag reports (#1009)

Each over-bound send report now records `report_unix_ns` between run-relative
`report_started_us` and `report_finished_us`. The same bracket encloses the
reporting worker snapshot. These fields permit comparison with an independent
observer without estimating the run epoch from cumulative CPU ticks.
The report keeps the original intended, wake, preparation, and write times.
The anchor is read only after an over-bound observation. It does not add work
to ordinary sends or change invalidation and replay rules.

Wall time can step. Check its relation to the observer's monotonic clock across
the relevant samples before using the anchor. Null wall time remains unknown.
The reporting worker is the thread that records the warning, not proof of the
thread that previously polled the Tokio task. Thread counters remain cumulative;
match both TID and start-time ticks before taking differences.

Session 557 calibrates these fields with two sequential short controls on the
same fixed release generator and server. Each offers one room of 16 players,
60 sends/s, 96-byte values, two seconds of warm-up, and 15 measured seconds.
The lag bound remains 250,000 us. These are diagnostic controls, not replacements
for the original long workload.

| Control | Sent | Unsent | Receipts | Maximum lag us | Verdict |
| --- | --- | --- | --- | --- | --- |
| Uninterrupted | 16,336 | 0 | 245,040 | 9,041 | Valid |
| Generator stopped for 600 ms | 4,384 | 11,952 | 65,760 | 619,271 | Invalid |

Only the generator PID receives `SIGSTOP`; the server remains active. The
external observer records six stopped-state samples before `SIGCONT` resumes
that PID. All 16 senders then report lag before a write. Their wall/run-origin
brackets intersect over 51,290 ns. Each reporting worker matches an earlier
interval by both TID and start-time ticks. The independent full ledger scan
checks all 240 streams in each control. Every completed send has all 15 exact
receipts, zero outstanding deliveries, and equal artifact replay. The stopped
control remains invalid with its original unsent work.

The whole observer series has 1,450,014 ns of wall/monotonic offset variation.
An initial whole-series stability check fails. Its cause is unproved. The
relevant stop window, including one second on either side, varies by 7,799 ns.
The final calibration uses only that local window and retains the earlier
variation. This demonstrates observation of a known external process stop;
it does not explain the historical #1009 stall or identify Tokio task history.
Both controls have no observed build process. A short read-only ledger audit
and documentation work overlap the later two-room attempt; no other session
live workload or build overlaps that attempt.

## Retained two-room generator saturation (#775, #1009)

Session 557 registers one new two-room attempt on the shared ARM64 WSL2 host.
Each room has 16 players at 60 sends/s, 96-byte values, seed 1, v3 JSON reliable
delivery, 120 seconds of warm-up, and 600 measured seconds. The lag bound remains
250,000 us. This doubles the original room count; it does not replace the
original one-room workload. The planned offer is 1,382,464 sends and 20,736,960
recipient deliveries. Default record and replay-byte budgets stay unchanged.

Run `8ba7b3e5-92ee-4f90-a63f-7cc1ef87dcfe` remains invalid. It completes
1,022,090 sends and 15,331,350 receipts, retains 360,374 unsent sends, and has
zero outstanding deliveries. Its only summary invalidation is generator
saturation. All 32 senders report lag before a write near run offsets 532–534 s.
Reported lag ranges from 273,143 to 1,540,171 us. Completed sends have a separate
maximum lag of 224,348 us; that statistic excludes the failed before-write
attempts and must not be used to call this run valid.

Exact artifact replay matches the invalid summary. The process completes in
1,035.82 s, including collection, export, and replay. Peak generator RSS is
1,043,156 KiB. The ledger has 2,931,199,156 bytes. This incomplete offer does not
bound the memory needed for a completed two-room cell and is not a capacity point.
No passing replacement attempt is substituted for this failure.

A separate full ledger scan checks all 480 sender-recipient streams. It finds
every receipt owed by each completed send, in order, with no duplicate or
cross-room delivery. It also verifies epochs, stream stamps, byte sizes,
source and binary identities, and the actual registered workload. The ledger
SHA-256 is `52d4cf367911ffc9da1a809c753d8d3aad2f17fc8c2db33bc31502428dea5fce`.

The new report anchors have a common run-origin interval of 54,257 ns.
Each of the 32 reporting workers matches an earlier interval by TID and
start-time ticks. Report capture takes 54–354 us; these brackets do not include
subsequent stderr writes. The kernel schedstats enable switch is unavailable,
so the audit retains raw counters without claiming task-level scheduling history.
The independent observer has gaps of 549,447, 470,886, and 561,331 us in the
inspected window. Generator worker counters continue to advance. Across a wider
3.24 s bracket, process CPU advances by 68 ticks.

The sampled root cgroup has `cpu.max = max`, no throttle increments, and no
memory-event or memory-pressure increments in that bracket. Those observations
do not identify the initial delay. They do not exclude VM or host pauses,
page-fault work, lock waits, socket work, or later warning-output amplification.
The independent observer runs in the same VM. No session build or other live
session workload overlaps the attempt; read-only audits, docs, hooks, and network
operations do overlap. The host remains shared and unconstrained.

The fixed generator SHA-256 is
`bb4ef4f2ebfe8cf25e0dc785d01ef5edd0b7e13eda7069d102086063ee5c29db`.
The unchanged release server SHA-256 is
`82dddf9125488a570943073b9f9cccbd706595c47030f31dd3abbc61d6717c68`.
Registrations, source snapshots, all raw lag reports, process and worker samples,
manifest, ledger, replay result, and audits remain in ignored
`progress/session-557/two-room-candidate/`. Earlier invalid attempts remain invalid.

## Reuse outgoing capacity payload storage (#775, #636)

The live sender now retains one canonical application payload per sender. It
updates sequence and ASCII padding in place and still uses the protocol
serializer. Application-byte accounting measures the actual serialized frame;
it does not assume the configured target size. The sender-payload admission
budget still covers one application payload per sender, excluding serialization
copies, socket queues, server buffers, and validation records.

A same-binary release component control encodes one million 96-byte reliable
JSON frames through the old path and the reused path. Both checksums are
228,000,000. `libmemusage` records 9,000,629 versus 2,000,629 malloc calls and
864,207,175 versus 152,096,065 malloc bytes. Both paths record 1,000,031 realloc
calls and 128,006,523 realloc bytes. Reuse removes exactly seven million malloc
calls and 712,111,110 malloc bytes in this component. These are allocation-churn
measurements, not peak RSS or whole-generator throughput results.

The component binary SHA-256 is
`25ee1ca640012bc65b32668332e3c4bd319f1245bda6f802bda7e87d90a966ed`.
The temporary profiling test is not shipped. Its source, binary, hashes, raw
allocation logs, and results remain in ignored
`progress/session-559/capacity-ledger/`.

Differential controls preserve exact canonical frames across escaped and Unicode
sender names, decimal sequence boundaries through `u64::MAX`, backward sequence
changes, delivery classes, keys, JSON and opaque payloads, and payload sizes from
96 bytes to 16 KiB. A body-extension control requires actual byte accounting even
when the serialized body exceeds the target. Live exact-size/replay, opaque,
reconnect, and stopped-send controls pass. This does not attribute historical
stalls (#1009, #1127) to allocation work. Previous invalid runs remain invalid.

## Share receipt admission and budget observation (#636, #775, #1009)

The live collector now returns the receive-budget state from receipt admission
under the existing event-log mutex. A valid receipt no longer reacquires that
mutex just to inspect the same sticky budget. The result describes that admission;
another producer can cross the budget after unlock. Every later admission still
checks the budget, and the existing notification and joined-producer shutdown
remain active. The first crossing record and exact unretained count remain intact.

The release component profile uses four pre-spawned barrier workers and one
million preallocated receipt slots. Each fresh process retains every sequence
from 0 through 999,999 exactly once, with checksum 499,999,500,000. The same binary
compares the fused path with an additional separate budget check. The latter
measures the incremental second-lock cost; it also executes the new in-lock
budget observation, so it is not the exact old implementation.

The quiet ABBA/BAAB cohort records separate-check times of
173,362 / 163,459 / 181,650 / 163,233 us and fused times of
127,004 / 128,576 / 130,261 / 137,162 us. Median component time falls from
168,410.5 to 129,418.5 us, or 23.2%. All runs retain one million slots. The
binary SHA-256 is
`e7c57faa7ea4a88ff668de4f38939f3606edd8763b58b01f4806a453748d1662`.
The host remains shared. An earlier cohort that overlaps native lint compilation
is retained separately and does not support the quiet timing claim.

The checked-in ignored `receipt_collection_lock_profile` control reproduces
this component comparison. Set `CAPACITY_RECEIPT_SEPARATE_CHECK=1` for the extra
lock. Raw results and the fixed binary remain in ignored
`progress/session-560/receipt-cohort-quiet/` and `progress/session-560/receipt-profile`.
Focused budget, timed-collection, concurrent-stop, live exact-size/replay,
reconnect, and opaque-format controls pass. This reduces collection work; it
does not reduce retained receipt memory, prove full-generator throughput, or
explain historical stalls. Previous invalid attempts remain invalid.

## First-breach receipt timing in a two-room diagnostic (#1009, #775)

Run `93bcd905-ed1f-42e3-9409-5700f653df50` enables the existing opt-in receipt
stage timing and first accepted lag-prefix capture. It retains two rooms of
16 players, 60 sends/s/player, 96-byte reliable v3 JSON bodies, seed 1, four
runtime workers, 120 s warm-up, 600 s measurement, the default budgets, and the
250,000 us lag bound. Timing adds clock reads and bookkeeping. This diagnostic
is not a matched throughput comparison with earlier timing-disabled attempts.

The run is **INVALID**. It completes 263,328 of 1,382,464 scheduled sends and
retains 1,119,136 unsent sends. All 3,949,920 owed receipts arrive, with zero
outstanding or gap-covered deliveries. Thirty-two before-write reports and one
completed-write report span 137.499–138.680 s, with lag from 348,628 to
1,519,293 us. Both invalidation reasons are generator saturation. No workload
reduction, threshold change, or replacement retry makes this attempt valid.

The first accepted prefix captures 3,949,440 completed receipt admissions at
137.499518 s relative to the workload epoch, before its warning serialization.
Its longest measured acquisition wait is 47,465,533 ns. Its longest measured
lock hold is 29,395,113 ns, and its longest push is 29,393,312 ns. Those maxima
occur much earlier, near 30–32 s after EventLog construction. The capture
request-to-acquisition interval is 900 ns. Final aggregates cover all 3,949,920
receipts and retain the same maxima.

No completed measured receipt acquisition or hold in that prefix reaches the
250 ms bound. This narrows the single-long-receipt-stage hypothesis for this
attempt. It does not exclude cumulative shorter waits, unfinished operations
at capture, other mutex owners, unmeasured final bookkeeping, or scheduling and
host pauses. Every stage duration includes descheduling. The first accepted
capture is not guaranteed to be the earliest request or exact lag crossing.

The report clock brackets share a 36,548 ns origin interval. In the wider
3.346 s observer bracket, wall/monotonic offset variation is 1,201 ns and the
largest observer gap is 515.490 ms. Process CPU advances 86 ticks, minor faults
advance 439, and major faults do not advance. Sampled cgroup throttle and
memory-event counters do not advance. Reporting worker identities match earlier
interval samples. These observations do not identify the physical cause.

Normal lifecycle, export, and exact replay finish in 774.24 s. An independent
full ledger scan verifies all 480 streams, exact completed-send receipt counts,
order, epochs, routing, and recorded sizes. Peak RSS is 281,920 KiB for this
incomplete offer; it does not bound full two-room memory or server capacity.
The ledger is 745,729,248 bytes with SHA-256
`7425cc0a4d0e91550a001f06e1e1b8b594d76e6b64560eddf3502a6c5032978b`.
The receipt timing sidecar SHA-256 is
`df1f937e806cc88c96e6827c60f938160924db7b83cd40874e985c723c913032`.
The generator is the fixed component binary above; the unchanged server SHA-256
is `82dddf9125488a570943073b9f9cccbd706595c47030f31dd3abbc61d6717c68`.

Registration, source snapshots, raw reports, 7,307 observer samples, timings,
manifest, ledger, replay, and audit remain in ignored
`progress/session-560/two-room-final/`. No session builds or other local live
workloads overlap. Brief docs, lint, hook, git, and network operations do overlap;
the host remains shared. Native admission tests start only after this process
exits. Earlier failed attempts remain unchanged. Historical causes and the full
memory bound remain open.

## Compact room churn indices (#775, #636)

The room churn view retained one pointer per event and sorted those pointers
stably by timestamp. The new index retains four-byte raw offsets when the
source length fits `u32`. Larger explicitly admitted histories keep native-width
offsets. Both paths keep stable timestamp order and visit the viewer's own
events first at each timestamp. No record, deadline, gap, or replay rule changes.

The portable ignored control is
`oracle::coverage_tests::generator_room_churn_index_memory_profile` in the
`capacity_runner` target. `CAPACITY_ROOM_CHURN_STABLE=1` selects the former
pointer implementation. Both modes use the same one-million-event input and
an order-sensitive raw-position checksum. On this ARM64 host, retained index
storage falls from 8,388,608 to 4,194,304 bytes. Both checksums are
`4894385488969092582`. Nine focused controls preserve exact raw identity,
compact and wide indices, Unicode/empty names, absent rooms, tied timestamps,
closed epochs, snapshot tails, and invalid evidence.

A same-binary glibc `libmemusage.so` comparison reports total heap allocation
of 137,999,924 bytes for the pointer control and 129,805,707 for the compact
index. Whole-process peak heap remains 121,519,089 bytes in both modes because
raw-event setup dominates this fixture. This is not a peak-RSS reduction claim.
Uninstrumented local index/view time is 0.71–0.76 seconds for the pointer
control and 0.80–0.85 seconds for the compact index. These debug timings show
a CPU cost; they do not establish server throughput or a capacity limit.

Scratch-free sort candidates were rejected after matched controls showed
roughly twice the sort/view time. The retained stable compact sort halves its
index and sort-buffer widths instead. All attempts remain local under
`progress/session-568/`; the portable control retains the comparison. Raw
record and oracle memory still need the broader #775 work and long-cell
qualification. This change does not complete that issue.

### Session 571 — share the summary relay index (#775, #636)

Baseline: `39d36c4a`. The summary already owns a sorted four-byte send-offset
index. Relay-block construction builds and sorts another offset vector per
sender incarnation for interleaved live records. The new path borrows slices
of the first index when each incarnation forms one contiguous group. Replays
with interleaved epochs retain the original independent construction. This
preserves duplicate tie order and every raw send and receipt.

The red control retains extra offsets for 3,000 sends over three peers and four
incarnations. The new path owns no additional offset array. An independent
4,096-history control compares every event pointer and completion count across
arbitrary epochs, duplicate keys, Unicode names and extreme sequence values.
Nine focused ledger, corruption, replay and real-socket controls pass.

A separate one-million-send component profile uses 64 interleaved senders and
16 incarnations. Both versions own a 4,001,536-byte send index and report 1,024
blocks with checksum 499,999,500,000. The original relay blocks own another
4,000,000 offset bytes; the shared blocks own zero. Debug construction samples
are 1,611,535 microseconds separately and 118,714 microseconds shared. These
single shared-host samples measure component work and storage. They do not
bound whole-generator RSS or establish a general speed ratio.

Server latency histograms separately reduce retained bucket storage from
20,971,520 to 3,145,728 bytes for 128 operations with five samples through 4 ms.
Precision, sample counts, metrics JSON and the five-minute clamp are unchanged.
See #1285 and the production correctness audit for the exact comparison.
The full workload, memory bound and historical generator stalls remain open.

### Planned raw event byte admission (#775, session 575)

Live capacity runs now check `CAPACITY_RUNNER_RAW_EVENT_BUDGET_BYTES` before
creating artifacts, building schedules, opening sockets or reserving event
vectors. The default is 1,073,741,824 bytes (1 GiB). Zero refuses admission.
An explicit positive override records the host's selected budget in the run
manifest. The default field is omitted, so old manifest bytes still round-trip.
Replay uses its existing host admission limits; a recorded live-run budget does
not replace them.

The check computes the full offered send and recipient receipt counts, using
the current host's `size_of::<SentEvent>()` and `size_of::<ReceiptEvent>()`.
Every multiplication and addition is checked. A record-count budget alone can
admit multiple GiB of raw rows. The new byte budget refuses that workload
before allocation and reports both required and permitted bytes. It never
reduces offered work. Hosts must explicitly provision and admit larger cells.

The budget covers planned raw send and receipt vectors only. Names, control
events, allocation overhead, indexes, histograms, payloads and socket buffers
need separate headroom. Excess inbound evidence retains the existing record
budget and fail-visible invalidation. This is not an RSS cap or proof that the
largest campaign workload fits a host.

The boundary controls compare the byte calculation against independently built
schedules, including the original one-room 16-player, 60 Hz, 120-second warm-up
and 600-second measured shape. They cover exact and one-byte-short admission,
zero, arithmetic overflow and explicit host overrides. Two rooms at that long
shape fit the old record-count default but exceed the new byte default. A real
short cell at its exact byte budget completes all delivery checks and produces
an identical replay summary. The negative control reached network admission
and wrote an invalid-run artifact before the runner called the new byte check;
the repaired control refuses before either side effect.

Whole-generator memory qualification and the largest ten-minute workload remain
open under #775. This change adds an explicit admission bound for the largest
planned raw allocations; it does not complete those acceptance items.

### Shared retained snapshot member names (#775, session 602)

Live and replayed churn snapshots now share exact member-name strings within
the run. Each sorted snapshot entry retains one shared-name pointer instead
of an owned String. Player identities and full sequence tails remain owned
per snapshot. Unknown, escaped and Unicode member names remain exact. The
live pool is released when records move out of the event log. Snapshot edits
cannot change another snapshot's tail or membership.

A fresh-process profile retains 15,984 snapshots of 16 members each (255,744
rows). Retained process RSS falls from 39,190,528 to 30,547,968 bytes. Both
sources write exactly 19,188,418 JSON bytes with SHA-256
`f7bd1e17bfa129ef0af1d62332bd67f1f60bacb67e7bedae466dd38d815f2c97`.
The older tree-map control remains available in the same profile. Sharing adds
construction work: this local sample rises from 83,256 to 343,678 microseconds.
This trades setup and replay work for retained memory; it does not claim a
speed improvement. Logs retain each attempt and source identity locally under
`progress/session-602/`.

Thirty-two selected all-feature capacity controls preserve snapshot identity
resolution, invalid evidence, churn ordering, budget invalidation and exact
replay. The new control checks shared-name ownership after event-log transfer
and artifact replay, plus independent tail mutation. The artifact schema and
all delivery checks stay unchanged. Whole-generator peak memory and the
planned ten-minute cell remain unqualified. Issue #775 stays open.

### Initial preparation evidence (#1355, session 604)

The runner writes `manifest.json` before any peer connects. Each planned peer
has one bounded lifecycle row, including peers that have not started or that
returned an initial error. `peer-progress.json` records all rows before arming
and after completion. Successful peers reuse their trackers during churn.

Each row names the clock for its stage and last completion. Preparation uses
a shared setup clock; workload stages use the immutable send/receipt epoch.
Initial connection/upgrade, negotiation writes and replies, and room-baseline
waits retain distinct stages. Each write has a 30-second deadline. Each room's
concurrent initial joins also share a six-step outer deadline; later rooms
receive their own setup budget. Setup does not consume the workload lag budget.

Dropping the owning preparation future writes partial `peer-progress.json`,
completed failures in `deliveries.jsonl`, and a `preparation.json` cancellation
marker with `workload_started=false`. It writes no successful `summary.json`.
A refusal is recorded when it returns, even if another peer remains pending.
Forced process termination cannot guarantee destructor-based file writes.

Held upgrade, negotiation and baseline controls retain every planned peer.
A mixed refused/held history preserves the exact completed error on cancellation.
Returned-error runs keep their invalid verdict and reproduce it on replay.
The unchanged room-replacement workload checks exact deliveries and tracker
continuity across workload clocks and incarnations. These preparation controls
do not explain the historical second-replacement wait in #1352. That issue
remains open. This adds no duration-dependent history or changed memory budget;
whole-generator memory qualification under #775 remains separate.

The preparation guard stays active through sampler construction and task arming.
It disarms only after publication of the workload epoch. Readiness failures
and timeouts stop and join all producers before partial artifacts are written.

### Owner-exit capture boundary (#1358, session 605)

Preparation cancellation artifacts describe partial state at owner exit. They
are not a quiesced producer census or an atomic snapshot across files. The
marker declares `capture_contract=partial_at_owner_exit` and
`producer_quiescence=not_guaranteed`. Each progress row and the event log are
read under their own locks. Concurrent producers can complete between reads.

The held-readiness control starts a peer waiting for the epoch and an auxiliary
whose readiness is held. It polls the owning arming future pending, drops that
future, and reads the artifacts before either producer returns. The exact
initial refusal and all planned peer rows survive. No workload epoch or success
summary exists. The owner drops both worker handles. Separate completion signals and task-state
handles prove both detached producers return after the capture.
Their two later records are derivative epoch-channel/readiness-channel closure
notices. The peer's later return flag is also absent from the earlier capture.
The control retains producer entry, owner cancellation, capture and return order.

This is the chosen cancellation-instant contract, with sequential partial reads;
fully quiesced capture is not required. Returned readiness errors and timeouts
still abort and join producers before returning. These controls do not identify
a server gameplay fault or explain the post-epoch replacement wait in #1352.

### Active-send evidence (#1352, session 606)

Each `peer-progress.json` row now includes `send` and `last_completed_send`.
`send` holds the most recent unfinished or failed attempt: sequence, incarnation,
intended time, stage and stage-start time. Stages distinguish scheduled waiting,
declared pause or stall, frame preparation, socket write and event recording.
Explicit lag, preparation and write failures keep their terminal stage. The last
completed send has a sequence, incarnation and completion time. Completion clears
`send` only after the exact sent event enters the ledger.

Send times use the workload clock. Lifecycle stages remain independent, so an
interrupted old-incarnation attempt can remain visible while the peer is offline
or reconnecting. These are task progress observations, not proof of remote receipt
or a packet capture. A canceled task retains its last phase and keeps
`task_returned=false`; the row does not claim the canceled future is still live.
Storage stays fixed per peer across workload duration and repeated churn.

Held-write cancellation retains the exact attempt and previous completion. The
stopped-generator histories retain lag and preparation failure stages through
continued inbound evidence and rejoin. The unchanged replacement workload checks
the final completion identity against its exact event ledger and preserves replay.
The original coverage workload, drain margin, lag limit and delivery assertions
stay unchanged. A passing control does not establish the historical cause of
issue #1352, which remains open.

### Concurrent transport-report fan-out (#636, session 688)

The complete production-handler fixture preserves exact payloads, recipients,
changed and duplicate reports, and the two scheduler-warming controls. It adds
31/32-member switch boundaries and a configured 255-member room. The default
room limit remains 100. The old large fan-out fails the new relative growth
ceiling; small-room savings remain independently required.

Shared snapshot admission saves one allocation and 48 bytes per changed report
on this ARM64 Linux host. Grouping large fan-outs removes additional per-recipient
combinator nodes. Both levels await all sends concurrently.

| Members | Old allocations | Grouped allocations | Old allocated bytes | Grouped allocated bytes |
| --- | ---: | ---: | ---: | ---: |
| 32 | 103 | 74 | 73,440 | 71,009 |
| 64 | 199 | 142 | 147,456 | 142,739 |
| 255 | 772 | 548 | 589,248 | 570,886 |

These paired rows retain shared snapshot admission on both sides. Grouped
reports have zero reallocations; old rows have four, six, and ten.

A separate debug qualification alternates 128 reports in each unchanged room
and scheduler cohort, verifying every receipt. A temporary timing observer adds
no production code. Three direct executable runs retain process user/system CPU
via `resource.getrusage(RUSAGE_CHILDREN)`. Ungrouped CPU seconds are
2.299/0.226, 2.344/0.215, and 2.744/0.273; grouped samples are 1.941/0.197,
1.907/0.172, and 1.929/0.202. These totals include setup, checks, and logging.
The warmed per-report wall medians across 372 post-warm samples are
483.15→367.30 µs at 32 members, 902.00→725.75 µs at 64, and
4,440.40→3,104.35 µs at 255. Both sources use the same fixture instrumentation;
only the grouping threshold changes. The ungrouped runs intentionally fail the
new allocation assertion after completing all exact receipt checks.

Retained binary SHA-256 values are ungrouped
`81ad92cee9b4e0a2881a0f39c0404bacec7f8aa89cb381110e2142b3226e16ac`
and grouped
`9bfb9656fb6e4bc1257dbe05c2539c393cab3d97e94790ef8cf5c91272a8ee3f`. The timing observer changes the fixture to
128 alternating reports, records each handler's `Instant` interval, and keeps
only its final allocation profile. Final checked-in source restores four reports
and contains no timing observer. These local debug samples do not establish
release throughput, network latency, or arbitrary-load CPU bounds. Small grouped
joins can repoll more pending futures than the old per-node scheduler. The
33-slow-recipient control checks concurrent grace deadlines across groups;
it does not measure production CPU under slow-peer load.

### Borrowed live player event serialization (#636, session 689)

The production socket path cloned `PlayerInfo` before removing fields omitted
from a recipient's protocol version. A v3 event could copy a large legacy
`Custom` value that never appeared in its output. The new projection borrows
visible fields and serializes through the same bounded JSON writer. Exhaustive
`PlayerInfo` destructuring requires review if the source type gains a field.

The fixture measures one event's prewrite materialization on ARM64 Linux with
`allocation-tracking`. It checks exact v2/v3 bytes for joined and reconnected
events with 0, 1,024 and 65,536 bytes of nested metadata. The source message and
expected bytes are prepared outside the measured region.

| v3 event, 65,536-byte metadata | Old allocations | Borrowed allocations | Old allocated bytes | Borrowed allocated bytes |
| --- | ---: | ---: | ---: | ---: |
| PlayerJoined | 8 | 2 | 66,505 | 280 |
| PlayerReconnected | 9 | 2 | 66,689 | 280 |

All three metadata sizes use two allocations and 280 bytes after repair. The
original projection fails the fixed two-allocation/512-byte bounds in
`a557c044`; the repair passes in `355b9ee8`. Output-required v2 metadata stays
serialized and is not subject to the hidden-metadata bound. The unit matrix
checks 72 exact field/envelope and frame-limit cases, including absent reconnect
snapshots. Live socket snapshot and reconnect controls pass in `cf9a2a68`.
These are component costs, not complete join cost, release throughput or server
capacity. Protocol control events remain JSON text for both gameplay encodings.

## Session 690 — small live transport-report fan-out

Existing campaign: #636. At the [session baseline](https://github.com/Ambiguous-Interactive/signal-fish-server/commit/26ba13822dd7af6d407a6699c0a9b5aad1d8cb8c),
three- and four-member rooms
allocate two temporary fan-out collections per changed transport report.
The exact-delivery allocation control now derives generic per-recipient cost
from five- and six-member rooms and requires the same two-allocation saving
for each one-, two-, and three-recipient path. Larger-room projections and
all exact message assertions remain in place.

The expanded control fails on the base implementation in Nextest
`85b7f42b-86af-4c25-aa3b-86e9ded51d33`. Fixed-size concurrent joins remove those collections.
On Linux ARM, three-member reports change from 11 allocations / 5,690 bytes
to 9 / 5,528; four-member reports change from 13 / 7,923 to 11 / 7,680.
Two-member and generic five- and six-member costs stay unchanged.
Both scheduler warm-up cohorts agree. Green control: Nextest
`2216f6a9-7b03-4c8b-a9a2-692478392538`.

This does not attribute the historical macOS allocation in #1436. That
investigation stays open. The original two-allocation single-recipient
requirement is preserved through the generic linear projection.

## Session 691 — room-operation refusal snapshots

Existing campaign: #636. Kick and ban validation cloned all stored players
before its first role decision and again after waiting for the target lifecycle.
It now reads compact policy first and a selected-member snapshot second.
These are the existing storage APIs; their adapter defaults preserve behavior.
The in-memory implementation avoids unrelated roster metadata copies.

The complete-handler control measures access, unban, kick and ban role refusals,
plus kick/ban absent-target refusals. It checks exact operation ID and error
code, one reply, unchanged room policy and unchanged peer metadata outside the
measured region. Each case runs at 2, 16 and 64 members with 0, 1,024 and 65,536
bytes of nested legacy metadata per stored non-host member.

The original kick role refusal grows from 23 allocations / 4,987 bytes to
24 / 70,523 at two members as metadata grows from empty to 65,536 bytes.
It fails the metadata-independent bound in Nextest
`abd27686-9446-4f16-a4a1-8ec89dda8c9b`. The final expanded control passes in
Nextest `ed63e95a-58f0-4ff1-9057-945aba6675b4`. At every room/metadata size:

| Complete refusal | Allocations | Allocated bytes |
| --- | ---: | ---: |
| SetRoomAccess: role | 10 | 1,816 |
| UnbanPlayer: role | 10 | 1,688 |
| KickPlayer: role | 13 | 3,472 |
| BanPlayer: role | 11 | 1,256 |
| KickPlayer: absent target | 14 | 3,591 |
| BanPlayer: absent target | 12 | 1,375 |

Access and unban each add one owned task allocation compared with their previous
9-allocation path. That cost preserves their stored decision, source order and
correlated result after observer cancellation (#1626). The kick/ban profiles
remain independent of unrelated room metadata. These are warmed Linux ARM64
debug allocation observations, not release throughput, network latency or a
node-capacity guarantee. No relay hot path changes.

## Session 692 — complete room-code rotation snapshots

Existing campaign: #636. The baseline is
[165d6910](https://github.com/Ambiguous-Interactive/signal-fish-server/commit/165d69100757982942a9f48752a50c43cbb39fa5).
The complete `RegenerateRoomCode` handler copied the full room before checking
its authority. Its successful storage write also returned a full room copy.
Both copies included unrelated players' stored connection metadata.

The refused-operation control fails on original source in Nextest
`325acf49-d9bf-4488-ace3-879d3c9e01a4`. With two members, increasing one member's
metadata from zero to 65,536 bytes raises allocation from 5,033 to 70,569 bytes.
After fixing the initial read, the new success control still fails in Nextest
`bd2b4535-9855-44d7-a296-ab76bc0bd788`: the successful handler rises from 7,085 to
72,621 bytes. This separately identifies the returned storage copy.

Read and write projections now return only room identity and authority.
The compact and full writes share one atomic registry, activity-clock and
session-record update. Existing storage adapters retain default methods that
call their full-room methods. They can override the projections to avoid copies.
The original full-room API stays available.

The final complete-handler control passes in Nextest
`6c400fb2-159c-4e23-b746-8cfdbd3bf8e7`. It includes 2, 16 and 64 members and
0, 1,024 and 65,536 bytes of connection metadata per unrelated member.
Every rotation checks its correlated result and the new registry entry.
It also checks the stored authority and metadata. Across all nine cells:

| Complete operation | Allocations | Allocated bytes |
| --- | ---: | ---: |
| Successful code rotation | 33 | 4,859 |
| Refused code rotation | 8 | 2,127 |

The control also retains all prior room-setting and seat-removal refusal cells.
These are warmed Linux ARM64 debug allocation measurements. They do not establish
release throughput or remote-network latency. The change affects server storage
and handler work; it does not change the wire schema or room-code behavior.

## Session 693 — authority-transfer membership projection

Existing campaign: #636. Baseline:
[d6ed7b0d](https://github.com/Ambiguous-Interactive/signal-fish-server/commit/d6ed7b0d0ec2e15f1b45d7d7dc1ce522f08c3730).
Transfer validation copied a selected PlayerInfo even though it needed only
membership presence and room authority. The complete-handler refusal control
fails on original source in Nextest `ca188ed2-67ef-4d53-8b09-2275e571ab88`: empty target metadata uses
2,105 allocated bytes; 65,536 bytes of metadata raises that to 67,641 bytes.
The retained source log records the full run identity.

`get_room_member_snapshot` now reads selected presence and authority under one
storage read lock. Existing adapters inherit a default that delegates to their
player snapshot. Their existing visibility and error behavior stays intact;
they can override the new method to remove metadata copies.

The final complete-handler control, Nextest `6d7c4e1c-42cf-4835-b2e2-28b3107b1b9a`, varies 2/16/64 stored
members and 0/1,024/65,536 bytes of nested metadata per player. Across all nine
refused-transfer cells, it uses 11 allocations and 2,320 allocated bytes.
Successful transfers use 27 allocations and 8,712 bytes across the same profiles.
The success control checks both personalized role events and the correlated
result. Refusal, final authority and all stored metadata remain exact. The earlier
profiles for room settings, code rotation and removal also pass.

The new owned validation task preserves correlated results and source ordering
when the observer is canceled (#1631). That task increases the fixed empty-input
byte cost while removing metadata-dependent growth. These are warmed Linux ARM64
debug observations. They do not establish release throughput, remote latency or
node capacity. The wire contract and gameplay relay paths do not change.

## Session 694 — delayed authority recovery skips survivor metadata

Existing campaign: #636. Baseline:
[51b54f31](https://github.com/Ambiguous-Interactive/signal-fish-server/commit/51b54f3120da8d1214ec2edb8195be6cce99f559).
A pending authority-clear publication copied the complete stored room merely
to check whether a successor had taken authority. Its production check now
uses the existing compact authority/member snapshot. Custom adapters retain
their existing default projection and can override it for compact reads.

The allocation control measures the complete production room-event enqueue,
storage recheck and exact AuthorityChanged delivery. It varies 2/16/64 members
and 0/1,024/65,536 bytes of nested legacy metadata per member. A restored
complete-room read fails the metadata-independent cost requirement in Nextest
`ea59f52c-dbcc-405a-9c8d-9d4bb4e29328`. In that control, the two-member case grows
from 8,573 bytes to 139,645 bytes. The 64-member case adds 4 MiB for metadata.
The fixed control passes in Nextest `534da8f6-4e59-4a96-9a6d-0a87f96e3dc4`.
Across metadata sizes it uses 6,392 bytes for two members, 31,256 for 16 and
122,680 for 64. It checks an actual finalized Mesh/WebRTC baseline before
measurement, exact notice recipients and unchanged stored metadata afterward.
Existing authority-recovery controls also retain failed-read retry, successor
supersession, replay, publication-panic and shutdown behavior.

These are warmed Linux ARM64 debug allocation observations. They do not prove
release throughput, remote latency or node capacity. Ping's separate owned
completion adds a fixed task allocation to preserve response ordering (#1633).
The broader optimization campaign remains open.

## Session 695 — join baseline ownership and bounded peer poll evidence

Existing issues: #775, #636 and #1352. Baseline: main `832e7108`.
The live runner built a tree of copied member names and formatted player IDs
for every initial join. These initial tails were discarded before traffic.
Rejoins converted that tree into the existing compact snapshot representation.
The runner now skips initial tail collection and consumes decoded names
directly into compact rejoin snapshots. Sorting, final duplicate-member values,
missing-sequence zero defaults and exact serialized rejoin baselines remain
unchanged. A red-first ownership control rejects the copied-name helper.

An isolated allocation probe compiles the current helper and snapshot source
with the existing ReceiptName representation. It compares the historical tree
projection against the new projection, excluding decoding, input construction,
name pooling and artifact output. For 1,035-byte member names at 2/16/64/255
members, historical projection allocates 11/69/265/1,048 blocks and
3,158/22,200/85,352/352,433 bytes. Initial projection now allocates zero blocks.
Retained rejoin projection allocates 6/48/192/765 blocks and
232/1,856/7,424/29,580 bytes. Reallocation counts remain separate in the retained
profile. Rejoin JSON values match exactly. These are helper-level Linux ARM64
debug observations, not full-run RSS, release throughput or a completed C3
memory qualification. #775 and the broader #636 campaign remain open.

Peer progress now retains poll-start and poll-completion counts, Pending-return
counts, the last poll's start and finish times, and its longest observed poll.
All times use the existing preparation origin, including workload and drain.
The bounded row adds no per-send or per-poll history. Started greater than
completed identifies a poll with no observed return at capture; it does not
distinguish active execution, preemption or a panic. A Pending return with no
later poll does not prove a lost wake or scheduler starvation. No wake requests
are counted. Snapshot capture can itself wait for its existing progress mutex.

A paused-clock control observes active polling from inside the child future,
then a Pending return and a later Ready return. The unchanged two-room,
two-wave replacement workload retains every send, exact receipt, incarnation
and replay check. Its final artifact must contain observed poll counters for
all four peers. The historical coverage failure has no matched recurrence in
this session; #1352 stays open. Workload, deadlines, lag bound and drain grace
are unchanged.

The unchanged replacement workload passes the ordinary focused cohort in
Nextest `7a586113-1e1d-4be1-a644-633308bb8450` and the all-feature LLVM coverage
control in `5bceb9f0-f520-4c5a-a852-87d46422a62c`. Each attempt retains source and
binary hashes, the manifest, peer poll rows, exact deliveries and replay. These
passes qualify the new evidence and snapshot path; they do not repair or
explain the historical coverage timeout.

## Session 696 — advisory validation visits each raw row once

Existing campaigns: #636 and #775. Baseline: main `dcbdf817`.
The unsupported-format oracle counted advisories by scanning every raw notice
for each roster row. It now counts them once in a borrowed-name index and
looks up each roster recipient. The index retains at most one row per known
roster identity. Unknown notice names add no index rows. Raw notices, total
counts, duplicate roster rows, reason order and artifact replay stay exact.
Empty, Unicode, escaped, repeated and unknown names have scan-reference controls.

A paired helper profile compares the former scan with the indexed count on
65,536 raw notices, including 16,384 notices outside the roster. Three fresh
processes use the same unoptimized Linux ARM64 binary. Median elapsed times:

| Roster peers | Former scan (us) | Indexed count (us) | Retained index rows |
| --- | --- | --- | --- |
| 256 | 211,859 | 35,678 | 192 |
| 1,024 | 844,695 | 44,348 | 768 |
| 4,096 | 3,407,386 | 53,978 | 3,072 |

The former scan visits 16,777,216/67,108,864/268,435,456 rows. The new count
visits 65,536 rows in each profile and uses tree lookups for exact identities.
This measures oracle CPU work, not server throughput or full-run RSS. The
new index adds roster-bounded scratch; configured raw-event byte admission
continues to exclude validation indexes. No memory ceiling or ten-minute C3
qualification follows from these timings. Both campaigns remain open.

## Session 698 — one routing filter and sparse send-lifetime metadata

Base: main `8b056f70`. Existing campaigns: #636 and #775.
The server's routed-member snapshot and route lease both counted eligible
members, then repeated the same membership and role checks to fill the vector.
They now filter once into bounded synchronous scratch for up to 255 candidates.
Small rooms use 16 slots. The bounded counter uses saturating arithmetic.
The returned vector still has exactly its retained
length as capacity. Empty eligible sets allocate no vector storage. Larger
custom rosters retain the former exact-count fallback. Routing locks, filtering
rules and sorted identities stay unchanged. Scratch does not cross an await.

The ignored `routed_roster_filtering_profile` compares complete old/new calls
under the same production locks. One unoptimized Linux ARM64 process uses
10,000 calls per cell in old/new/new/old order. Ranges from the two observations:

| Candidates | Eligible | Former calls (us) | Single-pass calls (us) |
| --- | --- | --- | --- |
| 2 | 2 | 30,312–30,901 | 23,972–25,289 |
| 2 | 1 | 38,896–38,974 | 27,071–27,506 |
| 16 | 16 | 124,505–134,548 | 81,697–82,733 |
| 16 | 8 | 184,888–193,379 | 104,314–116,851 |
| 255 | 255 | 1,988,726–1,991,188 | 1,266,369–1,273,251 |
| 255 | 127 | 2,662,277–2,702,167 | 1,523,368–1,534,848 |

This measures snapshot cost, not service throughput or gameplay latency. A
predicate-count control checks one visit per candidate within the shipped
limit, exact storage and independent sorted output. It covers empty, fully
filtered, sparse, 16/17, 254/255 and 256/1,024-candidate custom inputs. Existing
route-change and routing-fence controls still pass.

The generator's scheduled-send validator previously inserted an epoch-one
lifetime for every planned peer whenever any churn existed. Epoch one has a
shared default lifetime. The validator now retains only recorded lifetime
overrides, including first disconnects and announced later incarnations.
Temporary disconnect counters are released before send validation begins.
Duplicate, unknown and inactive epochs still feed the same validation rules.
Dense-reference controls compare known peers across valid, malformed and
reversed histories. Existing boundary and exact artifact-replay controls pass.

The ignored `generator_send_epoch_metadata_profile` uses 15,984 peers and one
16-peer reconnect wave. It compares the former dense representation with the
sparse one in three separate processes per representation, in the same
unoptimized ARM64 binary:

| Representation | Retained lifetime rows | Construction time (us) | RSS change (bytes) |
| --- | --- | --- | --- |
| Dense | 16,000 | 2,335–2,387 | 3,985,408 |
| Sparse | 32 | 188–229 | 2,564,096 |

RSS samples include allocator and process effects; the 1,421,312-byte difference
is an observation, not an allocator-independent map-size claim. The exact
retained-row reduction is independent of RSS. This is metadata qualification,
not a ten-minute C3 run or a new raw-event memory ceiling. Offered work,
receipt retention, lag bounds, drain grace and delivery/replay requirements do
not change. Both campaigns remain open.

The unchanged room-replacement workload also passes in Nextest
`f7d68cdd-f034-4961-8ea6-36a449f87216`. That control does not attribute or repair
the historical coverage timeout in #1352. That issue remains open.

## Session 699 — signaling profile reads and exact summary storage

Existing campaigns: #636 and #775. Server source starts at `4103ea8a`.

`supports_webrtc_signaling` read protocol version and transport through two
connection-map lookups. It now evaluates both fields under one borrowed
profile. The isolated `webrtc_eligibility_lookup_profile` compares that
production call with the former two-lookup expression, with 200,000 calls
per cell and six paired rounds. The initial ARM debug sample used about
152–158 ms for two lookups and 79–89 ms for one. These are local predicate
costs, not end-to-end gameplay latency or throughput results. The focused
matrix keeps the v3 and WebRTC gates, all transport subsets, topology
independence, replacement profiles and missing-connection behavior.

`ReceivedCounts` kept the construction vector's spare capacity after sorting
and last-key-wins deduplication. It now owns an exact boxed slice. The red
control on original source retained 17 entry slots for one unique sender.
The matched 17-repeat fixtures retain 272 versus 16 bytes for one sender,
4,352 versus 240 bytes for 15 senders, and 69,632 versus 4,064 bytes for 254
senders. These figures cover entry storage only, not shared name allocations,
allocator metadata or process RSS. The header falls from three to two words.
Exact name/count order, final duplicate values, JSON shape, invalid input
rejection, live reliable delivery and artifact replay remain checked.

This removes retained construction slack. It does not bound all raw events,
complete the planned ten-minute C3 workload or locate the historical generator
stalls. #775 and #636 remain open. The server also pre-gathers ICE for the
Host/WebRTC fallback below a Mesh ceiling; F364 records that independent
user-facing improvement and the separate proof and runtime limits.

### P2P publication role snapshots and collection scratch

Session 700 advances existing #636, #775 and #826 with first-party work.
A complete two-phase exact-membership publication performed 14, 112 and 1,785
role-lock reads for 2, 16 and 255 players. The original source fails the new
bounded-read control. The candidate reads one shared role snapshot before
reservations and one during final route validation. The retained routing fence
pins roles through the commit hook and both delivery phases. Phase accounting
uses the already validated observer batches. Exact membership, queue generation,
observer churn and degraded-publication rules still apply. This measures lock
operations; it does not establish an end-to-end latency improvement.

Record collection previously requested a second full-size event buffer whenever
a nonempty vector had unused capacity. Large runs could temporarily duplicate
most of an event array merely to free a small tail. Compaction now requests at
most 16 MiB of replacement element storage per array. Larger arrays retain their
original buffer, including slack. No event is discarded or reordered by this
decision. Empty buffers still release their storage. Small-buffer compaction
keeps the existing fallible reservation and original-buffer recovery rules.

A regression retains every value and checks the original pointer and capacity
above the scratch threshold. It fails against the original compactor before
its replacement reservation. The limit bounds requested compaction scratch,
not allocator overhead, raw-event retention, sorting scratch or process RSS.
Large retained reservations can still be substantial. Planned ten-minute C3
qualification and the full #775 acceptance remain open. No workload, receipt,
replay, ordering or omission requirement was reduced.

Paired isolated debug profiles use one fixed ARM64 executable with SHA-256
`3f5bb5d5a46cb6cf5bca8e5a37969c282eafda43530f56d768311b595ccfb492`.
The ignored gap-storage probe compares the former successful copy path with
the production bounded collector. It verifies every gap identity and sequence.
Two trials reverse mode order. For 1,000,001 gaps, legacy child peak RSS is
85,764–85,772 KiB; bounded peak is 47,696 KiB. For 2,000,000 gaps, legacy peak
is 163,848–163,860 KiB; bounded peak is 86,800–86,864 KiB. The latter keeps
83,886,080 bytes of original element storage instead of copying into an
80,000,000-byte replacement. The 100,001-gap control compacts identically in
both modes. Its 21,816 KiB process floor prevents a useful small-cell RSS
comparison. The first six attempts used a whole-binary parent hash buffer and
are retained but excluded because that buffer imposed a larger inherited
measurement floor. The final parent hashes in fixed chunks. Raw attempts,
source and binary identities, exact bytes and per-child wait4 measurements
remain in `progress/session-700/`. These are collection profiles, not live C3
capacity or end-to-end gameplay measurements.

### Connection maintenance discovery without full client-ID scratch

Existing #636 owns this finite obligation at baseline `dca14f3f`.
Missing-room cleanup and interrupted-unregister discovery first collected all
client IDs, then looked up each ID again. The retry scan also cloned every
lifecycle handle. Both now read the required fields directly from each registry
entry. They retain owned candidate tuples before workers begin. The workers
still revalidate lifecycle, room assignment, retry state and storage as before.
Neither snapshot is an atomic view of the whole registry or a teardown decision.

The registry-only allocation control uses 0, 16, 256 and 4,096 deterministic
client IDs. It measures both all-unselected scans and a half-assigned room scan.
The mixed scan checks every exact room/player tuple after sorting. Setup,
coordinator registration, output assertions and printing are outside the region.
These figures are allocated bytes per discovery, including iterator guards:

| Clients | Unselected original | Unselected repaired | Half-assigned original | Half-assigned repaired |
| --- | ---: | ---: | ---: | ---: |
| 0 | 1,536 | 1,536 | 1,536 | 1,536 |
| 16 | 1,792 | 1,536 | 2,048 | 1,792 |
| 256 | 5,632 | 1,536 | 9,728 | 5,632 |
| 4,096 | 67,072 | 1,536 | 132,608 | 67,072 |

Both unselected scans save 65,536 bytes at 4,096 clients. Each removes one
allocation and ten vector resizes there. The mixed scan removes one allocation
and ten resizes while retaining all 2,048 output tuples. DashMap 6.2.1 still
allocates an iterator guard per shard, including empty shards. The initial
zero-allocation expectation failed on both versions; it was rejected. The final
bound compares with the empty registry's fixed cost and permits only output
storage for selected candidates. It does not waive client-count growth.

Restoring both original discovery bodies fails that bound at 16 clients in the
room scan. Restoring only the original retry body fails the retry bound at the
same size. The repaired source passes. New unit histories retain nil room IDs,
reassignment, cleared and removed memberships, and running, canceled and completed
unregister attempts. Existing delayed-storage, stale-assignment, cancellation and
owned retry histories pass unchanged.

On the shared ARM64 Linux host with Rust 1.94.0 and unoptimized test binaries,
five batches of 100 all-unselected scans at 4,096 clients give these local ranges:
room discovery 202.769–214.321 ms before and 43.681–47.410 ms after; retry discovery
228.275–256.111 ms before and 51.381–55.141 ms after. Medians are 208.476→44.715 ms
and 240.300→53.542 ms. Source/workload cohorts match; builds ran sequentially.
Registry hash seeds and host scheduling were not fixed. These observations do not
establish production latency, throughput, lock-contention bounds or node capacity.
The allocated-byte reduction is the deterministic acceptance result.

Reproduce the resource bound with:

```bash
bash scripts/dev-loop.sh --features allocation-tracking maintenance_discovery_skips_unselected_connections
bash scripts/dev-loop.sh assigned_room_candidates_follow_current_membership pending_unregistration_candidates_follow_attempt_lifecycle
bash scripts/dev-loop.sh --all-features maintenance_recovers_panicked_unregister_without_activity_expiry \
  unregister_retry deleted_room
```

Independent review found no blocker. The original issue owns final CI, review and
delivery evidence. Raw attempts, including both rejected zero-allocation checks,
remain in `progress/session-730/`. The broad campaign remains open. Rust, .NET
and Godot clients need no changes: wire values, ordering, deadlines, configuration
and public production APIs stay unchanged.

### Abandoned-room discovery without member metadata

Existing #636 owns this finite obligation at baseline `e05245a5`.
`cleanup_abandoned_room` copied a complete room before reading only its game
name and code for the room-code lock. It now uses the existing atomic
`get_room_code_snapshot` projection. The shipped in-memory adapter copies only
identity fields. Custom adapters retain the default full-room read and its
missing-row and error results; no custom-adapter allocation gain is claimed.
The room mutation gate, second rollback read, pending-publication check, deletion,
retry ownership and counters stay unchanged.

The control holds the production code lock on one unchanged abandoned room.
It changes the creator's nested custom metadata through 0, 1,024, 65,536, 0 and
65,536 bytes. Three attempts run per value. First-use samples stay visible;
the two later samples must match exactly across values. Every attempt must
refuse deletion. After each value the control checks the exact stored metadata,
room code, game name, member count and pending-room identity. After releasing
the lock it requires deletion, then a false result for the missing room.
Setup, metadata changes, assertions and printing are outside measured regions.
The dev-only entry point calls the production attempt without worker scheduling.

Measured on the shared ARM64 Linux host, Rust 1.94.0, all features, debug profile:

| Metadata bytes | Original allocations / bytes | Repaired allocations / bytes |
| --- | ---: | ---: |
| 0 | 13 / 1,847 | 5 / 345 |
| 1,024 | 14 / 2,871 | 5 / 345 |
| 65,536 | 14 / 67,383 | 5 / 345 |

All three samples at every value match within each source version. The large
cell saves nine allocations and 67,038 allocated bytes per blocked attempt.
Both versions retain one formatting resize. These are allocation measurements;
they do not establish latency, throughput, resident memory or node capacity.

The original production read fails the exact allocation-count requirement
(Nextest `e20b6ecc`). The repaired read passes the same control
(`969934d3`, measured output `c88b5e2a`). Six focused all-feature histories pass
(`8de842c6`): pending projection, delayed storage, caller cancellation, independent
room progress, code reuse during stalled GC, and published rollback residue with
new-member protection. They retain all original waits and deletion assertions.

```bash
bash scripts/dev-loop.sh --all-features abandoned_room_discovery_skips_member_metadata
cargo nextest run --locked --all-features --test session_plan_allocations \
  -E 'test(abandoned_room_discovery_skips_member_metadata)' --success-output immediate
cargo nextest run --locked --all-features --lib \
  -E 'test(abandoned_room) | test(committed_creation_with_failed_rollback) | test(lobby_state_projection_matches_pending_finalized_and_failed_reads)'
```

Raw attempts remain in `progress/session-731/`. An initial invocation without
the required allocation feature stopped before test execution; it is not red
regression evidence. The broad campaign remains open. Rust, .NET and Godot
clients need no changes: wire values, ordering, deadlines, configuration and
public production APIs stay unchanged. The issue owns final review and delivery.

## Session 732 — indexed per-game room-cap reads

Existing #636 receives one finite algorithmic obligation at base `b3f3f2c`:
remove the full room-table scan from each per-game room-limit read. The shipped
`InMemoryDatabase` now reads the existing game bucket length in `RoomCodeIndex`.
This changes expected query work from O(total rooms) to O(1), without a new
counter, cache or write-path allocation. Custom adapters keep their own count
implementation. Full campaign capacity qualification remains open.

Creation, explicit deletion, pending deletion, cleanup extraction and code
rotation already update the index under its write lock. The count linearizes
against that lock and needs no room-table lock. Pending and abandoned rows
continue to count until deletion. No production path changes a stored game name.

`benches/game_room_count.rs` measures the public async count call, including
runtime entry and future overhead. Fixtures use 1, 1,000 and 10,000 published
rooms, split between `target` and `other`; `missing` has no rooms. Fixture
creation and exact count assertions run outside timing. Both builds use Rust
1.94.0, the optimized bench profile and the same shared ARM64 Linux host with
12 logical CPUs. Each cell has a 300 ms warm-up, 20 samples and one second of
measurement. The baseline uses the original production scan with the new harness.

| Total rooms | Game | Original count time | Indexed count time |
| ---: | --- | ---: | ---: |
| 1 | target | 694.44 ns | 711.34 ns |
| 1 | missing | 702.71 ns | 719.26 ns |
| 1,000 | target | 3.1365 µs | 738.50 ns |
| 1,000 | missing | 1.8352 µs | 721.27 ns |
| 10,000 | target | 67.485 µs | 775.03 ns |
| 10,000 | missing | 18.255 µs | 784.60 ns |

These are Criterion point estimates. At 10,000 rooms the present-game call is
about 87 times faster. Its original 95% interval is 66.874–68.156 µs; the indexed
interval is 754.84–788.79 ns. Criterion reports improvement for all four larger
cells. The one-room target has no detected change; the one-room missing-game
change is within the noise threshold. Hash layouts and room identities vary
between fixtures. These results prove count-call savings, not whole-creation
latency, relay throughput, node capacity or resident-memory reduction.

```bash
cargo bench --locked --bench game_room_count -- \
  --warm-up-time 0.3 --measurement-time 1 --sample-size 20 --save-baseline scan
# After replacing the original scan with the indexed read:
cargo bench --locked --bench game_room_count -- \
  --warm-up-time 0.3 --measurement-time 1 --sample-size 20 --baseline scan
bash scripts/dev-loop.sh --all-features game_room_count \
  test_max_rooms_per_game_cap_is_enforced_under_concurrency \
  max_room_cap_denial_releases_join_coordination_locks \
  cleanup_extraction_preserves_protected_pending_and_live_room_indexes
```

The final lock control fails against the original scan (Nextest `cc06175c`)
and passes after the change (`08c5750d`). It polls while the room table is
exclusively held, so its result does not depend on a timing threshold.
The new public lifecycle history compares each count with an independent
room-table count. It covers Unicode game names, game isolation, pending
visibility, publication, failed creation and rotation collisions, successful
rotation, pending and repeated explicit deletion, code reuse, empty and inactive
cleanup, and pending/protected retention. A separate control cancels creation
and deletion before index admission and checks unchanged counts.

All six scoped all-feature controls pass in Nextest `1decd824`, including the
existing concurrent per-game cap and denial lock-release histories. The scoped
build takes 34.56 seconds; test execution takes 24 ms. This is not a claim that
the repository's warm edit-test p95 target is met.

Raw attempts remain in `progress/session-732/`. One test invocation stopped
before execution because the new target was not yet declared in Cargo.toml;
the declaration was added before the passing controls. That setup failure is
not red regression evidence. Independent review approves the source and index
invariants. Rust, .NET and Godot need no changes because APIs, wire values and
limit decisions stay unchanged. The issue owns final check and delivery evidence.

## Game-finalization storage reuse — session 733

Existing [#636](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/636)
owns this finite obligation. Baseline source is `9e6f087d`; the final measurement
control runs against both original and repaired production code on ARM64 Linux
with Rust 1.94.0. The process-global allocator runs each history alone on its
measuring thread. Fixture creation, joins, lobby entry, ready toggles and output
assertions stay outside each measured region. Each region includes the complete
public `finalize_room_game` call and its boxed future.

The server uses an inline buffer for up to 16 expected member identities, with
the existing heap-copy path above that size. Sorting, duplicate rejection and
exact membership checks stay unchanged. Accepted starts reuse the stored ready
vector, reserve its required capacity, and rebuild it in current member order.
No dependency, protocol or public API changes apply.

| Players | Ready storage | Original allocations / bytes | Repaired allocations / bytes |
| ---: | --- | ---: | ---: |
| 1 | Empty | 3 / 240 | 2 / 176 |
| 1 | Prepared | 3 / 240 | 1 / 160 |
| 2 | Empty | 3 / 256 | 2 / 192 |
| 2 | Prepared | 3 / 256 | 1 / 160 |
| 15 | Empty | 3 / 640 | 2 / 400 |
| 15 | Prepared | 3 / 640 | 1 / 160 |
| 16 | Empty | 3 / 672 | 2 / 416 |
| 16 | Prepared | 3 / 672 | 1 / 160 |
| 17 | Empty | 3 / 704 | 3 / 704 |
| 17 | Prepared | 3 / 704 | 2 / 432 |
| 64 | Empty | 3 / 2,208 | 3 / 2,208 |
| 64 | Prepared | 3 / 2,208 | 2 / 1,184 |
| 255 | Empty | 3 / 8,320 | 3 / 8,320 |
| 255 | Prepared | 3 / 8,320 | 2 / 4,240 |

Prepared means every member toggled ready through the public storage API before
measurement. Empty means no member toggled ready. All measured calls have zero
reallocations. These are allocated-byte and allocation-count results, not peak
memory, end-to-end latency, throughput or node-capacity measurements. The
16-player prepared call saves two allocations and 512 allocated bytes; the
255-player prepared call saves one allocation and 4,080 allocated bytes.

```bash
cargo nextest run --test finalized_readiness_allocations --all-features --no-capture
bash scripts/dev-loop.sh --all-features \
  finalization_membership_requires_a_permutation_without_duplicates \
  cancelled_state_change_cannot_separate_room_and_expiry_commit \
  refused_room_state_changes_preserve_expiry_clocks \
  room_state_changes_refresh_both_expiry_clocks
```

The final resource control fails on the original source across 11 of 14 cells
(Nextest `ff67e224`). Repaired all-feature
controls pass in `80da091f`. The unchanged large empty-storage cells are retained.
The control checks exact ready order and flags, final phase, caller snapshot
identity, finalization time and idempotent repetition. Resource ceilings compare
with repeated-call overhead and allow only the required heap member copy and
initial ready storage. The membership history now covers 1, 2, 4, 15, 16, 17, 64
and 255 players, including duplicate, missing, extra, authority and phase changes.
Independent source review finds no blocker. Rust, .NET and Godot need no changes:
wire values, ordering and APIs stay unchanged. Broad campaign criteria remain
open; no issue closure or historical failure attribution is claimed.

Raw attempts stay in ignored `progress/session-733/`. The development runner
cannot discover the new manual-harness function by name, so the allocation
history uses its explicit owning target. That discovery failure is not red
evidence. Original-source and final-source resource results are retained in the
issue; hosted checks and final delivery remain required.

## Indexed application room counts — session 734

Existing [#636](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/636)
owns this finite obligation: count stored rooms per application without scanning
all rooms or waiting for unrelated room-table writes. Baseline is `d71a19ec`.
This ARM64 Linux workspace uses Rust 1.94.0. The experiment measures complete
public storage calls, including runtime entry and the boxed async-trait future.
It does not qualify whole-node capacity, relay throughput or gameplay latency.

The index stores one count per application with stored rooms. Pending rooms count
before publication. Creation, ownership changes, both rollback methods, explicit
deletion, abandoned creation deletion and both GC modes update the index inside
the existing storage commit. The count guard is acquired last, before any row
mutation. No storage await follows mutation. Count reads acquire only this guard.
Zero-count entries are removed; map capacity can retain peak application storage.
Ownership writes gain a lock and index updates. No dependency or API changes apply.

The new public histories compare counts with independent stored-room snapshots.
They cover pending publication, ownership replacement and repetition, conditional
and unconditional rollback, missing rows, collision rejection, code rotation,
repeated deletion, abandoned creators, protected GC and concurrent ownership churn.
The unit histories cancel eight mutation paths before index admission and prove
that neither primary rows nor counts changed. Existing concurrent cap and failed
publication rollback histories remain required. All nine scoped controls pass in
Nextest `3389ff89`; the build takes 62 seconds and execution takes 141 ms.
The original source fails the unrelated room-lock control in `cc265474`.
This does not establish the repository's warm edit-test p95 target.

Independent source review approves without blockers. Rust, .NET and Godot need
no changes because API, wire values and admission decisions stay unchanged.
The broad campaign and capacity criteria remain open. Raw attempts stay in ignored
`progress/session-734/`; initial target-registration failure is not red evidence.

Criterion uses a one-second warmup, two-second measurement and 20 samples per
cell. Fixtures contain 1, 1,000 or 10,000 rooms split between two applications.
The transfer cell alternates the last room's owner. The benchmark then restores
and checks the exact fixture before measuring present and absent count calls.
The table records Criterion point estimates from the matched final runs.

| Rooms | Call | Original | Indexed |
| ---: | --- | ---: | ---: |
| 1 | Present count | 620.32 ns | 637.94 ns |
| 1 | Absent count | 615.92 ns | 647.74 ns |
| 1 | Ownership transfer | 665.59 ns | 744.25 ns |
| 1,000 | Present count | 2.0638 us | 642.91 ns |
| 1,000 | Absent count | 2.3983 us | 649.32 ns |
| 1,000 | Ownership transfer | 668.83 ns | 742.85 ns |
| 10,000 | Present count | 22.948 us | 633.20 ns |
| 10,000 | Absent count | 21.137 us | 784.23 ns |
| 10,000 | Ownership transfer | 817.75 ns | 766.03 ns |

The present count at 10,000 rooms is about 36 times faster; its 95% intervals
are 22.721–23.282 us before and 626.40–640.63 ns after. The absent count is
about 27 times faster. One-room count calls cost 18–32 ns more. Ownership
transfers at 1 and 1,000 rooms cost 74–79 ns more; the 10,000-room transfer
improves in this run. These results do not prove a general write-speed gain.
Read work is independent of total room count, with expected constant-time
HashMap lookup. Index memory scales with distinct applications, including
retained peak capacity, rather than rooms. No memory-byte reduction is claimed.
Earlier pilot samples precede the fixture-owner reset and are not used here.

```bash
cargo bench --locked --bench application_room_count -- \
  --warm-up-time 1 --measurement-time 2 --sample-size 20
bash scripts/dev-loop.sh --all-features application_room_counts \
  application_room_cap_is_atomic_across_games_and_independent_between_apps \
  legacy_room_claims_share_the_atomic_application_room_cap \
  unpublished_room_creation_rolls_back_room_and_frees_application_capacity
```

## Player metadata liveness admission — session 735

Existing [#636](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/636)
owns this finite obligation at baseline `5085fdc0`: unchanged and missing-row
player metadata writes must skip the liveness write lock. Name updates,
connection-info updates and connection-info clears still take the room-table
write lock. Changed values take liveness before changing metadata or either
expiry clock. No await follows mutation. A canceled clear retains its metadata.
There is no new index, dependency, public API or wire change.

The deterministic control holds the liveness write lock and polls nine public
calls: three operations, each with an unchanged value, missing member and
missing room. Original source waits in all nine cells (Nextest `2ca1359a`).
Repaired calls return the exact existing success/refusal result and release the
room guard. Exact member snapshots, activity and the aged monotonic stamp stay
unchanged. This removes one of two lock acquisitions from each such call.
No production path was shown to hold liveness independently of rooms; the forced
lock control proves dependency removal, not observed production contention.

Eight all-feature controls pass in Nextest `513f3248`, including existing
metadata expiry, refusal, pre-commit cancellation, stale-socket protection,
reconnect endpoint clearing and live Direct endpoint atomicity and route fences.
The scoped build takes 16.41 seconds; execution takes 33 milliseconds. This is
not a warm edit-test p95 qualification. An initial test failed compilation because
Room does not implement Serialize. It did not execute and is not red evidence.

`benches/player_metadata.rs` measures complete public calls through a
current-thread runtime on this shared ARM64 Linux host, Rust 1.94.0, 12 logical
CPUs, optimized bench profile. Each fixture has one room and one player.
Name and endpoint change cells alternate two values. Changed clears restore an
endpoint outside timing with per-iteration setup. Connection cells include
construction of the owned Direct endpoint. Setup and snapshot assertions stay
outside timing. Unchanged and missing-row cells retain exact metadata and
activity; changed cells retain the expected metadata presence.

The first unpinned pass uses a 0.5-second warm-up, one-second measurement and
20 samples. All point estimates below are nanoseconds. These mixed results
prompted the repeated experiment; they are not discarded.

| Operation/case | Original | Repaired |
| --- | ---: | ---: |
| Clear/changed | 2462.10 | 2679.40 |
| Clear/missing_member | 798.12 | 854.15 |
| Clear/missing_room | 774.23 | 799.82 |
| Clear/unchanged | 797.91 | 838.84 |
| Connection/changed | 1932.50 | 2017.20 |
| Connection/missing_member | 800.89 | 728.47 |
| Connection/missing_room | 771.68 | 741.91 |
| Connection/unchanged | 819.13 | 740.63 |
| Name/changed | 1917.20 | 1786.80 |
| Name/missing_member | 796.07 | 775.59 |
| Name/missing_room | 767.91 | 721.17 |
| Name/unchanged | 808.85 | 778.01 |

The follow-up saves both executables and their SHA-256 identities, then runs
original, repaired, original, repaired on CPU 0 without intervening builds.
Each cell uses a one-second warm-up, two-second measurement and 30 samples.
The table retains every point estimate from both pairs, in nanoseconds.

| Operation/case | Original 1 | Repaired 1 | Original 2 | Repaired 2 |
| --- | ---: | ---: | ---: | ---: |
| Clear/changed | 2929.06 | 3522.69 | 2330.73 | 2311.91 |
| Clear/missing_member | 864.84 | 1218.31 | 857.43 | 791.71 |
| Clear/missing_room | 1111.85 | 1084.91 | 929.03 | 732.24 |
| Clear/unchanged | 860.84 | 797.31 | 1131.86 | 825.46 |
| Connection/changed | 2102.27 | 1885.26 | 1884.94 | 2206.96 |
| Connection/missing_member | 849.69 | 722.37 | 913.04 | 734.64 |
| Connection/missing_room | 759.63 | 742.71 | 699.54 | 836.84 |
| Connection/unchanged | 880.30 | 712.67 | 757.05 | 719.22 |
| Name/changed | 1909.92 | 2215.90 | 1781.57 | 1816.95 |
| Name/missing_member | 822.15 | 1034.70 | 926.84 | 968.83 |
| Name/missing_room | 759.29 | 808.65 | 731.45 | 684.43 |
| Name/unchanged | 840.75 | 905.74 | 1053.40 | 826.55 |

Both repeated unchanged connection-info cells improve: 880.30 to 712.67 ns
and 757.05 to 719.22 ns, about 19% and 5%. Both missing-member connection cells
also improve. Several other cells vary, and missing-member name writes are
slower in both repeated pairs. Changed-write results do not show a general gain.
The original itself varies substantially between repeated cells. CPU affinity
does not remove that variation or attribute it. These measurements support only
the stated call observations. They do not prove general latency, throughput,
allocation, memory, contention or whole-node capacity gains. The deterministic
acceptance result is the removed liveness dependency in all nine no-op cells.

```bash
cargo bench --locked --bench player_metadata -- \
  --warm-up-time 1 --measurement-time 2 --sample-size 30 --save-baseline original
# Repeat with repaired source and --baseline original; pin both executables
# to the same available CPU for paired runs.
bash scripts/dev-loop.sh --all-features \
  unchanged_player_metadata_does_not_wait_for_room_liveness \
  player_metadata_changes_renew_room_expiry \
  unchanged_and_absent_player_metadata_preserves_expiry \
  cancelled_player_metadata_preserves_room_and_clock \
  metadata_route_fence_survives_cancellation_and_duplicate_direct_updates \
  running_direct_host_endpoint_refresh_is_atomic_serialized_and_cancellation_safe \
  old_connection_info_cannot_overwrite_rejoined_seat \
  reconnect_preserves_join_time_but_clears_old_peer_endpoint
```

Independent source review found no blocker. Rust, .NET and Godot need no changes:
APIs, wire values, ordering, results, defaults and expiry rules stay unchanged.
Raw attempts, binary identities and the paired driver remain in ignored
`progress/session-735/`. The disposable executable copies use managed scratch.
The original issue owns final review and delivery evidence. The broad campaign
and capacity criteria remain open. No issue closure is claimed.

## Reconnect snapshot and bulk-expiry work — session 736

Existing [#636](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/636)
owns two finite obligations at base `c9b409ed`. The live disconnect path must
not copy retained player metadata when an active same-room reconnect claim
makes registration a no-op. The public bulk-expiry helper must not build a
survivor room set when no record expires. The default server uses durable
per-record expiry, not this bulk helper. No default housekeeping speed gain is
claimed from the bulk-helper measurement.

Registration now checks the same-room claim before building `PreservedPending`.
The same write guard still protects the record. The original token is returned;
there is no mutation, extra await or metric change. Wrong-room replacement and
unclaimed registration keep their existing paths. The bulk helper still scans
eligibility under its write guard, then returns if nothing was removed. Its
record-removal and replay-release paths are unchanged.

The main-thread allocation target measures each complete public call. It uses
the existing instrumented system allocator. Original bulk source fails the
zero-allocation assertion in Nextest `996e0de6`; all exact state assertions
pass. The live registration control fails its allocation assertion in
`93fbcbdc`; token, stored snapshot, replay, metrics, epoch, claim retry and
rotated-token assertions pass. The registration baseline includes only the
isolated three-line bulk-helper change, which cannot affect registration.

| Unchanged bulk sweep: pending records | Original allocations / bytes | Candidate allocations / bytes |
| --- | ---: | ---: |
| 0 | 0 / 0 | 0 / 0 |
| 1 | 1 / 76 | 0 / 0 |
| 64 | 1 / 2,184 | 0 / 0 |
| 1,024 | 1 / 34,824 | 0 / 0 |

| Claimed duplicate disconnect: retained name bytes | Original allocations / bytes | Candidate allocations / bytes |
| --- | ---: | ---: |
| 0 | 3 / 76 | 1 / 36 |
| 64 | 4 / 140 | 1 / 36 |
| 1,024 | 4 / 1,100 | 1 / 36 |
| 65,536 | 4 / 65,612 | 1 / 36 |

The one remaining registration allocation holds the returned token. Large
names are synthetic public-API scaling controls, not default admitted player
names. The default name limit is 32. These counts do not measure socket latency,
process memory, throughput or whole-node capacity.

All three allocation histories pass in `e577cd69`. They retain exact replay,
truncation watermarks, active metrics, original membership and rotated tokens.
Shared-room expiry retains replay until the last record expires. A standalone
buffer remains intact. Eight all-feature existing histories pass in `e89f0d3f`:
active claims, cleanup pins, canceled storage cleanup, room replacement,
registration ordering, stored disconnect snapshots, rotated tokens and original
deadlines. The scoped build takes 20.38 seconds and execution takes 33 ms;
this does not qualify the warm edit-test p95 target. Initial dev-loop discovery
could not resolve the custom harness functions; direct target-scoped Nextest
ran them. That discovery failure is not red evidence.

The benchmark uses complete public calls on shared ARM64 Linux, Rust 1.94.0,
12 logical CPUs and the optimized bench profile. Unchanged sweep fixtures stay
alive across iterations. Sparse, shared-room and dense expiry cells use 128
records and exclude per-iteration setup and manager destruction. Registration
fixtures hold an active claim and a rotated pre-issued token. Every registration
call returns an owned token; its lifetime is included in timing. Fixture and
final claim/token assertions stay outside timing.

Independent source and registration-delta review find no blocker. Rust, .NET
and Godot need no client changes: APIs, wire values, tokens and lifecycle results
stay unchanged. The broader campaign and its capacity obligations remain open.

The unpinned pilots use 0.5-second warm-up, one-second measurement and 20
samples. The helper-only candidate is retained below. The first published candidate also
contains the registration change. All point estimates are nanoseconds.

| Public call / cell | Original | Helper-only candidate | First published candidate |
| --- | ---: | ---: | ---: |
| claimed_registration/retained_name_bytes/0 | 912.90 | — | 696.10 |
| claimed_registration/retained_name_bytes/1024 | 1014.90 | — | 699.05 |
| claimed_registration/retained_name_bytes/64 | 912.44 | — | 708.69 |
| claimed_registration/retained_name_bytes/65536 | 2624.88 | — | 727.09 |
| reconnection_expiry/all_expired | 7753.29 | 8023.97 | 6463.00 |
| reconnection_expiry/one_expired | 3696.87 | 3738.97 | 3669.56 |
| reconnection_expiry/shared_room | 3454.76 | 3408.46 | 3207.79 |
| reconnection_expiry/unchanged/0 | 727.38 | 696.14 | 665.54 |
| reconnection_expiry/unchanged/1 | 741.72 | 713.80 | 643.47 |
| reconnection_expiry/unchanged/10000 | 171268.38 | 26159.73 | 23638.92 |
| reconnection_expiry/unchanged/1024 | 17133.56 | 2600.48 | 2400.43 |
| reconnection_expiry/unchanged/64 | 1541.92 | 788.18 | 728.16 |

The first helper-only dense-expiry cell is slower than its original pilot;
other control values also vary. The dense path is unchanged. The repeated
saved-executable comparison below retains all cells rather than inferring a
cause from this pilot.

Saved original helper executable SHA-256:
`659ea60cc5ceeaec430c1a4d6749e3f76b3bef5ecf22773a2976e768f3e3f404`.
Saved original registration executable SHA-256:
`aabfb962b0e0045fed23ce03035290b50583ce653d213d3f35736d2fc066d1c3`.
Saved first published candidate executable SHA-256:
`49a12822b558d85f76dafc7b4c3174a20bc6454f71e457a3f2455d05fd67f84a`.
Raw logs and executable copies remain in ignored `progress/session-736`.

```bash
cargo nextest run --test reconnection_expiry_allocations --success-output immediate
bash scripts/dev-loop.sh --all-features \
  expired_but_claimed_reconnection_survives_every_expiry_surface \
  expired_cleanup_pin_preserves_record_safety_without_blocking_neighbors \
  expired_membership_cleanup_failure_and_cancellation_retain_retry_state \
  last_expiry_cleanup_cannot_delete_a_new_registration_gate \
  same_room_reregistration_preserves_active_claim_and_rotated_token \
  same_room_reregistration_preserves_disconnect_snapshot \
  re_registration_from_a_new_room_releases_the_orphaned_old_room_buffer \
  same_room_reregistration_preserves_original_disconnect_deadline
cargo bench --locked --bench reconnection_expiry -- \
  --warm-up-time 0.5 --measurement-time 1 --sample-size 20
# Run the original and candidate executables for each group, twice in order.
# Groups: reconnection_expiry and claimed_registration.
taskset -c 0 <saved-executable> --bench <group> \
  --warm-up-time 1 --measurement-time 2 --sample-size 30
```

Two saved-executable pairs run on CPU 0 without intervening builds. Each pair
runs original helper, candidate helper, original registration and candidate
registration. Each cell uses one-second warm-up, two-second measurement and
30 samples. All point estimates are nanoseconds.

| Public call / cell | Original 1 | Candidate 1 | Original 2 | Candidate 2 |
| --- | ---: | ---: | ---: | ---: |
| reconnection_expiry/all_expired | 6547.59 | 6619.89 | 6472.28 | 6474.61 |
| reconnection_expiry/one_expired | 3368.64 | 3473.96 | 3408.38 | 3285.86 |
| reconnection_expiry/shared_room | 3121.96 | 3086.99 | 3030.30 | 3014.96 |
| reconnection_expiry/unchanged/0 | 642.42 | 646.13 | 647.56 | 634.87 |
| reconnection_expiry/unchanged/1 | 647.76 | 661.82 | 663.47 | 657.79 |
| reconnection_expiry/unchanged/10000 | 154860.98 | 23792.00 | 159737.46 | 24460.66 |
| reconnection_expiry/unchanged/1024 | 15121.07 | 2678.22 | 15138.22 | 2370.86 |
| reconnection_expiry/unchanged/64 | 1391.27 | 711.32 | 1390.78 | 711.90 |
| claimed_registration/retained_name_bytes/0 | 752.35 | 692.78 | 726.57 | 697.49 |
| claimed_registration/retained_name_bytes/1024 | 771.17 | 690.93 | 761.77 | 694.43 |
| claimed_registration/retained_name_bytes/64 | 741.17 | 677.08 | 738.57 | 678.03 |
| claimed_registration/retained_name_bytes/65536 | 2137.95 | 683.60 | 2134.97 | 698.69 |

The 64-byte-name live registration call improves from 741.17 to 677.08 ns and
738.57 to 678.03 ns, about 9% and 8%. The synthetic 64 KiB-name call improves
by about 68% in both pairs. The helper's unchanged 1,024-record sweep improves
from 15.12 to 2.68 microseconds and 15.14 to 2.37 microseconds. Its 10,000-record
cell improves by about 85% in both pairs. Empty and one-record timing varies;
removal-path controls show no consistent general gain. The deterministic
allocation reductions above remain the resource acceptance result.

These are complete method-call measurements on one shared host. They do not
establish socket latency, production contention, throughput, process memory or
whole-node capacity. CPU affinity does not remove every source of variation.
The bulk helper still scans eligibility and remains linear in pending records.
The live claim path still returns its existing owned token. No claim or replay
policy was weakened. Broader #636 acceptance and capacity qualification remain
open; no issue is closed by these finite results.

Final source inspection found one avoidable lookup in the first published
candidate `ca3267f8`: the early claim check preceded the snapshot lookup on
fresh and different-room registration. The revision reuses one stored-record
borrow for the claim check and snapshot. It adds no lookup to those paths.
Independent delta review approves this change. All 11 focused all-feature
histories pass again. The preceding timing tables and executable identities
remain evidence for the first published candidate, not the revised head.
The revised executable is measured in new pairs below.

The lookup-reuse revision passes all 11 all-feature controls in Nextest
`965c4fdb` (21.19-second build; 38 ms execution). Claimed calls still allocate
only the 36-byte returned token; unchanged bulk sweeps still allocate zero.
Strict full Clippy passes in 22.68 seconds. Revised executable SHA-256:
`2ac2cbd52ddad2761ffcc45522f98dc1b7fc57859d012a3ebf009c68c3f8f4e2`.

Two new CPU-0 original/revised pairs use the same one-second warm-up,
two-second measurement and 30 samples. No build overlaps measurement. All
point estimates below are nanoseconds. No slower cell is discarded.

| Public call / cell | Original 1 | Revised 1 | Original 2 | Revised 2 |
| --- | ---: | ---: | ---: | ---: |
| reconnection_expiry/all_expired | 7126.45 | 8227.80 | 8318.67 | 8251.61 |
| reconnection_expiry/one_expired | 4286.69 | 4376.70 | 4629.94 | 4421.24 |
| reconnection_expiry/shared_room | 4463.00 | 3944.32 | 4336.09 | 3999.92 |
| reconnection_expiry/unchanged/0 | 727.68 | 722.40 | 823.26 | 721.03 |
| reconnection_expiry/unchanged/1 | 857.31 | 717.06 | 760.48 | 716.88 |
| reconnection_expiry/unchanged/10000 | 191814.33 | 31568.66 | 210770.87 | 29195.71 |
| reconnection_expiry/unchanged/1024 | 17151.42 | 3171.02 | 26111.94 | 2668.77 |
| reconnection_expiry/unchanged/64 | 1542.37 | 945.93 | 1818.22 | 791.09 |
| claimed_registration/retained_name_bytes/0 | 835.27 | 853.01 | 925.99 | 932.53 |
| claimed_registration/retained_name_bytes/1024 | 835.05 | 859.47 | 840.86 | 1218.65 |
| claimed_registration/retained_name_bytes/64 | 836.85 | 919.42 | 840.01 | 1421.12 |
| claimed_registration/retained_name_bytes/65536 | 2682.66 | 859.40 | 2521.02 | 1240.84 |

Small-name registration is slower in these two full-group pairs. A changed
experiment compares only the 64-byte cell in original, first-published,
lookup-reuse order, twice. It uses the same CPU, timings and sample count.
This distinguishes nearby source variants with less time between observations;
it is not another full-group retry.

| 64-byte-name call | Original | First published | Lookup reuse |
| --- | ---: | ---: | ---: |
| Comparison 1 | 802.29 | 739.44 | 751.48 |
| Comparison 2 | 996.47 | 746.77 | 758.23 |

The earlier 64-byte loss does not repeat in this comparison. The data does not
attribute the timing variation. No general small-name registration latency gain
is claimed for the revised head. The synthetic 64 KiB registration call improves
in both full-group pairs. Exact allocation savings remain independent of the
timing result. For the public bulk helper, the 1,024-record unchanged call
improves from 17.15 to 3.17 microseconds and 26.11 to 2.67 microseconds. The
10,000-record cell improves from 191.81 to 31.57 microseconds and 210.77 to
29.20 microseconds. Dense and sparse expiry results vary. No production
contention, socket latency, throughput or whole-node capacity result is claimed.

```bash
# Repeat for each of the three saved source variants, twice in order.
taskset -c 0 <saved-executable> --bench \
  'claimed_registration/retained_name_bytes/64$' \
  --warm-up-time 1 --measurement-time 2 --sample-size 30
```

## Absent-player departure liveness admission — session 737

Existing [#636](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/636)
owns this finite server-work obligation at base `ce43c7c8`.
`InMemoryDatabase::remove_player_from_room` no longer acquires the liveness
write lock for a missing room or absent member. It still holds the room write
lock while checking membership and applying `Room::remove_player`.
Absent-member removal still prunes stale readiness, including duplicate entries.
Real removal takes both locks before changing membership, clocks or accounting.
It adds one membership lookup. No API, wire value or lifecycle result changes.
Rust, .NET and Godot clients need no changes for that reason.

The original lock-wait regression fails in Nextest `4c744b4c`: even a missing
room waits behind held liveness. The actual-removal cancellation control passes
on that source. Candidate `ac7071c8` passes both new controls. All-feature
`67c358d2` passes all six new and existing expiry, readiness and storage-fence
controls. The absent-member control retains legitimate readiness and removes
two stale entries. It preserves player values, authority, room state, both
clocks and departure accounting. The real-removal control cancels before the
second lock, checks unchanged state, then completes a retry with the exact
removed record, authority clearing, readiness pruning and one counted departure.

The `player_removal` Criterion group measures full public calls through a
current-thread Tokio runtime. Fixtures contain one room with one or sixteen
players. Successful-call setup restores the removed member outside timing.
The original creator's authority is cleared on the first removal; steady-state
successful samples measure ordinary departures. No-op timing starts from an
empty readiness list; the separate regression covers stale-readiness repair.

Two saved-executable pairs run original then candidate on CPU 0, without
concurrent builds. Each cell uses one-second warm-up, two-second measurement
and thirty samples. This host is Linux ARM64 with Rust 1.94.0. All point
estimates below are nanoseconds, including normalized microsecond output.
Every measured cell is retained; no earlier pilot was discarded.

| Full public call / player count | Original 1 | Candidate 1 | Original 2 | Candidate 2 |
| --- | ---: | ---: | ---: | ---: |
| missing_room/1 | 786.48 | 672.41 | 697.64 | 694.74 |
| absent_member/1 | 732.66 | 753.99 | 752.30 | 693.61 |
| removed/1 | 2642.90 | 2380.70 | 2601.40 | 2226.60 |
| missing_room/16 | 710.71 | 671.28 | 698.78 | 675.96 |
| absent_member/16 | 741.08 | 705.07 | 764.99 | 694.83 |
| removed/16 | 2377.10 | 2219.40 | 2223.00 | 2208.40 |

The sixteen-player absent-member cells decrease from 741.08 to 705.07 ns and
764.99 to 694.83 ns. The one-player absent-member cell is slower in the first
pair and faster in the second. Missing-room cells decrease in both pairs, but
some differences are small. Successful-removal controls vary. These samples
do not establish a general latency, throughput, allocation, process-memory or
whole-node capacity gain. The deterministic resource gain is one write lock
instead of two for absent departures, with no wait behind unrelated liveness
work while retaining the room write lock. No contention timing is claimed.

```bash
bash scripts/dev-loop.sh --all-features \
  absent_player_removal_skips_liveness_and_preserves_room_state \
  player_removal_waits_for_liveness_before_commit_and_survives_cancellation \
  remove_player_from_room_refreshes_last_activity \
  test_remove_player_from_room_prunes_ready_players \
  every_activity_path_refreshes_monotonic_liveness \
  readiness_storage_lease_blocks_room_invalidation_until_commit
cargo bench --locked --bench game_room_count --no-run
# Save each revision's executable, then run original/candidate twice in order.
taskset -c 0 <saved-executable> --bench player_removal \
  --warm-up-time 1 --measurement-time 2 --sample-size 30
```

Saved binaries, complete timing logs, source snapshots, CPU details and test
logs remain in ignored `progress/session-737`. Independent source review finds
no blocking issue. This accepts a finite locking improvement only. Broader
optimization and whole-node capacity criteria in #636 remain open.

## Game-start storage validation

The game-start coordinator passes sorted player IDs to
`InMemoryDatabase::finalize_room_game`. Storage now uses that slice directly
when the IDs are strictly increasing. Arbitrary-order storage calls still
sort a copy and reject duplicates. Both paths check the count and exact
membership. Storage rejects stale, already-finalized and missing-room
requests before acquiring the liveness write lock. A valid start holds the
room lock from validation through commit and acquires the liveness lock
before changing readiness, lobby state or either activity clock.

The lock-wait regression fails at `e8589948` (Nextest `9c8a4394`). The
allocation ceiling also fails on that revision for sorted rosters of 17, 64
and 255 players in both readiness-storage states (Nextest `79b7e2f6`). The
candidate passes ten storage and concurrent game-start controls (Nextest
`c90d5cbf`), both allocation tests (Nextest `8c6d59b9`), and five live
WebSocket cases for mesh, Direct, mixed-version, host departure and late-join
plans (Nextest `071c7737`).

At 255 sorted players with prepared readiness storage, the measured call
goes from two allocations totaling 4,240 bytes to one allocation of 176 bytes.
The roster copy accounts for 4,080 bytes. The boxed storage future increases
by 16 bytes, which also adds 16 bytes to the small-room and unsorted cases
without changing their allocation counts.

The `room_finalization` Criterion group times the public storage call on an
ARM64 Linux host. It uses one room at a time and creates a fresh lobby
outside each timed successful call. The unsorted case rotates the ordered
roster by one position. Each run uses CPU 0, a one-second warm-up, a
two-second measurement window and 30 samples. Pair 1 runs original then
candidate. Pair 2 reverses the run order. All point estimates are in
microseconds.

| Storage call / player count | Original 1 | Candidate 1 | Original 2 | Candidate 2 |
| --- | ---: | ---: | ---: | ---: |
| Stale authority / 16 | 1.4326 | 1.0349 | 1.4058 | 1.0603 |
| Sorted success / 16 | 4.7453 | 4.5002 | 4.9239 | 5.2962 |
| Unsorted success / 16 | 4.9313 | 5.3804 | 5.1181 | 4.9785 |
| Stale authority / 255 | 6.2396 | 1.1678 | 6.1495 | 1.1476 |
| Sorted success / 255 | 11.906 | 11.818 | 13.214 | 14.899 |
| Unsorted success / 255 | 15.263 | 15.545 | 15.458 | 17.471 |

Stale authority decisions take 25–28% less time at 16 players and 81% less
at 255. Successful start estimates vary. Both runs show higher estimates for
the 255-player unsorted control. These figures measure storage calls on one
host. The capacity targets in #636 still require live load measurements.

```bash
cargo bench --locked --bench game_room_count --no-run
# Set saved_executable to a saved binary and run_dir to a fresh result directory.
CRITERION_HOME="$run_dir" taskset -c 0 "$saved_executable" --bench room_finalization \
  --warm-up-time 1 --measurement-time 2 --sample-size 30 --noplot
```

Saved binaries, full timing reports and allocation logs are in ignored
`progress/session-738`.

### Bounded room capture and replay checkpoint ([#775][bounded-room-run])

The steady reliable v3 JSON collector can spool raw sends, receipts and gaps
by room. A bounded queue feeds one writer. Capture ordinals preserve evidence
order across rooms. Queue and disk failures leave the spool incomplete.
The shard index reports the queue capacity and observed pending-frame high
water, including a producer reservation before enqueue.

The red two-room admission control required 57,344 bytes with a 28,672-byte
test budget. The room-wise check admits the same topology under that per-room
limit. The legacy 999-room refusal remains green.

On Linux ARM64 under WSL2, three fresh legacy and three fresh partitioned
processes read the same evidence in alternating order. All 24 reader attempts
passed, and the exact record digests matched for each shape. Peak child RSS
uses Linux `wait4`. Fixture production runs outside the measured readers.

| Rooms | Sends per player | JSONL bytes | Spool bytes | Legacy median peak KiB | Partitioned median peak KiB |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 2 | 100 | 8,540,727 | 1,938,000 | 16,908 | 16,204 |
| 2 | 400 | 34,639,527 | 8,401,024 | 26,508 | 20,844 |
| 4 | 400 | 69,279,015 | 16,802,048 | 39,292 | 20,720 |
| 8 | 400 | 138,557,991 | 33,604,096 | 65,032 | 20,856 |

The next cohort measured decoding and oracle evaluation separately. All 48
reader attempts passed. Record digests and full summary digests matched within
each shape. At 400 sends per player, median peak RSS was 29,760/23,200 KiB
for legacy/partitioned evaluation at two rooms. It was 42,736/28,820 KiB at
four rooms and 68,280/28,824 KiB at eight rooms.

A compatibility build
also ran three two-room live controls at 16 players per room, 60 sends/s,
five seconds of warm-up, and 30 seconds of measurement. The first spool build
exceeded the 250 ms generator limit and left 15,600 sends unsent. The retained
control completed all 67,232 sends with 35,266 us maximum generator lag.
Moving encoding to the writer thread let the next spool trial complete all
67,232 sends and 1,008,480 deliveries with 17,662 us maximum lag. The last
spool trial replayed its exact summary. The measurements describe these
three trials on the test host.

The room-wise evaluator uses one room of raw records for steady reliable
runs. It combines histogram buckets and selects the exact global lag
percentile. A large lag value triggers fixed-size radix rescans, with the
same nearest-rank result. Schema 11 records the room shards and a JSONL file
for control evidence. Schema 10 retains the original JSONL contract.

Set `CAPACITY_RUNNER_ROOM_SPOOL_BYTES` on the standalone capacity runner to
select room capture and cap disk use. The raw memory budget applies per room.
The evaluator preserves exact missing, duplicate, out-of-order, misrouted,
gap, and disconnect diagnostics for the supported fault cases. A foreign
receipt can scan the source shard for the requested send keys and retain
only timing matches for payload and latency accounting. Archive replay
checks global capture order before applying the same order to its first
reliable-gap diagnostic. Invalid runs retain per-sender diagnostic samples.

Raw payload size, encoded body, receipt time, and send-ledger violations
also retain their exact counts and first keys. A differential control with
11 rooms covers lexical send order and interleaved receipt order. The
evaluator includes unidentified GameData bytes and honors slow-reader
exemptions without losing outstanding counts.

One room can receive the full run-wide inbound allowance. The evaluator
includes the first event that crossed the collector's limit. Each retained
raw event is charged against the configured byte budget before insertion.
Shards that exceed the room limits can use the separately admitted
whole-run evaluator. The exact replay needs enough raw-event headroom for
any excess receipts and separate headroom for indexes and other memory.

Replay can use the whole-run evaluator for exceptional archive evidence
such as byte-total overflow, unexpected churn records, or misplaced shards.
When fallback exceeds the live memory budget, the runner retains the spool
and reports the budget reason. A provisioned replay host can set
`CAPACITY_RUNNER_REPLAY_MAX_RAW_EVENT_BYTES` without editing the archive.

The full two-room capture `301e1fb6-e1d8-4c06-970b-7b0303929577` ran for
120 seconds of warm-up and 600 seconds of measurement. All 1,382,464 sends
and 20,736,960 deliveries completed. Maximum generator lag was 36,803 us.
The 722 interval samples peaked at 35,213,312 generator RSS bytes and
34,562,048 server RSS bytes. The two spool files total 1,016,131,048 bytes.
The compatibility build wrote 3,970,022,232 bytes of JSONL and replayed its
exact summary. A fresh process independently replayed the same spool through
schema 11. Both fresh replays matched the complete summary. Their peak RSS
was 711,972 and 712,516 KiB. Local builds started after collection stopped.
Post-run wall times are outside the comparison cohort.

The integrated room-wise evaluator repeated the same workload in
`ed456b63-8bc3-4e22-9147-8ae61c504b1b` under a 707,821,568-byte raw event
budget, which admits one planned room. It completed all sends and
deliveries with 46,671 us maximum generator lag and 35,569,664 bytes peak
sampled generator RSS. The two shards contain 22,119,424 records and occupy
1,016,131,242 bytes.

Four rooms was the first short cell to exceed 250 ms of generator lag.
At five seconds of warm-up and 30 seconds of measurement, two spooled
attempts peaked at 395,687 and 304,801 us. The retained control peaked at
289,839 us. Each offered 134,464 sends. These cells were generator-invalid,
with 47,229, 18,738 and 21,008 sends unsent, respectively. Two rooms remains
the largest qualified long cell in this cohort.
Both spooled four-room attempts later replayed to their exact saved invalid
summaries under a 34,422,784-byte raw event budget. That budget admits one
planned room. The separate whole-run fallback would require four times that
planned raw storage.

For the full 999-room schedule, the preflight control measures the shortest
possible send and receipt encodings and multiplies each by its offered count.
All 11,048,652,288 offered records require at least 397,751,482,368 bytes in
the current spool format. The workspace reported 162,626,375,680 available
bytes. The standalone upper cell also refused 159,546,830,848 available
bytes before creating an output directory. A complete upper capture cannot
fit on this filesystem. A run on a provisioned host is a separate capacity
result.

Run the paired decode and evaluation experiment with
`python3 scripts/profile-capacity-spool.py <capacity-runner-test-binary> <fresh-output-dir>`.
The manual Capacity Spool Profile workflow runs the same command on hosted
ARM64 and retains the attempt reports and logs.

## Planned-record budget qualification (#775)

Issue #775 allows either streamed/bounded generator state or an explicit safe
workload budget before allocation. The planned-record budget implements the
second path.

The one-room ten-minute cell (120 s warm-up, 600 s measurement, 16 players,
60 sends/s) plans 11,059,712 send and delivery records. That is below the
default 32,000,000-record generator budget, so it is admitted. The upper
999-room shape plans 11,048,652,288 records and is refused before any output
directory or connection is created. The refusal names the full offered count;
no work is silently reduced. The regression
`planned_record_budget_admits_the_long_cell_and_refuses_the_upper_shape` pins
the boundary, and
`planned_record_budget_refuses_large_work_before_artifacts_or_connections`
pins the pre-artifact refusal.

The retained one-room long cell `d6160297-fee9-4a81-bf65-e03be13ab561`
completed all 691,232 sends and 10,368,480 exact deliveries with zero unsent
or outstanding work. Maximum generator lag was 109,869 us against the
unchanged 250,000 us bound. Sampled generator peak RSS was 736,202,752 bytes;
sampled server peak RSS was 68,837,376 bytes. The run took 1,004.66 s end to
end. Raw artifacts and the full summary are in issue #1009; the local capture
remains under `progress/session-707/long-cell/`.

The complete-fanout memory probe measures increasing synthetic workloads in a
fresh process. On Linux ARM64 at base `d7e673bd`:

| Sends per peer | Receipts | Retained event capacity (bytes) | Collected RSS (bytes) | After-oracle RSS (bytes) |
| ---: | ---: | ---: | ---: | ---: |
| 100 | 24,000 | 1,638,400 | 14,716,928 | 17,788,928 |
| 1,000 | 240,000 | 16,384,000 | 29,585,408 | 32,550,912 |
| 5,000 | 1,200,000 | 139,337,728 | 95,318,016 | 98,217,984 |

Every probe retains `summary.valid=true`, zero outstanding deliveries, and
the exact expected receipt count. Retained capacity grows with the offered
deliveries; the budget prevents the upper shape from reaching that path.
Reproduce with:

```bash
CAPACITY_MEMORY_PROBE_SENDS=5000 cargo nextest run --locked --all-features \
  --test capacity_runner --run-ignored ignored-only \
  -E 'test(generator_memory_profile_on_complete_fanout)' --no-capture
```

Reproduce the two-room live cell with a fresh output directory on Linux
ARM64. The standalone test checks the exact replay before it exits.

```bash
CAPACITY_RUNNER_ROOMS=2 CAPACITY_RUNNER_PLAYERS=16 \
CAPACITY_RUNNER_RATE_PER_SENDER=60 CAPACITY_RUNNER_PAYLOAD_BYTES=96 \
CAPACITY_RUNNER_SEED=1 CAPACITY_RUNNER_ENCODING=v3-json CAPACITY_RUNNER_CLASS=reliable \
CAPACITY_RUNNER_WARMUP_SECS=120 CAPACITY_RUNNER_DURATION_SECS=600 \
CAPACITY_RUNNER_LAG_BOUND_MS=250 CAPACITY_RUNNER_SAMPLE_INTERVAL_MS=1000 \
CAPACITY_RUNNER_RAW_EVENT_BUDGET_BYTES=707821568 CAPACITY_RUNNER_ROOM_SPOOL_BYTES=2147483648 \
CAPACITY_RUNNER_OUTPUT_DIR=progress/c3-two-room-live \
cargo test --locked --test capacity_runner \
  a_standalone_env_configured_run_writes_artifacts_and_replays -- --ignored --nocapture
```

[bounded-room-run]: https://github.com/Ambiguous-Interactive/signal-fish-server/issues/775
