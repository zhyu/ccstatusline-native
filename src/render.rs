use crate::ansi::{truncate_styled, visible_text, visible_width};
use crate::config::{Settings, WidgetItem};
use crate::git::GitResolver;
use crate::status::StatusInput;
use regex::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;

const FLEX_SENTINEL: &str = "\x01FLEX_SEP\x01";
/// Columns ccstatusline 2.2.34 leaves free for Claude Code's status-line padding.
const RESERVED_COLUMNS: usize = 5;

// ccstatusline 2.2.34 PUA_THEN_SPACE_REGEX: a space right after a Private Use
// Area character (a Nerd Font icon, but not a U+E0B0-U+E0D7 Powerline
// separator), possibly after SGR codes or OSC 8 link sequences, becomes an en
// space so Ghostty and kitty keep drawing the icon two cells wide.
static PUA_THEN_SPACE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"([\x{E000}-\x{E0AF}\x{E0D8}-\x{F8FF}\x{F0000}-\x{FFFFD}\x{100000}-\x{10FFFD}]",
        r"(?:\x1b\[[0-9;:]*m|\x1b\]8;[^\x07\x1b]*(?:\x07|\x1b\\))*) ",
    ))
    .expect("valid PUA-then-space regex")
});

/// ccstatusline 2.2.34 replaceSpacesForOutput: en spaces after icons, then
/// non-breaking spaces everywhere else so editors do not trim the line.
fn replace_spaces_for_output(text: &str) -> String {
    PUA_THEN_SPACE
        .replace_all(text, "${1}\u{2002}")
        .replace(' ', "\u{a0}")
}

#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    #[error("reference renderer required: {0}")]
    NeedsFallback(String),
}

#[derive(Debug, Clone)]
struct PreRendered {
    content: String,
}

