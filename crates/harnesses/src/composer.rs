use crate::codex_setup::{
    CODEX_STATUSLINE_DOUBLE_MARK, CODEX_STATUSLINE_MODEL_MARK, CODEX_STATUSLINE_SEAT_MARK,
};

/// The composer portion recognized in a rendered terminal capture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComposerRegion {
    Recognized(String),
    Unrecognized,
}

/// Extract composer text up to the caret from a rendered terminal capture.
#[must_use]
pub fn composer_region(capture: &str, cursor_x: u32, cursor_y: u32) -> ComposerRegion {
    rendered_composer(capture, cursor_x, cursor_y)
        .map_or(ComposerRegion::Unrecognized, ComposerRegion::Recognized)
}

fn rendered_composer(capture: &str, cursor_x: u32, cursor_y: u32) -> Option<String> {
    let lines: Vec<&str> = capture.lines().collect();
    if let Some(found) = copilot_v1_composer(&lines) {
        // BRAKE, not a policy: a frame with a running activity is never read
        // as a composer, by this or any later recognizer (F210).
        if found.activity {
            return None;
        }
        return clip_payload(
            found.payload,
            found.row,
            found.first_column,
            cursor_x,
            cursor_y,
        );
    }

    for (row, line) in lines.iter().enumerate().rev() {
        let trimmed = line.trim();
        if let Some(inner) = trimmed
            .strip_prefix('╰')
            .and_then(|inner| inner.strip_suffix('╯'))
        {
            let leading = line.chars().position(|ch| ch == '╰')?;
            let left_rules = inner.chars().take_while(|ch| *ch == '─').count();
            let after_rules: String = inner.chars().skip(left_rules).collect();
            let spacing = after_rules
                .chars()
                .take_while(|ch| ch.is_whitespace())
                .count();
            let payload: String = after_rules
                .chars()
                .skip(spacing)
                .collect::<String>()
                .trim_end_matches('─')
                .trim_end()
                .to_string();
            if payload.is_empty() && usize::try_from(cursor_y).ok()? == row {
                return Some(String::new());
            }
            let first_column = leading + 1 + left_rules + spacing;
            if let Some(clipped) = clip_payload(&payload, row, first_column, cursor_x, cursor_y) {
                return Some(clipped);
            }
        }
    }

    let rules: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(row, line)| is_plain_rule(line).then_some(row))
        .collect();
    for pair in (1..rules.len()).rev() {
        let lower = rules[pair - 1];
        let upper = rules[pair];
        let interior = &lines[lower + 1..upper];
        if interior
            .first()
            .is_some_and(|line| line.trim_start().starts_with('❯'))
        {
            return clip_multiline(interior, lower + 1, cursor_x, cursor_y);
        }
    }

    if let Some(prompt) = lines
        .iter()
        .enumerate()
        .rev()
        .find(|(_, line)| line.trim_start().starts_with('›'))
    {
        let trailing = &lines[prompt.0 + 1..];
        if trailing.iter().any(|line| is_codex_footer(line)) {
            return clip_multiline(&lines[prompt.0..prompt.0 + 1], prompt.0, cursor_x, cursor_y);
        }
    }

    let prompt = lines
        .iter()
        .enumerate()
        .rev()
        .find(|(_, line)| line.trim_start().starts_with('❯'))?;
    let trailing = &lines[prompt.0 + 1..];
    if !trailing.iter().any(|line| is_copilot_footer(line)) {
        return None;
    }
    let composer_end = trailing
        .iter()
        .position(|line| is_copilot_footer(line))
        .map_or(lines.len(), |offset| prompt.0 + 1 + offset);
    clip_multiline(&lines[prompt.0..composer_end], prompt.0, cursor_x, cursor_y)
}

/// Copilot's `╻▄▄` / `┃` / `╹▀▀` composer box.
struct CopilotBox<'a> {
    row: usize,
    first_column: usize,
    payload: &'a str,
    /// A running activity (`◉ Compacting conversation history (1s)`) sits
    /// above the cwd row while the box stays empty (F210).
    activity: bool,
}

/// Every glyph in Copilot 1.0.114's spinner tables (`cli-main.js`: `frames`
/// `[∙ ◉ ◎]`, `pulseFrames` `[● ◉ ◎ ○ ◎ ◉]`, `framesAltScreen`
/// `[∙ ∘ ○ ◎ ◉ ◎ ○ ∘]`). A live `/compact` cycled through `● ◉ ◎ ○` (F210 r2).
const COPILOT_SPINNER_FRAMES: [char; 6] = ['∙', '∘', '●', '◉', '◎', '○'];

/// An activity row: a spinner frame at column 0, a space, then text. Copilot
/// indents transcript rows (` ● DONE`), so a column-0 frame is never one.
fn is_copilot_activity_row(line: &str) -> bool {
    let mut chars = line.chars();
    chars
        .next()
        .is_some_and(|glyph| COPILOT_SPINNER_FRAMES.contains(&glyph))
        && chars.next() == Some(' ')
        && !chars.as_str().trim().is_empty()
}

