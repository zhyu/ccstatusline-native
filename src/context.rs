//! Context-window fallbacks compatible with ccstatusline's transcript metrics.

use crate::status::StatusInput;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

const DEFAULT_CONTEXT_WINDOW_SIZE: f64 = 200_000.0;
const CONTEXT_SIZE_FALLBACK_ENV_VAR: &str = "CCSTATUSLINE_CONTEXT_SIZE_FALLBACK";
const CONTEXT_WINDOW_ENV_VAR: &str = "CCSTATUSLINE_CONTEXT_WINDOW_SIZE";

// ccstatusline 2.2.34 CONTEXT_WINDOW_ENV_REGEX, applied to the trimmed value.
// ASCII-only classes: non-ASCII input delegates because JavaScript's `\d`,
// `\s`, and `trim` differ from Rust's Unicode-aware equivalents there.
static CONTEXT_WINDOW_ENV: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u)^([0-9]+(?:[,_][0-9]+)*(?:\.[0-9]+)?)[ \t\n\x0B\x0C\r]*([km])?$")
        .expect("valid context-window override regex")
});

static DELIMITED_CONTEXT_SIZE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\(|\[)\s*(\d+(?:[,_]\d+)*(?:\.\d+)?)\s*([km])\s*(?:\)|\])")
        .expect("valid delimited context-size regex")
});
static LABELED_CONTEXT_SIZE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(\d+(?:[,_]\d+)*(?:\.\d+)?)\s*([km])(?:\s*(?:token\s*)?context)?\b")
        .expect("valid labeled context-size regex")
});

#[derive(Debug, thiserror::Error)]
pub enum ContextError {
    #[error("transcript context metrics contain {0}")]
    Unsupported(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Timestamp {
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
    millisecond: u16,
}

#[derive(Debug, Clone, Copy)]
struct Candidate {
    timestamp: Timestamp,
    context_length: f64,
}

/// Reproduce the context-length part of ccstatusline's transcript token metrics.
///
/// A path that cannot be read has zero metrics in the reference implementation.
/// Structurally incompatible, otherwise eligible rows are reported so the caller
/// can delegate rather than silently render a different value.
pub fn transcript_context_length(path: &Path) -> Result<f64, ContextError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => return Ok(0.0),
    };
    let transcript = String::from_utf8_lossy(&bytes);
    // The reference line reader strips a BOM from the first line.
    let transcript = transcript.strip_prefix('\u{feff}').unwrap_or(&transcript);

    let mut saw_stop_reason = false;
    let mut best_legacy = None;
    let mut best_finalized = None;
    let mut final_unfinished = None;

    // ccstatusline 2.2.25+: usage rows before the most recent compact_boundary
    // describe a context that no longer exists, so post-boundary candidates are
    // tracked separately and reset by every boundary row.
    let mut saw_boundary = false;
    let mut boundary_after_last_usage = false;
    let mut last_boundary_post_tokens = None;
    let mut best_post_legacy = None;
    let mut best_post_finalized = None;

    for line in transcript.lines() {
        if line.is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            continue;
        };

        let boundary = is_compact_boundary(&row);
        if boundary {
            saw_boundary = true;
            boundary_after_last_usage = true;
            last_boundary_post_tokens = compact_boundary_post_tokens(&row);
            best_post_legacy = None;
            best_post_finalized = None;
        }

        let Some(message) = row.get("message").and_then(Value::as_object) else {
            continue;
        };
        let Some(raw_usage) = message.get("usage") else {
            continue;
        };
        if !javascript_truthy(raw_usage) {
            continue;
        }
        let usage = raw_usage.as_object().ok_or(ContextError::Unsupported(
            "a non-object message.usage value",
        ))?;

        let stop_reason = message.get("stop_reason");
        saw_stop_reason |= message.contains_key("stop_reason");
        let candidate = candidate(&row, usage)?;
        if let Some(candidate) = candidate {
            choose_newer(&mut best_legacy, candidate);
            // A row cannot supply post-compaction context while it is itself
            // the boundary.
            if saw_boundary && !boundary {
                choose_newer(&mut best_post_legacy, candidate);
            }
            if stop_reason.is_some_and(javascript_truthy) {
                choose_newer(&mut best_finalized, candidate);
                if saw_boundary && !boundary {
                    choose_newer(&mut best_post_finalized, candidate);
                }
            }
        }

