use crate::protocol::raw_relay::{parse_raw_game_data, RawRelayMessage};
use crate::protocol::{msgpack_scan, ClientMessage, ErrorCode, MSGPACK_MAX_NESTING_DEPTH};
use crate::security::{
    derive_server_nonce_secret, ActiveTokenBinding, ClientCertificateFingerprint,
    TokenBindingChallenge, TokenBindingError, TokenBindingProof, TokenBoundBinaryFrame,
    TOKEN_BINDING_BINARY_DOMAIN, TOKEN_BINDING_JSON_DOMAIN, TOKEN_BINDING_MAX_SAFE_INTEGER,
    TOKEN_BINDING_VERSION,
};
use axum::http::header::{SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_PROTOCOL};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::Value;
use std::fmt;

const TOKEN_BINDING_KEY_HEADER: &str = "x-signalfish-token-binding-key";

fn canonical_json(value: &Value) -> serde_json::Result<Vec<u8>> {
    fn write(value: &Value, output: &mut Vec<u8>) -> serde_json::Result<()> {
        match value {
            Value::Null => output.extend_from_slice(b"null"),
            Value::Bool(true) => output.extend_from_slice(b"true"),
            Value::Bool(false) => output.extend_from_slice(b"false"),
            Value::Number(number) => {
                let rendered = number
                    .as_i64()
                    .map(|value| value.to_string())
                    .or_else(|| number.as_u64().map(|value| value.to_string()))
                    .ok_or_else(|| {
                        <serde_json::Error as serde::ser::Error>::custom(
                            "non-integer JSON number reached token-binding canonicalization",
                        )
                    })?;
                output.extend_from_slice(rendered.as_bytes());
            }
            Value::String(string) => serde_json::to_writer(output, string)?,
            Value::Array(values) => {
                output.push(b'[');
                for (index, item) in values.iter().enumerate() {
                    if index > 0 {
                        output.push(b',');
                    }
                    write(item, output)?;
                }
                output.push(b']');
            }
            Value::Object(values) => {
                let mut properties: Vec<_> = values.iter().collect();
                properties.sort_by_cached_key(|(key, _)| key.encode_utf16().collect::<Vec<_>>());
                output.push(b'{');
                for (index, (key, item)) in properties.into_iter().enumerate() {
                    if index > 0 {
                        output.push(b',');
                    }
                    serde_json::to_writer(&mut *output, key)?;
                    output.push(b':');
                    write(item, output)?;
                }
                output.push(b'}');
            }
        }
        Ok(())
    }

    let mut output = Vec::with_capacity(128);
    write(value, &mut output)?;
    Ok(output)
}

#[derive(Clone)]
pub(super) struct TokenBindingHandshake {
    pub(super) verifier: ActiveTokenBinding,
    pub(super) fingerprint: Option<ClientCertificateFingerprint>,
    pub(super) challenge: TokenBindingChallenge,
}

struct UniqueJsonValue(Value);

impl<'de> Deserialize<'de> for UniqueJsonValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(UniqueJsonVisitor)
    }
}

struct UniqueJsonVisitor;

impl<'de> Visitor<'de> for UniqueJsonVisitor {
    type Value = UniqueJsonValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value without duplicate object members")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(UniqueJsonValue(Value::Bool(value)))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        if value.unsigned_abs() > TOKEN_BINDING_MAX_SAFE_INTEGER {
            return Err(E::custom(
                "JSON integer exceeds the interoperable safe range",
            ));
        }
        Ok(UniqueJsonValue(Value::Number(value.into())))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        if value > TOKEN_BINDING_MAX_SAFE_INTEGER {
            return Err(E::custom(
                "JSON integer exceeds the interoperable safe range",
            ));
        }
        Ok(UniqueJsonValue(Value::Number(value.into())))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        let _ = value;
        Err(E::custom(
            "negative-zero, fractional, or exponent-form JSON numbers are not supported on token-bound connections",
        ))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        self.visit_string(value.to_owned())
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(UniqueJsonValue(Value::String(value)))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(UniqueJsonValue(Value::Null))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(UniqueJsonValue(Value::Null))
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut values = Vec::with_capacity(sequence.size_hint().unwrap_or(0));
        while let Some(UniqueJsonValue(value)) = sequence.next_element()? {
            values.push(value);
        }
        Ok(UniqueJsonValue(Value::Array(values)))
    }

    fn visit_map<A>(self, mut entries: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut values = serde_json::Map::new();
        while let Some((key, UniqueJsonValue(value))) = entries.next_entry::<String, _>()? {
            if values.contains_key(&key) {
                return Err(serde::de::Error::custom(format!(
                    "duplicate JSON object member: {key}"
                )));
            }
            values.insert(key, value);
        }
        Ok(UniqueJsonValue(Value::Object(values)))
    }
}

