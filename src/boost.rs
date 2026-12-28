//! Heard -> meant fixes for text the recognizer cannot spell.
//!
//! Some names have no tokens in the model (Locika, mlef, MÁG):
//! `preview-fixes.txt` next to the keys file maps what the preview hears to
//! the term (`Lotsika -> Locika`), whole words, ignoring case, on the shown
//! text only. `final-fixes.txt` does the same for final transcripts.

/// `heard -> meant` replacements for the preview or final text (see module docs).
#[derive(Default)]
pub struct PreviewFixes(Vec<(Vec<String>, String, bool)>);

impl PreviewFixes {
    pub fn load() -> Self {
        Self::parse(&std::fs::read_to_string(crate::correct::keys_file().with_file_name("preview-fixes.txt")).unwrap_or_default())
    }

    /// Deterministic `heard -> meant` fixes applied to final transcripts before
    /// optional LLM correction (`final-fixes.txt` next to `keys.env`).
    pub fn load_final() -> Self {
        Self::parse(&std::fs::read_to_string(crate::correct::keys_file().with_file_name("final-fixes.txt")).unwrap_or_default())
    }

    pub fn parse(text: &str) -> Self {
        let mut pairs: Vec<(Vec<String>, String, bool)> = text.lines()
            .map(|l| l.split('#').next().unwrap_or(""))
            .filter_map(|l| l.split_once("->"))
            .map(|(heard, meant)| {
                let heard_trimmed = heard.trim();
                let consumes_dot = heard_trimmed.ends_with('.');
                let toks: Vec<String> = heard_trimmed
                    .split_whitespace()
                    .map(|w| w.trim_end_matches(|c: char| ",.?!:;".contains(c)).to_lowercase())
                    .filter(|w| !w.is_empty())
                    .collect();
                (toks, meant.trim().to_string(), consumes_dot)
            })
            .filter(|(heard, meant, _)| !heard.is_empty() && !meant.is_empty())
            .collect();
        // Longest multi-word matches win over shorter prefixes.
        pairs.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
        Self(pairs)
    }

    /// Replaces each heard phrase (punctuation after a word is kept) and
    /// keeps a leading space, which separates tentative from committed text.
    pub fn apply(&self, text: &str) -> String {
        if self.0.is_empty() {
            return text.to_string();
        }
        let toks: Vec<&str> = text.split_whitespace().collect();
        let bare = |t: &str| t.trim_end_matches(|c: char| ",.?!:;".contains(c)).to_lowercase();
        let mut out: Vec<String> = Vec::new();
        let mut i = 0;
        'next: while i < toks.len() {
            for (heard, meant, consumes_dot) in &self.0 {
                let n = heard.len();
                if i + n <= toks.len() && (0..n).all(|k| bare(toks[i + k]) == heard[k]) {
                    let last = toks[i + n - 1];
                    let mut trail = &last[last.trim_end_matches(|c: char| ",.?!:;".contains(c)).len()..];
                    if *consumes_dot {
                        trail = trail.strip_prefix('.').unwrap_or(trail);
                    }
                    out.push(format!("{meant}{trail}"));
                    i += n;
                    continue 'next;
                }
            }
            out.push(toks[i].to_string());
            i += 1;
        }
        let lead = if text.starts_with(char::is_whitespace) { " " } else { "" };
        format!("{lead}{}", out.join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_fixes_replace_whole_words() {
        let f = PreviewFixes::parse("# comment\nLotsika -> Locika\nDeep Seek -> DeepSeek\nM one -> M1\n");
        assert_eq!(f.apply("On Lotsika, ask Deep Seek about M one."), "On Locika, ask DeepSeek about M1.");
        assert_eq!(f.apply(" deep seeker stays"), " deep seeker stays");
        assert_eq!(PreviewFixes::default().apply(" x  y"), " x  y");
    }

    #[test]
    fn final_fixes_handle_abbreviations_and_longest_match() {
        let f = PreviewFixes::parse("T. M. X. -> tmux\nClaude.md -> CLAUDE.md\nNix packages -> nixpkgs\nNix package's -> nixpkgs\n");
        assert_eq!(f.apply("Switch T. M. X. panes and open Claude.md."), "Switch tmux panes and open CLAUDE.md.");
        assert_eq!(f.apply("Pin Nix package's input."), "Pin nixpkgs input.");
    }
}