        // ccstatusline retains an unfinished row only when it is the final
        // parsed usage row, so every later usage row replaces this state.
        final_unfinished = if stop_reason == Some(&Value::Null) {
            candidate
        } else {
            None
        };
        boundary_after_last_usage = false;
    }

    if saw_stop_reason {
        if let Some(candidate) = final_unfinished {
            choose_newer(&mut best_finalized, candidate);
            // A boundary after the final unfinished row invalidates its context.
            if saw_boundary && !boundary_after_last_usage {
                choose_newer(&mut best_post_finalized, candidate);
            }
        }
    }

    let selected = if saw_boundary {
        if saw_stop_reason {
            best_post_finalized
        } else {
            best_post_legacy
        }
    } else if saw_stop_reason {
        best_finalized
    } else {
        best_legacy
    };
    let selected = match (saw_boundary, selected) {
        (true, None) => last_boundary_post_tokens,
        (_, value) => value.map(|candidate| candidate.context_length),
    };
    Ok(selected.unwrap_or(0.0))
}

/// Cumulative transcript totals: ccstatusline 2.2.34 tokenMetrics (input and
/// cache halves) plus the compaction counter's count.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TranscriptTotals {
    pub input: f64,
    pub cache_read: f64,
    pub cache_creation: f64,
    pub compactions: u64,
}

#[derive(Debug, Clone)]
struct UsageEntry {
    input: f64,
    output: f64,
    read: f64,
    creation: f64,
    message_id: Option<String>,
    unfinished: bool,
}

#[derive(Default)]
struct Accumulator {
    totals: TranscriptTotals,
    output_by_message: HashMap<String, f64>,
}

impl Accumulator {
    /// ccstatusline accumulateCumulativeTokenEntry: a repeated message id adds
    /// only output growth; input and cache halves count once.
    fn add(&mut self, entry: &UsageEntry) {
        if let Some(id) = &entry.message_id {
            if let Some(previous) = self.output_by_message.get(id).copied() {
                if entry.output > previous {
                    self.output_by_message.insert(id.clone(), entry.output);
                }
                return;
            }
            self.output_by_message.insert(id.clone(), entry.output);
        }
        self.totals.input += entry.input;
        self.totals.cache_read += entry.read;
        self.totals.cache_creation += entry.creation;
    }
}

/// Reproduce ccstatusline's cumulative transcript token totals and
/// compaction count. A missing or unreadable transcript yields zeros, as in
/// the reference; structurally incompatible token counts delegate.
pub fn transcript_totals(path: &Path) -> Result<TranscriptTotals, ContextError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => return Ok(TranscriptTotals::default()),
    };
    let transcript = String::from_utf8_lossy(&bytes);
    let transcript = transcript.strip_prefix('\u{feff}').unwrap_or(&transcript);
    // Only rows naming `usage` or `compact_boundary` affect the totals; a
    // line spelling either only through a JSON escape still gets parsed.
    let rows = transcript
        .lines()
        .filter(|line| {
            line.contains("usage") || line.contains("compact_boundary") || line.contains("\\u")
        })
        .filter_map(|line| serde_json::from_str::<Value>(line).ok());

    let mut accumulator = Accumulator::default();
    let mut compactions = 0;
    let mut has_stop_reason_field = false;
    let mut last_entry: Option<UsageEntry> = None;
    for row in rows {
        let row = &row;
        if is_compact_boundary(row) {
            compactions += 1;
        }
        let Some(message) = row.get("message").and_then(Value::as_object) else {
            continue;
        };
        let Some(usage) = message
            .get("usage")
            .filter(|usage| javascript_truthy(usage))
        else {
            continue;
        };
        let count = |key: &'static str| match usage {
            Value::Object(usage) => usage_number_or_zero(usage, key),
            // A truthy non-object has no token fields: every count is zero.
            _ => Ok(0.0),
        };
        let entry = UsageEntry {
            input: count("input_tokens")?,
            output: count("output_tokens")?,
            read: count("cache_read_input_tokens")?,
            creation: count("cache_creation_input_tokens")?,
            message_id: message
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
            unfinished: message.get("stop_reason") == Some(&Value::Null),
        };
        // The first row that declares stop_reason restarts the totals; from
        // then on only finished rows count.
        if message.contains_key("stop_reason") && !has_stop_reason_field {
            has_stop_reason_field = true;
            accumulator = Accumulator::default();
        }
        if !has_stop_reason_field || message.get("stop_reason").is_some_and(javascript_truthy) {
            accumulator.add(&entry);
        }
        last_entry = Some(entry);
    }
    if has_stop_reason_field {
        if let Some(entry) = last_entry.filter(|entry| entry.unfinished) {
            accumulator.add(&entry);
        }
    }
    Ok(TranscriptTotals {
        compactions,
        ..accumulator.totals
    })
}

