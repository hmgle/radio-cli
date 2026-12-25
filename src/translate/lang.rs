//! Conservative language/direction detection for en<->zh subtitle translation.
//!
//! Priority:
//! 1. Explicit direction (`en-zh` / `zh-en`).
//! 2. Trusted transcript language metadata (known non-en/zh tags return `None`).
//! 3. Multi-cue script and lexical sampling; Japanese Kana, Korean Hangul,
//!    other scripts, non-English European Latin text, and low-confidence
//!    samples return `None` so callers keep the original text intact.
use super::PackId;
use crate::config::SubtitleTranslationDirection;

const MAX_SAMPLED_CUES: usize = 80;

const EN_STOPWORDS: &[&str] = &[
    "the", "and", "to", "of", "in", "is", "that", "for", "it", "with", "as", "on", "be", "are",
    "this", "was", "you", "we", "have", "not", "but", "they", "from", "at", "or", "by", "one",
    "all", "would", "there", "their", "what", "so", "if", "about", "who", "get", "which", "can",
    "will", "just", "hello", "welcome", "today", "podcast", "episode", "thanks", "here", "our",
    "your", "been", "were", "has", "had", "more", "when", "into", "out", "now", "like", "very",
];

const NON_EN_LATIN_STOPWORDS: &[&str] = &[
    // German
    "der", "die", "das", "und", "nicht", "ich", "ein", "eine", "ist", "mit", "auf", "für", "wir",
    "sie", "auch", "sind", "aber", "oder", // French
    "les", "des", "est", "une", "que", "pour", "dans", "avec", "pas", "sur", "nous", "vous",
    "mais", "qui", "sont", "cette", "tout", "elle", // Spanish / Portuguese
    "los", "las", "una", "por", "para", "con", "del", "pero", "como", "más", "todo", "muy",
    "también", "não", "uma", "com", "você", "isso", "muito", // Italian / Dutch
    "che", "non", "per", "sono", "della", "anche", "questo", "het", "een", "van", "dat", "niet",
    "voor", "maar",
];

/// Returns true when a cue carries no alphabetic lexical content (blank,
/// punctuation, numbers, or sound markers).
pub fn should_skip_translation(text: &str) -> bool {
    !text.chars().any(char::is_alphabetic)
}

fn is_han(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x20000..=0x2A6DF
            | 0x2A700..=0x2B73F
            | 0x2B740..=0x2B81F
            | 0x2B820..=0x2CEAF
            | 0x2CEB0..=0x2EBEF
            | 0x30000..=0x3134F
    )
}

fn is_kana(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x309F | 0x30A0..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F
    )
}

fn is_hangul(c: char) -> bool {
    matches!(
        c as u32,
        0x1100..=0x11FF | 0x3130..=0x318F | 0xAC00..=0xD7AF
    )
}

fn is_latin(c: char) -> bool {
    c.is_ascii_alphabetic()
        || matches!(
            c as u32,
            0x00C0..=0x00D6
                | 0x00D8..=0x00F6
                | 0x00F8..=0x024F
                | 0x1E00..=0x1EFF
        )
}

fn parse_lang_tag(raw: &str) -> Option<Option<PackId>> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed == "auto" || trimmed == "und" {
        return None;
    }
    let primary = trimmed.split(['-', '_']).next().unwrap_or(trimmed.as_str());
    match primary {
        "zh" | "yue" | "cmn" | "wuu" | "nan" | "hak" => Some(Some(PackId::ZhEn)),
        "en" => Some(Some(PackId::EnZh)),
        _ => Some(None),
    }
}

