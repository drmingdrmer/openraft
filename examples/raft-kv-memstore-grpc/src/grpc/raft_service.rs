use std::future::ready;
use std::pin::Pin;

use futures::Stream;
use futures::StreamExt;
use futures::channel::oneshot;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::Streaming;
use tracing::debug;

use crate::protobuf as pb;
use crate::protobuf::VoteRequest;
use crate::protobuf::VoteResponse;
use crate::protobuf::raft_service_server::RaftService;
use crate::typ::*;

/// The largest encoded message, in bytes, that [`start_raft_app`] lets the Raft service decode.
///
/// The service rejects a larger message. The snapshot sender splits snapshot data into chunks that
/// fit, and sends the snapshot meta, which holds the membership, as one message.
///
/// [`start_raft_app`]: crate::app::start_raft_app
pub const MAX_MESSAGE_SIZE: usize = 1024;

/// Internal gRPC service implementation for Raft protocol communications.
/// This service handles the core Raft consensus protocol operations between cluster nodes.
///
/// # Responsibilities
/// - Vote requests/responses during leader election
/// - Log replication between nodes
/// - Snapshot installation for state synchronization
///
/// # Protocol Safety
/// This service implements critical consensus protocol operations and should only be
/// exposed to other trusted Raft cluster nodes, never to external clients.
pub struct RaftServiceImpl {
    /// The local Raft node instance that this service operates on
    raft_node: Raft,
}

impl RaftServiceImpl {
    /// Creates a new instance of the internal service
    ///
    /// # Arguments
    /// * `raft_node` - The Raft node instance this service will operate on
    pub fn new(raft_node: Raft) -> Self {
        RaftServiceImpl { raft_node }
    }
}

#[tonic::async_trait]
impl RaftService for RaftServiceImpl {
    /// Handles vote requests during leader election.
    ///
    /// # Arguments
    /// * `request` - The vote request containing candidate information
    ///
    /// # Returns
    /// * `Ok(Response)` - Vote response indicating whether the vote was granted
    /// * `Err(Status)` - Error status if the vote operation fails
    ///
    /// # Protocol Details
    /// This implements the RequestVote RPC from the Raft protocol.
    /// Nodes vote for candidates based on log completeness and term numbers.
    async fn vote(&self, request: Request<VoteRequest>) -> Result<Response<VoteResponse>, Status> {
        debug!("Processing vote request");

        let vote_resp = self
            .raft_node
            .vote(request.into_inner().into())
            .await
            .map_err(|e| Status::internal(format!("Vote operation failed: {}", e)))?;

        debug!("Vote request processed successfully");
        Ok(Response::new(vote_resp.into()))
    }

    /// Handles pre-vote requests without changing the node's term or persisted vote.
    ///
    /// Returns whether this node would grant the proposed vote in a real election.
    async fn pre_vote(&self, request: Request<VoteRequest>) -> Result<Response<VoteResponse>, Status> {
        debug!("Processing pre-vote request");

        let vote_resp = self
            .raft_node
            .pre_vote(request.into_inner().into())
            .await
            .map_err(|e| Status::internal(format!("Pre-vote operation failed: {}", e)))?;

        debug!("PreVote request processed successfully");
        Ok(Response::new(vote_resp.into()))
    }

    /// Handles append entries requests for log replication.
    ///
    /// # Arguments
    /// * `request` - The append entries request containing log entries to replicate
    ///
    /// # Returns
    /// * `Ok(Response)` - Response indicating success/failure of the append operation
    /// * `Err(Status)` - Error status if the append operation fails
    ///
    /// # Protocol Details
    /// This implements the AppendEntries RPC from the Raft protocol.
    /// Used for both log replication and as heartbeat mechanism.
    async fn append_entries(
        &self,
        request: Request<pb::AppendEntriesRequest>,
    ) -> Result<Response<pb::AppendEntriesResponse>, Status> {
        debug!("Processing append entries request");

        let result = self
            .raft_node
            .append_entries(request.into_inner().into())
            .await
            .map_err(|e| Status::internal(format!("Append entries operation failed: {}", e)))?;

        debug!("Append entries request processed successfully");
        // Encoded like a StreamAppend reply, so a conflict keeps its hint.
        Ok(Response::new(result.into()))
    }