fn copilot_v1_composer<'a>(lines: &'a [&'a str]) -> Option<CopilotBox<'a>> {
    for (top_row, window) in lines.windows(3).enumerate().rev() {
        if !is_copilot_box_rule(window[0], '╻', '▄')
            || !is_copilot_box_rule(window[2], '╹', '▀')
            || !lines[top_row + 3..]
                .iter()
                .take(2)
                .any(|line| is_copilot_footer(line))
        {
            continue;
        }

        let line = window[1];
        let trimmed = line.trim_start();
        let Some(after_border) = trimmed.strip_prefix('┃') else {
            continue;
        };
        let leading = line.chars().count() - trimmed.chars().count();
        let (payload, padding) = after_border.chars().next().map_or((after_border, 0), |ch| {
            if ch.is_whitespace() {
                (&after_border[ch.len_utf8()..], 1)
            } else {
                (after_border, 0)
            }
        });
        return Some(CopilotBox {
            row: top_row + 1,
            first_column: leading + 1 + padding,
            payload,
            activity: lines[top_row.saturating_sub(2)..top_row]
                .iter()
                .any(|line| is_copilot_activity_row(line)),
        });
    }
    None
}

fn is_copilot_box_rule(line: &str, corner: char, fill: char) -> bool {
    let Some(rule) = line.trim().strip_prefix(corner) else {
        return false;
    };
    rule.chars().count() >= 8 && rule.chars().all(|ch| ch == fill)
}

fn clip_multiline(
    lines: &[&str],
    start_row: usize,
    cursor_x: u32,
    cursor_y: u32,
) -> Option<String> {
    let active = usize::try_from(cursor_y).ok()?.checked_sub(start_row)?;
    if active >= lines.len() {
        return None;
    }
    let mut clipped: Vec<String> = lines.iter().map(|line| (*line).to_string()).collect();
    clipped[active] = take_chars(&clipped[active], usize::try_from(cursor_x).ok()?);
    if let Some(first) = clipped.first_mut() {
        *first = strip_prompt(first);
    }
    Some(clipped.join("\n"))
}

fn clip_payload(
    payload: &str,
    row: usize,
    first_column: usize,
    cursor_x: u32,
    cursor_y: u32,
) -> Option<String> {
    if usize::try_from(cursor_y).ok()? != row {
        return None;
    }
    let column = usize::try_from(cursor_x).ok()?.checked_sub(first_column)?;
    Some(take_chars(payload, column))
}

fn take_chars(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

fn strip_prompt(line: &str) -> String {
    let trimmed = line.trim_start();
    ['❯', '›']
        .into_iter()
        .find_map(|prompt| trimmed.strip_prefix(prompt))
        .map_or_else(|| line.to_string(), |rest| rest.trim_start().to_string())
}

fn is_plain_rule(line: &str) -> bool {
    const BOX: [char; 20] = [
        '┌', '┐', '└', '┘', '├', '┤', '┬', '┴', '┼', '╭', '╮', '╰', '╯', '╠', '╣', '╦', '╩', '╬',
        '│', '║',
    ];
    !line.chars().any(|ch| BOX.contains(&ch))
        && line
            .split(|ch| ch != '─')
            .any(|run| run.chars().count() >= 8)
}

fn is_copilot_footer(line: &str) -> bool {
    let lower = line.trim().to_lowercase();
    lower.starts_with("/ commands")
        || is_copilot_sidebar_hint(&lower)
        || lower.starts_with("@ files · # issues")
        || lower.contains("esc interrupt")
        || lower.contains("context")
}

/// Copilot's hint row: `← open sidebar · / commands · ? help · tab next tab`,
/// which 1.0.114 renders with mode segments in between
/// (`← open sidebar · Interactive · Allow All · / commands · …`) and an
/// update notice can precede (`v1.0.82 downloaded · run /restart to apply ·
/// ← open sidebar · …`). Without a right-aligned `… context` it was the only
/// footer row, and an exact-prefix match missed it, so every control was held
/// `unrecognized` (F210). Each hint is a whole `·` segment, so prose that
/// mentions them is not a footer.
fn is_copilot_sidebar_hint(lower: &str) -> bool {
    let segments: Vec<&str> = lower.split('·').map(str::trim).collect();
    ["← open sidebar", "/ commands", "? help"]
        .iter()
        .all(|hint| segments.contains(hint))
}

/// The parts of a Codex footer line.
#[derive(Debug, PartialEq, Eq)]
pub struct CodexFooter<'a> {
    /// The model's first word, when the line shows it.
    pub model: Option<&'a str>,
    /// The cwd, when the footer shows a path.
    pub cwd: Option<&'a str>,
}

/// Codex renders `<model> <effort> · <cwd>` under its prompt, and since 0.164
/// `<model> <effort> · <cwd> · <session title>`. ONE definition for readiness,
/// model/cwd extraction and composer recognition: two copies once disagreed
/// (the composer copy required `~/`, so a seat with a cwd outside `$HOME` was
/// held `unrecognized` forever — 2026-09-08, pane %4409), and reading only the
/// text after the LAST `·` took the title for the cwd (2026-10-24, pane %100).
///
/// The model is the first segment's first word; the cwd is the first later
/// segment that is a path, so a title after it — even one containing `·` or
/// shaped like a path — is never read as data. A usage segment
/// (`85% context left`) also marks a footer, without a cwd.
///
/// The first segment is exactly `<model> <effort>`: Codex's quota warning
/// `⚠ 5h limit: 49% left · resets at 12:33 AM on 27 Oct · /status` has the
/// rest of a footer's shape and was read as model `⚠`, cwd `/status`
/// (2026-10-26, pane %53). Every recorded footer has a two-word head, so a
/// longer one reads unrecognized rather than misread.
///
/// pij's own status line (#373, `crates/cli/src/codex_statusline.rs`) replaces
/// that footer: `<dir> ⎇ <branch> ⛓ <seat> • <model> <effort> <state> …`.
/// See [`parse_pij_footer`]. When that provider stops, Codex draws a
/// failure line in its place: see [`parse_statusline_failure_footer`].
#[must_use]
pub fn parse_codex_footer(line: &str) -> Option<CodexFooter<'_>> {
    parse_default_codex_footer(line)
        .or_else(|| parse_pij_footer(line))
        .or_else(|| parse_statusline_failure_footer(line))
}

