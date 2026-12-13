use crate::config::WidgetItem;
use crate::context::TranscriptTotals;
use crate::git::GitResolver;
use crate::render::RenderError;
use crate::status::StatusInput;
use regex::Regex;
use std::env;
use std::path::Path;
use std::sync::LazyLock;
use unicode_segmentation::UnicodeSegmentation;

static MODEL_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*\(.*\)$").expect("valid model suffix regex"));

/// Per-render state shared by the widgets of one status line.
pub struct WidgetState {
    pub git: GitResolver,
    totals: Option<TranscriptTotals>,
    auto_compact: Option<Vec<f64>>,
    now_ms: f64,
}

impl WidgetState {
    pub fn new(git: GitResolver, now_ms: f64) -> Self {
        Self {
            git,
            totals: None,
            auto_compact: None,
            now_ms,
        }
    }

    /// Claude Code's configured auto-compact windows, read once per render.
    fn auto_compact_windows(&mut self, status: &StatusInput) -> Vec<f64> {
        self.auto_compact
            .get_or_insert_with(|| {
                crate::autocompact::configured_windows(status.model_id(), status.project_dir())
            })
            .clone()
    }

    /// ccstatusline's transcript analysis, scanned once per render. `None`
    /// when the payload names no transcript, as the reference has no
    /// analysis then.
    fn transcript_totals(
        &mut self,
        status: &StatusInput,
    ) -> Result<Option<TranscriptTotals>, RenderError> {
        let Some(path) = status.transcript_path().filter(|path| !path.is_empty()) else {
            return Ok(None);
        };
        if self.totals.is_none() {
            self.totals = Some(
                crate::context::transcript_totals(Path::new(path))
                    .map_err(|error| RenderError::NeedsFallback(error.to_string()))?,
            );
        }
        Ok(self.totals)
    }
}

pub fn render(
    item: &WidgetItem,
    status: &StatusInput,
    state: &mut WidgetState,
) -> Result<Option<String>, RenderError> {
    let git = &mut state.git;
    match item.kind.as_str() {
        "vim-mode" => render_vim_mode(item, status),
        "context-bar" => {
            render_context_bar(item, status, &mut || state.auto_compact_windows(status))
        }
        "model" => Ok(render_model(item, status)),
        "thinking-effort" => Ok(Some(render_thinking_effort(item, status))),
        "current-working-dir" => render_cwd(item, status),
        "git-branch" => Ok(Some(render_git_branch(item, status, git))),
        "session-cost" => render_session_cost(item, status),
        "cache-hit-rate" => render_cache_hit_rate(item, status, state),
        "compaction-counter" => {
            let count = state
                .transcript_totals(status)?
                .map_or(0, |totals| totals.compactions);
            Ok(Some(format!("\u{21bb} {count}")))
        }
        "session-usage" => Ok(render_usage(item, status, UsageKind::Session, state.now_ms)),
        "weekly-usage" => Ok(render_usage(item, status, UsageKind::Weekly, state.now_ms)),
        "custom-command"
            if item.command_path.as_deref() == Some(crate::git::GIT_SUMMARY_COMMAND) =>
        {
            Ok(Some(render_git_summary(status, git)))
        }
        kind => Err(RenderError::NeedsFallback(format!(
            "widget `{kind}` passed capability validation unexpectedly"
        ))),
    }
}

fn render_vim_mode(item: &WidgetItem, status: &StatusInput) -> Result<Option<String>, RenderError> {
    let Some(mode) = status.vim_mode() else {
        return Ok(None);
    };
    let format = item
        .metadata
        .get("format")
        .map(String::as_str)
        .unwrap_or("icon-dash-letter");
    let icon = if item.metadata.get("nerdFont").map(String::as_str) == Some("true") {
        "\u{e62b}"
    } else {
        "v"
    };
    if matches!(format, "letter" | "icon-letter" | "icon-dash-letter")
        && mode
            .chars()
            .next()
            .is_some_and(|character| character as u32 > 0xffff)
    {
        return Err(RenderError::NeedsFallback(
            "Vim letter format begins with a non-BMP UTF-16 character".into(),
        ));
    }
    let letter = match mode {
        "NORMAL" => "N".to_string(),
        "INSERT" => "I".to_string(),
        _ => match mode.chars().next() {
            None => String::new(),
            // JavaScript mode[0] returns a lone UTF-16 surrogate here; Bun's
            // stdout encoding replaces it with U+FFFD.
            Some(character) if character as u32 > 0xffff => "�".to_string(),
            Some(character) => character.to_string(),
        },
    };
    Ok(Some(match format {
        "icon-dash-letter" => format!("{icon}-{letter}"),
        "icon-letter" => format!("{icon} {letter}"),
        "icon" => icon.to_string(),
        "letter" => letter,
        "word" => mode.to_string(),
        _ => unreachable!("config validator rejects unknown Vim formats"),
    }))
}

