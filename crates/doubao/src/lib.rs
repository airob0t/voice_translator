#![forbid(unsafe_code)]

//! Doubao (ByteDance openspeech) V4 translator client.
//!
//! Wire format: `TranslateRequest` / `TranslateResponse` protobuf messages
//! exchanged as WebSocket **binary** frames. No outer framing header.
//! Auth lives in HTTP headers on the WS upgrade. See `business_v4_darwin.go`
//! / `common.go` in the Go source tree for the contract this mirrors.

pub mod client;
pub mod dial;
pub mod error;

pub use client::DoubaoClient;
pub use error::DoubaoError;

pub const DEFAULT_HOST: &str = "wss://openspeech.bytedance.com";
pub const DEFAULT_ENDPOINT: &str = "api/v4/ast/v2/translate";
pub const DEFAULT_RESOURCE_ID: &str = "volc.service_type.10053";

/// Default audio chunk size pushed per upstream send: 16 kHz mono int16
/// for 100 ms (= 3200 bytes), matching `business_v4_darwin.go::translateV4`.
pub const DEFAULT_CHUNK_BYTES: usize = 3200;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_match_go_defaults() {
        assert_eq!(DEFAULT_HOST, "wss://openspeech.bytedance.com");
        assert_eq!(DEFAULT_ENDPOINT, "api/v4/ast/v2/translate");
        assert_eq!(DEFAULT_RESOURCE_ID, "volc.service_type.10053");
        assert_eq!(DEFAULT_CHUNK_BYTES, 3200);
    }
}
