// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! Provider configuration.
//!
//! A Nodestone v0.12 client serves one `Client` over every namespace it is
//! configured for. The built-in list is the four public Compass providers:
//! `minecraft`, `modloader_fabric`, `modloader_forge` and
//! `modloader_neoforge`. A JSON file can replace it with any subset (or a
//! mirror) of the namespaces the client supports. Only the basic modloader
//! namespaces are in scope for the client: their seeds (installers) are
//! served, long-tail modloader versions are not.
//!
//! The file format is deliberately tiny and strict, so typos in a provider
//! root or namespace fail before any network request:
//!
//! ```json
//! {
//!   "providers": [
//!     {
//!       "namespace": "minecraft",
//!       "urls": ["https://compass.nodest.one"]
//!     },
//!     {
//!       "namespace": "modloader_fabric",
//!       "urls": ["https://compass.nodest.one"],
//!       "keys": ["RWSDsxUzF3dwx5sVM6sxlIE1S2HzTJtaOtEOSKQiX6ArWc7u3hcDcaTk"],
//!       "allow_legacy_signatures": false
//!     }
//!   ]
//! }
//! ```
//!
//! `urls` are provider roots as defined by NCP: scheme, host (and optional
//! port), and an optional path prefix. The client appends
//! `/v012/<namespace>/latest.json` itself; a URL that already contains that
//! path (or `/v012`) is rejected. `keys` defaults to the official Compass
//! minisign public key and `allow_legacy_signatures` to `false` (legacy `Ed`
//! signatures are refused, as NCP v0.12 requires by default).

use std::path::Path;

use nodestone_core::{Error, ErrorCode, Provider, Result};
use serde::Deserialize;
use url::Url;

/// Namespaces this client supports. The agreement with Compass is one provider
/// per namespace, and the client covers only these four.
pub const SUPPORTED_NAMESPACES: [&str; 4] = [
    "minecraft",
    "modloader_fabric",
    "modloader_forge",
    "modloader_neoforge",
];

/// The minisign public key of the public Compass provider.
///
/// Compass signs every namespace with this key. It is the default for providers
/// whose `keys` field is omitted, and matches the SDK's `Provider::minecraft`.
pub const OFFICIAL_MINISIGN_KEY: &str = "RWSDsxUzF3dwx5sVM6sxlIE1S2HzTJtaOtEOSKQiX6ArWc7u3hcDcaTk";

/// The provider file's top-level shape.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderFile {
    providers: Vec<ProviderEntry>,
}

/// One provider entry before defaults and validation.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderEntry {
    namespace: String,
    urls: Vec<String>,
    #[serde(default)]
    keys: Option<Vec<String>>,
    #[serde(default)]
    allow_legacy_signatures: bool,
}

/// The providers used when no configuration file exists: every official
/// Compass namespace, in the SDK's canonical order (`minecraft` first).
pub fn default_providers() -> Vec<Provider> {
    Provider::official()
}

/// Reads and validates a provider configuration file.
pub fn load_file(path: &Path) -> Result<Vec<Provider>> {
    let text = std::fs::read_to_string(path).map_err(|error| {
        Error::new(
            ErrorCode::InvalidArgument,
            format!("cannot read provider config {}: {error}", path.display()),
        )
    })?;
    parse_providers(&text)
        .map_err(|error| invalid(format!("{}: {}", path.display(), error.message)))
}

/// Parses and validates the JSON provider list.
pub fn parse_providers(text: &str) -> Result<Vec<Provider>> {
    let file: ProviderFile = serde_json::from_str(text)
        .map_err(|error| invalid(format!("invalid provider config: {error}")))?;
    let providers: Vec<Provider> = file
        .providers
        .into_iter()
        .map(|entry| Provider {
            namespace: entry.namespace,
            urls: entry.urls,
            keys: entry
                .keys
                .unwrap_or_else(|| vec![OFFICIAL_MINISIGN_KEY.to_string()]),
            allow_legacy_signatures: entry.allow_legacy_signatures,
        })
        .collect();
    validate_providers(&providers)?;
    Ok(providers)
}

/// Validates the provider list against the client's namespace and URL rules.
///
/// The SDK repeats its own checks when a `Client` is opened; this catches
/// configuration mistakes earlier and adds the client's namespace allow-list.
pub fn validate_providers(providers: &[Provider]) -> Result<()> {
    if providers.is_empty() {
        return Err(invalid(
            "provider config must list at least one provider".to_string(),
        ));
    }

    let mut seen_namespaces = std::collections::BTreeSet::new();
    for provider in providers {
        let namespace = provider.namespace.as_str();
        if !SUPPORTED_NAMESPACES.contains(&namespace) {
            return Err(invalid(format!(
                "unsupported provider namespace {namespace:?}; expected one of {}",
                SUPPORTED_NAMESPACES.join(", ")
            )));
        }
        if !seen_namespaces.insert(namespace) {
            return Err(invalid(format!(
                "provider namespace {namespace:?} is listed more than once"
            )));
        }

        if provider.urls.is_empty() {
            return Err(invalid(format!(
                "provider {namespace:?} must list at least one URL"
            )));
        }
        let mut seen_urls = std::collections::BTreeSet::new();
        for url in &provider.urls {
            validate_provider_url(namespace, url)?;
            if !seen_urls.insert(url.trim_end_matches('/')) {
                return Err(invalid(format!(
                    "provider {namespace:?} lists the URL {url:?} more than once"
                )));
            }
        }

        validate_keys(namespace, &provider.keys)?;
    }
    Ok(())
}