fn render_context_bar(
    item: &WidgetItem,
    status: &StatusInput,
    configured: &mut dyn FnMut() -> Vec<f64>,
) -> Result<Option<String>, RenderError> {
    let metrics = status.context_window_metrics();
    let transcript_path = status
        .transcript_path()
        .filter(|path| !path.is_empty())
        .map(Path::new);
    let used = match (metrics.context_length_tokens, transcript_path) {
        (Some(used), _) => Some(used),
        (None, Some(path)) => Some(
            crate::context::transcript_context_length(path)
                .map_err(|error| RenderError::NeedsFallback(error.to_string()))?,
        ),
        (None, None) => None,
    };
    // ccstatusline 2.2.34 getContextConfig: the environment override, then the
    // live window size, then the model identifier and fallback chain.
    let window_override = crate::context::context_window_override()
        .map_err(|error| RenderError::NeedsFallback(error.to_string()))?;
    let full_window = window_override
        .or(metrics.window_size)
        .unwrap_or_else(|| crate::context::model_context_window_size(status));
    // Deliberate divergence: measure against the auto-compact window Claude
    // Code reports through used_percentage, unless the window is overridden.
    let (used, total) = match window_override
        .is_none()
        .then(|| auto_compact_window(status, metrics.total_input_tokens, full_window, configured))
        .flatten()
    {
        Some((tokens, window)) => (Some(tokens), window),
        None => (used, full_window),
    };
    let Some(used) = used else {
        return Ok(None);
    };
    if total <= 0.0 {
        return Ok(None);
    }
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    if used.fract() != 0.0
        || total.fract() != 0.0
        || used > MAX_SAFE_INTEGER
        || total > MAX_SAFE_INTEGER
    {
        return Err(RenderError::NeedsFallback(
            "context-bar has fractional or unsafe-integer token metrics".into(),
        ));
    }

    let percent = (used / total * 100.0).clamp(0.0, 100.0);
    let numbers = format!(
        "{}/{} ({}%)",
        format_tokens(used, 0),
        format_tokens(total, 0),
        javascript_to_fixed(percent, 0)
    );
    let display = match item.metadata.get("display").map(String::as_str) {
        Some("slider") => format!("{} {numbers}", slider_bar(percent, None)),
        Some("slider-only") => slider_bar(percent, None),
        mode => format!(
            "{} {numbers}",
            progress_bar(mode.unwrap_or("progress-short"), percent, None)
        ),
    };
    Ok(Some(labeled(item, "Context: ", &display)))
}

/// ccstatusline formatRawOrLabeledValue: the raw value, or the item's
/// `metadata.label` override (empty means none) or default label before it.
fn labeled(item: &WidgetItem, default_label: &str, value: &str) -> String {
    if item.raw_value.unwrap_or(false) {
        return value.to_string();
    }
    let label = item
        .metadata
        .get("label")
        .map_or(default_label, String::as_str);
    format!("{label}{value}")
}

/// ccstatusline makeSliderBar at its default width of ten cells.
fn slider_bar(percent: f64, cursor_percent: Option<f64>) -> String {
    glyph_bar(percent, 10, '\u{2593}', '\u{2591}', cursor_percent)
}

/// ccstatusline's progress bars (makeProgressBar and makeSliderBar): Math.round
/// filled cells, and a `│` cursor at the floored position, kept inside the bar.
fn glyph_bar(
    percent: f64,
    width: usize,
    filled_glyph: char,
    empty_glyph: char,
    cursor_percent: Option<f64>,
) -> String {
    let filled = js_round(percent.clamp(0.0, 100.0) / 100.0 * width as f64) as usize;
    let cursor = cursor_percent.map(|cursor| {
        ((cursor.clamp(0.0, 100.0) / 100.0 * width as f64).floor() as usize).min(width - 1)
    });
    (0..width)
        .map(|index| {
            if Some(index) == cursor {
                '\u{2502}'
            } else if index < filled {
                filled_glyph
            } else {
                empty_glyph
            }
        })
        .collect()
}

/// ccstatusline renderUsageProgressBar and the context bar's block modes:
/// `progress` is 32 cells, `progress-short` and `line` 16; block modes are
/// bracketed, the thin line is not.
fn progress_bar(mode: &str, percent: f64, cursor_percent: Option<f64>) -> String {
    let width = if mode == "progress" { 32 } else { 16 };
    if mode == "line" {
        glyph_bar(percent, width, '\u{2501}', '\u{2500}', cursor_percent)
    } else {
        format!(
            "[{}]",
            glyph_bar(percent, width, '\u{2588}', '\u{2591}', cursor_percent)
        )
    }
}

fn render_session_cost(
    item: &WidgetItem,
    status: &StatusInput,
) -> Result<Option<String>, RenderError> {
    let Some(cost) = status.total_cost_usd() else {
        return Ok(None);
    };
    if cost < 0.0 {
        return Err(RenderError::NeedsFallback(
            "session-cost is negative".into(),
        ));
    }
    Ok(Some(labeled(
        item,
        "Cost: ",
        &format!("${}", javascript_to_fixed(cost, 2)),
    )))
}