    /// Handles snapshot installation requests for state transfer using streaming.
    ///
    /// # Arguments
    /// * `request` - Stream of snapshot chunks with metadata
    ///
    /// # Returns
    /// * `Ok(Response)` - Response indicating success/failure of snapshot installation
    /// * `Err(Status)` - Error status if the snapshot operation fails
    ///
    /// A stream whose first message is not a meta, or whose meta lacks the vote, the vote's leader
    /// ID, or the membership, fails with `InvalidArgument` before the service reads the data.
    async fn snapshot(
        &self,
        request: Request<Streaming<pb::SnapshotRequest>>,
    ) -> Result<Response<pb::SnapshotResponse>, Status> {
        debug!("Processing streaming snapshot installation request");
        let mut stream = request.into_inner();

        // Get the first chunk which contains metadata
        let first_chunk = stream.next().await.ok_or_else(|| Status::invalid_argument("Empty snapshot stream"))??;

        let vote;
        let snapshot_meta;
        {
            let meta = first_chunk
                .into_meta()
                .ok_or_else(|| Status::invalid_argument("First snapshot chunk must be metadata"))?;

            debug!("Received snapshot metadata chunk: {:?}", meta);

            // Protobuf lets a message omit any field, but Raft needs these.
            vote = meta.vote.ok_or_else(|| Status::invalid_argument("Missing `vote` in snapshot meta"))?;
            if vote.leader_id.is_none() {
                return Err(Status::invalid_argument("Missing `vote.leader_id` in snapshot meta"));
            }
            let last_membership = meta
                .last_membership
                .ok_or_else(|| Status::invalid_argument("Missing `last_membership` in snapshot meta"))?;

            snapshot_meta = SnapshotMeta {
                last_log_id: meta.last_log_id.map(|log_id| log_id.into()),
                last_membership: StoredMembership::new(
                    meta.last_membership_log_id.map(|x| x.into()),
                    last_membership.into(),
                ),
            };
        }

        // Collect snapshot data
        let mut snapshot_data_bytes = Vec::new();

        while let Some(chunk) = stream.next().await {
            let data =
                chunk?.into_data_chunk().ok_or_else(|| Status::invalid_argument("Snapshot chunk must be data"))?;
            snapshot_data_bytes.extend_from_slice(&data);
        }

        let snapshot = Snapshot {
            meta: snapshot_meta,
            snapshot: snapshot_data_bytes,
        };

        // Install the full snapshot
        let snapshot_resp = self
            .raft_node
            .install_full_snapshot(vote, snapshot)
            .await
            .map_err(|e| Status::internal(format!("Snapshot installation failed: {}", e)))?;

        debug!("Streaming snapshot installation request processed successfully");
        Ok(Response::new(pb::SnapshotResponse {
            vote: Some(snapshot_resp.vote),
        }))
    }

    type StreamAppendStream = Pin<Box<dyn Stream<Item = Result<pb::AppendEntriesResponse, Status>> + Send>>;

