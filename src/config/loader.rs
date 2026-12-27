//! Configuration loading and environment parsing.

use super::security::AppAuthFile;
use super::validation::validate_config_security;
use super::{AppRegistrationEntry, Config};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// Load configuration with the following precedence (highest first):
/// 1) `SIGNAL_FISH_CONFIG_JSON` env var containing raw JSON
/// 2) If `SIGNAL_FISH_CONFIG_STDIN=true/1`, read JSON from stdin
/// 3) File pointed by `SIGNAL_FISH_CONFIG_PATH` env var
/// 4) config.json in current working directory
/// 5) config.json next to the executable (application directory)
/// 6) Defaults compiled into the binary
///
/// Additionally, individual fields can be overridden by environment variables
/// with the `SIGNAL_FISH__` prefix, e.g. `SIGNAL_FISH__PORT=8080` or
/// `SIGNAL_FISH__LOGGING__LEVEL=debug`.
///
/// Absent sources are optional: with no config file anywhere, the compiled
/// defaults apply. A source that is present but invalid is a hard error:
/// silently substituting defaults would revert every operator setting
/// (allowlists, caps, timeouts) while the process appears healthy. Invalid
/// means any of:
/// - unparsable JSON, or JSON whose root is not an object (a truncated write
///   can leave `null`; a non-object source would otherwise replace the whole
///   merged document and discard every lower-priority source),
/// - an unreadable file — a dangling symlink or symlink loop is
///   present-but-unreadable even though a naive `Path::exists` check
///   misreports it as absent,
/// - a value whose type does not match its config field after merging and
///   environment overrides,
/// - a `SIGNAL_FISH__` override nested deeper than 16 `__`-separated levels
///   (`MAX_ENV_OVERRIDE_DEPTH`), or two case-variant overrides of the same
///   knob (iteration order over `std::env::vars()` is unspecified).
///
/// **Note:** Validation errors from [`validate_config_security`] are logged to stderr but are
/// *not* propagated — `load()` always returns a semantically well-formed
/// `Config`. Callers who need hard failure
/// should call [`validate_config_security()`](super::validation::validate_config_security)
/// on the returned config and handle the error themselves.
pub fn load() -> anyhow::Result<Config> {
    use std::env;
    use std::io::Read;
    use std::path::PathBuf;

    let mut merged = defaults_document();

    let inline_source = match env::var("SIGNAL_FISH_CONFIG_JSON") {
        Ok(json) => parse_json_document(&json, "SIGNAL_FISH_CONFIG_JSON")?,
        Err(_) => None,
    };
    let stdin_source = if let Ok(val) = env::var("SIGNAL_FISH_CONFIG_STDIN") {
        if env_var_truthy(&val) {
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| anyhow::anyhow!("Failed to read config from stdin: {e}"))?;
            parse_json_document(&buf, "stdin")?
        } else {
            None
        }
    } else {
        None
    };

    let explicit_source = match env::var("SIGNAL_FISH_CONFIG_PATH") {
        Ok(path) => read_file_source(&PathBuf::from(path))?,
        Err(_) => None,
    };
    let cwd_source = read_file_source(&PathBuf::from("config.json"))?;
    let executable_source = match env::current_exe().ok().and_then(|exe_path| {
        let mut path = exe_path.parent().map(Path::to_path_buf);
        if let Some(dir) = path.as_mut() {
            dir.push("config.json");
        }
        path
    }) {
        Some(path) => read_file_source(&path)?,
        None => None,
    };

    // `merge_values` gives the later value precedence, so apply the documented
    // JSON sources from lowest to highest priority.
    merge_sources_low_to_high(
        &mut merged,
        [
            executable_source,
            cwd_source,
            explicit_source,
            stdin_source,
            inline_source,
        ],
    );

    // Environment overrides with prefix SIGNAL_FISH__ and nested separator __
    apply_env_overrides(&mut merged)?;

    finalize_config(merged)
}

/// The compiled defaults as the lowest source of the merge, without the codec
/// switch: [`deserialize_merged_config`] gives an unset codec switch the
/// compact switch's value (#2051).
fn defaults_document() -> Value {
    let mut defaults = serde_json::to_value(Config::default())
        .unwrap_or_else(|_| Value::Object(serde_json::Map::new()));
    if let Some(protocol) = defaults.get_mut("protocol").and_then(Value::as_object_mut) {
        protocol.remove(CODECS_KEY);
    }
    defaults
}

