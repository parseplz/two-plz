use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use support::prelude::*;
use tokio::io::ReadBuf;

#[tokio::test]
async fn write_continuation_frames() {
    // An invalid dependency ID results in a stream level error. The hpack
    // payload should still be decoded.
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let large = build_large_headers();

    // Build the large request frame
    let frame = large.iter().fold(
        frames::headers(1).request("GET", "https", "http2.akamai.com", "/"),
        |frame, &(name, ref value)| frame.field(name, &value[..]),
    );

    let srv = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);
        srv.recv_frame(frame.eos()).await;
        srv.send_frame(frames::headers(1).response(204).eos())
            .await;
    };

    let client = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .expect("handshake");

        let mut request = build_test_request();

        let mut headermap = HeaderMap::new();
        for &(name, ref value) in &large {
            headermap.insert(name, value);
        }

        request.set_headers(headermap);

        let req = async {
            let res = client
                .send_request(request)
                .expect("send_request1")
                .await;
            let response = res.unwrap();
            assert_eq!(response.status(), &StatusCode::NO_CONTENT);
        };

        conn.drive(req).await;
        conn.await.unwrap();
    };

    join(srv, client).await;
}

#[tokio::test]
async fn client_settings_header_table_size() {
    // A server sets the SETTINGS_HEADER_TABLE_SIZE to 0, test that the
    // client doesn't send indexed headers.
    support::trace_init!();

    let io = mock_io::Builder::new()
        // Read SETTINGS_HEADER_TABLE_SIZE = 0
        .handshake_read_settings(&[
            0, 0, 6, // len
            4, // type
            0, // flags
            0, 0, 0, 0, // stream id
            0, 0x1, // id = SETTINGS_HEADER_TABLE_SIZE
            0, 0, 0, 0, // value = 0
        ])
        // Write GET / (1st)
        .write(&[
            0, 0, 0x11, 1, 5, 0, 0, 0, 1,    // 17 bytes, stream 1
            0x20, // Dynamic table size update to 0 (ONLY in first request)
            0x82, 0x87,
            0x01, // :method GET, :scheme https, :authority (literal)
            0x8B, 0x9D, 0x29, 0xAC, 0x4B, 0x8F, 0xA8, 0xE9, 0x19, 0x97, 0x21,
            0xE9, 0x84, // :path /
        ])
        //// Read response
        .read(&[0, 0, 1, 1, 5, 0, 0, 0, 1, 137])
        //// Write GET / (2nd, doesn't use indexed headers)
        //// - Sends 0x20 about size change
        //// - Sends :authority as literal instead of indexed
        .write(&[
            0, 0, 0x10, 1, 5, 0, 0, 0, 3, // 16 bytes (no 0x20), stream 3
            0x82, 0x87,
            0x01, // :method GET, :scheme https, :authority (literal)
            0x8B, 0x9D, 0x29, 0xAC, 0x4B, 0x8F, 0xA8, 0xE9, 0x19, 0x97, 0x21,
            0xE9, 0x84, // :path /
        ])
        .read(&[0, 0, 1, 1, 5, 0, 0, 0, 3, 137])
        .build();

    let (mut conn, mut client) = ClientBuilder::new()
        .handshake(io)
        .await
        .expect("handshake");

    let request = build_test_request();
    let req1 = client.send_request(request).unwrap();
    conn.drive(req1).await.expect("req1");

    let request = build_test_request();
    let req2 = client.send_request(request).unwrap();
    conn.drive(req2).await.expect("req2");
}

