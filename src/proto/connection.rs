use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use crate::frame;
use crate::frame::Reason;
use crate::proto::ProtoError;
use crate::proto::error::Initiator;
use crate::proto::go_away::GoAway;
use crate::proto::ping_pong::PingAction;
use crate::proto::settings::SettingsAction;
use crate::proto::settings::SettingsHandler;
use crate::proto::streams::{RecvOutcome, StreamRef, Streams};
use crate::role::Role;

use bytes::Bytes;
use futures::Stream;
use tokio::io::{AsyncRead, AsyncWrite};
use tracing::trace;
use tracing::trace_span;

use crate::frame::Settings;
use crate::{
    codec::{Codec, UserError},
    frame::{Frame, StreamId},
    proto::{config::ConnectionConfig, ping_pong::PingHandler},
};

#[derive(Debug)]
enum ConnectionState {
    /// Currently open in a sane state
    Open,

    /// The codec must be flushed
    Closing(Reason, Initiator),

    /// In a closed state
    Closed(Reason, Initiator),
}

#[derive(Debug)]
enum PeerPrefaceState {
    AwaitingSettings,
    ReceivedSettings,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum DataFrameBudget {
    Auto,
    Configured(usize),
}

impl DataFrameBudget {
    pub(crate) fn resolve(
        self,
        connection_window: Option<crate::proto::WindowSize>,
    ) -> usize {
        match self {
            Self::Configured(budget) => budget,
            Self::Auto => {
                let window = connection_window
                    .unwrap_or(crate::frame::DEFAULT_INITIAL_WINDOW_SIZE);
                let budget = window as usize / 2;

                budget.max(crate::proto::DEFAULT_DATA_FRAME_BUDGET)
            }
        }
    }
}

pub struct Connection<T> {
    codec: Codec<T, Bytes>,
    pub(crate) streams: Streams<Bytes>,
    settings_handler: SettingsHandler,
    peer_preface_state: PeerPrefaceState,
    ping_handler: PingHandler,
    /// A refused stream to reset before receiving another frame.
    pending_refusal: Option<StreamId>,
    goaway_handler: GoAway,
    role: Role,
    state: ConnectionState,
    span: tracing::Span,
    /// An error to report back once complete.
    ///
    /// This exists separately from State in order to support
    /// graceful shutdown.
    error: Option<frame::GoAway>,
    local_error: Option<ProtoError>,
    is_spa: bool,
}

impl<T> Connection<T>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    pub fn new(
        role: Role,
        mut config: ConnectionConfig,
        codec: Codec<T, Bytes>,
    ) -> Self {
        let settings_handler =
            SettingsHandler::new(config.local_settings.clone());
        let is_spa = config.spa_tracker.is_some();
        let mut ping_handler = PingHandler::new();
        if let Some(spa_tracker) = config
            .spa_tracker
            .as_mut()
            .filter(|m| m.is_enhanced_ping())
        {
            spa_tracker.add_enhanced_ping_first_ping(&mut ping_handler);
        }

        let peer_preface_state = if role.is_client() {
            PeerPrefaceState::AwaitingSettings
        } else {
            PeerPrefaceState::ReceivedSettings
        };

        let span = trace_span!(parent: None, "conn", "{}", role.as_str());
        span.follows_from(tracing::Span::current());

        Connection {
            state: ConnectionState::Open,
            settings_handler,
            peer_preface_state,
            ping_handler,
            goaway_handler: GoAway::new(),
            pending_refusal: None,
            codec,
            role: role.clone(),
            span,
            is_spa,
            streams: Streams::new(role.clone(), config),
            error: None,
            local_error: None,
        }
    }

    // ===== SERVER =====
    pub(crate) fn next_accept(&mut self) -> Option<StreamRef> {
        self.streams.next_accept()
    }

    // ===== CLIENT =====
    /// Closes the connection by transitioning to a GOAWAY state
    /// if there are no streams or references
    pub fn maybe_close_connection_if_no_streams(&mut self) {
        // If we poll() and realize that there are no streams or references
        // then we can close the connection by transitioning to GOAWAY
        if !self
            .streams
            .has_streams_or_other_references()
        {
            self.go_away_now(Reason::NO_ERROR);
        }
    }

    /// Checks if there are any streams or references left
    pub fn has_streams_or_other_references(&self) -> bool {
        // If we poll() and realize that there are no streams or references
        // then we can close the connection by transitioning to GOAWAY
        self.streams
            .has_streams_or_other_references()
    }

