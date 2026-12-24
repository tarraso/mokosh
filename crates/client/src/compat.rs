//! Platform compatibility layer
//!
//! This module provides a unified API for async primitives across different platforms:
//! - Native (desktop/server): Uses tokio runtime
//! - WASM (browser): Uses futures crate (no tokio runtime needed)

// ============================================================================
// MPSC Channels
// ============================================================================

// WASM has priority - if wasm feature is enabled, use futures mpsc
#[cfg(feature = "wasm")]
pub mod mpsc {
    pub use futures::channel::mpsc::*;
}

// Native uses tokio mpsc only if wasm is not enabled
#[cfg(all(feature = "native", not(feature = "wasm")))]
pub mod mpsc {
    pub use tokio::sync::mpsc::*;
}

// Fallback for when neither native nor wasm is enabled (e.g., testing with --no-default-features)
#[cfg(not(any(feature = "native", feature = "wasm")))]
pub mod mpsc {
    pub use futures::channel::mpsc::*;
}

// ============================================================================
// Time utilities
// ============================================================================

// Time utilities only for native (not available in WASM)
#[cfg(all(feature = "native", not(feature = "wasm")))]
pub mod time {
    pub use tokio::time::*;
}

/// Browser timers: tokio has none for WASM.
#[cfg(feature = "wasm")]
pub mod time {
    use std::time::Duration;
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen]
    extern "C" {
        /// The global function, so that it works in web workers, too.
        #[wasm_bindgen(js_name = setTimeout)]
        fn set_timeout(callback: &js_sys::Function, millis: i32) -> JsValue;
    }

    pub async fn sleep(duration: Duration) {
        let millis = i32::try_from(duration.as_millis()).unwrap_or(i32::MAX);
        let fired = js_sys::Promise::new(&mut |resolve, _| {
            set_timeout(&resolve, millis);
        });
        let _ = wasm_bindgen_futures::JsFuture::from(fired).await;
    }
}
