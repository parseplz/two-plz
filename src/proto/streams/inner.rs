use crate::Codec;
use crate::frame;
use crate::frame::Reason;
use crate::frame::StreamId;
use crate::proto::ProtoError;
use crate::proto::WindowSize;
use crate::proto::error::Initiator;
use crate::proto::streams::send_buffer::SendBuffer;
use crate::proto::{
    config::ConnectionConfig,
    streams::{
        BufferStatus, RecvOutcome, Store,
        action::Actions,
        counts::Counts,
        recv::{DataFrameAccounting, Open, RecvHeaderBlockError},
        store::{Entry, Key, Resolve},
        stream::Stream,
    },
};
use std::io;
use std::sync::Arc;
use std::sync::Mutex;

use crate::role::Role;
use bytes::Bytes;
use tokio::io::AsyncWrite;
use tracing::Level;
use tracing::error;
use tracing::span;
use tracing::trace;

/// Fields needed to manage state related to managing the set of streams. This
/// is mostly split out to make ownership happy.
#[derive(Debug)]
pub struct Inner {
    /// Tracks send & recv stream concurrency.
    pub counts: Counts,

    /// Connection level state and performs actions on streams
    pub actions: Actions,

    /// Stores stream state
    pub store: Store,

    /// The number of stream refs to this shared state.
    pub refs: usize,
}

impl Inner {
    pub fn new(role: Role, config: ConnectionConfig) -> Arc<Mutex<Inner>> {
        Arc::new(Mutex::new(Inner {
            counts: Counts::new(role.clone(), &config),
            actions: Actions::new(role, config),
            store: Store::new(),
            refs: 1,
        }))
    }

    // ===== Data =====
    pub fn recv_data(
        &mut self,
        send_buffer: &SendBuffer<Bytes>,
        frame: frame::Data,
    ) -> Result<(), ProtoError> {
        let id = frame.stream_id();
        let span = span!(Level::TRACE, "recv data| ", "{:?}| ", id);
        let _enter = span.enter();
        let stream = match self.store.find_mut(&id) {
            Some(stream) => stream,
            None => {
                // The GOAWAY process has begun. All streams with a greater ID
                // than specified as part of GOAWAY should be ignored.
                if id > self.actions.recv.max_stream_id() {
                    // We still need to account for connection flow control.
                    self.actions
                        .recv
                        .ignore_data(frame.flow_controlled_len())?;
                    return Ok(());
                }

                if self
                    .actions
                    .is_forgotten_stream(&self.counts.role(), id)
                {
                    trace!("forgotten stream");
                    self.actions
                        .recv
                        .ignore_data(frame.flow_controlled_len())?;
                    return Err(ProtoError::library_reset(
                        id,
                        Reason::STREAM_CLOSED,
                    ));
                }

                return Err(ProtoError::library_go_away(
                    Reason::PROTOCOL_ERROR,
                ));
            }
        };

        let actions = &mut self.actions;

        self.counts
            .transition(stream, |counts, stream| {
                let is_end_stream = frame.is_end_stream();
                let payload_len = frame.payload().len();
                let res = actions
                    .recv
                    .recv_data(frame, stream, counts)
                    .and_then(|accounting| {
                        // A stream can receive at most one final DATA frame,
                        // so it cannot be used to create unbounded framing
                        // overhead on that stream. Final DATA frames and empty
                        // frames using the stream's allowance are exempt from
                        // the connection-wide accounting.
                        if !is_end_stream {
                            match accounting {
                                DataFrameAccounting::Charge => {
                                    counts.record_data_frame(payload_len)
                                }
                                DataFrameAccounting::Discarded => counts
                                    .record_discarded_data_frame(payload_len),
                                DataFrameAccounting::UseEmptyDataAllowance => {
                                    Ok(())
                                }
                            }
                            .map_err(|_| {
                                tracing::debug!("too many small DATA frames");
                                ProtoError::library_go_away_data(
                                    Reason::ENHANCE_YOUR_CALM,
                                    "too_many_data_frames",
                                )
                            })?;
                        }
                        Ok(())
                    });
                if let Err(e) = res.as_ref() {
                    error!("{:?}", e);
                }
                actions.reset_on_recv_stream_err_deferred(
                    send_buffer,
                    stream,
                    counts,
                    res,
                )
            })
    }

