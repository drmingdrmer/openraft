use std::convert::Infallible;
use std::fmt::Display;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::BodyExt;
use http_body_util::Full;
use hyper::Method;
use hyper::Request;
use hyper::Response;
use hyper::StatusCode;
use hyper::body::Incoming;
use hyper::header;
use hyper::header::HeaderValue;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use openraft::RaftTypeConfig;
use openraft::errors::RaftError;
use openraft::errors::decompose::DecomposeResult;
use openraft::storage::RaftStateMachine;
use openraft::type_config::alias::SnapshotDataOf;
use openraft_legacy::prelude::AppendEntriesResponse;
use openraft_legacy::prelude::ChunkedSnapshotReceiver;
use openraft_legacy::prelude::SnapshotReceiverFactory;
use serde::Serialize;
use tokio::io::AsyncSeek;
use tokio::io::AsyncWrite;
use tokio::net::TcpListener;

/// The inbound half of the V1 network: serves the three RPCs a peer's
/// [`Network`](crate::Network) sends.
pub struct Server<C, SM>
where
    C: RaftTypeConfig,
    SM: RaftStateMachine<C>,
{
    raft: Arc<openraft::Raft<C, SM>>,
}

impl<C, SM> Server<C, SM>
where
    C: RaftTypeConfig,
    SM: SnapshotReceiverFactory<C, SnapshotReceiver = SnapshotDataOf<C, SM>> + 'static,
    // The chunked V1 protocol assembles a snapshot chunk by chunk, so the receiving end
    // needs a file-like snapshot to seek in and write to.
    SnapshotDataOf<C, SM>: AsyncWrite + AsyncSeek + Unpin,
{
    pub fn new(raft: openraft::Raft<C, SM>) -> Self {
        Self { raft: Arc::new(raft) }
    }

    pub async fn run(self, addr: impl Into<String>) -> std::io::Result<()> {
        let addr = addr.into();
        let listener = TcpListener::bind(&addr).await?;

        loop {
            let (stream, _) = listener.accept().await?;
            let io = TokioIo::new(stream);
            let raft = self.raft.clone();

            tokio::spawn(async move {
                let service = service_fn(move |req| handle(raft.clone(), req));

                if let Err(e) = http1::Builder::new().serve_connection(io, service).await {
                    log::warn!("HTTP connection error: {}", e);
                }
            });
        }
    }
}

