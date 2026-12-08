use bytes::Bytes;
use http_plz::Request;
use tokio::io::AsyncWrite;
use tracing::trace;

use crate::{
    Codec,
    codec::{SendError, UserError},
    frame::{self, Frame},
    message::TwoTwoFrame,
    proto::{
        config::ConnectionConfig,
        ping_pong::PingHandler,
        streams::{
            BufferStatus,
            buffer::Buffer,
            inner::Inner,
            opaque_streams_ref::OpaqueStreamRef,
            send::Send,
            send_buffer::SendBuffer,
            store::{Ptr, Resolve},
            stream::Stream,
            streams_ref::StreamRef,
        },
    },
};

use std::{
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use crate::frame::{Reason, Settings, StreamId};
use crate::{proto::ProtoError, role::Role};

/// Outcome of receiving a frame that can open a stream.
#[derive(Debug)]
#[must_use = "a refused stream must be reset by the connection"]
pub(crate) enum RecvOutcome {
    /// The frame was handled, including any intentional ignoring of it.
    Processed,
    /// The connection must send REFUSED_STREAM for this stream ID.
    Refused(StreamId),
}

#[derive(Debug)]
pub(crate) struct Streams<B> {
    /// Holds most of the connection and stream related state for processing
    /// HTTP/2 frames associated with streams.
    inner: Arc<Mutex<Inner>>,

    /// This is the queue of frames to be written to the wire. This is split out
    /// to avoid requiring a `B` generic on all public API types even if `B` is
    /// not technically required.
    ///
    /// Currently, splitting this out requires a second `Arc` + `Mutex`.
    /// However, it should be possible to avoid this duplication with a little
    /// bit of unsafe code. This optimization has been postponed until it has
    /// been shown to be necessary.
    send_buffer: Arc<SendBuffer<B>>,
    // TODO: Why ?
    //_p: ::std::marker::PhantomData<P>,
}

impl Streams<Bytes> {
    pub fn new(role: Role, config: ConnectionConfig) -> Self {
        Streams {
            inner: Inner::new(role, config),
            send_buffer: Arc::new(SendBuffer::new()),
        }
    }

    // ===== Send =====
    pub fn send_request(
        &mut self,
        request: Request,
        is_spa: bool,
    ) -> Result<OpaqueStreamRef, SendError> {
        use super::stream::ContentLength;
        use header_plz::Method;
        // TODO(hyper): There is a hazard with assigning a stream ID before the
        // prioritize layer. If prioritization reorders new streams, this
        // implicitly closes the earlier stream IDs.
        //
        // See: hyperium/h2#11

        let mut me = self.inner.lock().unwrap();
        let me = &mut *me;
        let mut send_buffer = self.send_buffer.inner.lock().unwrap();
        let send_buffer = &mut *send_buffer;
        me.actions.ensure_no_conn_error()?;
        me.actions
            .send
            .ensure_next_stream_id()?;

        if me.counts.role().is_server() {
            // Servers cannot open streams. PushPromise must first be reserved.
            return Err(UserError::UnexpectedFrameType.into());
        }

        // Trailers are carried in a HEADERS frame and must reject RFC 9113
        // §8.2.2 connection-specific headers before opening a stream ID.
        if let Some(trailers) = request.trailers() {
            Send::check_headers(trailers)?;
        }

        let stream_id = me.actions.send.open()?;

        let mut stream = Stream::new(
            stream_id,
            me.actions.send.init_window_sz(),
            me.actions.recv.init_window_sz(),
        );

        if *request.method() == Method::HEAD {
            stream.content_length = ContentLength::Head;
        }

        let mut stream = me.store.insert(stream.id, stream);

        let mut frames = TwoTwoFrame::from((stream.id, request));
        let data_frame = frames.take_data().or_else(|| {
            is_spa.then(|| {
                frames.header.unset_end_stream();
                frame::Data::new(stream_id, Bytes::new())
            })
        });
        let trailer_frame = frames.take_trailer();

        if let Err(e) = me.actions.send.send_headers(
            frames.header,
            send_buffer,
            &mut stream,
            &mut me.counts,
            &mut me.actions.task,
        ) {
            stream.unlink();
            stream.remove();
            return Err(e.into());
        }

        queue_body_trailer(
            &mut stream,
            data_frame,
            trailer_frame,
            send_buffer,
        );

        // Given that the stream has been initialized, it should not be in the
        // closed state.
        debug_assert!(!stream.state.is_closed());

        // TODO(hyper): ideally, OpaqueStreamRefs::new would do this, but we're
        // holding the lock, so it can't.
        me.refs += 1;

        Ok(OpaqueStreamRef::new(self.inner.clone(), &mut stream))
    }

    // ===== Recv =====
    pub fn next_accept(&mut self) -> Option<StreamRef> {
        let mut me = self.inner.lock().unwrap();
        let me = &mut *me;
        me.actions
            .recv
            .next_accept(&mut me.store)
            .map(|key| {
                let stream = &mut me.store.resolve(key);
                tracing::trace!(
                    "next_incoming| id={:?}, state={:?}",
                    stream.id,
                    stream.state
                );
                // TODO(hyper): ideally, OpaqueStreamRefs::new would do this, but
                // we're holding the lock, so it can't.
                me.refs += 1;

                // Pending-accepted remotely-reset streams are counted.
                if stream.state.is_remote_reset() {
                    me.counts.dec_num_remote_reset_streams();
                }

                StreamRef::new(
                    self.inner.clone(),
                    stream,
                    self.send_buffer.clone(),
                )
            })
    }

    // ===== FRAMES =====

    // ===== Data =====
    pub fn recv_data(&mut self, frame: frame::Data) -> Result<(), ProtoError> {
        let mut me = self.inner.lock().unwrap();
        me.recv_data(&self.send_buffer, frame)
    }

    // ===== Header =====
    /// Reports whether the connection must refuse the stream opened by the peer.
    pub fn recv_header(
        &mut self,
        frame: frame::Headers,
    ) -> Result<RecvOutcome, ProtoError> {
        let mut me = self.inner.lock().unwrap();
        me.recv_headers(&self.send_buffer, frame)
    }

    // ===== Reset =====
    pub fn recv_reset(
        &mut self,
        frame: frame::Reset,
    ) -> Result<(), ProtoError> {
        let mut me = self.inner.lock().unwrap();
        me.recv_reset(&self.send_buffer, frame)
    }

    pub fn send_reset(
        &mut self,
        id: StreamId,
        reason: Reason,
    ) -> Result<(), crate::proto::error::GoAway> {
        let mut me = self.inner.lock().unwrap();
        me.send_reset(&self.send_buffer, id, reason)
    }

    // ===== Settings =====
    pub fn apply_local_settings(
        &mut self,
        settings: &Settings,
    ) -> Result<(), ProtoError> {
        let mut me = self.inner.lock().unwrap();
        let me = &mut *me;

        me.actions
            .recv
            .apply_local_settings(settings, &mut me.store)
    }

    pub fn apply_remote_settings(
        &mut self,
        settings: &Settings,
    ) -> Result<(), ProtoError> {
        let mut me = self.inner.lock().unwrap();
        let me = &mut *me;

        let mut send_buffer = self.send_buffer.inner.lock().unwrap();
        let send_buffer = &mut *send_buffer;

        me.counts
            .apply_remote_settings(settings);
        me.actions.send.apply_remote_settings(
            settings,
            send_buffer,
            &mut me.store,
            &mut me.counts,
            &mut me.actions.task,
        )
    }

    // ===== Goaway ====
    pub fn recv_go_away(
        &mut self,
        frame: &frame::GoAway,
    ) -> Result<(), ProtoError> {
        let mut me = self.inner.lock().unwrap();
        me.recv_go_away(&self.send_buffer, frame)
    }

    pub fn send_go_away(&mut self, last_processed_id: StreamId) {
        let mut me = self.inner.lock().unwrap();
        me.actions
            .recv
            .go_away(last_processed_id);
    }

    fn poll_buffer_step<T, F>(
        &self,
        cx: &mut Context,
        dst: &mut Codec<T, Bytes>,
        mut buffer_step: F,
    ) -> Poll<std::io::Result<()>>
    where
        T: AsyncWrite + Unpin,
        F: FnMut(&mut Inner, &mut Codec<T, Bytes>) -> BufferStatus,
    {
        loop {
            let status = {
                let mut me = self.inner.lock().unwrap();
                buffer_step(&mut me, dst)
            };

            match status {
                BufferStatus::Complete => return Poll::Ready(Ok(())),
                BufferStatus::CodecFull => ready!(dst.poll_ready(cx))?,
            }
        }
    }

    // ===== Window Update =====
    pub fn poll_window_update<T>(
        &mut self,
        cx: &mut Context,
        dst: &mut Codec<T, Bytes>,
    ) -> Poll<std::io::Result<()>>
    where
        T: AsyncWrite + Unpin,
    {
        self.poll_buffer_step(cx, dst, |me, dst| me.buffer_window_updates(dst))
    }

    pub fn recv_window_update(
        &mut self,
        frame: frame::WindowUpdate,
    ) -> Result<(), ProtoError> {
        let mut me = self.inner.lock().unwrap();
        me.recv_window_update(&self.send_buffer, frame)
    }

    // ===== polling =====
    pub fn poll_complete<T>(
        &mut self,
        cx: &mut Context,
        dst: &mut Codec<T, Bytes>,
    ) -> Poll<std::io::Result<()>>
    where
        T: AsyncWrite + Unpin,
    {
        loop {
            // Make any required socket progress before taking stream locks.
            ready!(dst.poll_ready(cx))?;

            let status = {
                let mut me = self.inner.lock().unwrap();
                let status = me.buffer_pending(&self.send_buffer, dst);

                // Register the task while holding the same lock used to
                // observe that all pending frames have been buffered. A
                // producer that queues another frame while the codec is being
                // flushed will then take and wake this task.
                if status == BufferStatus::Complete {
                    trace!("task parked");
                    me.actions.task = Some(cx.waker().clone());
                }

                status
            };

            match status {
                BufferStatus::Complete => {}
                BufferStatus::CodecFull => continue,
            }

            // Flush any frames staged by `buffer_pending` without holding the
            // stream-state or send-buffer mutexes.
            ready!(dst.flush(cx))?;

            return Poll::Ready(Ok(()));
        }
    }

    // ===== EOF =====
    pub fn recv_eof(&mut self, clear_pending_accept: bool) -> Result<(), ()> {
        let mut me = self.inner.lock().map_err(|_| ())?;
        me.recv_eof(&self.send_buffer, clear_pending_accept)
    }

    // ===== misc =====
    pub fn clear_expired_reset_streams(&mut self) {
        let mut me = self.inner.lock().unwrap();
        let me = &mut *me;
        me.actions
            .recv
            .clear_expired_reset_streams(&mut me.store, &mut me.counts);
    }

    pub fn has_streams(&self) -> bool {
        let me = self.inner.lock().unwrap();
        me.counts.has_streams()
    }

    pub fn has_streams_or_other_references(&self) -> bool {
        let me = self.inner.lock().unwrap();
        me.counts.has_streams() || me.refs > 1
    }

    pub fn last_processed_id(&self) -> StreamId {
        self.inner
            .lock()
            .unwrap()
            .actions
            .recv
            .last_processed_id()
    }

    pub fn send_buffer_is_empty(&self) -> bool {
        self.send_buffer.is_empty()
    }

    /// Count a refused stream toward the local error reset limit.
    pub fn count_pending_refusal(&mut self) -> Result<(), ProtoError> {
        let mut me = self.inner.lock().unwrap();
        if !me
            .counts
            .can_inc_num_local_error_resets()
        {
            return Err(ProtoError::library_go_away_data(
                Reason::ENHANCE_YOUR_CALM,
                "too_many_internal_resets",
            ));
        }
        me.counts.inc_num_local_error_resets();
        Ok(())
    }

    /// Notify all streams that a connection-level error happened.
    pub fn handle_error(&self, e: ProtoError) -> StreamId {
        let mut me = self.inner.lock().unwrap();
        me.handle_error(&self.send_buffer, e)
    }

    // ===== Test only ====
    pub(crate) fn num_active_streams(&self) -> usize {
        let me = self.inner.lock().unwrap();
        me.store.num_active_streams()
    }

    pub(crate) fn num_wired_streams(&self) -> usize {
        let me = self.inner.lock().unwrap();
        me.store.num_wired_streams()
    }

    pub(crate) fn is_extended_connect_protocol_enabled(&self) -> bool {
        self.inner
            .lock()
            .unwrap()
            .actions
            .send
            .is_extended_connect_protocol_enabled()
    }

    pub(crate) fn max_send_streams(&self) -> usize {
        self.inner
            .lock()
            .unwrap()
            .counts
            .max_send_streams()
    }

    // ===== SPA =====
    pub(crate) fn poll_spa<T>(
        &self,
        cx: &mut Context<'_>,
        dst: &mut Codec<T, Bytes>,
        ping_handler: &mut PingHandler,
    ) -> Poll<std::io::Result<()>>
    where
        T: AsyncWrite + Unpin,
    {
        let mut me = self.inner.lock().unwrap();
        let me = &mut *me;
        let mut send_buffer = self.send_buffer.inner.lock().unwrap();
        let send_buffer = &mut *send_buffer;
        me.actions.send.poll_spa(
            cx,
            send_buffer,
            &mut me.store,
            dst,
            ping_handler,
        )
    }

    pub(crate) fn recvd_ping(&self, payload: &[u8; 8], cx: &mut Context) {
        let mut me = self.inner.lock().unwrap();
        let me = &mut *me;
        me.actions.send.recvd_ping(payload, cx)
    }
}

impl<B> Clone for Streams<B> {
    fn clone(&self) -> Self {
        self.inner.lock().unwrap().refs += 1;
        Streams {
            inner: self.inner.clone(),
            send_buffer: self.send_buffer.clone(),
            //_p: ::std::marker::PhantomData,
        }
    }
}

impl<B> Drop for Streams<B> {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.refs -= 1;
            if inner.refs == 1
                && let Some(task) = inner.actions.task.take()
            {
                task.wake();
            }
        }
    }
}