/// What Codex (0.178) draws where a stopped status line provider's line was,
/// strings from its binary. A provider that misses Codex's 5 s read three
/// times is stopped for the rest of the session (a paged-out provider on a
/// swapping machine, 2026-12-17, pane %1748), and every delivery was held
/// `unrecognized`. Delivery must not depend on the status line being healthy,
/// so these are footers too, naming no model and no cwd.
const CODEX_STATUSLINE_FAILURES: [&str; 3] = [
    "Status line timed out",
    "Status line failed",
    "Status line unavailable",
];

fn parse_statusline_failure_footer(line: &str) -> Option<CodexFooter<'static>> {
    let (head, tail) = line.trim().split_once('·')?;
    (CODEX_STATUSLINE_FAILURES.contains(&head.trim()) && tail.trim() == "/statusline").then_some(
        CodexFooter {
            model: None,
            cwd: None,
        },
    )
}

/// pij's Codex status line. Codex wraps it at its segments, and past three
/// rows cuts it with `…` (Codex 0.177.4, recorded 2026-12-15): at 80 columns
/// the model shares the seat's row, at 60 it wraps to the next row, at 57 it
/// is cut. So the row carrying the pij segment (a whole-word seat mark with a
/// word after it, or the double mark) is the footer, and the model is the
/// first word after the model mark when that row shows one. It shows a folder
/// name, never a path, so it names no cwd. [`codex_footer_model`] reads a
/// model wrapped onto the next row.
fn parse_pij_footer(line: &str) -> Option<CodexFooter<'_>> {
    let start = pij_segment(line)?;
    let model = line[start..]
        .split_once(CODEX_STATUSLINE_MODEL_MARK)
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .filter(|word| *word != "…");
    Some(CodexFooter { model, cwd: None })
}

/// The byte offset of the pij segment in `line`.
fn pij_segment(line: &str) -> Option<usize> {
    if let Some(start) = line.find(CODEX_STATUSLINE_DOUBLE_MARK) {
        return Some(start);
    }
    let mut offset = 0;
    for word in line.split(' ') {
        let start = offset;
        offset += word.len() + 1;
        if word == CODEX_STATUSLINE_SEAT_MARK {
            let after = line.get(offset..).unwrap_or_default();
            return after
                .split_whitespace()
                .next()
                .is_some_and(|seat| seat != CODEX_STATUSLINE_MODEL_MARK)
                .then_some(start);
        }
    }
    None
}

/// The model the last Codex footer in `text` shows, read across pij's
/// status line wrapping between its model mark and the model (60 columns,
/// recorded 2026-12-15). `None` when the footer was cut before the model.
#[must_use]
pub fn codex_footer_model(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let (row, footer) = lines
        .iter()
        .enumerate()
        .rev()
        .find_map(|(row, line)| parse_codex_footer(line).map(|footer| (row, footer)))?;
    if let Some(model) = footer.model {
        return Some(model.to_string());
    }
    let start = pij_segment(lines[row])?;
    let mut words = std::iter::once(&lines[row][start..])
        .chain(
            lines[row + 1..]
                .iter()
                .copied()
                .take_while(|line| !line.trim().is_empty() && !is_codex_hint(line)),
        )
        .flat_map(str::split_whitespace)
        .skip_while(|word| *word != CODEX_STATUSLINE_MODEL_MARK)
        .skip(1);
    words.next().filter(|word| *word != "…").map(str::to_string)
}

/// Codex's key-hint row under the footer: `← for agents · ? for shortcuts`,
/// narrowed to `← for agents`, or `? for shortcuts` alone.
fn is_codex_hint(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with('←') || trimmed.starts_with("? for shortcuts")
}

