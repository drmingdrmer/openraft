//! `NetworkConnection::stream_append()` against a local gRPC server that answers, never answers, or
//! never opens a call.

use std::collections::VecDeque;
use std::future::Future;
use std::future::pending;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::Duration;

use futures::Stream;
use futures::StreamExt;
use futures::channel::mpsc;
use futures::channel::oneshot;
use openraft::errors::Timeout;
use openraft::network::NetStreamAppend;
use openraft::network::RPCOption;
use openraft::network::RPCTypes;
use openraft::type_config::TypeConfigExt;
use openraft::vote::RaftLeaderId;
use openraft::vote::RaftVote;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::Streaming;
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;

use super::NetworkConnection;
use crate::TypeConfig;
use crate::protobuf as pb;
use crate::protobuf::raft_service_server::RaftService;
use crate::protobuf::raft_service_server::RaftServiceServer;
use crate::typ::*;

/// What [`AppendStub`] does with one `stream_append` call.
enum Call {
    /// Never returns from the handler, so the call never opens.
    NeverOpen,
    /// Opens the call, reads every request, and answers none.
    NeverAnswer,
    /// Answers each request after `delay` with its `prev_log_id`, as the target of an entry-less
    /// request does, one request after another.
    Answer { delay: Duration },
}

/// A Raft service that handles each `stream_append` call as the next item of `calls` says.
struct AppendStub {
    calls: Mutex<VecDeque<Call>>,
}

#[tonic::async_trait]
impl RaftService for AppendStub {
    async fn vote(&self, _: Request<pb::VoteRequest>) -> Result<Response<pb::VoteResponse>, Status> {
        Err(Status::unimplemented("vote"))
    }

    async fn pre_vote(&self, _: Request<pb::VoteRequest>) -> Result<Response<pb::VoteResponse>, Status> {
        Err(Status::unimplemented("pre_vote"))
    }

    async fn append_entries(
        &self,
        _: Request<pb::AppendEntriesRequest>,
    ) -> Result<Response<pb::AppendEntriesResponse>, Status> {
        Err(Status::unimplemented("append_entries"))
    }

    async fn snapshot(
        &self,
        _: Request<Streaming<pb::SnapshotRequest>>,
    ) -> Result<Response<pb::SnapshotResponse>, Status> {
        Err(Status::unimplemented("snapshot"))
    }

    type StreamAppendStream = Pin<Box<dyn Stream<Item = Result<pb::AppendEntriesResponse, Status>> + Send>>;

    async fn stream_append(
        &self,
        request: Request<Streaming<pb::AppendEntriesRequest>>,
    ) -> Result<Response<Self::StreamAppendStream>, Status> {
        let call = self.calls.lock().unwrap().pop_front();
        let requests = request.into_inner();

        let responses: Self::StreamAppendStream = match call {
            Some(Call::NeverOpen) => pending().await,
            Some(Call::NeverAnswer) => Box::pin(requests.filter_map(|_| async { None })),
            Some(Call::Answer { delay }) => Box::pin(requests.then(move |request| async move {
                TypeConfig::sleep(delay).await;
                Ok(pb::AppendEntriesResponse {
                    last_log_id: request?.prev_log_id,
                    ..Default::default()
                })
            })),
            None => return Err(Status::unimplemented("no call left")),
        };
        Ok(Response::new(responses))
    }
}

/// Starts an [`AppendStub`] with `calls`, and returns a connection from node 1 to it, as node 2.
fn serve(calls: Vec<Call>) -> NetworkConnection {
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let target = pb::Node {
        node_id: 2,
        rpc_addr: incoming.local_addr().unwrap().to_string(),
    };

    let stub = AppendStub {
        calls: Mutex::new(calls.into()),
    };
    TypeConfig::spawn(Server::builder().add_service(RaftServiceServer::new(stub)).serve_with_incoming(incoming));

    NetworkConnection::new(1, target)
}

/// Returns a request stream fed by the returned sender, and a receiver that resolves once the
/// stream is dropped.
fn input() -> (
    mpsc::UnboundedSender<AppendEntriesRequest>,
    impl Stream<Item = AppendEntriesRequest> + Send + Unpin + 'static,
    oneshot::Receiver<()>,
) {
    let (tx, rx) = mpsc::unbounded();
    let (dropped_tx, dropped_rx) = oneshot::channel();
    let input = rx.map(move |request| {
        let _alive = &dropped_tx;
        request
    });
    (tx, input, dropped_rx)
}

/// An entry-less request of leader node 1 that follows the log id `(3, index)`.
fn request(index: u64) -> AppendEntriesRequest {
    AppendEntriesRequest {
        vote: pb::Vote::from_leader_id(pb::LeaderId::new(3, 1), true),
        prev_log_id: Some(LogId::new(3, index)),
        entries: vec![],
        leader_commit: None,
    }
}

/// The response to [`request(index)`](request).
fn answer(index: u64) -> Option<Result<AppendResult, RPCError>> {
    Some(Ok(Ok(Some(LogId::new(3, index)))))
}

/// Awaits `future`, and fails the test if it takes 10 seconds: then it would wait forever.
async fn within<F>(future: F) -> F::Output
where F: Future + Send {
    TypeConfig::timeout(Duration::from_secs(10), future).await.expect("no result within 10 seconds")
}