fn render_cache_hit_rate(
    item: &WidgetItem,
    status: &StatusInput,
    state: &mut WidgetState,
) -> Result<Option<String>, RenderError> {
    // Session scope reads cumulative transcript totals; turn scope reads the
    // live payload. Either is absent when its source is.
    let tokens = if item.metadata.get("cacheScopeSession").map(String::as_str) == Some("true") {
        state
            .transcript_totals(status)?
            .map(|totals| (totals.cache_read, totals.cache_creation))
    } else {
        status
            .turn_cache_tokens()
            .map(|(read, creation, _)| (read, creation))
    };
    let value = match tokens {
        None => "n/a".to_string(),
        Some((read, creation)) if read + creation > 0.0 => {
            format!(
                "{}%",
                javascript_to_fixed(read / (read + creation) * 100.0, 1)
            )
        }
        Some(_) => "0.0%".to_string(),
    };
    Ok(Some(labeled(item, "Cache Hit: ", &value)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UsageKind {
    Session,
    Weekly,
}

impl UsageKind {
    fn bucket(self) -> &'static str {
        match self {
            Self::Session => "five_hour",
            Self::Weekly => "seven_day",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Session => "5h: ",
            Self::Weekly => "Weekly: ",
        }
    }

    fn window_ms(self) -> f64 {
        match self {
            Self::Session => 5.0 * 60.0 * 60.0 * 1000.0,
            Self::Weekly => 7.0 * 24.0 * 60.0 * 60.0 * 1000.0,
        }
    }
}

/// Session and weekly usage from the status payload's `rate_limits` alone.
///
/// Deliberate divergence: ccstatusline also asks Anthropic's usage API when
/// the payload lacks the bucket or the session has been idle for three
/// minutes. The native renderer never makes that request; it shows what the
/// payload holds, and nothing when the bucket is missing.
fn render_usage(
    item: &WidgetItem,
    status: &StatusInput,
    kind: UsageKind,
    now_ms: f64,
) -> Option<String> {
    let (used, resets_at) = status.rate_limit(kind.bucket());
    // Deliberate divergence: with no payload bucket (a new session before its
    // first response, or an account without rate limits) the reference asks
    // the usage API. Natively the widget keeps its shape with an empty bar and
    // `--%`, unless the TUI's "hide when usage data is unavailable" is set.
    if used.is_none() && hides_state(item, "no-data") {
        return None;
    }
    let inverted = item.metadata.get("invert").map(String::as_str) == Some("true");
    let (rendered, percent_text) = match used {
        Some(used) => {
            let percent = used.clamp(0.0, 100.0);
            let rendered = if inverted { 100.0 - percent } else { percent };
            (rendered, format!("{}%", javascript_to_fixed(rendered, 1)))
        }
        None => (0.0, "--%".to_string()),
    };
    let cursor = || {
        if used.is_none() || item.metadata.get("cursor").map(String::as_str) != Some("true") {
            return None;
        }
        let elapsed = usage_window_elapsed_percent(resets_at?, now_ms, kind.window_ms())?;
        Some(if inverted { 100.0 - elapsed } else { elapsed })
    };
    let display = match item.metadata.get("display").map(String::as_str) {
        Some("slider") => format!("{} {percent_text}", slider_bar(rendered, cursor())),
        Some("slider-only") => slider_bar(rendered, cursor()),
        Some(mode @ ("progress" | "progress-short" | "line")) => {
            format!("{} {percent_text}", progress_bar(mode, rendered, cursor()))
        }
        _ => percent_text,
    };
    Some(labeled(item, kind.label(), &display))
}

/// ccstatusline buildUsageWindow's elapsed percentage for a window that ends
/// at `resets_at` (epoch seconds). The reset time takes a round trip through
/// a JavaScript Date, which truncates to whole milliseconds; a time outside
/// the Date range has no window.
fn usage_window_elapsed_percent(resets_at: f64, now_ms: f64, duration_ms: f64) -> Option<f64> {
    const MAX_DATE_MS: f64 = 8.64e15;
    let reset_ms = (resets_at * 1000.0).trunc();
    if !reset_ms.is_finite() || reset_ms.abs() > MAX_DATE_MS {
        return None;
    }
    let elapsed = (now_ms - (reset_ms - duration_ms)).clamp(0.0, duration_ms);
    Some(elapsed / duration_ms * 100.0)
}

pub fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_millis() as f64)
}

fn render_model(item: &WidgetItem, status: &StatusInput) -> Option<String> {
    let model = status.model_display_name()?;
    if model.is_empty() {
        return None;
    }
    Some(labeled(item, "Model: ", remove_parenthesized_suffix(model)))
}

fn render_thinking_effort(item: &WidgetItem, status: &StatusInput) -> String {
    let effort = crate::effort::resolve(status).display().into_owned();
    if item.raw_value.unwrap_or(false) {
        effort
    } else {
        format!("Thinking: {effort}")
    }
}

