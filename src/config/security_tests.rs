use super::{SecurityConfig, TlsCryptoProvider};
use syn::visit::Visit;
use syn::ItemStruct;

#[test]
fn tls_crypto_provider_tokens_round_trip() {
    for (provider, token) in [
        (TlsCryptoProvider::Ring, "ring"),
        (TlsCryptoProvider::AwsLcRs, "aws-lc-rs"),
    ] {
        assert_eq!(provider.as_str(), token);
        assert_eq!(provider.to_string(), token);
        assert_eq!(
            serde_json::to_value(provider).expect("serialize the provider"),
            serde_json::Value::String(token.to_string())
        );
        let padded = format!(" {} ", token.to_uppercase());
        let parsed: TlsCryptoProvider = serde_json::from_value(serde_json::Value::String(padded))
            .expect("tokens are trimmed and case-insensitive");
        assert_eq!(parsed, provider);
    }
    assert_eq!(TlsCryptoProvider::default(), TlsCryptoProvider::Ring);
    let error = serde_json::from_value::<TlsCryptoProvider>(serde_json::Value::String(
        "openssl".to_string(),
    ))
    .expect_err("an unknown provider is refused");
    assert!(error
        .to_string()
        .contains("expected one of: ring, aws-lc-rs"));
}

/// Structural pin for #510: every config struct in this file carries
/// `#[serde(deny_unknown_fields)]`. The security subtree is
/// strict-admission — an unknown key here is a typo'd security knob and
/// must fail startup loudly instead of silently substituting that knob's
/// default (a `tls.enable` typo must not start the server plaintext).
/// A security struct added without the attribute fails this scan. The
/// walk descends into nested non-test modules, so a struct cannot escape
/// the pin by hiding inside one.
#[test]
fn every_security_config_struct_denies_unknown_fields() {
    struct StructCollector {
        structs: Vec<ItemStruct>,
    }
    impl<'ast> Visit<'ast> for StructCollector {
        fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
            if item.ident == "tests" {
                return; // test-helper structs must not join the contract
            }
            syn::visit::visit_item_mod(self, item);
        }

        fn visit_item_struct(&mut self, item: &'ast ItemStruct) {
            self.structs.push(item.clone());
            syn::visit::visit_item_struct(self, item);
        }
    }

    let source = include_str!("security.rs");
    let parsed = syn::parse_file(source).expect("security.rs parses as Rust");
    let mut collector = StructCollector {
        structs: Vec::new(),
    };
    collector.visit_file(&parsed);

    assert!(
        collector.structs.len() >= 5,
        "the scan must see the security structs (found {}); \
         if the module was restructured, update this pin deliberately",
        collector.structs.len()
    );
    let structs_without_deny: Vec<String> = collector
        .structs
        .iter()
        .filter(|item_struct| {
            !item_struct.attrs.iter().any(|attr| {
                let syn::Meta::List(list) = &attr.meta else {
                    return false;
                };
                attr.path().is_ident("serde")
                    && list.tokens.to_string().contains("deny_unknown_fields")
            })
        })
        .map(|item_struct| item_struct.ident.to_string())
        .collect();
    assert!(
        structs_without_deny.is_empty(),
        "every security config struct must carry #[serde(deny_unknown_fields)] \
         (issue #510): missing on {structs_without_deny:?}"
    );
}

/// `deny_unknown_fields` coexists with the deprecated serde aliases:
/// a raw deserialization (bypassing the loader's legacy normalization,
/// which renames them pre-parse) accepts the alias names alone, while an
/// unknown key in the same document is still rejected. The
/// loader-intake path is pinned separately in `loader.rs`.
#[test]
fn serde_aliases_still_deserialize_under_strict_admission() {
    let config: SecurityConfig = serde_json::from_str(
        r#"{
            "require_websocket_auth": true,
            "authorized_apps": [{"app_id": "game", "app_name": "Game"}]
        }"#,
    )
    .expect("deprecated aliases are known names under deny_unknown_fields");
    assert!(config.enforce_app_id_allowlist);
    assert_eq!(config.allowed_apps[0].app_id, "game");

    let err = serde_json::from_str::<SecurityConfig>(
        r#"{
            "require_websocket_auth": true,
            "requrie_metrics_auth": true
        }"#,
    )
    .expect_err("an unknown key beside the aliases is still rejected");
    assert!(
        err.to_string().contains("unknown field"),
        "error must name the unknown key: {err}"
    );
}
