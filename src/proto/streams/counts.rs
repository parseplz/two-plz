use crate::{
    frame,
    proto::{
        DEFAULT_DATA_FRAME_OVERHEAD_THRESHOLD, DEFAULT_RESET_STREAM_MAX,
        MAX_RECV_EMPTY_DATA_FRAMES, MIN_DEFAULT_RESET_STREAM_MAX,
        RESET_STREAM_LIMIT_MULTIPLIER, config::ConnectionConfig,
        streams::store::Ptr,
    },
    role::Role,
};
use tracing::{Level, span, trace};

#[derive(Debug)]
struct Budget {
    available: usize,
    max: usize,
}

#[derive(Debug)]
pub(super) struct BudgetExhausted;

impl Budget {
    fn new(max: usize) -> Self {
        Budget {
            available: max,
            max,
        }
    }

    fn consume(&mut self, amount: usize) -> Result<(), BudgetExhausted> {
        self.available = self
            .available
            .checked_sub(amount)
            .ok_or(BudgetExhausted)?;
        Ok(())
    }

    fn replenish(&mut self, amount: usize) {
        self.available = self
            .available
            .saturating_add(amount)
            .min(self.max);
    }
}

#[derive(Debug)]
pub struct Counts {
    /// role
    pub role: Role,

    /// Maximum number of locally initiated streams
    max_send_streams: usize,

    /// Current number of locally initiated streams
    num_send_streams: usize,

    /// Maximum number of remote initiated streams
    max_recv_streams: usize,

    /// Current number of remote initiated streams
    num_recv_streams: usize,

    /// Maximum number of pending locally reset streams
    max_local_reset_streams: usize,

    /// Current number of pending locally reset streams
    num_local_reset_streams: usize,

    /// Max number of "pending accept" streams that were remotely reset
    max_remote_reset_streams: usize,

    /// Current number of "pending accept" streams that were remotely reset
    num_remote_reset_streams: usize,

    /// Maximum number of locally reset streams due to protocol error across
    /// the lifetime of the connection.
    ///
    /// When this gets exceeded, we issue GOAWAYs.
    max_local_error_reset_streams: Option<usize>,

    /// Total number of locally reset streams due to protocol error across the
    /// lifetime of the connection.
    num_local_error_reset_streams: usize,

    /// connection-level budget for DATA framing overhead.
    data_frame_budget: Budget,

    /// Number of empty, non-final DATA frames received over the lifetime of
    /// the connection.
    num_recv_empty_data_frames: usize,
}

impl Counts {
    pub fn new(role: Role, config: &ConnectionConfig) -> Self {
        let max_local_reset_streams = config
            .local_reset_stream_max
            .unwrap_or_else(|| {
                config
                    .local_settings
                    .max_concurrent_streams()
                    .map(|max| {
                        (max as usize)
                            .saturating_mul(RESET_STREAM_LIMIT_MULTIPLIER)
                            .max(MIN_DEFAULT_RESET_STREAM_MAX)
                    })
                    .unwrap_or(DEFAULT_RESET_STREAM_MAX)
            });

        Counts {
            role,
            max_send_streams: config
                .peer_settings
                .max_concurrent_streams()
                .map(|v| v as usize)
                .unwrap_or(usize::MAX),
            num_send_streams: 0,
            max_recv_streams: config
                .local_settings
                .max_concurrent_streams()
                .map(|v| v as usize)
                .unwrap_or(usize::MAX),
            num_recv_streams: 0,
            max_local_reset_streams,
            num_local_reset_streams: 0,
            max_local_error_reset_streams: config
                .local_max_error_reset_streams,
            num_local_error_reset_streams: 0,
            max_remote_reset_streams: config.remote_reset_stream_max,
            num_remote_reset_streams: 0,
            data_frame_budget: Budget::new(config.data_frame_budget),
            num_recv_empty_data_frames: 0,
        }
    }

    /// Records the framing overhead of a DATA frame.
    pub(super) fn record_data_frame(
        &mut self,
        payload_len: usize,
    ) -> Result<(), BudgetExhausted> {
        if payload_len == 0 {
            self.num_recv_empty_data_frames = self
                .num_recv_empty_data_frames
                .checked_add(1)
                .ok_or(BudgetExhausted)?;
            if self.num_recv_empty_data_frames > MAX_RECV_EMPTY_DATA_FRAMES {
                return Err(BudgetExhausted);
            }
            Ok(())
        } else if payload_len < DEFAULT_DATA_FRAME_OVERHEAD_THRESHOLD {
            self.data_frame_budget
                .consume(DEFAULT_DATA_FRAME_OVERHEAD_THRESHOLD - payload_len)
        } else {
            self.data_frame_budget.replenish(
                payload_len - DEFAULT_DATA_FRAME_OVERHEAD_THRESHOLD,
            );
            Ok(())
        }
    }

