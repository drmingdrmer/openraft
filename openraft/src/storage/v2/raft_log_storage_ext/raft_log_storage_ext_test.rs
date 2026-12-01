use std::fmt::Debug;
use std::io;
use std::ops::RangeBounds;

use super::RaftLogStorageExt;
use crate::OptionalSend;
use crate::RaftLogReader;
use crate::StorageError;
use crate::engine::testing::UTConfig;
use crate::engine::testing::log_id;
use crate::entry::RaftEntry;
use crate::storage::BlockingAppendError;
use crate::storage::IOFlushed;
use crate::storage::LogState;
use crate::storage::RaftLogStorage;
use crate::type_config::TypeConfigExt;
use crate::type_config::alias::EntryOf;
use crate::type_config::alias::LogIdOf;
use crate::type_config::alias::VoteOf;

/// What `FlushStore::append()` does with its callback.
#[derive(Debug, Clone, Copy)]
enum OnAppend {
    /// Report success through the callback.
    ReportOk,
    /// Report an I/O error through the callback.
    ReportErr,
    /// Return an I/O error from `append()`, dropping the callback.
    ReturnErr,
    /// Return `Ok(())` from `append()` and drop the callback without reporting.
    DropCallback,
}

/// A log store that only appends, handling each callback as `on_append` says.
struct FlushStore {
    on_append: OnAppend,
}

impl RaftLogReader<UTConfig> for FlushStore {
    async fn try_get_log_entries<R>(&mut self, _range: R) -> Result<Vec<EntryOf<UTConfig>>, io::Error>
    where R: RangeBounds<u64> + Clone + Debug + OptionalSend {
        unreachable!()
    }

    async fn read_vote(&mut self) -> Result<Option<VoteOf<UTConfig>>, io::Error> {
        unreachable!()
    }
}

impl RaftLogStorage<UTConfig> for FlushStore {
    type LogReader = Self;

    async fn get_log_state(&mut self) -> Result<LogState<UTConfig>, io::Error> {
        unreachable!()
    }

    async fn get_log_reader(&mut self) -> Self::LogReader {
        unreachable!()
    }

    async fn save_vote(&mut self, _vote: &VoteOf<UTConfig>) -> Result<(), io::Error> {
        unreachable!()
    }

    async fn append<I>(&mut self, _entries: I, callback: IOFlushed<UTConfig>) -> Result<(), io::Error>
    where
        I: IntoIterator<Item = EntryOf<UTConfig>> + OptionalSend,
        I::IntoIter: OptionalSend,
    {
        match self.on_append {
            OnAppend::ReportOk => callback.io_completed(Ok(())),
            OnAppend::ReportErr => callback.io_completed(Err(io::Error::other("flush failed"))),
            OnAppend::ReturnErr => return Err(io::Error::other("append failed")),
            OnAppend::DropCallback => drop(callback),
        }
        Ok(())
    }

    async fn truncate_after(&mut self, _last_log_id: Option<LogIdOf<UTConfig>>) -> Result<(), io::Error> {
        unreachable!()
    }

    async fn purge(&mut self, _log_id: LogIdOf<UTConfig>) -> Result<(), io::Error> {
        unreachable!()
    }
}

/// `blocking_append()` returns a storage error only for a failed append or flush, and a
/// dropped callback as its own error.
#[test]
fn test_blocking_append_tells_dropped_callback_from_storage_error() {
    UTConfig::<()>::run(async {
        let write_logs_error = |msg: &str| {
            let source = UTConfig::<()>::err_from_error(&io::Error::other(msg));
            BlockingAppendError::StorageError(StorageError::write_logs(source))
        };
        let cases = [
            (OnAppend::ReportOk, Ok(())),
            (OnAppend::ReportErr, Err(write_logs_error("flush failed"))),
            (OnAppend::ReturnErr, Err(write_logs_error("append failed"))),
            (OnAppend::DropCallback, Err(BlockingAppendError::CallbackDropped)),
        ];

        for (on_append, want) in cases {
            tracing::info!(?on_append, "--- append one entry and wait for its flush result");
            {
                let mut store = FlushStore { on_append };
                let got = store.blocking_append([EntryOf::<UTConfig>::new_blank(log_id(1, 1, 1))]).await;
                assert_eq!(want, got, "on_append: {on_append:?}");
            }
        }
    });
}