fn parse_default_codex_footer(line: &str) -> Option<CodexFooter<'_>> {
    let mut segments = line.split('·').map(str::trim);
    let mut head = segments.next()?.split_whitespace();
    let model = head.next()?;
    head.next()?;
    if head.next().is_some() {
        return None;
    }
    let mut usage = false;
    for segment in segments {
        if segment.starts_with('/') || segment.starts_with("~/") {
            return Some(CodexFooter {
                model: Some(model),
                cwd: Some(segment),
            });
        }
        usage |= segment.contains(" context") || segment.contains(" tokens");
    }
    usage.then_some(CodexFooter {
        model: Some(model),
        cwd: None,
    })
}

pub(crate) fn is_codex_footer(line: &str) -> bool {
    parse_codex_footer(line).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter_capture(recorded: &str) -> String {
        recorded.lines().collect::<Vec<_>>().join("\n")
    }

    fn framed(composer: &str) -> String {
        format!("transcript\n────────────\n❯ {composer}\n────────────")
    }

    #[test]
    fn live_recorded_layouts_recognize_the_cursor_composer() {
        let fixtures = [
            (
                "OMP recorded 2026-08-31 from pane %1985",
                include_str!("../tests/fixtures/2026-08-31-omp-pane-1985.txt"),
                2,
                43,
                ComposerRegion::Recognized(String::new()),
            ),
            (
                "Claude recorded 2026-08-31 from pane %1973",
                include_str!("../tests/fixtures/2026-08-31-claude-pane-1973.txt"),
                2,
                42,
                ComposerRegion::Recognized(String::new()),
            ),
        ];
        for (provenance, capture, cursor_x, cursor_y, expected) in fixtures {
            assert_eq!(
                composer_region(&adapter_capture(capture), cursor_x, cursor_y),
                expected,
                "{provenance}"
            );
        }
    }

    #[test]
    fn live_copilot_v1_box_is_recognized_without_prompt_marker() {
        let capture = include_str!("../tests/fixtures/2026-08-31-copilot-v1.0.82-pane-1962.txt");
        assert_eq!(
            composer_region(&adapter_capture(capture), 2, 42),
            ComposerRegion::Recognized(String::new()),
            "Copilot v1.0.82 recorded 2026-08-31 from pane %1962"
        );
    }

    #[test]
    fn copilot_v1_0_84_captured_idle_footer_is_recognized() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/2026-09-05-copilot-v1.0.84-smoke03.json"
        ))
        .expect("captured Copilot fixture is valid JSON");
        let capture = fixture["terminal"]
            .as_str()
            .expect("fixture retains the actual terminal capture");
        let footer = capture.lines().last().expect("capture contains a footer");
        assert!(
            is_copilot_footer(footer),
            "Copilot v1.0.84-0 smoke03 captured idle footer: {footer:?}"
        );
    }

    #[test]
    fn copilot_v1_0_84_captured_draft_footer_is_recognized() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/2026-09-05-copilot-v1.0.84-live06-draft.json"
        ))
        .expect("captured Copilot fixture is valid JSON");
        let capture = fixture["terminal"]
            .as_str()
            .expect("fixture retains the actual terminal capture");
        let footer = capture.lines().last().expect("capture contains a footer");
        assert!(
            is_copilot_footer(footer),
            "Copilot v1.0.84-0 live06 captured draft footer: {footer:?}"
        );
    }

    #[test]
    fn copilot_v1_0_84_live08_paired_capture_recognizes_full_draft() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/2026-09-05-copilot-v1.0.84-live06-draft.json"
        ))
        .expect("captured Copilot fixture is valid JSON");
        assert!(
            fixture["cursor"].is_null(),
            "live08 cursor must not be attached to the original live06 frame"
        );
        let follow_up = &fixture["follow_up"];
        let frame = &follow_up["pane_capture"];
        let capture = frame["terminal"]
            .as_str()
            .expect("follow-up retains its own unjoined terminal frame");
        let cursor_x = u32::try_from(frame["cursor_x"].as_u64().expect("measured cursor x"))
            .expect("cursor x fits u32");
        let cursor_y = u32::try_from(frame["cursor_y"].as_u64().expect("measured cursor y"))
            .expect("cursor y fits u32");
        let draft = follow_up["draft"]
            .as_str()
            .expect("expected draft comes from the live08 typing witness");
        assert_eq!(
            composer_region(capture, cursor_x, cursor_y),
            ComposerRegion::Recognized(draft.to_owned()),
            "Copilot v1.0.84-0 live08 accepted frame at its measured cursor"
        );
    }

    #[test]
    fn copilot_footer_preserves_existing_variants() {
        for footer in [
            "/ commands · ? help",
            "esc interrupt",
            "Claude Opus 5 · 1M context",
        ] {
            assert!(is_copilot_footer(footer), "existing footer: {footer:?}");
        }
    }

    #[test]
    fn copilot_footer_rejects_command_help_in_prose() {
        assert!(!is_copilot_footer(
            "Use / commands to open the menu and ? help for documentation."
        ));
    }

    #[test]
    fn copilot_footer_rejects_draft_help_in_prose_or_partial_hints() {
        for line in [
            "See @ files · # issues for details.",
            "@ files",
            "# issues",
            "@ files # issues",
            "@ files · # issue",
            "# issues · @ files",
        ] {
            assert!(!is_copilot_footer(line), "not a draft footer: {line:?}");
        }
    }

    #[test]
    fn copilot_v1_box_clips_typed_text_at_the_cursor() {
        let capture = [
            "╻▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄▄",
            "┃ hello suggestion",
            "╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀",
            "v1.0.82 · / commands · context",
        ]
        .join("\n");
        assert_eq!(
            composer_region(&capture, 7, 1),
            ComposerRegion::Recognized("hello".to_string())
        );
    }

    #[test]
    fn garbage_layout_is_unrecognized() {
        assert_eq!(
            composer_region("ordinary shell output", 1, 0),
            ComposerRegion::Unrecognized
        );
    }

    #[test]
    fn cursor_clips_suggestion_text_to_the_right() {
        assert_eq!(
            composer_region(&framed("hello suggested-text"), 7, 2),
            ComposerRegion::Recognized("hello".to_string())
        );
    }

    #[test]
    fn cursor_outside_recognized_region_is_unrecognized() {
        assert_eq!(
            composer_region(&framed("hello"), 0, 0),
            ComposerRegion::Unrecognized
        );
    }

    #[test]
    fn omp_inline_composer_is_clipped_at_the_measured_cursor() {
        assert_eq!(
            composer_region("╰─ hello suggested-text ─╯", 8, 0),
            ComposerRegion::Recognized("hello".to_string())
        );
        assert_eq!(
            composer_region("╰─     ─╯", 3, 0),
            ComposerRegion::Recognized(String::new())
        );
    }

    #[test]
    fn rounded_border_above_cursor_does_not_hide_later_composer() {
        let capture = concat!(
            "╰──────────┴──────────╯\n",
            "status text\n",
            "────────────────\n",
            "❯ \n",
            "────────────────",
        );
        assert_eq!(
            composer_region(capture, 2, 3),
            ComposerRegion::Recognized(String::new()),
            "a non-composer rounded border must not stop the scan before the cursor's composer"
        );
    }

    #[test]
    fn decorative_blank_rule_region_is_not_an_idle_composer() {
        let capture = concat!(
            "╭────────────╮\n",
            "│ status box │\n",
            "╰────────────╯\n",
            "────────────────\n",
            "                \n",
            "────────────────",
        );
        assert_eq!(
            composer_region(capture, 2, 4),
            ComposerRegion::Unrecognized,
            "blank decoration without a prompt or harness footer cannot authorize staging"
        );
    }

    #[test]
    fn current_codex_prompt_and_footer_identify_the_composer() {
        let blank = concat!(
            "╭─ OpenAI Codex ─╮\n",
            "│ model: gpt-5.6 │\n",
            "╰────────────────╯\n",
            "\n",
            "› Use /skills to list available skills\n",
            "\n",
            "  gpt-5.6-sol xhigh · ~/pi-hacking/pij",
        );
        assert_eq!(
            composer_region(blank, 2, 4),
            ComposerRegion::Recognized(String::new())
        );

        let draft = blank.replace("› Use /skills to list available skills", "› human draft");
        assert_eq!(
            composer_region(&draft, 13, 4),
            ComposerRegion::Recognized("human draft".to_string())
        );
    }

    #[test]
    fn markdown_table_borders_are_not_composer_rules() {
        let capture = [
            "transcript",
            "┌────────────┬────────────┐",
            "│ table data │ more data │",
            "└────────────┴────────────┘",
            "────────────",
            "❯ hello",
            "────────────",
        ]
        .join("\n");
        assert_eq!(
            composer_region(&capture, 7, 5),
            ComposerRegion::Recognized("hello".to_string())
        );
    }

    #[test]
    fn copilot_footer_is_excluded_from_composer_text() {
        let capture = "❯ keepmeposted\n/ commands · context";
        assert_eq!(
            composer_region(capture, 14, 0),
            ComposerRegion::Recognized("keepmeposted".to_string())
        );
    }
}