    /// Accounts for DATA that was discarded without buffering.
    pub(super) fn record_discarded_data_frame(
        &mut self,
        payload_len: usize,
    ) -> Result<(), BudgetExhausted> {
        // Empty frames still count toward their own limit, and large frames
        // still replenish the budget. Small non-empty frames need no charge
        // because their framing overhead is no longer held in memory.
        if payload_len == 0
            || payload_len >= DEFAULT_DATA_FRAME_OVERHEAD_THRESHOLD
        {
            self.record_data_frame(payload_len)?;
        }
        Ok(())
    }

    /// Releases the framing overhead of a DATA frame that is no longer
    /// buffered internally.
    pub(super) fn release_data_frame(&mut self, payload_len: usize) {
        if payload_len != 0
            && payload_len < DEFAULT_DATA_FRAME_OVERHEAD_THRESHOLD
        {
            self.data_frame_budget.replenish(
                DEFAULT_DATA_FRAME_OVERHEAD_THRESHOLD - payload_len,
            );
        }
    }

    pub fn has_streams(&self) -> bool {
        self.num_send_streams != 0 || self.num_recv_streams != 0
    }

    // ===== local error resets ====
    pub fn max_local_error_resets(&self) -> Option<usize> {
        self.max_local_error_reset_streams
    }

    /// Returns true if we can issue another local reset due to protocol error.
    pub fn can_inc_num_local_error_resets(&self) -> bool {
        if let Some(max) = self.max_local_error_reset_streams {
            max > self.num_local_error_reset_streams
        } else {
            true
        }
    }

    pub fn inc_num_local_error_resets(&mut self) {
        assert!(self.can_inc_num_local_error_resets());

        // Increment the number of remote initiated streams
        self.num_local_error_reset_streams += 1;
    }

    // ===== recv =====
    /// Returns true if the receive stream concurrency can be incremented
    pub fn can_inc_num_recv_streams(&self) -> bool {
        self.max_recv_streams > self.num_recv_streams
    }

    /// Increments the number of concurrent receive streams.
    ///
    /// # Panics
    ///
    /// Panics on failure as this should have been validated before hand.
    pub fn inc_num_recv_streams(&mut self, stream: &mut Ptr) {
        assert!(self.can_inc_num_recv_streams());
        assert!(!stream.is_counted);

        // Increment the number of remote initiated streams
        self.num_recv_streams += 1;
        stream.is_counted = true;
    }

    // ===== send =====
    pub(crate) fn max_send_streams(&self) -> usize {
        self.max_send_streams
    }

    /// Returns true if the send stream concurrency can be incremented
    pub fn can_inc_num_send_streams(&self) -> bool {
        self.max_send_streams > self.num_send_streams
    }

    /// Increments the number of concurrent send streams.
    ///
    /// # Panics
    ///
    /// Panics on failure as this should have been validated before hand.
    pub fn inc_num_send_streams(&mut self, stream: &mut Ptr) {
        assert!(self.can_inc_num_send_streams());
        assert!(!stream.is_counted);
        self.num_send_streams += 1;
        stream.is_counted = true;
    }

    // ===== Reset pending accept =====
    pub fn can_inc_num_reset_streams(&self) -> bool {
        self.max_local_reset_streams > self.num_local_reset_streams
    }

    pub fn dec_num_reset_streams(&mut self) {
        assert!(self.num_local_reset_streams > 0);
        self.num_local_reset_streams -= 1;
    }

    /// Increments the number of pending reset streams.
    ///
    /// # Panics
    ///
    /// Panics on failure as this should have been validated before hand.
    pub fn inc_num_reset_streams(&mut self) {
        assert!(self.can_inc_num_reset_streams());
        self.num_local_reset_streams += 1;
    }

    // ===== Remote Reset =====
    pub(crate) fn max_remote_reset_streams(&self) -> usize {
        self.max_remote_reset_streams
    }

    pub fn can_inc_num_remote_reset_streams(&self) -> bool {
        self.max_remote_reset_streams > self.num_remote_reset_streams
    }

    /// Increments the number of pending reset streams.
    ///
    /// # Panics
    ///
    /// Panics on failure as this should have been validated before hand.
    pub fn inc_num_remote_reset_streams(&mut self) {
        assert!(self.can_inc_num_remote_reset_streams());
        self.num_remote_reset_streams += 1;
    }

    pub fn dec_num_remote_reset_streams(&mut self) {
        assert!(self.num_remote_reset_streams > 0);
        self.num_remote_reset_streams -= 1;
    }

    // ===== SETTINGS =====
    pub fn apply_remote_settings(&mut self, settings: &frame::Settings) {
        if let Some(max) = settings.max_concurrent_streams() {
            self.max_send_streams = max as usize;
        }
    }

