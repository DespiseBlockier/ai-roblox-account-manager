//! Bridges the tokio runtime (used by reqwest) and GPUI's executor.

use std::future::Future;
use std::sync::LazyLock;

use ram_core::{Error, Result};

static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().thread_name("ram-net").build().expect("tokio runtime")
});

/// Runs `fut` on the network runtime; the returned future can be awaited from any executor.
pub fn run<T: Send + 'static>(fut: impl Future<Output = Result<T>> + Send + 'static) -> impl Future<Output = Result<T>> {
    let handle = RUNTIME.spawn(fut);
    async move { handle.await.unwrap_or(Err(Error::Canceled)) }
}

/// Runs blocking work (file IO, PBKDF2) off the UI thread.
pub fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> impl Future<Output = Result<T>> {
    let handle = RUNTIME.spawn_blocking(f);
    async move { handle.await.unwrap_or(Err(Error::Canceled)) }
}

pub async fn sleep(duration: std::time::Duration) {
    let _ = run(async move {
        tokio::time::sleep(duration).await;
        Ok(())
    })
    .await;
}