fn validate_provider_url(namespace: &str, url: &str) -> Result<()> {
    if url.is_empty() {
        return Err(invalid(format!(
            "provider {namespace:?} contains an empty URL"
        )));
    }
    if url.trim() != url {
        return Err(invalid(format!(
            "provider {namespace:?} URL {url:?} must not have leading or trailing whitespace"
        )));
    }
    let parsed = Url::parse(url).map_err(|error| {
        invalid(format!(
            "provider {namespace:?} URL {url:?} is invalid: {error}"
        ))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(invalid(format!(
            "provider {namespace:?} URL {url:?} must use http or https"
        )));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(invalid(format!(
            "provider {namespace:?} URL {url:?} has no host"
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(invalid(format!(
            "provider {namespace:?} URL {url:?} must not contain credentials"
        )));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(invalid(format!(
            "provider {namespace:?} URL {url:?} must not contain a query or fragment"
        )));
    }
    let path = parsed.path().trim_end_matches('/');
    if path.ends_with("/latest.json") || path.ends_with("/v012") || path.contains("/v012/") {
        return Err(invalid(format!(
            "provider {namespace:?} URL {url:?} must be a provider root, \
             not a versioned manifest path (the client appends /v012/{namespace}/latest.json)"
        )));
    }
    Ok(())
}

fn validate_keys(namespace: &str, keys: &[String]) -> Result<()> {
    if keys.is_empty() {
        return Err(invalid(format!(
            "provider {namespace:?} must list at least one public key"
        )));
    }
    let mut seen = std::collections::BTreeSet::new();
    for key in keys {
        if key.trim().is_empty() {
            return Err(invalid(format!(
                "provider {namespace:?} contains an empty public key"
            )));
        }
        if !seen.insert(key.as_str()) {
            return Err(invalid(format!(
                "provider {namespace:?} lists the same public key more than once"
            )));
        }
    }
    Ok(())
}

fn invalid(message: String) -> Error {
    Error::new(ErrorCode::InvalidArgument, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> Result<Vec<Provider>> {
        parse_providers(json)
    }

    #[test]
    fn official_defaults_match_the_sdk_providers() {
        let providers = parse(
            r#"{
                "providers": [
                    { "namespace": "minecraft", "urls": ["https://compass.nodest.one"] }
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(providers, vec![Provider::minecraft()]);
        assert_eq!(OFFICIAL_MINISIGN_KEY, Provider::minecraft().keys[0]);

        let defaults = default_providers();
        assert_eq!(defaults, Provider::official());
        let namespaces: Vec<&str> = defaults.iter().map(|p| p.namespace.as_str()).collect();
        assert_eq!(namespaces, SUPPORTED_NAMESPACES);
        assert!(defaults.iter().all(|p| p.keys == [OFFICIAL_MINISIGN_KEY]));
    }

    #[test]
    fn multiple_namespaces_and_optional_fields_are_accepted() {
        let providers = parse(
            r#"{
                "providers": [
                    { "namespace": "minecraft", "urls": ["https://compass.nodest.one"] },
                    {
                        "namespace": "modloader_fabric",
                        "urls": ["https://compass.nodest.one", "https://mirror.example/api/"],
                        "allow_legacy_signatures": true
                    },
                    {
                        "namespace": "modloader_forge",
                        "urls": ["https://compass.nodest.one"],
                        "keys": ["RWSDsxUzF3dwx5sVM6sxlIE1S2HzTJtaOtEOSKQiX6ArWc7u3hcDcaTk"]
                    },
                    { "namespace": "modloader_neoforge", "urls": ["https://compass.nodest.one"] }
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(providers.len(), 4);
        assert_eq!(providers[0].namespace, "minecraft");
        assert!(!providers[0].allow_legacy_signatures);
        assert_eq!(providers[0].keys, [OFFICIAL_MINISIGN_KEY]);
        assert_eq!(providers[1].namespace, "modloader_fabric");
        assert_eq!(
            providers[1].urls,
            ["https://compass.nodest.one", "https://mirror.example/api/"]
        );
        assert!(providers[1].allow_legacy_signatures);
        assert_eq!(providers[1].keys, [OFFICIAL_MINISIGN_KEY]);
        assert_eq!(providers[2].namespace, "modloader_forge");
        assert_eq!(providers[3].namespace, "modloader_neoforge");
    }

    #[test]
    fn unsupported_namespaces_are_rejected_with_the_allowed_list() {
        let error =
            parse(r#"{"providers":[{"namespace":"modloader_quilt","urls":["https://x.test"]}]}"#)
                .unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidArgument);
        assert!(
            error.message.contains("modloader_quilt"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("modloader_neoforge"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("modloader_fabric"),
            "{}",
            error.message
        );
    }

    #[test]
    fn duplicate_namespaces_are_rejected() {
        let error = parse(
            r#"{
                "providers": [
                    { "namespace": "minecraft", "urls": ["https://a.test"] },
                    { "namespace": "minecraft", "urls": ["https://b.test"] }
                ]
            }"#,
        )
        .unwrap_err();
        assert!(
            error.message.contains("more than once"),
            "{}",
            error.message
        );
    }

    #[test]
    fn empty_provider_lists_and_url_lists_are_rejected() {
        assert!(parse(r#"{"providers":[]}"#).is_err());
        let error = parse(r#"{"providers":[{"namespace":"minecraft","urls":[]}]}"#).unwrap_err();
        assert!(
            error.message.contains("at least one URL"),
            "{}",
            error.message
        );
    }

    #[test]
    fn provider_urls_must_be_absolute_http_roots() {
        for (url, expected) in [
            ("not a url", "invalid"),
            ("ftp://mirror.example", "http or https"),
            ("https://user:pass@mirror.example", "credentials"),
            ("https://mirror.example/?x=1", "query or fragment"),
            ("https://mirror.example/#fragment", "query or fragment"),
            (
                "https://mirror.example/v012/minecraft/latest.json",
                "provider root",
            ),
            ("https://mirror.example/v012", "provider root"),
            (" https://mirror.example", "whitespace"),
            ("", "empty URL"),
        ] {
            let json = format!(r#"{{"providers":[{{"namespace":"minecraft","urls":["{url}"]}}]}}"#);
            let error = parse(&json).unwrap_err();
            assert!(
                error.message.contains(expected),
                "url {url:?}: expected {expected:?} in {:?}",
                error.message
            );
            assert_eq!(error.code, ErrorCode::InvalidArgument);
        }
    }

    #[test]
    fn provider_urls_accept_ports_paths_and_trailing_slashes() {
        let providers = parse(
            r#"{
                "providers": [
                    {
                        "namespace": "minecraft",
                        "urls": ["http://127.0.0.1:8080", "https://mirror.example/api/"]
                    }
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(
            providers[0].urls,
            ["http://127.0.0.1:8080", "https://mirror.example/api/"]
        );
    }

    #[test]
    fn duplicate_urls_are_rejected() {
        let error = parse(
            r#"{
                "providers": [
                    {
                        "namespace": "minecraft",
                        "urls": ["https://mirror.example", "https://mirror.example/"]
                    }
                ]
            }"#,
        )
        .unwrap_err();
        assert!(
            error.message.contains("more than once"),
            "{}",
            error.message
        );
    }

    #[test]
    fn explicit_keys_must_be_non_empty_and_unique() {
        let empty = parse(
            r#"{"providers":[{"namespace":"minecraft","urls":["https://x.test"],"keys":[]}]}"#,
        )
        .unwrap_err();
        assert!(empty.message.contains("public key"), "{}", empty.message);

        let blank = parse(
            r#"{"providers":[{"namespace":"minecraft","urls":["https://x.test"],"keys":[""]}]}"#,
        )
        .unwrap_err();
        assert!(
            blank.message.contains("empty public key"),
            "{}",
            blank.message
        );

        let duplicate = parse(
            r#"{"providers":[{"namespace":"minecraft","urls":["https://x.test"],"keys":["k","k"]}]}"#,
        )
        .unwrap_err();
        assert!(
            duplicate.message.contains("same public key"),
            "{}",
            duplicate.message
        );
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let error = parse(
            r#"{"providers":[{"namespace":"minecraft","urls":["https://x.test"],"minisign_keys":["k"]}]}"#,
        )
        .unwrap_err();
        assert!(
            error.message.contains("invalid provider config"),
            "{}",
            error.message
        );
    }

    #[test]
    fn load_file_reads_a_provider_list_and_reports_its_path() {
        let path =
            std::env::temp_dir().join(format!("nodestone-providers-{}.json", std::process::id()));
        std::fs::write(
            &path,
            r#"{"providers":[{"namespace":"modloader_neoforge","urls":["https://compass.nodest.one"]}]}"#,
        )
        .unwrap();
        let providers = load_file(&path).unwrap();
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].namespace, "modloader_neoforge");
        let _ = std::fs::remove_file(&path);

        let missing = path.with_extension("missing");
        let error = load_file(&missing).unwrap_err();
        assert!(
            error.message.contains("cannot read provider config"),
            "{}",
            error.message
        );
    }
}