#[derive(Debug)]
struct Element {
    content: String,
    foreground: Rgb,
    background: Rgb,
    original_index: usize,
    merges_with_next: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rgb(u8, u8, u8);

const NORD_FOREGROUNDS: [Rgb; 5] = [
    Rgb(46, 52, 64),
    Rgb(216, 222, 233),
    Rgb(253, 246, 227),
    Rgb(46, 52, 64),
    Rgb(46, 52, 64),
];
const NORD_BACKGROUNDS: [Rgb; 5] = [
    Rgb(136, 192, 208),
    Rgb(76, 86, 106),
    Rgb(94, 129, 172),
    Rgb(180, 142, 173),
    Rgb(163, 190, 140),
];

pub fn render(
    settings: &Settings,
    status: &StatusInput,
    detected_width: Option<usize>,
) -> Result<String, RenderError> {
    render_at(settings, status, detected_width, crate::widgets::now_ms())
}

/// Render as of `now_ms`, which places the usage widgets' time cursor.
pub fn render_at(
    settings: &Settings,
    status: &StatusInput,
    detected_width: Option<usize>,
    now_ms: f64,
) -> Result<String, RenderError> {
    let mut state =
        crate::widgets::WidgetState::new(GitResolver::new(settings.git_cache_ttl_seconds), now_ms);
    let mut pre_rendered_lines = Vec::with_capacity(settings.lines.len());
    for line in &settings.lines {
        let mut rendered = Vec::with_capacity(line.len());
        for item in line {
            let content = if item.kind == "flex-separator" {
                String::new()
            } else {
                crate::widgets::render(item, status, &mut state)?.unwrap_or_default()
            };
            if crate::ansi::requires_reference_width(&content) {
                return Err(RenderError::NeedsFallback(
                    "widget output contains a Unicode sequence handled by the reference width engine"
                        .into(),
                ));
            }
            rendered.push(PreRendered { content });
        }
        pre_rendered_lines.push(rendered);
    }

    let mut output = String::new();
    let mut global_separator_offset = 0;
    let mut global_cap_offset = 0;
    for (line, pre_rendered) in settings.lines.iter().zip(&pre_rendered_lines) {
        let rendered = render_powerline_line(
            line,
            pre_rendered,
            settings,
            detected_width,
            global_separator_offset,
            global_cap_offset,
        );
        if visible_text(&rendered).trim().is_empty() {
            continue;
        }
        output.push_str("\x1b[0m");
        output.push_str(&replace_spaces_for_output(&rendered));
        output.push('\n');
        global_separator_offset += count_separator_slots(line, pre_rendered);
        global_cap_offset += count_cap_slots(line, pre_rendered);
    }
    Ok(output)
}

fn render_powerline_line(
    widgets: &[WidgetItem],
    pre_rendered: &[PreRendered],
    settings: &Settings,
    detected_width: Option<usize>,
    global_separator_offset: usize,
    global_cap_offset: usize,
) -> String {
    let mut elements = Vec::new();
    let mut color_index = 0;
    let (leading_padding, trailing_padding) = padding_sides(settings);
    for (original_index, (widget, rendered)) in widgets.iter().zip(pre_rendered).enumerate() {
        if widget.kind == "flex-separator" || rendered.content.is_empty() {
            continue;
        }
        let theme_index = color_index % NORD_FOREGROUNDS.len();
        // Merged widgets share one theme color: the index advances only at
        // the end of a merge group.
        let merges_with_next = merge_reaches_next_rendered(widgets, pre_rendered, original_index);
        if !merges_with_next {
            color_index += 1;
        }
        elements.push(Element {
            content: format!("{leading_padding}{}{trailing_padding}", rendered.content),
            foreground: NORD_FOREGROUNDS[theme_index],
            background: NORD_BACKGROUNDS[theme_index],
            original_index,
            merges_with_next,
        });
    }
    if elements.is_empty() {
        return String::new();
    }

    let rendered_index_by_original = elements
        .iter()
        .enumerate()
        .map(|(rendered_index, element)| (element.original_index, rendered_index))
        .collect::<HashMap<_, _>>();
    let mut flex_after_index = HashMap::<usize, usize>::new();
    let mut start_cap_before_index = HashMap::<usize, usize>::new();
    let mut segment_offset_by_index = HashMap::<usize, usize>::new();
    let mut leading_flex_count = 0;
    let mut total_flex_count = 0;
    let mut last_rendered_index = None;
    let mut pending_flex_count = 0;
    let mut segment_offset = 0;
    let mut has_rendered_segment = false;

    for (original_index, widget) in widgets.iter().enumerate() {
        if widget.kind == "flex-separator" {
            total_flex_count += 1;
            if let Some(last) = last_rendered_index {
                pending_flex_count += 1;
                *flex_after_index.entry(last).or_default() += 1;
            } else {
                leading_flex_count += 1;
            }
            continue;
        }
        let Some(&rendered_index) = rendered_index_by_original.get(&original_index) else {
            continue;
        };
        if !has_rendered_segment {
            start_cap_before_index.insert(rendered_index, segment_offset);
            pending_flex_count = 0;
            has_rendered_segment = true;
        } else if pending_flex_count > 0 {
            segment_offset += 1;
            start_cap_before_index.insert(rendered_index, segment_offset);
            pending_flex_count = 0;
        }
        segment_offset_by_index.insert(rendered_index, segment_offset);
        last_rendered_index = Some(rendered_index);
    }

    let mut result = FLEX_SENTINEL.repeat(leading_flex_count);
    let mut local_separator_index = 0;
    for (index, widget) in elements.iter().enumerate() {
        let next = elements.get(index + 1);
        let current_segment = *segment_offset_by_index.get(&index).unwrap_or(&0);
        let flex_count_after = *flex_after_index.get(&index).unwrap_or(&0);

        if let Some(start_segment) = start_cap_before_index.get(&index).copied() {
            let cap = cap_at(
                &settings.powerline.start_caps,
                global_cap_offset + start_segment,
            );
            if !cap.is_empty() {
                result.push_str(&fg(widget.background));
                result.push_str(cap);
                result.push_str("\x1b[39m");
            }
        }

        result.push_str(&fg(widget.foreground));
        result.push_str(&bg(widget.background));
        result.push_str(&widget.content);
        result.push_str("\x1b[49m\x1b[39m");

        if flex_count_after > 0 {
            let cap = cap_at(
                &settings.powerline.end_caps,
                global_cap_offset + current_segment,
            );
            if !cap.is_empty() {
                result.push_str(&fg(widget.background));
                result.push_str(cap);
                result.push_str("\x1b[39m");
            }
            result.push_str(&FLEX_SENTINEL.repeat(flex_count_after));
            continue;
        }

        if let Some(next) = next.filter(|_| !widget.merges_with_next) {
            let separator_index = global_separator_offset + local_separator_index;
            let separator_slot = separator_index % settings.powerline.separators.len();
            let separator = &settings.powerline.separators[separator_slot];
            let inverted = settings
                .powerline
                .separator_invert_background
                .get(separator_slot)
                .copied()
                .unwrap_or(false);
            result.push_str(&render_separator(widget, next, separator, inverted));
            local_separator_index += 1;
        }
    }

    let last_index = elements.len() - 1;
    if flex_after_index.get(&last_index).copied().unwrap_or(0) == 0 {
        let last = &elements[last_index];
        let current_segment = *segment_offset_by_index.get(&last_index).unwrap_or(&0);
        let cap = cap_at(
            &settings.powerline.end_caps,
            global_cap_offset + current_segment,
        );
        if !cap.is_empty() {
            result.push_str(&fg(last.background));
            result.push_str(cap);
            result.push_str("\x1b[39m");
        }
    }

    // ccstatusline 2.2.34 reserves RESERVED_COLUMNS at the right edge. An
    // unknown or zero detected width means no effective width; a detected
    // width at or below the reserve yields zero, which still truncates.
    let effective_width = detected_width
        .filter(|width| *width > 0)
        .map(|width| width.saturating_sub(RESERVED_COLUMNS));
    if total_flex_count > 0 {
        if let Some(width) = effective_width {
            let parts = result.split(FLEX_SENTINEL).collect::<Vec<_>>();
            let content_width = parts.iter().map(|part| visible_width(part)).sum::<usize>();
            let flex_count = parts.len().saturating_sub(1);
            let available = width.saturating_sub(content_width);
            let per_flex = available / flex_count.max(1);
            let remainder = available % flex_count.max(1);
            let mut expanded = parts.first().copied().unwrap_or_default().to_string();
            for (index, part) in parts.iter().skip(1).enumerate() {
                expanded.push_str(&" ".repeat(per_flex + usize::from(index < remainder)));
                expanded.push_str(part);
            }
            result = expanded;
        } else {
            result = result.replace(FLEX_SENTINEL, " ");
        }
    }

    if let Some(width) = effective_width {
        if visible_width(&result) > width {
            result = truncate_styled(&result, width);
        }
    }
    result
}

/// ccstatusline 2.2.30 resolvePaddingSides: the validator restricts the value
/// to `both`, `left`, or `right`, so any other string falls through to `both`.
fn padding_sides(settings: &Settings) -> (&str, &str) {
    match settings.default_padding_side.as_str() {
        "left" => (settings.default_padding.as_str(), ""),
        "right" => ("", settings.default_padding.as_str()),
        _ => (
            settings.default_padding.as_str(),
            settings.default_padding.as_str(),
        ),
    }
}

fn render_separator(previous: &Element, next: &Element, text: &str, inverted: bool) -> String {
    let same_background = previous.background == next.background;
    let (foreground, background) = if inverted {
        (
            if same_background {
                next.foreground
            } else {
                next.background
            },
            previous.background,
        )
    } else {
        (
            if same_background {
                previous.foreground
            } else {
                previous.background
            },
            next.background,
        )
    };
    format!(
        "{}{}{}\x1b[39m\x1b[49m",
        fg(foreground),
        bg(background),
        text
    )
}

fn cap_at(caps: &[String], index: usize) -> &str {
    if caps.is_empty() {
        ""
    } else {
        &caps[index % caps.len()]
    }
}

fn merges(widget: &WidgetItem) -> bool {
    widget.merge == Some(serde_json::Value::Bool(true))
}

/// ccstatusline canMergeWithNextRenderedWidget: a merge reaches the next
/// widget that renders something, carrying past an empty widget only when
/// that widget merges onward too; a flex separator ends it.
fn merge_reaches_next_rendered(
    widgets: &[WidgetItem],
    rendered: &[PreRendered],
    index: usize,
) -> bool {
    if !merges(&widgets[index]) {
        return false;
    }
    for (next, widget) in widgets.iter().enumerate().skip(index + 1) {
        if widget.kind == "flex-separator" {
            return false;
        }
        if rendered
            .get(next)
            .is_some_and(|entry| !entry.content.is_empty())
        {
            return true;
        }
        if !merges(widget) {
            return false;
        }
    }
    false
}

/// ccstatusline countSeparatorSlots: separators drawn on this line, which
/// merged neighbours do not use.
fn count_separator_slots(widgets: &[WidgetItem], rendered: &[PreRendered]) -> usize {
    let mut count = 0;
    let mut has_previous = false;
    let mut previous_merges = false;
    for (index, widget) in widgets.iter().enumerate() {
        if widget.kind == "flex-separator" {
            has_previous = false;
            previous_merges = false;
            continue;
        }
        if rendered
            .get(index)
            .is_none_or(|entry| entry.content.is_empty())
        {
            if !merges(widget) {
                previous_merges = false;
            }
            continue;
        }
        if has_previous && !previous_merges {
            count += 1;
        }
        has_previous = true;
        previous_merges = merges(widget);
    }
    count
}

fn count_cap_slots(widgets: &[WidgetItem], rendered: &[PreRendered]) -> usize {
    let mut has_segment = false;
    let mut pending_flex = false;
    let mut count = 0;
    for (index, widget) in widgets.iter().enumerate() {
        if widget.kind == "flex-separator" {
            if has_segment {
                pending_flex = true;
            }
            continue;
        }
        if rendered
            .get(index)
            .is_none_or(|entry| entry.content.is_empty())
        {
            continue;
        }
        if !has_segment {
            has_segment = true;
            count = 1;
        } else if pending_flex {
            count += 1;
            pending_flex = false;
        }
    }
    count
}

fn fg(Rgb(red, green, blue): Rgb) -> String {
    format!("\x1b[38;2;{red};{green};{blue}m")
}

fn bg(Rgb(red, green, blue): Rgb) -> String {
    format!("\x1b[48;2;{red};{green};{blue}m")
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn current_surface_cases() -> [(usize, &'static str); 6] {
        [
            (
                60,
                "85db9b22033ecdb9a06bfc913c2ad00da48d03ef46716215154bc83dafab35fa",
            ),
            (
                70,
                "dc98d6ea2db02a9473dfa2ae70bada173e5e06dcad31ec73a1b71564b39a5d28",
            ),
            (
                80,
                "28004278acff797a4006ab6b0e98ed05ca079a75f458ebaff39592c0153f5bf7",
            ),
            (
                100,
                "4f9059a10559a7ced3c0d3d32f1ded6ce9d306d70b2777b0936738f6d48eda9b",
            ),
            (
                120,
                "2e9cbbd8b9a8c1b7d004c9cdfb107756f440d195cac0ffa76d2005667d152ea2",
            ),
            (
                160,
                "fc1a39943d94ac45bd0707d159cece7ec6be523e0ce295485d778b1a11c8ca2b",
            ),
        ]
    }

    #[test]
    fn current_surface_matches_pinned_oracle_at_multiple_widths() {
        let settings: Settings =
            serde_json::from_str(include_str!("../tests/fixtures/settings.json")).unwrap();
        let status = StatusInput::parse(include_bytes!("../tests/fixtures/status.json")).unwrap();
        for (width, expected) in current_surface_cases() {
            let output = render(&settings, &status, Some(width)).unwrap();
            let actual = format!("{:x}", Sha256::digest(output.as_bytes()));
            assert_eq!(actual, expected, "oracle mismatch at width {width}");
        }
    }

    #[test]
    fn rich_git_intrinsic_matches_pinned_custom_command_oracle() {
        let settings: Settings =
            serde_json::from_str(include_str!("../tests/fixtures/settings-git-summary.json"))
                .unwrap();
        let status = StatusInput::parse(include_bytes!("../tests/fixtures/status.json")).unwrap();
        let cases = [
            (
                80,
                "28004278acff797a4006ab6b0e98ed05ca079a75f458ebaff39592c0153f5bf7",
            ),
            (
                131,
                "5c100ca4206c02099534b80e094e38386adb4032e07ab6f9338b91931a4f0084",
            ),
            (
                200,
                "2ae674a4e05f016b0a563b1c9138dac46ff48edecf9b18f1fea5c023d31a14d0",
            ),
        ];

        for (width, expected) in cases {
            let output = render(&settings, &status, Some(width)).unwrap();
            let actual = format!("{:x}", Sha256::digest(output.as_bytes()));
            assert_eq!(
                actual, expected,
                "rich Git oracle mismatch at width {width}"
            );
        }
    }

    #[test]
    fn v4_fixtures_match_the_pinned_oracle() {
        let status = StatusInput::parse(include_bytes!("../tests/fixtures/status.json")).unwrap();
        // A load-time 3->4 migration and a full TUI save (materialized
        // defaultPaddingSide and cache TTLs) render exactly like the v3
        // fixture, so they share its oracle hashes.
        let standard_cases = current_surface_cases();
        let fixtures: [(&str, Settings); 2] = [
            (
                "settings-v4.json",
                serde_json::from_str(include_str!("../tests/fixtures/settings-v4.json")).unwrap(),
            ),
            (
                "settings-v4-saved.json",
                serde_json::from_str(include_str!("../tests/fixtures/settings-v4-saved.json"))
                    .unwrap(),
            ),
        ];
        for (name, settings) in &fixtures {
            for (width, expected) in standard_cases {
                let output = render(settings, &status, Some(width)).unwrap();
                let actual = format!("{:x}", Sha256::digest(output.as_bytes()));
                assert_eq!(actual, expected, "{name} oracle mismatch at width {width}");
            }
        }

        let intrinsic: Settings = serde_json::from_str(include_str!(
            "../tests/fixtures/settings-v4-git-summary.json"
        ))
        .unwrap();
        for (width, expected) in [
            (
                80,
                "28004278acff797a4006ab6b0e98ed05ca079a75f458ebaff39592c0153f5bf7",
            ),
            (
                131,
                "5c100ca4206c02099534b80e094e38386adb4032e07ab6f9338b91931a4f0084",
            ),
            (
                200,
                "2ae674a4e05f016b0a563b1c9138dac46ff48edecf9b18f1fea5c023d31a14d0",
            ),
        ] {
            let output = render(&intrinsic, &status, Some(width)).unwrap();
            let actual = format!("{:x}", Sha256::digest(output.as_bytes()));
            assert_eq!(
                actual, expected,
                "v4 intrinsic oracle mismatch at width {width}"
            );
        }

        // The status fixture's working directory is not a repository, so the
        // migrated `hide: "no-git"` list drops the git-branch segment.
        let hidden: Settings = serde_json::from_str(include_str!(
            "../tests/fixtures/settings-v4-hide-nogit.json"
        ))
        .unwrap();
        for (width, expected) in [
            (
                60,
                "d7f7a203ec2eef601936455943f6619845ec53681981256accac19e0a3c54925",
            ),
            (
                70,
                "85834ae1baee912976eb25649ca474a61b043f282442d7c308212919c7035e6e",
            ),
            (
                80,
                "14756d79bbd031dec9db0df368d5090f66b8bc27ce1f7d27c8567707b9ddd104",
            ),
            (
                100,
                "f337cf98dacfe2f28c116690bfcad6276675ca749a7a197fb76ba1b5dcb7e116",
            ),
            (
                120,
                "a2a6a706ef8c3450f9d9baac6bfff70a53b963f6ca0af0b6f39e10cf106c6dac",
            ),
            (
                160,
                "ea0b3f42368f7ba8908cfcb9b19b308de07888401e2ba5810ac4ec8420f5c86a",
            ),
        ] {
            let output = render(&hidden, &status, Some(width)).unwrap();
            let actual = format!("{:x}", Sha256::digest(output.as_bytes()));
            assert_eq!(
                actual, expected,
                "hide no-git oracle mismatch at width {width}"
            );
        }
    }

    #[test]
    fn spaces_after_nerd_font_icons_become_en_spaces() {
        let icon = '\u{e62b}';
        let separator = '\u{e0b0}';
        assert_eq!(
            replace_spaces_for_output(&format!("{icon} N")),
            format!("{icon}\u{2002}N")
        );
        assert_eq!(
            replace_spaces_for_output(&format!("{icon}\x1b[39m\x1b[49m N")),
            format!("{icon}\x1b[39m\x1b[49m\u{2002}N")
        );
        assert_eq!(
            replace_spaces_for_output(&format!("{icon}\x1b]8;;https://e\x07 N")),
            format!("{icon}\x1b]8;;https://e\x07\u{2002}N")
        );
        assert_eq!(
            replace_spaces_for_output(&format!("{separator} N {icon}  x")),
            format!("{separator}\u{a0}N\u{a0}{icon}\u{2002}\u{a0}x")
        );
    }

    #[test]
    fn usage_layout_matches_the_pinned_oracle() {
        let settings: Settings =
            serde_json::from_str(include_str!("../tests/fixtures/settings-v4-usage.json")).unwrap();
        let transcript = format!(
            "{}/tests/fixtures/usage-transcript.jsonl",
            env!("CARGO_MANIFEST_DIR")
        );
        let status = StatusInput::parse(
            include_str!("../tests/fixtures/status-usage.json")
                .replace("TRANSCRIPT", &transcript)
                .as_bytes(),
        )
        .unwrap();
        // The fixture's reset times lie far in the past and future, so the
        // time cursor sits at the window's end and start whatever the clock.
        for (width, expected) in [
            (
                60,
                "dc30fac19fb3dfde286b18c1669c0deec88b3d5c7ea59d3a8791c9dfaad26e82",
            ),
            (
                100,
                "d16f570cdd1e24fe058bbcd737db3c9f2edbb334cf0da99dc66c5468f86558cf",
            ),
            (
                160,
                "c54c0f5bdf41b0836c92f80a4de136acfc325c62b6f6847e22785f7359c61f10",
            ),
        ] {
            let output = render(&settings, &status, Some(width)).unwrap();
            let actual = format!("{:x}", Sha256::digest(output.as_bytes()));
            assert_eq!(
                actual, expected,
                "usage layout oracle mismatch at width {width}"
            );
        }
    }

    #[test]
    fn merged_widgets_share_a_color_and_skip_the_separator() {
        let mut settings: Settings =
            serde_json::from_str(include_str!("../tests/fixtures/settings-v4-usage.json")).unwrap();
        settings.lines.truncate(1);
        let status = StatusInput::parse(
            br#"{"vim":{"mode":"NORMAL"},"model":"Opus","effort":{"level":"high"}}"#,
        )
        .unwrap();
        let output = render(&settings, &status, Some(200)).unwrap();
        // Model merges into thinking effort: one background, no separator.
        let model = output.find("Opus").unwrap();
        let effort = output[model..].find("high").unwrap() + model;
        assert!(!output[model..effort].contains('\u{e0b8}'));
        assert_eq!(output[model..effort].matches("\x1b[48;2;").count(), 1);
    }

    #[test]
    fn nerd_font_vim_icon_matches_the_pinned_oracle() {
        let mut settings: Settings =
            serde_json::from_str(include_str!("../tests/fixtures/settings.json")).unwrap();
        let status = StatusInput::parse(include_bytes!("../tests/fixtures/status.json")).unwrap();
        let metadata = &mut settings.lines[0][0].metadata;
        metadata.insert("format".into(), "icon".into());
        metadata.insert("nerdFont".into(), "true".into());
        let output = render(&settings, &status, Some(120)).unwrap();
        assert!(output.contains("\u{e62b}\u{2002}"));
        assert_eq!(
            format!("{:x}", Sha256::digest(output.as_bytes())),
            "a0053ad29a44c7614ea6f1dc31094bf51ff58ba1bee53bfbeb688afa18f2e1b0"
        );
    }

    #[test]
    fn one_sided_default_padding_matches_the_pinned_oracle() {
        let base: Settings =
            serde_json::from_str(include_str!("../tests/fixtures/settings-v4.json")).unwrap();
        let status = StatusInput::parse(include_bytes!("../tests/fixtures/status.json")).unwrap();
        let cases = [
            (
                "left",
                [
                    (
                        60,
                        "0b921f51339ab7d9573503bf121c7c1a112f6c0c0bef38a48719441932983a00",
                    ),
                    (
                        80,
                        "3facbb6c7b32e31b281f25e4b65a601e5f2270ac32f8529186c2cc7e32b64e3c",
                    ),
                    (
                        160,
                        "5138ba324f70c1e4c0bdb899773d319167d31f24ccc907e89c2f79e2f8458a9b",
                    ),
                ],
            ),
            (
                "right",
                [
                    (
                        60,
                        "9be5c1d8742b05cbeebcc9ec775da81405efcf68b1ac921cbdc28e628d605835",
                    ),
                    (
                        80,
                        "1d98794a0ada86e9bd18d78ff53384ac8b626430fd1b129bd5484768c1061a58",
                    ),
                    (
                        160,
                        "45e674e2fc31df06f0e7cf00a9b0b9910c901b5b5c4d3894987fdeb649ee6509",
                    ),
                ],
            ),
        ];
        for (side, hashes) in cases {
            let mut settings = base.clone();
            settings.default_padding_side = side.to_string();
            for (width, expected) in hashes {
                let output = render(&settings, &status, Some(width)).unwrap();
                let actual = format!("{:x}", Sha256::digest(output.as_bytes()));
                assert_eq!(
                    actual, expected,
                    "padding side {side} oracle mismatch at width {width}"
                );
            }
        }
    }
}
