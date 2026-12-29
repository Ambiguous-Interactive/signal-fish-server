//! Deterministic protocol decisions shared by production and source-linked proofs.

/// Lowest protocol version this server build still accepts (the v2 floor).
pub const SERVER_MIN_PROTOCOL_VERSION: u16 = 2;

/// Highest protocol version this server build implements. Single source of truth
/// for the `max_protocol_version` default and validation ceiling. v3 is the
/// single unshipped/mutable "current" protocol: it adds the WebRTC signaling
/// surface (`Signal`/`NewPeer`/`SessionPlan`/`TransportStatus`) AND the delivery
/// reliability surface (server-stamped `GameData.seq` + incarnation `epoch` and
/// the opt-in `RelayStats` frame) over the frozen v2 floor. Deployments can clamp
/// back to 2 (pure v2) via `protocol.max_protocol_version`.
pub const SERVER_MAX_PROTOCOL_VERSION: u16 = 3;

/// First refusal reason when validating deployment protocol bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProtocolBoundsDecision {
    Valid,
    BelowFloor,
    Reversed,
    AboveCeiling,
}

/// Admit only ordered deployment bounds within this build's implemented versions.
pub(crate) fn validate_protocol_version_bounds(
    minimum: u16,
    maximum: u16,
) -> ProtocolBoundsDecision {
    if minimum < SERVER_MIN_PROTOCOL_VERSION {
        ProtocolBoundsDecision::BelowFloor
    } else if maximum < minimum {
        ProtocolBoundsDecision::Reversed
    } else if maximum > SERVER_MAX_PROTOCOL_VERSION {
        ProtocolBoundsDecision::AboveCeiling
    } else {
        ProtocolBoundsDecision::Valid
    }
}

/// Negotiate without raising an explicit client ceiling.
///
/// A result below `minimum` remains below it for the caller to reject.
pub(crate) fn negotiate_protocol_version(
    client_max: Option<u16>,
    minimum: u16,
    maximum: u16,
) -> u16 {
    let requested = match client_max {
        Some(version) => version,
        None => minimum,
    };
    if requested < maximum {
        requested
    } else {
        maximum
    }
}

/// Version decision for an Authenticate frame and the socket's current handshake state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HandshakeVersionDecision {
    Accepted(u16),
    Retry(u16),
    Close(u16),
}

/// Apply the endpoint default, deployment ceiling, and refusal lifecycle policy.
/// A completed socket must close after a below-floor declaration. A pending
/// socket may retry; neither refusal may install the rejected version.
pub(crate) fn decide_handshake_version(
    client_max: Option<u16>,
    endpoint_default: u16,
    minimum: u16,
    maximum: u16,
    handshake_complete: bool,
) -> HandshakeVersionDecision {
    let requested = client_max.or(Some(endpoint_default));
    let version = negotiate_protocol_version(requested, minimum, maximum);
    if version < minimum {
        if handshake_complete {
            HandshakeVersionDecision::Close(version)
        } else {
            HandshakeVersionDecision::Retry(version)
        }
    } else {
        HandshakeVersionDecision::Accepted(version)
    }
}

/// Require at least one member and support from every member.
///
/// The caller supplies the capability predicate and its mapping from
/// negotiated capabilities.
pub(crate) fn nonempty_all_support<T>(members: &[T], supports: impl FnMut(&T) -> bool) -> bool {
    !members.is_empty() && members.iter().all(supports)
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "protocol_core_tests.rs"]
mod tests;
