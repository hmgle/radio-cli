//! Optional local speech recognition. Network installation is always explicit.
mod chunks;
mod live;
mod models;
pub use live::{Controller, Segment, Snapshot};
pub(crate) use models::validate_model;
pub use models::{Action, InferenceLock, acquire_inference, manage};

pub(crate) use live::transcribe;

pub(crate) use chunks::{
    ChunkRecognizer, DEFAULT_SEEK_PREROLL_MS, DecodedChunk, RETRY_SEEK_PREROLL_MS,
    decode_chunk_with_preroll,
};
pub(crate) use models::check_available as check_transcription;

/// Reports whether ASR text contains at least one Unicode letter or number,
/// filtering punctuation/symbol-only noise while keeping short replies like
/// "嗯", "对", "OK", or "1".
pub(crate) fn has_speech_content(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

/// Reports whether `model` emits reliable per-token timestamps suitable for
/// post-ASR segment duration splitting.
pub(crate) fn supports_token_timestamp_split(model: &str) -> bool {
    matches!(model, "sensevoice-small-int8" | "sensevoice-small-yue-int8")
}