#[cfg(test)]
mod codex_0_153_4 {
    use super::{ComposerRegion, composer_region};

    /// Recorded 2026-09-08 from pane %4409, Codex CLI 0.153.4, cursor (2, 50).
    /// The cwd is an absolute path outside `$HOME`; the composer's private
    /// footer rule required `~/`, so every delivery was held `unrecognized`
    /// (job 4864, 19+ retries).
    #[test]
    fn codex_0_153_4_absolute_cwd_footer_is_recognized() {
        let capture = include_str!("../tests/fixtures/2026-09-08-codex-v0.153.4-pane-4409.txt");
        assert_eq!(
            composer_region(capture, 2, 50),
            ComposerRegion::Recognized(String::new())
        );
        let draft = capture.replace("› Ask Codex to do anything", "› human draft");
        assert_eq!(
            composer_region(&draft, 13, 50),
            ComposerRegion::Recognized("human draft".to_string())
        );
    }
}

#[cfg(test)]
mod codex_0_164 {
    use super::{ComposerRegion, composer_region, is_codex_footer};

    /// Recorded 2026-10-24 from pane %100, Codex CLI 0.164, bottom lines only,
    /// cursor (2, 3). The footer gained a trailing session title
    /// (`<model> <effort> · <cwd> · <title>`); reading only the text after the
    /// LAST `·` saw the title, not the cwd, so every delivery to the seat was
    /// held `unrecognized`.
    const CAPTURE: &str = include_str!("../tests/fixtures/2026-10-24-codex-v0.164-pane-100.txt");