/// The codec switch's key in the `protocol` object.
const CODECS_KEY: &str = "enable_game_data_codecs";

/// Give an unset codec switch the compact switch's value (#2051): codec
/// frames are compact frames, so a config that turns compact off and does
/// not name the codec switch turns codecs off too. A source that sets the
/// codec switch keeps its value, and then validation refuses codecs on with
/// compact off.
fn default_codecs_to_compact(merged: &mut Value) {
    let Some(protocol) = merged.get_mut("protocol").and_then(Value::as_object_mut) else {
        return;
    };
    if protocol.contains_key(CODECS_KEY) {
        return;
    }
    if let Some(compact) = protocol
        .get("enable_compact_game_data")
        .and_then(Value::as_bool)
    {
        protocol.insert(CODECS_KEY.to_string(), Value::Bool(compact));
    }
}

/// Post-merge pipeline shared by the production loader and tests: deserialize
/// the merged document, fold in the external app-registry file when
/// configured (issue #516), then run the warn-only security validation pass.
///
/// Kept free of process-global inputs (env vars, cwd) so tests can drive the
/// full production admission path — including the filesystem-backed registry
/// — from a plain JSON document.
fn finalize_config(merged: Value) -> anyhow::Result<Config> {
    let mut config = deserialize_merged_config(merged)?;
    apply_app_auth_file(&mut config)?;
    apply_connect_token_key_file(&mut config)?;

    // Security validation for sensitive fields — intentional warn-only behavior;
    // main.rs calls validate_config_security() again and propagates errors properly.
    if let Err(e) = validate_config_security(&config) {
        eprintln!("Configuration validation error: {e}");
    }

    Ok(config)
}

/// Fold the configured app-registry file (issue #516) into
/// `security.allowed_apps`.
///
/// Admission is fail-closed: a configured path that is missing, unreadable,
/// empty, or invalid is a hard error. Silently loading zero entries would
/// revert the effective registry to the config-file subset exactly when the
/// external provisioner failed — for an enforcing deployment that means
/// rejecting every handshake while the process appears healthy, the same
/// present-but-invalid shape the main config sources already reject.
///
/// Duplicate `app_id` values (config-vs-file or within one list) are rejected
/// downstream by [`validate_config_security`]/constructor validation with an
/// indexed `allowed_apps[N].app_id` error, so the ambiguity never reaches the
/// allowlist.
fn apply_app_auth_file(config: &mut Config) -> anyhow::Result<()> {
    let Some(raw_path) = config.security.app_auth_path.as_deref() else {
        return Ok(());
    };
    let path = Path::new(raw_path);
    if path.as_os_str().is_empty() {
        anyhow::bail!(
            "security.app_auth_path is configured but empty: set a file path or remove \
             the knob (an empty path cannot name a registry file)"
        );
    }

    let contents = fs::read_to_string(path).map_err(|error| {
        anyhow::anyhow!(
            "Failed to read app registry file {}: {error}. \
             security.app_auth_path is fail-closed: a missing or unreadable registry \
             is a startup error, not an empty allowlist",
            path.display()
        )
    })?;
    let mut entries = parse_app_auth_file(&contents).map_err(|error| {
        anyhow::anyhow!("Invalid app registry file {}: {error}", path.display())
    })?;
    config.security.allowed_apps.append(&mut entries);
    Ok(())
}

/// Fold the configured connect-token key file into
/// `security.connect_token.public_key` (issue #517).
///
/// The file is a deployment convenience (a read-only-mounted secret-style
/// key file); its trimmed contents replace an empty inline `public_key`.
/// Admission is fail-closed like `app_auth_path`: a configured path that is
/// missing or unreadable is a load error, never a silently keyless server.
/// Configuring both an inline key and a path is rejected — dead
/// configuration would let the two disagree about which key verifies.
fn apply_connect_token_key_file(config: &mut Config) -> anyhow::Result<()> {
    let Some(connect_token) = config.security.connect_token.as_mut() else {
        return Ok(());
    };
    let raw_path = connect_token
        .public_key_path
        .as_deref()
        .map(str::trim)
        .unwrap_or("");
    if raw_path.is_empty() {
        if connect_token.public_key_path.is_some() {
            anyhow::bail!(
                "security.connect_token.public_key_path is configured but empty: set a file \
                 path or remove the knob"
            );
        }
        return Ok(());
    }
    if !connect_token.public_key.trim().is_empty() {
        anyhow::bail!(
            "security.connect_token configures both public_key and public_key_path: keep \
             exactly one source so the verification key cannot be ambiguous"
        );
    }
    let contents = fs::read_to_string(raw_path).map_err(|error| {
        anyhow::anyhow!(
            "Failed to read connect-token key file {raw_path}: {error}. \
             security.connect_token.public_key_path is fail-closed: a missing or unreadable \
             key file is a startup error, not an unverified server"
        )
    })?;
    connect_token.public_key = contents.trim().to_string();
    Ok(())
}

