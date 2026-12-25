//! Shared prompt and output sanitizer for post-turn empty-composer predictions.

use std::sync::atomic::{AtomicUsize, Ordering};

/// Prompt sent to every demand-driven prediction provider: Codex
/// `thread/sample`, Pi's bundled extension, and Antigravity's one-shot run.
pub(crate) const SAMPLE_PROMPT: &str = concat!(
    "Predict the human user's literal next message in this conversation, in the user's own ",
    "language and style. Output a single concise line (target <= 100 characters), with no ",
    "surrounding quotes, no label prefix, and no tool calls. Never start with `/` and never ",
    "mimic automatic notifications, Raku metadata markers, or the assistant's voice. ",
    "If no next step is obvious (for example pure Q&A, completed work, an error needing the ",
    "user's diagnosis, or open-ended ambiguity), output exactly: NO_SUGGESTION"
);

/// Predictions sampled at once across every session and provider.
const MAX_GLOBAL_SAMPLES: usize = 4;

static GLOBAL_SAMPLES_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// Holds one of the global sampling slots until dropped.
pub(crate) struct SampleSlot(());

impl SampleSlot {
    pub(crate) fn try_acquire() -> Option<Self> {
        GLOBAL_SAMPLES_IN_FLIGHT
            .try_update(Ordering::AcqRel, Ordering::Relaxed, |current| {
                (current < MAX_GLOBAL_SAMPLES).then_some(current + 1)
            })
            .ok()
            .map(|_| Self(()))
    }
}

impl Drop for SampleSlot {
    fn drop(&mut self) {
        GLOBAL_SAMPLES_IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
    }
}

const MAX_SUGGESTION_CHARS: usize = 100;

const EXACT_REJECTIONS: &[&str] = &[
    "no_suggestion",
    "none",
    "nothing",
    "nothing to suggest",
    "stay silent",
    "done",
];

const LABEL_PREFIXES: &[&str] = &["suggestion:", "next prompt:", "user:", "assistant:"];

const ASSISTANT_VOICE_PREFIXES: &[&str] = &[
    "let me ",
    "i'll ",
    "i’ll ",
    "i will ",
    "i can ",
    "here's ",
    "here’s ",
    "here is ",
    "sure,",
    "certainly,",
    "of course,",
    "would you like",
    "do you want me to",
    "shall i ",
];

const EVALUATIVE_FILLER: &[&str] = &[
    "thanks",
    "thank you",
    "looks good",
    "lgtm",
    "nice",
    "great",
    "perfect",
    "ok",
    "okay",
    "sounds good",
    "got it",
    "awesome",
    "cool",
];

const FORBIDDEN_SUBSTRINGS: &[&str] = &["[[raku-", "```follow-up", "```followup", "```sh run"];

/// Sanitize and filter a candidate prompt suggestion from any provider.
///
/// Returns `None` when the text should be discarded rather than shown.
pub fn sanitize(raw: &str, previous_user_prompt: Option<&str>) -> Option<String> {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");

    // Require exactly one non-empty line (reject multiline outputs).
    let mut single_line = None;
    for line in normalized.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if single_line.is_some() {
            return None;
        }
        single_line = Some(trimmed);
    }
    let mut text = single_line?;

    // Check raw control and directional characters before stripping/collapsing.
    if text.chars().any(is_disallowed_char) {
        return None;
    }

    // Strip symmetric outer quotes repeatedly (e.g. `"` or `“”`).
    loop {
        if let Some(inner) = strip_symmetric_quotes(text) {
            text = inner.trim();
        } else {
            break;
        }
    }

    // Collapse internal whitespace to single ASCII spaces.
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return None;
    }

    // Reject strings longer than 100 Unicode chars (do not truncate).
    if text.chars().count() > MAX_SUGGESTION_CHARS {
        return None;
    }

    // Require at least one alphanumeric character.
    if !text.chars().any(char::is_alphanumeric) {
        return None;
    }

    // Reject leading `/` command-like outputs.
    if text.starts_with('/') {
        return None;
    }

    // Reject whole-text parenthesized or bracketed notes.
    if (text.starts_with('(') && text.ends_with(')'))
        || (text.starts_with('[') && text.ends_with(']'))
    {
        return None;
    }

    let lower = text.to_lowercase();

    // Reject sentinels and bare refusals.
    let exact_key = lower
        .trim_end_matches(['.', '!', '?', '。', '！', '？'])
        .trim();
    if EXACT_REJECTIONS.contains(&exact_key) {
        return None;
    }

    // Reject explicit label prefixes without rejecting conventional commits (`fix: ...`).
    if LABEL_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return None;
    }

    // Reject assistant-voice openings.
    if ASSISTANT_VOICE_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return None;
    }

    // Reject evaluative filler via full-string match only.
    if EVALUATIVE_FILLER.contains(&exact_key) {
        return None;
    }

    // Reject Raku metadata markers and fenced directives.
    if FORBIDDEN_SUBSTRINGS
        .iter()
        .any(|marker| lower.contains(marker))
    {
        return None;
    }

    // Reject exact match of the user's previous prompt.
    if let Some(previous) = previous_user_prompt {
        let prev_norm = previous.split_whitespace().collect::<Vec<_>>().join(" ");
        if !prev_norm.is_empty() && text == prev_norm {
            return None;
        }
    }

    Some(text)
}