    // ===== Misc =====
    fn dec_num_streams(&mut self, stream: &mut Ptr) {
        assert!(stream.is_counted);

        if self.role.is_local_init(stream.id) {
            assert!(self.num_send_streams > 0);
            self.num_send_streams -= 1;
            stream.is_counted = false;
        } else {
            assert!(self.num_recv_streams > 0);
            self.num_recv_streams -= 1;
            stream.is_counted = false;
        }
    }

    pub fn role(&self) -> Role {
        self.role.clone()
    }

    /// Run a block of code that could potentially transition a stream's state.
    ///
    /// If the stream state transitions to closed, this function will perform
    /// all necessary cleanup.
    ///
    /// TODO(hyper): Is this function still needed?
    pub fn transition<F, U>(&mut self, mut stream: Ptr, f: F) -> U
    where
        F: FnOnce(&mut Self, &mut Ptr) -> U,
    {
        // Run the action
        let ret = f(self, &mut stream);

        self.transition_after(stream);

        ret
    }

    // TODO(hyper): move this to macro?
    pub fn transition_after(&mut self, mut stream: Ptr) {
        let span =
            span!(Level::TRACE, "transition after|", "{:?}| ", stream.id);
        let _enter = span.enter();
        if stream.is_closed() {
            trace!("closed");
            if !stream.is_pending_reset_expiration() {
                trace!("unlinked");
                stream.unlink();
            }

            if !stream.state.is_scheduled_reset() && stream.is_counted {
                // Decrement the number of active streams.
                self.dec_num_streams(&mut stream);
            } else {
                trace!(
                    "scheduled reset| {}",
                    stream.state.is_scheduled_reset()
                );
                trace!("counted| {}", stream.is_counted);
            }
        }

        // Release the stream if it requires releasing
        if stream.is_released() {
            stream.remove();
            trace!("removed");
        } else {
            trace!("stream not released");
        }
    }
}

impl Drop for Counts {
    fn drop(&mut self) {
        use std::thread;

        if !thread::panicking() {
            debug_assert!(!self.has_streams());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{frame::Settings, proto::DEFAULT_DATA_FRAME_BUDGET};
    use std::time::Duration;

    fn counts() -> Counts {
        Counts::new(
            Role::Server,
            &ConnectionConfig {
                initial_connection_window_size: None,
                local_max_error_reset_streams: None,
                local_reset_stream_max: Some(0),
                remote_reset_stream_max: 0,
                reset_stream_duration: Duration::ZERO,
                local_settings: Settings::default(),
                peer_settings: Settings::default(),
                max_recv_buffer_size: 0,
                spa_tracker: None,
                data_frame_budget: DEFAULT_DATA_FRAME_BUDGET,
            },
        )
    }

    #[test]
    fn budget_is_bounded() {
        let mut budget = Budget::new(10);

        budget.consume(4).unwrap();
        budget.replenish(20);
        assert_eq!(budget.available, 10);
    }

    #[test]
    fn budget_reports_exhaustion_without_underflowing() {
        let mut budget = Budget::new(10);

        budget.consume(10).unwrap();
        assert!(budget.consume(1).is_err());
        assert_eq!(budget.available, 0);
    }

    #[test]
    fn good_sized_data_frames_do_not_exhaust_budget() {
        let mut counts = counts();

        for _ in 0..1_000_000 {
            counts
                .record_data_frame(DEFAULT_DATA_FRAME_OVERHEAD_THRESHOLD)
                .unwrap();
        }
    }

    #[test]
    fn consumed_small_data_frames_do_not_exhaust_budget() {
        let mut counts = counts();

        for _ in 0..1_000_000 {
            counts.record_data_frame(1).unwrap();
            counts.release_data_frame(1);
        }
    }

    #[test]
    fn empty_data_frames_do_not_consume_data_frame_budget() {
        let mut counts = counts();
        counts.data_frame_budget = Budget::new(0);

        for _ in 0..MAX_RECV_EMPTY_DATA_FRAMES {
            counts.record_data_frame(0).unwrap();
        }

        // Empty frames have their own limit, while a non-empty small frame
        // still consumes the independently configured DATA frame budget.
        assert!(counts.record_data_frame(0).is_err());
        assert!(counts.record_data_frame(1).is_err());
    }

    #[test]
    fn large_data_frames_do_not_replenish_empty_data_frame_limit() {
        let mut counts = counts();

        for _ in 0..MAX_RECV_EMPTY_DATA_FRAMES {
            counts.record_data_frame(0).unwrap();
            counts
                .record_data_frame(DEFAULT_DATA_FRAME_OVERHEAD_THRESHOLD * 2)
                .unwrap();
        }
        assert!(counts.record_data_frame(0).is_err());
    }
}