    /// Handles streaming append entries requests for pipeline replication.
    ///
    /// This enables efficient pipelining of log replication where multiple
    /// AppendEntries requests can be in-flight simultaneously.
    ///
    /// A request that the service fails to receive, such as one larger than [`MAX_MESSAGE_SIZE`],
    /// ends the input. The response stream then ends with that error, after the responses to the
    /// requests before it.
    async fn stream_append(
        &self,
        request: Request<Streaming<pb::AppendEntriesRequest>>,
    ) -> Result<Response<Self::StreamAppendStream>, Status> {
        debug!("Processing stream_append request");

        let input = request.into_inner();

        // Convert pb stream to openraft AppendEntriesRequest stream, ending it at the first error,
        // which goes to `input_error_rx`. `Streaming` is not safe to poll past an error: after a
        // message over the size limit, it reads the rest of that message as new messages, then
        // returns an EOF error on every poll.
        let (input_error_tx, input_error_rx) = oneshot::channel::<Status>();
        let input_stream = futures::stream::unfold((input, input_error_tx), |(mut input, input_error_tx)| async move {
            match input.next().await? {
                Ok(req) => Some((AppendEntriesRequest::from(req), (input, input_error_tx))),
                Err(status) => {
                    input_error_tx.send(status).ok();
                    None
                }
            }
        });

        // Call Raft::stream_append
        let output = self.raft_node.stream_append(input_stream);

        // Convert Result<AppendResult, Fatal> to pb::AppendEntriesResponse, keeping the hint
        #[allow(clippy::result_large_err)]
        let output_stream = output.map(|result| match result {
            Ok(stream_result) => Ok(stream_result.into()),
            Err(fatal) => Err(Status::internal(format!("Fatal Raft error: {}", fatal))),
        });

        // The sender is dropped without sending when the input ends without an error.
        let input_error = futures::stream::once(input_error_rx).filter_map(|received| ready(received.ok().map(Err)));

        Ok(Response::new(Box::pin(output_stream.chain(input_error))))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use futures::StreamExt;
    use maplit::btreemap;
    use openraft::Config;
    use openraft::async_runtime::WatchReceiver;
    use openraft::type_config::TypeConfigExt;
    use openraft::vote::RaftLeaderId;
    use openraft::vote::RaftVote;
    use tonic::Code;
    use tonic::Request;
    use tonic::transport::Server;
    use tonic::transport::server::TcpIncoming;

    use super::MAX_MESSAGE_SIZE;
    use super::RaftServiceImpl;
    use crate::Raft;
    use crate::TypeConfig;
    use crate::network::Network;
    use crate::protobuf as pb;
    use crate::protobuf::raft_service_client::RaftServiceClient;
    use crate::protobuf::raft_service_server::RaftService;
    use crate::protobuf::raft_service_server::RaftServiceServer;
    use crate::protobuf::snapshot_request::Payload;
    use crate::store::LogStore;
    use crate::store::StateMachineStore;
    use crate::typ::LogId;

    /// A unary conflict reply carries the conflict log id and the follower's hint, which is empty
    /// for an empty log.
    #[test]
    fn unary_conflict_reply_carries_hint() {
        TypeConfig::run(async {
            let config = Arc::new(Config::default().validate().unwrap());
            let state_machine = Arc::new(StateMachineStore::default());
            let raft = Raft::new(1, config, Network { id: 1 }, LogStore::default(), state_machine).await.unwrap();
            let service = RaftServiceImpl::new(raft);

            let prev_log_id = LogId::new(1, 5);
            let request = pb::AppendEntriesRequest {
                vote: Some(pb::Vote::from_leader_id(pb::LeaderId::new(1, 2), true)),
                prev_log_id: Some(prev_log_id.into()),
                entries: vec![],
                leader_commit: None,
            };
            let response = service.append_entries(Request::new(request)).await.unwrap().into_inner();

            let expected = pb::AppendEntriesResponse {
                rejected_by: None,
                conflict: true,
                last_log_id: Some(prev_log_id.into()),
                hint: Some(pb::ConflictHint { log_ids: vec![] }),
            };
            assert_eq!(expected, response);
        });
    }

    /// A request that node 1 fails to decode ends the response stream with the decode error, after
    /// the response to the request before it, so the leader cannot take the short stream for a
    /// complete one.
    #[test]
    fn stream_append_ends_with_the_input_error() {
        TypeConfig::run(async {
            let mut client = {
                tracing::info!("--- serve node 1 with the message limit of start_raft_app");

                let config = Arc::new(Config::default().validate().unwrap());
                let state_machine = Arc::new(StateMachineStore::default());
                let raft = Raft::new(1, config, Network { id: 1 }, LogStore::default(), state_machine).await.unwrap();

                let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
                let addr = incoming.local_addr().unwrap();
                let service =
                    RaftServiceServer::new(RaftServiceImpl::new(raft)).max_decoding_message_size(MAX_MESSAGE_SIZE);
                TypeConfig::spawn(Server::builder().add_service(service).serve_with_incoming(incoming));

                RaftServiceClient::connect(format!("http://{}", addr)).await.unwrap()
            };

            tracing::info!(
                limit = MAX_MESSAGE_SIZE,
                "--- send a heartbeat, then a request over the limit"
            );
            {
                let heartbeat = pb::AppendEntriesRequest {
                    vote: Some(pb::Vote::from_leader_id(pb::LeaderId::new(1, 2), true)),
                    prev_log_id: None,
                    entries: vec![],
                    leader_commit: None,
                };
                let entry = pb::Entry {
                    term: 1,
                    index: 1,
                    app_data: Some(pb::SetRequest {
                        key: "k".repeat(MAX_MESSAGE_SIZE),
                        value: String::new(),
                    }),
                    membership: None,
                };
                let oversized = pb::AppendEntriesRequest {
                    entries: vec![entry],
                    ..heartbeat.clone()
                };

                let input = futures::stream::iter([heartbeat, oversized]);
                let mut output = client.stream_append(input).await.unwrap().into_inner();

                let accepted = pb::AppendEntriesResponse {
                    rejected_by: None,
                    conflict: false,
                    last_log_id: None,
                    hint: None,
                };
                assert_eq!(accepted, output.next().await.unwrap().unwrap());

                let status = output.next().await.unwrap().unwrap_err();
                assert_eq!(Code::OutOfRange, status.code(), "{}", status);
                assert!(output.next().await.is_none());
            }
        });
    }

    /// A snapshot meta that lacks a field Raft needs fails with `InvalidArgument`, and node 1
    /// installs nothing.
    #[test]
    fn snapshot_rejects_an_incomplete_meta() {
        TypeConfig::run(async {
            let (raft, mut client) = {
                tracing::info!("--- serve node 1");

                let config = Arc::new(Config::default().validate().unwrap());
                let state_machine = Arc::new(StateMachineStore::default());
                let raft = Raft::new(1, config, Network { id: 1 }, LogStore::default(), state_machine).await.unwrap();

                let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
                let addr = incoming.local_addr().unwrap();
                let service = RaftServiceServer::new(RaftServiceImpl::new(raft.clone()));
                TypeConfig::spawn(Server::builder().add_service(service).serve_with_incoming(incoming));

                let client = RaftServiceClient::connect(format!("http://{}", addr)).await.unwrap();
                (raft, client)
            };

            let complete = pb::SnapshotRequestMeta {
                vote: Some(pb::Vote::from_leader_id(pb::LeaderId::new(1, 2), true)),
                last_log_id: Some(LogId::new(1, 5).into()),
                last_membership_log_id: Some(LogId::new(1, 1).into()),
                last_membership: Some(pb::Membership {
                    configs: vec![pb::NodeIdSet {
                        node_ids: btreemap! {2 => ()},
                    }],
                    nodes: btreemap! {2 => pb::Node { node_id: 2, rpc_addr: "127.0.0.1:5052".to_string() }},
                }),
            };
            let no_leader_id = pb::Vote {
                leader_id: None,
                committed: true,
            };
            let incomplete = [
                ("vote", pb::SnapshotRequestMeta {
                    vote: None,
                    ..complete.clone()
                }),
                ("vote.leader_id", pb::SnapshotRequestMeta {
                    vote: Some(no_leader_id),
                    ..complete.clone()
                }),
                ("last_membership", pb::SnapshotRequestMeta {
                    last_membership: None,
                    ..complete.clone()
                }),
            ];

            for (field, meta) in incomplete {
                tracing::info!(field, "--- send a snapshot whose meta lacks the field");

                let requests = [Payload::Meta(meta), Payload::Chunk(b"data".to_vec())]
                    .map(|payload| pb::SnapshotRequest { payload: Some(payload) });
                let status = client.snapshot(futures::stream::iter(requests)).await.unwrap_err();

                assert_eq!(Code::InvalidArgument, status.code(), "{}", status);
                assert_eq!(format!("Missing `{}` in snapshot meta", field), status.message());
            }

            tracing::info!("--- node 1 installed no snapshot");
            assert_eq!(None, raft.metrics().borrow_watched().snapshot);
        });
    }
}