/// Parse one inbound client text frame.
///
/// On a connection without token binding, a `GameData` frame takes the fast
/// relay parse (#1929) and keeps its payload as the text that the client
/// sent. Every other frame, and every frame that the fast parse declines,
/// takes [`parse_client_message`]. The fast parse takes only frames that the
/// typed parse also takes, so the errors do not change.
pub(super) fn parse_client_text_frame(
    raw_text: &str,
    binding: Option<&TokenBindingHandshake>,
) -> Result<ClientMessage, TokenBindingViolation> {
    if binding.is_none() {
        if let Some(RawRelayMessage::GameData { data, class, key }) = parse_raw_game_data(raw_text)
        {
            return Ok(ClientMessage::GameDataRaw {
                data: data.to_owned(),
                class,
                key,
            });
        }
    }
    parse_client_message(raw_text, binding)
}

pub(super) fn parse_client_message(
    raw_text: &str,
    binding: Option<&TokenBindingHandshake>,
) -> Result<ClientMessage, TokenBindingViolation> {
    if let Some(binding) = binding {
        let UniqueJsonValue(mut value) =
            serde_json::from_str(raw_text).map_err(TokenBindingViolation::InvalidJson)?;
        let obj = value
            .as_object_mut()
            .ok_or(TokenBindingViolation::MalformedEnvelope)?;
        let proof_value = obj
            .remove("token_binding")
            .ok_or(TokenBindingViolation::MissingProof)?;
        let proof: TokenBindingProof =
            serde_json::from_value(proof_value).map_err(TokenBindingViolation::InvalidProof)?;
        let canonical_payload =
            canonical_json(&value).map_err(TokenBindingViolation::Canonicalization)?;
        binding
            .verifier
            .verify(
                &proof,
                TOKEN_BINDING_JSON_DOMAIN,
                &canonical_payload,
                binding
                    .fingerprint
                    .as_ref()
                    .map(|fp| fp.fingerprint.as_ref()),
            )
            .map_err(TokenBindingViolation::Verification)?;
        serde_json::from_value(value).map_err(TokenBindingViolation::InvalidJson)
    } else {
        serde_json::from_str(raw_text).map_err(TokenBindingViolation::InvalidJson)
    }
}

pub(super) fn parse_binary_message(
    raw: &[u8],
    binding: &TokenBindingHandshake,
) -> Result<Vec<u8>, TokenBindingViolation> {
    // The token-bound envelope is flat, but its decoder still walks nested
    // values while skipping unknown members. Enforce the 128-level wire
    // contract before decode rather than leaning on the decoder's internal
    // recursion guard.
    let scan = msgpack_scan(raw, MSGPACK_MAX_NESTING_DEPTH);
    if !scan.within_depth {
        return Err(TokenBindingViolation::MalformedEnvelope);
    }
    if scan.has_trailing_bytes(raw.len()) {
        return Err(TokenBindingViolation::InvalidBinaryEnvelope(
            rmp_serde::decode::Error::Syntax(
                "trailing bytes after MessagePack envelope".to_string(),
            ),
        ));
    }
    let frame: TokenBoundBinaryFrame =
        rmp_serde::from_slice(raw).map_err(TokenBindingViolation::InvalidBinaryEnvelope)?;
    binding
        .verifier
        .verify(
            &frame.token_binding,
            TOKEN_BINDING_BINARY_DOMAIN,
            &frame.payload,
            binding
                .fingerprint
                .as_ref()
                .map(|fp| fp.fingerprint.as_ref()),
        )
        .map_err(TokenBindingViolation::Verification)?;
    Ok(frame.payload)
}