    // ===== COMMON =====
    pub fn buffer(&mut self, item: Frame<Bytes>) -> Result<(), UserError> {
        self.codec.buffer(item)
    }

    // ======== FRAMES ============
    pub fn recv_frame(
        &mut self,
        frame: Frame,
        cx: &mut Context,
    ) -> Result<(), ProtoError> {
        if matches!(
            self.peer_preface_state,
            PeerPrefaceState::AwaitingSettings
        ) {
            match &frame {
                Frame::Settings(settings) if !settings.is_ack() => {
                    self.peer_preface_state =
                        PeerPrefaceState::ReceivedSettings;
                }
                _ => {
                    return Err(ProtoError::library_go_away(
                        Reason::PROTOCOL_ERROR,
                    ));
                }
            }
        }

        match frame {
            Frame::Data(data) => self.streams.recv_data(data),
            Frame::Headers(headers) => {
                match self.streams.recv_header(headers)? {
                    RecvOutcome::Processed => (),
                    RecvOutcome::Refused(id) => {
                        debug_assert!(self.pending_refusal.is_none());
                        self.pending_refusal = Some(id);
                    }
                }
                Ok(())
            }
            Frame::Priority(_priority) => todo!(), // hyper
            Frame::Reset(reset) => self.streams.recv_reset(reset),
            Frame::Settings(settings) => self.recv_settings(settings),
            Frame::PushPromise(_push_promise) => todo!(), // hyper
            Frame::Ping(ping) => {
                use PingAction::*;
                match self.ping_handler.handle(ping) {
                    MustAck | Unknown => (),
                    Matched(payload) => {
                        if self.is_spa {
                            self.streams.recvd_ping(&payload, cx);
                        }
                    }
                    Shutdown => {
                        let last_processed_id =
                            self.streams.last_processed_id();
                        self.go_away_graceful(
                            last_processed_id,
                            Reason::NO_ERROR,
                        );
                    }
                }
                Ok(())
            }
            Frame::GoAway(go_away) => {
                // This should prevent starting new streams,
                // but should allow continuing to process current streams
                // until they are all EOS. Once they are, State should
                // transition to GoAway.
                self.streams.recv_go_away(&go_away)?;
                self.error = Some(go_away);
                Ok(())
            }
            Frame::WindowUpdate(wupdate) => {
                self.streams.recv_window_update(wupdate)
            }
        }?;
        Ok(())
    }

    // ===== Settings =====
    pub fn recv_settings(
        &mut self,
        settings: Settings,
    ) -> Result<(), ProtoError> {
        if let SettingsAction::ApplyLocal(local_settings) =
            self.settings_handler.recv(settings)?
        {
            self.apply_local_settings(local_settings)?;
        }
        Ok(())
    }

    pub fn apply_local_settings(
        &mut self,
        settings: Settings,
    ) -> Result<(), ProtoError> {
        if let Some(max) = settings.max_frame_size() {
            self.codec
                .set_max_recv_frame_size(max as usize);
        }

        if let Some(max) = settings.max_header_list_size() {
            self.codec
                .set_max_recv_header_list_size(max as usize);
        }

        if let Some(val) = settings.header_table_size() {
            self.codec
                .set_recv_header_table_size(val as usize);
        }
        self.streams
            .apply_local_settings(&settings)
    }

    // ==== GOAWAY =====
    // send goaway - shutdown
    fn go_away_graceful(&mut self, id: StreamId, e: Reason) {
        let frame = frame::GoAway::new(id, e);
        // sets recv.last_processed_id
        self.streams.send_go_away(id);
        self.goaway_handler
            .enqueue_go_away(frame);
    }

    // send goaway - immediate
    fn go_away_now(&mut self, e: Reason) {
        let last_processed_id = self.streams.last_processed_id();
        let frame = frame::GoAway::new(last_processed_id, e);
        self.goaway_handler.go_away_now(frame);
    }

    // send_goaway - immediate with data
    fn go_away_now_data(&mut self, e: Reason, data: Bytes) {
        let last_processed_id = self.streams.last_processed_id();
        let frame = frame::GoAway::with_debug_data(last_processed_id, e, data);
        self.goaway_handler.go_away_now(frame);
    }

    pub(crate) fn go_away_from_user(&mut self, e: Reason) {
        let last_processed_id = self.streams.last_processed_id();
        let frame = frame::GoAway::new(last_processed_id, e);
        self.goaway_handler
            .go_away_from_user(frame);
        // Notify all streams of reason we're abruptly closing.
        self.streams
            .handle_error(ProtoError::user_go_away(e));
    }