    #[test]
    fn codex_0_164_titled_footer_is_recognized() {
        assert_eq!(
            composer_region(CAPTURE, 2, 3),
            ComposerRegion::Recognized(String::new()),
            "idle empty composer"
        );
        let draft = CAPTURE.replace("› Ask Codex to do anything", "› human draft");
        assert_eq!(
            composer_region(&draft, 13, 3),
            ComposerRegion::Recognized("human draft".to_string()),
            "a draft is recognized, so it is held composer-busy, not unrecognized"
        );
    }

    #[test]
    fn titled_footer_variants_are_footers() {
        for footer in [
            "  GPT-6.1-Sol high · ~/github/novels · Adopt seat and wait",
            "  gpt-6-astra high · /private/tmp/scratch · Adopt seat and wait",
            "  gpt-6-astra high · ~/github/novels · Title · with a dot",
            "  gpt-6-astra high · ~/github/novels · /review the diff",
        ] {
            assert!(is_codex_footer(footer), "{footer:?}");
        }
    }

    #[test]
    fn codex_hint_line_is_not_a_footer() {
        let hint = CAPTURE
            .lines()
            .last()
            .expect("fixture ends with the hint line");
        assert!(!is_codex_footer(hint), "{hint:?}");
    }

    /// rk-0001: a transcript line shaped like a footer above the prompt does not
    /// make the composer recognisable; only a footer after the prompt does.
    #[test]
    fn transcript_line_above_the_prompt_is_not_the_footer() {
        let capture = "ran it high · ~/github/novels · done\n\n› human draft\n";
        assert_eq!(
            composer_region(capture, 13, 2),
            ComposerRegion::Unrecognized
        );
    }
}

#[cfg(test)]
mod codex_0_164_warning_lines {
    use super::{ComposerRegion, composer_region, is_codex_footer};

    /// Recorded 2026-10-26 from pane %53 (a daemon-hosted Codex 0.164 seat),
    /// bottom lines only, cursor (2, 2). Codex prints a right-aligned quota
    /// warning above the prompt and a warnings count on the hint line.
    const DAEMON_HOSTED: &str =
        include_str!("../tests/fixtures/2026-10-26-codex-v0.164-pane-53.txt");
    /// Recorded 2026-10-28 from pane %113 (an in-process Codex 0.164 seat with
    /// a session title), bottom lines only, cursor (2, 0).
    const TITLED: &str = include_str!("../tests/fixtures/2026-10-28-codex-v0.164-pane-113.txt");

    /// The quota warning has `·` segments and a `/`-word, the shape a footer
    /// has; read as one it named model `⚠` and cwd `/status` (plan 181).
    #[test]
    fn quota_warning_line_is_not_a_footer() {
        let warning = DAEMON_HOSTED
            .lines()
            .next()
            .expect("fixture starts with the warning line");
        assert!(warning.contains("5h limit"), "{warning:?}");
        assert!(!is_codex_footer(warning), "{warning:?}");
    }

    #[test]
    fn hint_lines_with_warning_counts_are_not_footers() {
        for capture in [DAEMON_HOSTED, TITLED] {
            let hint = capture.lines().last().expect("fixture ends with the hint");
            assert!(hint.contains("f2 to view"), "{hint:?}");
            assert!(!is_codex_footer(hint), "{hint:?}");
        }
    }

    #[test]
    fn composer_is_recognized_with_warning_lines_present() {
        assert_eq!(
            composer_region(DAEMON_HOSTED, 2, 2),
            ComposerRegion::Recognized(String::new()),
            "daemon-hosted layout, quota warning above the prompt"
        );
        assert_eq!(
            composer_region(TITLED, 2, 0),
            ComposerRegion::Recognized(String::new()),
            "in-process layout with a session title"
        );
    }
}

#[cfg(test)]
mod codex_pij_statusline {
    use super::{ComposerRegion, composer_region, is_codex_footer, parse_codex_footer};

    /// Recorded 2026-12-15 from pane %1711 (a Codex seat showing pij's own
    /// status line, #373), bottom lines only, cursor (2, 0). Its footer has no
    /// `<model> <effort> · <cwd>` shape, so every delivery was held
    /// `unrecognized` until the hold limit.
    const CAPTURE: &str =
        include_str!("../tests/fixtures/2026-12-15-codex-pij-statusline-pane-1711.txt");

    #[test]
    fn pij_statusline_composer_is_recognized() {
        assert_eq!(
            composer_region(CAPTURE, 2, 0),
            ComposerRegion::Recognized(String::new())
        );
        let draft = CAPTURE.replace("› Ask Codex to do anything", "› human draft");
        assert_eq!(
            composer_region(&draft, 13, 0),
            ComposerRegion::Recognized("human draft".to_string())
        );
    }

