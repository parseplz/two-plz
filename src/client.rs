pub use crate::proto::streams::PartialResponse;
use std::{
    pin::Pin,
    task::{Context, Poll},
};

use bytes::Bytes;
use futures_core::Stream;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::{
    Codec, Connection,
    builder::{BuildConnection, Builder},
    error::OpError,
    frame::StreamId,
    proto::{config::ConnectionConfig, streams::Streams},
    role::Role,
    spa::Mode,
};

use crate::proto::streams::OpaqueStreamRef;
use http_plz::{Request, Response};

#[derive(Default)]
pub struct Client {
    spa_mode: Option<Mode>,
}

// ===== Builder =====
pub type ClientBuilder = Builder<Client>;

impl ClientBuilder {
    pub fn single_packet_attack_mode(mut self, mode: Mode) -> Self {
        self.role.spa_mode = Some(mode);
        self
    }
}

impl BuildConnection for Client {
    type Connection<T> = (ClientConnection<T>, SendRequest);

    fn role_opts() -> Self {
        Client::default()
    }

    fn is_server() -> bool {
        false
    }

    fn is_client() -> bool {
        true
    }

    fn init_stream_id() -> StreamId {
        1.into()
    }

    fn build<T>(
        role: Role,
        config: ConnectionConfig,
        codec: Codec<T, Bytes>,
    ) -> Self::Connection<T>
    where
        T: AsyncRead + AsyncWrite + Unpin,
    {
        let is_spa = config.spa_tracker.is_some();
        let conn = ClientConnection {
            inner: Connection::new(role, config, codec),
        };
        let send_request = SendRequest {
            inner: conn.inner.streams.clone(),
            is_spa,
        };
        (conn, send_request)
    }

    fn take_spa_mode(&mut self) -> Option<Mode> {
        self.spa_mode.take()
    }

    fn is_spa(&self) -> bool {
        self.spa_mode.is_some()
    }
}

// client handshake => ClientConnection , SendRequest
// spawn || ClientConnection
// SendRequest.send_request(Request) => RecvResponse
// RecvResponse.recv_response().await => Response
// Response => compelete response

pub struct ClientConnection<T> {
    inner: Connection<T>,
}

impl<T> ClientConnection<T>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    pub fn is_extended_connect_protocol_enabled(&self) -> bool {
        self.inner
            .is_extended_connect_protocol_enabled()
    }

    /// Returns the maximum number of concurrent streams that may be initiated
    /// by this client.
    ///
    /// This limit is configured by the server peer by sending the
    /// [`SETTINGS_MAX_CONCURRENT_STREAMS` parameter][1] in a `SETTINGS` frame.
    /// This method returns the most recently received value. Before the peer's
    /// initial `SETTINGS` frame arrives, it returns the protocol default of no
    /// advertised limit.
    ///
    /// [1]: https://tools.ietf.org/html/rfc7540#section-5.1.2
    pub fn max_concurrent_send_streams(&self) -> usize {
        self.inner.max_send_streams()
    }
}

impl<T> Future for ClientConnection<T>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    type Output = Result<(), OpError>;

    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Self::Output> {
        // Snapshot before checking for shutdown: the last reference may be
        // dropped after the shutdown check, before inner.poll registers a
        // waker. A snapshot taken after that drop would be false and skip the
        // self-wake below, leaving the connection pending without closing.
        let had_streams_or_refs = self
            .inner
            .has_streams_or_other_references();
        self.inner
            .maybe_close_connection_if_no_streams();
        let result = self.inner.poll(cx).map_err(Into::into);
        // if we had streams/refs, and don't anymore, wake up one more time to
        // ensure proper shutdown
        if result.is_pending()
            && had_streams_or_refs
            && !self
                .inner
                .has_streams_or_other_references()
        {
            cx.waker().wake_by_ref();
        }
        result
    }
}

// ===== Send Request ====
#[derive(Clone)]
pub struct SendRequest {
    inner: Streams<Bytes>,
    is_spa: bool,
}