/// `{type: "system", subtype: "compact_boundary"}` on the main chain.
fn is_compact_boundary(row: &Value) -> bool {
    row.get("type").and_then(Value::as_str) == Some("system")
        && row.get("subtype").and_then(Value::as_str) == Some("compact_boundary")
        && row.get("isSidechain") != Some(&Value::Bool(true))
}

/// The boundary's `compactMetadata.postTokens`, clamped like the reference's
/// finite-number coercion. Older transcripts omit it.
fn compact_boundary_post_tokens(row: &Value) -> Option<f64> {
    row.get("compactMetadata")
        .and_then(Value::as_object)
        .and_then(|metadata| metadata.get("postTokens"))
        .and_then(Value::as_f64)
        .map(|tokens| tokens.max(0.0))
}

/// The `CCSTATUSLINE_CONTEXT_WINDOW_SIZE` override, which ccstatusline 2.2.34
/// ranks above every other context-window source.
pub fn context_window_override() -> Result<Option<f64>, ContextError> {
    match std::env::var_os(CONTEXT_WINDOW_ENV_VAR) {
        None => Ok(None),
        Some(raw) => match raw.to_str() {
            Some(raw) if raw.is_ascii() => Ok(parse_context_window_override(raw)),
            _ => Err(ContextError::Unsupported(
                "a non-ASCII CCSTATUSLINE_CONTEXT_WINDOW_SIZE",
            )),
        },
    }
}

/// ccstatusline 2.2.34 parseContextWindowEnvValue for ASCII input.
fn parse_context_window_override(raw: &str) -> Option<f64> {
    let captures = CONTEXT_WINDOW_ENV.captures(raw.trim())?;
    let numeric: f64 = captures[1].replace([',', '_'], "").parse().ok()?;
    if !numeric.is_finite() || numeric <= 0.0 {
        return None;
    }
    let multiplier = match captures.get(2).map(|unit| unit.as_str()) {
        Some(unit) if unit.eq_ignore_ascii_case("m") => 1_000_000.0,
        Some(_) => 1_000.0,
        None => 1.0,
    };
    let size = numeric * multiplier;
    if !size.is_finite() {
        return None;
    }
    // Positive, so f64::round matches Math.round. Tiny windows are rejected.
    let size = size.round();
    (size >= 1000.0).then_some(size)
}

/// Infer the context-window size from the model identifier, then the
/// last-resort fallback variable, then 200k.
pub fn model_context_window_size(status: &StatusInput) -> f64 {
    let fallback = std::env::var(CONTEXT_SIZE_FALLBACK_ENV_VAR).ok();
    model_context_window_size_with_fallback(status, fallback.as_deref())
}

fn model_context_window_size_with_fallback(status: &StatusInput, fallback: Option<&str>) -> f64 {
    status
        .model_context_identifier()
        .as_deref()
        .and_then(parse_context_window_size)
        .or_else(|| {
            fallback
                .and_then(crate::terminal::parse_positive_decimal_prefix)
                .map(|size| size as f64)
        })
        .unwrap_or(DEFAULT_CONTEXT_WINDOW_SIZE)
}

fn candidate(row: &Value, usage: &Map<String, Value>) -> Result<Option<Candidate>, ContextError> {
    if row.get("isSidechain") == Some(&Value::Bool(true))
        || row.get("isApiErrorMessage").is_some_and(javascript_truthy)
    {
        return Ok(None);
    }

    let Some(raw_timestamp) = row.get("timestamp") else {
        return Ok(None);
    };
    if !javascript_truthy(raw_timestamp) {
        return Ok(None);
    }
    let timestamp = raw_timestamp
        .as_str()
        .and_then(parse_canonical_timestamp)
        .ok_or(ContextError::Unsupported("a non-canonical timestamp"))?;
    let context_length = usage_number_or_zero(usage, "input_tokens")?
        + usage_number_or_zero(usage, "cache_read_input_tokens")?
        + usage_number_or_zero(usage, "cache_creation_input_tokens")?;

    Ok(Some(Candidate {
        timestamp,
        context_length,
    }))
}