pub fn queue_body_trailer(
    stream: &mut Ptr,
    data_frame: Option<frame::Data<Bytes>>,
    trailer_frame: Option<frame::Headers>,
    send_buffer: &mut Buffer<Frame>,
) {
    if let Some(frame) = data_frame {
        trace!("added| data");
        stream.remaining_data_len = Some(frame.payload().len());
        stream
            .pending_send
            .push_back(send_buffer, frame.into());
    }

    if let Some(frame) = trailer_frame {
        trace!("added| trailer");
        stream.is_sending_trailer = true;
        stream
            .pending_send
            .push_back(send_buffer, frame.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::headers::Pseudo;
    use crate::proto::{
        DEFAULT_DATA_FRAME_BUDGET, DEFAULT_LOCAL_RESET_COUNT_MAX,
        DEFAULT_REMOTE_RESET_COUNT_MAX, DEFAULT_RESET_STREAM_MAX,
        DEFAULT_RESET_STREAM_SECS,
    };
    use bytes::BytesMut;
    use futures::StreamExt;
    use header_plz::{HeaderMap, Method, StatusCode, uri::Uri};
    use std::{future::poll_fn, time::Duration};

    fn test_config() -> ConnectionConfig {
        ConnectionConfig {
            initial_connection_window_size: None,
            local_max_error_reset_streams: Some(DEFAULT_LOCAL_RESET_COUNT_MAX),
            local_reset_stream_max: Some(DEFAULT_RESET_STREAM_MAX),
            remote_reset_stream_max: DEFAULT_REMOTE_RESET_COUNT_MAX,
            reset_stream_duration: Duration::from_secs(
                DEFAULT_RESET_STREAM_SECS,
            ),
            local_settings: Settings::default(),
            peer_settings: Settings::default(),
            max_recv_buffer_size: usize::MAX,
            spa_tracker: None,
            data_frame_budget: DEFAULT_DATA_FRAME_BUDGET,
        }
    }

    #[tokio::test]
    async fn reset_before_headers_reaches_peer_without_headers() {
        let (client_io, server_io) = tokio::io::duplex(4096);
        let mut client_codec = Codec::new(client_io);
        let mut server_codec: Codec<_, Bytes> = Codec::new(server_io);

        let mut streams = Streams::new(Role::Client, test_config());
        let uri = Uri::builder()
            .scheme("https")
            .authority("example.com")
            .path("/")
            .build()
            .unwrap();
        let req = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .body(BytesMut::from(&b"hello"[..]))
            .build();

        let stream_ref = streams
            .send_request(req, false)
            .unwrap();
        let stream_id = stream_ref.stream_id();

        assert!(
            streams
                .send_reset(stream_id, Reason::INTERNAL_ERROR)
                .is_ok()
        );

        poll_fn(|cx| streams.poll_complete(cx, &mut client_codec))
            .await
            .unwrap();

        drop(stream_ref);
        streams.recv_eof(true).unwrap();
        drop(streams);
        drop(client_codec);

        match server_codec.next().await {
            Some(Ok(Frame::Headers(h))) => {
                assert_eq!(h.stream_id(), stream_id);
                assert!(!h.is_end_stream());
            }
            other => panic!("expected initial HEADERS, got {:?}", other),
        }

        match server_codec.next().await {
            Some(Ok(Frame::Reset(rst))) => {
                assert_eq!(rst.stream_id(), stream_id);
                assert_eq!(rst.reason(), Reason::INTERNAL_ERROR);
            }
            other => panic!("expected RST_STREAM, got {:?}", other),
        }

        assert!(server_codec.next().await.is_none());
    }

    #[tokio::test]
    async fn scheduled_non_no_error_reset_discards_buffered_data() {
        let (client_io, server_io) = tokio::io::duplex(4096);
        let mut client_codec = Codec::new(client_io);
        let mut server_codec: Codec<_, Bytes> = Codec::new(server_io);

        let mut peer_settings = Settings::default();
        peer_settings.set_initial_window_size(Some(0));
        let mut config = test_config();
        config.peer_settings = peer_settings;

        let mut streams = Streams::new(Role::Client, config);
        let uri = Uri::builder()
            .scheme("https")
            .authority("example.com")
            .path("/")
            .build()
            .unwrap();
        let req = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .body(BytesMut::from(&b"hello"[..]))
            .build();

        let stream_ref = streams
            .send_request(req, false)
            .unwrap();
        let stream_id = stream_ref.stream_id();

        poll_fn(|cx| streams.poll_complete(cx, &mut client_codec))
            .await
            .unwrap();

        {
            let mut me = streams.inner.lock().unwrap();
            let me = &mut *me;
            let stream = me.store.find_mut(&stream_id).unwrap();
            me.counts
                .transition(stream, |counts, stream| {
                    me.actions.send.schedule_implicit_reset(
                        stream,
                        Reason::PROTOCOL_ERROR,
                        counts,
                        &mut me.actions.task,
                    );
                });
        }

        poll_fn(|cx| streams.poll_complete(cx, &mut client_codec))
            .await
            .unwrap();

        drop(stream_ref);
        streams.recv_eof(true).unwrap();
        drop(streams);
        drop(client_codec);

        match server_codec.next().await {
            Some(Ok(Frame::Headers(h))) => {
                assert_eq!(h.stream_id(), stream_id);
                assert!(!h.is_end_stream());
            }
            other => panic!("expected initial HEADERS, got {:?}", other),
        }

        match server_codec.next().await {
            Some(Ok(Frame::Reset(rst))) => {
                assert_eq!(rst.stream_id(), stream_id);
                assert_eq!(rst.reason(), Reason::PROTOCOL_ERROR);
            }
            other => panic!("expected RST_STREAM, got {:?}", other),
        }

        assert!(server_codec.next().await.is_none());
    }

    fn test_get_request() -> Request {
        let uri = Uri::builder()
            .scheme("https")
            .authority("example.com")
            .path("/")
            .build()
            .unwrap();
        Request::builder()
            .method(Method::GET)
            .uri(uri)
            .build()
    }

    #[tokio::test]
    async fn recv_multiple_streams_window_update_does_not_overwrite() {
        let (client_io, server_io) = tokio::io::duplex(65_536);
        let mut client_codec = Codec::new(client_io);
        let mut server_codec: Codec<_, Bytes> = Codec::new(server_io);

        let mut streams = Streams::new(Role::Client, test_config());
        let s1 = streams
            .send_request(test_get_request(), false)
            .unwrap();
        let s3 = streams
            .send_request(test_get_request(), false)
            .unwrap();

        poll_fn(|cx| streams.poll_complete(cx, &mut client_codec))
            .await
            .unwrap();

        for id in [s1.stream_id(), s3.stream_id()] {
            let hdrs = frame::Headers::new(
                id,
                Pseudo::response(StatusCode::OK),
                HeaderMap::new(),
            );
            let _ = streams.recv_header(hdrs).unwrap();
        }

        // Cross 32,767 threshold on stream 1, then send a tiny chunk on
        // stream 3 before polling window updates.
        streams
            .recv_data(frame::Data::new(
                s1.stream_id(),
                Bytes::from(vec![0u8; 40_000]),
            ))
            .unwrap();
        streams
            .recv_data(frame::Data::new(
                s3.stream_id(),
                Bytes::from(vec![0u8; 100]),
            ))
            .unwrap();

        poll_fn(|cx| streams.poll_window_update(cx, &mut client_codec))
            .await
            .unwrap();
        poll_fn(|cx| client_codec.flush(cx))
            .await
            .unwrap();

        drop((s1, s3));
        streams.recv_eof(true).unwrap();
        drop(streams);
        drop(client_codec);

        let mut updates = Vec::new();
        while let Some(frame) = server_codec.next().await {
            if let Frame::WindowUpdate(wu) = frame.unwrap() {
                updates.push((wu.stream_id(), wu.size_increment()));
            }
        }
        assert!(updates.contains(&(StreamId::ZERO, 40_100)));
        assert!(updates.contains(&(StreamId::from(1), 40_000)));
    }

    #[tokio::test]
    async fn recv_two_streams_both_crossing_threshold_sends_both_updates() {
        let (client_io, server_io) = tokio::io::duplex(65_536);
        let mut client_codec = Codec::new(client_io);
        let mut server_codec: Codec<_, Bytes> = Codec::new(server_io);

        let mut config = test_config();
        config.initial_connection_window_size = Some(1_048_576);
        let mut streams = Streams::new(Role::Client, config);
        let s1 = streams
            .send_request(test_get_request(), false)
            .unwrap();
        let s3 = streams
            .send_request(test_get_request(), false)
            .unwrap();

        poll_fn(|cx| streams.poll_complete(cx, &mut client_codec))
            .await
            .unwrap();
        poll_fn(|cx| streams.poll_window_update(cx, &mut client_codec))
            .await
            .unwrap();
        poll_fn(|cx| client_codec.flush(cx))
            .await
            .unwrap();

        for id in [s1.stream_id(), s3.stream_id()] {
            let hdrs = frame::Headers::new(
                id,
                Pseudo::response(StatusCode::OK),
                HeaderMap::new(),
            );
            let _ = streams.recv_header(hdrs).unwrap();
            streams
                .recv_data(frame::Data::new(
                    id,
                    Bytes::from(vec![0u8; 40_000]),
                ))
                .unwrap();
        }

        poll_fn(|cx| streams.poll_window_update(cx, &mut client_codec))
            .await
            .unwrap();
        poll_fn(|cx| client_codec.flush(cx))
            .await
            .unwrap();

        drop((s1, s3));
        streams.recv_eof(true).unwrap();
        drop(streams);
        drop(client_codec);

        let mut updates = Vec::new();
        while let Some(frame) = server_codec.next().await {
            if let Frame::WindowUpdate(wu) = frame.unwrap() {
                updates.push((wu.stream_id(), wu.size_increment()));
            }
        }
        assert!(updates.contains(&(StreamId::from(1), 40_000)));
        assert!(updates.contains(&(StreamId::from(3), 40_000)));
    }

    #[tokio::test]
    async fn removed_stream_pending_window_update_does_not_panic() {
        let (client_io, _server_io) = tokio::io::duplex(65_536);
        let mut client_codec = Codec::new(client_io);

        let mut config = test_config();
        config.local_reset_stream_max = Some(0);
        let mut streams = Streams::new(Role::Client, config);
        let s1 = streams
            .send_request(test_get_request(), false)
            .unwrap();
        let id1 = s1.stream_id();

        poll_fn(|cx| streams.poll_complete(cx, &mut client_codec))
            .await
            .unwrap();

        let hdrs = frame::Headers::new(
            id1,
            Pseudo::response(StatusCode::OK),
            HeaderMap::new(),
        );
        let _ = streams.recv_header(hdrs).unwrap();
        streams
            .recv_data(frame::Data::new(id1, Bytes::from(vec![0u8; 40_000])))
            .unwrap();

        // Peer RST_STREAM + dropping handle removes stream 1 from the store
        // slab before poll_window_update runs.
        streams
            .recv_reset(frame::Reset::new(id1, Reason::CANCEL))
            .unwrap();
        drop(s1);
        assert_eq!(streams.num_active_streams(), 0);

        poll_fn(|cx| streams.poll_window_update(cx, &mut client_codec))
            .await
            .unwrap();
        poll_fn(|cx| client_codec.flush(cx))
            .await
            .unwrap();

        streams.recv_eof(true).unwrap();
    }
}