    // ===== Headers =====
    pub fn recv_headers(
        &mut self,
        send_buffer: &SendBuffer<Bytes>,
        mut frame: frame::Headers,
    ) -> Result<RecvOutcome, ProtoError> {
        let id = frame.stream_id();
        let span = span!(Level::TRACE, "recv headers| ", "{:?}| ", id);
        let _enter = span.enter();
        let role = self.counts.role();

        // The GOAWAY process has begun. All streams with a greater ID than
        // specified as part of GOAWAY should be ignored.
        if id > self.actions.recv.max_stream_id() {
            trace!("> max stream id| ignoring");
            return Ok(RecvOutcome::Processed);
        }

        // Insert stream in store
        let key = match self.insert_or_create(id, &role)? {
            Some(key) => key,
            None => return Ok(RecvOutcome::Refused(id)),
        };

        let stream = self.store.resolve(key);

        if stream.is_pending_open {
            error!("recv_headers| received frame on idle stream {:?}", id);
            return Err(ProtoError::library_go_away(Reason::PROTOCOL_ERROR));
        }

        if stream.state.is_local_error() {
            // Locally reset streams must ignore frames "for some time".
            // This is because the remote may have sent trailers before
            // receiving the RST_STREAM frame.
            trace!("local_error");
            return Ok(RecvOutcome::Processed);
        }

        // A client that sends `Expect: 100-continue` waits for the interim
        // response before transmitting the body. `accept()` does not return
        // until the body is complete, so the application cannot send it in
        // time. Send it here when a body is still expected.
        let expects_continue = role.is_server()
            && stream.state.is_recv_headers()
            && !frame.is_end_stream()
            && frame.strip_expect_100_continue();

        let actions = &mut self.actions;

        self.counts
            .transition(stream, |counts, stream| {
                let res = if stream.state.is_recv_headers() {
                    match actions
                        .recv
                        .recv_headers(frame, stream, counts)
                    {
                        Ok(()) => Ok(()),
                        Err(RecvHeaderBlockError::Oversize) => {
                            error!("header oversized");
                            // A frame is over size if the decoded header block
                            // was bigger than SETTINGS_MAX_HEADER_LIST_SIZE.
                            //
                            // > A server that receives a larger header block
                            // > than it is willing to handle can send an HTTP
                            // > 431 (Request Header Fields Too Large) status
                            // > code [RFC6585]. A client can discard responses
                            // > that it cannot process.
                            // server => 431 error
                            if role.is_server() {
                                let mut resp = frame::Headers::new(
                                    stream.id,
                                    frame::headers::Pseudo::response(
                                        header_plz::status::StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
                                    ),
                                    header_plz::HeaderMap::new(),
                                );
                                resp.set_end_stream();
                                let mut send_buffer =
                                    send_buffer.inner.lock().unwrap();
                                let sent = actions.send.send_headers(
                                    resp,
                                    &mut send_buffer,
                                    stream,
                                    counts,
                                    &mut actions.task,
                                );
                                debug_assert!(
                                    sent.is_ok(),
                                    "oversize response should not fail"
                                );
                                actions.send.schedule_implicit_reset(
                                    stream,
                                    Reason::PROTOCOL_ERROR,
                                    counts,
                                    &mut actions.task,
                                );
                                actions
                                    .recv
                                    .enqueue_reset_expiration(stream, counts);
                                Ok(())
                            } else {
                                // client => ProtoError
                                Err(ProtoError::library_reset(
                                    stream.id,
                                    Reason::PROTOCOL_ERROR,
                                ))
                            }
                        }
                        Err(RecvHeaderBlockError::State(e)) => Err(e),
                    }
                } else {
                    trace!("trailers");
                    // Trailers
                    if !frame.is_end_stream() {
                        // Receiving trailers that don't set EOS is a "malformed"
                        // message. Malformed messages are a stream error.
                        error!("trailers without EOS");
                        return Err(ProtoError::library_reset(
                            stream.id,
                            Reason::PROTOCOL_ERROR,
                        ));
                    }
                    actions
                        .recv
                        .recv_trailers(frame, stream, counts)
                };
                actions.reset_on_recv_stream_err_deferred(
                    send_buffer,
                    stream,
                    counts,
                    res,
                )
            })?;

        if expects_continue {
            let mut stream = self.store.resolve(key);
            if !stream.state.can_send_informational() {
                trace!("auto 100 Continue skipped| {:?}", stream.id);
                return Ok(RecvOutcome::Processed);
            }

            let mut send_buffer = send_buffer.inner.lock().unwrap();
            let response = frame::Headers::new(
                stream.id,
                frame::headers::Pseudo::response(
                    header_plz::status::StatusCode::CONTINUE,
                ),
                header_plz::HeaderMap::new(),
            );

            trace!("auto 100 Continue| {:?}", stream.id);
            if let Err(e) = actions
                .send
                .send_interim_informational_headers(
                    response,
                    &mut send_buffer,
                    &mut stream,
                    &mut actions.task,
                )
            {
                error!("auto 100 Continue failed| {:?}", e);
                return Err(ProtoError::library_reset(
                    id,
                    Reason::INTERNAL_ERROR,
                ));
            }
        }

        Ok(RecvOutcome::Processed)
    }

