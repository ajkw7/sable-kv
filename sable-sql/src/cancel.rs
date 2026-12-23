use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use crate::error::{Result, SqlError};

const IDLE: u8 = 0;
const RUNNING: u8 = 1;
const CANCELLED: u8 = 2;

/// Stops the statement that a [`Session`](crate::Session) is running, from any thread.
#[derive(Debug, Clone, Default)]
pub struct CancelHandle {
    state: Arc<AtomicU8>,
}

impl CancelHandle {
    /// Asks the running statement to stop with the error `57014`. Does nothing if none is
    /// running, so a late request never hits the next statement.
    pub fn cancel(&self) {
        let _ = self
            .state
            .compare_exchange(RUNNING, CANCELLED, Ordering::SeqCst, Ordering::SeqCst);
    }

    /// Accepts requests until the guard is dropped. A nested call leaves that to the outer one.
    pub(crate) fn start(&self) -> RunningGuard {
        let outermost = self
            .state
            .compare_exchange(IDLE, RUNNING, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        RunningGuard {
            handle: outermost.then(|| self.clone()),
        }
    }

    pub(crate) fn check(&self) -> Result<()> {
        if self.state.load(Ordering::Relaxed) == CANCELLED {
            return Err(SqlError::QueryCanceled);
        }
        Ok(())
    }
}

pub(crate) struct RunningGuard {
    handle: Option<CancelHandle>,
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        if let Some(handle) = &self.handle {
            handle.state.store(IDLE, Ordering::SeqCst);
        }
    }
}