    #[test]
    fn pij_statusline_names_the_model_and_no_cwd() {
        let footer = CAPTURE.lines().nth(2).expect("fixture has the footer");
        let parsed = parse_codex_footer(footer).expect("pij footer parses");
        assert_eq!(parsed.model, Some("GPT-6.3-Astra"));
        assert_eq!(parsed.cwd, None);
    }

    #[test]
    fn agents_hint_line_is_not_a_footer() {
        let hint = CAPTURE.lines().last().expect("fixture ends with the hint");
        assert!(hint.contains("← for agents"), "{hint:?}");
        assert!(!is_codex_footer(hint), "{hint:?}");
    }

    /// Every pij segment the renderer draws marks a footer; a `•` with no seat
    /// mark, or a seat mark naming nothing, does not.
    #[test]
    fn pij_statusline_variants_and_lookalikes() {
        for footer in [
            "  42% pij ⎇ main ⛓ pij-calm-otter (reviewer) ✉2 • GPT-X high working 104k/258k 5h 12%",
            "  pij ⛓ registering… • GPT-X high",
            "  pij ⛓ unregistered (pane held) • GPT-X",
            "  pij ⛓ daemon down • GPT-X high",
            "  pij ⚠ double: pij-calm-otter in %7 • GPT-X high",
        ] {
            assert_eq!(
                parse_codex_footer(footer).map(|parsed| parsed.model),
                Some(Some("GPT-X")),
                "{footer:?}"
            );
        }
        for prose in [
            "  • a bullet point in the transcript",
            "  a chain ⛓",
            "  ⛓ • GPT-X high",
        ] {
            assert!(!is_codex_footer(prose), "{prose:?}");
        }
    }
}

#[cfg(test)]
mod codex_statusline_failure {
    use super::{
        CodexFooter, ComposerRegion, codex_footer_model, composer_region, is_codex_footer,
        parse_codex_footer,
    };

    /// Recorded 2026-12-17 from pane %1748 (Codex 0.178, 115 columns), bottom
    /// lines only, cursor (2, 0): the pij status line provider was stopped
    /// after missing Codex's read, and every delivery was held `unrecognized`.
    const CAPTURE: &str =
        include_str!("../tests/fixtures/2026-12-17-codex-statusline-timed-out-pane-1748.txt");

    #[test]
    fn timed_out_statusline_composer_is_recognized() {
        assert_eq!(
            composer_region(CAPTURE, 2, 0),
            ComposerRegion::Recognized(String::new())
        );
        let draft = CAPTURE.replace("› Ask Codex to do anything", "› human draft");
        assert_eq!(
            composer_region(&draft, 13, 0),
            ComposerRegion::Recognized("human draft".to_string())
        );
        assert_eq!(codex_footer_model(CAPTURE), None);
    }

    #[test]
    fn every_failure_footer_names_no_model_and_no_cwd() {
        for failure in ["timed out", "failed", "unavailable"] {
            let footer = format!("Status line {failure} · /statusline");
            for width in [115, 80, 60, 57] {
                let line = format!("  {footer:<width$}", width = width - 2);
                assert_eq!(
                    parse_codex_footer(&line),
                    Some(CodexFooter {
                        model: None,
                        cwd: None
                    }),
                    "{line:?}"
                );
            }
            let capture =
                CAPTURE.replace("Status line timed out", &format!("Status line {failure}"));
            assert_eq!(
                composer_region(&capture, 2, 0),
                ComposerRegion::Recognized(String::new()),
                "{failure}"
            );
        }
    }

    #[test]
    fn statusline_prose_is_not_a_footer() {
        for prose in [
            "  Status line timed out",
            "  Status line timed out · /status",
            "  Status line slow · /statusline",
            "  the Status line timed out · /statusline",
            "  Status line timed out · /statusline · again",
        ] {
            assert!(!is_codex_footer(prose), "{prose:?}");
        }
    }
}

#[cfg(test)]
mod codex_pij_statusline_wrapped {
    use super::{ComposerRegion, codex_footer_model, composer_region};

    /// Recorded 2026-12-15 from a Codex 0.177.4 seat in an isolated rig, with
    /// a long seat id and branch, the pane resized to 80, 60 and 57 columns;
    /// bottom lines only, cursor (2, 0). Codex wraps the line at its segments
    /// and cuts it with `…` past three rows: at 80 the model shares the seat's
    /// row, at 60 it wraps onto the next row, at 57 it is cut before it.
    const COLS_80: &str =
        include_str!("../tests/fixtures/2026-12-15-codex-pij-statusline-wrapped-80-cols.txt");
    const COLS_60: &str =
        include_str!("../tests/fixtures/2026-12-15-codex-pij-statusline-wrapped-60-cols.txt");
    const COLS_57: &str =
        include_str!("../tests/fixtures/2026-12-15-codex-pij-statusline-wrapped-57-cols.txt");

    #[test]
    fn wrapped_or_cut_pij_footer_still_recognizes_the_composer() {
        for (width, capture) in [(80, COLS_80), (60, COLS_60), (57, COLS_57)] {
            assert_eq!(
                composer_region(capture, 2, 0),
                ComposerRegion::Recognized(String::new()),
                "{width} columns"
            );
        }
    }

