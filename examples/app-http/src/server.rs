use std::collections::BTreeMap;
use std::collections::HashMap;
use std::convert::Infallible;
use std::error::Error;
use std::fmt::Display;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::BodyExt;
use http_body_util::Full;
use http_body_util::LengthLimitError;
use http_body_util::Limited;
use hyper::Method;
use hyper::Request;
use hyper::Response;
use hyper::StatusCode;
use hyper::body::Body;
use hyper::body::Incoming;
use hyper::header;
use hyper::header::HeaderValue;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use openraft::NodeInfo;
use openraft::RaftTypeConfig;
use openraft::alias::MembershipEditOf;
use openraft::impls::ChangeMembers;
use openraft::macros::since;
use openraft::membership::RaftMembershipEditOps;
use openraft::storage::RaftStateMachine;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::TcpListener;

use crate::App;

type HandlerFuture = Pin<Box<dyn Future<Output = Response<Full<Bytes>>> + Send>>;
type Handler = Arc<dyn Fn(Bytes) -> HandlerFuture + Send + Sync>;
type Routes = Arc<HashMap<(Method, String), Handler>>;

/// The request body limit of a new [`Server`], 2 MiB.
const DEFAULT_MAX_BODY_SIZE: usize = 2 * 1024 * 1024;

pub struct Server<D>
where D: Send + Sync + 'static
{
    app: Arc<D>,
    routes: Routes,
    max_body_size: usize,
}

impl<D> Server<D>
where D: Send + Sync + 'static
{
    pub fn new(app: Arc<D>) -> Self {
        Self {
            app,
            routes: Arc::new(HashMap::new()),
            max_body_size: DEFAULT_MAX_BODY_SIZE,
        }
    }

    /// Set the largest request body, in bytes, that a POST route accepts. The default is 2 MiB.
    ///
    /// The server stops reading a body as soon as it grows past `bytes`, and answers
    /// `413 Payload Too Large` without calling the route's handler. GET routes read no body.
    #[since(version = "0.10.3")]
    pub fn max_body_size(mut self, bytes: usize) -> Self {
        self.max_body_size = bytes;
        self
    }

    pub fn post<Req, Resp, Fut, F>(mut self, path: impl Into<String>, handler: F) -> Self
    where
        Req: DeserializeOwned + Send + 'static,
        Resp: Serialize + Send + 'static,
        Fut: Future<Output = Resp> + Send + 'static,
        F: Fn(Arc<D>, Req) -> Fut + Send + Sync + 'static,
    {
        let route = wrap(self.app.clone(), handler);
        Arc::make_mut(&mut self.routes).insert((Method::POST, normalize_path(path)), route);
        self
    }

    pub fn get<Resp, Fut, F>(mut self, path: impl Into<String>, handler: F) -> Self
    where
        Resp: Serialize + Send + 'static,
        Fut: Future<Output = Resp> + Send + 'static,
        F: Fn(Arc<D>) -> Fut + Send + Sync + 'static,
    {
        let route = wrap(self.app.clone(), move |app, ()| handler(app));
        Arc::make_mut(&mut self.routes).insert((Method::GET, normalize_path(path)), route);
        self
    }

    #[since(
        version = "0.10.3",
        change = "answer 413 to a request body larger than `max_body_size()`"
    )]
    pub async fn run(self, addr: impl Into<String>) -> std::io::Result<()> {
        let addr = addr.into();
        let listener = TcpListener::bind(&addr).await?;

        loop {
            let (stream, _) = listener.accept().await?;
            let io = TokioIo::new(stream);
            let routes = self.routes.clone();
            let max_body_size = self.max_body_size;

            tokio::spawn(async move {
                let service = service_fn(move |req: Request<Incoming>| handle(routes.clone(), max_body_size, req));

                if let Err(e) = http1::Builder::new().serve_connection(io, service).await {
                    log::warn!("HTTP connection error: {}", e);
                }
            });
        }
    }
}

impl<C, SM, Data> Server<App<C, SM, Data>>
where
    C: RaftTypeConfig<Node = NodeInfo>,
    C::Membership: From<BTreeMap<C::NodeId, NodeInfo>>,
    MembershipEditOf<C>: From<ChangeMembers<C::NodeId, C::Node>> + RaftMembershipEditOps<C::Membership>,
    SM: RaftStateMachine<C>,
    App<C, SM, Data>: Send + Sync + 'static,
{
    pub fn add_openraft_routes(self) -> Self {
        self.post("/init", App::<C, SM, Data>::init)
            .post("/add-learner", App::<C, SM, Data>::add_learner)
            .post("/change-membership", App::<C, SM, Data>::change_membership)
            .get("/metrics", App::<C, SM, Data>::metrics)
            .get("/readiness", App::<C, SM, Data>::readiness)
            .get("/get_linearizer", App::<C, SM, Data>::get_linearizer)
            .post("/write", App::<C, SM, Data>::write)
    }
}

fn wrap<D, Req, Resp, Fut, F>(app: Arc<D>, handler: F) -> Handler
where
    D: Send + Sync + 'static,
    Req: DeserializeOwned + Send + 'static,
    Resp: Serialize + Send + 'static,
    Fut: Future<Output = Resp> + Send + 'static,
    F: Fn(Arc<D>, Req) -> Fut + Send + Sync + 'static,
{
    let handler = Arc::new(handler);
    Arc::new(move |body| {
        let app = app.clone();
        let handler = handler.clone();

        Box::pin(async move {
            let req = match serde_json::from_slice(&body) {
                Ok(req) => req,
                Err(e) => return bad_request(e),
            };

            let resp = handler(app, req).await;
            json_response(&resp)
        })
    })
}