fn is_disallowed_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{061C}'
        )
}

fn strip_symmetric_quotes(text: &str) -> Option<&str> {
    if text.len() < 2 {
        return None;
    }
    if let Some(inner) = text.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return Some(inner);
    }
    if let Some(inner) = text.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return Some(inner);
    }
    if let Some(inner) = text.strip_prefix('`').and_then(|s| s.strip_suffix('`')) {
        return Some(inner);
    }
    if let Some(inner) = text.strip_prefix('“').and_then(|s| s.strip_suffix('”')) {
        return Some(inner);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_prompts_and_normalizes_quotes_and_whitespace() {
        assert_eq!(
            sanitize("  \"Run   the tests\"  ", None).as_deref(),
            Some("Run the tests")
        );
        assert_eq!(
            sanitize("“检查一下边界条件”", None).as_deref(),
            Some("检查一下边界条件")
        );
        assert_eq!(
            sanitize("fix: handle nil pointer", None).as_deref(),
            Some("fix: handle nil pointer")
        );
        assert_eq!(
            sanitize("greater-than check fails", None).as_deref(),
            Some("greater-than check fails")
        );
        assert_eq!(
            sanitize("`cargo test --workspace`", None).as_deref(),
            Some("cargo test --workspace")
        );
    }

    #[test]
    fn accepts_cjk_under_100_chars_and_rejects_oversized_without_truncating() {
        let cjk_ok = "请".repeat(100);
        assert_eq!(sanitize(&cjk_ok, None).as_deref(), Some(cjk_ok.as_str()));

        let cjk_too_long = "请".repeat(101);
        assert_eq!(sanitize(&cjk_too_long, None), None);

        let ascii_too_long = "a".repeat(101);
        assert_eq!(sanitize(&ascii_too_long, None), None);
    }

    #[test]
    fn rejects_multiline_commands_control_and_bidi_chars() {
        assert_eq!(sanitize("first line\nsecond line", None), None);
        assert_eq!(sanitize("first line\r\nsecond line", None), None);
        assert_eq!(sanitize("/compact", None), None);
        assert_eq!(sanitize("/help", None), None);
        assert_eq!(sanitize("run\u{0000}test", None), None);
        assert_eq!(sanitize("run\u{202E}test", None), None);
        assert_eq!(sanitize("run\u{2066}test\u{2069}", None), None);
        assert_eq!(sanitize("run\u{200F}test", None), None);
        assert_eq!(sanitize("run\u{061C}test", None), None);
        assert_eq!(sanitize("...", None), None);
    }

    #[test]
    fn rejects_sentinels_labels_assistant_voice_and_filler() {
        for bad in [
            "NO_SUGGESTION",
            "none",
            "nothing to suggest",
            "stay silent",
            "Done.",
            "(no next step)",
            "[none]",
            "Suggestion: run tests",
            "Next prompt: check diff",
            "User: continue",
            "Assistant: I did it",
            "Let me check that file",
            "I'll update the docs",
            "Here's what to do next",
            "Sure, let's fix it",
            "Would you like me to run tests?",
            "thanks",
            "Thank you!",
            "looks good",
            "LGTM",
            "great",
            "Great!",
            "ok",
            "okay.",
            "perfect",
            "nice",
        ] {
            assert_eq!(sanitize(bad, None), None, "should reject {bad:?}");
        }
    }

    #[test]
    fn rejects_raku_markers_and_exact_previous_prompt_echo() {
        assert_eq!(sanitize("check [[raku-surfaces]]", None), None);
        assert_eq!(sanitize("add ```follow-up card", None), None);
        assert_eq!(sanitize("emit ```followup block", None), None);
        assert_eq!(sanitize("use ```sh run ls", None), None);
        assert_eq!(sanitize("run the tests", Some("  run   the tests ")), None);
        assert_eq!(
            sanitize("run the unit tests", Some("run the tests")).as_deref(),
            Some("run the unit tests")
        );
    }
}