    #[inline(always)]
    fn insert_or_create(
        &mut self,
        id: StreamId,
        role: &Role,
    ) -> Result<Option<Key>, ProtoError> {
        let key = match self.store.find_entry(id) {
            Entry::Occupied(entry) => {
                trace!("occupied");
                entry.key()
            }
            Entry::Vacant(entry) => {
                trace!("vacant");
                // Client: it's possible to send a request, and then send
                // a RST_STREAM while the response HEADERS were in transit.
                //
                // Server: we can't reset a stream before having received
                // the request headers, so don't allow.
                if !role.is_server() {
                    // This may be response headers for a stream we've already
                    // forgotten about...
                    if self
                        .actions
                        .is_forgotten_stream(role, id)
                    {
                        error!("insert_or_create| forgotten stream");
                        return Err(ProtoError::library_reset(
                            id,
                            Reason::STREAM_CLOSED,
                        ));
                    }
                }

                // check if the stream Id is the exepected and within the limit
                // of total no of recv streams
                match self.actions.recv.can_open(
                    id,
                    Open::Headers,
                    &mut self.counts,
                    role,
                )? {
                    Some(stream_id) => {
                        trace!("open| Y");
                        let stream = Stream::new(
                            stream_id,
                            self.actions.send.init_window_sz(),
                            self.actions.recv.init_window_sz(),
                        );
                        entry.insert(stream)
                    }
                    None => {
                        trace!("open| N");
                        return Ok(None);
                    }
                }
            }
        };
        Ok(Some(key))
    }

    // ===== Reset =====
    pub fn recv_reset(
        &mut self,
        send_buffer: &SendBuffer<Bytes>,
        frame: frame::Reset,
    ) -> Result<(), ProtoError> {
        let id = frame.stream_id();
        let span = span!(Level::TRACE, "recv reset| ", "{:?}| ", id);
        let _enter = span.enter();
        if id.is_zero() {
            error!("invalid stream ID 0");
            return Err(ProtoError::library_go_away(Reason::PROTOCOL_ERROR));
        }

        // The GOAWAY process has begun. All streams with a greater ID than
        // specified as part of GOAWAY should be ignored.
        if id > self.actions.recv.max_stream_id() {
            trace!("> max stream id| ignoring");
            return Ok(());
        }

        let stream = match self.store.find_mut(&id) {
            Some(stream) => stream,
            None => {
                // TODO(hyper): Are there other error cases?
                self.actions
                    .ensure_not_idle(self.counts.role(), id)
                    .map_err(ProtoError::library_go_away)?;
                return Ok(());
            }
        };

        if stream.is_pending_open {
            error!("recv_reset| received frame on idle stream {:?}", id);
            return Err(ProtoError::library_go_away(Reason::PROTOCOL_ERROR));
        }

        let mut send_buffer = send_buffer.inner.lock().unwrap();
        let send_buffer = &mut *send_buffer;
        let actions = &mut self.actions;

        self.counts
            .transition(stream, |counts, stream| {
                // notify stream
                actions
                    .recv
                    .recv_reset(frame, stream, counts)?;

                // clear stream queue
                // reclaim capacity
                actions
                    .send
                    .handle_error(send_buffer, stream, counts);
                assert!(stream.state.is_closed());
                Ok(())
            })
    }

