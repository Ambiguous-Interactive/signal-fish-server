//! Static hygiene guards for repo *source* (integration tests + shell scripts).
//!
//! Siblings of the protocol/doc drift guards (`tests/docs_site_consistency.rs`,
//! `tests/protocol_spec_consistency.rs`). Those keep docs honest about the wire
//! contract; these keep our own tooling honest. Each guard here encodes a
//! footgun that already bit this repo and that nothing else in CI would catch:
//!
//! 1. An integration test that dials a hardcoded `ws://host:port` can only pass
//!    against a server a human started by hand, so it is invariably `#[ignore]`d
//!    — and an ignored test silently drifts from real behavior. A stale
//!    `lobby_e2e_tests.rs` kept expecting a `LobbyStateChanged` broadcast the
//!    server had stopped sending; nobody noticed because it never ran. Real
//!    integration tests use the in-process harness (a `127.0.0.1:0` listener,
//!    `ws://{addr}`), so a literal endpoint is always the wrong shape.
//!
//! 2. The dev-container bootstrap (`.devcontainer/post-create.sh`) is
//!    best-effort: optional steps are wrapped `if ! step; then warn; continue`.
//!    A function called that way must `return` non-zero, never `exit` — an `exit`
//!    inside it tears down the whole container setup and defeats the recovery
//!    (the Codex install did exactly this). This guard is deliberately scoped to
//!    bootstrap scripts: fail-fast checkers (`scripts/check-*.sh`) and
//!    fail-closed steps (`run-tla-model-check.sh` refusing an unverified jar)
//!    correctly `exit` from helpers, and must not be flagged.
//!
//! 3. A bare `pip install` may target a different interpreter than the `python3`
//!    that later imports the package; `python3 -m pip` installs into the
//!    interpreter that runs it. (`run-z3-proofs.sh` checked `python3 -c import`
//!    but installed with bare `pip`.)
//!
//! 4. A detached in-process `axum::serve` task can outlive its integration
//!    test, leaving upgraded WebSocket task graphs for LeakSanitizer to report.
//!    Real-socket tests must use the shared scoped server fixture.

#![cfg(test)]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use common::{read_file, repo_root};
use syn::parse::Parser;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::visit::Visit;
use syn::{Attribute, Expr, ExprCall, Item, ItemUse, Member, Meta, Token, UseTree};

// ---------------------------------------------------------------------------
// Guard 1 — integration tests must not hardcode a ws:// endpoint
// ---------------------------------------------------------------------------

/// True if `line` contains a hardcoded `ws://host:port` literal. The harness
/// builds endpoints from an ephemeral port (`ws://{addr}…`, starting with `{`),
/// which is fine; only a literal `host:port` (a fixed numeric port) is flagged.
fn has_hardcoded_ws_endpoint(line: &str) -> bool {
    let mut rest = line;
    while let Some(pos) = rest.find("ws://") {
        rest = &rest[pos + "ws://".len()..];
        let authority: String = rest
            .chars()
            .take_while(|c| !matches!(c, '/' | '"' | '\'' | ' ' | '\t' | '`' | ')'))
            .collect();
        let port_is_numeric = authority
            .rsplit_once(':')
            .and_then(|(_, port)| port.chars().next())
            .is_some_and(|c| c.is_ascii_digit());
        if !authority.starts_with('{') && port_is_numeric {
            return true;
        }
    }
    false
}

