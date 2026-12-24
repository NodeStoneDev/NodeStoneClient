// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! Which HTTP sources a measurement may use, and how a file maps onto them.
//!
//! A Nodestone torrent names, for every file, its origin host and path in the
//! BitTorrent v2 file tree (`<host>/<path/elements>`), plus `ns-schemes` in the
//! info dictionary, which says which schemes to use for the origin URLs.
//!
//! NCP v0.12 moved the mirror table out of the torrent and into the signed
//! manifest (`web_seed_mirrors`, keyed by origin host). [`SourceMap`] carries
//! the tables the SDK obtained from verified provider manifests as
//! [`WebSeedMirrorSource`] values and turns a file's origin URL into the same
//! official-plus-mirror candidate list the engine uses. The legacy
//! `info["ns-mirrors"]` field is not read: v0.12 packers do not write it.

use nodestone_core::protocol::mirrors::WebSeedMirrorSource;
use nodestone_core::protocol::url::encode_path_segment;
use serde::{Deserialize, Serialize};

use crate::bencode::{self, Value};
use crate::error::{Error, Result};

/// Which of a torrent's HTTP sources may be used.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum SourceFilter {
    /// Origin and mirrors compete. What a normal download does.
    #[default]
    Both,
    /// Only the manifest's mirror mounts; origin hosts are never contacted.
    MirrorOnly,
    /// Only origin hosts; mirror mounts are never contacted.
    OriginOnly,
}

impl SourceFilter {
    /// Every filter, in the order the matrix runs them.
    pub const ALL: [SourceFilter; 3] = [
        SourceFilter::OriginOnly,
        SourceFilter::MirrorOnly,
        SourceFilter::Both,
    ];

    /// The label used in reports and by `--sources`.
    pub fn label(self) -> &'static str {
        match self {
            SourceFilter::Both => "both",
            SourceFilter::MirrorOnly => "mirror",
            SourceFilter::OriginOnly => "origin",
        }
    }

    /// Parses a label, accepting a few obvious spellings.
    pub fn parse(text: &str) -> Result<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "both" | "all" => Ok(SourceFilter::Both),
            "mirror" | "mirrors" | "bmclapi" => Ok(SourceFilter::MirrorOnly),
            "origin" | "mojang" => Ok(SourceFilter::OriginOnly),
            other => Err(Error::Usage(format!(
                "unknown source filter {other:?}; expected origin, mirror or both"
            ))),
        }
    }
}

impl std::fmt::Display for SourceFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// How each origin URL in a torrent is served.
#[derive(Debug, Clone, Default)]
pub struct SourceMap {
    /// Schemes the torrent says to use, e.g. `https`.
    pub schemes: Vec<String>,
    /// Mirror tables from verified provider manifests, in provider order.
    pub mirror_sources: Vec<WebSeedMirrorSource>,
}

impl SourceMap {
    /// Reads `ns-schemes` out of a `.torrent` file.
    ///
    /// Mirror tables do not come from the torrent: attach them with
    /// [`SourceMap::with_mirror_sources`] from the SDK's verified manifests.
    pub fn from_torrent_file(path: &std::path::Path) -> Result<Self> {
        let data = std::fs::read(path).map_err(|e| Error::io(path.display(), e))?;
        Self::from_torrent_bytes(&data)
    }