/// ccstatusline's `parseUsageTokens` coerces every count identically: absent
/// and null are zero, finite numbers clamp at zero. Other JSON types are
/// structurally incompatible and delegate.
fn usage_number_or_zero(
    usage: &Map<String, Value>,
    key: &'static str,
) -> Result<f64, ContextError> {
    let Some(value) = usage.get(key) else {
        return Ok(0.0);
    };
    if value.is_null() {
        return Ok(0.0);
    }
    value
        .as_f64()
        .map(|number| number.max(0.0))
        .ok_or(ContextError::Unsupported("a non-numeric token count"))
}

fn choose_newer(best: &mut Option<Candidate>, candidate: Candidate) {
    if best.is_none_or(|current| candidate.timestamp > current.timestamp) {
        *best = Some(candidate);
    }
}

fn javascript_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// Claude transcripts use `Date.toISOString()` timestamps. Supporting this
/// canonical UTC form keeps ordering dependency-free; other truthy timestamp
/// shapes delegate instead of guessing at JavaScript Date parsing.
fn parse_canonical_timestamp(value: &str) -> Option<Timestamp> {
    let bytes = value.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || *bytes.last()? != b'Z'
    {
        return None;
    }

    let year = digits(bytes, 0, 4)? as u16;
    let month = digits(bytes, 5, 2)? as u8;
    let day = digits(bytes, 8, 2)? as u8;
    let hour = digits(bytes, 11, 2)? as u8;
    let minute = digits(bytes, 14, 2)? as u8;
    let second = digits(bytes, 17, 2)? as u8;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }

    let fraction = &bytes[19..bytes.len() - 1];
    let millisecond = match fraction {
        [] => 0,
        [b'.', digits @ ..] if !digits.is_empty() && digits.iter().all(u8::is_ascii_digit) => {
            let mut milliseconds = 0_u16;
            for index in 0..3 {
                milliseconds *= 10;
                if let Some(digit) = digits.get(index) {
                    milliseconds += u16::from(*digit - b'0');
                }
            }
            milliseconds
        }
        _ => return None,
    };

    Some(Timestamp {
        year,
        month,
        day,
        hour,
        minute,
        second,
        millisecond,
    })
}

fn digits(bytes: &[u8], start: usize, length: usize) -> Option<u32> {
    bytes
        .get(start..start + length)?
        .iter()
        .try_fold(0_u32, |value, digit| {
            digit
                .is_ascii_digit()
                .then_some(value * 10 + u32::from(*digit - b'0'))
        })
}