    // ===== Misc =====
    pub(crate) fn is_extended_connect_protocol_enabled(&self) -> bool {
        self.streams
            .is_extended_connect_protocol_enabled()
    }

    pub(crate) fn max_send_streams(&self) -> usize {
        self.streams.max_send_streams()
    }

    pub fn num_wired_streams(&self) -> usize {
        self.streams.num_wired_streams()
    }

    // ===== POLLING =====
    pub fn poll(&mut self, cx: &mut Context) -> Poll<Result<(), ProtoError>> {
        let span = self.span.clone();
        let _e = span.enter();

        loop {
            trace!(connection.state = ?self.state);
            match self.state {
                ConnectionState::Open => {
                    let result = match self.poll2(cx) {
                        Poll::Ready(result) => result,
                        Poll::Pending => {
                            ready!(
                                self.streams
                                    .poll_complete(cx, &mut self.codec,)
                            )
                            .map_err(|err| self.io_or_remote_go_away(err))?;
                            //// check for spa
                            ready!(self.poll_spa(cx)).map_err(|err| {
                                self.io_or_remote_go_away(err)
                            })?;
                            if self.can_go_away() {
                                self.go_away_now(Reason::NO_ERROR);
                                continue;
                            }
                            return Poll::Pending;
                        }
                    };
                    if matches!(&result, Err(ProtoError::Io(..)))
                        && let Some(err) = self.remote_go_away_if_idle()
                    {
                        return Poll::Ready(Err(err));
                    }
                    self.handle_poll2_result(result)?
                }
                ConnectionState::Closing(reason, initiator) => {
                    trace!("closing after flush");
                    ready!(self.codec.shutdown(cx))
                        .map_err(|err| self.io_or_remote_go_away(err))?;
                    self.state = ConnectionState::Closed(reason, initiator);
                }
                ConnectionState::Closed(reason, initiator) => {
                    return Poll::Ready(self.take_error(reason, initiator));
                }
            }
        }
    }

    #[inline(always)]
    fn can_go_away(&self) -> bool {
        (self.error.is_some()
            || self
                .goaway_handler
                .should_close_on_idle())
            && !self.streams.has_streams()
    }

    fn poll2(&mut self, cx: &mut Context) -> Poll<Result<(), ProtoError>> {
        // This happens outside of the loop to prevent needing to do a clock
        // check and then comparison of the queue possibly multiple times a
        // second (and thus, the clock wouldn't have changed enough to matter).
        self.streams
            .clear_expired_reset_streams();

        loop {
            // First, ensure that the `Connection` is able to receive a frame
            //
            // The order here matters:
            // - poll_go_away may buffer a graceful shutdown GOAWAY frame
            // - If it has, we've also added a PING to be sent in poll_ready
            if let Some(reason) = ready!(self.poll_go_away(cx)?) {
                if self.goaway_handler.should_close_now() {
                    if self.goaway_handler.is_user_initiated() {
                        // A user initiated abrupt shutdown shouldn't return
                        // the same error back to the user.
                        return Poll::Ready(Ok(()));
                    } else {
                        return Poll::Ready(Err(ProtoError::library_go_away(
                            reason,
                        )));
                    }
                }
                // Only NO_ERROR should be waiting for idle
                debug_assert_eq!(
                    reason,
                    Reason::NO_ERROR,
                    "graceful GOAWAY should be NO_ERROR"
                );
            }
            ready!(self.poll_control_frames(cx))?;
            // read a frame
            match ready!(Pin::new(&mut self.codec).poll_next(cx)?) {
                Some(frame) => {
                    self.recv_frame(frame, cx)?;
                }
                None => {
                    trace!("codec closed");
                    if matches!(
                        self.peer_preface_state,
                        PeerPrefaceState::AwaitingSettings
                    ) {
                        return Poll::Ready(Err(ProtoError::library_go_away(
                            Reason::PROTOCOL_ERROR,
                        )));
                    }
                    self.streams
                        .recv_eof(false)
                        .expect("mutex poisoned");
                    return Poll::Ready(Ok(()));
                }
            }
        }
    }

    /// Send any pending GOAWAY frames.
    ///
    /// This will return `Some(reason)` if the connection should be closed
    /// afterwards. If this is a graceful shutdown, this returns `None`.
    fn poll_go_away(
        &mut self,
        cx: &mut Context,
    ) -> Poll<Option<std::io::Result<Reason>>> {
        self.goaway_handler
            .send_pending_go_away(cx, &mut self.codec)
    }

