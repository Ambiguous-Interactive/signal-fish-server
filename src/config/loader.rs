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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::defaults::DashboardHistoryField;
    use crate::config::logging::LogFormat;

    fn config_with_env(vars: &[(&str, &str)]) -> Config {
        let mut merged = defaults_document();
        apply_env_overrides_from_iter(&mut merged, vars.iter().copied())
            .expect("env overrides apply cleanly");
        deserialize_merged_config(merged).expect("env overrides deserialize as Config")
    }

    /// Drive the full post-merge production pipeline (`finalize_config`:
    /// deserialize → app-registry file admission → warn-only validation) from
    /// a security-subtree JSON document over compiled defaults. No process
    /// globals are touched, so the tests are parallel-safe.
    fn finalize_with_security_doc(security_json: &str) -> anyhow::Result<Config> {
        let defaults = defaults_document();
        let parsed = parse_json_document(security_json, "test source")
            .expect("source parses as JSON")
            .expect("parsed source is present");
        let mut merged = defaults;
        merge_values(&mut merged, parsed);
        finalize_config(merged)
    }

    /// Write one app-registry file with the given contents in a unique
    /// temporary directory. The returned `TempDir` keeps the file alive for
    /// the test; the file is always `app-auth.json` inside it.
    fn write_registry_file(contents: &str) -> tempfile::TempDir {
        let dir = tempfile::Builder::new()
            .prefix("sf-app-auth-test")
            .tempdir()
            .expect("temporary registry directory is created");
        std::fs::write(dir.path().join("app-auth.json"), contents)
            .expect("registry file is written");
        dir
    }

    /// A JSON-safe form of the temp file path (Windows backslashes would be
    /// invalid JSON string escapes in the embedded document).
    fn registry_path_json(dir: &tempfile::TempDir) -> String {
        dir.path()
            .join("app-auth.json")
            .to_string_lossy()
            .replace('\\', "/")
    }

    /// The app-registry file's entries append to the config's own
    /// `allowed_apps` with their per-app caps intact (issue #516): the main
    /// config keeps the static bootstrap apps while an external provisioner
    /// owns the live registry.
    #[test]
    fn app_auth_file_entries_merge_into_allowed_apps() {
        let dir = write_registry_file(
            r#"{"apps":[{"app_id":"cloud-app","app_name":"Cloud App","max_rooms":5}]}"#,
        );
        let config = finalize_with_security_doc(&format!(
            r#"{{"security":{{"app_auth_path":"{}","allowed_apps":[
                {{"app_id":"static","app_name":"Static"}}]}}}}"#,
            registry_path_json(&dir)
        ))
        .expect("registry entries merge into the allowlist");

        let ids: Vec<_> = config
            .security
            .allowed_apps
            .iter()
            .map(|app| app.app_id.as_str())
            .collect();
        assert_eq!(ids, ["static", "cloud-app"], "file entries append in order");
        assert_eq!(config.security.allowed_apps[1].max_rooms, Some(5));
    }

    /// A registry-file entry that requires tenant tokens is dead config
    /// when no verification key is configured (issue #574): the fold runs
    /// before security validation, so the per-app gate sees and rejects
    /// file-owned entries exactly like inline `allowed_apps` ones. The
    /// loader itself is warn-only; startup (and the SIGHUP gate) propagates
    /// the error.
    #[test]
    fn registry_require_connect_token_entry_without_a_key_is_dead_config() {
        let dir = write_registry_file(
            r#"{"apps":[{"app_id":"gated","app_name":"Gated","require_connect_token":true}]}"#,
        );
        let mut config = finalize_with_security_doc(&format!(
            r#"{{"security":{{"app_auth_path":"{}"}}}}"#,
            registry_path_json(&dir)
        ))
        .expect("the loader folds the registry (validation is warn-only there)");
        // The default-on metrics auth (no token) would bail before the
        // per-app gate; this scenario is about the connect-token flag.
        config.security.require_metrics_auth = false;

        let error = validate_config_security(&config)
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default();
        assert!(
            error.contains("require_connect_token"),
            "startup validation must name the per-app flag: {error}"
        );

        // The same registry validates once the main config carries a key.
        use base64::Engine as _;
        use ed25519_dalek::SigningKey;
        let signing = SigningKey::from_bytes(&[23_u8; 32]);
        let key = base64::engine::general_purpose::STANDARD.encode(signing.verifying_key());
        let mut config = finalize_with_security_doc(&format!(
            r#"{{"security":{{"app_auth_path":"{}","connect_token":{{"public_key":"{key}"}}}}}}"#,
            registry_path_json(&dir)
        ))
        .expect("a configured key satisfies the registry requirement");
        config.security.require_metrics_auth = false;
        assert!(
            validate_config_security(&config).is_ok(),
            "the folded entry passes validation once a key exists"
        );
        assert_eq!(
            config.security.allowed_apps[0].require_connect_token,
            Some(true),
            "the folded entry keeps its enforcement flag"
        );
    }

    /// The shape the control plane writes for a freshly-provisioned host —
    /// `{"apps": []}` — is valid and loads no entries.
    #[test]
    fn empty_apps_registry_file_is_valid_and_loads_no_entries() {
        let dir = write_registry_file(r#"{"apps":[]}"#);
        let config = finalize_with_security_doc(&format!(
            r#"{{"security":{{"app_auth_path":"{}"}}}}"#,
            registry_path_json(&dir)
        ))
        .expect("an empty registry is a valid registry");
        assert!(config.security.allowed_apps.is_empty());
    }

    /// Admission is fail-closed in BOTH enforcement modes: a configured
    /// registry path that does not resolve is a startup error naming the
    /// path, never a silent fall-back to the config-file subset (an
    /// enforcing deployment would otherwise reject every handshake while
    /// appearing healthy after a lost mount).
    #[test]
    fn missing_app_auth_file_is_a_hard_error_naming_the_path() {
        let dir = tempfile::Builder::new()
            .prefix("sf-app-auth-test")
            .tempdir()
            .expect("temporary directory is created");
        let missing = dir.path().join("absent").join("app-auth.json");

        for enforce in [true, false] {
            let result = finalize_with_security_doc(&format!(
                r#"{{"security":{{"app_auth_path":"{}","enforce_app_id_allowlist":{enforce}}}}}"#,
                missing.to_string_lossy().replace('\\', "/")
            ));
            let err = result
                .expect_err("a missing registry file must fail startup")
                .to_string();
            assert!(
                err.contains("app-auth.json"),
                "error must name the configured path: {err}"
            );
            assert!(
                err.contains("fail-closed"),
                "error must state the fail-closed contract: {err}"
            );
        }
    }

    /// A registry file that is present but unreadable-as-a-contract
    /// (malformed JSON, empty bytes, or trailing data after the document —
    /// e.g. a concatenated or partially-overwritten provisioner write) is a
    /// hard error naming the file, never a silently-truncated registry.
    #[test]
    fn malformed_app_auth_file_is_a_hard_error_naming_the_path() {
        for contents in [
            "{not json",
            "",
            r#"{"apps":[]} trailing garbage"#,
            r#"{"apps":[]} {"apps":[{"app_id":"second","app_name":"Second"}]}"#,
        ] {
            let dir = write_registry_file(contents);
            let result = finalize_with_security_doc(&format!(
                r#"{{"security":{{"app_auth_path":"{}"}}}}"#,
                registry_path_json(&dir)
            ));
            let err = result
                .expect_err("a malformed registry file must fail startup")
                .to_string();
            assert!(
                err.contains("app-auth.json"),
                "error for {contents:?} must name the configured file: {err}"
            );
        }
    }

    /// The registry file is strict-admission: unknown top-level keys, unknown
    /// or typo'd entry keys, and credential material (`app_secret`) are all
    /// hard errors. A silently-ignored entry would shrink the live registry
    /// invisibly; a silently-ignored secret would look accepted.
    #[test]
    fn app_auth_file_rejects_unknown_keys_and_secret_material() {
        // (registry contents, the offending key the error must name)
        let cases = [
            (
                r#"{"apps":[{"app_id":"x","app_name":"X","app_secret":"must-fail"}]}"#,
                "app_secret",
            ),
            (
                r#"{"apps":[{"app_id":"x","app_name":"X","max_roms":5}]}"#,
                "max_roms",
            ),
            (r#"{"apps":[],"extra":true}"#, "extra"),
            ("{}", "apps"),
        ];
        for (contents, offending_key) in cases {
            let dir = write_registry_file(contents);
            let err = finalize_with_security_doc(&format!(
                r#"{{"security":{{"app_auth_path":"{}"}}}}"#,
                registry_path_json(&dir)
            ))
            .expect_err(&format!(
                "registry file with offending key {offending_key:?} must be rejected: \
                 {contents}"
            ))
            .to_string();
            assert!(
                err.contains(offending_key),
                "error must name the offending key {offending_key:?}: {err}"
            );
            assert!(
                err.contains("app-auth.json"),
                "error must attribute the rejection to the registry file: {err}"
            );
        }
    }

    /// A configured-but-empty `app_auth_path` value is a misconfiguration,
    /// not an unset knob: it fails startup naming the knob.
    #[test]
    fn empty_app_auth_path_value_is_a_hard_error() {
        let err = finalize_with_security_doc(r#"{"security":{"app_auth_path":""}}"#)
            .expect_err("an empty registry path must fail startup")
            .to_string();
        assert!(
            err.contains("app_auth_path"),
            "error must name the knob: {err}"
        );
    }

    /// Duplicates between the config's own apps and the registry file (or
    /// within one list) never reach the allowlist: startup validation rejects
    /// the merged list with the indexed error.
    #[test]
    fn duplicate_app_ids_across_config_and_file_fail_security_validation() {
        let dir = write_registry_file(r#"{"apps":[{"app_id":"dupe","app_name":"Dupe"}]}"#);
        let config = finalize_with_security_doc(&format!(
            r#"{{"security":{{"app_auth_path":"{}","metrics_auth_token":"test-token",
                "allowed_apps":[{{"app_id":"dupe","app_name":"Dupe"}}]}}}}"#,
            registry_path_json(&dir)
        ))
        .expect("merging succeeds; duplicates are a validation-stage rejection");

        let err = crate::config::validate_config_security(&config)
            .expect_err("duplicate app ids must fail startup validation")
            .to_string();
        assert!(
            err.contains("allowed_apps[1].app_id"),
            "validation error must name the duplicate entry: {err}"
        );
    }

    /// The registry path is reachable through the standard environment
    /// override machinery, so orchestrators can point the server at a
    /// provisioned file without a config document.
    #[test]
    fn app_auth_path_env_override_deserializes() {
        let config = config_with_env(&[(
            "SIGNAL_FISH__SECURITY__APP_AUTH_PATH",
            "/etc/signal-fish/app-auth.json",
        )]);
        assert_eq!(
            config.security.app_auth_path.as_deref(),
            Some("/etc/signal-fish/app-auth.json")
        );
    }

    #[test]
    fn field_overrides_require_canonical_double_underscore_prefix() {
        let config = config_with_env(&[("SIGNAL_FISH_LOGGING__FORMAT", "text")]);
        assert_eq!(
            config.logging.format,
            LogFormat::Json,
            "single-underscore SIGNAL_FISH_LOGGING__FORMAT must not override config"
        );

        let config = config_with_env(&[("SIGNAL_FISH__LOGGING__FORMAT", "text")]);
        assert_eq!(
            config.logging.format,
            LogFormat::Text,
            "canonical SIGNAL_FISH__LOGGING__FORMAT must override config"
        );
    }

    #[test]
    fn removed_auth_maintenance_environment_keys_are_tolerated_and_ignored() {
        let config = config_with_env(&[
            (
                "SIGNAL_FISH__AUTH__RATE_LIMIT_CACHE_CLEANUP_INTERVAL_SECS",
                "1",
            ),
            ("SIGNAL_FISH__AUTH__RATE_LIMIT_CACHE_RETENTION_SECS", "2"),
            ("SIGNAL_FISH__AUTH__RATE_LIMIT_CACHE_ALERT_ROWS", "3"),
        ]);

        let serialized = serde_json::to_value(config).expect("config serializes");
        assert!(serialized.get("auth").is_none());
    }

    #[test]
    fn env_overrides_preserve_comma_strings_and_parse_json_values() {
        let config = config_with_env(&[
            (
                "SIGNAL_FISH__SECURITY__CORS_ORIGINS",
                "https://game.example,https://beta.example",
            ),
            (
                "SIGNAL_FISH__PROTOCOL__PLAYER_NAME_VALIDATION__ALLOWED_SYMBOLS",
                r##"["#","@"]"##,
            ),
            (
                "SIGNAL_FISH__METRICS__DASHBOARD_CACHE_HISTORY_FIELDS",
                r#"["active_rooms","rooms_created"]"#,
            ),
            (
                "SIGNAL_FISH__SECURITY__ALLOWED_APPS",
                r#"[
                    {
                        "app_id": "game-one",
                        "app_name": "Game One"
                    },
                    {
                        "app_id": "game-two",
                        "app_name": "Game Two"
                    }
                ]"#,
            ),
        ]);

        assert_eq!(
            config.security.cors_origins,
            "https://game.example,https://beta.example"
        );
        assert_eq!(
            config.protocol.player_name_validation.allowed_symbols,
            vec!['#', '@']
        );
        assert_eq!(
            config.metrics.dashboard_cache_history_fields,
            vec![
                DashboardHistoryField::ActiveRooms,
                DashboardHistoryField::RoomsCreated
            ]
        );
        assert_eq!(config.security.allowed_apps.len(), 2);
        assert_eq!(config.security.allowed_apps[0].app_id, "game-one");
        assert_eq!(config.security.allowed_apps[1].app_name, "Game Two");
    }

    #[test]
    fn legacy_app_access_env_keys_override_canonical_defaults_without_retaining_secrets() {
        let config = config_with_env(&[
            ("SIGNAL_FISH__SECURITY__REQUIRE_WEBSOCKET_AUTH", "false"),
            (
                "SIGNAL_FISH__SECURITY__AUTHORIZED_APPS",
                r#"[{
                    "app_id": "legacy-game",
                    "app_secret": "must-not-be-retained",
                    "app_name": "Legacy Game"
                }]"#,
            ),
        ]);

        assert!(!config.security.enforce_app_id_allowlist);
        assert_eq!(config.security.allowed_apps.len(), 1);
        assert_eq!(config.security.allowed_apps[0].app_id, "legacy-game");

        let serialized = serde_json::to_string(&config).expect("config serializes");
        assert!(!serialized.contains("must-not-be-retained"));
        assert!(!serialized.contains("app_secret"));
    }

    #[test]
    fn canonical_app_access_env_keys_win_over_legacy_keys_in_either_order() {
        for vars in [
            [
                ("SIGNAL_FISH__SECURITY__REQUIRE_WEBSOCKET_AUTH", "true"),
                ("SIGNAL_FISH__SECURITY__ENFORCE_APP_ID_ALLOWLIST", "false"),
            ],
            [
                ("SIGNAL_FISH__SECURITY__ENFORCE_APP_ID_ALLOWLIST", "false"),
                ("SIGNAL_FISH__SECURITY__REQUIRE_WEBSOCKET_AUTH", "true"),
            ],
        ] {
            let config = config_with_env(&vars);
            assert!(!config.security.enforce_app_id_allowlist);
        }
    }

    #[test]
    fn canonical_app_list_env_wins_over_legacy_list_in_either_order() {
        const CANONICAL: (&str, &str) = (
            "SIGNAL_FISH__SECURITY__ALLOWED_APPS",
            r#"[{"app_id":"canonical","app_name":"Canonical"}]"#,
        );
        const LEGACY: (&str, &str) = (
            "SIGNAL_FISH__SECURITY__AUTHORIZED_APPS",
            r#"[{"app_id":"legacy","app_secret":"discard-me","app_name":"Legacy"}]"#,
        );

        for vars in [[LEGACY, CANONICAL], [CANONICAL, LEGACY]] {
            let config = config_with_env(&vars);
            assert_eq!(config.security.allowed_apps.len(), 1);
            assert_eq!(config.security.allowed_apps[0].app_id, "canonical");
            let serialized = serde_json::to_string(&config).expect("config serializes");
            assert!(!serialized.contains("discard-me"));
            assert!(!serialized.contains("app_secret"));
        }
    }

    #[test]
    fn legacy_json_source_normalizes_before_merging_and_discards_secrets() {
        let mut merged =
            serde_json::to_value(Config::default()).expect("default config serializes");
        let source = parse_json_document(
            r#"{
                "security": {
                    "require_websocket_auth": false,
                    "authorized_apps": [{
                        "app_id": "legacy-game",
                        "app_secret": "must-not-be-retained",
                        "app_name": "Legacy Game"
                    }]
                }
            }"#,
            "test source",
        )
        .expect("legacy source normalizes")
        .expect("normalized legacy source is present");
        merge_values(&mut merged, source);

        let config: Config = serde_json::from_value(merged).expect("merged config deserializes");
        assert!(!config.security.enforce_app_id_allowlist);
        assert_eq!(config.security.allowed_apps[0].app_id, "legacy-game");
        let serialized = serde_json::to_string(&config).expect("config serializes");
        assert!(!serialized.contains("must-not-be-retained"));
        assert!(!serialized.contains("app_secret"));
    }

    #[test]
    fn rejected_mixed_alias_source_is_a_hard_error() {
        let rejected = parse_json_document(
            r#"{
                "security": {
                    "enforce_app_id_allowlist": false,
                    "require_websocket_auth": true
                }
            }"#,
            "test source",
        );

        let err = rejected
            .expect_err("a source with both canonical and legacy app-access keys must be rejected")
            .to_string();
        assert!(
            err.contains("test source")
                && err.contains("enforce_app_id_allowlist")
                && err.contains("require_websocket_auth"),
            "error must name the source and both conflicting keys: {err}"
        );
    }

    #[test]
    fn later_json_sources_have_higher_precedence_after_legacy_normalization() {
        let defaults = serde_json::to_value(Config::default()).expect("defaults serialize");
        let executable = parse_json_document(
            r#"{"security":{"enforce_app_id_allowlist":false}}"#,
            "executable config",
        )
        .expect("executable source parses")
        .expect("parsed executable source is present");
        let inline = parse_json_document(
            r#"{
                "security": {
                    "require_websocket_auth": true,
                    "authorized_apps": [{
                        "app_id": "inline",
                        "app_secret": "discard-me",
                        "app_name": "Inline"
                    }]
                }
            }"#,
            "SIGNAL_FISH_CONFIG_JSON",
        )
        .expect("inline source parses")
        .expect("parsed inline source is present");
        let mut merged = defaults;
        merge_sources_low_to_high(&mut merged, [Some(executable), Some(inline)]);

        let config: Config = serde_json::from_value(merged).expect("config deserializes");
        assert!(config.security.enforce_app_id_allowlist);
        assert_eq!(config.security.allowed_apps[0].app_id, "inline");
        let serialized = serde_json::to_string(&config).expect("config serializes");
        assert!(!serialized.contains("discard-me"));
    }

    /// A present-but-invalid source (malformed JSON) is a hard error naming
    /// the source, not a silent skip: falling through to defaults would
    /// revert every operator setting while the process appears healthy.
    #[test]
    fn malformed_json_source_is_a_hard_error_naming_the_source() {
        let err = parse_json_document("{invalid json content", "SIGNAL_FISH_CONFIG_JSON")
            .expect_err("malformed inline JSON must be a hard error")
            .to_string();
        assert!(
            err.contains("SIGNAL_FISH_CONFIG_JSON"),
            "error must name the offending source: {err}"
        );

        let err = parse_json_document("{invalid json content", "file config.json")
            .expect_err("malformed file JSON must be a hard error")
            .to_string();
        assert!(
            err.contains("file config.json"),
            "error must name the offending file: {err}"
        );
    }

    /// A type-mismatched environment override must fail the merged
    /// deserialization loudly. The old contract (eprintln + wholesale
    /// defaults) let one malformed env var — an empty value from a
    /// container manifest, a numeric string, an uppercase bool — silently
    /// revert the ENTIRE operator config, including the file's values, to
    /// compiled defaults. These scenarios are exactly how orchestrators
    /// inject values, so each is pinned here.
    #[test]
    fn type_mismatched_env_override_is_a_hard_error_not_a_defaults_revert() {
        // (env var, raw value, the config knob the error must name)
        let cases = [
            ("SIGNAL_FISH__PORT", "", "port"),
            (
                "SIGNAL_FISH__SERVER__ENABLE_RECONNECTION",
                "TRUE",
                "enable_reconnection",
            ),
            (
                "SIGNAL_FISH__SECURITY__METRICS_AUTH_TOKEN",
                "12345678901234567890",
                "metrics_auth_token",
            ),
            ("SIGNAL_FISH__SERVER", "not-an-object", "server"),
        ];

        for (key, raw_value, knob) in cases {
            let defaults =
                serde_json::to_value(Config::default()).expect("default config serializes");
            let mut merged = defaults;
            apply_env_overrides_from_iter(&mut merged, [(key, raw_value)])
                .expect("override applies cleanly");

            let err = deserialize_merged_config(merged)
                .expect_err("a type-mismatched override must be a hard error")
                .to_string();
            assert!(
                err.contains(knob),
                "error for {key}={raw_value:?} must name the offending knob \
                 ({knob}): {err}"
            );
            assert!(
                err.contains("SIGNAL_FISH__"),
                "error must attribute the merged document to the config sources: {err}"
            );
        }
    }

    /// Unknown keys in the security subtree are a hard error, not silent
    /// defaults (#510): a typo'd security knob must never let the server
    /// start with that knob's default standing in for the operator's intent.
    /// The canonical example is `security.transport.tls.enable` (typo of
    /// `enabled`): without rejection the server starts plaintext while the
    /// operator believes TLS is on, and the plaintext warning fires only for
    /// `turn.enabled` deployments, so a pure-TLS deployment gets no signal at
    /// all. Outside the security subtree the tolerant parse is deliberate
    /// (removed `auth` env keys, legacy `turn.mode` keys).
    #[test]
    fn security_subtree_unknown_keys_are_a_hard_error_naming_the_knob() {
        // (config source JSON, the typo'd key the error must name)
        let cases = [
            (
                r#"{"security":{"transport":{"tls":{"enable":true}}}}"#,
                "enable",
            ),
            (
                r#"{"security":{"transport":{"tls":{"clint_auth":"require"}}}}"#,
                "clint_auth",
            ),
            (
                r#"{"security":{"transport":{"tokin_binding":{"enabled":true}}}}"#,
                "tokin_binding",
            ),
            (
                r#"{"security":{"requrie_metrics_auth":true}}"#,
                "requrie_metrics_auth",
            ),
            (
                // A typo'd per-app cap must not silently widen to "unlimited".
                r#"{"security":{"allowed_apps":[
                    {"app_id":"game","app_name":"Game","max_roms":5}
                ]}}"#,
                "max_roms",
            ),
        ];

        for (source, typo) in cases {
            let defaults =
                serde_json::to_value(Config::default()).expect("default config serializes");
            let mut merged = defaults;
            let parsed = parse_json_document(source, "file config.json")
                .expect("source parses as JSON")
                .expect("parsed source is present");
            merge_values(&mut merged, parsed);

            let err = deserialize_merged_config(merged)
                .expect_err(&format!(
                    "unknown security key {typo:?} must be rejected instead of \
                     silently substituting the knob's default: {source}"
                ))
                .to_string();
            assert!(
                err.contains("unknown field") && err.contains(&format!("`{typo}`")),
                "error for unknown security key {typo:?} must name it as an unknown \
                 field: {err}"
            );
            assert!(
                err.contains("security"),
                "error must attribute the unknown key to the security subtree: {err}"
            );
        }
    }

    /// Environment-injected typos travel the same merged document, so they
    /// hit the same admission wall: `SIGNAL_FISH__SECURITY__...` with an
    /// unknown leaf must hard-error, not silently no-op.
    #[test]
    fn unknown_security_env_override_is_a_hard_error() {
        let defaults = serde_json::to_value(Config::default()).expect("default config serializes");
        let mut merged = defaults;
        apply_env_overrides_from_iter(
            &mut merged,
            [("SIGNAL_FISH__SECURITY__TRANSPORT__TLS__ENABLE", "true")],
        )
        .expect("override applies cleanly");

        let err = deserialize_merged_config(merged)
            .expect_err("an unknown security env override must be a hard error")
            .to_string();
        assert!(
            err.contains("unknown field") && err.contains("`enable`"),
            "error must name the unknown env-injected key (backticked, so it cannot \
             be satisfied by the known `enabled` in the expected-fields list): {err}"
        );
    }

    /// The origin gate (#1975) takes its secrets from the environment, so
    /// that no secret has to sit in a config file.
    #[test]
    fn origin_gate_env_overrides_deserialize() {
        let defaults = serde_json::to_value(Config::default()).expect("default config serializes");
        let mut merged = defaults;
        apply_env_overrides_from_iter(
            &mut merged,
            [
                ("SIGNAL_FISH__SECURITY__ORIGIN_GATE__ENABLED", "true"),
                (
                    "SIGNAL_FISH__SECURITY__ORIGIN_GATE__HEADER",
                    "x-origin-check",
                ),
                (
                    "SIGNAL_FISH__SECURITY__ORIGIN_GATE__SECRET",
                    "current-env-secret",
                ),
                (
                    "SIGNAL_FISH__SECURITY__ORIGIN_GATE__PREVIOUS_SECRET",
                    "previous-env-secret",
                ),
                (
                    "SIGNAL_FISH__SECURITY__ORIGIN_GATE__EXEMPT_LOOPBACK",
                    "true",
                ),
                (
                    "SIGNAL_FISH__SECURITY__ORIGIN_GATE__ALLOWED_PATHS",
                    r#"["/v2/health","/v2/ws","/v3/ws"]"#,
                ),
                (
                    "SIGNAL_FISH__SECURITY__ORIGIN_GATE__CLIENT_IP_SOURCE",
                    "cloudfront-viewer-address",
                ),
            ],
        )
        .expect("override applies cleanly");

        let gate = deserialize_merged_config(merged)
            .expect("the origin gate keys are known")
            .security
            .origin_gate;
        assert!(gate.enabled);
        assert_eq!(gate.header, "x-origin-check");
        assert_eq!(gate.secret.as_deref(), Some("current-env-secret"));
        assert_eq!(gate.previous_secret.as_deref(), Some("previous-env-secret"));
        assert!(gate.exempt_loopback);
        assert_eq!(gate.allowed_paths, ["/v2/health", "/v2/ws", "/v3/ws"]);
        assert_eq!(
            gate.client_ip_source,
            Some(crate::config::ClientIpSource::CloudfrontViewerAddress)
        );
    }

    /// The happy path is unchanged: every documented key — including the
    /// deprecated aliases inside the security subtree, renamed by the
    /// intake's legacy normalization — still deserializes through the
    /// production pipeline. (Alias handling at the raw serde layer is
    /// pinned in `security.rs`'s tests.)
    #[test]
    fn fully_known_security_config_still_deserializes() {
        let defaults = serde_json::to_value(Config::default()).expect("default config serializes");
        let mut merged = defaults;
        let parsed = parse_json_document(
            r#"{
                "security": {
                    "require_websocket_auth": true,
                    "authorized_apps": [{
                        "app_id": "game",
                        "app_name": "Game",
                        "max_rooms": 3,
                        "max_players_per_room": 8,
                        "rate_limit_per_minute": 100
                    }],
                    "transport": {
                        "tls": {
                            "enabled": true,
                            "certificate_path": "/certs/fullchain.pem",
                            "private_key_path": "/certs/privkey.pem",
                            "client_ca_cert_path": "/certs/ca.pem",
                            "client_auth": "require"
                        },
                        "token_binding": {
                            "enabled": true,
                            "required": true,
                            "require_client_fingerprint": true,
                            "subprotocol": "signalfish.tokenbinding.v2",
                            "scheme": "server_nonce_hkdf_sha256"
                        }
                    }
                }
            }"#,
            "file config.json",
        )
        .expect("known-keys source parses")
        .expect("parsed source is present");
        merge_values(&mut merged, parsed);

        let config = deserialize_merged_config(merged).expect("known keys deserialize");
        assert!(config.security.enforce_app_id_allowlist);
        assert!(config.security.transport.tls.enabled);
        assert!(config.security.transport.token_binding.required);
        assert_eq!(config.security.allowed_apps[0].max_rooms, Some(3));
    }

    /// The happy-path counterpart: a valid override over a distinctive file
    /// value deserializes with BOTH applied — proving the hard error above
    /// is about invalid values, not about environment overrides in general.
    #[test]
    fn valid_env_override_over_file_value_deserializes_with_both_applied() {
        let defaults = serde_json::to_value(Config::default()).expect("defaults serialize");
        let file_source = parse_json_document(r#"{"port": 4242}"#, "file config.json")
            .expect("file source parses")
            .expect("parsed file source is present");
        let mut merged = defaults;
        merge_values(&mut merged, file_source);
        apply_env_overrides_from_iter(&mut merged, [("SIGNAL_FISH__PORT", "5353")])
            .expect("override applies cleanly");

        let config = deserialize_merged_config(merged).expect("merged config deserializes");
        assert_eq!(config.port, 5353, "env override wins");
    }

    #[test]
    fn env_overrides_keep_legacy_comma_lists_type_scoped() {
        let config = config_with_env(&[
            (
                "SIGNAL_FISH__PROTOCOL__PLAYER_NAME_VALIDATION__ALLOWED_SYMBOLS",
                "#,@",
            ),
            (
                "SIGNAL_FISH__METRICS__DASHBOARD_CACHE_HISTORY_FIELDS",
                "active_rooms,rooms_created",
            ),
        ]);

        assert_eq!(
            config.protocol.player_name_validation.allowed_symbols,
            vec!['#', '@']
        );
        assert_eq!(
            config.metrics.dashboard_cache_history_fields,
            vec![
                DashboardHistoryField::ActiveRooms,
                DashboardHistoryField::RoomsCreated
            ]
        );
    }

    /// #2049 and #2051: a loaded config turns compact game data and codecs
    /// on when no source sets them. An unset codec switch follows the
    /// compact switch, so turning compact off alone (env or file) turns
    /// codecs off and still validates. An explicit codec value wins, and
    /// codecs explicitly on with compact off fail startup.
    #[test]
    fn codec_switch_follows_compact_unless_set() {
        let mut loaded = config_with_env(&[]);
        assert!(loaded.protocol.enable_compact_game_data);
        assert!(loaded.protocol.enable_game_data_codecs);
        loaded.security.require_metrics_auth = false;
        if let Err(error) = validate_config_security(&loaded) {
            panic!("the default switches must validate: {error}");
        }

        let from_env =
            config_with_env(&[("SIGNAL_FISH__PROTOCOL__ENABLE_COMPACT_GAME_DATA", "false")]);
        let from_file =
            finalize_with_security_doc(r#"{"protocol":{"enable_compact_game_data":false}}"#)
                .expect("a compact-off protocol document loads");
        for (source, mut config) in [("env", from_env), ("file", from_file)] {
            assert!(!config.protocol.enable_compact_game_data, "{source}");
            assert!(
                !config.protocol.enable_game_data_codecs,
                "{source}: an unset codec switch follows compact off"
            );
            config.security.require_metrics_auth = false;
            if let Err(error) = validate_config_security(&config) {
                panic!("{source}: compact off alone must validate: {error}");
            }
        }

        let codecs_off =
            config_with_env(&[("SIGNAL_FISH__PROTOCOL__ENABLE_GAME_DATA_CODECS", "false")]);
        assert!(codecs_off.protocol.enable_compact_game_data);
        assert!(
            !codecs_off.protocol.enable_game_data_codecs,
            "an explicit false wins"
        );

        let mut off = config_with_env(&[
            ("SIGNAL_FISH__PROTOCOL__ENABLE_COMPACT_GAME_DATA", "false"),
            ("SIGNAL_FISH__PROTOCOL__ENABLE_GAME_DATA_CODECS", "true"),
        ]);
        assert!(!off.protocol.enable_compact_game_data);
        assert!(
            off.protocol.enable_game_data_codecs,
            "an explicit true wins"
        );
        off.security.require_metrics_auth = false;
        let error = validate_config_security(&off)
            .expect_err("codecs explicitly on with compact off must fail startup");
        assert!(
            error.to_string().contains(
                "protocol.enable_game_data_codecs needs protocol.enable_compact_game_data"
            ),
            "{error}"
        );
    }

    /// Write one connect-token key file with the given contents.
    fn write_key_file(contents: &str) -> tempfile::TempDir {
        let dir = tempfile::Builder::new()
            .prefix("sf-connect-token-test")
            .tempdir()
            .expect("temporary key directory is created");
        std::fs::write(dir.path().join("connect-token-key.b64"), contents)
            .expect("key file is written");
        dir
    }

    fn key_file_path_json(dir: &tempfile::TempDir) -> String {
        dir.path()
            .join("connect-token-key.b64")
            .to_string_lossy()
            .replace('\\', "/")
    }

    /// The key file folds into the inline `public_key` at load time (issue
    /// #517), so runtime code reads one value and SIGHUP re-reads the file
    /// through the same path. Trimming must tolerate a trailing newline from
    /// a provisioner echo.
    #[test]
    fn connect_token_key_file_folds_into_public_key() {
        let key = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
        let dir = write_key_file(&format!("{key}\n"));
        let config = finalize_with_security_doc(&format!(
            r#"{{"security":{{"connect_token":{{"public_key_path":"{}"}}}}}}"#,
            key_file_path_json(&dir)
        ))
        .expect("key file materializes");
        let connect_token = config
            .security
            .connect_token
            .expect("connect_token block survives");
        assert_eq!(connect_token.public_key, key);
    }

    /// Configuring both sources is a load error: dead configuration would
    /// let the inline key and the file disagree about which key verifies.
    #[test]
    fn connect_token_rejects_inline_key_beside_path() {
        let dir = write_key_file("AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=");
        let error = finalize_with_security_doc(&format!(
            r#"{{"security":{{"connect_token":{{"public_key":"AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=","public_key_path":"{}"}}}}}}"#,
            key_file_path_json(&dir)
        ))
        .expect_err("both sources must be rejected");
        assert!(
            error.to_string().contains("exactly one source"),
            "error must name the ambiguity: {error}"
        );
    }

    /// A configured key file that is missing is a fail-closed load error
    /// naming the path — never a silently keyless server.
    #[test]
    fn connect_token_missing_key_file_is_a_load_error() {
        let error = finalize_with_security_doc(
            r#"{"security":{"connect_token":{"public_key_path":"/nonexistent/sf-key.b64"}}}"#,
        )
        .expect_err("a missing key file must fail load");
        assert!(
            error.to_string().contains("connect-token key file"),
            "error must name the seam: {error}"
        );
    }

    /// An empty `public_key_path` string is dead configuration and fails
    /// loudly, mirroring the `app_auth_path` contract.
    #[test]
    fn connect_token_empty_path_string_is_rejected() {
        let error =
            finalize_with_security_doc(r#"{"security":{"connect_token":{"public_key_path":""}}}"#)
                .expect_err("an empty path cannot name a key file");
        assert!(
            error.to_string().contains("configured but empty"),
            "error must name the empty path: {error}"
        );
    }
    /// The documented `SIGNAL_FISH__SECURITY__CONNECT_TOKEN` env override
    /// (issue #517) must produce a validating block through the same generic
    /// env machinery as every other knob, end to end through
    /// `finalize_config`.
    #[test]
    fn connect_token_env_override_produces_a_validating_block() {
        let key = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
        let mut merged =
            serde_json::to_value(Config::default()).expect("default config serializes");
        apply_env_overrides_from_iter(
            &mut merged,
            [(
                "SIGNAL_FISH__SECURITY__CONNECT_TOKEN",
                format!(r#"{{"public_key":"{key}"}}"#),
            )],
        )
        .expect("connect-token env override applies cleanly");
        let cfg = finalize_config(merged).expect("env override finalizes");
        let connect_token = cfg
            .security
            .connect_token
            .expect("env override creates the block");
        assert_eq!(connect_token.public_key, key);
        assert_eq!(connect_token.public_key_path, None);
    }

    /// A JSON source that parses but is not an object (a truncated write can
    /// leave `null`; a hand edit can leave an array or scalar) is present but
    /// invalid: the loader contract (module doc) requires a hard error naming
    /// the source, at any precedence position. Letting it through would let a
    /// later object source silently rebuild a minimal config over it,
    /// reverting every lower-priority knob while the process appears healthy.
    #[test]
    fn non_object_json_source_is_a_hard_error_naming_the_source() {
        for (root, kind) in [
            ("null", "null"),
            ("[]", "sequence"),
            ("42", "integer"),
            ("\"corrupted\"", "string"),
            ("true", "boolean"),
        ] {
            let error = parse_json_document(root, "probe source")
                .err()
                .unwrap_or_else(|| panic!("non-object root {kind} must be a hard error"));
            assert!(
                error.to_string().contains("probe source"),
                "error must name the source for root {kind}: {error}"
            );
        }
    }

    /// The file-source counterpart of the pinned env-override type check: a
    /// wrong-typed value in a JSON source must fail `finalize_config` naming
    /// the knob, never fall back to the default.
    #[test]
    fn wrong_typed_file_value_is_a_hard_error_naming_the_knob() {
        let defaults = serde_json::to_value(Config::default()).expect("defaults serialize");
        let source = parse_json_document(r#"{"port":"8080"}"#, "file probe.json")
            .expect("source parses")
            .expect("source present");
        let mut merged = defaults;
        merge_values(&mut merged, source);
        let error = finalize_config(merged).expect_err("wrong-typed file value is a hard error");
        assert!(
            error.to_string().contains("port"),
            "error must name the knob: {error}"
        );
    }

    /// A deeply nested config source is a bounded parse error (serde_json's
    /// recursion limit), never a stack overflow — the same wall the wire
    /// JSON path is pinned against in `protocol_fuzz_hardening`.
    #[test]
    fn deeply_nested_config_source_is_a_parse_error_not_a_crash() {
        let deep = format!("{}1{}", "[".repeat(10_000), "]".repeat(10_000));
        let error = parse_json_document(&deep, "deep source")
            .expect_err("over-limit nesting is a hard parse error");
        let _ = error; // the assertion is the non-crash plus the error above
    }

    /// A configured config file that cannot be read is a hard error naming
    /// the path: a symlink loop (ELOOP on read) and a dangling symlink (the
    /// entry exists but its target is missing) are present-but-unreadable,
    /// not absent — the old `Path::exists()` gate reported both as absent
    /// and silently skipped the source.
    #[cfg(unix)]
    #[test]
    fn config_file_that_fails_stat_is_a_hard_error_naming_the_path() {
        let dir = tempfile::Builder::new()
            .prefix("sf-config-stat-test")
            .tempdir()
            .expect("temporary directory is created");

        let loop_path = dir.path().join("loop");
        std::os::unix::fs::symlink(&loop_path, &loop_path)
            .expect("self-referential symlink is created");
        let error = read_file_source(&loop_path).expect_err("symlink loop is a hard error");
        assert!(
            error
                .to_string()
                .contains(loop_path.to_string_lossy().as_ref()),
            "error must name the path: {error}"
        );

        let dangling_path = dir.path().join("dangling");
        std::os::unix::fs::symlink(dir.path().join("missing-target"), &dangling_path)
            .expect("dangling symlink is created");
        let error = read_file_source(&dangling_path)
            .expect_err("dangling symlink is present but unreadable");
        assert!(
            error
                .to_string()
                .contains(dangling_path.to_string_lossy().as_ref()),
            "error must name the path: {error}"
        );

        // The tolerated side of the boundary: a genuinely absent entry is
        // still an absent (optional) source.
        assert_eq!(
            read_file_source(&dir.path().join("no-such-file")).expect("absent path is None"),
            None
        );
    }

    /// An override key nested beyond [`MAX_ENV_OVERRIDE_DEPTH`] is a named
    /// hard error. Deeper keys are far outside every legitimate config path,
    /// and the unbounded recursion previously overflowed the stack (SIGABRT,
    /// reproduced live at 40k segments) instead of failing with a message.
    #[test]
    fn env_override_deeper_than_the_segment_cap_is_a_hard_error() {
        let deep_key = format!(
            "SIGNAL_FISH__{}",
            "A__".repeat(MAX_ENV_OVERRIDE_DEPTH) + "X"
        );
        let mut merged =
            serde_json::to_value(Config::default()).expect("default config serializes");
        let error = apply_env_overrides_from_iter(&mut merged, [(deep_key, "1")])
            .expect_err("over-deep override is a hard error");
        assert!(
            error.to_string().contains("maximum supported depth"),
            "error must name the depth cap: {error}"
        );
    }

    /// Two case variants of one override name address the same knob with two
    /// values; `std::env::vars()` order is unspecified, so first-wins would
    /// make the effective config depend on launcher iteration order. The
    /// loader refuses instead, naming both variables. (True canonical-vs-
    /// legacy alias pairs keep their pinned canonical-wins resolution.)
    #[test]
    fn duplicate_case_variant_env_overrides_are_a_hard_error_naming_both_vars() {
        let mut merged =
            serde_json::to_value(Config::default()).expect("default config serializes");
        let error = apply_env_overrides_from_iter(
            &mut merged,
            [("SIGNAL_FISH__PORT", "5101"), ("SIGNAL_FISH__port", "5102")],
        )
        .expect_err("case-variant duplicate overrides are a hard error");
        let message = error.to_string();
        assert!(
            message.contains("SIGNAL_FISH__PORT") && message.contains("SIGNAL_FISH__port"),
            "error must name both variables: {message}"
        );
        assert!(
            message.contains("port"),
            "error must name the knob path: {message}"
        );
    }
}
