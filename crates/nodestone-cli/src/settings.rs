// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! `settings.json`: the daemon-owned preference document.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::cli::data_dir;
use crate::proto::{RpcError, SettingsDoc};

pub fn settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

/// Loads `settings.json`; a missing or empty file is the default document.
pub fn load_doc(path: &Path) -> std::result::Result<SettingsDoc, String> {
    if !path.exists() {
        return Ok(SettingsDoc::default());
    }
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if text.trim().is_empty() {
        return Ok(SettingsDoc::default());
    }
    serde_json::from_str(&text).map_err(|error| format!("cannot parse {}: {error}", path.display()))
}

/// Writes the document atomically (temp file + rename).
pub fn save_doc(path: &Path, doc: &SettingsDoc) -> std::result::Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let mut text = serde_json::to_string_pretty(doc)
        .map_err(|error| format!("cannot serialize settings: {error}"))?;
    text.push('\n');
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    std::fs::write(&tmp, &text)
        .map_err(|error| format!("cannot write {}: {error}", Path::new(&tmp).display()))?;
    std::fs::rename(&tmp, path)
        .map_err(|error| format!("cannot replace {}: {error}", path.display()))?;
    Ok(())
}

/// Deep-merges `patch` into `base`: objects merge by key, arrays and scalars
/// replace, `null` is rejected.
fn merge(base: &mut Value, patch: &Value) -> std::result::Result<(), RpcError> {
    match (base, patch) {
        (Value::Object(base), Value::Object(patch)) => {
            for (key, value) in patch {
                if value.is_null() {
                    return Err(RpcError::invalid_argument(format!(
                        "setting `{key}` cannot be null"
                    )));
                }
                match base.get_mut(key) {
                    Some(existing) if existing.is_object() => merge(existing, value)?,
                    _ => {
                        base.insert(key.clone(), value.clone());
                    }
                }
            }
            Ok(())
        }
        _ => Err(RpcError::invalid_argument(
            "settings patch must be a JSON object",
        )),
    }
}

/// Applies a partial settings document. Unknown keys and wrong types are
/// rejected; the result is validated as a whole [`SettingsDoc`].
pub fn apply_patch(doc: &SettingsDoc, patch: &Value) -> std::result::Result<SettingsDoc, RpcError> {
    let mut base = serde_json::to_value(doc)
        .map_err(|error| RpcError::internal(format!("serialize settings: {error}")))?;
    merge(&mut base, patch)?;
    let next: SettingsDoc = serde_json::from_value(base)
        .map_err(|error| RpcError::invalid_argument(format!("invalid settings: {error}")))?;
    validate(&next)?;
    Ok(next)
}

fn validate(doc: &SettingsDoc) -> std::result::Result<(), RpcError> {
    let upload = &doc.upload;
    if upload.rate_limit < 0 {
        return Err(RpcError::invalid_argument(
            "upload.rate_limit must not be negative",
        ));
    }
    if upload.daily_limit < 0 {
        return Err(RpcError::invalid_argument(
            "upload.daily_limit must not be negative",
        ));
    }
    let network = &doc.network;
    if !(0..=i32::MAX as i64).contains(&network.download_rate_limit) {
        return Err(RpcError::invalid_argument(
            "network.download_rate_limit must be within 0..=2147483647",
        ));
    }
    if network.max_web_seed_connections < 0 {
        return Err(RpcError::invalid_argument(
            "network.max_web_seed_connections must not be negative",
        ));
    }
    if network.max_parallel_torrents < 0 {
        return Err(RpcError::invalid_argument(
            "network.max_parallel_torrents must not be negative",
        ));
    }
    let auto_seed = &doc.auto_seed;
    for (name, preset) in &auto_seed.presets {
        if name.trim().is_empty() {
            return Err(RpcError::invalid_argument(
                "auto_seed preset names must not be empty",
            ));
        }
        if !crate::providers::SUPPORTED_NAMESPACES.contains(&preset.namespace.as_str()) {
            return Err(RpcError::invalid_argument(format!(
                "auto_seed preset `{name}` names unsupported namespace `{}` (expected one of: {})",
                preset.namespace,
                crate::providers::SUPPORTED_NAMESPACES.join(", ")
            )));
        }
        if preset.max_total_bytes < 0 {
            return Err(RpcError::invalid_argument(format!(
                "auto_seed preset `{name}`: max_total_bytes must not be negative"
            )));
        }
    }
    for active in &auto_seed.active {
        if !auto_seed.presets.contains_key(active) {
            return Err(RpcError::invalid_argument(format!(
                "auto_seed.active names unknown preset `{active}`"
            )));
        }
    }
    Ok(())
}

/// Toggles persistent logging without requiring the daemon to run: when a
/// daemon answers it goes through `settings.patch` (so its in-memory copy
/// follows), otherwise the file is edited directly and the next daemon reads
/// it at startup.
pub fn set_logging_pref(cli: &crate::cli::Cli, enabled: bool) -> nodestone_core::Result<PathBuf> {
    let path = settings_path();
    if let Some(daemon) = crate::dclient::connect_existing(cli)? {
        daemon.rpc(
            "settings.patch",
            serde_json::json!({"logging": {"enabled": enabled}}),
        )?;
        return Ok(path);
    }
    let mut doc = load_doc(&path).map_err(nodestone_core::Error::local)?;
    doc.logging.enabled = enabled;
    save_doc(&path, &doc).map_err(nodestone_core::Error::local)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn patch_merges_and_validates() {
        let doc = SettingsDoc::default();
        let next = apply_patch(&doc, &json!({"logging": {"enabled": true}})).expect("patch");
        assert!(next.logging.enabled);
        assert_eq!(next.network.max_web_seed_connections, 64);
        let next = apply_patch(
            &next,
            &json!({"auto_seed": {"presets": {"default": {"max_total_bytes": 1000}}, "active": ["default"]}}),
        )
        .expect("preset patch");
        assert_eq!(next.auto_seed.presets["default"].max_total_bytes, 1000);
        assert_eq!(next.auto_seed.presets["default"].namespace, "minecraft");
        assert_eq!(next.auto_seed.active, vec!["default".to_string()]);
    }

    #[test]
    fn patch_rejects_unknown_keys_and_bad_values() {
        let doc = SettingsDoc::default();
        assert!(apply_patch(&doc, &json!({"network": {"bogus": 1}})).is_err());
        assert!(apply_patch(&doc, &json!({"upload": {"rate_limit": -1}})).is_err());
        assert!(apply_patch(&doc, &json!({"auto_seed": {"active": ["missing"]}})).is_err());
        assert!(apply_patch(
            &doc,
            &json!({"auto_seed": {"presets": {"x": {"namespace": "modloader_quilt"}}}})
        )
        .is_err());
        assert!(apply_patch(&doc, &json!({"logging": {"enabled": null}})).is_err());
    }

    #[test]
    fn doc_round_trips_through_disk() {
        let dir = std::env::temp_dir().join(format!("nodestone-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("settings.json");
        let mut doc = SettingsDoc::default();
        doc.logging.enabled = true;
        doc.upload.rate_limit = 2048;
        save_doc(&path, &doc).expect("save");
        assert_eq!(load_doc(&path).expect("load"), doc);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
