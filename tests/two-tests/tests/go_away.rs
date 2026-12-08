use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use support::prelude::*;
use tokio::io::ReadBuf;

const REASON: u32 = 0x40;
const LOCAL_GO_AWAY: &[u8] =
    &[0, 0, 8, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
const REQUEST: &[u8] = &[
    0, 0, 0x10, 1, 5, 0, 0, 0, 1, 0x82, 0x87, 0x41, 0x8B, 0x9D, 0x29, 0xAC,
    0x4B, 0x8F, 0xA8, 0xE9, 0x19, 0x97, 0x21, 0xE9, 0x84,
];
const INVALID_WINDOW_UPDATE: &[u8] = &[
    0, 0, 4, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];
const PROTOCOL_ERROR_GO_AWAY: &[u8] = &[
    0, 0, 8, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
];

fn go_away(last_stream_id: u32, reason: u32) -> Vec<u8> {
    let mut frame = vec![0, 0, 15, 7, 0, 0, 0, 0, 0];
    frame.extend_from_slice(&last_stream_id.to_be_bytes());
    frame.extend_from_slice(&reason.to_be_bytes());
    frame.extend_from_slice(b"backoff");
    frame
}

fn handshake_before_ack(
    builder: &mut mock_io::Builder,
) -> &mut mock_io::Builder {
    builder
        .write(MAGIC_PREFACE)
        .write(frames::NEW_SETTINGS)
        .read(frames::SETTINGS)
}

fn assert_remote_go_away(err: &error::OpError) {
    assert!(err.is_go_away(), "expected GOAWAY, got {:?}", err);
    assert!(err.is_remote());
    assert_eq!(err.reason(), Some(Reason::from(REASON)));
    assert!(err.to_string().contains("backoff"));
}

#[tokio::test]
async fn received_go_away_survives_read_error() {
    let io = mock_io::Builder::new()
        .handshake()
        .read(&go_away(0, REASON))
        .read_error(io::ErrorKind::ConnectionReset.into())
        .build();
    let (conn, mut client) = ClientBuilder::new()
        .handshake(io)
        .await
        .unwrap();

    assert_remote_go_away(&conn.await.unwrap_err());
    assert_remote_go_away(
        &client
            .send_request(build_test_request())
            .unwrap_err(),
    );
}

#[tokio::test]
async fn received_go_away_survives_write_error() {
    let io = mock_io::Builder::new()
        .handshake()
        .read(&go_away(0, REASON))
        .write_error(io::ErrorKind::BrokenPipe.into())
        .build();
    let (conn, _client) = ClientBuilder::new()
        .handshake(io)
        .await
        .unwrap();

    assert_remote_go_away(&conn.await.unwrap_err());
}

#[tokio::test]
async fn received_go_away_survives_flush_error() {
    let mut io = mock_io::Builder::new();
    handshake_before_ack(&mut io)
        .read(&go_away(0, REASON))
        .write(frames::SETTINGS_ACK);
    let io = FailingClose {
        inner: io.build(),
        bytes_read: 0,
        flush_at: Some(frames::SETTINGS.len() + go_away(0, REASON).len()),
    };
    let (conn, _client) = ClientBuilder::new()
        .handshake(io)
        .await
        .unwrap();

    assert_remote_go_away(&conn.await.unwrap_err());
}

#[tokio::test]
async fn received_go_away_survives_shutdown_error() {
    let mut io = mock_io::Builder::new();
    handshake_before_ack(&mut io)
        .read(&go_away(0, REASON))
        .write(frames::SETTINGS_ACK)
        .write(LOCAL_GO_AWAY);
    let io = FailingClose {
        inner: io.build(),
        bytes_read: 0,
        flush_at: None,
    };
    let (conn, _client) = ClientBuilder::new()
        .handshake(io)
        .await
        .unwrap();

    assert_remote_go_away(&conn.await.unwrap_err());
}

#[tokio::test]
async fn io_error_without_received_go_away_is_preserved() {
    let io = mock_io::Builder::new()
        .handshake()
        .read_error(io::ErrorKind::ConnectionReset.into())
        .build();
    let (conn, _client) = ClientBuilder::new()
        .handshake(io)
        .await
        .unwrap();

    let err = conn.await.unwrap_err();
    assert_eq!(err.get_io().unwrap().kind(), io::ErrorKind::ConnectionReset);
}

#[tokio::test]
async fn no_error_go_away_does_not_hide_io_error() {
    let io = mock_io::Builder::new()
        .handshake()
        .read(&go_away(0, 0))
        .read_error(io::ErrorKind::ConnectionReset.into())
        .build();
    let (conn, _client) = ClientBuilder::new()
        .handshake(io)
        .await
        .unwrap();

    let err = conn.await.unwrap_err();
    assert_eq!(err.get_io().unwrap().kind(), io::ErrorKind::ConnectionReset);
}

#[tokio::test]
async fn received_go_away_does_not_hide_io_error_on_active_stream() {
    let io = mock_io::Builder::new()
        .handshake()
        .write(REQUEST)
        .read(&go_away(1, REASON))
        .read_error(io::ErrorKind::ConnectionReset.into())
        .build();
    let (conn, mut client) = ClientBuilder::new()
        .handshake(io)
        .await
        .unwrap();
    let response = client
        .send_request(build_test_request())
        .unwrap();

    let err = conn.await.unwrap_err();
    assert_eq!(err.get_io().unwrap().kind(), io::ErrorKind::ConnectionReset);
    let partial = response.await.unwrap_err();
    assert_eq!(
        partial.err().get_io().unwrap().kind(),
        io::ErrorKind::ConnectionReset
    );
}

#[tokio::test]
async fn received_go_away_survives_io_error_after_rejecting_stream() {
    let io = mock_io::Builder::new()
        .handshake()
        .write(REQUEST)
        .read(&go_away(0, REASON))
        .read_error(io::ErrorKind::ConnectionReset.into())
        .build();
    let (conn, mut client) = ClientBuilder::new()
        .handshake(io)
        .await
        .unwrap();
    let response = client
        .send_request(build_test_request())
        .unwrap();

    assert_remote_go_away(&conn.await.unwrap_err());
    assert_remote_go_away(response.await.unwrap_err().err());
}

#[tokio::test]
async fn received_go_away_survives_io_error_after_completing_stream() {
    let io = mock_io::Builder::new()
        .handshake()
        .write(REQUEST)
        .read(&[0, 0, 1, 1, 5, 0, 0, 0, 1, 0x88])
        .read(&go_away(1, REASON))
        .read_error(io::ErrorKind::ConnectionReset.into())
        .build();
    let (conn, mut client) = ClientBuilder::new()
        .handshake(io)
        .await
        .unwrap();
    let response = client
        .send_request(build_test_request())
        .unwrap();

    assert_remote_go_away(&conn.await.unwrap_err());
    let response = response.await.unwrap();
    assert_eq!(response.status(), &StatusCode::OK);
    assert!(response.body_as_ref().is_none());
}

#[tokio::test]
async fn remote_go_away_wins_over_local_error() {
    let io = mock_io::Builder::new()
        .handshake()
        .read(&go_away(0, REASON))
        .read(INVALID_WINDOW_UPDATE)
        .write(PROTOCOL_ERROR_GO_AWAY)
        .build();
    let (conn, _client) = ClientBuilder::new()
        .handshake(io)
        .await
        .unwrap();

    assert_remote_go_away(&conn.await.unwrap_err());
}

#[tokio::test]
async fn local_error_preserved_after_no_error_remote_go_away() {
    let io = mock_io::Builder::new()
        .handshake()
        .read(&go_away(0, 0))
        .read(INVALID_WINDOW_UPDATE)
        .write(PROTOCOL_ERROR_GO_AWAY)
        .build();
    let (conn, _client) = ClientBuilder::new()
        .handshake(io)
        .await
        .unwrap();

    let err = conn.await.unwrap_err();
    assert!(err.is_library(), "expected library error, got {err:?}");
    assert_eq!(err.reason(), Some(Reason::PROTOCOL_ERROR));
}

struct FailingClose<T> {
    inner: T,
    bytes_read: usize,
    flush_at: Option<usize>,
}

impl<T: AsyncRead + Unpin> AsyncRead for FailingClose<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        self.bytes_read += buf.filled().len() - before;
        result
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for FailingClose<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        if self
            .flush_at
            .is_some_and(|offset| self.bytes_read >= offset)
        {
            Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()))
        } else {
            Pin::new(&mut self.inner).poll_flush(cx)
        }
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()))
    }
}
