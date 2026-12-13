//! Auto-compact window candidates from Claude Code's own configuration.
//!
//! The status payload reports `used_percentage` against the auto-compact
//! window but not the window itself. These candidates follow Claude Code's
//! documented precedence (environment, then each settings file from managed
//! down to user, a per-model `modelSettings` entry before the top-level key
//! in the same file, then the 400K `auto` default for 1M models). The
//! `--autocompact` flag is invisible here. The context bar accepts a
//! candidate only when it agrees with the payload's percentage, so a stale or
//! misread setting never changes what is shown.

use serde_json::Value;
use std::env;
use std::path::{Path, PathBuf};

/// Claude Code raises any configured window below this to it.
const MIN_WINDOW: f64 = 100_000.0;
/// The `auto` window for current models with a native 1M context.
pub const AUTO_WINDOW: f64 = 400_000.0;
const WINDOW_ENV_VAR: &str = "CLAUDE_CODE_AUTO_COMPACT_WINDOW";

#[cfg(target_os = "macos")]
const MANAGED_SETTINGS: &str = "/Library/Application Support/ClaudeCode/managed-settings.json";
#[cfg(not(target_os = "macos"))]
const MANAGED_SETTINGS: &str = "/etc/claude-code/managed-settings.json";

/// Candidate windows, most authoritative first, ending with the `auto`
/// default. Unreadable or malformed files contribute nothing.
pub fn configured_windows(model_id: Option<&str>, project_dir: Option<&str>) -> Vec<f64> {
    let config_dir = env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|home| !home.is_empty())
                .map(|home| Path::new(&home).join(".claude"))
        });
    let mut files = vec![PathBuf::from(MANAGED_SETTINGS)];
    if let Some(project) = project_dir.filter(|dir| !dir.is_empty()) {
        let project = Path::new(project).join(".claude");
        files.push(project.join("settings.local.json"));
        files.push(project.join("settings.json"));
    }
    if let Some(dir) = config_dir {
        files.push(dir.join("settings.json"));
    }
    let settings = files
        .iter()
        .filter_map(|path| serde_json::from_slice::<Value>(&std::fs::read(path).ok()?).ok());
    candidates(env::var(WINDOW_ENV_VAR).ok().as_deref(), model_id, settings)
}

fn candidates(
    env_window: Option<&str>,
    model_id: Option<&str>,
    settings: impl Iterator<Item = Value>,
) -> Vec<f64> {
    let mut windows = Vec::new();
    windows.extend(env_window.and_then(parse_window));
    // `/autocompact` keys an entry by the model version; a `[1m]` alias
    // suffix is not part of it.
    let model_keys = model_id
        .map(|id| {
            let base = id.split('[').next().unwrap_or(id);
            if base == id { vec![id] } else { vec![id, base] }
        })
        .unwrap_or_default();
    for file in settings {
        let per_model = file.get("modelSettings").and_then(|models| {
            model_keys
                .iter()
                .find_map(|key| models.get(*key)?.get("autoCompactWindow"))
        });
        windows.extend(per_model.and_then(window_value));
        windows.extend(file.get("autoCompactWindow").and_then(window_value));
    }
    windows.push(AUTO_WINDOW);
    windows
}

fn window_value(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number
            .as_f64()
            .filter(|size| size.is_finite() && *size > 0.0)
            .map(|size| size.round().max(MIN_WINDOW)),
        Value::String(raw) => parse_window(raw),
        _ => None,
    }
}

/// A token count, or a number with a `k` or `M` suffix. Bare numbers are
/// tokens, so `200` reads as 200 tokens and is raised to the minimum, as
/// Claude Code does for the environment variable.
fn parse_window(raw: &str) -> Option<f64> {
    let raw = raw.trim().replace('_', "");
    let (digits, multiplier) = match raw.chars().last()? {
        'k' | 'K' => (&raw[..raw.len() - 1], 1_000.0),
        'm' | 'M' => (&raw[..raw.len() - 1], 1_000_000.0),
        _ => (raw.as_str(), 1.0),
    };
    let digits = digits.trim();
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    let size = digits.parse::<f64>().ok()? * multiplier;
    (size.is_finite() && size > 0.0).then(|| size.round().max(MIN_WINDOW))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn candidates_follow_claude_code_precedence() {
        let settings = [
            json!({ "autoCompactWindow": 300000 }),
            json!({
                "modelSettings": { "claude-opus-5-5": { "autoCompactWindow": 500000 } },
                "autoCompactWindow": 250000
            }),
            json!("not an object"),
        ];
        assert_eq!(
            candidates(
                Some("600k"),
                Some("claude-opus-5-5[1m]"),
                settings.into_iter()
            ),
            vec![600_000.0, 300_000.0, 500_000.0, 250_000.0, AUTO_WINDOW]
        );
        assert_eq!(
            candidates(None, None, std::iter::empty()),
            vec![AUTO_WINDOW]
        );
    }

    #[test]
    fn window_values_parse_like_claude_code() {
        assert_eq!(parse_window("200000"), Some(200_000.0));
        assert_eq!(parse_window("500k"), Some(500_000.0));
        assert_eq!(parse_window("1M"), Some(1_000_000.0));
        assert_eq!(parse_window("200"), Some(MIN_WINDOW));
        assert_eq!(parse_window("1_000_000"), Some(1_000_000.0));
        assert_eq!(parse_window("auto"), None);
        assert_eq!(parse_window(""), None);
        assert_eq!(parse_window("-5k"), None);
        assert_eq!(window_value(&json!(450000)), Some(450_000.0));
        assert_eq!(window_value(&json!(0)), None);
        assert_eq!(window_value(&json!(true)), None);
    }
}