/// Verify the trailing tag of a token-bound compact frame (#2049) and return
/// the length of the frame before the tag. The tag shares the connection's
/// JSON and binary proof sequence.
pub(super) fn parse_compact_binary_message(
    raw: &[u8],
    binding: &TokenBindingHandshake,
) -> Result<usize, TokenBindingViolation> {
    binding
        .verifier
        .verify_compact(
            raw,
            binding
                .fingerprint
                .as_ref()
                .map(|fp| fp.fingerprint.as_ref()),
        )
        .map(<[u8]>::len)
        .map_err(TokenBindingViolation::Verification)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TokenBindingProtocolOffer {
    None,
    Supported,
    Unsupported,
}

pub(super) fn client_token_binding_offer(
    headers: &HeaderMap,
    expected: &str,
) -> TokenBindingProtocolOffer {
    let mut reserved_unsupported = false;
    for value in headers.get_all(SEC_WEBSOCKET_PROTOCOL) {
        let Some(raw) = value.to_str().ok() else {
            continue;
        };
        for token in raw
            .split(',')
            .map(str::trim)
            .filter(|token| !token.is_empty())
        {
            // RFC 6455 subprotocol tokens are case-sensitive. Prefer the
            // supported token if it appears in any repeated header field.
            if token == expected {
                return TokenBindingProtocolOffer::Supported;
            }
            if token
                .to_ascii_lowercase()
                .starts_with("signalfish.tokenbinding.")
            {
                reserved_unsupported = true;
            }
        }
    }
    if reserved_unsupported {
        TokenBindingProtocolOffer::Unsupported
    } else {
        TokenBindingProtocolOffer::None
    }
}

#[allow(clippy::result_large_err)]
pub(super) fn negotiate_token_binding(
    cfg: &crate::config::TokenBindingConfig,
    client_offered: bool,
    headers: &HeaderMap,
    fingerprint: Option<&ClientCertificateFingerprint>,
) -> Result<Option<TokenBindingHandshake>, Response> {
    if !cfg.enabled && (cfg.required || cfg.require_client_fingerprint) {
        tracing::error!(
            required = cfg.required,
            require_client_fingerprint = cfg.require_client_fingerprint,
            "Invalid token-binding configuration reached WebSocket negotiation"
        );
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "invalid token binding configuration",
        )
            .into_response());
    }
    if !cfg.enabled {
        return Ok(None);
    }

    if !crate::security::token_binding::token_binding_subprotocol_is_valid_token(&cfg.subprotocol)
        || !crate::security::token_binding::token_binding_subprotocol_is_v2_compatible(
            &cfg.subprotocol,
        )
    {
        tracing::error!(
            "Token-binding subprotocol is invalid or does not match the v2 wire contract"
        );
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "invalid token binding subprotocol",
        )
            .into_response());
    }

    if cfg.require_client_fingerprint && fingerprint.is_none() {
        tracing::warn!("Token binding requires client fingerprint but none was provided");
        return Err((
            StatusCode::UNAUTHORIZED,
            "client certificate fingerprint required",
        )
            .into_response());
    }

    // Fingerprint binding is meaningless if a client can omit the subprotocol.
    // Keep this fail-closed even when a library embedder constructs an invalid
    // config directly and bypasses the process-level validation.
    if (cfg.required || cfg.require_client_fingerprint) && !client_offered {
        tracing::warn!("Client did not request the token binding subprotocol, rejecting");
        return Err((
            StatusCode::BAD_REQUEST,
            "token binding subprotocol required",
        )
            .into_response());
    }

    if !cfg.required && !client_offered {
        return Ok(None);
    }

    /* RFC 8441 replaces the HTTP/1.1 handshake key. The application header
     * supplies the same 16-byte HKDF input for extended CONNECT. Reject
     * competing inputs so peers cannot select different seeds.
     */
    let mut keys = headers
        .get_all(TOKEN_BINDING_KEY_HEADER)
        .iter()
        .chain(headers.get_all(SEC_WEBSOCKET_KEY).iter());
    let Some(key) = keys.next() else {
        tracing::warn!("Token binding handshake key is missing");
        return Err((
            StatusCode::BAD_REQUEST,
            "token binding handshake key missing",
        )
            .into_response());
    };
    if keys.next().is_some() {
        tracing::warn!("Token binding handshake has multiple keys");
        return Err((
            StatusCode::BAD_REQUEST,
            "exactly one token binding handshake key required",
        )
            .into_response());
    }
    let Ok(raw_key) = key.to_str() else {
        tracing::warn!("Token binding handshake key is invalid");
        return Err((StatusCode::BAD_REQUEST, "invalid token binding handshake").into_response());
    };

    if cfg.scheme == crate::security::token_binding::TokenBindingScheme::SecWebsocketKeySha256 {
        tracing::error!("Insecure protocol-v1 token-binding scheme reached negotiation");
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "invalid token binding scheme",
        )
            .into_response());
    }

    let mut nonce = [0_u8; 32];
    if let Err(err) = getrandom::fill(&mut nonce) {
        tracing::error!(error = %err, "Failed to generate token-binding challenge");
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "token binding unavailable",
        )
            .into_response());
    }
    let secret = match derive_server_nonce_secret(raw_key, &nonce) {
        Ok(secret) => secret,
        Err(_) => {
            tracing::warn!("Failed to derive token binding session key");
            return Err(
                (StatusCode::BAD_REQUEST, "invalid token binding handshake").into_response()
            );
        }
    };

    Ok(Some(TokenBindingHandshake {
        verifier: ActiveTokenBinding::new(secret, cfg.scheme, cfg.require_client_fingerprint),
        fingerprint: fingerprint.cloned(),
        challenge: TokenBindingChallenge {
            version: TOKEN_BINDING_VERSION,
            scheme: cfg.scheme,
            nonce: base64::engine::general_purpose::STANDARD.encode(nonce),
            first_sequence: 1,
        },
    }))
}