fn render_cwd(item: &WidgetItem, status: &StatusInput) -> Result<Option<String>, RenderError> {
    let Some(cwd) = status.cwd().filter(|cwd| !cwd.is_empty()) else {
        return Ok(None);
    };
    let path = if item.metadata.get("fishStyle").map(String::as_str) == Some("true") {
        fish_style_path(cwd, env::var("HOME").ok().as_deref())?
    } else {
        cwd.to_string()
    };
    Ok(Some(labeled(item, "cwd: ", &path)))
}

/// The auto-compact window behind Claude Code's `used_percentage`, which
/// since v2.1.336 is `total_input_tokens` as a percentage of that window (or
/// of the full window when auto-compact is off). The payload carries no
/// window size and reports a whole percentage, so the payload only bounds the
/// window: with a whole percentage the true value lies in [p - 0.5, p + 1)
/// whether Claude Code rounds or floors. The first configured candidate
/// inside those bounds wins (see `autocompact`), then the full window, then
/// the roundest size inside them. Candidates are read only once the payload
/// gives something to check them against. Returns the token count and the
/// window, or `None` when the payload gives nothing to derive from.
fn auto_compact_window(
    status: &StatusInput,
    total_input_tokens: Option<f64>,
    full_window: f64,
    configured: &mut dyn FnMut() -> Vec<f64>,
) -> Option<(f64, f64)> {
    let percentage = status
        .reported_context_used_percentage()
        .filter(|percentage| *percentage > 0.0)?;
    let tokens = total_input_tokens.filter(|tokens| *tokens > 0.0)?;
    if full_window <= 0.0 {
        return None;
    }
    let estimate = tokens * 100.0 / percentage;
    let (above, below) = if percentage.fract() == 0.0 {
        (1.0, 0.5)
    } else {
        (0.05, 0.05)
    };
    let low = tokens * 100.0 / (percentage + above);
    let high = tokens * 100.0 / (percentage - below);
    let fits = |window: &f64| (low..=high).contains(window);
    let window = configured()
        .into_iter()
        .map(|window| window.min(full_window))
        .chain(std::iter::once(full_window))
        .find(fits)
        .or_else(|| {
            (percentage.fract() == 0.0)
                .then(|| {
                    [100_000.0, 50_000.0, 10_000.0, 5_000.0, 1_000.0]
                        .into_iter()
                        .find_map(|step: f64| {
                            let first = (low / step).ceil() as i64;
                            let last = (high / step).floor() as i64;
                            (first..=last)
                                .map(|multiple| multiple as f64 * step)
                                .min_by(|a, b| {
                                    (a - estimate).abs().total_cmp(&(b - estimate).abs())
                                })
                        })
                })
                .flatten()
        })
        .unwrap_or_else(|| estimate.round());
    Some((tokens, window.min(full_window)))
}

/// ccstatusline's fish-style path: home becomes `~`, every middle directory
/// keeps its first grapheme (two for a hidden directory), and the first and
/// last parts stay whole. Windows separators, abbreviated emoji, and an
/// unknown home delegate.
fn fish_style_path(path: &str, home: Option<&str>) -> Result<String, RenderError> {
    let Some(home) = home.filter(|home| !home.is_empty()) else {
        return Err(RenderError::NeedsFallback(
            "fish-style cwd needs HOME".into(),
        ));
    };
    if path.contains('\\') || home.contains('\\') {
        return Err(RenderError::NeedsFallback(
            "fish-style cwd with backslash separators".into(),
        ));
    }
    let normalized = if path == home {
        "~".to_string()
    } else if let Some(rest) = path.strip_prefix(home).filter(|rest| rest.starts_with('/')) {
        format!("~{rest}")
    } else {
        path.to_string()
    };
    let parts = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    let last = parts.len().saturating_sub(1);
    let mut abbreviated = Vec::with_capacity(parts.len());
    for (index, part) in parts.iter().enumerate() {
        if index == 0 || index == last {
            abbreviated.push((*part).to_string());
            continue;
        }
        // Whole grapheme clusters, as the reference's Intl.Segmenter keeps
        // them. Emoji sequences delegate: their clustering tracks the Unicode
        // version of each segmenter.
        let mut graphemes = part.graphemes(true);
        let first = graphemes.next().unwrap_or_default();
        let second = graphemes.next().unwrap_or_default();
        let kept = if first == "." && !second.is_empty() {
            format!("{first}{second}")
        } else {
            first.to_string()
        };
        if kept.chars().any(|character| {
            character == '\u{200d}' || character == '\u{fe0f}' || character as u32 >= 0x1f000
        }) {
            return Err(RenderError::NeedsFallback(
                "fish-style cwd abbreviates an emoji sequence".into(),
            ));
        }
        abbreviated.push(kept);
    }
    let root_length = normalized.len() - normalized.trim_start_matches('/').len();
    Ok(format!(
        "{}{}",
        &normalized[..root_length],
        abbreviated.join("/")
    ))
}