    /// Reads `ns-schemes` out of `.torrent` file contents.
    pub fn from_torrent_bytes(data: &[u8]) -> Result<Self> {
        let root = bencode::decode(data)?;
        let info = root
            .get("info")
            .ok_or_else(|| Error::Data("torrent has no info dictionary".into()))?;

        // Same normalization as the SDK's torrent parser: ASCII trim and
        // lowercase, drop trailing ':' or '/', accept only http, everything
        // else (including an absent or empty list) falls back to https.
        let mut schemes: Vec<String> = Vec::new();
        if let Some(items) = info.get("ns-schemes").and_then(Value::as_list) {
            for item in items.iter().filter_map(Value::as_str) {
                let lowered = item
                    .trim_matches(|c: char| {
                        matches!(c, ' ' | '\t' | '\r' | '\n' | '\u{000b}' | '\u{000c}')
                    })
                    .to_ascii_lowercase();
                let normalized = if lowered.trim_end_matches([':', '/']) == "http" {
                    "http"
                } else {
                    "https"
                };
                if !schemes.iter().any(|scheme| scheme == normalized) {
                    schemes.push(normalized.to_string());
                }
            }
        }
        if schemes.is_empty() {
            schemes.push("https".to_string());
        }

        Ok(SourceMap {
            schemes,
            mirror_sources: Vec::new(),
        })
    }

    /// Attaches the verified-manifest mirror tables used for candidate URLs.
    pub fn with_mirror_sources(mut self, mirror_sources: Vec<WebSeedMirrorSource>) -> Self {
        self.mirror_sources = mirror_sources;
        self
    }

    /// The schemes to build origin URLs with, falling back to `https`.
    pub fn effective_schemes(&self) -> Vec<String> {
        if self.schemes.is_empty() {
            vec!["https".to_string()]
        } else {
            self.schemes.clone()
        }
    }

    /// Every origin URL for a torrent-relative path such as
    /// `resources.download.minecraft.net/ab/abcdef`.
    ///
    /// Returns one entry per configured scheme.
    pub fn origin_urls(&self, rel_path: &str) -> Vec<String> {
        let Some((host, rest)) = split_rel_path(rel_path) else {
            return Vec::new();
        };
        let host = host
            .trim_matches(|c: char| matches!(c, ' ' | '\t' | '\r' | '\n' | '\u{000b}' | '\u{000c}'))
            .to_ascii_lowercase();
        // File-tree segments are raw decoded text; the HTTP origin path, like
        // the mirror `subpath` NCP §3.5 matches, is NCP-URL re-encoded.
        let subpath = rest
            .split('/')
            .map(|segment| encode_path_segment(segment.as_bytes()))
            .collect::<Vec<_>>()
            .join("/");
        self.effective_schemes()
            .into_iter()
            .map(|scheme| format!("{scheme}://{host}/{subpath}"))
            .collect()
    }

    /// Every mirror URL for a torrent-relative path, or an empty vector when
    /// no verified manifest mirror covers that host.
    ///
    /// Candidates are derived from the primary origin URL per NCP §3.5: the
    /// SDK matches the origin host and normalized subpath against the
    /// verified `web_seed_mirrors` mounts, expands `${PROVIDER_URL}`,
    /// `${NAMESPACE}` and `${REVISION}` against the manifest that supplied
    /// the table, and drops invalid mirror bases.
    pub fn mirror_urls(&self, rel_path: &str) -> Vec<String> {
        let origins = self.origin_urls(rel_path);
        let Some(origin) = origins.first() else {
            return Vec::new();
        };
        let mut urls = Vec::new();
        for source in &self.mirror_sources {
            for url in source.candidates(origin, None) {
                if !origins.contains(&url) && !urls.contains(&url) {
                    urls.push(url);
                }
            }
        }
        urls
    }

    /// Official URL(s) followed by every mirror URL for `rel_path`.
    pub fn candidate_urls(&self, rel_path: &str) -> Vec<String> {
        let mut all = self.origin_urls(rel_path);
        for url in self.mirror_urls(rel_path) {
            if !all.contains(&url) {
                all.push(url);
            }
        }
        all
    }