    fn handle_poll2_result(
        &mut self,
        result: Result<(), ProtoError>,
    ) -> Result<(), ProtoError> {
        match result {
            // The connection has shutdown normally
            Ok(()) => {
                self.state = ConnectionState::Closing(
                    Reason::NO_ERROR,
                    Initiator::Library,
                );
                Ok(())
            }
            // Attempting to read a frame resulted in a connection level
            // error. This is handled by setting a GOAWAY frame followed by
            // terminating the connection.
            Err(ProtoError::GoAway(debug_data, reason, initiator)) => {
                self.poll2_go_away(reason, debug_data, initiator);
                Ok(())
            }
            // Attempting to read a frame resulted in a stream level error.
            // Locally detected stream errors are reported to the peer with
            // RST_STREAM. Remotely initiated resets have already been applied
            // by the streams state machine and must not be echoed back.
            Err(ProtoError::Reset(id, reason, initiator)) => {
                if initiator == Initiator::Remote {
                    trace!(?id, ?reason, ?initiator, "stream reset");
                    return Ok(());
                }

                debug_assert_eq!(initiator, Initiator::Library);
                trace!(?id, ?reason, ?initiator, "stream error");
                match self.streams.send_reset(id, reason) {
                    Ok(()) => (),
                    // only possible - Too many internal resets,
                    //                 ENHANCE_YOUR_CALM
                    Err(crate::proto::error::GoAway {
                        debug_data,
                        reason,
                    }) => {
                        self.poll2_go_away(
                            reason,
                            debug_data,
                            Initiator::Library,
                        );
                    }
                }
                Ok(())
            }
            // Attempting to read a frame resulted in an I/O error. All
            // active streams must be reset.
            //
            // TODO(hyper): Are I/O errors recoverable?
            Err(ProtoError::Io(kind, inner)) => {
                let e = ProtoError::Io(kind, inner);
                // Reset and Notify all active streams
                self.streams.handle_error(e.clone());
                // Some client implementations drop the connections without
                // notifying its peer Attempting to read after the client
                // dropped the connection results in UnexpectedEof If as a
                // server, we don't have anything more to send, just close the
                // connection without error
                //
                // See https://github.com/hyperium/hyper/issues/3427
                if self.streams.send_buffer_is_empty()
                    && matches!(kind, std::io::ErrorKind::UnexpectedEof)
                    && (self.role.is_server()
                        || self
                            .error
                            .as_ref()
                            .map(|f| f.reason() == Reason::NO_ERROR)
                            == Some(true))
                {
                    self.state = ConnectionState::Closed(
                        Reason::NO_ERROR,
                        Initiator::Library,
                    );
                    return Ok(());
                }
                Err(e)
            }
        }
    }

    fn poll2_go_away(
        &mut self,
        reason: Reason,
        debug_data: Bytes,
        initiator: Initiator,
    ) {
        let e = ProtoError::GoAway(debug_data.clone(), reason, initiator);
        // We may have already sent a GOAWAY for this error,
        // if so, don't send another, just flush and close up.
        if self
            .goaway_handler
            .going_away()
            .is_some_and(|frame| frame.reason() == reason)
        {
            self.state = ConnectionState::Closing(reason, initiator);
            return;
        }

        // Reset and notify all active streams, and retain the error for the
        // connection future. Deferred peer-preface failures no longer surface
        // from Builder::handshake.
        self.streams.handle_error(e.clone());
        self.local_error = Some(e);
        self.go_away_now_data(reason, debug_data);
    }

    fn poll_control_frames(
        &mut self,
        cx: &mut Context,
    ) -> Poll<Result<(), ProtoError>> {
        let span = tracing::trace_span!("poll| control frames");
        let _e = span.enter();
        ready!(
            self.ping_handler
                .poll_pending(cx, &mut self.codec)
        )?;
        ready!(
            self.settings_handler
                .poll_remote_settings(cx, &mut self.codec, &mut self.streams)
        )?;
        ready!(
            self.settings_handler
                .poll_local_settings(cx, &mut self.codec)
        )?;
        if let Some(id) = self.pending_refusal {
            // Keep the refusal pending if making room requires socket progress.
            ready!(self.codec.poll_ready(cx))?;
            self.streams.count_pending_refusal()?;
            self.codec
                .buffer(frame::Reset::new(id, Reason::REFUSED_STREAM).into())
                .expect("invalid RST_STREAM frame");
            self.pending_refusal = None;
        }
        // A client returns from handshake before reading the server's
        // initial SETTINGS. Don't let the initial WINDOW_UPDATE jump ahead
        // of the SETTINGS ACK.
        if matches!(
            self.peer_preface_state,
            PeerPrefaceState::ReceivedSettings
        ) {
            ready!(
                self.streams
                    .poll_window_update(cx, &mut self.codec)
            )?;
        }
        Poll::Ready(Ok(()))
    }