fn render_git_branch(item: &WidgetItem, status: &StatusInput, git: &mut GitResolver) -> String {
    let cwd = git_cwd(status);
    match git.branch(&cwd) {
        Some(branch) if item.raw_value.unwrap_or(false) => branch,
        Some(branch) => format!("⎇ {branch}"),
        // ccstatusline 2.2.30 returns null here when the hide list contains
        // "no-git", which drops the widget from the line entirely.
        None if hides_state(item, "no-git") => String::new(),
        None => "⎇ no git".to_string(),
    }
}

/// Parse the widget's `metadata.hide` list like the reference's
/// parseHideStates and test membership of `state`.
fn hides_state(item: &WidgetItem, state: &str) -> bool {
    item.metadata
        .get("hide")
        .is_some_and(|list| crate::config::hide_states(list).any(|entry| entry == state))
}

/// Render the one custom command deliberately implemented as a native
/// intrinsic. `--git-summary` reuses this function so fallback execution and
/// direct native rendering cannot drift apart.
pub(crate) fn render_git_summary(status: &StatusInput, git: &mut GitResolver) -> String {
    match git.summary(&git_cwd(status)) {
        Ok(Some(snapshot)) => snapshot.compact(),
        Ok(None) => "⎇ no git".to_string(),
        Err(error) if error.is_timeout() => "[Timeout]".to_string(),
        Err(_) => "[Exit: 1]".to_string(),
    }
}

fn git_cwd(status: &StatusInput) -> std::path::PathBuf {
    status
        .git_cwd()
        .map(Path::new)
        .map(ToOwned::to_owned)
        .or_else(|| env::current_dir().ok())
        .unwrap_or_default()
}

fn remove_parenthesized_suffix(model: &str) -> &str {
    MODEL_SUFFIX
        .find(model)
        .map_or(model, |suffix| &model[..suffix.start()])
}

fn format_tokens(count: f64, decimals: usize) -> String {
    let million_boundary = 1_000_000.0 - 500.0 / 10_f64.powi(decimals as i32);
    if count >= million_boundary {
        return format!("{}M", javascript_to_fixed(count / 1_000_000.0, 1));
    }
    if count >= 1_000.0 {
        return format!("{}k", javascript_to_fixed(count / 1_000.0, decimals));
    }
    (count as u64).to_string()
}

/// ECMAScript `Number.prototype.toFixed` rounds the exact binary float, with
/// ties toward the larger integer. Rust formatting uses ties-to-even instead,
/// so values such as 2.5 need this small exact-rational conversion.
fn javascript_to_fixed(value: f64, decimals: usize) -> String {
    debug_assert!(value.is_finite() && value >= 0.0);
    let decimal_scale = 10_u128.pow(decimals as u32);
    let bits = value.to_bits();
    let stored_exponent = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1_u64 << 52) - 1);
    let (significand, binary_exponent) = if stored_exponent == 0 {
        (fraction, -1022 - 52)
    } else {
        (fraction | (1_u64 << 52), stored_exponent - 1023 - 52)
    };
    let numerator = u128::from(significand) * decimal_scale;
    let rounded = if binary_exponent >= 0 {
        numerator << binary_exponent as u32
    } else {
        let shift = (-binary_exponent) as u32;
        if shift >= 128 {
            0
        } else {
            let denominator = 1_u128 << shift;
            let quotient = numerator / denominator;
            let remainder = numerator % denominator;
            quotient + u128::from(remainder * 2 >= denominator)
        }
    };

    if decimals == 0 {
        return rounded.to_string();
    }
    let whole = rounded / decimal_scale;
    let fraction = rounded % decimal_scale;
    format!("{whole}.{fraction:0decimals$}")
}

