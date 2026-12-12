//! Web utilities — search backend abstraction and page fetching.
//!
//! Phase 8: Exa-powered search and fetch implementations.

pub mod fetcher;
pub mod search_backend;

/// Cap decompressed bytes even with chunked transfer or no Content-Length.
async fn read_json<T: serde::de::DeserializeOwned>(
    mut response: reqwest::Response,
) -> Result<T, String> {
    const LIMIT: usize = 2 * 1024 * 1024;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "Exa response read failed")?
    {
        if chunk.len() > LIMIT - bytes.len() {
            return Err("Exa response exceeded 2 MiB".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| "invalid Exa response".into())
}
