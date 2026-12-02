//! [`TimedResponses`], the response stream of a `stream_append()` call that fails once the target
//! stops answering.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Context;
use std::task::Poll;

use futures::FutureExt;
use futures::Stream;
use futures::StreamExt;
use futures::channel::oneshot;
use futures::task::AtomicWaker;
use openraft::Instant;
use openraft::errors::Timeout;
use openraft::type_config::TypeConfigExt;
use openraft::type_config::alias::InstantOf;
use openraft::type_config::alias::SleepOf;

use crate::TypeConfig;
use crate::typ::AppendResult;
use crate::typ::RPCError;

/// A timer of the runtime, boxed so that [`TimedResponses`] stays `Unpin`.
type Sleep = Pin<Box<SleepOf<TypeConfig>>>;

/// The requests of one `stream_append()` call that wait for a response.
///
/// The request stream of the call reports each request that gRPC takes to send, and
/// [`TimedResponses`] each response. The target answers each request once, in order.
#[derive(Default)]
pub(crate) struct Waiting {
    state: Mutex<WaitingState>,

    /// Wakes [`TimedResponses`] when a request starts to wait, so that it starts its timer.
    waker: AtomicWaker,
}

#[derive(Default)]
struct WaitingState {
    /// The requests sent and not answered yet.
    count: u64,

    /// When the oldest request that waits started to wait: when it was sent, or when the response
    /// before it arrived, whichever is later. `None` when no request waits.
    since: Option<InstantOf<TypeConfig>>,
}

impl Waiting {
    /// Counts a request that gRPC took to send as waiting for its response.
    pub(crate) fn sent(&self) {
        let mut state = self.state.lock().unwrap();
        state.count += 1;

        if state.since.is_none() {
            state.since = Some(TypeConfig::now());
            drop(state);
            self.waker.wake();
        }
    }

    /// Counts the oldest request that waits as answered.
    fn answered(&self) {
        let mut state = self.state.lock().unwrap();
        state.count = state.count.saturating_sub(1);
        state.since = (state.count > 0).then(TypeConfig::now);
    }

    fn since(&self) -> Option<InstantOf<TypeConfig>> {
        self.state.lock().unwrap().since
    }
}

/// The response stream of a `stream_append()` call, which fails with a [`Timeout`] once a request
/// waits `timeout.timeout` for a response.
///
/// The wait of the oldest request that waits starts when it is sent, or when the response before it
/// arrives, whichever is later. So a stream lives as long as each response arrives in time,
/// and an idle stream, with no request that waits, never times out.
///
/// After the timeout, the stream ends. It ends the request stream of the call when it ends or is
/// dropped, so that gRPC sends no more requests and drops the request stream.
pub(crate) struct TimedResponses<S> {
    /// The responses that gRPC receives; `None` once the stream ended.
    responses: Option<S>,

    /// Ends the request stream when dropped.
    stop_requests: Option<oneshot::Sender<()>>,

    waiting: Arc<Waiting>,

    /// The error to return on timeout, which holds the time a request may wait.
    timeout: Timeout<TypeConfig>,

    /// The deadline of the oldest request that waits, and a timer that fires at it.
    sleep: Option<(InstantOf<TypeConfig>, Sleep)>,
}

impl<S> TimedResponses<S> {
    /// Times the `responses` of the requests that `waiting` counts, and ends them by dropping
    /// `stop_requests`.
    pub(crate) fn new(
        responses: S,
        waiting: Arc<Waiting>,
        stop_requests: oneshot::Sender<()>,
        timeout: Timeout<TypeConfig>,
    ) -> Self {
        TimedResponses {
            responses: Some(responses),
            stop_requests: Some(stop_requests),
            waiting,
            timeout,
            sleep: None,
        }
    }

    /// Ends the stream and its request stream.
    fn stop(&mut self) {
        self.responses = None;
        self.stop_requests = None;
        self.sleep = None;
    }
}

impl<S> Stream for TimedResponses<S>
where S: Stream<Item = Result<AppendResult, RPCError>> + Unpin
{
    type Item = Result<AppendResult, RPCError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        let Some(responses) = this.responses.as_mut() else {
            return Poll::Ready(None);
        };

        // Register before reading `since`, so that a request sent after the read wakes this task.
        this.waiting.waker.register(cx.waker());

        if let Poll::Ready(response) = responses.poll_next_unpin(cx) {
            match response {
                Some(_) => this.waiting.answered(),
                None => this.stop(),
            }
            return Poll::Ready(response);
        }

        // A deadline that the clock cannot represent never comes.
        let deadline = this.waiting.since().and_then(|since| since.checked_add(this.timeout.timeout));
        let Some(deadline) = deadline else {
            this.sleep = None;
            return Poll::Pending;
        };

        let sleep = match this.sleep.take() {
            Some((at, sleep)) if at == deadline => sleep,
            _ => Box::pin(TypeConfig::sleep_until(deadline)),
        };
        let (_, sleep) = this.sleep.insert((deadline, sleep));
        if sleep.poll_unpin(cx).is_pending() {
            return Poll::Pending;
        }

        tracing::warn!(
            "stream_append to node {}: no response within {:?}",
            this.timeout.target,
            this.timeout.timeout
        );
        this.stop();
        Poll::Ready(Some(Err(RPCError::Timeout(this.timeout.clone()))))
    }
}
