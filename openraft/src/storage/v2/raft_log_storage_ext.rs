use openraft_macros::add_async_trait;
use openraft_macros::since;

use crate::OptionalSend;
use crate::RaftTypeConfig;
use crate::StorageError;
use crate::errors::StorageIOResult;
use crate::storage::BlockingAppendError;
use crate::storage::IOFlushed;
use crate::storage::RaftLogStorage;
use crate::type_config::TypeConfigExt;

/// Extension trait for RaftLogStorage to provide utility methods.
///
/// All methods in this trait are provided with a default implementation.
#[add_async_trait]
pub trait RaftLogStorageExt<C>: RaftLogStorage<C>
where C: RaftTypeConfig
{
    /// Appends log entries and waits until the storage reports whether they are flushed.
    ///
    /// It calls [`RaftLogStorage::append()`] with an [`IOFlushed`] callback, then waits until the
    /// storage reports the result through the callback, which may happen before or after
    /// `append()` returns.
    ///
    /// # Errors
    ///
    /// - [`BlockingAppendError::StorageError`] if `append()` returns an error, or the storage
    ///   reports one through the callback.
    /// - [`BlockingAppendError::CallbackDropped`] if the storage drops the callback without
    ///   reporting a result. Whether the entries are persisted is then unknown.
    #[since(
        version = "0.10.3",
        change = "returns `BlockingAppendError`, which tells a dropped callback apart from a storage error"
    )]
    async fn blocking_append<I>(&mut self, entries: I) -> Result<(), BlockingAppendError<C>>
    where
        I: IntoIterator<Item = C::Entry> + OptionalSend,
        I::IntoIter: OptionalSend,
    {
        let entries = entries.into_iter().collect::<Vec<_>>();

        let (tx, rx) = C::oneshot();

        let callback = IOFlushed::<C>::signal(tx);
        self.append(entries, callback).await.sto_write_logs()?;

        let result = rx.await.map_err(|_e| BlockingAppendError::CallbackDropped)?;

        result.map_err(|e| StorageError::write_logs(C::err_from_error(&e)))?;
        Ok(())
    }
}

impl<C, T> RaftLogStorageExt<C> for T
where
    T: RaftLogStorage<C>,
    C: RaftTypeConfig,
{
}

#[cfg(test)]
mod raft_log_storage_ext_test;