/// ECMAScript Math.round: nearest integer, ties toward positive infinity,
/// computed exactly (unlike `floor(x + 0.5)`, which rounds the largest double
/// below one half up).
fn js_round(value: f64) -> f64 {
    let floor = value.floor();
    if value - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn item(kind: &str) -> WidgetItem {
        serde_json::from_value(json!({ "id": "test", "type": kind })).unwrap()
    }

    fn status(value: serde_json::Value) -> StatusInput {
        StatusInput::from_value(value).unwrap()
    }

    #[test]
    fn fish_style_paths_match_the_reference_abbreviation() {
        let home = Some("/Users/me");
        let fish = |path| fish_style_path(path, home).unwrap();
        assert_eq!(fish("/Users/me"), "~");
        assert_eq!(fish("/Users/me/Documents/Projects/app"), "~/D/P/app");
        assert_eq!(fish("/Users/me/.config/nvim/lua"), "~/.c/n/lua");
        assert_eq!(fish("/Users/mex/a/b"), "/Users/m/a/b");
        assert_eq!(fish("//srv//data/x/"), "//srv/d/x");
        assert_eq!(fish("/"), "/");
        assert_eq!(fish("/Users/me/\u{9879}\u{76ee}/x"), "~/\u{9879}/x");
        assert_eq!(fish("/Users/me/e\u{301}t\u{e9}/x"), "~/e\u{301}/x");
        assert_eq!(fish("/Users/me/.\u{e9}t\u{e9}/x"), "~/.\u{e9}/x");
        assert!(fish_style_path("/Users/me/\u{1f600}dir/x", home).is_err());
        assert!(fish_style_path("C:\\Users\\me", home).is_err());
        assert!(fish_style_path("/x/y/z", None).is_err());
    }

    #[test]
    fn progress_and_line_bars_match_the_reference_glyphs() {
        assert_eq!(
            progress_bar("line", 25.0, Some(50.0)),
            "\u{2501}\u{2501}\u{2501}\u{2501}\u{2500}\u{2500}\u{2500}\u{2500}\u{2502}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}"
        );
        assert_eq!(
            progress_bar("progress-short", 50.0, None),
            format!("[{}{}]", "\u{2588}".repeat(8), "\u{2591}".repeat(8))
        );
        assert_eq!(
            progress_bar("progress", 100.0, Some(100.0)).chars().count(),
            34
        );
        assert!(progress_bar("progress", 100.0, Some(100.0)).ends_with("\u{2502}]"));
    }

    #[test]
    fn slider_rounds_like_math_round_and_clamps_the_cursor() {
        assert_eq!(
            slider_bar(25.0, None),
            "\u{2593}\u{2593}\u{2593}\u{2591}\u{2591}\u{2591}\u{2591}\u{2591}\u{2591}\u{2591}"
        );
        assert_eq!(
            slider_bar(4.999_999_999_999_999, None)
                .chars()
                .filter(|c| *c == '\u{2593}')
                .count(),
            0
        );
        assert_eq!(
            slider_bar(0.0, Some(100.0)).chars().last(),
            Some('\u{2502}')
        );
        assert_eq!(
            slider_bar(100.0, Some(0.0)).chars().next(),
            Some('\u{2502}')
        );
        assert_eq!(js_round(0.499_999_999_999_999_94), 0.0);
        assert_eq!(js_round(2.5), 3.0);
    }

    #[test]
    fn usage_window_cursor_follows_the_reset_time() {
        let five_hours = 5.0 * 3_600_000.0;
        let now = 1_800_000_000_000.0;
        let reset = (now + 2.0 * 3_600_000.0) / 1000.0;
        let elapsed = usage_window_elapsed_percent(reset, now, five_hours).unwrap();
        assert!((elapsed - 60.0).abs() < 1e-9);
        assert_eq!(
            usage_window_elapsed_percent(1.0, now, five_hours),
            Some(100.0)
        );
        assert_eq!(usage_window_elapsed_percent(1e13, now, five_hours), None);
    }

    #[test]
    fn usage_without_its_bucket_keeps_its_shape_rather_than_fetching() {
        let mut weekly = item("weekly-usage");
        weekly.metadata.insert("display".into(), "slider".into());
        weekly.metadata.insert("cursor".into(), "true".into());
        weekly.metadata.insert("invert".into(), "true".into());
        let no_limits = status(json!({}));
        assert_eq!(
            render_usage(&weekly, &no_limits, UsageKind::Weekly, 0.0).as_deref(),
            Some(
                "Weekly: \u{2591}\u{2591}\u{2591}\u{2591}\u{2591}\u{2591}\u{2591}\u{2591}\u{2591}\u{2591} --%"
            )
        );
        let mut session = item("session-usage");
        session.metadata.insert("display".into(), "line".into());
        session.raw_value = Some(true);
        assert_eq!(
            render_usage(&session, &no_limits, UsageKind::Session, 0.0).as_deref(),
            Some(format!("{} --%", "\u{2500}".repeat(16)).as_str())
        );
        session
            .metadata
            .insert("display".into(), "slider-only".into());
        assert_eq!(
            render_usage(&session, &no_limits, UsageKind::Session, 0.0).as_deref(),
            Some("\u{2591}".repeat(10).as_str())
        );
        session.metadata.remove("display");
        assert_eq!(
            render_usage(&session, &no_limits, UsageKind::Session, 0.0).as_deref(),
            Some("--%")
        );
        session.metadata.insert("hide".into(), " no-data ".into());
        assert_eq!(
            render_usage(&session, &no_limits, UsageKind::Session, 0.0),
            None
        );
        weekly.metadata.insert("hide".into(), "no-data".into());
        let limits = status(json!({ "rate_limits": { "seven_day": { "used_percentage": 12 } } }));
        assert_eq!(
            render_usage(&weekly, &limits, UsageKind::Weekly, 0.0).as_deref(),
            Some(
                "Weekly: \u{2593}\u{2593}\u{2593}\u{2593}\u{2593}\u{2593}\u{2593}\u{2593}\u{2593}\u{2591} 88.0%"
            )
        );
    }

    #[test]
    fn model_suffix_removal_is_greedy_like_the_reference_regex() {
        assert_eq!(remove_parenthesized_suffix("Opus (first) (second)"), "Opus");
        assert_eq!(remove_parenthesized_suffix("Opus(foo)\n(bar)"), "Opus(foo)");
        assert_eq!(remove_parenthesized_suffix("Opus"), "Opus");
    }

    #[test]
    fn vim_formats_match_javascript_string_indexing_edges() {
        let mut vim = item("vim-mode");
        let empty = status(json!({ "vim": { "mode": "" } }));

        vim.metadata.insert("format".into(), "icon".into());
        assert_eq!(render_vim_mode(&vim, &empty).unwrap().as_deref(), Some("v"));
        vim.metadata
            .insert("format".into(), "icon-dash-letter".into());
        assert_eq!(
            render_vim_mode(&vim, &empty).unwrap().as_deref(),
            Some("v-")
        );
        vim.metadata.insert("format".into(), "icon-letter".into());
        assert_eq!(
            render_vim_mode(&vim, &empty).unwrap().as_deref(),
            Some("v ")
        );

        let emoji = status(json!({ "vim": { "mode": "😀" } }));
        vim.metadata.insert("format".into(), "letter".into());
        assert!(matches!(
            render_vim_mode(&vim, &emoji),
            Err(RenderError::NeedsFallback(_))
        ));
    }

    fn context_bar(item: &WidgetItem, status: &StatusInput) -> Result<Option<String>, RenderError> {
        render_context_bar(item, status, &mut || vec![crate::autocompact::AUTO_WINDOW])
    }

    fn auto_window_with(
        tokens: f64,
        percentage: serde_json::Value,
        full: f64,
        configured: Vec<f64>,
    ) -> Option<(f64, f64)> {
        let payload = status(json!({ "context_window": { "used_percentage": percentage } }));
        auto_compact_window(&payload, Some(tokens), full, &mut || configured.clone())
    }

    fn auto_window(tokens: f64, percentage: serde_json::Value, full: f64) -> Option<(f64, f64)> {
        auto_window_with(tokens, percentage, full, Vec::new())
    }

    #[test]
    fn configured_windows_win_only_when_the_payload_agrees() {
        // 36,000 of a configured 450k is 8%: the round-number guess alone
        // would pick 400k.
        assert_eq!(auto_window(36_000.0, json!(8), 1e6).unwrap().1, 400_000.0);
        assert_eq!(
            auto_window_with(36_000.0, json!(8), 1e6, vec![450_000.0, 400_000.0])
                .unwrap()
                .1,
            450_000.0
        );
        // A stale setting (300k) disagrees with the payload and is skipped.
        assert_eq!(
            auto_window_with(36_000.0, json!(8), 1e6, vec![300_000.0, 400_000.0])
                .unwrap()
                .1,
            400_000.0
        );
        // Settings are not read when the payload has no percentage.
        let payload = status(json!({ "context_window": {} }));
        let mut read = false;
        let mut configured = || {
            read = true;
            Vec::new()
        };
        assert_eq!(
            auto_compact_window(&payload, Some(1.0), 1e6, &mut configured),
            None
        );
        assert!(!read);
    }

    #[test]
    fn auto_compact_window_is_recovered_from_a_whole_percentage() {
        // Claude Code 2.1.346, opus 1M on auto: 33,644 tokens reported as 8%.
        assert_eq!(
            auto_window(33_644.0, json!(8), 1e6),
            Some((33_644.0, 400_000.0))
        );
        assert_eq!(auto_window(363_000.0, json!(91), 1e6).unwrap().1, 400_000.0);
        assert_eq!(auto_window(120_000.0, json!(24), 1e6).unwrap().1, 500_000.0);
        assert_eq!(auto_window(60_000.0, json!(24), 1e6).unwrap().1, 250_000.0);
        assert_eq!(
            auto_window(33_644.0, json!(8.411), 1e6).unwrap().1,
            400_000.0
        );
        // Auto-compact off, or Claude Code before v2.1.336: the full window.
        assert_eq!(auto_window(33_644.0, json!(3), 1e6).unwrap().1, 1e6);
        assert_eq!(
            auto_window(50_000.0, json!(25), 200_000.0).unwrap().1,
            200_000.0
        );
        // Never above the full window.
        assert_eq!(
            auto_window(190_000.0, json!(80), 200_000.0).unwrap().1,
            200_000.0
        );
        assert_eq!(auto_window(33_644.0, json!(0), 1e6), None);
        assert_eq!(auto_window(33_644.0, serde_json::Value::Null, 1e6), None);
        let payload = status(json!({ "context_window": { "used_percentage": 8 } }));
        assert_eq!(
            auto_compact_window(&payload, Some(0.0), 1e6, &mut Vec::new),
            None
        );
    }

    #[test]
    fn context_bar_measures_against_the_auto_compact_window() {
        let payload = status(json!({
            "context_window": {
                "context_window_size": 1000000,
                "total_input_tokens": 363000,
                "used_percentage": 91,
                "current_usage": {
                    "input_tokens": 3000,
                    "output_tokens": 500,
                    "cache_creation_input_tokens": 10000,
                    "cache_read_input_tokens": 350000
                }
            }
        }));
        let output = context_bar(&item("context-bar"), &payload)
            .unwrap()
            .unwrap();
        assert_eq!(output, "Context: [███████████████░] 363k/400k (91%)");
    }

    #[test]
    fn context_excludes_output_and_uses_medium_bar() {
        let output = context_bar(
            &item("context-bar"),
            &status(json!({
                "context_window": {
                    "context_window_size": 200000,
                    "current_usage": {
                        "input_tokens": 10000,
                        "output_tokens": 99999,
                        "cache_creation_input_tokens": 10000,
                        "cache_read_input_tokens": 10000
                    }
                }
            })),
        )
        .unwrap()
        .unwrap();
        assert_eq!(output, "Context: [██░░░░░░░░░░░░░░] 30k/200k (15%)");
    }

    #[test]
    fn context_uses_transcript_when_live_usage_is_null() {
        let mut transcript = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            transcript,
            "{}",
            json!({
                "timestamp": "2026-07-11T01:02:03.000Z",
                "message": {
                    "stop_reason": "end_turn",
                    "usage": {
                        "input_tokens": 10000,
                        "output_tokens": 99999,
                        "cache_creation_input_tokens": 5000,
                        "cache_read_input_tokens": 15000
                    }
                }
            })
        )
        .unwrap();
        let output = context_bar(
            &item("context-bar"),
            &status(json!({
                "transcript_path": transcript.path(),
                "context_window": {
                    "context_window_size": 200000,
                    "current_usage": null,
                    "used_percentage": null,
                    "remaining_percentage": null
                }
            })),
        )
        .unwrap()
        .unwrap();

        assert_eq!(output, "Context: [██░░░░░░░░░░░░░░] 30k/200k (15%)");
    }

    #[test]
    fn transcript_metrics_enable_model_window_fallback() {
        let directory = tempfile::tempdir().unwrap();
        let output = context_bar(
            &item("context-bar"),
            &status(json!({
                "transcript_path": directory.path().join("missing.jsonl"),
                "model": { "id": "claude-opus", "display_name": "Opus (1M)" }
            })),
        )
        .unwrap()
        .unwrap();
        assert_eq!(output, "Context: [░░░░░░░░░░░░░░░░] 0/1.0M (0%)");

        assert_eq!(
            context_bar(&item("context-bar"), &status(json!({}))).unwrap(),
            None
        );
        assert_eq!(
            context_bar(
                &item("context-bar"),
                &status(json!({ "transcript_path": "" }))
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn live_context_metrics_do_not_read_the_transcript() {
        let directory = tempfile::tempdir().unwrap();
        let incompatible = directory.path().join("incompatible.jsonl");
        std::fs::write(
            &incompatible,
            r#"{"timestamp":"not canonical","message":{"usage":{"input_tokens":999}}}"#,
        )
        .unwrap();

        let output = context_bar(
            &item("context-bar"),
            &status(json!({
                "transcript_path": incompatible,
                "context_window": {
                    "context_window_size": 200000,
                    "current_usage": { "input_tokens": 10000 }
                }
            })),
        )
        .unwrap()
        .unwrap();
        assert!(output.contains("10k/200k (5%)"));
    }

    #[test]
    fn explicit_empty_model_is_hidden() {
        let model = item("model");
        assert_eq!(
            render_model(
                &model,
                &status(json!({ "model": { "display_name": "", "id": "opus" } }))
            ),
            None
        );
    }

    #[test]
    fn token_rounding_matches_javascript_ties() {
        assert_eq!(format_tokens(2_500.0, 0), "3k");
        assert_eq!(format_tokens(3_500.0, 0), "4k");
        assert_eq!(format_tokens(1_250_000.0, 0), "1.3M");
        assert_eq!(format_tokens(2_150_000.0, 0), "2.1M");
        assert_eq!(format_tokens(2_550_000.0, 0), "2.5M");
    }

    #[test]
    fn intrinsic_git_summary_handles_a_non_repository_in_process() {
        let directory = tempfile::tempdir().unwrap();
        let status = status(json!({ "cwd": directory.path() }));
        let mut git = GitResolver::new(0.0);
        assert_eq!(render_git_summary(&status, &mut git), "⎇ no git");
    }

    #[test]
    fn git_branch_hide_no_git_drops_the_widget_outside_a_repository() {
        let directory = tempfile::tempdir().unwrap();
        let status = status(json!({ "cwd": directory.path() }));

        let mut branch = item("git-branch");
        branch.metadata.insert("hide".into(), "no-git".into());
        let mut git = GitResolver::new(0.0);
        assert_eq!(render_git_branch(&branch, &status, &mut git), "");

        // Entries are comma-separated and trimmed like the reference parser.
        branch
            .metadata
            .insert("hide".into(), " other , no-git ".into());
        assert_eq!(render_git_branch(&branch, &status, &mut git), "");

        branch.metadata.insert("hide".into(), "zero".into());
        assert_eq!(render_git_branch(&branch, &status, &mut git), "⎇ no git");

        branch.metadata.remove("hide");
        assert_eq!(render_git_branch(&branch, &status, &mut git), "⎇ no git");
    }
}