/// Route `req` to its handler, reading at most `max_body_size` bytes of its body.
async fn handle<B>(routes: Routes, max_body_size: usize, req: Request<B>) -> Result<Response<Full<Bytes>>, Infallible>
where
    B: Body,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let key = (req.method().clone(), req.uri().path().to_string());
    let Some(handler) = routes.get(&key).cloned() else {
        return Ok(error_response(StatusCode::NOT_FOUND, "not found"));
    };

    let body = if key.0 == Method::GET {
        Bytes::from_static(b"null")
    } else {
        match Limited::new(req.into_body(), max_body_size).collect().await {
            Ok(body) => body.to_bytes(),
            Err(e) if e.is::<LengthLimitError>() => return Ok(error_response(StatusCode::PAYLOAD_TOO_LARGE, e)),
            Err(e) => return Ok(error_response(StatusCode::BAD_REQUEST, e)),
        }
    };

    Ok(handler(body).await)
}

fn normalize_path(path: impl Into<String>) -> String {
    let path = path.into();
    if path.starts_with('/') {
        path
    } else {
        format!("/{path}")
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
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::task::Context;
    use std::task::Poll;

    use hyper::body::Frame;

    use super::*;

    const LIMIT: usize = 16;

    /// A server whose `/echo` route counts its calls in the app and returns the request string.
    fn echo_server() -> Server<AtomicUsize> {
        Server::new(Arc::new(AtomicUsize::new(0))).max_body_size(LIMIT).post(
            "/echo",
            |calls: Arc<AtomicUsize>, req: String| async move {
                calls.fetch_add(1, Ordering::SeqCst);
                req
            },
        )
    }

    /// The JSON string `"abc"`, padded with trailing whitespace to `len` bytes.
    fn padded_abc(len: usize) -> String {
        format!("{:<len$}", "\"abc\"")
    }

    /// POST `body` to `/echo`, and return the response status and body.
    async fn post<B>(server: &Server<AtomicUsize>, body: B) -> (StatusCode, Bytes)
    where
        B: Body,
        B::Error: Into<Box<dyn Error + Send + Sync>>,
    {
        let request = Request::post("/echo").body(body).unwrap();
        let response = handle(server.routes.clone(), server.max_body_size, request).await.unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, body)
    }

    /// A request body that arrives in several frames, as a body read from a connection does.
    struct Frames(VecDeque<Bytes>);

    impl Body for Frames {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
            Poll::Ready(self.0.pop_front().map(|data| Ok(Frame::data(data))))
        }
    }

    #[tokio::test]
    async fn body_at_the_limit_reaches_the_handler() {
        let server = echo_server();
        let body = padded_abc(LIMIT);
        assert_eq!(LIMIT, body.len());
        let (status, response) = post(&server, Full::new(Bytes::from(body))).await;
        assert_eq!(StatusCode::OK, status);
        assert_eq!(b"\"abc\"".as_slice(), response.as_ref());
        let calls = server.app.load(Ordering::SeqCst);
        assert_eq!(1, calls);
    }

    #[tokio::test]
    async fn body_over_the_limit_is_rejected_before_the_handler() {
        let server = echo_server();
        let body = padded_abc(LIMIT + 1);
        let (status, response) = post(&server, Full::new(Bytes::from(body))).await;
        assert_eq!(StatusCode::PAYLOAD_TOO_LARGE, status);
        assert_eq!(b"length limit exceeded".as_slice(), response.as_ref());
        let calls = server.app.load(Ordering::SeqCst);
        assert_eq!(0, calls);
    }

    #[tokio::test]
    async fn limit_counts_the_bytes_of_every_frame() {
        let server = echo_server();
        let body = padded_abc(LIMIT + 1);
        let (first, rest) = body.split_at(LIMIT / 2);
        let frames = Frames(VecDeque::from([
            Bytes::from(first.to_string()),
            Bytes::from(rest.to_string()),
        ]));
        let (status, _) = post(&server, frames).await;
        assert_eq!(StatusCode::PAYLOAD_TOO_LARGE, status);
        let calls = server.app.load(Ordering::SeqCst);
        assert_eq!(0, calls);
    }

    #[tokio::test]
    async fn malformed_json_within_the_limit_is_a_bad_request() {
        let server = echo_server();
        let (status, _) = post(&server, Full::new(Bytes::from_static(b"{"))).await;
        assert_eq!(StatusCode::BAD_REQUEST, status);
        let calls = server.app.load(Ordering::SeqCst);
        assert_eq!(0, calls);
    }

    struct Unserializable;

    impl Serialize for Unserializable {
        fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
        where S: serde::Serializer {
            Err(serde::ser::Error::custom("response encoding failed"))
        }
    }

    #[tokio::test]
    async fn serialization_failure_is_an_explicit_http_failure() {
        let response = json_response(&Unserializable);
        let status = response.status();
        assert_eq!(StatusCode::INTERNAL_SERVER_ERROR, status);
        let body = response.into_body().collect().await.unwrap();
        let bytes = body.to_bytes();
        assert_eq!(b"response encoding failed".as_slice(), bytes.as_ref());
    }
}