#[tokio::test]
async fn server_settings_header_table_size() {
    // A client sets the SETTINGS_HEADER_TABLE_SIZE to 0, test that the
    // server doesn't send indexed headers.
    support::trace_init!();

    let io = mock_io::Builder::new()
        .read(MAGIC_PREFACE)
        // Read SETTINGS_HEADER_TABLE_SIZE = 0
        .read(&[
            0, 0, 6, // len
            4, // type
            0, // flags
            0, 0, 0, 0, // stream id
            0, 0x1, // id = SETTINGS_HEADER_TABLE_SIZE
            0, 0, 0, 0, // value = 0
        ])
        .write(frames::NEW_SETTINGS)
        .write(frames::SETTINGS_ACK)
        .read(frames::SETTINGS_ACK)
        // Write GET /
        .read(&[
            0, 0, 0x10, 1, 5, 0, 0, 0, 1, 0x82, 0x87, 0x41, 0x8B, 0x9D, 0x29,
            0xAC, 0x4B, 0x8F, 0xA8, 0xE9, 0x19, 0x97, 0x21, 0xE9, 0x84,
        ])
        // Read response
        .write(&[0, 0, 7, 1, 5, 0, 0, 0, 1, 32, 136, 0, 129, 31, 129, 143])
        .build();

    let mut srv = ServerBuilder::new()
        .handshake(io)
        .await
        .expect("handshake");

    let (_req, mut stream) = srv.accept().await.unwrap().unwrap();

    let scode = ResponseLine::new(StatusCode::from_u16(200).unwrap());

    let mut headers = HeaderMap::new();
    headers.insert("a", "b");
    let res = Response::new(scode, headers, None, None);
    stream.send_response(res).unwrap();
    assert!(srv.accept().await.is_none());
}

/// An IO wrapper whose `poll_write` returns `Ready(Ok(0))` once the flag is set.
struct ZeroWriteIo<T> {
    inner: T,
    zero_writes: Arc<AtomicBool>,
}

impl<T: AsyncRead + Unpin> AsyncRead for ZeroWriteIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for ZeroWriteIo<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.zero_writes.load(Ordering::SeqCst) {
            return Poll::Ready(Ok(0));
        }
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn write_zero_returns_write_zero_err() {
    use tokio::sync::oneshot;

    support::trace_init!();
    let (io, mut srv) = mock::new();

    let zero_writes = Arc::new(AtomicBool::new(false));
    let io = ZeroWriteIo {
        inner: io,
        zero_writes: zero_writes.clone(),
    };

    let (done_tx, done_rx) = oneshot::channel();

    let srv = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);

        // 2. Receive the request and respond.
        srv.recv_frame(
            frames::headers(1)
                .request("GET", "https", "http2.akamai.com", "/")
                .eos(),
        )
        .await;
        srv.send_frame(frames::headers(1).response(200).eos())
            .await;

        // 6. The client's write side is dead; it can send nothing further.
        // Wait for it to observe the connection error before dropping the
        // mock, which would close the read side too.
        let _ = done_rx.await;
    };

    let client = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .expect("handshake");

        // 1. Send a request while the transport still accepts writes.
        let request = build_test_request();
        let response = client.send_request(request).unwrap();

        // 3. Complete the round trip.
        let response = conn
            .drive(response)
            .await
            .expect("response");
        assert_eq!(response.status(), &StatusCode::OK);

        // 4. The transport's write side dies: every write from now on
        // returns Ok(0).
        zero_writes.store(true, Ordering::SeqCst);

        // 5. Queue a second request; driving the connection must fail with
        // WriteZero rather than re-polling the zero-length write forever.
        let request = build_test_request();
        let _response = client.send_request(request).unwrap();
        let err = conn
            .await
            .expect_err("connection must error on zero-length write");
        assert_eq!(err.get_io().unwrap().kind(), io::ErrorKind::WriteZero);

        done_tx.send(()).unwrap();
    };

    join(srv, client).await;
}

#[tokio::test]
async fn send_malformed_non_utf8_header_without_panic() {
    support::trace_init!();
    let (io, mut srv) = mock::new();
    let raw_val = b"bad-\xff-value";

    let frame = frames::headers(1)
        .request("GET", "https", "http2.akamai.com", "/")
        .field("x-raw", &raw_val[..]);

    let srv = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);
        srv.recv_frame(frame.eos()).await;
        srv.send_frame(frames::headers(1).response(204).eos())
            .await;
    };

    let client = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .expect("handshake");

        let mut request = build_test_request();
        let mut headermap = HeaderMap::new();
        headermap.insert("x-raw", &raw_val[..]);
        request.set_headers(headermap);

        let req = async {
            let res = client
                .send_request(request)
                .expect("send_request")
                .await;
            let response = res.unwrap();
            assert_eq!(response.status(), &StatusCode::NO_CONTENT);
        };

        conn.drive(req).await;
        conn.await.unwrap();
    };

    join(srv, client).await;
}