    fn take_error(
        &mut self,
        ours: Reason,
        initiator: Initiator,
    ) -> Result<(), ProtoError> {
        let local_error = self.local_error.take();
        let (debug_data, theirs) = self
            .error
            .take()
            .as_ref()
            .map_or((Bytes::new(), Reason::NO_ERROR), |frame| {
                (frame.debug_data().clone(), frame.reason())
            });

        match (ours, theirs) {
            (Reason::NO_ERROR, Reason::NO_ERROR) => {
                local_error.map_or(Ok(()), Err)
            }
            (ours, Reason::NO_ERROR) => {
                Err(local_error.unwrap_or_else(|| {
                    ProtoError::GoAway(Bytes::new(), ours, initiator)
                }))
            }
            // If both sides reported an error, give their
            // error back to the user. We assume our error
            // was a consequence of their error, and less
            // important.
            (_, theirs) => Err(ProtoError::remote_go_away(debug_data, theirs)),
        }
    }

    fn remote_go_away_if_idle(&self) -> Option<ProtoError> {
        let frame = self.error.as_ref()?;
        if frame.reason() == Reason::NO_ERROR || self.streams.has_streams() {
            return None;
        }

        // A later transport error should not hide the peer's shutdown reason
        // once all streams have finished or been rejected by its GOAWAY.
        Some(ProtoError::remote_go_away(
            frame.debug_data().clone(),
            frame.reason(),
        ))
    }

    fn io_or_remote_go_away(&self, err: std::io::Error) -> ProtoError {
        self.remote_go_away_if_idle()
            .unwrap_or_else(|| err.into())
    }

    pub(crate) fn go_away_gracefully(&mut self) {
        if self.goaway_handler.is_going_away() {
            // No reason to start a new one.
            return;
        }
        self.go_away_graceful(StreamId::MAX, Reason::NO_ERROR);
        self.ping_handler.ping_shutdown();
    }

    fn poll_spa(
        &mut self,
        cx: &mut Context,
    ) -> Poll<Result<(), std::io::Error>> {
        if !self.is_spa {
            return Poll::Ready(Ok(()));
        }
        self.streams
            .poll_spa(cx, &mut self.codec, &mut self.ping_handler)
    }
}

impl<T> Drop for Connection<T> {
    fn drop(&mut self) {
        // Ignore errors as this indicates that the mutex is poisoned.
        let _ = self.streams.recv_eof(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::DEFAULT_INITIAL_WINDOW_SIZE;
    use crate::proto::{DEFAULT_DATA_FRAME_BUDGET, MAX_WINDOW_SIZE};

    #[test]
    fn auto_data_frame_budget_scales_with_connection_window() {
        assert_eq!(
            DataFrameBudget::Auto.resolve(None),
            DEFAULT_INITIAL_WINDOW_SIZE as usize / 2
        );
        assert_eq!(
            DataFrameBudget::Auto.resolve(Some(DEFAULT_INITIAL_WINDOW_SIZE)),
            DEFAULT_INITIAL_WINDOW_SIZE as usize / 2
        );
        assert_eq!(
            DataFrameBudget::Auto.resolve(Some(1024 * 1024)),
            512 * 1024
        );
    }

    #[test]
    fn auto_data_frame_budget_has_minimum() {
        assert_eq!(
            DataFrameBudget::Auto.resolve(Some(1)),
            DEFAULT_DATA_FRAME_BUDGET
        );
        assert_eq!(
            DataFrameBudget::Auto.resolve(Some(MAX_WINDOW_SIZE)),
            MAX_WINDOW_SIZE as usize / 2
        );
    }

    #[test]
    fn configured_data_frame_budget_is_unchanged() {
        assert_eq!(
            DataFrameBudget::Configured(123).resolve(Some(MAX_WINDOW_SIZE)),
            123
        );
    }
}
