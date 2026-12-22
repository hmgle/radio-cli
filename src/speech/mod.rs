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
