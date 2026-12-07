//! Text heuristics shared by the token estimator, the prompt builder, and the
//! session-title generator.
//!
//! Two questions come up in several modules and must be answered the same way
//! in all of them:
//!
//! - **How many tokens is this text?** English is close to four bytes per
//!   token, which is why `len / 4` is everywhere. A script written without
//!   spaces between words (CJK, Hangul) is closer to one token per *character*
//!   — three UTF-8 bytes each — so the byte heuristic undercounts it by 30–50%.
//!   For a context window that is not cosmetic: under-counting means compaction
//!   fires only after the provider has already rejected the request.
//! - **How many words is this?** `split_whitespace().count()` reports 1 for a
//!   whole Chinese sentence. Callers that treat a low count as "very short"
//!   (the follow-up classifier, the session-title LLM gate) then misread every
//!   Chinese message as a fragment.

/// True for scripts that are written without spaces between words.
///
/// Shared, not duplicated per call site, because a per-module copy is exactly
/// how one caller ends up counting Chinese as one word while another counts it
/// correctly.
pub fn is_unspaced_script(ch: char) -> bool {
    matches!(ch as u32,
        0x3040..=0x30FF     // hiragana, katakana
        | 0x3400..=0x4DBF   // CJK unified ideographs extension A
        | 0x4E00..=0x9FFF   // CJK unified ideographs
        | 0xF900..=0xFAFF   // CJK compatibility ideographs
        | 0xAC00..=0xD7AF   // hangul syllables
    )
}

/// Approximate LLM token count for `text`.
///
/// Unspaced scripts count one token per character; everything else keeps the
/// usual four-bytes-per-token heuristic, rounded up so a short string is never
/// estimated as zero. An empty string is exactly zero tokens.
///
/// This is deliberately a heuristic, not a tokenizer: the hot path cannot
/// afford one, which is the same trade-off Hermes documents at
/// `agent/model_metadata.py`. What changed here is only that the heuristic
/// stops assuming every script is English.
pub fn estimate_tokens(text: &str) -> usize {
    let mut unspaced = 0usize;
    let mut other_bytes = 0usize;
    for ch in text.chars() {
        if is_unspaced_script(ch) {
            unspaced += 1;
        } else {
            other_bytes += ch.len_utf8();
        }
    }
    unspaced + other_bytes.div_ceil(4)
}

/// Approximate word count that does not collapse a spaceless script to one.
///
/// Unspaced scripts count per character (a character is roughly a word); every
/// other script counts runs of alphanumerics, which is what
/// `split_whitespace().count()` approximates without treating punctuation as a
/// word.
pub fn approx_word_count(text: &str) -> usize {
    let mut words = 0;
    let mut in_word = false;
    for ch in text.chars() {
        if is_unspaced_script(ch) {
            words += 1;
            in_word = false;
        } else if ch.is_alphanumeric() {
            if !in_word {
                words += 1;
                in_word = true;
            }
        } else {
            in_word = false;
        }
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_text_is_zero_tokens() {
        assert_eq!(estimate_tokens(""), 0);
    }

    #[test]
    fn ascii_keeps_four_bytes_per_token() {
        // Rounding up preserves the old `ceil(len / 4)` behaviour callers
        // already rely on.
        assert_eq!(estimate_tokens("a"), 1);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        assert_eq!(estimate_tokens("abcdefgh"), 2);
    }

    #[test]
    fn an_ideograph_is_about_one_token_not_a_quarter() {
        // Three UTF-8 bytes each: the byte heuristic would call this 1 token,
        // the honest estimate is 4.
        assert_eq!(estimate_tokens("继续工作"), 4);
        // A Latin word next to it: its bytes are still /4.
        assert_eq!(estimate_tokens("run 继续"), 1 + 2);
    }

    #[test]
    fn hangul_is_counted_per_character_too() {
        assert_eq!(estimate_tokens("안녕하세요"), 5);
    }

    #[test]
    fn unspaced_scripts_are_recognised() {
        assert!(is_unspaced_script('中'));
        assert!(is_unspaced_script('あ'));
        assert!(is_unspaced_script('한'));
        assert!(!is_unspaced_script('a'));
        assert!(!is_unspaced_script(' '));
    }

    #[test]
    fn word_count_does_not_collapse_chinese_to_one() {
        assert_eq!(approx_word_count("继续"), 2);
        assert_eq!(approx_word_count("继续 吧"), 3);
        assert_eq!(approx_word_count("run 这个命令"), 1 + 4);
    }

    #[test]
    fn word_count_matches_split_whitespace_for_english() {
        assert_eq!(approx_word_count("go on"), 2);
        assert_eq!(approx_word_count("  go   on  "), 2);
        assert_eq!(approx_word_count(""), 0);
        assert_eq!(approx_word_count("!!!"), 0);
    }
}
