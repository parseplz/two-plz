use std::task::{Context, Poll};

use bytes::Buf;
use tokio::io::AsyncWrite;
use tracing::trace;

use crate::{Codec, frame::Ping, proto::PingPayload};

// PING (payload) => recvd
//                <= PING (payload) + ack
//
// Graceful shutdown
//      spec - 2 * GOAWAY
//      hyper - 1 * GOAWAY + PING + 1 * GOAWAY

#[derive(Debug, Default)]
pub struct PingHandler {
    pub(crate) pending_ping: Option<PendingPing>,
    pending_pong: Option<PingPayload>,
}

#[derive(Debug, Clone)]
pub struct PendingPing {
    payload: PingPayload,
    sent: bool,
    is_shutdown: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PingAction {
    MustAck,
    Unknown,
    Matched(PingPayload),
    Shutdown,
}

impl PingHandler {
    pub fn new() -> PingHandler {
        PingHandler::default()
    }

    pub fn handle(&mut self, ping: Ping) -> PingAction {
        // ping frames (must respond with PONG)
        if !ping.is_ack() {
            self.pending_pong = Some(ping.into_payload());
            return PingAction::MustAck;
        }

        if let Some(pending) = self.pending_ping.take() {
            if &pending.payload == ping.payload() {
                if pending.is_shutdown {
                    trace!("recv PING SHUTDOWN ack");
                    return PingAction::Shutdown;
                }
                return PingAction::Matched(pending.payload);
            }

            // if not the payload we expected, put it back.
            self.pending_ping = Some(pending);
        }

        // else we were acked a ping we didn't send?
        // The spec doesn't require us to do anything about this,
        // so for resiliency, just ignore it for now.
        //tracing::warn!("recv PING ack that we never sent| {:?}", ping);
        PingAction::Unknown
    }

    pub(crate) fn poll_pending<T, B>(
        &mut self,
        cx: &mut Context,
        dst: &mut Codec<T, B>,
    ) -> Poll<std::io::Result<()>>
    where
        T: AsyncWrite + Unpin,
        B: Buf,
    {
        if let Some(pong) = self.pending_pong.take() {
            if !dst.poll_ready(cx)?.is_ready() {
                self.pending_pong = Some(pong);
                return Poll::Pending;
            }

            dst.buffer(Ping::pong(pong).into())
                .expect("invalid pong frame");
            trace!("pong sent");
        }
        if let Some(ref mut ping) = self.pending_ping
            && !ping.sent
        {
            if !dst.poll_ready(cx)?.is_ready() {
                return Poll::Pending;
            }

            dst.buffer(Ping::new(ping.payload).into())
                .expect("invalid ping frame");
            ping.sent = true;
            trace!("ping sent");
        }
        Poll::Ready(Ok(()))
    }

    pub(crate) fn ping_shutdown(&mut self) {
        assert!(self.pending_ping.is_none());

        self.pending_ping = Some(PendingPing {
            payload: Ping::SHUTDOWN,
            sent: false,
            is_shutdown: true,
        });
    }

    pub fn send_ping(&mut self, payload: PingPayload) {
        self.pending_ping = Some(PendingPing {
            payload,
            sent: false,
            is_shutdown: false,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handle_shutdown_requires_matching_payload() {
        let mut handler = PingHandler::new();
        handler.ping_shutdown();

        assert_eq!(handler.handle(Ping::pong([0; 8])), PingAction::Unknown);
        assert_eq!(
            handler.handle(Ping::pong(Ping::SHUTDOWN)),
            PingAction::Shutdown,
        );
        assert_eq!(
            handler.handle(Ping::pong(Ping::SHUTDOWN)),
            PingAction::Unknown,
        );
    }

    #[test]
    fn handle_matched_non_shutdown_payload() {
        let mut handler = PingHandler::new();
        let payload = [1; 8];
        handler.send_ping(payload);

        assert_eq!(handler.handle(Ping::pong([2; 8])), PingAction::Unknown);
        assert_eq!(
            handler.handle(Ping::pong(payload)),
            PingAction::Matched(payload),
        );
        assert_eq!(
            handler.handle(Ping::pong(payload)),
            PingAction::Unknown,
        );
    }

    #[test]
    fn send_ping_shutdown_payload_does_not_trigger_shutdown() {
        let mut handler = PingHandler::new();
        handler.send_ping(Ping::SHUTDOWN);

        assert_eq!(
            handler.handle(Ping::pong(Ping::SHUTDOWN)),
            PingAction::Matched(Ping::SHUTDOWN),
        );
    }
}
