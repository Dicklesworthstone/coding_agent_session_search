//! Finish only the bounded watch batch already admitted when a stop arrives.
//!
//! Cancellation remains latched on the shared progress object. Deferral applies
//! only to its owner thread and lasts through that batch's canonical and lexical
//! publication. Other threads, later chunks, and archive-wide repairs still see
//! the stop request.

use std::cell::RefCell;
use std::sync::Arc;

use super::IndexingProgress;
use crate::franken_sync::{CancellationHandle, CancellationScope};

thread_local! {
    static FINISHING_BATCH: RefCell<Option<Arc<()>>> = const { RefCell::new(None) };
}

pub(super) fn is_deferred(progress: &IndexingProgress) -> bool {
    FINISHING_BATCH.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|identity| Arc::ptr_eq(identity, &progress.stop_deferral_identity))
    })
}

/// The SQL scope also makes this guard thread-affine. Unwinding restores both
/// the previous progress scope and the caller's SQL cancellation authority.
pub(super) struct AdmittedBatch {
    previous: Option<Arc<()>>,
    _sql_scope: CancellationScope,
}

impl AdmittedBatch {
    pub(super) fn enter(
        progress: Option<&IndexingProgress>,
        watch_once: bool,
    ) -> anyhow::Result<Option<Self>> {
        let Some(progress) = progress.filter(|_| watch_once) else {
            return Ok(None);
        };
        // Choosing a chunk does not authorize starting it after cancellation.
        // Only a stop arriving after this admission may defer to its boundary.
        if progress.stop_requested() {
            return Err(super::IndexInterrupted.into());
        }
        let previous = FINISHING_BATCH
            .with(|slot| slot.replace(Some(Arc::clone(&progress.stop_deferral_identity))));
        Ok(Some(Self {
            previous,
            // Do not clear or replace the shared cancellation handle. A fresh
            // thread-local scope lets the admitted writes finish while the
            // original cancelled handle remains latched for every other user.
            _sql_scope: CancellationHandle::default().enter(),
        }))
    }
}

impl Drop for AdmittedBatch {
    fn drop(&mut self) {
        FINISHING_BATCH.with(|slot| {
            slot.replace(self.previous.take());
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::franken_sync::{Connection, FrankenError};
    use crate::indexer::IndexInterrupted;

    #[test]
    fn stop_before_watch_batch_admission_is_never_deferred() -> anyhow::Result<()> {
        let progress = IndexingProgress::default();
        progress.request_stop();
        let error = match AdmittedBatch::enter(Some(&progress), true) {
            Err(error) => error,
            Ok(_) => anyhow::bail!("a stopped run admitted another watch batch"),
        };
        assert!(error.downcast_ref::<IndexInterrupted>().is_some());
        assert!(!is_deferred(&progress));
        assert!(progress.storage_cancellation.is_cancelled());
        Ok(())
    }

    #[test]
    fn admitted_watch_batch_keeps_stop_latched_and_restores_sql_cancellation() -> anyhow::Result<()>
    {
        let progress = Arc::new(IndexingProgress::default());
        let unrelated = IndexingProgress::default();
        let connection = Connection::open(":memory:")?;
        connection.execute("CREATE TABLE committed_batch(value INTEGER)")?;
        let original_sql_scope = progress.storage_cancellation.enter();
        let batch = AdmittedBatch::enter(Some(&progress), true)?;
        progress.request_stop();
        unrelated.request_stop();

        assert!(progress.stop_requested());
        assert!(progress.storage_cancellation.is_cancelled());
        progress.check_stop()?;
        assert!(
            AdmittedBatch::enter(Some(&progress), true).is_err(),
            "an existing deferral must not admit another batch after stop"
        );
        progress.check_stop()?;
        assert!(unrelated.check_stop().is_err());
        std::thread::scope(|scope| {
            scope.spawn(|| {
                assert!(progress.stop_requested());
                assert!(progress.check_stop().is_err());
            });
        });
        connection.execute("INSERT INTO committed_batch VALUES (1)")?;

        drop(batch);
        assert!(progress.check_stop().is_err());
        assert!(AdmittedBatch::enter(Some(&progress), true).is_err());
        assert!(matches!(
            connection.execute("INSERT INTO committed_batch VALUES (2)"),
            Err(FrankenError::Abort)
        ));
        drop(original_sql_scope);
        assert_eq!(
            connection.query("SELECT value FROM committed_batch")?.len(),
            1
        );
        connection.close()?;
        Ok(())
    }

    #[test]
    fn unwinding_an_admitted_watch_batch_restores_the_stop_boundary() {
        let progress = IndexingProgress::default();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _batch = AdmittedBatch::enter(Some(&progress), true).unwrap();
            progress.request_stop();
            assert!(progress.check_stop().is_ok());
            panic!("publication failed while finishing an admitted batch");
        }));
        assert!(result.is_err());
        assert!(progress.stop_requested());
        assert!(progress.check_stop().is_err());
        assert!(!is_deferred(&progress));
    }
}