    #[test]
    fn the_model_is_read_across_the_wrap_and_absent_when_cut() {
        assert_eq!(
            codex_footer_model(COLS_80).as_deref(),
            Some("GPT-6.3-Astra")
        );
        assert_eq!(
            codex_footer_model(COLS_60).as_deref(),
            Some("GPT-6.3-Astra")
        );
        assert_eq!(codex_footer_model(COLS_57), None);
    }
}

#[cfg(test)]
mod copilot_1_0_114_wide {
    use super::{ComposerRegion, composer_region, is_copilot_footer};

    /// Recorded 2026-11-19 from pane %189 (Copilot 1.0.114, 250x70, idle,
    /// cursor (2, 66)); transcript text and the cwd scrubbed to the same width.
    /// Neither footer row says `context`, and the hint row carries mode
    /// segments (`Interactive · Allow All`) before `/ commands`, so
    /// `/compact` was held `unrecognized` to the hold limit (F210).
    const IDLE: &str =
        include_str!("../tests/fixtures/2026-11-19-copilot-v1.0.114-wide-pane-189-idle.txt");
    /// The same pane mid-compaction, cursor (2, 66): an empty composer under
    /// a `○ Compacting conversation history (0s)` activity row.
    const COMPACTING: &str =
        include_str!("../tests/fixtures/2026-11-19-copilot-v1.0.114-wide-pane-189-compacting.txt");
    /// A throwaway Copilot 1.0.114 seat on the same model, 250x70, with
    /// `hello draft` typed (caret (13, 66); Home moves it to (2, 66)). With
    /// input, Copilot drops the `← open sidebar · / commands · ? help` hints:
    /// `Interactive · Allow All · @ files/sessions · # issues`. Transcript and
    /// cwd scrubbed to the same width.
    const DRAFT: &str =
        include_str!("../tests/fixtures/2026-11-19-copilot-v1.0.114-wide-draft.txt");

    #[test]
    fn idle_wide_pane_is_an_empty_composer() {
        assert_eq!(
            composer_region(IDLE, 2, 66),
            ComposerRegion::Recognized(String::new())
        );
    }

    /// A draft is never read as an empty composer, wherever the caret is: its
    /// hint row is not a footer, so the frame is unrecognized and held.
    #[test]
    fn a_draft_in_the_wide_pane_is_never_empty() {
        let hint = DRAFT.lines().nth(68).expect("fixture has the hint row");
        assert!(hint.contains("@ files/sessions · # issues"), "{hint:?}");
        assert!(!is_copilot_footer(hint), "{hint:?}");
        for caret in [13, 2] {
            assert_eq!(
                composer_region(DRAFT, caret, 66),
                ComposerRegion::Unrecognized,
                "caret column {caret}"
            );
        }
    }

    /// Every spinner frame Copilot can draw on the activity row holds the
    /// frame (review r2: the pulse cycles `● ◉ ◎ ○`).
    #[test]
    fn a_compacting_pane_is_not_an_empty_composer_in_any_spinner_frame() {
        assert!(COMPACTING.contains("\n○ Compacting"));
        for frame in super::COPILOT_SPINNER_FRAMES {
            let capture =
                COMPACTING.replacen("\n○ Compacting", &format!("\n{frame} Compacting"), 1);
            assert_eq!(
                composer_region(&capture, 2, 66),
                ComposerRegion::Unrecognized,
                "frame {frame}"
            );
        }
    }

    /// A transcript row is indented, so a message bullet above the cwd row is
    /// not an activity (the idle fixture would otherwise depend on its text).
    #[test]
    fn an_indented_bullet_above_the_cwd_row_is_not_an_activity() {
        let rows: Vec<&str> = IDLE.lines().collect();
        assert_eq!(rows[63], "", "the idle fixture has a blank row there");
        let capture = IDLE.replacen("\n\n ~/workspace", "\n ● Done.\n ~/workspace", 1);
        assert_ne!(capture, IDLE);
        assert_eq!(
            composer_region(&capture, 2, 66),
            ComposerRegion::Recognized(String::new())
        );
    }

    #[test]
    fn hint_row_with_mode_segments_is_a_footer() {
        let hint = IDLE.lines().nth(68).expect("fixture has the hint row");
        assert!(hint.contains("Interactive · Allow All"), "{hint:?}");
        assert!(is_copilot_footer(hint), "{hint:?}");
        // The 1.0.82 update notice ahead of the same hints, with no `context`.
        let notice = " v1.0.82 downloaded · run /restart to apply · ← open sidebar · Interactive · / commands · ? help · tab next tab      claude-opus-5.5";
        assert!(is_copilot_footer(notice), "{notice:?}");
    }

    #[test]
    fn sidebar_hint_words_in_prose_are_not_a_footer() {
        for line in [
            "← open sidebar to find / commands and ? help",
            "← open sidebar · / commands",
            "← open sidebar · ? help",
            "See ← open sidebar · / commands · ? help for details",
        ] {
            assert!(!is_copilot_footer(line), "{line:?}");
        }
    }
}
