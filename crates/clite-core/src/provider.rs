//! The provider interface the agent loop calls (implemented in `clite-providers`).

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::error::ProviderError;
use crate::types::{ChatRequest, NormalizedResponse, StreamChunk};

/// Receives streaming chunks. Must return quickly.
pub type ChunkFn<'a> = &'a (dyn Fn(StreamChunk) + Send + Sync);

#[async_trait]
pub trait Provider: Send + Sync {
    /// Provider name as configured (e.g. "openai", "anthropic", "mock").
    fn name(&self) -> &str;
    /// Send one request, streaming chunks to `on_chunk`, and return the full normalised
    /// response. Cancelling `cancel` aborts the call with `ProviderError::Cancelled`.
    async fn complete(
        &self,
        request: &ChatRequest,
        on_chunk: ChunkFn<'_>,
        cancel: &CancellationToken,
    ) -> Result<NormalizedResponse, ProviderError>;
    /// Context window of `model` in tokens, when known.
    fn context_length(&self, model: &str) -> Option<u64> {
        let _ = model;
        None
    }
}
