//! One async runtime for a setup invocation.

use std::sync::OnceLock;

/// Owns the setup runtime so every asynchronous resolution and preparation
/// call shares one runtime instead of each stage building its own. The runtime
/// starts on first use, so a setup path that never needs async work builds
/// none.
pub struct SetupSession {
    runtime: OnceLock<Result<tokio::runtime::Runtime, String>>,
}

impl Default for SetupSession {
    fn default() -> Self {
        Self::new()
    }
}

impl SetupSession {
    pub fn new() -> Self {
        Self {
            runtime: OnceLock::new(),
        }
    }

    fn runtime(&self) -> std::io::Result<&tokio::runtime::Runtime> {
        match self.runtime.get_or_init(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())
        }) {
            Ok(runtime) => Ok(runtime),
            Err(error) => Err(std::io::Error::other(error.clone())),
        }
    }

    pub fn block_on<F: std::future::Future>(&self, future: F) -> std::io::Result<F::Output> {
        Ok(self.runtime()?.block_on(future))
    }

    /// Release the runtime without waiting for detached best-effort work.
    pub fn shutdown_background(self) {
        if let Some(Ok(runtime)) = self.runtime.into_inner() {
            runtime.shutdown_background();
        }
    }
}