    pub fn send_reset(
        &mut self,
        send_buffer: &SendBuffer<Bytes>,
        id: StreamId,
        reason: Reason,
    ) -> Result<(), crate::proto::error::GoAway> {
        let span = span!(Level::TRACE, "send reset| ", "{:?}| ", id);
        let _enter = span.enter();
        let key = match self.store.find_entry(id) {
            Entry::Occupied(e) => e.key(),
            Entry::Vacant(e) => {
                trace!("vacant");
                // Resetting a stream we don't know about? That could be OK...
                //
                // 1. As a server, we just received a request, but that request
                //    was bad, so we're resetting before even accepting it.
                //    This is totally fine.
                //
                // 2. The remote may have sent us a frame on new stream that
                //    it's *not* supposed to have done, and thus, we don't know
                //    the stream. In that case, sending a reset will "open" the
                //    stream in our store. Maybe that should be a connection
                //    error instead? At least for now, we need to update what
                //    our vision of the next stream is.
                if self.counts.role.is_local_init(id) {
                    // We normally would open this stream, so update our
                    // next-send-id record.
                    self.actions
                        .send
                        .maybe_reset_next_stream_id(id);
                } else {
                    // We normally would recv this stream, so update our
                    // next-recv-id record.
                    self.actions
                        .recv
                        .maybe_reset_next_stream_id(id);
                }
                let stream = Stream::new(id, 0, 0);
                e.insert(stream)
            }
        };

        let stream = self.store.resolve(key);
        let mut send_buffer = send_buffer.inner.lock().unwrap();
        let send_buffer = &mut *send_buffer;
        self.actions.send_reset(
            stream,
            reason,
            Initiator::Library,
            &mut self.counts,
            send_buffer,
        )
    }

    // ===== Goaway =====
    pub fn recv_go_away(
        &mut self,
        send_buffer: &SendBuffer<Bytes>,
        frame: &frame::GoAway,
    ) -> Result<(), ProtoError> {
        let actions = &mut self.actions;
        let counts = &mut self.counts;
        let mut send_buffer = send_buffer.inner.lock().unwrap();
        let send_buffer = &mut *send_buffer;

        let last_stream_id = frame.last_stream_id();

        actions
            .send
            .recv_go_away(last_stream_id)?;

        let err = ProtoError::remote_go_away(
            frame.debug_data().clone(),
            frame.reason(),
        );

        let role = counts.role();
        self.store.for_each(|stream| {
            if stream.id > last_stream_id && role.is_local_init(stream.id) {
                counts.transition(stream, |counts, stream| {
                    // notify receivers
                    actions
                        .recv
                        .handle_error(&err, &mut *stream, counts);
                    // clear pending buffer
                    actions
                        .send
                        .handle_error(send_buffer, stream, counts);
                })
            }
        });
        actions.conn_error = Some(err);
        Ok(())
    }

    // ===== WINDOW UPDATE =====
    pub fn recv_window_update(
        &mut self,
        send_buffer: &SendBuffer<Bytes>,
        frame: frame::WindowUpdate,
    ) -> Result<(), ProtoError> {
        let id = frame.stream_id();
        let size = frame.size_increment();

        let span = span!(Level::TRACE, "recv window update| ", "{:?}| ", id);
        let _enter = span.enter();

        let mut send_buffer = send_buffer.inner.lock().unwrap();
        let send_buffer = &mut *send_buffer;

        if id.is_zero() {
            self.actions
                .send
                .recv_connection_window_update(
                    size,
                    &mut self.store,
                    &mut self.counts,
                )
                .map_err(ProtoError::library_go_away)?;
        } else {
            // The remote may send window updates for streams that the local now
            // considers closed. It's ok...
            if let Some(mut stream) = self.store.find_mut(&id) {
                if stream.is_pending_open {
                    error!(
                        "recv_window_update| received frame on idle stream {:?}",
                        id
                    );
                    return Err(ProtoError::library_go_away(
                        Reason::PROTOCOL_ERROR,
                    ));
                }

                let res = self
                    .actions
                    .send
                    .recv_stream_window_update(
                        size,
                        send_buffer,
                        &mut stream,
                        &mut self.counts,
                        &mut self.actions.task,
                    )
                    .map_err(|reason| ProtoError::library_reset(id, reason));

                return self.actions.reset_on_recv_stream_err(
                    send_buffer,
                    &mut stream,
                    &mut self.counts,
                    res,
                );
            } else {
                trace!("vacant");
                self.actions
                    .ensure_not_idle(self.counts.role(), id)
                    .map_err(ProtoError::library_go_away)?;
            }
        }

        Ok(())
    }