fn parse_app_auth_file(contents: &str) -> anyhow::Result<Vec<AppRegistrationEntry>> {
    if contents.trim().is_empty() {
        anyhow::bail!("app registry file is empty: expected {{\"apps\": [...]}}");
    }

    // Strict single-document parse, mirroring `parse_json_document` for the
    // main config: trailing data after the first JSON document (a
    // concatenated or partially-overwritten provisioner write) is a hard
    // error, not a silently-truncated registry.
    let mut deserializer = serde_json::Deserializer::from_str(contents);
    let file: AppAuthFile =
        serde_path_to_error::deserialize(&mut deserializer).map_err(|error| {
            let path = error.path().to_string();
            anyhow::anyhow!(
                "app registry file does not match the contract: {}{error} (expected \
                 {{\"apps\": [<same entry shape as security.allowed_apps>]}})",
                if path.is_empty() {
                    String::new()
                } else {
                    format!("{path}: ")
                }
            )
        })?;
    deserializer.end().map_err(|error| {
        anyhow::anyhow!(
            "app registry file has trailing data after the JSON document: {error} \
             (the file must contain exactly one {{\"apps\": [...]}} document)"
        )
    })?;
    Ok(file.apps)
}

fn deserialize_merged_config(mut merged: Value) -> anyhow::Result<Config> {
    default_codecs_to_compact(&mut merged);
    // The knob path comes from serde_path_to_error; the contributing source
    // cannot be named here because the JSON document is already merged
    // (defaults + files + stdin + inline + env overrides). Source attribution
    // happens one stage earlier, in `parse_json_document`/`read_file_source`.
    serde_path_to_error::deserialize(merged).map_err(|e| {
        let path = e.path().to_string();
        anyhow::anyhow!(
            "Failed to deserialize merged configuration (compiled defaults + config sources + \
             SIGNAL_FISH__* environment overrides): {}{e}
A present-but-invalid value would otherwise silently revert every operator \
setting to defaults; fix or remove the offending value.",
            if path.is_empty() {
                String::new()
            } else {
                format!("{path}: ")
            }
        )
    })
}

fn parse_json_document(raw: &str, label: &str) -> anyhow::Result<Option<Value>> {
    if raw.trim().is_empty() {
        return Ok(None);
    }

    match serde_json::from_str::<Value>(raw) {
        Ok(mut value) => {
            // The merged root must stay an object: `merge_values` replaces the
            // accumulated document with any non-object source, so a `null`
            // (truncated write) or scalar/array (hand edit) in a non-final
            // source would silently discard every lower-priority source and
            // revert the effective config to compiled defaults while the
            // process appears healthy. Reject the source regardless of its
            // precedence position, with the same attribution as parse errors.
            if !value.is_object() {
                return Err(anyhow::anyhow!(
                    "Failed to parse config from {label}: expected a JSON object, got {}",
                    json_root_kind(&value)
                ));
            }
            match normalize_legacy_app_access_config(&mut value, label) {
                Ok(()) => Ok(Some(value)),
                Err(error) => Err(anyhow::anyhow!("Invalid config from {label}: {error}")),
            }
        }
        Err(err) => Err(anyhow::anyhow!(
            "Failed to parse config from {label}: {err}"
        )),
    }
}

/// Human-readable serde-style kind name for a parsed JSON root that failed
/// the object-root requirement.
fn json_root_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "sequence",
        Value::Object(_) => "map",
    }
}