async fn handle<C, SM>(
    raft: Arc<openraft::Raft<C, SM>>,
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible>
where
    C: RaftTypeConfig,
    SM: SnapshotReceiverFactory<C, SnapshotReceiver = SnapshotDataOf<C, SM>> + 'static,
    SnapshotDataOf<C, SM>: AsyncWrite + AsyncSeek + Unpin,
{
    if req.method() != Method::POST {
        return Ok(error_response(StatusCode::NOT_FOUND, "not found"));
    }

    let path = req.uri().path().to_string();

    let body = match req.into_body().collect().await {
        Ok(body) => body.to_bytes(),
        Err(e) => return Ok(error_response(StatusCode::BAD_REQUEST, e)),
    };

    let response = match handle_raft_rpc(raft, path.as_str(), body).await {
        Ok(resp) | Err(resp) => resp,
    };

    Ok(response)
}

// Either branch is returned directly as a response; boxing only the error adds an allocation.
#[allow(clippy::result_large_err)]
async fn handle_raft_rpc<C, SM>(
    raft: Arc<openraft::Raft<C, SM>>,
    path: &str,
    body: Bytes,
) -> Result<Response<Full<Bytes>>, Response<Full<Bytes>>>
where
    C: RaftTypeConfig,
    SM: SnapshotReceiverFactory<C, SnapshotReceiver = SnapshotDataOf<C, SM>>,
    SnapshotDataOf<C, SM>: AsyncWrite + AsyncSeek + Unpin,
{
    match path {
        "/append" => {
            let req = serde_json::from_slice(&body).map_err(bad_request)?;

            let result = raft.append_entries(req).await.map(AppendEntriesResponse::from);
            Ok(rpc_response("append_entries", result))
        }
        "/snapshot" => {
            let req = serde_json::from_slice(&body).map_err(bad_request)?;

            Ok(rpc_response("install_snapshot", raft.install_snapshot(req).await))
        }
        "/vote" => {
            let req = serde_json::from_slice(&body).map_err(bad_request)?;

            Ok(rpc_response("vote", raft.vote(req).await))
        }
        _ => Err(error_response(StatusCode::NOT_FOUND, "not found")),
    }
}

/// Answers the Raft operation `op` with the serialized `Result<R, E>` that `Network` decodes,
/// after splitting the API error `E` out of `RaftError`.
///
/// A fatal error means the Raft node has stopped and has no result to send. It is logged with `op`
/// and answered with HTTP 500, whose plain-text body `Network` reports as a network error.
fn rpc_response<C, R, E>(op: &str, result: Result<R, RaftError<C, E>>) -> Response<Full<Bytes>>
where
    C: RaftTypeConfig,
    R: Serialize,
    E: Serialize,
{
    match result.decompose() {
        Ok(res) => json_response(&res),
        Err(fatal) => {
            log::error!("{}: Raft returned a fatal error: {}", op, fatal);
            internal_server_error(fatal)
        }
    }
}

fn json_response<T: Serialize>(value: &T) -> Response<Full<Bytes>> {
    match serde_json::to_vec(value) {
        Ok(body) => response(StatusCode::OK, "application/json", Bytes::from(body)),
        Err(e) => internal_server_error(e),
    }
}

fn bad_request(e: impl Display) -> Response<Full<Bytes>> {
    error_response(StatusCode::BAD_REQUEST, e)
}

fn internal_server_error(e: impl Display) -> Response<Full<Bytes>> {
    error_response(StatusCode::INTERNAL_SERVER_ERROR, e)
}

fn error_response(status: StatusCode, message: impl Display) -> Response<Full<Bytes>> {
    response(status, "text/plain; charset=utf-8", Bytes::from(message.to_string()))
}

fn response(status: StatusCode, content_type: &'static str, body: Bytes) -> Response<Full<Bytes>> {
    let mut resp = Response::new(Full::from(body));
    *resp.status_mut() = status;
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp
}

#[cfg(test)]
mod tests {
    use openraft::errors::Fatal;
    use openraft::impls::Vote;
    use openraft_legacy::prelude::InstallSnapshotError;
    use openraft_legacy::prelude::InstallSnapshotResponse;
    use openraft_legacy::prelude::SnapshotMismatch;

    use super::*;

    openraft::declare_raft_types!(TestConfig);

    /// The envelope `Network` decodes from an `install_snapshot` reply.
    type SnapshotEnvelope = Result<InstallSnapshotResponse<TestConfig>, InstallSnapshotError>;

    /// Map `result` as the `/snapshot` route does, and return the response status, content type,
    /// and body.
    async fn snapshot_reply(
        result: Result<InstallSnapshotResponse<TestConfig>, RaftError<TestConfig, InstallSnapshotError>>,
    ) -> (StatusCode, HeaderValue, Bytes) {
        let response = rpc_response("install_snapshot", result);
        let status = response.status();
        let content_type = response.headers()[header::CONTENT_TYPE].clone();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, content_type, body)
    }

    #[tokio::test]
    async fn reply_is_sent_as_ok_envelope() {
        let reply = InstallSnapshotResponse { vote: Vote::new(3, 1) };

        let (status, content_type, body) = snapshot_reply(Ok(reply)).await;

        assert_eq!(StatusCode::OK, status);
        assert_eq!("application/json", content_type);
        let envelope: SnapshotEnvelope = serde_json::from_slice(&body).unwrap();
        assert_eq!(Ok(InstallSnapshotResponse { vote: Vote::new(3, 1) }), envelope);
    }

    #[tokio::test]
    async fn api_error_is_sent_as_err_envelope() {
        let mismatch = SnapshotMismatch {
            expect: ("s1", 0).into(),
            got: ("s1", 10).into(),
        };
        let result = Err(RaftError::APIError(InstallSnapshotError::from(mismatch.clone())));

        let (status, content_type, body) = snapshot_reply(result).await;

        assert_eq!(StatusCode::OK, status);
        assert_eq!("application/json", content_type);
        let envelope: SnapshotEnvelope = serde_json::from_slice(&body).unwrap();
        assert_eq!(Err(InstallSnapshotError::SnapshotMismatch(mismatch)), envelope);
    }

    #[tokio::test]
    async fn fatal_error_is_sent_as_internal_server_error() {
        let (status, content_type, body) = snapshot_reply(Err(RaftError::Fatal(Fatal::Stopped))).await;

        assert_eq!(StatusCode::INTERNAL_SERVER_ERROR, status);
        assert_eq!("text/plain; charset=utf-8", content_type);
        assert_eq!("raft stopped", body);
    }
}