pub(super) enum TokenBindingViolation {
    InvalidJson(serde_json::Error),
    MalformedEnvelope,
    MissingProof,
    InvalidProof(serde_json::Error),
    InvalidBinaryEnvelope(rmp_serde::decode::Error),
    Canonicalization(serde_json::Error),
    Verification(TokenBindingError),
}

impl TokenBindingViolation {
    pub(super) fn user_message(&self) -> &'static str {
        match self {
            Self::InvalidJson(_) => "Invalid client message",
            Self::MalformedEnvelope => "Malformed client message",
            Self::MissingProof => "Token binding proof missing",
            Self::InvalidProof(_) => "Invalid token binding proof",
            Self::InvalidBinaryEnvelope(_) => "Invalid token-bound binary frame",
            Self::Canonicalization(_) => "Unable to normalize client message",
            Self::Verification(
                TokenBindingError::MissingClientFingerprint
                | TokenBindingError::MissingServerFingerprint,
            ) => "Client fingerprint required",
            Self::Verification(
                TokenBindingError::InvalidSignatureEncoding(_)
                | TokenBindingError::InvalidSignature,
            ) => "Invalid token binding signature",
            Self::Verification(TokenBindingError::FingerprintMismatch) => {
                "Client fingerprint mismatch"
            }
            Self::Verification(
                TokenBindingError::MissingHandshakeKey | TokenBindingError::InvalidHandshakeKey,
            ) => "Handshake metadata missing",
            Self::Verification(TokenBindingError::KeyDerivation) => {
                "Token binding key derivation failed"
            }
            Self::Verification(
                TokenBindingError::UnsupportedVersion(_)
                | TokenBindingError::InvalidSequence { .. }
                | TokenBindingError::SequenceExhausted,
            ) => "Invalid token binding version or sequence",
            Self::Verification(TokenBindingError::UnsupportedScheme(_)) => {
                "Unsupported token binding scheme"
            }
        }
    }

    pub(super) fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidJson(_) | Self::MalformedEnvelope | Self::Canonicalization(_) => {
                ErrorCode::InvalidInput
            }
            _ => ErrorCode::Unauthorized,
        }
    }

    pub(super) fn should_disconnect(&self) -> bool {
        !matches!(self, Self::InvalidJson(_))
    }
}

impl fmt::Display for TokenBindingViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Serde error text can quote credential-bearing client values. Keep
        // only the error class and numeric position at this logging boundary.
        match self {
            Self::InvalidJson(err) | Self::InvalidProof(err) | Self::Canonicalization(err) => {
                write!(
                    f,
                    "{} ({:?}, line {}, column {})",
                    self.user_message(),
                    err.classify(),
                    err.line(),
                    err.column(),
                )
            }
            Self::MalformedEnvelope => write!(f, "message is not an object"),
            Self::MissingProof => write!(f, "missing token_binding section"),
            Self::InvalidBinaryEnvelope(err) => {
                use rmp_serde::decode::Error;
                let category = match err {
                    Error::InvalidMarkerRead(_) | Error::InvalidDataRead(_) => "read",
                    Error::TypeMismatch(_) => "type",
                    Error::OutOfRange => "range",
                    Error::LengthMismatch(_) => "length",
                    Error::Uncategorized(_) | Error::Syntax(_) => "data",
                    Error::Utf8Error(_) => "UTF-8",
                    Error::DepthLimitExceeded => "depth",
                };
                write!(f, "{} ({category})", self.user_message())
            }
            Self::Verification(err) => {
                write!(f, "token binding verification failed: {err}")
            }
        }
    }
}

impl fmt::Debug for TokenBindingViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "token_binding_tests.rs"]
mod tests;
