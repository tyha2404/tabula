//! Bridge between GPUI's main-thread executor and the Tokio runtime that the
//! database drivers need.
//!
//! Driver work is spawned here; the returned handle is a plain future that
//! GPUI tasks can `.await` on the main thread.

use std::future::Future;
use std::sync::OnceLock;

use tabula_core::{Error, Result};
use tokio::runtime::Runtime;

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

fn runtime() -> &'static Runtime {
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("tabula-io")
            .enable_all()
            .build()
            .expect("failed to start the Tokio runtime")
    })
}

/// Run `future` on the Tokio runtime and await its result from anywhere.
pub async fn run<F, T>(future: F) -> Result<T>
where
    F: Future<Output = Result<T>> + Send + 'static,
    T: Send + 'static,
{
    runtime()
        .spawn(future)
        .await
        .unwrap_or_else(|e| Err(Error::Connect(format!("background task failed: {e}"))))
}

/// Run blocking work (keychain, file I/O) on the Tokio blocking pool.
pub async fn blocking<F, T>(f: F) -> Result<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    run(async move {
        tokio::task::spawn_blocking(f)
            .await
            .map_err(|e| Error::Connect(format!("background task failed: {e}")))
    })
    .await
}
