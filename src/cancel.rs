//! Runtime-agnostic cooperative cancellation token.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

#[derive(Default)]
struct CancelState {
    cancelled: Arc<AtomicBool>,
    waiters: Mutex<Vec<Waker>>,
}

/// Cooperative cancellation handle shared across async futures and sync loops.
///
/// Works without a Tokio runtime so minimal `--features cli` builds remain
/// runtime-independent.
#[derive(Clone, Default)]
pub struct CancelToken {
    state: Arc<CancelState>,
}

impl fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl CancelToken {
    /// Creates an active, uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks this token as cancelled and wakes all pending waiters.
    pub fn cancel(&self) {
        self.state.cancelled.store(true, Ordering::Release);
        let waiters = {
            let mut guard = self
                .state
                .waiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        for waker in waiters {
            waker.wake();
        }
    }

    /// Returns `true` if cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::Acquire)
    }

    /// Clears the cancellation flag so the token can be reused.
    pub fn reset(&self) {
        self.state.cancelled.store(false, Ordering::Release);
    }

    /// Returns the underlying atomic flag for synchronous polling loops.
    pub fn as_atomic_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.state.cancelled)
    }

    /// Resolves once [`Self::cancel`] is invoked.
    pub async fn cancelled(&self) {
        CancelFuture {
            state: Arc::clone(&self.state),
        }
        .await;
    }
}

struct CancelFuture {
    state: Arc<CancelState>,
}

impl Future for CancelFuture {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.state.cancelled.load(Ordering::Acquire) {
            return Poll::Ready(());
        }
        let mut waiters = self
            .state
            .waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Re-check under the lock so a concurrent `cancel()` cannot be missed.
        if self.state.cancelled.load(Ordering::Acquire) {
            return Poll::Ready(());
        }
        if !waiters.iter().any(|w| w.will_wake(cx.waker())) {
            waiters.push(cx.waker().clone());
        }
        Poll::Pending
    }
}

#[cfg(feature = "adk")]
pub(crate) async fn race_cancel<T, F>(
    cancel: Option<&CancelToken>,
    fut: F,
) -> Result<T, ()>
where
    F: Future<Output = T>,
{
    let Some(token) = cancel else {
        return Ok(fut.await);
    };
    if token.is_cancelled() {
        return Err(());
    }
    let cancel_fut = std::pin::pin!(token.cancelled());
    let work_fut = std::pin::pin!(fut);
    match futures::future::select(cancel_fut, work_fut).await {
        futures::future::Either::Left(((), _)) => Err(()),
        futures::future::Either::Right((value, _)) => Ok(value),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::CancelToken;

    #[test]
    fn cancel_token_flag_reset_and_future_wakeup() {
        let token = CancelToken::new();
        let flag = token.as_atomic_flag();
        assert!(!token.is_cancelled());
        assert!(!flag.load(Ordering::Acquire));

        token.cancel();
        assert!(token.is_cancelled());
        assert!(flag.load(Ordering::Acquire));

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            token.cancelled().await;
        });

        token.reset();
        assert!(!token.is_cancelled());
        assert!(!flag.load(Ordering::Acquire));
    }
}
