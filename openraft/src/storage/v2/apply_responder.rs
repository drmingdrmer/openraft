use crate::RaftTypeConfig;
use crate::storage::v2::apply_responder_inner::ApplyResponderInner;

/// Responder for sending client write responses after applying an entry.
///
/// This wrapper enables zero-allocation response handling by allowing state machines
/// to send responses immediately after applying each entry, rather than buffering
/// them in a Vec.
///
/// # Construction
///
/// This type cannot be constructed by user code. Instances are provided by
/// Openraft when entries are passed to [`RaftStateMachine::apply`](super::RaftStateMachine::apply).
/// State machine implementations must call [`send()`](Self::send) after applying each entry.
///
/// # Missing response
///
/// If the state machine does not call `send()`, the client gets no response. What the client
/// observes depends on what happens to the responder:
///
/// - While the state machine keeps the responder without calling `send()`, the client keeps
///   waiting: [`Raft::client_write`](crate::Raft::client_write) does not return.
/// - Dropping the responder without calling `send()` closes the response channel, and
///   `client_write` returns a [`Fatal`] error instead of the response. If RaftCore stops within one
///   second, the error is the one that stopped it; otherwise it is [`Fatal::Stopped`], even though
///   RaftCore is still running. [`Raft::client_write_many`](crate::Raft::client_write_many) yields
///   the same error in place of the entry's result, and ends its stream.
///
/// In neither case does the client learn whether the entry was applied: the state machine may
/// have applied it before it lost the responder. For a write submitted through
/// [`Raft::client_write_ff`](crate::Raft::client_write_ff) with a custom responder, dropping this
/// type drops that responder without a result; the [`Responder`] lifecycle contract describes how
/// such a responder should notify its waiter.
///
/// [`Fatal`]: crate::errors::Fatal
/// [`Fatal::Stopped`]: crate::errors::Fatal::Stopped
/// [`Responder`]: crate::raft::responder::Responder#lifecycle-callbacks
///
/// # Example
///
/// ```ignore
/// use openraft::storage::EntryResponder;
/// use openraft::StorageError;
/// use openraft::EntryPayload;
///
/// async fn apply<I>(&mut self, entries: I) -> Result<(), StorageError<C>>
/// where
///     I: IntoIterator<Item = EntryResponder<C>>,
///     I::IntoIter: Send,
/// {
///     for (entry, responder) in entries {
///         // Compute response based on entry type
///         let response = match entry.payload {
///             EntryPayload::Blank => Response::default(),
///             EntryPayload::Normal(ref data) => {
///                 self.apply_normal_entry(data)?;
///                 self.compute_response(data)?
///             }
///             EntryPayload::Membership(ref mem) => {
///                 self.apply_membership_change(mem)?;
///                 Response::default()
///             }
///         };
///
///         // Send response only when there's a client waiting (leader entries)
///         if let Some(responder) = responder {
///             responder.send(response);
///         }
///     }
///     Ok(())
/// }
/// ```
pub struct ApplyResponder<C: RaftTypeConfig> {
    pub(crate) inner: ApplyResponderInner<C>,
}

impl<C: RaftTypeConfig> ApplyResponder<C> {
    /// Send the response after applying an entry.
    ///
    /// The response will be returned by [`Raft::client_write`](crate::Raft::client_write).
    /// This method must be called by [`RaftStateMachine::apply`](super::RaftStateMachine::apply).
    /// Without it, `client_write` waits as long as the responder is kept, and returns an error
    /// once the responder is dropped, as [Missing response](ApplyResponder#missing-response)
    /// describes. Neither outcome tells the client whether the entry was applied.
    ///
    /// This can complete `client_write` before `apply()` returns. With relaxed reads
    /// ([`LinearizerOption::with_relaxed`](crate::raft::linearizable_read::LinearizerOption::with_relaxed)), state-machine reads after a successful write response must
    /// include this entry's updates.
    /// If a transaction is published later in `apply()`, delay this call or the client-visible
    /// acknowledgement until publication.
    pub fn send(self, response: C::R) {
        self.inner.send(response)
    }
}
