//! Optional offline subtitle translation backed by an isolated internal
//! `fxtranslate` subprocess (`lean-embed`, `mmap`, `portable`) and an
//! incremental SQLite translation cache. Network model installation is always
//! explicit.
pub mod cache;
pub mod controller;
pub mod lang;
pub mod models;
pub mod worker;

pub use controller::{Controller, TranslationSnapshot, TranslationStatus};
pub use lang::{detect_direction, should_skip_translation};
pub use models::{Action, InferenceLock, ModelAction, ResourceLock, acquire_inference, manage};
pub use worker::{BatchItem, INTERNAL_WORKER_ARG, ProbeInfo, WorkerClient, run_internal_worker};

use sha2::{Digest, Sha256};

pub const VOCAB_MODE_FULL: &str = "full";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PackId {
    EnZh,
    ZhEn,
}

impl PackId {
    pub const ALL: [Self; 2] = [Self::EnZh, Self::ZhEn];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::EnZh => "en-zh",
            Self::ZhEn => "zh-en",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id.trim() {
            "en-zh" => Some(Self::EnZh),
            "zh-en" => Some(Self::ZhEn),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::EnZh => "en→zh",
            Self::ZhEn => "zh→en",
        }
    }
}

/// Strips control characters and trims surrounding whitespace, returning `None`
/// when nothing displayable remains (e.g. control-only output such as `"\u{0007}"`).
pub(crate) fn clean_translation_text(raw: &str) -> Option<String> {
    let cleaned = crate::clean_text(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else if trimmed.len() == cleaned.len() {
        Some(cleaned)
    } else {
        Some(trimmed.to_owned())
    }
}

/// Stable per-cue identity key derived from timing and normalized whitespace so
/// incremental ASR updates or subtitle re-imports never map stale translations
/// onto changed source text.
pub fn cue_key(start_ms: u64, end_ms: u64, text: &str) -> String {
    let mut norm = String::with_capacity(text.len());
    for (idx, word) in text.split_whitespace().enumerate() {
        if idx > 0 {
            norm.push(' ');
        }
        norm.push_str(word);
    }
    let mut hasher = Sha256::new();
    hasher.update(start_ms.to_string().as_bytes());
    hasher.update(b"|");
    hasher.update(end_ms.to_string().as_bytes());
    hasher.update(b"|");
    hasher.update(norm.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cue_key_is_stable_across_whitespace_normalization_and_sensitive_to_timing() {
        let a = cue_key(1000, 2500, "  Hello   world! ");
        let b = cue_key(1000, 2500, "Hello world!");
        let c = cue_key(1001, 2500, "Hello world!");
        let d = cue_key(1000, 2500, "Hello there!");
        assert_eq!(a.len(), 16);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
    }
}