#[test]
fn integration_tests_do_not_hardcode_ws_endpoints() {
    let tests_dir = repo_root().join("tests");
    let mut files = Vec::new();
    collect_files(&tests_dir, "rs", &mut files);

    // Skip this guard's own source so its detection literals never self-match.
    let own = Path::new(file!()).file_name();

    let mut violations = Vec::new();
    for file in &files {
        if file.file_name() == own {
            continue;
        }
        for (i, line) in read_file(file).lines().enumerate() {
            if has_hardcoded_ws_endpoint(line) {
                violations.push(format!("  {}:{}: {}", file.display(), i + 1, line.trim()));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Integration tests must use the in-process harness — dial `ws://{{addr}}` from a \
         127.0.0.1:0 listener (`tests/e2e_tests.rs::start_test_server`), or drive the \
         server directly (`tests/test_helpers.rs::create_test_server`) — never a hardcoded \
         ws://host:port. A literal endpoint needs a hand-started server, forcing \
         `#[ignore]` and silent drift:\n{}",
        violations.join("\n")
    );
}

/// The accepted-upgrade lane must stay wired to the failed-handover callback:
/// `on_upgrade` without `on_failed_upgrade` leaves an accepted upgrade that
/// never became a socket completely unobservable (no log, no
/// `failed_after_accept` counter). The handover failure itself has no
/// public-API reproduction (hyper fails the `OnUpgrade` future only when the
/// real transport dies mid-handover), so the wiring is pinned at the source
/// level. If handler.rs ever gains a second upgrade site, teach this guard
/// about the new shape instead of weakening it.
#[test]
fn websocket_upgrade_chains_the_failed_handover_callback() {
    let path = repo_root().join("src/websocket/handler.rs");
    let source = read_file(&path);
    let failed_hook = source.find(".on_failed_upgrade(").expect(
        "handler.rs must chain .on_failed_upgrade onto the accepted upgrade: an \
                 accepted upgrade whose socket handover fails after the 101 response \
                 would otherwise be unobservable",
    );
    let upgrade_hook = source
        .find(".on_upgrade(")
        .expect("handler.rs must call .on_upgrade");
    assert!(
        failed_hook < upgrade_hook,
        ".on_upgrade must not execute before the .on_failed_upgrade builder is chained in \
         handler.rs: the callback only survives if on_failed_upgrade is applied first and \
         on_upgrade consumes the upgrade last"
    );
}

/// The effective game-data payload cap must come from one resolver.
///
/// `GameDataBytesLimits::effective_cap` owns the configured-cap-else-frame-cap
/// fallback and the `max_message_size` clamp. A direct `.cap_for(` lookup or a
/// fallback computation outside `src/config/security.rs` can drift from
/// `ProtocolInfo` disclosure and from sibling ingress lanes.
#[test]
fn game_data_effective_cap_uses_one_resolver() {
    let root = repo_root();
    let src = root.join("src");
    let mut files = Vec::new();
    collect_files(&src, "rs", &mut files);

    const HELPER_FILE: &str = "src/config/security.rs";
    const HELPER_CALL: &str = "GameDataBytesLimits::effective_cap";
    let mut violations = Vec::new();
    let mut call_sites = BTreeMap::new();

    for file in &files {
        let relative = file
            .strip_prefix(&root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        if relative.ends_with("_tests.rs") {
            continue;
        }
        let source = read_file(file);
        let production: String = source
            .lines()
            .map(|line| line.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");
        let compact: String = production
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();

        if relative != HELPER_FILE {
            if compact.contains(".cap_for(") {
                violations.push(format!(
                    "  {relative}: direct `.cap_for(` lookup outside the shared resolver"
                ));
            }
            let mut search = compact.as_str();
            while let Some(index) = search.find("max_game_data_bytes") {
                let window = &search[index..search.len().min(index + 100)];
                if window.contains(".and_then(")
                    || window.contains(".map_or(")
                    || window.contains(".unwrap_or(")
                {
                    violations.push(format!(
                        "  {relative}: fallback computation on `max_game_data_bytes` outside \
                         the shared resolver"
                    ));
                    break;
                }
                search = &search[index + "max_game_data_bytes".len()..];
            }
            let count = production.matches(HELPER_CALL).count();
            if count > 0 {
                call_sites.insert(relative.clone(), count);
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Every game-data payload cap decision must use \
         `GameDataBytesLimits::effective_cap` in `src/config/security.rs`:\n{}",
        violations.join("\n")
    );
    assert_eq!(
        call_sites,
        BTreeMap::from([
            ("src/protocol/types.rs".to_string(), 1),
            ("src/server/game_data.rs".to_string(), 2),
        ]),
        "the resolver must drive `ProtocolInfo` disclosure and both server game-data lanes; \
         update this pinned call-site list only with a new tested route"
    );
}

/// Every room baseline uses the shared snapshot projection.
///
/// `RoomJoined`, `SpectatorJoined`, and `Reconnected` share membership,
/// readiness, codec-field, and ordering rules. Their payload literals live in
/// `src/server/room_snapshot.rs`; a new baseline builder elsewhere would drift
/// from that projection. The guard scans production server source and fails on
/// direct payload construction outside the shared owner.
#[test]
fn room_baseline_payloads_use_shared_snapshot_projection() {
    let root = repo_root();
    let mut files = vec![root.join("src/server.rs")];
    collect_files(&root.join("src/server"), "rs", &mut files);

    const OWNER_FILE: &str = "src/server/room_snapshot.rs";
    const PAYLOADS: [&str; 3] = [
        "RoomJoinedPayload",
        "SpectatorJoinedPayload",
        "ReconnectedPayload",
    ];
    let mut violations = Vec::new();

    for file in &files {
        let relative = file
            .strip_prefix(&root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        if relative.ends_with("_tests.rs") || relative == OWNER_FILE {
            continue;
        }
        let source = read_file(file);
        let production: String = source
            .lines()
            .map(|line| line.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");
        let compact: String = production
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();
        for payload in PAYLOADS {
            let literal = format!("{payload}{{");
            if compact.contains(&literal) {
                violations.push(format!(
                    "  {relative}: direct `{payload}` construction outside `{OWNER_FILE}`"
                ));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Room baselines must use the shared projection in `{OWNER_FILE}`:\n{}",
        violations.join("\n")
    );
}

/// Protocol profile fields are cleared only by the shared `PlayerInfo` and
/// `SpectatorInfo` helpers.
///
/// The clearing sets are exhaustive-destructured in `src/protocol/types.rs`,
/// so a new profile field fails to compile until classified. A direct
/// `field = None` elsewhere would bypass that guard and let a new field stay
/// in a replayed or stored snapshot.
const CLEARED_PROFILE_FIELDS: [&str; 7] = [
    "epoch",
    "seq",
    "sender_index",
    "game_data_codecs",
    "game_data_format",
    "connected_at",
    "connection_info",
];

struct DirectProfileClearVisitor<'a> {
    file: &'a str,
    allow_owner_helpers: bool,
    impl_name: Option<String>,
    method_name: Option<String>,
    violations: Vec<String>,
}

impl DirectProfileClearVisitor<'_> {
    fn is_allowed_owner_helper(&self) -> bool {
        self.allow_owner_helpers
            && matches!(
                self.impl_name.as_deref(),
                Some("PlayerInfo" | "SpectatorInfo")
            )
            && matches!(
                self.method_name.as_deref(),
                Some(
                    "clear_connection_fields"
                        | "clear_compact_profile"
                        | "clear_relay_stamp_fields"
                        | "clear_v2_only_snapshot_metadata"
                        | "clear_connection_info"
                )
            )
    }
}

impl<'ast> Visit<'ast> for DirectProfileClearVisitor<'_> {
    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        let previous_impl = self.impl_name.take();
        let previous_method = self.method_name.take();
        self.impl_name = match node.self_ty.as_ref() {
            syn::Type::Path(path) => path
                .path
                .segments
                .last()
                .map(|segment| segment.ident.to_string()),
            _ => None,
        };
        syn::visit::visit_item_impl(self, node);
        self.impl_name = previous_impl;
        self.method_name = previous_method;
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        let previous_method = self.method_name.take();
        self.method_name = Some(node.sig.ident.to_string());
        syn::visit::visit_impl_item_fn(self, node);
        self.method_name = previous_method;
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        let previous_impl = self.impl_name.take();
        let previous_method = self.method_name.take();
        self.method_name = Some(node.sig.ident.to_string());
        syn::visit::visit_item_fn(self, node);
        self.impl_name = previous_impl;
        self.method_name = previous_method;
    }

    fn visit_expr_assign(&mut self, node: &'ast syn::ExprAssign) {
        if !self.is_allowed_owner_helper() {
            if let Some(field) = assignment_field_target(node.left.as_ref()) {
                if let Member::Named(member) = &field.member {
                    let name = member.to_string();
                    if CLEARED_PROFILE_FIELDS.contains(&name.as_str())
                        && is_none_path(node.right.as_ref())
                    {
                        self.violations.push(format!(
                            "  {}:{}: direct `.{name} = None`",
                            self.file,
                            line_for_span(node.left.span())
                        ));
                    }
                }
            }
        }
        syn::visit::visit_expr_assign(self, node);
    }
}

fn assignment_field_target(mut expression: &Expr) -> Option<&syn::ExprField> {
    loop {
        match expression {
            Expr::Field(field) => return Some(field),
            Expr::Paren(paren) => expression = paren.expr.as_ref(),
            Expr::Group(group) => expression = group.expr.as_ref(),
            _ => return None,
        }
    }
}

fn is_none_path(expression: &Expr) -> bool {
    matches!(
        expression,
        Expr::Path(path) if path.path.segments.last().is_some_and(|segment| segment.ident == "None")
    )
}

#[test]
fn protocol_profile_fields_clear_only_through_types_helpers() {
    let root = repo_root();
    let mut files = Vec::new();
    collect_files(&root.join("src"), "rs", &mut files);

    const OWNER_FILE: &str = "src/protocol/types.rs";
    let mut violations = Vec::new();

    for file in &files {
        let relative = file
            .strip_prefix(&root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        if is_repository_test_module(&relative) {
            continue;
        }
        let source = read_file(file);
        let parsed = syn::parse_file(&source)
            .unwrap_or_else(|error| panic!("failed to parse Rust source {relative}: {error}"));
        let mut visitor = DirectProfileClearVisitor {
            file: &relative,
            allow_owner_helpers: relative == OWNER_FILE,
            impl_name: None,
            method_name: None,
            violations: Vec::new(),
        };
        visitor.visit_file(&parsed);
        violations.extend(visitor.violations);
    }

    assert!(
        violations.is_empty(),
        "Clear protocol profile fields only through `PlayerInfo`/`SpectatorInfo` helpers in \
         `{OWNER_FILE}`:\n{}",
        violations.join("\n")
    );
}

// ---------------------------------------------------------------------------
// Guard — liveness refresh only at pinned post-validation handler sites
// ---------------------------------------------------------------------------

/// Methods that refresh client or room liveness. Handlers must call these only
/// after the frame's validation and budget admission pass (#2177, #2243).
const LIVENESS_REFRESH_CALLS: &[&str] = &[
    "maybe_update_last_seen",
    "maybe_update_last_seen_with",
    "record_client_activity",
    "record_ping",
    "refresh_client_activity",
    "refresh_client_activity_while_open",
    "refresh_socket_activity",
    "refresh_while_open",
];

/// Every production call site of a liveness refresh method, pinned by file,
/// enclosing function, statement/branch path, in-statement expression or
/// macro-token position, method, and count. A new or moved call site is a
/// review event: confirm it still runs only after validation and budget
/// admission, then update this table.
#[rustfmt::skip]
const PINNED_LIVENESS_REFRESH_SITES: &[(&str, &str, &str, &str, usize)] = &[
    ("src/server.rs", "record_client_activity", "s0/e1", "record_ping", 1),
    ("src/server/authority.rs", "handle_authority_request_from_lifecycle", "s12/s2/arm1/s1/if-else/if-then/s0/e2", "refresh_while_open", 1),
    ("src/server/game_data.rs", "handle_game_data_binary_with_lifecycle", "s8/if-else/s0/e8", "refresh_client_activity", 1),
    ("src/server/game_data.rs", "handle_game_data_binary_with_lifecycle", "s8/if-then/s4/e8", "refresh_client_activity", 1),
    ("src/server/game_data.rs", "handle_game_data_from_lifecycle", "s11/if-else/s0/e8", "refresh_client_activity", 1),
    ("src/server/game_data.rs", "handle_game_data_from_lifecycle", "s11/if-then/s2/e8", "refresh_client_activity", 1),
    ("src/server/game_data.rs", "provide_connection_info_owned", "s11/arm0/s0/if-then/s0/e2", "refresh_client_activity_while_open", 1),
    ("src/server/game_data.rs", "provide_connection_info_owned", "s6/s5/if-then/s3/if-then/s0/if-then/s0/e2", "refresh_client_activity_while_open", 1),
    ("src/server/heartbeat.rs", "handle_ping_from_lifecycle", "s5/e6", "refresh_client_activity_while_open", 1),
    ("src/server/heartbeat.rs", "handle_ping_from_lifecycle", "s9/s2/e1", "record_ping", 1),
    ("src/server/heartbeat.rs", "maybe_update_last_seen", "s0/e2", "maybe_update_last_seen_with", 1),
    ("src/server/heartbeat.rs", "record_transport_activity_from_lifecycle", "s1/e2", "refresh_socket_activity", 1),
    ("src/server/heartbeat.rs", "refresh_client_activity", "s0/e1", "record_client_activity", 1),
    ("src/server/heartbeat.rs", "refresh_client_activity", "s1/e2", "maybe_update_last_seen", 1),
    ("src/server/heartbeat.rs", "refresh_client_activity_while_open", "s0/arm0/e7", "refresh_client_activity", 1),
    ("src/server/heartbeat.rs", "refresh_client_activity_while_open", "s0/arm1/s0/e2", "refresh_client_activity", 1),
    ("src/server/heartbeat.rs", "refresh_socket_activity", "s0/s2/e2", "refresh_client_activity", 1),
    ("src/server/heartbeat.rs", "refresh_while_open", "s0/s0/e1", "record_ping", 1),
    ("src/server/heartbeat.rs", "refresh_while_open", "s0/s1/e2", "maybe_update_last_seen_with", 1),
    ("src/server/message_router.rs", "handle_game_data_codec_resync", "s13/e6", "refresh_client_activity_while_open", 1),
    ("src/server/message_router.rs", "handle_transport_status_under_lifecycle", "s2/e4", "refresh_client_activity_while_open", 1),
    ("src/server/moderation.rs", "evict_player_owned", "s10/if-then/s0/e2", "refresh_client_activity_while_open", 1),
    ("src/server/moderation.rs", "regenerate_room_code_owned", "s10/s11/arm0/s2/if-then/s0/e2", "refresh_client_activity_while_open", 1),
    ("src/server/moderation.rs", "set_room_access_owned", "s3/arm0/s0/if-then/s0/e2", "refresh_client_activity_while_open", 1),
    ("src/server/moderation.rs", "transfer_authority_owned", "s6/if-then/s0/e2", "refresh_client_activity_while_open", 1),
    ("src/server/moderation.rs", "unban_player_owned", "s3/arm0/s0/if-then/s0/e2", "refresh_client_activity_while_open", 1),
    ("src/server/ready_state.rs", "handle_player_ready_from_lifecycle", "s9/s4/if-else/if-then/s0/e2", "refresh_while_open", 1),
    ("src/server/ready_state.rs", "handle_start_game_from_lifecycle", "s10/s5/arm0/s0/if-then/s0/e2", "refresh_while_open", 1),
    ("src/server/room_service.rs", "handle_join_room_owned", "s20/arm0/s20/if-then/s0/e2", "refresh_client_activity_while_open", 1),
    ("src/server/room_service.rs", "leave_room_locked_operation", "s56/if-then/s0/e2", "refresh_client_activity_while_open", 1),
    ("src/server/session_policy.rs", "promote_to_mesh_owned", "s4/arm0/s0/if-then/s0/e2", "refresh_client_activity_while_open", 1),
    ("src/server/signaling.rs", "handle_signal_in_generation_from_lifecycle", "s25/e6", "refresh_client_activity_while_open", 1),
    ("src/server/spectator_handlers.rs", "handle_join_as_spectator_operation_from_lifecycle", "s5/if-else/if-then/s0/if-then/s0/e2", "refresh_socket_activity", 1),
    ("src/server/spectator_handlers.rs", "handle_leave_spectator_operation_from_lifecycle", "s3/s0/if-then/s0/if-then/s0/e2", "refresh_socket_activity", 1),
];

struct LivenessRefreshVisitor<'a> {
    file: &'a str,
    function_stack: Vec<String>,
    statement_path: Vec<String>,
    expression_ordinal: usize,
    sites: BTreeMap<(String, String, String, String), Vec<usize>>,
}

impl LivenessRefreshVisitor<'_> {
    fn record(&mut self, method: &str, span: proc_macro2::Span) {
        let function = self
            .function_stack
            .last()
            .cloned()
            .unwrap_or_else(|| "<module>".to_string());
        let mut path = self.statement_path.join("/");
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str(&format!("e{}", self.expression_ordinal));
        self.sites
            .entry((self.file.to_string(), function, path, method.to_string()))
            .or_default()
            .push(line_for_span(span));
    }

    fn record_if_refresh(&mut self, name: &str, span: proc_macro2::Span) {
        if LIVENESS_REFRESH_CALLS.contains(&name) {
            self.record(name, span);
        }
    }

    fn scan_macro_tokens(&mut self, tokens: proc_macro2::TokenStream, ident_ordinal: &mut usize) {
        for tree in tokens {
            match tree {
                proc_macro2::TokenTree::Group(group) => {
                    self.scan_macro_tokens(group.stream(), ident_ordinal);
                }
                proc_macro2::TokenTree::Ident(ident) => {
                    *ident_ordinal += 1;
                    if LIVENESS_REFRESH_CALLS.contains(&ident.to_string().as_str()) {
                        self.statement_path.push(format!("tok{}", *ident_ordinal));
                        self.record_if_refresh(&ident.to_string(), ident.span());
                        self.statement_path.pop();
                    }
                }
                _ => {}
            }
        }
    }
}

impl<'ast> Visit<'ast> for LivenessRefreshVisitor<'_> {
    fn visit_item(&mut self, item: &'ast Item) {
        if attrs_are_test_only(item_attrs(item)) {
            return;
        }
        syn::visit::visit_item(self, item);
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if attrs_are_test_only(&node.attrs) {
            return;
        }
        let previous_path = std::mem::take(&mut self.statement_path);
        self.function_stack.push(node.sig.ident.to_string());
        syn::visit::visit_item_fn(self, node);
        self.function_stack.pop();
        self.statement_path = previous_path;
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        if attrs_are_test_only(&node.attrs) {
            return;
        }
        let previous_path = std::mem::take(&mut self.statement_path);
        self.function_stack.push(node.sig.ident.to_string());
        syn::visit::visit_impl_item_fn(self, node);
        self.function_stack.pop();
        self.statement_path = previous_path;
    }

    fn visit_expr(&mut self, node: &'ast Expr) {
        if attrs_are_test_only(expr_attrs(node)) {
            return;
        }
        self.expression_ordinal += 1;
        syn::visit::visit_expr(self, node);
    }

    fn visit_block(&mut self, node: &'ast syn::Block) {
        for (index, statement) in node.stmts.iter().enumerate() {
            let previous_ordinal = self.expression_ordinal;
            self.expression_ordinal = 0;
            self.statement_path.push(format!("s{index}"));
            self.visit_stmt(statement);
            self.statement_path.pop();
            self.expression_ordinal = previous_ordinal;
        }
    }

    fn visit_expr_if(&mut self, node: &'ast syn::ExprIf) {
        self.visit_expr(&node.cond);
        self.statement_path.push("if-then".to_string());
        self.visit_block(&node.then_branch);
        self.statement_path.pop();
        if let Some((_, else_branch)) = &node.else_branch {
            self.statement_path.push("if-else".to_string());
            self.visit_expr(else_branch);
            self.statement_path.pop();
        }
    }

    fn visit_expr_match(&mut self, node: &'ast syn::ExprMatch) {
        self.visit_expr(&node.expr);
        for (index, arm) in node.arms.iter().enumerate() {
            if attrs_are_test_only(&arm.attrs) {
                continue;
            }
            self.statement_path.push(format!("arm{index}"));
            self.visit_arm(arm);
            self.statement_path.pop();
        }
    }

    fn visit_expr_closure(&mut self, node: &'ast syn::ExprClosure) {
        self.statement_path.push("closure".to_string());
        syn::visit::visit_expr_closure(self, node);
        self.statement_path.pop();
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        let macro_name = node
            .path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .collect::<Vec<_>>()
            .join("::");
        self.statement_path.push(format!("macro:{macro_name}"));
        let mut ident_ordinal = 0;
        self.scan_macro_tokens(node.tokens.clone(), &mut ident_ordinal);
        self.statement_path.pop();
        syn::visit::visit_macro(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        if attrs_are_test_only(&node.attrs) {
            return;
        }
        self.record_if_refresh(&node.method.to_string(), node.method.span());
        syn::visit::visit_expr_method_call(self, node);
    }

    fn visit_expr_call(&mut self, node: &'ast ExprCall) {
        if attrs_are_test_only(&node.attrs) {
            return;
        }
        if let Expr::Path(path) = node.func.as_ref() {
            if let Some(last) = path.path.segments.last() {
                self.record_if_refresh(&last.ident.to_string(), last.ident.span());
            }
        }
        syn::visit::visit_expr_call(self, node);
    }
}

fn collect_liveness_refresh_sites(
    file: &str,
    source: &str,
) -> BTreeMap<(String, String, String, String), Vec<usize>> {
    let parsed = syn::parse_file(source)
        .unwrap_or_else(|error| panic!("failed to parse Rust source {file}: {error}"));
    let mut visitor = LivenessRefreshVisitor {
        file,
        function_stack: Vec::new(),
        statement_path: Vec::new(),
        expression_ordinal: 0,
        sites: BTreeMap::new(),
    };
    visitor.visit_file(&parsed);
    visitor.sites
}

fn liveness_refresh_site_differences(
    actual: &BTreeMap<(String, String, String, String), Vec<usize>>,
    pinned: &[(&str, &str, &str, &str, usize)],
) -> Vec<String> {
    let mut expected = BTreeMap::new();
    for (file, function, path, method, count) in pinned {
        expected.insert(
            (
                (*file).to_string(),
                (*function).to_string(),
                (*path).to_string(),
                (*method).to_string(),
            ),
            *count,
        );
    }

    let mut differences = Vec::new();
    for (key, lines) in actual {
        let location = format!("{}::{} [{}] `{}`", key.0, key.1, key.2, key.3);
        match expected.get(key) {
            Some(count) if *count == lines.len() => {}
            Some(count) => differences.push(format!(
                "  {location} runs {} time(s); pinned count is {} (lines {:?})",
                lines.len(),
                count,
                lines
            )),
            None => differences.push(format!("  {location} is not pinned (lines {:?})", lines)),
        }
    }
    for (key, count) in expected {
        if !actual.contains_key(&key) {
            differences.push(format!(
                "  {}::{} [{}] `{}` is no longer pinned at that position (pinned {count})",
                key.0, key.1, key.2, key.3
            ));
        }
    }
    differences.sort();
    differences
}

#[test]
fn liveness_refresh_calls_stay_in_pinned_post_validation_sites() {
    let root = repo_root();
    let src = root.join("src");
    let mut files = Vec::new();
    collect_files(&src, "rs", &mut files);

    let mut actual: BTreeMap<(String, String, String, String), Vec<usize>> = BTreeMap::new();
    for file in &files {
        let relative = file
            .strip_prefix(&root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        if is_repository_test_module(&relative) {
            continue;
        }
        let source = read_file(file);
        let mut sites = collect_liveness_refresh_sites(&relative, &source);
        for (key, lines) in sites.iter_mut() {
            actual.entry(key.clone()).or_default().append(lines);
        }
    }

    let differences = liveness_refresh_site_differences(&actual, PINNED_LIVENESS_REFRESH_SITES);
    let actual_entries = actual
        .iter()
        .map(|(key, lines)| {
            format!(
                "    ({:?}, {:?}, {:?}, {:?}, {}),",
                key.0,
                key.1,
                key.2,
                key.3,
                lines.len()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        differences.is_empty(),
        "Liveness refresh must stay at the pinned post-validation handler sites (#2243). \
         A new, moved, or repeated refresh call must run only after the frame's validation \
         and budget admission pass; update PINNED_LIVENESS_REFRESH_SITES after review:\n{}\n\n\
         Actual pinned set:\n{}",
        differences.join("\n"),
        actual_entries
    );
}

// ---------------------------------------------------------------------------
// Guard 2 — in-process Axum servers must use the scoped fixture
// ---------------------------------------------------------------------------

#[test]
fn integration_tests_do_not_detach_axum_servers() {
    let tests_dir = repo_root().join("tests");
    let fixture = tests_dir.join("test_helpers.rs");
    let own = Path::new(file!()).file_name();
    let mut files = Vec::new();
    collect_files(&tests_dir, "rs", &mut files);

    let mut violations = Vec::new();
    for file in files {
        if file == fixture || file.file_name() == own {
            continue;
        }
        for (index, line) in read_file(&file).lines().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            if code.contains("axum::serve(") {
                violations.push(format!("  {}:{}", file.display(), index + 1));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Integration tests must not call axum::serve directly; detached serve tasks retain \
         WebSocket ownership graphs at process exit. Use test_helpers::RunningTestServer, whose \
         Drop contract requires awaited shutdown:\n{}",
        violations.join("\n")
    );
}

// ---------------------------------------------------------------------------
// Guard 3 — bootstrap functions must `return`, never `exit`
// ---------------------------------------------------------------------------

/// Scripts whose contract is "warn and continue on optional-step failure", so a
/// function reachable from a recovery site (`if ! f` / `f ||`) must not `exit`.
/// Intentionally narrow: fail-fast/fail-closed scripts exit from helpers on
/// purpose and would be false-positived by this rule.
const BOOTSTRAP_SCRIPTS: &[&str] = &[".devcontainer/post-create.sh"];

struct ShellFn {
    name: String,
    body: String,
}

/// Reduce a shell script to *code only*, preserving line count: comments,
/// quoted-string bodies, and heredoc bodies are blanked out. Every downstream
/// step (brace matching, statement/token scanning) then operates on text where a
/// `{`, `}`, `exit`, or `name()` can only be real code — never something that
/// merely appears inside a string, comment, or a heredoc that writes another
/// script (which `post-create.sh` does). This is what makes the analysis robust
/// rather than a fragile regex over raw text.
fn strip_shell_noise(src: &str) -> String {
    let mut cleaned = String::with_capacity(src.len());
    let mut heredoc_terminator: Option<String> = None;
    for line in src.lines() {
        if let Some(term) = &heredoc_terminator {
            // Drop the heredoc body; its terminator (accepting `<<-` indentation)
            // ends the block. The blank line keeps line numbers aligned.
            if line.trim() == term.as_str() {
                heredoc_terminator = None;
            }
        } else {
            let (code, opened) = scan_shell_line(line);
            heredoc_terminator = opened;
            cleaned.push_str(&code);
        }
        cleaned.push('\n');
    }
    cleaned
}

/// Single quote-aware pass over one line: returns the line with comments and
/// quoted-string bodies removed, plus any heredoc terminator the line opens.
/// Doing both in one pass (tracking quote state) is what makes it correct — a
/// `<<` inside a string is ignored, yet a quoted delimiter (`<<'EOF'`) is still
/// captured. Char-based throughout, so multibyte input never panics.
fn scan_shell_line(line: &str) -> (String, Option<String>) {
    let mut out = String::with_capacity(line.len());
    let mut heredoc = None;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            // Single quotes are literal in shell — no escapes.
            '\'' => {
                for d in chars.by_ref() {
                    if d == '\'' {
                        break;
                    }
                }
            }
            // Double quotes honor backslash escapes.
            '"' => {
                while let Some(d) = chars.next() {
                    match d {
                        '\\' => {
                            chars.next();
                        }
                        '"' => break,
                        _ => {}
                    }
                }
            }
            // A `#` begins a comment only at a word boundary (line start or after
            // whitespace); elsewhere it is an ordinary character (e.g. `a#b`).
            '#' if out.chars().last().is_none_or(char::is_whitespace) => break,
            '<' if chars.peek() == Some(&'<') => {
                chars.next(); // consume the second '<'
                out.push_str("<<");
                if chars.peek() == Some(&'<') {
                    chars.next(); // `<<<` is a here-string, not a heredoc
                    out.push('<');
                } else {
                    heredoc = parse_heredoc_delimiter(&mut chars);
                }
            }
            _ => out.push(c),
        }
    }
    (out, heredoc)
}

/// Parse a heredoc delimiter immediately after `<<`: optional `-`, whitespace,
/// optional quote, then the terminator word. Returns the word only if it starts
/// like an identifier, so a left-shift `$((x << 2))` (digit) is not mistaken for
/// a heredoc. Consumes exactly the delimiter from `chars`.
fn parse_heredoc_delimiter(chars: &mut std::iter::Peekable<std::str::Chars>) -> Option<String> {
    if chars.peek() == Some(&'-') {
        chars.next();
    }
    while chars.peek().is_some_and(|c| *c == ' ' || *c == '\t') {
        chars.next();
    }
    if matches!(chars.peek(), Some('\'') | Some('"')) {
        chars.next();
    }
    let mut word = String::new();
    while let Some(&c) = chars.peek() {
        if c.is_ascii_alphanumeric() || c == '_' {
            word.push(c);
            chars.next();
        } else {
            break;
        }
    }
    word.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        .then_some(word)
}

/// Split already-noise-stripped script text into statement segments on `;`, `&`,
/// and `|` (so `&&`/`||`/pipes all break statements), trimmed and non-empty.
fn statements(text: &str) -> Vec<String> {
    text.lines()
        .flat_map(|line| line.split([';', '&', '|']))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// The first command token of a statement, after peeling leading control
/// keywords/operators (`if`, `then`, `!`, …), a `sudo` prefix, and any leading
/// `VAR=value` environment assignments — so `sudo pip` / `FOO=1 pip` still
/// resolve to `pip`.
fn first_token(stmt: &str) -> Option<&str> {
    let mut s = stmt.trim();
    loop {
        if let Some(rest) = [
            "if ", "then ", "else ", "elif ", "do ", "while ", "until ", "! ", "{ ", "( ", "sudo ",
        ]
        .iter()
        .find_map(|kw| s.strip_prefix(kw))
        {
            s = rest.trim_start();
            continue;
        }
        match s.split_once(char::is_whitespace) {
            Some((head, rest)) if is_env_assignment(head) => s = rest.trim_start(),
            _ => break,
        }
    }
    s.split_whitespace().next()
}

/// True if `token` is a `NAME=value` environment assignment (a valid identifier
/// left of `=`), as opposed to a flag like `--set=x`.
fn is_env_assignment(token: &str) -> bool {
    match token.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && name
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        }
        None => false,
    }
}

/// Parse `name() { … }` and `function name { … }` definitions from already-
/// noise-stripped script text, capturing each body by brace matching.
fn parse_shell_functions(cleaned: &str) -> Vec<ShellFn> {
    let lines: Vec<&str> = cleaned.lines().collect();
    let mut fns = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        let (header, had_function_keyword) = match trimmed.strip_prefix("function ") {
            Some(rest) => (rest.trim(), true),
            None => (trimmed, false),
        };
        if let Some(name) = function_header_name(header, had_function_keyword) {
            let mut depth = 0i32;
            let mut started = false;
            let mut body = String::new();
            let mut j = i;
            while j < lines.len() {
                // On the header line the body begins right after the opening `{`,
                // so a one-liner `f() { exit 1; }` is captured too. Brace depth is
                // still counted over the whole line.
                let segment = match (j == i, lines[j].find('{')) {
                    (true, Some(brace)) => &lines[j][brace + 1..],
                    (true, None) => "",
                    (false, _) => lines[j],
                };
                for c in lines[j].chars() {
                    match c {
                        '{' => {
                            depth += 1;
                            started = true;
                        }
                        '}' => depth -= 1,
                        _ => {}
                    }
                }
                if started {
                    body.push_str(segment);
                    body.push('\n');
                }
                if started && depth <= 0 {
                    break;
                }
                j += 1;
            }
            fns.push(ShellFn { name, body });
            i = j + 1;
        } else {
            i += 1;
        }
    }
    fns
}

/// Extract the function name from a definition header: `name()` (optionally
/// followed by `{`), or — when the line began with the `function` keyword — a
/// bare `name` / `name {`. Returns `None` if the line is not a definition.
fn function_header_name(header: &str, had_function_keyword: bool) -> Option<String> {
    if let Some(paren) = header.find("()") {
        let name = header[..paren].trim();
        let after = header[paren + 2..].trim();
        return (is_function_name(name) && (after.is_empty() || after.starts_with('{')))
            .then(|| name.to_string());
    }
    if had_function_keyword {
        let name = header.split_whitespace().next()?.trim_end_matches('{');
        return is_function_name(name).then(|| name.to_string());
    }
    None
}

fn is_function_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '.'))
}

/// Function names invoked at a *recovery* site — `if ! NAME` / `! NAME` (the
/// caller branches on the failure) or `NAME ||` (the caller recovers from it),
/// spaced or not (`NAME||warn`). Token-based on noise-stripped text, so name
/// boundaries are exact (no `foo`/`foobar` confusion) and a name inside a
/// string/comment cannot match.
fn recovery_call_targets(cleaned: &str, names: &BTreeSet<String>) -> BTreeSet<String> {
    let mut targets = BTreeSet::new();
    for line in cleaned.lines() {
        let tokens: Vec<&str> = line
            .split(|c: char| c.is_whitespace() || c == ';')
            .filter(|t| !t.is_empty())
            .collect();
        for (k, &tok) in tokens.iter().enumerate() {
            let next = tokens.get(k + 1);
            // `! NAME` — caller branches on the failure.
            if tok == "!" && next.is_some_and(|n| names.contains(*n)) {
                targets.insert((*next.unwrap()).to_string());
            }
            // `NAME||…` (unspaced) or `NAME ||` (next token starts with `||`).
            match tok.split_once("||") {
                Some((head, _)) if names.contains(head) => {
                    targets.insert(head.to_string());
                }
                None if names.contains(tok) && next.is_some_and(|n| n.starts_with("||")) => {
                    targets.insert(tok.to_string());
                }
                _ => {}
            }
        }
    }
    targets
}

/// The functions in `script_src` that are invoked at a recovery site (`if ! f` /
/// `f ||`) yet can still `exit` — directly or transitively. Factored out of the
/// guard so it can be unit-tested on synthetic scripts.
fn recoverable_functions_that_can_exit(script_src: &str) -> BTreeSet<String> {
    let cleaned = strip_shell_noise(script_src);
    let fns = parse_shell_functions(&cleaned);
    let names: BTreeSet<String> = fns.iter().map(|f| f.name.clone()).collect();

    // Functions that `exit` directly, grown to everything that can reach an
    // `exit` through the call graph (fixed-point closure — terminates because the
    // set only grows and is bounded by `names`).
    let mut can_exit: BTreeSet<String> = fns
        .iter()
        .filter(|f| {
            statements(&f.body)
                .iter()
                .any(|s| first_token(s) == Some("exit"))
        })
        .map(|f| f.name.clone())
        .collect();
    loop {
        let mut changed = false;
        for f in &fns {
            if !can_exit.contains(&f.name)
                && statements(&f.body)
                    .iter()
                    .filter_map(|s| first_token(s))
                    .any(|t| can_exit.contains(t))
            {
                can_exit.insert(f.name.clone());
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    recovery_call_targets(&cleaned, &names)
        .into_iter()
        .filter(|name| can_exit.contains(name))
        .collect()
}

#[test]
fn bootstrap_recoverable_functions_do_not_exit() {
    let root = repo_root();
    let mut violations = Vec::new();
    for rel in BOOTSTRAP_SCRIPTS {
        for name in recoverable_functions_that_can_exit(&read_file(&root.join(rel))) {
            violations.push(format!(
                "  {rel}: `{name}` is invoked at a recovery site (`if ! …` / `… ||`) but can still `exit`"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "A bootstrap function whose caller recovers from failure must `return` a \
         non-zero status, not `exit` — an `exit` aborts the whole setup and defeats \
         the `if ! step; then warn; continue` handling:\n{}",
        violations.join("\n")
    );
}

// ---------------------------------------------------------------------------
// Guard 4 — install Python packages via the interpreter's own pip module
// ---------------------------------------------------------------------------

#[test]
fn scripts_install_python_packages_via_python_m_pip() {
    let mut violations = Vec::new();
    for script in operational_shell_scripts() {
        let raw = read_file(&script);
        let cleaned = strip_shell_noise(&raw);
        // `strip_shell_noise` preserves line count, so cleaned/raw lines align;
        // detect on cleaned text (no `pip` in a comment/string), report the raw.
        for (i, (raw_line, cleaned_line)) in raw.lines().zip(cleaned.lines()).enumerate() {
            let invokes_bare_pip = statements(cleaned_line)
                .iter()
                .any(|s| matches!(first_token(s), Some("pip" | "pip3")));
            if invokes_bare_pip {
                violations.push(format!(
                    "  {}:{}: {}",
                    script.display(),
                    i + 1,
                    raw_line.trim()
                ));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Install Python packages with `python3 -m pip` so they land in the \
         interpreter that runs them; a bare `pip` may target a different Python:\n{}",
        violations.join("\n")
    );
}

// ---------------------------------------------------------------------------
// Guard 5 — production payload decoders use the shared boundary (#2239)
// ---------------------------------------------------------------------------

const ALLOWED_DIRECT_DECODERS: &[(&str, &str)] = &[
    (
        "src/protocol/binary.rs",
        "shared payload boundary helpers; the single production owner for \
         MessagePack depth/trailing checks and relayed JSON payload decoding",
    ),
    (
        "src/security/connect_token.rs",
        "signed connect-token JSON payload, not a relayed binary GameData \
         payload; serde_json enforces one complete JSON value and its depth limit",
    ),
];

const FORBIDDEN_DIRECT_CALLS: &[&str] = &[
    "rmp_serde::from_slice",
    "rmp_serde::from_reader",
    "serde_json::from_slice",
];

const FORBIDDEN_GLOB_PREFIXES: &[&str] = &["rmp_serde", "serde_json"];

#[test]
fn production_binary_payload_decoders_use_the_shared_boundary() {
    let root = repo_root();
    let allowed: BTreeSet<&str> = ALLOWED_DIRECT_DECODERS
        .iter()
        .map(|(path, _)| *path)
        .collect();
    let mut files = Vec::new();
    collect_files(&root.join("src"), "rs", &mut files);
    let mut violations = Vec::new();
    let mut observed = BTreeSet::new();

    for file in &files {
        let relative = file
            .strip_prefix(&root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        if is_repository_test_module(&relative) {
            continue;
        }
        let content = read_file(file);
        let hits = direct_decoder_hits(&relative, &content);
        if hits.is_empty() {
            continue;
        }
        observed.insert(relative.clone());
        if !allowed.contains(relative.as_str()) {
            violations.extend(hits);
        }
    }

    assert!(
        violations.is_empty(),
        "Production direct payload decoders must use the shared boundary in \
         src/protocol/binary.rs or carry an explicit allowlist reason:\n{}",
        violations.join("\n")
    );

    for (path, reason) in ALLOWED_DIRECT_DECODERS {
        assert!(
            !reason.trim().is_empty(),
            "{path} allowlist entry needs a reason"
        );
        assert!(
            root.join(path).is_file(),
            "allowlisted production decoder file is missing: {path}"
        );
        assert!(
            observed.contains(*path),
            "allowlist entry is stale; no direct decoder call remains in {path}"
        );
    }
}

fn is_repository_test_module(path: &str) -> bool {
    path.ends_with("_tests.rs") || path.ends_with("_test.rs") || path.ends_with("/tests.rs")
}

fn direct_decoder_hits(file: &str, content: &str) -> Vec<String> {
    let parsed = syn::parse_file(content)
        .unwrap_or_else(|error| panic!("failed to parse Rust source {file}: {error}"));
    let mut visitor = DirectDecoderVisitor {
        file,
        violations: Vec::new(),
    };
    visitor.visit_file(&parsed);
    visitor.violations
}

struct DirectDecoderVisitor<'file> {
    file: &'file str,
    violations: Vec<String>,
}

impl Visit<'_> for DirectDecoderVisitor<'_> {
    fn visit_item(&mut self, item: &Item) {
        if attrs_are_test_only(item_attrs(item)) {
            return;
        }
        syn::visit::visit_item(self, item);
    }

    fn visit_expr(&mut self, expr: &Expr) {
        if attrs_are_test_only(expr_attrs(expr)) {
            return;
        }
        syn::visit::visit_expr(self, expr);
    }

    fn visit_item_use(&mut self, node: &ItemUse) {
        if attrs_are_test_only(&node.attrs) {
            return;
        }
        let mut imported = Vec::new();
        collect_use_paths(&node.tree, &mut Vec::new(), &mut imported);
        for path in imported {
            if let Some(reason) = forbidden_import_reason(&path) {
                self.violations.push(format!(
                    "{}:{}: production import `{path}` ({reason})",
                    self.file,
                    line_for_span(node.span())
                ));
            }
        }
        syn::visit::visit_item_use(self, node);
    }

    fn visit_expr_call(&mut self, node: &ExprCall) {
        if attrs_are_test_only(&node.attrs) {
            return;
        }
        if let Expr::Path(path) = node.func.as_ref() {
            let path = path
                .path
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect::<Vec<_>>()
                .join("::");
            if FORBIDDEN_DIRECT_CALLS.contains(&path.as_str()) {
                self.violations.push(format!(
                    "{}:{}: production direct decoder call `{path}`",
                    self.file,
                    line_for_span(node.span())
                ));
            }
        }
        syn::visit::visit_expr_call(self, node);
    }
}

fn forbidden_import_reason(path: &str) -> Option<&'static str> {
    if FORBIDDEN_DIRECT_CALLS.contains(&path) {
        return Some("imports a direct payload decoder");
    }
    for prefix in FORBIDDEN_GLOB_PREFIXES {
        if path == format!("{prefix}::*") {
            return Some("wildcard import exposes direct payload decoders");
        }
    }
    None
}

fn collect_use_paths(tree: &UseTree, prefix: &mut Vec<String>, out: &mut Vec<String>) {
    match tree {
        UseTree::Path(path) => {
            prefix.push(path.ident.to_string());
            collect_use_paths(&path.tree, prefix, out);
            prefix.pop();
        }
        UseTree::Name(name) => {
            let mut full = prefix.clone();
            full.push(name.ident.to_string());
            out.push(full.join("::"));
        }
        UseTree::Rename(rename) => {
            let mut full = prefix.clone();
            full.push(rename.ident.to_string());
            out.push(full.join("::"));
        }
        UseTree::Glob(_) => out.push(format!("{}::*", prefix.join("::"))),
        UseTree::Group(group) => {
            for item in &group.items {
                collect_use_paths(item, prefix, out);
            }
        }
    }
}

fn attrs_are_test_only(attrs: &[Attribute]) -> bool {
    attrs.iter().any(attr_is_test_only)
}

fn attr_is_test_only(attr: &Attribute) -> bool {
    if attr.path().is_ident("test") {
        return true;
    }
    if attr
        .path()
        .segments
        .last()
        .is_some_and(|segment| segment.ident == "test")
        && attr.path().segments.len() > 1
    {
        return true;
    }
    match &attr.meta {
        Meta::List(list) if list.path.is_ident("cfg") => cfg_list_items(list)
            .is_some_and(|items| matches!(items.as_slice(), [item] if cfg_meta_is_test_only(item))),
        _ => false,
    }
}

fn cfg_meta_is_test_only(meta: &Meta) -> bool {
    match meta {
        Meta::Path(path) => path.is_ident("test") || path.is_ident("signal_fish_repository_tests"),
        Meta::List(list) if list.path.is_ident("all") => {
            cfg_list_items(list).is_some_and(|items| items.iter().any(cfg_meta_is_test_only))
        }
        Meta::List(list) if list.path.is_ident("any") => cfg_list_items(list)
            .is_some_and(|items| !items.is_empty() && items.iter().all(cfg_meta_is_test_only)),
        _ => false,
    }
}

fn cfg_list_items(list: &syn::MetaList) -> Option<Vec<Meta>> {
    Punctuated::<Meta, Token![,]>::parse_terminated
        .parse2(list.tokens.clone())
        .ok()
        .map(|items| items.into_iter().collect())
}

fn item_attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(item) => &item.attrs,
        Item::Enum(item) => &item.attrs,
        Item::ExternCrate(item) => &item.attrs,
        Item::Fn(item) => &item.attrs,
        Item::ForeignMod(item) => &item.attrs,
        Item::Impl(item) => &item.attrs,
        Item::Macro(item) => &item.attrs,
        Item::Mod(item) => &item.attrs,
        Item::Static(item) => &item.attrs,
        Item::Struct(item) => &item.attrs,
        Item::Trait(item) => &item.attrs,
        Item::TraitAlias(item) => &item.attrs,
        Item::Type(item) => &item.attrs,
        Item::Union(item) => &item.attrs,
        Item::Use(item) => &item.attrs,
        _ => &[],
    }
}

fn expr_attrs(expr: &Expr) -> &[Attribute] {
    match expr {
        Expr::Array(expr) => &expr.attrs,
        Expr::Assign(expr) => &expr.attrs,
        Expr::Async(expr) => &expr.attrs,
        Expr::Await(expr) => &expr.attrs,
        Expr::Binary(expr) => &expr.attrs,
        Expr::Block(expr) => &expr.attrs,
        Expr::Break(expr) => &expr.attrs,
        Expr::Call(expr) => &expr.attrs,
        Expr::Cast(expr) => &expr.attrs,
        Expr::Closure(expr) => &expr.attrs,
        Expr::Const(expr) => &expr.attrs,
        Expr::Continue(expr) => &expr.attrs,
        Expr::Field(expr) => &expr.attrs,
        Expr::ForLoop(expr) => &expr.attrs,
        Expr::Group(expr) => &expr.attrs,
        Expr::If(expr) => &expr.attrs,
        Expr::Index(expr) => &expr.attrs,
        Expr::Infer(expr) => &expr.attrs,
        Expr::Let(expr) => &expr.attrs,
        Expr::Lit(expr) => &expr.attrs,
        Expr::Loop(expr) => &expr.attrs,
        Expr::Macro(expr) => &expr.attrs,
        Expr::Match(expr) => &expr.attrs,
        Expr::MethodCall(expr) => &expr.attrs,
        Expr::Paren(expr) => &expr.attrs,
        Expr::Path(expr) => &expr.attrs,
        Expr::Range(expr) => &expr.attrs,
        Expr::RawAddr(expr) => &expr.attrs,
        Expr::Reference(expr) => &expr.attrs,
        Expr::Repeat(expr) => &expr.attrs,
        Expr::Return(expr) => &expr.attrs,
        Expr::Struct(expr) => &expr.attrs,
        Expr::Try(expr) => &expr.attrs,
        Expr::TryBlock(expr) => &expr.attrs,
        Expr::Tuple(expr) => &expr.attrs,
        Expr::Unary(expr) => &expr.attrs,
        Expr::Unsafe(expr) => &expr.attrs,
        Expr::While(expr) => &expr.attrs,
        Expr::Yield(expr) => &expr.attrs,
        _ => &[],
    }
}

fn line_for_span(span: proc_macro2::Span) -> usize {
    let start = span.start();
    if start.line == 0 {
        1
    } else {
        start.line
    }
}

// ---------------------------------------------------------------------------
// Shared file collection
// ---------------------------------------------------------------------------

/// Operational shell scripts (the ones CI/devcontainer actually execute).
/// Excludes vendored (`node_modules`), build (`target`), and illustrative
/// `.llm/code-samples` scripts.
fn operational_shell_scripts() -> Vec<PathBuf> {
    let root = repo_root();
    let mut files = Vec::new();
    for dir in ["scripts", ".devcontainer", ".github"] {
        let path = root.join(dir);
        if path.is_dir() {
            collect_files(&path, "sh", &mut files);
        }
    }
    files
}

/// Recursively collect files with the given extension, skipping vendored and
/// build directories.
fn collect_files(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries {
        let path = entry.expect("dir entry").path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if path.is_dir() {
            if !matches!(name, "node_modules" | "target" | ".git") {
                collect_files(&path, ext, out);
            }
        } else if path.extension().is_some_and(|e| e == ext) {
            out.push(path);
        }
    }
}

// ---------------------------------------------------------------------------
// Unit tests for the analysis helpers (lock in the tricky shell/ws edge cases
// so the GUARDS themselves cannot silently regress into false pos/negatives)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod helper_tests {
    use super::*;

    #[test]
    fn flags_exit_in_recoverable_function_directly_and_transitively() {
        let direct = "f() { exit 1; }\nif ! f; then warn; fi\n";
        assert!(recoverable_functions_that_can_exit(direct).contains("f"));

        let transitive = "inner() { exit 1; }\nouter() { inner; }\nouter || warn\n";
        assert!(recoverable_functions_that_can_exit(transitive).contains("outer"));
    }

    #[test]
    fn does_not_flag_exit_only_at_a_fatal_call_site() {
        // Called bare (not `if ! f` / `f ||`): a fatal `exit` is intended.
        let fatal = "f() { exit 1; }\nf\n";
        assert!(recoverable_functions_that_can_exit(fatal).is_empty());
    }

    #[test]
    fn exit_inside_a_heredoc_body_is_not_a_function_exit() {
        // Reviewer #1: a function that WRITES a script containing `exit` must not
        // be flagged — the `exit` is data, not control flow.
        let src = "\
gen() {
  cat > out.sh <<'SH'
if [ -z \"$1\" ]; then exit 1; fi
SH
}
if ! gen; then warn; fi
";
        assert!(recoverable_functions_that_can_exit(src).is_empty());
    }

    #[test]
    fn brace_inside_a_string_does_not_corrupt_function_boundaries() {
        // Reviewer #2: a `}` in a string must not prematurely close a function and
        // hide a later real `exit`.
        let src = "danger() {\n  echo \"literal } brace\"\n  exit 1\n}\ndanger || warn\n";
        assert!(recoverable_functions_that_can_exit(src).contains("danger"));
    }

    #[test]
    fn parses_the_function_keyword_form() {
        // Reviewer #3: `function name { … }` (no parens) must be parsed.
        let src = "function f {\n  exit 1\n}\nf || warn\n";
        assert!(recoverable_functions_that_can_exit(src).contains("f"));
    }

    #[test]
    fn first_token_peels_sudo_and_env_assignments() {
        // Reviewer #5: `sudo pip` / `FOO=1 pip` still resolve to `pip`.
        assert_eq!(first_token("sudo pip install x"), Some("pip"));
        assert_eq!(first_token("FOO=1 pip install x"), Some("pip"));
        assert_eq!(first_token("python3 -m pip install x"), Some("python3"));
        assert_eq!(
            first_token("if ! install_codex_cli"),
            Some("install_codex_cli")
        );
        assert!(!is_env_assignment("--set=x")); // a flag is not an assignment
    }

    #[test]
    fn ws_endpoint_detection_flags_only_literal_numeric_ports() {
        assert!(has_hardcoded_ws_endpoint(
            r#"connect("ws://127.0.0.1:3536/ws")"#
        ));
        assert!(!has_hardcoded_ws_endpoint(r#"format!("ws://{addr}/ws")"#));
        assert!(!has_hardcoded_ws_endpoint(
            r#"format!("ws://127.0.0.1:{port}/ws")"#
        ));
        assert!(!has_hardcoded_ws_endpoint(r#""ws://localhost/health""#)); // no port
    }

    #[test]
    fn detects_unspaced_recovery_operator() {
        // Reviewer A #3: `NAME||warn` (no spaces) is the same recovery site as
        // `NAME || warn` in bash and must be detected too.
        let src = "f() {\n  exit 1\n}\nf||warn\n";
        assert!(recoverable_functions_that_can_exit(src).contains("f"));
    }

    #[test]
    fn direct_decoder_scan_detects_qualified_grouped_and_aliased_paths() {
        let qualified = r#"
fn decode(bytes: &[u8]) {
    let _ = rmp_serde::from_slice::<serde_json::Value>(bytes);
    let _ = serde_json::from_slice::<serde_json::Value>(bytes);
}
"#;
        let qualified_hits = direct_decoder_hits("src/example.rs", qualified);
        assert_eq!(
            qualified_hits.len(),
            2,
            "qualified direct calls must be flagged: {qualified_hits:?}"
        );
        assert!(qualified_hits
            .iter()
            .any(|hit| hit.contains("rmp_serde::from_slice")));
        assert!(qualified_hits
            .iter()
            .any(|hit| hit.contains("serde_json::from_slice")));

        let grouped = r#"
use rmp_serde::{encode::write_named, from_slice};
fn decode(bytes: &[u8]) {
    let _ = from_slice::<serde_json::Value>(bytes);
    let _ = write_named;
}
"#;
        let grouped_hits = direct_decoder_hits("src/example.rs", grouped);
        assert!(
            grouped_hits
                .iter()
                .any(|hit| hit.contains("rmp_serde::from_slice")),
            "grouped rmp_serde import must be flagged: {grouped_hits:?}"
        );

        let aliased = r#"
use serde_json::from_slice as decode_json;
use rmp_serde::*;
"#;
        let aliased_hits = direct_decoder_hits("src/example.rs", aliased);
        assert!(
            aliased_hits
                .iter()
                .any(|hit| hit.contains("serde_json::from_slice")),
            "aliased serde_json import must be flagged: {aliased_hits:?}"
        );
        assert!(
            aliased_hits.iter().any(|hit| hit.contains("rmp_serde::*")),
            "wildcard rmp_serde import must be flagged: {aliased_hits:?}"
        );
    }

    #[test]
    fn direct_decoder_scan_ignores_test_only_modules_and_comments() {
        let fixture = r#"
// rmp_serde::from_slice is named in a comment.
const EXAMPLE: &str = "serde_json::from_slice";

#[cfg(test)]
mod tests {
    use rmp_serde::from_slice;

    fn decode(bytes: &[u8]) {
        let _ = from_slice::<serde_json::Value>(bytes);
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
mod repository_tests {
    fn decode(bytes: &[u8]) {
        let _ = rmp_serde::from_slice::<serde_json::Value>(bytes);
    }
}
"#;
        assert!(
            direct_decoder_hits("src/example.rs", fixture).is_empty(),
            "test-only modules and comments must not be flagged"
        );
    }

    #[test]
    fn profile_field_clear_visitor_handles_multiline_and_ignores_comments() {
        let fixture = r#"
// player.epoch = None in a comment is not an assignment.
fn clear(player: &mut PlayerInfo) {
    player
        .epoch
        = None;
    player.game_data_format = Some(GameDataEncoding::MessagePack);
    (player.seq) = Option::None;
    player.sender_index = Option::<u32>::None;
}
"#;
        let parsed = syn::parse_file(fixture).expect("fixture parses");
        let mut visitor = DirectProfileClearVisitor {
            file: "src/example.rs",
            allow_owner_helpers: false,
            impl_name: None,
            method_name: None,
            violations: Vec::new(),
        };
        visitor.visit_file(&parsed);
        assert_eq!(visitor.violations.len(), 3, "{:?}", visitor.violations);
        assert!(visitor.violations[0].contains(".epoch = None"));
        assert!(visitor.violations[1].contains(".seq = None"));
        assert!(visitor.violations[2].contains(".sender_index = None"));
    }

    #[test]
    fn profile_field_clear_visitor_allows_only_owner_helpers_in_types_file() {
        let fixture = r#"
impl PlayerInfo {
    fn clear_connection_fields(&mut self) {
        self.epoch = None;
    }

    fn other(&mut self) {
        self.seq = None;
    }
}

impl Other {
    fn clear_connection_fields(&mut self) {
        self.sender_index = None;
    }
}
"#;
        let parsed = syn::parse_file(fixture).expect("fixture parses");
        let mut visitor = DirectProfileClearVisitor {
            file: "src/protocol/types.rs",
            allow_owner_helpers: true,
            impl_name: None,
            method_name: None,
            violations: Vec::new(),
        };
        visitor.visit_file(&parsed);
        assert_eq!(visitor.violations.len(), 2, "{:?}", visitor.violations);
        assert!(visitor.violations[0].contains(".seq = None"));
        assert!(visitor.violations[1].contains(".sender_index = None"));
    }

    #[test]
    fn liveness_refresh_visitor_flags_new_pre_validation_and_test_only_calls() {
        let fixture = r#"
// self.refresh_client_activity_while_open(&player, None).await; in a comment
async fn handle_client_message_with_lifecycle(&self, player: &PlayerId) {
    self.refresh_client_activity_while_open(player, None).await;
    let _ = player;
}

#[cfg(test)]
mod tests {
    async fn test_only(&self, player: &PlayerId) {
        self.refresh_client_activity(player).await;
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
mod repository_tests {
    async fn test_only(&self, player: &PlayerId) {
        self.record_ping(player);
    }
}

async fn expression_cfg(&self, player: &PlayerId) {
    #[cfg(test)]
    {
        self.refresh_client_activity(player).await;
    }
    #[cfg(all(test, signal_fish_repository_tests))]
    self.record_client_activity(player);
    self.maybe_update_last_seen(player).await;
}
"#;
        let sites = collect_liveness_refresh_sites("src/server/example.rs", fixture);
        assert_eq!(sites.len(), 2, "{sites:?}");
        let differences = liveness_refresh_site_differences(&sites, &[]);
        assert_eq!(differences.len(), 2, "{differences:?}");
        assert!(
            differences.iter().any(|difference| {
                difference.contains("handle_client_message_with_lifecycle")
                    && difference.contains("refresh_client_activity_while_open")
                    && difference.contains("[s0/e2]")
            }),
            "{differences:?}"
        );
        assert!(
            differences.iter().any(|difference| {
                difference.contains("expression_cfg")
                    && difference.contains("maybe_update_last_seen")
                    && difference.contains("[s2/e2]")
            }),
            "{differences:?}"
        );
    }

    #[test]
    fn liveness_refresh_visitor_detects_calls_inside_macros() {
        let fixture = r#"
async fn direct(&self, player: &PlayerId) {
    self.refresh_client_activity(player).await;
}

async fn macro_calls(&self, player: &PlayerId) {
    tokio::join!(
        self.refresh_client_activity(player),
        self.record_ping(player),
        self.refresh_client_activity(player),
    );
}
"#;
        let sites = collect_liveness_refresh_sites("src/server/example.rs", fixture);
        assert_eq!(sites.len(), 4, "{sites:?}");
        assert!(sites
            .keys()
            .any(|key| key.1 == "direct" && key.2 == "s0/e2"));
        let macro_refreshes = sites
            .keys()
            .filter(|key| {
                key.1 == "macro_calls"
                    && key.2.starts_with("s0/macro:tokio::join/tok")
                    && key.3 == "refresh_client_activity"
            })
            .collect::<Vec<_>>();
        assert_eq!(macro_refreshes.len(), 2, "{sites:?}");
        assert!(sites.keys().any(|key| {
            key.1 == "macro_calls"
                && key.2.starts_with("s0/macro:tokio::join/tok")
                && key.3 == "record_ping"
        }));
    }

    #[test]
    fn liveness_refresh_visitor_flags_moved_reordered_and_repeated_calls() {
        let fixture = r#"
async fn moved(&self, player: &PlayerId) {
    validate(player);
    self.refresh_client_activity(player).await;
}

async fn branches(&self, player: &PlayerId, cond: bool) {
    if cond {
        self.refresh_client_activity(player).await;
    } else {
        self.refresh_client_activity(player).await;
    }
}

async fn ordered(&self, player: &PlayerId) {
    let _ = (validate(player), self.refresh_client_activity(player));
}

async fn repeated(&self, player: &PlayerId) {
    let _ = (
        self.refresh_client_activity(player),
        self.refresh_client_activity(player),
    );
}
"#;
        let sites = collect_liveness_refresh_sites("src/server/example.rs", fixture);
        let moved_key = sites
            .keys()
            .find(|key| key.1 == "moved")
            .expect("moved function site is collected");
        assert_eq!(moved_key.2, "s1/e2", "{sites:?}");
        let branch_keys = sites
            .keys()
            .filter(|key| key.1 == "branches")
            .map(|key| key.2.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            branch_keys,
            vec!["s0/if-else/s0/e2", "s0/if-then/s0/e2"],
            "{sites:?}"
        );
        let ordered_key = sites
            .keys()
            .find(|key| key.1 == "ordered")
            .expect("ordered function site is collected");
        assert_eq!(ordered_key.2, "s0/e5", "{sites:?}");
        let repeated_keys = sites
            .keys()
            .filter(|key| key.1 == "repeated")
            .map(|key| key.2.as_str())
            .collect::<Vec<_>>();
        assert_eq!(repeated_keys, vec!["s0/e2", "s0/e5"], "{sites:?}");

        let moved_differences = liveness_refresh_site_differences(
            &sites,
            &[(
                "src/server/example.rs",
                "moved",
                "s0/e2",
                "refresh_client_activity",
                1,
            )],
        );
        assert!(moved_differences.iter().any(|difference| {
            difference.contains("[s1/e2]") && difference.contains("not pinned")
        }));
        assert!(moved_differences.iter().any(|difference| {
            difference.contains("[s0/e2]") && difference.contains("no longer pinned")
        }));

        let reordered_differences = liveness_refresh_site_differences(
            &sites,
            &[(
                "src/server/example.rs",
                "ordered",
                "s0/e2",
                "refresh_client_activity",
                1,
            )],
        );
        assert!(reordered_differences.iter().any(|difference| {
            difference.contains("ordered")
                && difference.contains("[s0/e5]")
                && difference.contains("not pinned")
        }));
        assert!(reordered_differences.iter().any(|difference| {
            difference.contains("ordered")
                && difference.contains("[s0/e2]")
                && difference.contains("no longer pinned")
        }));

        let repeated_differences = liveness_refresh_site_differences(
            &sites,
            &[(
                "src/server/example.rs",
                "repeated",
                "s0/e2",
                "refresh_client_activity",
                1,
            )],
        );
        assert!(repeated_differences.iter().any(|difference| {
            difference.contains("repeated")
                && difference.contains("[s0/e5]")
                && difference.contains("not pinned")
        }));

        let pinned_but_removed = liveness_refresh_site_differences(
            &BTreeMap::new(),
            &[(
                "src/server/example.rs",
                "moved",
                "s1/e2",
                "refresh_client_activity",
                1,
            )],
        );
        assert_eq!(pinned_but_removed.len(), 1, "{pinned_but_removed:?}");
        assert!(pinned_but_removed[0].contains("no longer pinned at that position"));
    }
}