    // ===== Misc =====
    pub fn handle_error(
        &mut self,
        send_buffer: &SendBuffer<Bytes>,
        err: ProtoError,
    ) -> StreamId {
        let actions = &mut self.actions;
        let counts = &mut self.counts;
        let mut send_buffer = send_buffer.inner.lock().unwrap();
        let send_buffer = &mut *send_buffer;

        let last_processed_id = actions.recv.last_processed_id();

        self.store.for_each(|stream| {
            counts.transition(stream, |counts, stream| {
                // notify receivers
                actions
                    .recv
                    .handle_error(&err, &mut *stream, counts);
                // TODO: should reclaim capacity ?
                // clear pending buffer
                actions
                    .send
                    .handle_error(send_buffer, stream, counts);
            })
        });
        actions.conn_error = Some(err);
        last_processed_id
    }

    // ===== EOF =====
    pub fn recv_eof(
        &mut self,
        send_buffer: &SendBuffer<Bytes>,
        clear_pending_accept: bool,
    ) -> Result<(), ()> {
        let actions = &mut self.actions;
        let counts = &mut self.counts;
        let mut send_buffer = send_buffer.inner.lock().unwrap();
        let send_buffer = &mut *send_buffer;
        if actions.conn_error.is_none() {
            actions.conn_error = Some(
                io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "connection closed because of a broken pipe",
                )
                .into(),
            );
        }

        self.store.for_each(|stream| {
            counts.transition(stream, |counts, stream| {
                // notify
                actions.recv.recv_eof(stream);

                // clear queues and reclaim capacity
                actions
                    .send
                    .handle_error(send_buffer, stream, counts);
            })
        });

        // clear send and recv queues
        actions.clear_queues(clear_pending_accept, &mut self.store, counts);
        Ok(())
    }

    // ===== Poll ======
    pub(super) fn buffer_window_updates<T>(
        &mut self,
        dst: &mut Codec<T, Bytes>,
    ) -> BufferStatus
    where
        T: AsyncWrite + Unpin,
    {
        if !self
            .actions
            .recv
            .check_connection_window_update
        {
            return BufferStatus::Complete;
        }

        if let Some(size) = self.should_send_connection_window_update() {
            if !dst.has_send_capacity() {
                return BufferStatus::CodecFull;
            }
            trace!("polling conn window update");
            let frame = frame::WindowUpdate::new(StreamId::ZERO, size);
            dst.buffer(frame.into())
                .expect("invalid WINDOW_UPDATE frame");
            let _ = self
                .actions
                .recv
                .inc_connection_window(size);
        }

        if let Some((stream_id, size)) =
            self.should_send_stream_window_update()
        {
            if !dst.has_send_capacity() {
                return BufferStatus::CodecFull;
            }
            trace!("polling stream window update| {:?}", stream_id);
            let frame = frame::WindowUpdate::new(stream_id, size);
            dst.buffer(frame.into())
                .expect("invalid WINDOW_UPDATE frame");
            if let Some(mut stream) = self.store.find_mut(&stream_id) {
                let _ = stream.recv_flow.inc_window(size);
            } else {
                error!("send window update not found| {:?}  ", stream_id);
            }
        }

        self.actions
            .recv
            .check_connection_window_update = false;
        self.actions
            .recv
            .check_stream_window_update = None;

        BufferStatus::Complete
    }

    pub fn should_send_connection_window_update(
        &mut self,
    ) -> Option<WindowSize> {
        self.actions
            .recv
            .should_send_connection_window_update()
            .map(|s| s as WindowSize)
    }

    pub fn should_send_stream_window_update(
        &mut self,
    ) -> Option<(StreamId, WindowSize)> {
        self.actions
            .recv
            .check_stream_window_update
            .as_ref()
            .and_then(|key| {
                self.store[*key]
                    .recv_flow
                    .should_send_window_update()
                    .map(|size| (self.store[*key].id, size as WindowSize))
            })
    }

    pub(super) fn buffer_pending<T>(
        &mut self,
        send_buffer: &SendBuffer<Bytes>,
        dst: &mut Codec<T, Bytes>,
    ) -> BufferStatus
    where
        T: AsyncWrite + Unpin,
    {
        let mut send_buffer = send_buffer.inner.lock().unwrap();
        let send_buffer = &mut *send_buffer;
        trace!("buffering streams");
        self.actions.send.buffer_pending(
            send_buffer,
            &mut self.store,
            &mut self.counts,
            dst,
        )
    }
}