    /// The URLs a worker is allowed to try for `rel_path` under `filter`.
    ///
    /// Order matters: the first entry is what the plain downloader tries
    /// first, and later entries are fallbacks.
    pub fn urls_for(&self, rel_path: &str, filter: SourceFilter) -> Vec<String> {
        let origins = self.origin_urls(rel_path);
        let mirrors = self.mirror_urls(rel_path);
        match filter {
            SourceFilter::OriginOnly => origins,
            SourceFilter::MirrorOnly => mirrors,
            SourceFilter::Both => {
                let mut all = origins;
                for url in mirrors {
                    if !all.contains(&url) {
                        all.push(url);
                    }
                }
                all
            }
        }
    }

    /// True when the filter leaves this path with no reachable URL at all,
    /// which happens for hosts no mirror covers under [`SourceFilter::MirrorOnly`].
    pub fn is_uncovered(&self, rel_path: &str, filter: SourceFilter) -> bool {
        self.urls_for(rel_path, filter).is_empty()
    }
}

fn split_rel_path(rel_path: &str) -> Option<(&str, &str)> {
    let trimmed = rel_path.trim_start_matches('/');
    let (host, rest) = trimmed.split_once('/')?;
    if host.is_empty() || rest.is_empty() {
        return None;
    }
    Some((host, rest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nodestone_core::protocol::mirrors::{UrlVars, WebSeedMirrors};
    use serde_json::json;

    fn mirror_source(
        provider: &str,
        namespace: &str,
        revision: i64,
        table: serde_json::Value,
    ) -> WebSeedMirrorSource {
        WebSeedMirrorSource {
            namespace: namespace.to_string(),
            vars: UrlVars::new(provider, namespace, revision),
            mirrors: WebSeedMirrors::parse(Some(&table)),
        }
    }

    fn map() -> SourceMap {
        SourceMap {
            schemes: vec!["https".to_string()],
            mirror_sources: vec![mirror_source(
                "https://compass.nodest.one",
                "minecraft",
                7,
                json!({
                    "libraries.minecraft.net": [
                        { "to": ["https://bmclapi2.bangbang93.com/maven"] }
                    ]
                }),
            )],
        }
    }

    #[test]
    fn origin_url_keeps_host_and_path() {
        let urls = map().origin_urls("libraries.minecraft.net/com/mojang/a.jar");
        assert_eq!(urls, ["https://libraries.minecraft.net/com/mojang/a.jar"]);
    }

    #[test]
    fn origin_urls_follow_ns_schemes() {
        let torrent = b"d4:infod10:ns-schemesl7:http://e10:ns-mirrorsd9:localhostl8:http://meeee";
        let m = SourceMap::from_torrent_bytes(torrent).unwrap();
        assert_eq!(m.effective_schemes(), ["http"]);
        assert_eq!(m.origin_urls("localhost/a.bin"), ["http://localhost/a.bin"]);
        assert!(m.mirror_sources.is_empty());
    }

    #[test]
    fn ns_schemes_are_normalized_like_the_sdk() {
        // "HTTP://" normalizes to http; an unknown scheme falls back to https;
        // a repeated https is kept once; order follows the list.
        let torrent = b"d4:infod10:ns-schemesl7:HTTP://3:ftp5:httpseee";
        let m = SourceMap::from_torrent_bytes(torrent).unwrap();
        assert_eq!(m.effective_schemes(), ["http", "https"]);
        assert_eq!(
            m.origin_urls("localhost/a.bin"),
            ["http://localhost/a.bin", "https://localhost/a.bin"]
        );

        // A non-list ns-schemes is ignored, exactly like an absent one.
        let torrent = b"d4:infod10:ns-schemes4:httpee";
        let m = SourceMap::from_torrent_bytes(torrent).unwrap();
        assert_eq!(m.effective_schemes(), ["https"]);
    }

    #[test]
    fn origin_urls_encode_file_tree_segments() {
        let m = map();
        // The file tree stores decoded segments; the origin URL must carry the
        // NCP-URL spelling, and the host is trimmed and lowercased.
        assert_eq!(
            m.origin_urls(" Libraries.Minecraft.Net /a b/c#d/100%!/x*y.jar"),
            ["https://libraries.minecraft.net/a%20b/c%23d/100%25!/x*y.jar"]
        );
    }

    #[test]
    fn origin_urls_match_the_sdk_torrent_parser() {
        // A one-file v2 torrent with a space, a '#' and a literal '%'-free
        // segment. The SDK parser builds this file's `orig_urls` from the same
        // file tree and ns-schemes; our SourceMap must agree byte for byte.
        let mut torrent = Vec::new();
        torrent.extend_from_slice(
            b"d4:infod9:file treed23:libraries.minecraft.netd3:a bd7:c#d.jard0:d6:lengthi4e11:pieces root32:",
        );
        torrent.extend_from_slice(&[b'x'; 32]);
        torrent.extend_from_slice(
            b"eeeee12:meta versioni2e4:name1:x10:ns-schemesl4:httpe12:piece lengthi16384eee",
        );

        let parsed = nodestone_core::protocol::torrent::parse_torrent(&torrent).unwrap();
        let file = parsed.files.iter().find(|f| !f.pad_file).unwrap();
        let m = SourceMap::from_torrent_bytes(&torrent).unwrap();
        assert_eq!(m.effective_schemes(), ["http"]);
        assert_eq!(m.origin_urls(&file.rel_path), file.orig_urls);
        assert_eq!(
            file.orig_urls,
            ["http://libraries.minecraft.net/a%20b/c%23d.jar"]
        );
    }

    #[test]
    fn mirror_mounts_match_the_encoded_subpath() {
        let m = SourceMap {
            schemes: vec!["https".to_string()],
            mirror_sources: vec![mirror_source(
                "https://compass.nodest.one",
                "minecraft",
                7,
                json!({
                    "libraries.minecraft.net": [
                        { "from": "a%20b/", "to": ["https://mirror.example/maven"] }
                    ]
                }),
            )],
        };
        assert_eq!(
            m.mirror_urls("libraries.minecraft.net/a b/c#d.jar"),
            ["https://mirror.example/maven/c%23d.jar"]
        );
    }

    #[test]
    fn legacy_ns_mirrors_are_not_consulted() {
        // The v0.11-style info["ns-mirrors"] map must not produce mirror URLs:
        // v0.12 mirrors come only from verified manifest web_seed_mirrors.
        let torrent = b"d4:infod10:ns-schemesl7:http://e10:ns-mirrorsd9:localhostl8:http://meeee";
        let m = SourceMap::from_torrent_bytes(torrent).unwrap();
        assert!(m.mirror_urls("localhost/a.bin").is_empty());
        assert_eq!(
            m.urls_for("localhost/a.bin", SourceFilter::Both),
            ["http://localhost/a.bin"]
        );
        assert!(m.is_uncovered("localhost/a.bin", SourceFilter::MirrorOnly));
    }

    #[test]
    fn torrent_without_schemes_defaults_to_https() {
        let torrent = b"d4:infod4:name1:aee";
        let m = SourceMap::from_torrent_bytes(torrent).unwrap();
        assert_eq!(m.effective_schemes(), ["https"]);
        assert_eq!(m.origin_urls("host/a"), ["https://host/a"]);
    }

    #[test]
    fn manifest_mount_expands_for_the_origin_url() {
        let source = mirror_source(
            "https://compass.nodest.one",
            "minecraft",
            7,
            json!({
                "libraries.minecraft.net": [
                    {
                        "from": "com/mojang/",
                        "to": ["${PROVIDER_URL}/maven/${NAMESPACE}/${REVISION}"]
                    }
                ]
            }),
        );
        let m = SourceMap {
            schemes: vec!["https".to_string()],
            mirror_sources: vec![source],
        };
        assert_eq!(
            m.mirror_urls("libraries.minecraft.net/com/mojang/a.jar"),
            ["https://compass.nodest.one/maven/minecraft/7/a.jar"]
        );
        assert!(m
            .mirror_urls("libraries.minecraft.net/other/a.jar")
            .is_empty());
    }

    #[test]
    fn mirror_url_uses_the_mount() {
        let urls = map().mirror_urls("libraries.minecraft.net/com/mojang/a.jar");
        assert_eq!(
            urls,
            ["https://bmclapi2.bangbang93.com/maven/com/mojang/a.jar"]
        );
    }

    #[test]
    fn mirror_only_yields_nothing_for_an_unmirrored_host() {
        let m = map();
        let path = "piston-data.mojang.com/v1/objects/abc/server.jar";
        assert!(m.urls_for(path, SourceFilter::MirrorOnly).is_empty());
        assert!(m.is_uncovered(path, SourceFilter::MirrorOnly));
        assert_eq!(m.urls_for(path, SourceFilter::OriginOnly).len(), 1);
        assert_eq!(m.urls_for(path, SourceFilter::Both).len(), 1);
        assert_eq!(m.urls_for(path, SourceFilter::Both), m.candidate_urls(path));
    }

    #[test]
    fn both_lists_origin_first_then_mirrors() {
        let urls = map().urls_for("libraries.minecraft.net/a.jar", SourceFilter::Both);
        assert_eq!(
            urls,
            [
                "https://libraries.minecraft.net/a.jar",
                "https://bmclapi2.bangbang93.com/maven/a.jar"
            ]
        );
        assert_eq!(map().candidate_urls("libraries.minecraft.net/a.jar"), urls);
    }

    #[test]
    fn invalid_or_missing_host_mounts_never_fall_back_to_legacy_mirrors() {
        let m = SourceMap {
            schemes: vec!["https".to_string()],
            mirror_sources: vec![mirror_source(
                "https://compass.nodest.one",
                "minecraft",
                1,
                json!({ "libraries.minecraft.net": "not-a-list" }),
            )],
        };
        assert!(m.mirror_urls("libraries.minecraft.net/a.jar").is_empty());
        assert!(m.is_uncovered("libraries.minecraft.net/a.jar", SourceFilter::MirrorOnly));
    }

    #[test]
    fn multiple_manifest_tables_are_unioned_and_deduplicated() {
        let m = SourceMap {
            schemes: vec!["https".to_string()],
            mirror_sources: vec![
                mirror_source(
                    "https://compass.nodest.one",
                    "minecraft",
                    1,
                    json!({
                        "libraries.minecraft.net": [
                            { "to": ["https://bmclapi2.bangbang93.com/maven"] }
                        ]
                    }),
                ),
                mirror_source(
                    "https://compass.nodest.one",
                    "modloader_fabric",
                    1,
                    json!({
                        "libraries.minecraft.net": [
                            {
                                "to": [
                                    "https://bmclapi2.bangbang93.com/maven",
                                    "https://mirror.example/maven"
                                ]
                            }
                        ]
                    }),
                ),
            ],
        };
        assert_eq!(
            m.mirror_urls("libraries.minecraft.net/a.jar"),
            [
                "https://bmclapi2.bangbang93.com/maven/a.jar",
                "https://mirror.example/maven/a.jar"
            ]
        );
    }

    #[test]
    fn relative_paths_without_a_slash_are_ignored() {
        assert!(map().origin_urls("justahost").is_empty());
        assert!(map().origin_urls("/host").is_empty());
    }

    #[test]
    fn filter_labels_round_trip() {
        for f in SourceFilter::ALL {
            assert_eq!(SourceFilter::parse(f.label()).unwrap(), f);
        }
        assert_eq!(
            SourceFilter::parse("bmclapi").unwrap(),
            SourceFilter::MirrorOnly
        );
        assert_eq!(
            SourceFilter::parse("mojang").unwrap(),
            SourceFilter::OriginOnly
        );
        assert!(SourceFilter::parse("nope").is_err());
    }
}
