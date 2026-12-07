//! Deterministic transcript post-processing.
//!
//! Ports `restyle()` and the `NOISE_PHRASES` gate in `bin/dictate`.
//! Recognition is untouched: style is cosmetic and must not perturb word
//! choice, so it runs last. The noise blocklist matches whole-string only.

use std::collections::HashSet;

/// Default stock-hallucination blocklist (lowercased, punctuation stripped).
pub const DEFAULT_NOISE_PHRASES: &str = "you|thank you|thanks|thanks for watching|thank you for watching|bye|goodbye|okay|so|uh|um|hmm|mm|ah|oh|please subscribe|subtitles by the amaraorg community|amaraorg";

/// Rewrite sentence-initial capitals to lowercase, `et cetera` to `etc`, and
/// `. ` to ` ... `, preserving glossary words (`prompt`), `I`/`I'm`, internal
/// caps (`SvelteKit`, `NixOS`) and all-caps words.
pub fn restyle(text: &str, enabled: bool, prompt: &str) -> String {
    if !enabled {
        return text.to_string();
    }
    let keep: HashSet<String> = prompt
        .split([',', ' ', '\t', '\n'])
        .map(|w| w.trim().to_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    // Collapse whitespace first (matches `tr -s` + python split/join).
    let collapsed: Vec<String> = text.split_whitespace().map(str::to_string).collect();
    let mut out = collapsed.join(" ");
    // Normalize spoken "et cetera" to "etc" (or "Etc" when originally
    // capitalized so `lowercase_initials` handles sentence starts naturally).
    out = replace_et_cetera(&out);
    // Lowercase sentence-initial words: start or after `. `, `? `, `! `.
    out = lowercase_initials(&out, &keep);
    // Sentence-separating periods become " ... " (only with trailing space,
    // so "itch.io" and "3.5" are safe). Final period is dropped.
    out = replace_sentence_periods(&out);
    out.trim().to_string()
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn replace_et_cetera(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut prev_word = false;
    while i < text.len() {
        let matched = if prev_word {
            None
        } else {
            match_et_cetera(text, i)
        };
        if let Some((end, capitalized)) = matched {
            out.push_str(if capitalized { "Etc" } else { "etc" });
            i = end;
            prev_word = true;
            continue;
        }
        let c = text[i..].chars().next().unwrap();
        out.push(c);
        prev_word = is_word_char(c);
        i += c.len_utf8();
    }
    out
}

/// Match whole-phrase `et cetera` (case-insensitive, allowing multiple spaces
/// or an optional hyphen between the words) starting at byte index `start`.
fn match_et_cetera(text: &str, start: usize) -> Option<(usize, bool)> {
    let rest = &text[start..];
    let et = rest.get(..2)?;
    if !et.eq_ignore_ascii_case("et") {
        return None;
    }
    let capitalized = et.as_bytes()[0] == b'E';
    let mut pos = start + 2;

    let sep_start = pos;
    while let Some(c) = text[pos..].chars().next() {
        if c.is_whitespace() {
            pos += c.len_utf8();
        } else {
            break;
        }
    }
    let mut has_sep = pos > sep_start;
    if text[pos..].starts_with('-') {
        pos += 1;
        has_sep = true;
        while let Some(c) = text[pos..].chars().next() {
            if c.is_whitespace() {
                pos += c.len_utf8();
            } else {
                break;
            }
        }
    }
    if !has_sep {
        return None;
    }

    let cetera = text.get(pos..pos + 6)?;
    if !cetera.eq_ignore_ascii_case("cetera") {
        return None;
    }
    let end = pos + 6;
    if text[end..].chars().next().is_some_and(is_word_char) {
        return None;
    }
    Some((end, capitalized))
}

fn is_simple_capitalized(word: &str) -> bool {
    let mut chars = word.chars();
    match chars.next() {
        Some(c) if c.is_ascii_uppercase() => (),
        _ => return false,
    }
    chars.all(|c| c.is_ascii_lowercase() || c == '\'')
}

fn lowercase_initials(text: &str, keep: &HashSet<String>) -> String {
    // Mirror the Python `(^|[.!?]\s+)(word)`: only sentence-initial words are
    // candidates for lowercasing. Word spans keep every byte covered exactly
    // once, so the loop always advances.
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut start: Option<usize> = None;
    for (i, c) in text.char_indices() {
        if c.is_whitespace() {
            if let Some(st) = start.take() {
                spans.push((st, i));
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(st) = start.take() {
        spans.push((st, text.len()));
    }
    let mut out = String::with_capacity(text.len());
    let mut last_end = 0;
    for (idx, (a, b)) in spans.iter().enumerate() {
        out.push_str(&text[last_end..*a]);
        let word = &text[*a..*b];
        let initial = if idx == 0 {
            true
        } else {
            text[..*a].trim_end().chars().last().map(|c| matches!(c, '.' | '?' | '!')).unwrap_or(false)
        };
        if initial {
            // The Python word is `[A-Za-z][\w']*`, so trailing punctuation
            // ("Okay," / "So,") is not part of it and must not block the
            // lowercase or the glossary lookup.
            let len = word_prefix_len(word);
            out.push_str(&maybe_lower(&word[..len], keep));
            out.push_str(&word[len..]);
        } else {
            out.push_str(word);
        }
        last_end = *b;
    }
    out.push_str(&text[last_end..]);
    out
}

/// Byte length of the leading `[A-Za-z][\w']*` match; 0 when `word` does
/// not start with an ASCII letter (Python leaves such words alone).
fn word_prefix_len(word: &str) -> usize {
    match word.chars().next() {
        Some(c) if c.is_ascii_alphabetic() => word
            .char_indices()
            .find(|&(_, c)| !(c.is_alphanumeric() || c == '_' || c == '\''))
            .map(|(i, _)| i)
            .unwrap_or(word.len()),
        _ => 0,
    }
}

fn maybe_lower(word: &str, keep: &HashSet<String>) -> String {
    if keep.contains(&word.to_lowercase()) {
        return word.to_string();
    }
    if word == "I" || word.starts_with("I'") {
        return word.to_string();
    }
    if is_simple_capitalized(word) {
        let mut c = word.chars();
        let first = c.next().unwrap().to_lowercase().to_string();
        return format!("{first}{}", c.as_str());
    }
    word.to_string()
}

fn replace_sentence_periods(text: &str) -> String {
    // ". " -> " ... ", but preserve existing dot runs and "a.b".
    let mut out = String::with_capacity(text.len() + 8);
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '.'
            && (i == 0 || chars[i - 1] != '.')
            && i + 1 < chars.len()
            && chars[i + 1].is_whitespace()
        {
            out.push_str(" ... ");
            i += 1;
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    // Drop a single sentence-final period, preserving existing ellipses.
    let trimmed = out.trim_end();
    let without_final = if trimmed.ends_with("..") {
        trimmed
    } else {
        trimmed.strip_suffix('.').unwrap_or(trimmed)
    };
    if without_final != trimmed {
        without_final.trim_end().to_string()
    } else {
        out.trim().to_string()
    }
}

/// Normalize for noise matching: lowercase, *delete* ASCII punctuation,
/// collapse spaces. Deletion (not space replacement) mirrors
/// `tr -d '[:punct:]'`, so `Amara.org` becomes `amaraorg` and still matches
/// the stock-hallucination blocklist.
pub fn normalize_noise(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|c| !c.is_ascii_punctuation())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn has_ere_meta(pattern: &str) -> bool {
    pattern.contains(['.', '*', '+', '?', '[', ']', '(', ')', '{', '}', '^', '$', '\\'])
}

/// True when the transcript is empty or whole-string matches the noise
/// blocklist. Plain `a|b|c` lists (including `DEFAULT_NOISE_PHRASES`) match
/// in-process; patterns containing ERE metacharacters fall through to
/// `grep -qxE` (with exact-alternative fallback if `grep` is unavailable).
pub fn is_noise(text: &str, blocklist_ere: &str) -> bool {
    let norm = normalize_noise(text);
    if norm.is_empty() {
        return true;
    }
    if !has_ere_meta(blocklist_ere) {
        return blocklist_ere.split('|').any(|p| p.trim() == norm);
    }
    match grep_whole_match(&norm, blocklist_ere) {
        Some(matched) => matched,
        None => blocklist_ere.split('|').any(|p| p.trim() == norm),
    }
}

fn grep_whole_match(line: &str, ere: &str) -> Option<bool> {
    use std::io::Write;
    let mut child = std::process::Command::new("grep")
        .args(["-qxE", "--", ere])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    child.stdin.as_mut()?.write_all(line.as_bytes()).ok()?;
    child.stdin.as_mut()?.write_all(b"\n").ok()?;
    drop(child.stdin.take());
    Some(child.wait().ok()?.success())
}

/// Collapse whisper whitespace/bracket cleanup done in `stop()`:
/// newlines -> space, strip `[..]` and `(..)`, trim, squeeze spaces.
pub fn clean_whisper_text(text: &str) -> String {
    let no_brackets = strip_delimited(text, '[', ']');
    let no_parens = strip_delimited(&no_brackets, '(', ')');
    no_parens
        .replace(['\n', '\t', '\r'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn strip_delimited(s: &str, open: char, close: char) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0;
    for c in s.chars() {
        if c == open {
            depth += 1;
        } else if c == close && depth > 0 {
            depth -= 1;
        } else if depth == 0 {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_restyle_is_identity() {
        assert_eq!(restyle("Hello World.", false, ""), "Hello World.");
    }

    #[test]
    fn sentence_periods_become_ellipsis_and_final_dropped() {
        assert_eq!(
            restyle("Hello world. This is a test.", true, ""),
            "hello world ... this is a test"
        );
    }

    #[test]
    fn existing_ellipses_survive_styling() {
        // Real segmented dictations used to produce "get.. ... so.. ..."
        // and truncate the final ellipsis to two dots.
        assert_eq!(
            restyle("How did we get... So... Much faster. So it's...", true, ""),
            "how did we get... so... much faster ... so it's..."
        );
        assert_eq!(restyle("And ... then...", true, ""), "and ... then...");
        assert_eq!(restyle("...", true, ""), "...");
    }

    #[test]
    fn styling_does_not_expand_its_own_ellipses() {
        let styled = restyle("Hello world. This is a test.", true, "");
        assert_eq!(restyle(&styled, true, ""), styled);
    }

    #[test]
    fn keeps_glossary_and_proper_forms() {
        let out = restyle("Hello SvelteKit and NixOS world. I am here.", true, "");
        assert!(out.contains("SvelteKit"), "{out}");
        assert!(out.contains("NixOS"), "{out}");
        assert!(out.contains('I'), "{out}");
    }

    #[test]
    fn initial_word_followed_by_punctuation_is_lowered() {
        // Found by `dictate replay`: bash lowercased these, Rust did not.
        assert_eq!(
            restyle("Okay, this works. So, commit it? Fundamentally, yes.", true, ""),
            "okay, this works ... so, commit it? fundamentally, yes"
        );
        // The glossary lookup sees the bare word too.
        assert_eq!(restyle("Rock, go.", true, "Rock, Stone"), "Rock, go");
        assert_eq!(restyle("\"Hello\" there.", true, ""), "\"Hello\" there");
    }

    #[test]
    fn version_numbers_and_domains_safe() {
        let out = restyle("See itch.io version 3.5 today.", true, "");
        assert!(out.contains("itch.io"), "{out}");
        assert!(out.contains("3.5"), "{out}");
    }

    #[test]
    fn noise_matches_whole_string_only() {
        assert!(is_noise("Thank you.", DEFAULT_NOISE_PHRASES));
        assert!(is_noise("  so  ", DEFAULT_NOISE_PHRASES));
        assert!(!is_noise("So this is a real sentence", DEFAULT_NOISE_PHRASES));
        assert!(!is_noise("Okay, here is my dictation", DEFAULT_NOISE_PHRASES));
    }

    #[test]
    fn noise_deletes_punctuation_like_tr() {
        // `tr -d '[:punct:]'` turns `Amara.org` into `amaraorg`.
        assert_eq!(normalize_noise("Subtitles by the Amara.org community!"), "subtitles by the amaraorg community");
        assert!(is_noise("Subtitles by the Amara.org community.", DEFAULT_NOISE_PHRASES));
        assert!(is_noise("Amara.org", "amaraorg"));
    }

    #[test]
    fn noise_literal_fast_path_and_ere_fallback() {
        assert!(!has_ere_meta(DEFAULT_NOISE_PHRASES));
        assert!(has_ere_meta("um+"));
        assert!(has_ere_meta("foo.*"));
        assert!(is_noise("Thanks for watching!", DEFAULT_NOISE_PHRASES));
        assert!(is_noise("hmm...", DEFAULT_NOISE_PHRASES));
        assert!(is_noise("Beta Gamma!", "alpha| beta gamma |delta"));
        assert!(!is_noise("beta", "alpha| beta gamma |delta"));
    }

    #[test]
    fn noise_honors_ere_when_grep_exists() {
        let _exec_guard = crate::FAKE_EXEC_LOCK.lock().unwrap();
        if !crate::doctor::lookup_in_path("grep") {
            return;
        }
        assert!(is_noise("foobar", "foo.*"));
        assert!(!is_noise("baz", "foo.*"));
        assert!(is_noise("um", "um+"));
        assert!(is_noise("ummmm!", "um+"));
        assert!(!is_noise("u", "um+"));
        assert!(!is_noise("ummm okay", "um+"));
        // Transcript metacharacters are literal subjects, not patterns.
        assert!(!is_noise("a+b", "a"));
    }

    #[test]
    fn whisper_cleanup_strips_brackets() {
        assert_eq!(
            clean_whisper_text("  hello [music] (laughs)\nworld  "),
            "hello world"
        );
    }

    #[test]
    fn et_cetera_basic_and_periods() {
        assert_eq!(
            restyle("foo, et cetera. Next", true, ""),
            "foo, etc ... next"
        );
        assert_eq!(restyle("foo, et cetera.", true, ""), "foo, etc");
        assert_eq!(restyle("Et cetera.", true, ""), "etc");
        assert_eq!(
            restyle("and et cetera, right?", true, ""),
            "and etc, right?"
        );
        assert_eq!(restyle("foo, et cetera...", true, ""), "foo, etc...");
    }

    #[test]
    fn et_cetera_casing_spacing_and_hyphen() {
        assert_eq!(restyle("et   cetera", true, ""), "etc");
        assert_eq!(replace_et_cetera("et   cetera"), "etc");
        assert_eq!(restyle("et-cetera", true, ""), "etc");
        assert_eq!(restyle("Et-cetera.", true, ""), "etc");
        assert_eq!(restyle("et - cetera", true, ""), "etc");
        assert_eq!(restyle("ET CETERA.", true, ""), "etc");
        assert_eq!(restyle("Et Cetera.", true, ""), "etc");
        assert_eq!(restyle("Hello. Et cetera.", true, ""), "hello ... etc");
        assert_eq!(restyle("Hello? Et cetera!", true, ""), "hello? etc!");
        assert_eq!(restyle("Et cetera.", true, "Etc"), "Etc");
        assert_eq!(restyle("et cetera et cetera", true, ""), "etc etc");
        assert_eq!(restyle("(et cetera)", true, ""), "(etc)");
        assert_eq!(
            restyle("česky — et cetera — hotovo.", true, ""),
            "česky — etc — hotovo"
        );
        let styled = restyle("foo, et cetera. Next", true, "");
        assert_eq!(restyle(&styled, true, ""), styled);
    }

    #[test]
    fn et_cetera_leaves_substrings_and_disabled_untouched() {
        for case in [
            "quiet cetera",
            "sweet-cetera",
            "et ceteras",
            "et ceterafoo",
            "foo_et cetera",
            "et cetera_bar",
            "et cetera2",
            "etcetera",
        ] {
            assert_eq!(restyle(case, true, ""), case, "{case}");
        }
        assert_eq!(
            restyle("foo, et cetera. Next", false, ""),
            "foo, et cetera. Next"
        );
        assert_eq!(restyle("Et cetera.", false, ""), "Et cetera.");
    }
}