fn read_file_source(path: &Path) -> anyhow::Result<Option<Value>> {
    if path.as_os_str().is_empty() {
        return Ok(None);
    }

    // The path must exist as a directory entry (`symlink_metadata` does not
    // follow the final symlink, so a symlink loop still counts as present).
    // A dangling symlink is present but unreadable — the operator pointed at
    // a path whose target is missing — and so is every other read failure:
    // all of them fail closed naming the path. The old `Path::exists()` gate
    // reported exactly these shapes as absent and silently skipped the
    // source. `NotFound` on the entry itself is the one tolerated outcome:
    // absent sources are optional.
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(anyhow::anyhow!(
            "Failed to read config from {}: {err}",
            path.display()
        )),
        Ok(_) => match fs::read_to_string(path) {
            Ok(contents) => parse_json_document(&contents, &format!("file {}", path.display())),
            Err(err) => Err(anyhow::anyhow!(
                "Failed to read config from {}: {err}",
                path.display()
            )),
        },
    }
}

fn merge_sources_low_to_high<I>(target: &mut Value, sources: I)
where
    I: IntoIterator<Item = Option<Value>>,
{
    for source in sources.into_iter().flatten() {
        merge_values(target, source);
    }
}

fn merge_values(target: &mut Value, source: Value) {
    match (target, source) {
        (Value::Object(target_map), Value::Object(source_map)) => {
            for (key, value) in source_map {
                match target_map.get_mut(&key) {
                    Some(existing) => merge_values(existing, value),
                    None => {
                        target_map.insert(key, value);
                    }
                }
            }
        }
        (target_slot, source_value) => {
            *target_slot = source_value;
        }
    }
}

fn apply_env_overrides(root: &mut Value) -> anyhow::Result<()> {
    apply_env_overrides_from_iter(root, std::env::vars())
}

/// Environment overrides are fail-closed: an ambiguous or unrepresentable
/// override is a hard error naming the variable, never a silent skip.
fn apply_env_overrides_from_iter<I, K, V>(root: &mut Value, vars: I) -> anyhow::Result<()>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<str>,
    V: AsRef<str>,
{
    let mut overrides: BTreeMap<Vec<String>, (bool, String, Value)> = BTreeMap::new();

    for (key, raw_value) in vars {
        let key = key.as_ref();
        let Some(stripped) = key.strip_prefix("SIGNAL_FISH__") else {
            continue;
        };

        let mut segments: Vec<String> = stripped
            .split("__")
            .filter(|segment| !segment.is_empty())
            .map(str::to_ascii_lowercase)
            .collect();

        if segments.is_empty() {
            continue;
        }

        // `set_nested_value` and the resulting `Value`'s recursive drop both
        // recurse once per segment, and `std::env` allows arguments far deeper
        // than any legitimate config path (the deepest canonical path is 4
        // segments). Cap the depth so a hostile or corrupted variable aborts
        // with a named error instead of overflowing the stack (the same
        // unbounded-recursion class as the wire-decoder depth walls).
        if segments.len() > MAX_ENV_OVERRIDE_DEPTH {
            return Err(anyhow::anyhow!(
                "Environment override {key} nests {} levels deep; the maximum supported \
                 depth is {MAX_ENV_OVERRIDE_DEPTH}",
                segments.len()
            ));
        }

        let legacy_name = normalize_legacy_app_access_env_path(&mut segments);
        let mut value = parse_env_value(&segments, raw_value.as_ref());
        if segments.as_slice() == ["security", "allowed_apps"] {
            discard_legacy_app_secrets(&mut value, key);
        }

        match overrides.entry(segments) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert((legacy_name, key.to_owned(), value));
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let (existing_legacy, existing_var, _) = entry.get();
                let path = entry.key().join(".");
                if *existing_legacy != legacy_name {
                    // Canonical-vs-legacy alias pair: both names address the
                    // same knob, and the canonical name wins in either order.
                    eprintln!(
                        "Conflicting canonical and legacy environment overrides for \
                         '{path}' ({existing_var} vs {key}); the canonical name takes \
                         precedence"
                    );
                    if *existing_legacy {
                        entry.insert((false, key.to_owned(), value));
                    }
                } else {
                    // Two case variants of the same name address one knob with
                    // two values. `std::env::vars()` order is unspecified, so
                    // first-wins would make the effective config depend on the
                    // launcher's iteration order; refuse instead.
                    return Err(anyhow::anyhow!(
                        "Conflicting duplicate environment overrides for '{path}': \
                         {existing_var} and {key} both set this knob"
                    ));
                }
            }
        }
    }

    for (segments, (_, _, value)) in overrides {
        set_nested_value(root, &segments, value);
    }

    Ok(())
}

