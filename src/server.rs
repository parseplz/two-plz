use crate::codec::UserError;
use crate::error::{OpError, Reason};
use crate::message::IntoPseudo;
use crate::spa::Mode;
use crate::{
    Codec, Connection,
    builder::{BuildConnection, Builder},
    frame::StreamId,
    proto::{config::ConnectionConfig, streams::StreamRef},
    role::Role,
};
use bytes::Bytes;
use futures::future::poll_fn;
use http_plz::{Request, Response};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite};

// ===== Builder =====
pub struct Server;

pub type ServerBuilder = Builder<Server>;

impl BuildConnection for Server {
    type Connection<T> = ServerConnection<T>;

    fn role_opts() -> Self {
        Server
    }

    fn is_server() -> bool {
        true
    }

    fn is_client() -> bool {
        false
    }

    fn init_stream_id() -> StreamId {
        2.into()
    }

    fn build<T>(
        role: Role,
        config: ConnectionConfig,
        codec: Codec<T, Bytes>,
    ) -> Self::Connection<T>
    where
        T: AsyncRead + AsyncWrite + Unpin,
    {
        ServerConnection {
            connection: Connection::new(role, config, codec),
        }
    }

    fn take_spa_mode(&mut self) -> Option<Mode> {
        None
    }

    fn is_spa(&self) -> bool {
        false
    }
}

// server handshake => ServerConnection
// ServerConnection.accept() => Request, SendResponse
// Request => complete request
// SendResponse.send_response(Response)

pub struct ServerConnection<T> {
    connection: Connection<T>,
}

impl<T> ServerConnection<T>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    pub async fn accept(
        &mut self,
    ) -> Option<Result<(Request, SendResponse), OpError>> {
        poll_fn(move |cx| self.poll_accept(cx)).await
    }

    pub fn poll_accept(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<(Request, SendResponse), OpError>>> {
        if self.connection.poll(cx)?.is_ready() {
            // If the socket is closed, don't return anything
            // TODO: drop any pending streams
            return Poll::Ready(None);
        }

        if let Some(inner) = self.connection.next_accept() {
            tracing::trace!("accepted");
            let request = inner.take_request();
            let respond = SendResponse {
                inner,
            };
            return Poll::Ready(Some(Ok((request, respond))));
        }
        Poll::Pending
    }

    /// Returns `Ready` when the underlying connection has closed.
    ///
    /// If any new inbound streams are received during a call to `poll_closed`,
    /// they will be queued and returned on the next call to [`poll_accept`].
    ///
    /// This function will advance the internal connection state, driving
    /// progress on all the other handles (e.g. [`RecvStream`] and [`SendStream`]).
    ///
    /// See [here](index.html#managing-the-connection) for more details.
    ///
    /// [`poll_accept`]: struct.Connection.html#method.poll_accept
    /// [`RecvStream`]: ../struct.RecvStream.html
    /// [`SendStream`]: ../struct.SendStream.html
    pub fn poll_closed(
        &mut self,
        cx: &mut Context,
    ) -> Poll<Result<(), OpError>> {
        self.connection
            .poll(cx)
            .map_err(Into::into)
    }

    pub fn num_wired_streams(&self) -> usize {
        self.connection.num_wired_streams()
    }

    /// Sets the connection to a GOAWAY state.
    ///
    /// Does not terminate the connection. Must continue being polled to close
    /// connection.
    ///
    /// After flushing the GOAWAY frame, the connection is closed. Any
    /// outstanding streams do not prevent the connection from closing. This
    /// should usually be reserved for shutting down when something bad
    /// external to `h2` has happened, and open streams cannot be properly
    /// handled.
    ///
    /// For graceful shutdowns, see [`graceful_shutdown`](Connection::graceful_shutdown).
    pub fn abrupt_shutdown(&mut self, reason: Reason) {
        self.connection
            .go_away_from_user(reason);
    }

    /// Starts a [graceful shutdown][1] process.
    ///
    /// Must continue being polled to close connection.
    ///
    /// It's possible to receive more requests after calling this method, since
    /// they might have been in-flight from the client already. After about
    /// 1 RTT, no new requests should be accepted. Once all active streams
    /// have completed, the connection is closed.
    ///
    /// [1]: http://httpwg.org/specs/rfc7540.html#GOAWAY
    pub fn graceful_shutdown(&mut self) {
        self.connection.go_away_gracefully();
    }
}

#[cfg(feature = "stream")]
impl<T> futures_core::Stream for ServerConnection<T>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    type Item = Result<(Request, SendResponse), OpError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        self.poll_accept(cx)
    }
}

// ===== SendResponse =====
#[derive(Debug)]
pub struct SendResponse {
    inner: StreamRef,
}

impl SendResponse {
    /// Send an interim informational response (1xx status codes).
    ///
    /// This method can be called multiple times before calling
    /// `send_response()` to send the final response. Only 1xx status codes
    /// without a body or trailers are allowed.
    ///
    /// Interim informational responses are used to provide early feedback to
    /// the client before the final response is ready. Common examples include:
    /// - 100 Continue: Indicates the client should continue with the request
    /// - 103 Early Hints: Provides early hints about resources to preload
    ///
    /// # Examples
    /// ```rust
    /// use two_plz::server;
    /// use http_plz::Response;
    /// use header_plz::StatusCode;
    ///
    /// # async fn example(mut send_response: server::SendResponse) -> Result<(), two_plz::error::OpError> {
    /// // Send 100 Continue before processing the request body.
    /// let continue_response = Response::builder()
    ///     .status(StatusCode::CONTINUE.as_u16())
    ///     .build()
    ///     .unwrap();
    /// send_response.send_informational(continue_response)?;
    ///
    /// // Later, send the final response.
    /// let final_response = Response::builder()
    ///     .status(StatusCode::OK.as_u16())
    ///     .build()
    ///     .unwrap();
    /// send_response.send_response(final_response)?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// This method returns an error if the response status code is not in the
    /// 1xx range or if the response carries a body or trailers.
    pub fn send_informational(
        &mut self,
        response: Response,
    ) -> Result<(), UserError> {
        let stream_id = self.inner.stream_id();
        let status = *response.status();

        tracing::trace!(
            "send_informational called with status: {} on stream: {:?}",
            status,
            stream_id
        );

        if !status.is_informational() {
            return Err(UserError::InvalidInformationalStatusCode);
        }

        if response.body_as_ref().is_some() || response.trailers().is_some() {
            return Err(UserError::UnexpectedFrameType);
        }

        let (info_line, headers) = response.into_message_head();
        let frame = crate::frame::Headers::new(
            stream_id,
            info_line.into_pseudo(),
            headers,
        );
        self.inner
            .send_informational_headers(frame)
    }

    pub fn send_response(
        &mut self,
        response: Response,
    ) -> Result<(), UserError> {
        self.inner.send_response(response)
    }

    pub fn send_reset(&mut self, reason: Reason) {
        self.inner.send_reset(reason)
    }

    pub fn stream_id(&self) -> StreamId {
        self.inner.stream_id()
    }
}
