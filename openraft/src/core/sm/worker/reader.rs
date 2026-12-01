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
                // A stream need not end after an error, and its next item may never come: stop
                // at the error and drop the stream without polling it again.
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
                // The applier returns this batch's error, which ends the worker and drops this
                // future. Until then, read nothing more, so that no later batch joins the failed
                // one, and keep both channels open: returning would let intake drop the command
                // channel, and RaftCore would stop without receiving the error.
                return std::future::pending().await;
            }
        }
        Ok(())
    }
}