/// Maximum `__`-separated path depth accepted for a `SIGNAL_FISH__` override.
/// The deepest canonical config path is 4 segments
/// (`security.transport.tls.certificate_path`); the cap keeps the deliberate
/// recursion in [`set_nested_value`] — and the recursive `Drop` of the value
/// it builds — bounded at a small multiple of that.
pub(crate) const MAX_ENV_OVERRIDE_DEPTH: usize = 16;

fn normalize_legacy_app_access_config(value: &mut Value, label: &str) -> Result<(), String> {
    let Some(security) = value.get_mut("security").and_then(Value::as_object_mut) else {
        return Ok(());
    };

    normalize_legacy_key(
        security,
        "require_websocket_auth",
        "enforce_app_id_allowlist",
        label,
    )?;
    normalize_legacy_key(security, "authorized_apps", "allowed_apps", label)?;

    if let Some(apps) = security.get_mut("allowed_apps") {
        discard_legacy_app_secrets(apps, label);
    }
    Ok(())
}

fn normalize_legacy_key(
    object: &mut serde_json::Map<String, Value>,
    legacy: &str,
    canonical: &str,
    label: &str,
) -> Result<(), String> {
    let Some(value) = object.remove(legacy) else {
        return Ok(());
    };
    if object.contains_key(canonical) {
        return Err(format!(
            "{label} contains both security.{canonical} and deprecated security.{legacy}"
        ));
    }
    eprintln!("Deprecated config key security.{legacy} in {label}; use security.{canonical}");
    object.insert(canonical.to_string(), value);
    Ok(())
}

fn normalize_legacy_app_access_env_path(segments: &mut [String]) -> bool {
    if segments.len() != 2 || segments.first().map(String::as_str) != Some("security") {
        return false;
    }
    let Some(setting) = segments.get_mut(1) else {
        return false;
    };
    match setting.as_str() {
        "require_websocket_auth" => {
            *setting = "enforce_app_id_allowlist".to_string();
            true
        }
        "authorized_apps" => {
            *setting = "allowed_apps".to_string();
            true
        }
        _ => false,
    }
}

fn discard_legacy_app_secrets(value: &mut Value, label: &str) {
    let Some(apps) = value.as_array_mut() else {
        return;
    };
    let mut discarded = false;
    for app in apps {
        if let Some(app) = app.as_object_mut() {
            discarded |= app.remove("app_secret").is_some();
        }
    }
    if discarded {
        eprintln!(
            "Deprecated app_secret in {label} was ignored; clients send only public app_id values"
        );
    }
}

fn env_var_truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes"
    )
}

fn parse_env_value(segments: &[String], raw: &str) -> Value {
    let trimmed = raw.trim();
    if let Ok(value) = serde_json::from_str(trimmed) {
        return value;
    }

    if is_legacy_comma_array_override(segments) && trimmed.contains(',') {
        let items = trimmed
            .split(',')
            .map(|segment| parse_scalar(segment.trim()))
            .collect::<Vec<_>>();
        return Value::Array(items);
    }

    parse_scalar(trimmed)
}

fn is_legacy_comma_array_override(segments: &[String]) -> bool {
    const LEGACY_COMMA_ARRAY_PATHS: &[&[&str]] = &[
        &["protocol", "player_name_validation", "allowed_symbols"],
        &["metrics", "dashboard_cache_history_fields"],
    ];

    LEGACY_COMMA_ARRAY_PATHS
        .iter()
        .any(|path| segments.iter().map(String::as_str).eq(path.iter().copied()))
}

fn parse_scalar(raw: &str) -> Value {
    if raw.is_empty() {
        return Value::String(String::new());
    }

    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
}

fn set_nested_value(target: &mut Value, segments: &[String], value: Value) {
    if segments.is_empty() {
        *target = value;
        return;
    }

    let Some((first, rest)) = segments.split_first() else {
        return;
    };

    if rest.is_empty() {
        let map = ensure_object(target);
        map.insert(first.clone(), value);
        return;
    }

    let map = ensure_object(target);
    let entry = map
        .entry(first.clone())
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    set_nested_value(entry, rest, value);
}

fn ensure_object(value: &mut Value) -> &mut serde_json::Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => {
            *other = Value::Object(serde_json::Map::new());
            ensure_object(other)
        }
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "loader_tests.rs"]
mod tests;