fn parse_context_window_size(identifier: &str) -> Option<f64> {
    [&*DELIMITED_CONTEXT_SIZE, &*LABELED_CONTEXT_SIZE]
        .into_iter()
        .find_map(|pattern| pattern.captures(identifier))
        .and_then(|captures| {
            let number = captures.get(1)?.as_str().replace([',', '_'], "");
            let value: f64 = number.parse().ok()?;
            let unit = captures.get(2)?.as_str();
            (value.is_finite() && value > 0.0).then(|| {
                (value
                    * if unit.eq_ignore_ascii_case("m") {
                        1_000_000.0
                    } else {
                        1_000.0
                    })
                .round()
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn transcript_totals_count_messages_once_and_finished_rows_only() {
        let path = format!(
            "{}/tests/fixtures/usage-transcript.jsonl",
            env!("CARGO_MANIFEST_DIR")
        );
        let totals = transcript_totals(Path::new(&path)).unwrap();
        assert_eq!(
            totals,
            TranscriptTotals {
                input: 1260.0,
                cache_read: 108_000.0,
                cache_creation: 5_200.0,
                compactions: 2,
            }
        );
        assert_eq!(
            transcript_totals(Path::new("/nonexistent/transcript.jsonl")).unwrap(),
            TranscriptTotals::default()
        );
    }

    #[test]
    fn context_window_override_matches_reference_parsing() {
        for (raw, expected) in [
            ("500000", Some(500_000.0)),
            (" 1m ", Some(1_000_000.0)),
            ("1M", Some(1_000_000.0)),
            ("250k", Some(250_000.0)),
            ("1.5K", Some(1_500.0)),
            ("1,000,000", Some(1_000_000.0)),
            ("1_000 k", Some(1_000_000.0)),
            ("999.5", Some(1_000.0)),
            ("999.4", None),
            ("1.5", None),
            ("", None),
            ("   ", None),
            ("0", None),
            ("-5k", None),
            ("1e6", None),
            ("200kb", None),
            ("1,,000", None),
            (".5m", None),
        ] {
            assert_eq!(parse_context_window_override(raw), expected, "{raw:?}");
        }
    }
    use std::io::Write;

    fn transcript(lines: &[Value]) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
        file
    }

    fn usage(timestamp: &str, input: u64, output: u64, read: u64, creation: u64) -> Value {
        json!({
            "timestamp": timestamp,
            "message": {
                "usage": {
                    "input_tokens": input,
                    "output_tokens": output,
                    "cache_read_input_tokens": read,
                    "cache_creation_input_tokens": creation
                }
            }
        })
    }

    #[test]
    fn newest_main_chain_non_error_usage_sets_context_length() {
        let mut sidechain = usage("2026-01-01T12:00:00.000Z", 900, 1, 0, 0);
        sidechain["isSidechain"] = json!(true);
        let mut api_error = usage("2026-01-01T13:00:00.000Z", 999, 1, 0, 0);
        api_error["isApiErrorMessage"] = json!(true);
        let file = transcript(&[
            usage("2026-01-01T11:00:00.000Z", 100, 99_999, 20, 30),
            usage("2026-01-01T10:00:00.000Z", 50, 1, 5, 5),
            sidechain,
            api_error,
        ]);

        assert_eq!(transcript_context_length(file.path()).unwrap(), 150.0);
    }

    #[test]
    fn streaming_filter_keeps_finalized_and_only_final_unfinished_usage() {
        let mut finalized = usage("2026-01-01T10:00:00.000Z", 100, 1, 0, 0);
        finalized["message"]["stop_reason"] = json!("end_turn");
        let mut stale_unfinished = usage("2026-01-01T11:00:00.000Z", 200, 1, 0, 0);
        stale_unfinished["message"]["stop_reason"] = Value::Null;
        let mut latest_unfinished = usage("2026-01-01T12:00:00.000Z", 300, 1, 20, 10);
        latest_unfinished["message"]["stop_reason"] = Value::Null;
        let file = transcript(&[finalized, stale_unfinished, latest_unfinished]);

        assert_eq!(transcript_context_length(file.path()).unwrap(), 330.0);
    }

    fn compact_boundary(post_tokens: Option<u64>) -> Value {
        let mut boundary = json!({
            "type": "system",
            "subtype": "compact_boundary",
            "timestamp": "2026-01-01T10:05:00.000Z"
        });
        if let Some(post_tokens) = post_tokens {
            boundary["compactMetadata"] =
                json!({ "trigger": "manual", "preTokens": 235100, "postTokens": post_tokens });
        }
        boundary
    }

    #[test]
    fn compact_boundary_without_post_tokens_zeroes_context_until_next_turn() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(file, "not json").unwrap();
        writeln!(
            file,
            "{}",
            usage("2026-01-01T10:00:00.000Z", 100, 7, 20, 30)
        )
        .unwrap();
        writeln!(file, "{}", compact_boundary(None)).unwrap();
        assert_eq!(transcript_context_length(file.path()).unwrap(), 0.0);

        writeln!(file, "{}", usage("2026-01-01T11:00:00.000Z", 10, 8, 2, 3)).unwrap();
        assert_eq!(transcript_context_length(file.path()).unwrap(), 15.0);
    }

    #[test]
    fn compact_boundary_reports_post_tokens_before_the_next_turn() {
        let file = transcript(&[
            usage("2026-01-01T10:00:00.000Z", 5_000, 100, 190_000, 40_000),
            compact_boundary(Some(18_000)),
        ]);
        assert_eq!(transcript_context_length(file.path()).unwrap(), 18_000.0);
    }

    #[test]
    fn first_turn_after_compact_boundary_beats_its_post_tokens() {
        let file = transcript(&[
            usage("2026-01-01T10:00:00.000Z", 5_000, 100, 190_000, 40_000),
            compact_boundary(Some(18_000)),
            usage("2026-01-01T10:06:00.000Z", 200, 50, 17_000, 500),
        ]);
        assert_eq!(transcript_context_length(file.path()).unwrap(), 17_700.0);
    }

    #[test]
    fn later_compact_boundary_overwrites_earlier_post_tokens() {
        let file = transcript(&[
            usage("2026-01-01T10:00:00.000Z", 100, 1, 20, 30),
            compact_boundary(Some(18_000)),
            compact_boundary(None),
        ]);
        assert_eq!(transcript_context_length(file.path()).unwrap(), 0.0);
    }

    #[test]
    fn sidechain_compact_boundary_is_ignored() {
        let mut boundary = compact_boundary(Some(18_000));
        boundary["isSidechain"] = json!(true);
        let file = transcript(&[usage("2026-01-01T10:00:00.000Z", 100, 7, 20, 30), boundary]);
        assert_eq!(transcript_context_length(file.path()).unwrap(), 150.0);
    }

    #[test]
    fn compact_boundary_after_unfinished_row_discards_its_context() {
        let mut unfinished = usage("2026-01-01T10:06:00.000Z", 300, 1, 20, 10);
        unfinished["message"]["stop_reason"] = Value::Null;
        let file = transcript(&[unfinished, compact_boundary(Some(18_000))]);
        assert_eq!(transcript_context_length(file.path()).unwrap(), 18_000.0);
    }

    #[test]
    fn unfinished_row_after_compact_boundary_supplies_context() {
        let mut unfinished = usage("2026-01-01T10:06:00.000Z", 300, 1, 20, 10);
        unfinished["message"]["stop_reason"] = Value::Null;
        let file = transcript(&[compact_boundary(Some(18_000)), unfinished]);
        assert_eq!(transcript_context_length(file.path()).unwrap(), 330.0);
    }

    #[test]
    fn negative_token_counts_clamp_to_zero() {
        let mut row = usage("2026-01-01T10:00:00.000Z", 100, 1, 20, 30);
        row["message"]["usage"]["cache_read_input_tokens"] = json!(-50);
        let file = transcript(&[row]);
        assert_eq!(transcript_context_length(file.path()).unwrap(), 130.0);
    }

    #[test]
    fn bom_prefixed_transcript_still_parses() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        write!(
            file,
            "\u{feff}{}",
            usage("2026-01-01T10:00:00.000Z", 100, 7, 20, 30)
        )
        .unwrap();
        assert_eq!(transcript_context_length(file.path()).unwrap(), 150.0);
    }

    #[test]
    fn missing_empty_and_unusable_transcripts_have_zero_context() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(
            transcript_context_length(&directory.path().join("missing.jsonl")).unwrap(),
            0.0
        );
        assert_eq!(transcript_context_length(directory.path()).unwrap(), 0.0);
        let empty = tempfile::NamedTempFile::new().unwrap();
        assert_eq!(transcript_context_length(empty.path()).unwrap(), 0.0);
    }

    #[test]
    fn model_context_labels_and_default_match_reference() {
        let status = |model: Value| StatusInput::from_value(json!({ "model": model })).unwrap();
        assert_eq!(
            model_context_window_size(&status(json!("Opus 4.6 (1M context)"))),
            1_000_000.0
        );
        assert_eq!(
            model_context_window_size(&status(json!({
                "id": "claude-opus",
                "display_name": "Opus 4.6 (1M)"
            }))),
            1_000_000.0
        );
        assert_eq!(
            model_context_window_size(&status(json!("claude-3-5-sonnet"))),
            200_000.0
        );
        assert_eq!(
            model_context_window_size_with_fallback(
                &status(json!("claude-3-5-sonnet")),
                Some("333333px")
            ),
            333_333.0
        );
        assert_eq!(
            model_context_window_size_with_fallback(
                &status(json!("Opus 4.6 (1M)")),
                Some("333333")
            ),
            1_000_000.0
        );
        assert_eq!(
            model_context_window_size_with_fallback(&status(json!("claude-3-5-sonnet")), Some("0")),
            200_000.0
        );
    }
}