impl SendRequest {
    pub fn send_request(
        &mut self,
        request: Request,
    ) -> Result<ResponseFuture, OpError> {
        self.inner
            .send_request(request, self.is_spa)
            .map_err(Into::into)
            .map(|s| ResponseFuture {
                inner: s,
                informational_done: false,
                done: false,
            })
    }

    pub fn num_active_streams(&self) -> usize {
        self.inner.num_active_streams()
    }

    pub fn is_spa(&self) -> bool {
        self.is_spa
    }

    pub fn spa(
        &mut self,
        requests: Vec<Request>,
    ) -> Vec<Result<ResponseFuture, OpError>> {
        requests
            .into_iter()
            .map(|r| self.send_request(r))
            .collect()
    }
}

// ===== Response Future =====
/// A handle that can be awaited for the final response or streamed for
/// informational responses followed by the final response.
///
/// `Future` preserves the existing final-response behavior. `Stream`
/// yields 1xx responses in arrival order, then the final response, then
/// `None`.
#[derive(Debug)]
pub struct ResponseFuture {
    inner: OpaqueStreamRef,
    informational_done: bool,
    done: bool,
}

impl ResponseFuture {
    pub fn stream_id(&self) -> StreamId {
        self.inner.stream_id()
    }

    /// Polls for informational responses (1xx status codes).
    ///
    /// This method should be called before polling the main response future
    /// to check for any informational responses that have been received.
    ///
    /// Returns `Poll::Ready(Some(response))` if an informational response is
    /// available, `Poll::Ready(None)` if no more informational responses are
    /// expected, or `Poll::Pending` if no informational response is currently
    /// available.
    pub fn poll_informational(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Response, OpError>>> {
        self.inner
            .poll_informational(cx)
            .map_err(Into::into)
    }

    pub fn take_partial_response(&mut self) -> Option<Response> {
        self.inner.take_partial_response()
    }

    /// Compatibility shim for `FutureExt::map`.
    ///
    /// This keeps `.map(...)` unambiguous now that `ResponseFuture` also
    /// implements `Stream`, and preserves the existing future behavior.
    pub fn map<F, U>(self, f: F) -> futures::future::Map<Self, F>
    where
        F: FnOnce(Result<Response, PartialResponse>) -> U,
    {
        futures::FutureExt::map(self, f)
    }

    /// Awaits the next response.
    ///
    /// Yields informational responses in arrival order, then the final
    /// response, then `None`.
    pub async fn recv_response(
        &mut self,
    ) -> Option<Result<Response, PartialResponse>> {
        futures::future::poll_fn(|cx| {
            Stream::poll_next(Pin::new(&mut *self), cx)
        })
        .await
    }
}

impl Future for ResponseFuture {
    type Output = Result<Response, PartialResponse>;

    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Self::Output> {
        self.inner
            .poll_response(cx)
            .map_err(Into::into)
    }
}

impl Stream for ResponseFuture {
    type Item = Result<Response, PartialResponse>;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        if this.done {
            return Poll::Ready(None);
        }

        if !this.informational_done {
            match this.inner.poll_informational(cx) {
                Poll::Ready(Some(Ok(response))) => {
                    return Poll::Ready(Some(Ok(response)));
                }
                Poll::Ready(Some(Err(err))) => {
                    this.done = true;
                    let partial = PartialResponse::from_error(err);
                    return Poll::Ready(Some(Err(partial)));
                }
                Poll::Ready(None) => {
                    this.informational_done = true;
                }
                Poll::Pending => return Poll::Pending,
            }
        }

        match this.inner.poll_response(cx) {
            Poll::Ready(Ok(response)) => {
                this.done = true;
                Poll::Ready(Some(Ok(response)))
            }
            Poll::Ready(Err(partial)) => {
                this.done = true;
                Poll::Ready(Some(Err(partial)))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

pub async fn poll_once<T, E>(conn: &mut T) -> Result<(), E>
where
    T: Future<Output = Result<(), E>> + Unpin,
{
    futures::future::poll_fn(|cx| match Pin::new(&mut *conn).poll(cx) {
        Poll::Pending => Poll::Ready(Ok(())),
        Poll::Ready(r) => Poll::Ready(r),
    })
    .await
}
