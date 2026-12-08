use std::{
    cmp::Ordering,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use header_plz::HeaderMap;
use http_plz::{Message, Request, Response};
use tracing::{Level, error, span, trace, warn};

use crate::{
    codec::UserError,
    error::OpError,
    frame::{
        self, DEFAULT_INITIAL_WINDOW_SIZE, Reason, StreamId, StreamIdOverflow,
        headers::Pseudo,
    },
    proto::{
        MAX_WINDOW_SIZE, ProtoError, WindowSize,
        config::ConnectionConfig,
        streams::{
            Store,
            buffer::Buffer,
            counts::Counts,
            flow_control::FlowControl,
            store::{Key, Ptr, Queue},
            stream::{
                NextAccept, NextComplete, NextResetExpire, NextWindowUpdate,
                Stream,
            },
        },
    },
    role::{PollMessage, Role},
};

#[derive(Debug)]
pub(super) enum RecvHeaderBlockError {
    Oversize,
    State(ProtoError),
}

impl From<ProtoError> for RecvHeaderBlockError {
    fn from(err: ProtoError) -> Self {
        RecvHeaderBlockError::State(err)
    }
}

#[derive(Debug)]
pub(crate) enum Open {
    Headers,
    _PushPromise,
}

impl Open {
    pub fn is_push_promise(&self) -> bool {
        matches!(*self, Self::_PushPromise)
    }
}

pub(super) enum DataFrameAccounting {
    Charge,
    Discarded,
    UseEmptyDataAllowance,
}

#[derive(Debug)]
pub struct Recv {
    /// Holds frames that are waiting to be read
    buffer: Buffer<Event>,

    /// Connection level flow control governing received data
    flow: FlowControl,

    /// Initial window size of remote initiated streams
    init_stream_window_sz: WindowSize,

    /// The stream ID of the last processed stream
    last_processed_id: StreamId,

    /// Any streams with a higher ID are ignored.
    ///
    /// This starts as MAX, but is lowered when a GOAWAY is received.
    ///
    /// > After sending a GOAWAY frame, the sender can discard frames for
    /// > streams initiated by the receiver with identifiers higher than
    /// > the identified last stream.
    max_stream_id: StreamId,

    /// The lowest stream ID that is still idle
    pub next_stream_id: Result<StreamId, StreamIdOverflow>,

    /// New streams to be accepted
    pending_accept: Queue<NextAccept>,

    /// Streams waiting for EOS
    pending_complete: Queue<NextComplete>,

    /// Locally reset streams that should be reaped when they expire
    pending_reset_expired: Queue<NextResetExpire>,

    /// How long locally reset streams should ignore received frames
    reset_duration: Duration,

    /// If push promises are allowed to be received.
    _is_push_enabled: bool,

    /// If extended connect protocol is enabled.
    is_extended_connect_protocol_enabled: bool,

    /// Check whether connection window update needs to be sent
    pub check_connection_window_update: bool,

    /// Streams that may need a WINDOW_UPDATE frame sent
    pub(super) pending_window_updates: Queue<NextWindowUpdate>,

    /// Max recv buffer limit
    pub max_recv_buf_limit: usize,
}

#[derive(Debug)]
pub(super) enum Event {
    Headers(PollMessage),
    Data(DataEvent),
    Trailers(HeaderMap),
    InformationalHeaders(PollMessage),
}

#[derive(Debug)]
pub(super) struct DataEvent {
    pub(super) payload: Bytes,
    pub(super) is_budgeted: bool,
}

impl Recv {
    pub fn new(config: &ConnectionConfig, role: &Role) -> Recv {
        let next_stream_id = if role.is_server() {
            1
        } else {
            2
        };
        let target_window = config
            .initial_connection_window_size
            .unwrap_or(DEFAULT_INITIAL_WINDOW_SIZE);
        let mut flow = FlowControl::new(DEFAULT_INITIAL_WINDOW_SIZE);
        flow.set_capacity(target_window);
        let needs_initial_update = target_window > DEFAULT_INITIAL_WINDOW_SIZE;

        Recv {
            buffer: Buffer::new(),
            flow,
            init_stream_window_sz: DEFAULT_INITIAL_WINDOW_SIZE,
            last_processed_id: StreamId::ZERO,
            max_stream_id: StreamId::MAX,
            next_stream_id: Ok(next_stream_id.into()),
            pending_accept: Queue::new(),
            pending_complete: Queue::new(),
            pending_reset_expired: Queue::new(),
            reset_duration: config.reset_stream_duration,
            _is_push_enabled: false,
            is_extended_connect_protocol_enabled: false,
            check_connection_window_update: needs_initial_update,
            pending_window_updates: Queue::new(),
            max_recv_buf_limit: config.max_recv_buffer_size,
        }
    }

    pub fn next_accept(&mut self, store: &mut Store) -> Option<Key> {
        self.pending_accept
            .pop(store)
            .map(|ptr| ptr.key())
    }

    // ===== Request =====
    pub fn take_request(
        &mut self,
        stream: &mut Ptr,
        counts: &mut Counts,
    ) -> Request {
        let mut request = match stream
            .pending_recv
            .pop_front(&mut self.buffer)
        {
            Some(Event::Headers(PollMessage::Server(request))) => request,
            _ => unreachable!(
                "server stream queue must start with Headers| {:?}",
                stream.id
            ),
        };
        process_remaining_frames(
            &mut request,
            stream,
            &mut self.buffer,
            counts,
        );
        request
    }

    // ===== Data =====
    pub(super) fn recv_data(
        &mut self,
        frame: frame::Data,
        stream: &mut Ptr,
        counts: &mut Counts,
    ) -> Result<DataFrameAccounting, ProtoError> {
        // could include padding
        let size = frame.flow_controlled_len();
        // This should have been enforced at the codec::FramedRead layer, so
        // this is just a sanity check.
        assert!(size <= MAX_WINDOW_SIZE as usize);
        let size = size as WindowSize;
        // dec connection window
        self.dec_connection_window(size)?;
        // toggle check_connection_window_update
        self.check_connection_window_update = true;

        let is_ignoring_frame = stream.state.is_local_error();

        // check if stream in recv data state
        if !is_ignoring_frame && !stream.state.is_recv_streaming() {
            // TODO(hyper): There are cases where this can be a stream error of
            // STREAM_CLOSED instead...
            // Receiving a DATA frame when not expecting one is a protocol
            // error.
            error!("unexpected DATA frame| stream={:?}", stream.id);
            return Err(ProtoError::library_go_away(Reason::PROTOCOL_ERROR));
        }

        if is_ignoring_frame {
            trace!("ignoring");
            return Ok(DataFrameAccounting::Discarded);
        }

        if stream.recv_flow.window_size() < size {
            // http://httpwg.org/specs/rfc7540.html#WINDOW_UPDATE
            // > A receiver MAY respond with a stream error (Section 5.4.2) or
            // > connection error (Section 5.4.1) of type FLOW_CONTROL_ERROR if
            // > it is unable to accept a frame.
            //
            // So, for violating the **stream** window, we can send either a
            // stream or connection error. We've opted to send a stream
            // error.
            return Err(ProtoError::library_reset(
                stream.id,
                Reason::FLOW_CONTROL_ERROR,
            ));
        }

        // check if content length decrement causes underflow
        // use payload len, padding doesn't count for content-length
        if stream
            .dec_content_length(frame.payload().len())
            .is_err()
        {
            return Err(ProtoError::library_reset(
                stream.id,
                Reason::PROTOCOL_ERROR,
            ));
        }

        let is_eos = frame.is_end_stream();

        // If EOS check if entire body is received and state transition cauess
        // err
        if is_eos {
            if stream
                .ensure_content_length_zero()
                .is_err()
            {
                return Err(ProtoError::library_reset(
                    stream.id,
                    Reason::PROTOCOL_ERROR,
                ));
            }

            if stream.state.recv_close().is_err() {
                return Err(ProtoError::library_go_away(
                    Reason::PROTOCOL_ERROR,
                ));
            }
        }

        // dec stream flow control
        stream
            .recv_flow
            .dec_window(size)
            .map_err(ProtoError::library_go_away)?;

        // increment current buffer length
        stream.curr_buf_len += frame.payload().len();

        // An empty DATA frame without END_STREAM has no effect on the HTTP
        // message; flow-control accounting has already run, so there is no
        // event to buffer.
        if frame.payload().is_empty() && !is_eos {
            if size > 0
                && stream
                    .recv_flow
                    .should_send_window_update()
                    .is_some()
            {
                self.pending_window_updates.push(stream);
            }
            return Ok(if std::mem::take(&mut stream.allow_empty_data) {
                DataFrameAccounting::UseEmptyDataAllowance
            } else {
                DataFrameAccounting::Charge
            });
        }

        if !frame.payload().is_empty() {
            stream.allow_empty_data = true;
        }

        let is_budgeted = !is_eos;
        let event = Event::Data(DataEvent {
            payload: frame.into_payload(),
            is_budgeted,
        });
        stream
            .pending_recv
            .push_back(&mut self.buffer, event);

        // Check if the buffer is too large
        if stream.curr_buf_len > self.max_recv_buf_limit {
            stream.is_buf_limit_reached = true;
            return Err(ProtoError::library_reset(
                stream.id,
                Reason::INTERNAL_ERROR,
            ));
        }

        if is_eos {
            self.move_from_pending_complete(stream, counts);
        }

        // if !is_eos, queue stream if window threshold is met
        if !is_eos
            && stream
                .recv_flow
                .should_send_window_update()
                .is_some()
        {
            self.pending_window_updates.push(stream);
        }
        trace!("to check wu| {:?}", stream.id);
        Ok(DataFrameAccounting::Charge)
    }

    // ===== Headers =====
    /// Check if the headers frame is in right format and parse the headers
    ///
    /// The caller ensures that the frame represents headers and not trailers.
    pub(super) fn recv_headers(
        &mut self,
        frame: frame::Headers,
        stream: &mut Ptr,
        counts: &mut Counts,
    ) -> Result<(), RecvHeaderBlockError> {
        let is_initial = stream.state.recv_open(&frame)?;

        if is_initial {
            // save the id to use in GOAWAY frames
            if frame.stream_id() > self.last_processed_id {
                self.last_processed_id = frame.stream_id();
            }
            // Increment the number of concurrent streams
            counts.inc_num_recv_streams(stream);
        }

        // parse the content length
        Self::parse_content_length(stream, &frame)?;

        let is_server = counts.role().is_server();

        if frame.is_over_size() {
            error!("frame is over size");
            return Err(RecvHeaderBlockError::Oversize);
        }

        let stream_id = frame.stream_id();
        let is_eos = frame.is_end_stream();
        let (pseudo, fields) = frame.into_parts();

        // check extended protocol and response headers in request
        if !self.is_extended_protocol_usage_correct(&pseudo, is_server)
            || Self::are_response_headers_in_request(&pseudo, is_server)
        {
            return Err(ProtoError::library_reset(
                stream.id,
                Reason::PROTOCOL_ERROR,
            )
            .into());
        }

        if !pseudo.is_informational() {
            let message = counts
                .role()
                .convert_poll_message(pseudo, fields, stream_id)?;

            // add headers to stream
            stream
                .pending_recv
                .push_back(&mut self.buffer, Event::Headers(message));

            let role = counts.role();
            // for server,
            // if EOS is received for stream 3 and pending_complete contains
            // stream 1, we just add stream 3 pending complete to maintain order
            // when EOS for stream 1 is received, we add both stream 1 and
            // stream 3 to pending_accept
            //
            // for client, notify recv on EOS, or on non-EOS final headers
            // only if a `poll_informational` future is waiting
            if role.is_client() {
                if is_eos {
                    stream.notify_recv();
                    return Ok(());
                }
                if stream.is_polling_informational {
                    stream.notify_recv();
                }
            }

            self.pending_complete.push(stream);
            if is_eos {
                self.move_from_pending_complete(stream, counts);
            }
        } else {
            // This is an informational response (1xx status code). Convert it
            // to a response and store it for polling separately from the
            // final response.
            let message = counts
                .role()
                .convert_poll_message(pseudo, fields, stream_id)?;

            trace!(
                "Received informational response: stream_id={:?}",
                stream_id
            );

            stream.pending_recv.push_back(
                &mut self.buffer,
                Event::InformationalHeaders(message),
            );
            if stream.is_polling_informational {
                stream.notify_recv();
            }
        }

        Ok(())
    }

    #[inline(always)]
    pub fn parse_content_length(
        stream: &mut Ptr,
        frame: &frame::Headers,
    ) -> Result<(), ProtoError> {
        use super::stream::ContentLength;

        let mut first_content_length = None;
        for content_length in
            frame::headers::content_length_values(frame.fields())
        {
            let content_length = frame::headers::parse_u64(content_length)
                .map_err(|e| {
                    error!("content-length parse| {:?}", e);
                    ProtoError::library_reset(
                        stream.id,
                        Reason::PROTOCOL_ERROR,
                    )
                })?;

            if let Some(first) = first_content_length {
                if content_length != first {
                    proto_err!(
                        stream: "conflicting content-length headers; stream={:?}",
                        stream.id
                    );
                    return Err(ProtoError::library_reset(
                        stream.id,
                        Reason::PROTOCOL_ERROR,
                    ));
                }
            } else {
                first_content_length = Some(content_length);
            }
        }

        if let Some(content_length) =
            first_content_length.filter(|_| !stream.content_length.is_head())
        {
            stream.content_length =
                ContentLength::Remaining(content_length, content_length);
            // END_STREAM on headers frame with non-zero content-length is
            // malformed.
            // https://datatracker.ietf.org/doc/html/rfc9113#section-8.1.1
            if frame.is_end_stream()
                && content_length > 0
                && frame
                    .pseudo()
                    .status
                    .is_none_or(|status| status != 204 && status != 304)
            {
                error!("headers with END_STREAM| content-length is not zero");
                return Err(ProtoError::library_reset(
                    stream.id,
                    Reason::PROTOCOL_ERROR,
                ));
            }
        }
        Ok(())
    }

    #[inline(always)]
    fn is_extended_protocol_usage_correct(
        &self,
        pseudo: &Pseudo,
        is_server: bool,
    ) -> bool {
        if pseudo.protocol.is_some()
            && is_server
            && !self.is_extended_connect_protocol_enabled
        {
            error!(
                "cannot use :protocol if extended connect protocol is \
                disabled"
            );
            false
        } else {
            true
        }
    }

    #[inline(always)]
    fn are_response_headers_in_request(
        pseudo: &Pseudo,
        is_server: bool,
    ) -> bool {
        if pseudo.status.is_some() && is_server {
            error!("cannot use :status header for requests");
            true
        } else {
            false
        }
    }

    /// Transition the stream based on receiving trailers
    pub fn recv_trailers(
        &mut self,
        frame: frame::Headers,
        stream: &mut Ptr,
        counts: &mut Counts,
    ) -> Result<(), ProtoError> {
        // Transition the state
        stream.state.recv_close()?;

        if stream
            .ensure_content_length_zero()
            .is_err()
        {
            error!("recv_trailers| content-length is not zero",);
            return Err(ProtoError::library_reset(
                stream.id,
                Reason::PROTOCOL_ERROR,
            ));
        }

        stream
            .pending_recv
            .push_back(&mut self.buffer, Event::Trailers(frame.into_fields()));
        self.move_from_pending_complete(stream, counts);
        Ok(())
    }

    // ===== RESET =====
    pub fn recv_reset(
        &mut self,
        frame: frame::Reset,
        stream: &mut Ptr,
        counts: &mut Counts,
    ) -> Result<(), ProtoError> {
        // Reseting a stream that the user hasn't accepted is possible,
        // but should be done with care. These streams will continue
        // to take up memory in the accept queue, but will no longer be
        // counted as "concurrent" streams.
        //
        // So, we have a separate limit for these.
        //
        // See https://github.com/hyperium/hyper/issues/2877
        if stream.is_pending_accept {
            if counts.can_inc_num_remote_reset_streams() {
                counts.inc_num_remote_reset_streams();
            } else {
                warn!(
                    "remotely-reset pending-accept streams reached limit| ({:?})",
                    counts.max_remote_reset_streams()
                );
                return Err(ProtoError::library_go_away_data(
                    Reason::ENHANCE_YOUR_CALM,
                    "too_many_resets",
                ));
            }
        }

        let is_pending_send = stream.is_pending_send;
        stream
            .state
            .recv_reset(frame, is_pending_send);
        self.move_from_pending_complete(stream, counts);
        stream.notify_recv();

        // TODO(ws)
        //stream.notify_push();
        //stream.notify_send();
        Ok(())
    }

    /// Add a locally reset stream to queue to be eventually reaped.
    pub fn enqueue_reset_expiration(
        &mut self,
        stream: &mut Ptr,
        counts: &mut Counts,
    ) {
        if !stream.state.is_local_error()
            || stream.is_pending_reset_expiration()
        {
            return;
        }

        if !counts.can_inc_num_reset_streams() {
            let oldest = match self.pending_reset_expired.pop(stream) {
                Some(oldest) => oldest,
                // Retention is disabled.
                None => return,
            };
            trace!("enqueue_reset_expiration| evicted {:?}", oldest.id);
            // Free the queue slot even if the stream still has frames to send.
            counts.dec_num_reset_streams();
            counts.transition_after(oldest);
        }

        counts.inc_num_reset_streams();
        trace!("enqueue_reset_expiration| added {:?}", stream.id);
        self.pending_reset_expired.push(stream);
    }

    // ===== Settings =====
    pub fn apply_local_settings(
        &mut self,
        settings: &frame::Settings,
        store: &mut Store,
    ) -> Result<(), ProtoError> {
        let span = span!(Level::TRACE, "apply local settings| ");
        let _enter = span.enter();
        if let Some(val) = settings.is_extended_connect_protocol_enabled() {
            self.is_extended_connect_protocol_enabled = val;
        }

        if let Some(target) = settings.initial_window_size() {
            let old_sz = self.init_stream_window_sz;
            self.init_stream_window_sz = target;

            let adjust = match target.cmp(&old_sz) {
                Ordering::Less => Some((old_sz - target, false)),
                Ordering::Greater => Some((target - old_sz, true)),
                Ordering::Equal => None,
            };
            if let Some((delta, grow)) = adjust {
                if grow {
                    trace!("incrementing| {}", delta);
                } else {
                    trace!("decrementing| {}", delta);
                }
                store
                    .try_for_each(|mut stream| {
                        if stream.state.is_closed()
                            || stream.state.is_recv_end_stream()
                        {
                            return Ok(());
                        }
                        if grow {
                            stream.recv_flow.inc_window(delta)?;
                            stream.recv_flow.inc_capacity(delta)?;
                        } else {
                            stream.recv_flow.dec_window(delta)?;
                            stream.recv_flow.dec_capacity(delta)?;
                        }
                        if stream.state.is_recv_streaming()
                            && stream
                                .recv_flow
                                .should_send_window_update()
                                .is_some()
                        {
                            self.pending_window_updates
                                .push(&mut stream);
                        }
                        Ok::<_, Reason>(())
                    })
                    .map_err(ProtoError::library_go_away)?;
            }
        }
        Ok(())
    }

    // ===== GOAWAY =====
    pub fn go_away(&mut self, last_processed_id: StreamId) {
        assert!(self.max_stream_id >= last_processed_id);
        self.max_stream_id = last_processed_id;
    }

    pub fn clear_stream_queue(
        &mut self,
        stream: &mut Stream,
        counts: &mut Counts,
    ) {
        while let Some(frame) = stream
            .pending_recv
            .pop_front(&mut self.buffer)
        {
            trace!(?frame, "dropping recvd frames");
            if let Event::Data(data) = frame
                && data.is_budgeted
            {
                counts.release_data_frame(data.payload.len());
            }
        }
    }

    /// Handle a connection-level error
    pub fn handle_error(
        &mut self,
        err: &ProtoError,
        stream: &mut Stream,
        counts: &mut Counts,
    ) {
        // Receive an error
        stream.state.handle_error(err);
        if stream.is_pending_complete {
            self.clear_stream_queue(stream, counts);
        }

        // If a receiver is waiting, notify it
        stream.notify_recv();

        // TODO(ws)
        //stream.notify_send();
        //stream.notify_push();
    }

    // ====== Window Update =====
    pub fn dec_connection_window(
        &mut self,
        size: WindowSize,
    ) -> Result<(), ProtoError> {
        if self.flow.window_size() < size {
            return Err(ProtoError::library_go_away(
                Reason::FLOW_CONTROL_ERROR,
            ));
        }
        self.flow
            .dec_window(size)
            .map_err(ProtoError::library_go_away)
    }

    pub fn inc_connection_window(
        &mut self,
        size: WindowSize,
    ) -> Result<(), ProtoError> {
        self.flow
            .inc_window(size)
            .map_err(ProtoError::library_go_away)
    }

    pub fn should_send_connection_window_update(&self) -> Option<WindowSize> {
        self.flow.should_send_window_update()
    }

    pub fn ignore_data(&mut self, sz: usize) -> Result<(), ProtoError> {
        // This should have been enforced at the codec::FramedRead layer, so
        // this is just a sanity check.
        assert!(sz <= MAX_WINDOW_SIZE as usize);
        self.dec_connection_window(sz as WindowSize)?;
        self.check_connection_window_update = true;
        Ok(())
    }

    // ===== Misc ======

    pub fn init_window_sz(&self) -> WindowSize {
        self.init_stream_window_sz
    }

    pub fn last_processed_id(&self) -> StreamId {
        self.last_processed_id
    }

    /// check if the ID is the next expected and within the limit of total no
    /// of recv streams
    pub fn can_open(
        &mut self,
        id: StreamId,
        mode: Open,
        counts: &mut Counts,
        role: &Role,
    ) -> Result<Option<StreamId>, ProtoError> {
        role.ensure_can_open(id, mode)?;
        let next_id = self.next_stream_id()?;
        if id < next_id {
            error!("id ({:?}) < next_id ({:?})", id, next_id);
            return Err(ProtoError::library_go_away(Reason::PROTOCOL_ERROR));
        }
        self.next_stream_id = id.next_id();

        if !counts.can_inc_num_recv_streams() {
            return Ok(None);
        }

        Ok(Some(id))
    }

    /// Get the max ID of streams we can receive.
    ///
    /// This gets lowered if we send a GOAWAY frame.
    pub fn max_stream_id(&self) -> StreamId {
        self.max_stream_id
    }

    pub fn next_stream_id(&self) -> Result<StreamId, ProtoError> {
        if let Ok(id) = self.next_stream_id {
            Ok(id)
        } else {
            Err(ProtoError::library_go_away(Reason::PROTOCOL_ERROR))
        }
    }

    pub fn maybe_reset_next_stream_id(&mut self, id: StreamId) {
        if let Ok(next_id) = self.next_stream_id {
            // !role::is_local_init should have been called beforehand
            debug_assert_eq!(
                id.is_server_initiated(),
                next_id.is_server_initiated()
            );
            if id >= next_id {
                self.next_stream_id = id.next_id();
            }
        }
    }

    // called only when EOS is received for a stream
    // server - move streams from pending_complete to pending_accept
    // client - pop pending_complete and notify the client for current stream
    fn move_from_pending_complete(
        &mut self,
        stream: &mut Ptr,
        counts: &mut Counts,
    ) {
        let span = span!(Level::TRACE, "move from pending complete| ");
        let _enter = span.enter();
        let role = counts.role();

        while let Some(mut stream) =
            self.pending_complete
                .pop_if(stream.store_mut(), |stream| {
                    stream.state.is_recv_end_stream()
                        || stream.state.is_remote_reset()
                        || stream.state.is_local_error()
                })
        {
            // A locally reset stream will never receive END_STREAM, so it
            // can never become acceptable. Drop it from the queue so it does
            // not stall the accept ordering of streams behind it; the reset
            // path has already released any buffered events that no handle
            // can observe.
            if !stream.state.is_recv_end_stream()
                && stream.state.is_local_error()
            {
                trace!("locally reset dropping frames| {:?}", stream.id);
                counts.transition_after(stream);
                continue;
            }

            if role.is_server() {
                if stream.state.is_remote_reset() {
                    trace!("remote reset dropping frames| {:?}", stream.id);
                    self.clear_stream_queue(&mut stream, counts);
                } else {
                    trace!("moved to pending accept| {:?}", stream.id);
                    self.pending_accept.push(&mut stream);
                }
            }
        }
        if role.is_client() {
            trace!("notifying recv");
            stream.notify_recv();
        }
    }

    // ===== EOF =====
    pub fn recv_eof(&mut self, stream: &mut Stream) {
        stream.state.recv_eof();
        stream.notify_recv();
        // TODO(ws)
        //stream.notify_send();
        //stream.notify_push();
    }

    // ===== Clear =====
    pub fn clear_queues(
        &mut self,
        clear_pending_accept: bool,
        store: &mut Store,
        counts: &mut Counts,
    ) {
        self.clear_all_reset_streams(store, counts);
        self.clear_all_pending_complete(store, counts);
        self.clear_all_pending_window_updates(store, counts);
        if clear_pending_accept {
            self.clear_all_pending_accept(store, counts);
        }
    }

    fn clear_all_reset_streams(
        &mut self,
        store: &mut Store,
        counts: &mut Counts,
    ) {
        while let Some(stream) = self.pending_reset_expired.pop(store) {
            counts.dec_num_reset_streams();
            counts.transition_after(stream);
        }
    }

    fn clear_all_pending_accept(
        &mut self,
        store: &mut Store,
        counts: &mut Counts,
    ) {
        while let Some(stream) = self.pending_accept.pop(store) {
            counts.transition_after(stream);
        }
    }

    fn clear_all_pending_complete(
        &mut self,
        store: &mut Store,
        counts: &mut Counts,
    ) {
        while let Some(stream) = self.pending_complete.pop(store) {
            counts.transition_after(stream);
        }
    }

    fn clear_all_pending_window_updates(
        &mut self,
        store: &mut Store,
        counts: &mut Counts,
    ) {
        while let Some(stream) = self.pending_window_updates.pop(store) {
            counts.transition_after(stream);
        }
    }

    pub fn clear_expired_reset_streams(
        &mut self,
        store: &mut Store,
        counts: &mut Counts,
    ) {
        if !self.pending_reset_expired.is_empty() {
            let now = Instant::now();
            let reset_duration = self.reset_duration;
            while let Some(stream) =
                self.pending_reset_expired
                    .pop_if(store, |stream| {
                        let reset_at = stream
                            .reset_at
                            .expect("reset_at must be set if in queue");
                        // rust-lang/rust#86470 tracks a bug in the standard
                        // library where `Instant` subtraction can panic
                        // (because, on some platforms, `Instant` isn't
                        // actually monotonic). We use a saturating operation
                        // to avoid this panic here.
                        now.saturating_duration_since(reset_at)
                            > reset_duration
                    })
            {
                trace!("clearing expired| {:?}", stream.id);
                counts.dec_num_reset_streams();
                counts.transition_after(stream);
            }
        }
    }

    pub fn poll_response(
        &mut self,
        cx: &Context,
        stream: &mut Ptr,
        counts: &mut Counts,
    ) -> Poll<Result<Response, PartialResponse>> {
        if stream.state.is_recv_end_stream() {
            let response = take_response(stream, &mut self.buffer, counts)?;
            Poll::Ready(Ok(response))
        } else {
            if let Err(e) = stream.state.ensure_recv_open() {
                let mut inner_result =
                    match take_response(stream, &mut self.buffer, counts) {
                        Ok(response) => {
                            PartialResponse::new(Some(response), e)
                        }
                        Err(mut partial) => {
                            partial.err = e.into();
                            partial
                        }
                    };
                if stream.is_buf_limit_reached {
                    inner_result.set_buffer_limit_exceeded();
                }
                return Poll::Ready(Err(inner_result));
            };
            stream.is_polling_informational = false;
            stream.recv_task = Some(cx.waker().clone());
            Poll::Pending
        }
    }

    /// Called by the client to get informational responses (1xx status codes).
    ///
    /// Returns the next 1xx response, or `None` once the final response is at
    /// the front of the queue.
    pub fn poll_informational(
        &mut self,
        cx: &Context,
        stream: &mut Ptr,
    ) -> Poll<Option<Result<Response, ProtoError>>> {
        if let Some(event) = stream
            .pending_recv
            .pop_front(&mut self.buffer)
        {
            match event {
                Event::Headers(PollMessage::Client(response)) => {
                    // Final response: put it back so `poll_response` can
                    // consume it, and stop yielding informational responses.
                    stream.pending_recv.push_front(
                        &mut self.buffer,
                        Event::Headers(PollMessage::Client(response)),
                    );
                    return Poll::Ready(None);
                }
                Event::InformationalHeaders(PollMessage::Client(response)) => {
                    // Found an informational response, return it.
                    return Poll::Ready(Some(Ok(response)));
                }
                other => {
                    // Not an informational response; put it back at the front.
                    stream
                        .pending_recv
                        .push_front(&mut self.buffer, other);
                }
            }
        }

        if stream.state.ensure_recv_open()? {
            // No informational response available yet; request to be notified
            // when more frames arrive.
            stream.is_polling_informational = true;
            stream.recv_task = Some(cx.waker().clone());
            Poll::Pending
        } else {
            // No more frames will be received.
            Poll::Ready(None)
        }
    }

    pub(crate) fn take_partial_response(
        &mut self,
        stream: &mut Ptr<'_>,
        counts: &mut Counts,
    ) -> Option<Response> {
        take_response(stream, &mut self.buffer, counts).ok()
    }
}

fn take_response(
    stream: &mut Ptr,
    buffer: &mut Buffer<Event>,
    counts: &mut Counts,
) -> Result<Response, PartialResponse> {
    let mut response = loop {
        match stream.pending_recv.pop_front(buffer) {
            Some(Event::Headers(PollMessage::Client(response))) => {
                break response;
            }
            Some(Event::InformationalHeaders(_)) => {
                trace!("skipping informational response in take_response");
                continue;
            }
            Some(_) => {
                unreachable!("client stream queue must start with Headers")
            }
            None => {
                return Err(PartialResponse::empty_queue(stream.id));
            }
        }
    };
    process_remaining_frames(&mut response, stream, buffer, counts);
    Ok(response)
}

fn process_remaining_frames<T>(
    message: &mut Message<T>,
    stream: &mut Ptr,
    buffer: &mut Buffer<Event>,
    counts: &mut Counts,
) {
    let mut body: Option<BytesMut> = None;
    while let Some(event) = stream.pending_recv.pop_front(buffer) {
        match event {
            Event::Headers(_) => {
                unreachable!("header already popped")
            }
            Event::Data(data) => {
                if data.is_budgeted {
                    counts.release_data_frame(data.payload.len());
                }
                let buf = body.get_or_insert_with(|| {
                    let capacity = stream
                        .content_length()
                        .map(|size| size as usize)
                        // assume atleast two data frames of same size
                        // are received
                        .unwrap_or_else(|| data.payload.len() * 2);

                    BytesMut::with_capacity(capacity)
                });

                buf.reserve(data.payload.len());
                buf.extend_from_slice(&data.payload);
            }
            Event::Trailers(header_map) => {
                message.set_trailers(header_map);
            }
            Event::InformationalHeaders(_) => {
                unreachable!("informational headers before final headers")
            }
        }
    }

    if let Some(body) = body {
        message.set_body(body);
    }
}

pub struct PartialResponse {
    response: Option<Response>,
    err: OpError,
}

impl PartialResponse {
    fn new(response: Option<Response>, e: ProtoError) -> Self {
        Self {
            response,
            err: e.into(),
        }
    }

    pub(crate) fn from_error(e: ProtoError) -> Self {
        Self::new(None, e)
    }

    fn empty_queue(id: StreamId) -> Self {
        let err = ProtoError::library_reset(id, Reason::PROTOCOL_ERROR);
        Self::new(None, err)
    }

    pub fn err(&self) -> &OpError {
        &self.err
    }

    pub fn take_partial_response(&mut self) -> Option<Response> {
        self.response.take()
    }

    pub fn set_buffer_limit_exceeded(&mut self) {
        self.err = OpError::from(UserError::BufferLimitExceeded);
    }

    pub fn into_parts(self) -> (Option<Response>, OpError) {
        (self.response, self.err)
    }
}

impl std::fmt::Debug for PartialResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PartialResponse")
            .field("response", &self.response)
            .field("err", &self.err)
            .finish()
    }
}