/// Opening a call that the target never accepts fails with `Timeout` after `soft_ttl()`, and drops
/// the requests; the next call opens.
#[test]
fn stream_append_times_out_opening_a_call() {
    TypeConfig::run(async {
        let mut connection = serve(vec![Call::NeverOpen, Call::Answer { delay: Duration::ZERO }]);
        let option = RPCOption::new(Duration::from_millis(400));

        tracing::info!(soft_ttl = ?option.soft_ttl(), "--- open a call that node 2 never accepts");
        {
            let (tx, input, input_dropped) = input();
            tx.unbounded_send(request(5)).unwrap();

            let result = within(connection.stream_append(input, option.clone())).await;

            let timeout = Timeout {
                action: RPCTypes::AppendEntries,
                id: 1,
                target: 2,
                timeout: Duration::from_millis(300),
            };
            assert_eq!(Err(RPCError::Timeout(timeout)), result.map(|_| ()));
            within(input_dropped).await.unwrap_err();
        }

        tracing::info!("--- the next call on the connection opens and gets its response");
        {
            let (tx, input, _input_dropped) = input();
            let mut output = within(connection.stream_append(input, option)).await.unwrap();

            tx.unbounded_send(request(6)).unwrap();
            assert_eq!(answer(6), within(output.next()).await);
        }
    });
}

/// A request without a response for `soft_ttl()` fails the stream with `Timeout`, and the stream
/// then ends and drops its requests; the next call gets its response.
#[test]
fn stream_append_times_out_waiting_for_a_response() {
    TypeConfig::run(async {
        let mut connection = serve(vec![Call::NeverAnswer, Call::Answer { delay: Duration::ZERO }]);
        let option = RPCOption::new(Duration::from_millis(400));

        tracing::info!(soft_ttl = ?option.soft_ttl(), "--- send a request that node 2 never answers");
        {
            let (tx, input, input_dropped) = input();
            let mut output = within(connection.stream_append(input, option.clone())).await.unwrap();

            tx.unbounded_send(request(5)).unwrap();
            let sent = TypeConfig::now();
            let response = within(output.next()).await;

            let timeout = Timeout {
                action: RPCTypes::AppendEntries,
                id: 1,
                target: 2,
                timeout: Duration::from_millis(300),
            };
            assert_eq!(Some(Err(RPCError::Timeout(timeout))), response);
            assert!(TypeConfig::now() - sent >= option.soft_ttl());

            assert_eq!(None, within(output.next()).await);
            within(input_dropped).await.unwrap_err();
        }

        tracing::info!("--- the next call on the connection gets its response");
        {
            let (tx, input, _input_dropped) = input();
            let mut output = within(connection.stream_append(input, option)).await.unwrap();

            tx.unbounded_send(request(6)).unwrap();
            assert_eq!(answer(6), within(output.next()).await);
        }
    });
}

/// A stream outlives `hard_ttl()` while each response comes within `soft_ttl()` of the one before,
/// and while no request waits.
#[test]
fn stream_append_keeps_a_stream_that_makes_progress() {
    TypeConfig::run(async {
        let delay = Duration::from_millis(250);
        let mut connection = serve(vec![Call::Answer { delay }]);
        let option = RPCOption::new(Duration::from_secs(1));

        let (tx, input, _input_dropped) = input();
        let mut output = within(connection.stream_append(input, option.clone())).await.unwrap();

        tracing::info!(
            soft_ttl = ?option.soft_ttl(),
            ?delay,
            "--- send 6 requests at once; node 2 answers them {:?} apart, the last after hard_ttl",
            delay
        );
        {
            for index in 1..=6 {
                tx.unbounded_send(request(index)).unwrap();
            }
            for index in 1..=6 {
                assert_eq!(answer(index), within(output.next()).await);
            }
        }

        tracing::info!(hard_ttl = ?option.hard_ttl(), "--- send nothing for longer than hard_ttl");
        {
            let idle = TypeConfig::timeout(option.hard_ttl() * 2, output.next()).await;
            assert!(idle.is_err(), "an idle stream yields nothing: {:?}", idle);
        }

        tracing::info!("--- the stream still answers, and ends after the requests end");
        {
            tx.unbounded_send(request(7)).unwrap();
            assert_eq!(answer(7), within(output.next()).await);

            drop(tx);
            assert_eq!(None, within(output.next()).await);
        }
    });
}

/// Dropping the responses drops the requests, even while the request stream waits for its next
/// request.
#[test]
fn dropping_the_responses_drops_an_idle_request_stream() {
    TypeConfig::run(async {
        let mut connection = serve(vec![Call::Answer { delay: Duration::ZERO }]);
        let option = RPCOption::new(Duration::from_secs(1));

        let (tx, input, input_dropped) = input();
        let mut output = within(connection.stream_append(input, option)).await.unwrap();

        tracing::info!("--- node 2 answers a request, then the request stream has nothing to send");
        {
            tx.unbounded_send(request(5)).unwrap();
            assert_eq!(answer(5), within(output.next()).await);
        }

        tracing::info!("--- drop the responses; gRPC drops the idle request stream");
        {
            drop(output);
            within(input_dropped).await.unwrap_err();
            assert!(tx.is_closed());
        }
    });
}
