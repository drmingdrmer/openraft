use openraft_macros::since;

use crate::RaftTypeConfig;
use crate::StorageError;

/// Error returned by [`RaftLogStorageExt::blocking_append()`].
///
/// It tells a failed append or flush apart from a flush whose result never arrived.
///
/// [`RaftLogStorageExt::blocking_append()`]: crate::storage::RaftLogStorageExt::blocking_append
#[since(version = "0.10.3")]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BlockingAppendError<C>
where C: RaftTypeConfig
{
    /// Appending or flushing the entries failed.
    ///
    /// [`RaftLogStorage::append()`] returned an error, or the storage reported one through the
    /// [`IOFlushed`] callback.
    ///
    /// [`RaftLogStorage::append()`]: crate::storage::RaftLogStorage::append
    /// [`IOFlushed`]: crate::storage::IOFlushed
    #[error(transparent)]
    StorageError(#[from] StorageError<C>),

    /// The storage dropped the [`IOFlushed`] callback without reporting a result.
    ///
    /// [`RaftLogStorage::append()`] returned `Ok(())`, but nothing called
    /// [`IOFlushed::io_completed()`] before the callback was dropped, so whether the entries are
    /// persisted is unknown. No storage operation is known to have failed.
    ///
    /// [`RaftLogStorage::append()`]: crate::storage::RaftLogStorage::append
    /// [`IOFlushed`]: crate::storage::IOFlushed
    /// [`IOFlushed::io_completed()`]: crate::storage::IOFlushed::io_completed
    #[error("no flush result: the log storage dropped the IOFlushed callback without calling io_completed()")]
    CallbackDropped,
}