/// Resolves a stable translation direction (`en-zh` or `zh-en`), or returns
/// `None` when the source language is unsupported or confidence is too low.
pub fn detect_direction(
    cues: &[&str],
    explicit: SubtitleTranslationDirection,
    transcript_lang: Option<&str>,
    config_asr_lang: &str,
) -> Option<PackId> {
    match explicit {
        SubtitleTranslationDirection::EnZh => return Some(PackId::EnZh),
        SubtitleTranslationDirection::ZhEn => return Some(PackId::ZhEn),
        SubtitleTranslationDirection::Auto => {}
    }

    if let Some(tag) = transcript_lang
        && let Some(resolved) = parse_lang_tag(tag)
    {
        return resolved;
    }

    let mut han = 0usize;
    let mut kana = 0usize;
    let mut hangul = 0usize;
    let mut latin_ascii = 0usize;
    let mut latin_diacritic = 0usize;
    let mut other_script = 0usize;
    let mut en_hits = 0usize;
    let mut non_en_hits = 0usize;
    let mut latin_words = 0usize;
    let mut sampled = 0usize;

    for cue in cues {
        if sampled >= MAX_SAMPLED_CUES {
            break;
        }
        let s = cue.trim();
        if s.is_empty() {
            continue;
        }
        let mut saw_alpha = false;
        for ch in s.chars() {
            if is_han(ch) {
                han += 1;
                saw_alpha = true;
            } else if is_kana(ch) {
                kana += 1;
                saw_alpha = true;
            } else if is_hangul(ch) {
                hangul += 1;
                saw_alpha = true;
            } else if ch.is_ascii_alphabetic() {
                latin_ascii += 1;
                saw_alpha = true;
            } else if is_latin(ch) {
                latin_diacritic += 1;
                saw_alpha = true;
            } else if ch.is_alphabetic() {
                other_script += 1;
                saw_alpha = true;
            }
        }
        for raw_word in s.split(|c: char| !c.is_alphabetic()) {
            if raw_word.len() < 2 {
                continue;
            }
            if raw_word.chars().all(is_latin) {
                latin_words += 1;
                let lower = raw_word.to_ascii_lowercase();
                if EN_STOPWORDS.contains(&lower.as_str()) {
                    en_hits += 1;
                }
                if NON_EN_LATIN_STOPWORDS.contains(&lower.as_str()) {
                    non_en_hits += 1;
                }
            }
        }
        if saw_alpha {
            sampled += 1;
        }
    }

    let latin = latin_ascii + latin_diacritic;
    let total = han + kana + hangul + latin + other_script;
    if total == 0 {
        return parse_lang_tag(config_asr_lang).flatten();
    }

    // Reject Japanese (Kana presence alongside Kanji), Korean (Hangul), and
    // other non-en/zh scripts instead of mistranslating.
    if kana > 0 && kana * 20 >= han + kana {
        return None;
    }
    if hangul > 0 && hangul * 10 >= hangul + han + latin {
        return None;
    }
    if other_script * 5 >= total {
        return None;
    }

    // Chinese: Han has ~3x information density per rune compared to Latin, so a
    // Chinese podcast mentioning English terms ("API", "AI") stays well above
    // 15% Han share and han*3 >= latin.
    if kana == 0 && han > 0 && han * 100 >= (han + latin) * 15 && han * 3 >= latin {
        if han >= 2 || (latin == 0 && parse_lang_tag(config_asr_lang) == Some(Some(PackId::ZhEn))) {
            return Some(PackId::ZhEn);
        }
        return None;
    }

    if latin > 0 && han * 3 < latin {
        // High accented-Latin share strongly indicates French/German/Spanish/Portuguese/Vietnamese.
        if latin_diacritic * 100 >= latin * 4 {
            return None;
        }
        if non_en_hits >= 2 && non_en_hits > en_hits {
            return None;
        }
        if en_hits >= 1
            || (latin >= 12 && latin_words >= 3 && non_en_hits == 0)
            || parse_lang_tag(config_asr_lang) == Some(Some(PackId::EnZh))
        {
            return Some(PackId::EnZh);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_direction_and_trusted_metadata_take_precedence() {
        assert_eq!(
            detect_direction(
                &["你好世界"],
                SubtitleTranslationDirection::EnZh,
                Some("zh-CN"),
                "zh"
            ),
            Some(PackId::EnZh)
        );
        assert_eq!(
            detect_direction(
                &["Hello world"],
                SubtitleTranslationDirection::ZhEn,
                Some("en-US"),
                "en"
            ),
            Some(PackId::ZhEn)
        );
        assert_eq!(
            detect_direction(
                &["Ambiguous"],
                SubtitleTranslationDirection::Auto,
                Some("en-GB"),
                "auto"
            ),
            Some(PackId::EnZh)
        );
        assert_eq!(
            detect_direction(
                &["Ambiguous"],
                SubtitleTranslationDirection::Auto,
                Some("zh-Hans"),
                "auto"
            ),
            Some(PackId::ZhEn)
        );
        // Unsupported explicit transcript language returns None rather than mistranslating.
        assert_eq!(
            detect_direction(
                &["Hello world"],
                SubtitleTranslationDirection::Auto,
                Some("ja"),
                "auto"
            ),
            None
        );
        assert_eq!(
            detect_direction(
                &["Hello world"],
                SubtitleTranslationDirection::Auto,
                Some("fr-FR"),
                "auto"
            ),
            None
        );
    }

    #[test]
    fn detects_english_and_chinese_while_rejecting_japanese_korean_and_european_latin() {
        assert_eq!(
            detect_direction(
                &["Welcome to the show today.", "We are talking about APIs."],
                SubtitleTranslationDirection::Auto,
                None,
                "auto"
            ),
            Some(PackId::EnZh)
        );
        assert_eq!(
            detect_direction(
                &["今天聊聊 Rust 和 AI 工具链。", "效果还不错。"],
                SubtitleTranslationDirection::Auto,
                None,
                "auto"
            ),
            Some(PackId::ZhEn)
        );
        // Japanese with Kanji + Kana must NOT be classified as Chinese.
        assert_eq!(
            detect_direction(
                &[
                    "今日は東京の天気について話します。",
                    "よろしくお願いします。"
                ],
                SubtitleTranslationDirection::Auto,
                None,
                "auto"
            ),
            None
        );
        // Korean Hangul must NOT be classified as Chinese or English.
        assert_eq!(
            detect_direction(
                &["안녕하세요 오늘 방송을 시작합니다."],
                SubtitleTranslationDirection::Auto,
                None,
                "auto"
            ),
            None
        );
        // French / German / Spanish Latin transcripts must NOT be mistranslated as English.
        assert_eq!(
            detect_direction(
                &["Bonjour à tous, nous parlons avec des invités pour cette émission."],
                SubtitleTranslationDirection::Auto,
                None,
                "auto"
            ),
            None
        );
        assert_eq!(
            detect_direction(
                &[
                    "Hallo und willkommen, wir sprechen heute mit der Redaktion nicht über das Wetter."
                ],
                SubtitleTranslationDirection::Auto,
                None,
                "auto"
            ),
            None
        );
        assert_eq!(
            detect_direction(
                &["Hola a todos, para esta edición hablamos con los invitados pero sin prisa."],
                SubtitleTranslationDirection::Auto,
                None,
                "auto"
            ),
            None
        );
        // Low-confidence / non-lexical input returns None.
        assert_eq!(
            detect_direction(
                &["12345", "..."],
                SubtitleTranslationDirection::Auto,
                None,
                "auto"
            ),
            None
        );
        assert_eq!(
            detect_direction(&["OK"], SubtitleTranslationDirection::Auto, None, "auto"),
            None
        );
    }

    #[test]
    fn skip_check_ignores_punctuation_and_digits() {
        assert!(should_skip_translation(""));
        assert!(should_skip_translation("  ... 12345 — ♪ "));
        assert!(!should_skip_translation("Hello 123"));
        assert!(!should_skip_translation("你好"));
    }
}
