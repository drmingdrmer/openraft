use futures_util::StreamExt;

use super::work::Work;
use crate::RaftLogReader;
use crate::RaftTypeConfig;
use crate::StorageError;
use crate::async_runtime::MpscReceiver;
use crate::async_runtime::MpscSender;
use crate::storage::RaftStateMachine;
use crate::type_config::alias::MpscReceiverOf;
use crate::type_config::alias::MpscSenderOf;

/// The only owner of the log reader; a failed read ends its ordered apply batch, and no read
/// follows it.
pub(super) struct Reader<C, SM, LR>
where
    C: RaftTypeConfig,
    SM: RaftStateMachine<C>,
    LR: RaftLogReader<C>,
{
    reader: LR,
    incoming: MpscReceiverOf<C, Work<C, SM>>,
    output: MpscSenderOf<C, Work<C, SM>>,
}

impl<C, SM, LR> Reader<C, SM, LR>
where
    C: RaftTypeConfig,
    SM: RaftStateMachine<C>,
    LR: RaftLogReader<C>,
{
    pub(super) fn new(
        reader: LR,
        incoming: MpscReceiverOf<C, Work<C, SM>>,
        output: MpscSenderOf<C, Work<C, SM>>,
    ) -> Self {
        Self {
            reader,
            incoming,
            output,
        }
    }

    /// Read the entries of each apply batch and forward the batch to the applier, in order.
    ///
    /// # A read error
    ///
    /// The reader stops reading a stream at its first error and never polls it again, because a
    /// custom [`RaftLogReader::entries_stream()`] need not end after an error. Reading such a
    /// stream to its end stalled the worker. For example, with the commands `Apply [1,1]`,
    /// `Apply [2,3]` and `Apply [4,4]`, and a stream that fails at entry 3:
    ///
    /// 1. The reader reads `[1,1]` and forwards it. The applier starts applying it.
    /// 2. The reader calls `entries_stream(2..4)`. In this log store the stream is the receiver of
    ///    a channel that a background read task feeds. The task sends entry 2, fails to read entry
    ///    3 and sends the error, then stops reading and waits for shutdown, still holding the
    ///    sender. The stream has yielded entry 2 and the error, and it ends only when the task
    ///    drops the sender.
    /// 3. Reading the stream to its end, as `collect()` does, keeps the error as an ordinary item
    ///    and polls the stream again: a `Stream` may yield more items after an `Err`, and only
    ///    `None` ends it. That poll stays pending while the task waits, so the reader never
    ///    forwards `[2,3]`.
    /// 4. The applier finishes `[1,1]`, reports it to RaftCore, and waits for the next batch, which
    ///    never comes.
    /// 5. Intake forwards `[4,4]` to the reader, where it waits behind `[2,3]`. A later command
    ///    such as `BuildSnapshot` waits for the applier to run it, and intake takes no command
    ///    until then.
    /// 6. Entries 2 and later are never applied, and RaftCore never receives the error.
    ///
    /// Stopping at the error, the reader forwards `[2,3]` with entry 2 followed by the error in
    /// step 3. `apply()` receives entry 2, then the error, and returns it. The applier then ends
    /// the worker, and RaftCore receives the `StorageError` of log 3.
    ///
    /// The error travels inside the batch. If this function returned it instead, `try_join3` would
    /// cancel the applier while it still applies `[1,1]`, and RaftCore would never learn whether
    /// `[1,1]` was applied.
    ///
    /// After it forwards `[2,3]`, the reader neither reads on nor returns. It waits until the
    /// applier's error ends the worker and drops this future:
    ///
    /// - If it read on, it would forward `[4,4]` while the applier still applies `[1,1]`. The
    ///   applier would then merge `[2,3]` and `[4,4]` into `[2,4]`, and the error would name log 4
    ///   instead of log 3.
    /// - If it returned, it would drop its input channel. Intake's next send to it would fail, so
    ///   intake would return and drop the command channel. RaftCore's next command send would then
    ///   fail, and RaftCore would stop with `Fatal::Stopped` if that happened before it read the
    ///   error.
    pub(super) async fn run(self) -> Result<(), StorageError<C>> {
        let mut reader = self.reader;
        let mut incoming = self.incoming.peekable();
        while let Some(mut work) = incoming.recv().await {
            work.coalesce(&mut incoming);
            let mut failed = false;
            if let Work::Apply(batch) = &mut work {
                let since = batch.since();
                let end = batch.end();
                let stream = reader.entries_stream(since..end).await;
                let mut stream = std::pin::pin!(stream);
                // Stop at the first error and drop the stream without polling it again; see "A
                // read error" above.
                while let Some(entry) = stream.next().await {
                    failed = entry.is_err();
                    batch.entries.push(entry);
                    if failed {
                        break;
                    }
                }
            }
            let sent = self.output.send(work).await;
            if sent.is_err() {
                return Ok(());
            }
            if failed {
                // Wait until the applier's error ends the worker and drops this future: reading on
                // would let a later batch join the failed one, and returning would let RaftCore
                // stop without receiving the error. See "A read error" above.
                return std::future::pending().await;
            }
        }
        Ok(())
    }
}
