use std::sync::{
    Arc, Barrier,
    atomic::{AtomicU8, Ordering},
};
use support::prelude::*;
use tokio::sync::oneshot;

const LOST_WAKE_FIRST_DATA: &[u8] = b"lost-wakeup-first-data";
const LOST_WAKE_SECOND_DATA: &[u8] = b"lost-wakeup-second-data";

#[derive(Clone)]
struct FlushInterleave {
    state: Arc<AtomicU8>,
    entered: Arc<Barrier>,
    resume: Arc<Barrier>,
}

impl FlushInterleave {
    fn new() -> Self {
        Self {
            state: Arc::new(AtomicU8::new(0)),
            entered: Arc::new(Barrier::new(2)),
            resume: Arc::new(Barrier::new(2)),
        }
    }

    fn arm(&self) {
        assert_eq!(self.state.swap(1, Ordering::SeqCst), 0);
    }

    fn observe_write(&self, buf: &[u8]) {
        if buf
            .windows(LOST_WAKE_FIRST_DATA.len())
            .any(|window| window == LOST_WAKE_FIRST_DATA)
        {
            let _ = self.state.compare_exchange(
                1,
                2,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
        }
    }

    fn block_flush(&self) {
        if self
            .state
            .compare_exchange(2, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            self.entered.wait();
            self.resume.wait();
        }
    }

    fn wait_for_flush(&self) {
        self.entered.wait();
    }

    fn resume_flush(&self) {
        self.resume.wait();
    }
}

struct FlushInterleaveIo {
    inner: mock::Mock,
    interleave: FlushInterleave,
}

impl AsyncRead for FlushInterleaveIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio_io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for FlushInterleaveIo {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        this.interleave.observe_write(buf);
        Pin::new(&mut this.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        this.interleave.block_flush();
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

// skipped
// recv_data_overflows_connection_window
// recv_data_overflows_stream_window
// stream_close_by_data_frame_releases_capacity
// stream_close_by_trailers_frame_releases_capacity
// settings_lowered_capacity_returns_capacity_to_connection
// client_increase_target_window_size
// increase_target_window_size_after_using_some
// decrease_target_window_size
// client_update_initial_window_size
// client_decrease_initial_window_size
// server_target_window_size
// reserve_capacity_after_peer_closes
// poll_capacity_after_send_data_and_reserve
// poll_capacity_after_send_data_and_reserve_with_max_send_buffer_size
// max_send_buffer_size_overflow
// max_send_buffer_size_poll_capacity_wakes_task
// poll_capacity_wakeup_after_window_update
// reclaim_reserved_capacity

#[tokio::test]
async fn send_data_without_requesting_capacity() {
    support::trace_init!();

    let payload = vec![0; 1024];

    let mock = mock_io::Builder::new()
        .handshake()
        .write(&[
            // POST /
            0, 0, 16, 1, 4, 0, 0, 0, 1, 131, 135, 65, 139, 157, 41, 172, 75,
            143, 168, 233, 25, 151, 33, 233, 132,
        ])
        .write(&[
            // DATA
            0, 4, 0, 0, 1, 0, 0, 0, 1,
        ])
        .write(&payload[..])
        // Read response
        .read(&[0, 0, 1, 1, 5, 0, 0, 0, 1, 0x89])
        .build();

    let (mut conn, mut client) = ClientBuilder::new()
        .handshake(mock)
        .await
        .unwrap();

    let mut request = build_test_request_post("http2.akamai.com");
    request.set_body(BytesMut::zeroed(1024));
    let resp = client.send_request(request).unwrap();

    let resp = conn.run(resp).await.unwrap();

    assert_eq!(resp.status(), &StatusCode::NO_CONTENT);
    conn.await.unwrap();
}

#[tokio::test]
async fn release_capacity_sends_window_update() {
    support::trace_init!();
    let payload = vec![0u8; 16_384];
    let payload_len = payload.len();

    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let request = build_test_request();
        let resp = client.send_request(request).unwrap();
        let resp = conn.drive(resp).await.unwrap();
        assert_eq!(resp.body_as_ref().unwrap().len(), payload_len * 4)
    };

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);
        srv.recv_frame(
            frames::headers(1)
                .request("GET", "https", "http2.akamai.com", "/")
                .eos(),
        )
        .await;

        srv.send_frame(frames::headers(1).response(200))
            .await;
        srv.send_frame(frames::data(1, &payload[..]))
            .await;
        srv.send_frame(frames::data(1, &payload[..]))
            .await;
        srv.send_frame(frames::data(1, &payload[..]))
            .await;
        srv.recv_frame(frames::window_update(0, 32_768))
            .await;
        srv.recv_frame(frames::window_update(1, 32_768))
            .await;
        srv.send_frame(frames::data(1, &payload[..]).eos())
            .await;
    };
    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn window_updates_include_padded_length() {
    support::trace_init!();

    // Our manual way of sending padding frames, not supported publicly
    const PAYLOAD_LEN: usize = 16_378;
    let mut payload = Vec::with_capacity(PAYLOAD_LEN + 6);
    payload.push(5);
    payload.extend_from_slice(&[b'z'; PAYLOAD_LEN][..]);
    payload.extend_from_slice(&[b'0'; 5][..]);

    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let request = build_test_request();
        let resp_fut = client.send_request(request).unwrap();

        join(async move { conn.await.expect("client") }, async move {
            let resp = resp_fut.await.expect("response");
            assert_eq!(resp.status(), &StatusCode::OK);
            let body = resp.body_as_ref().unwrap();
            assert_eq!(body.len(), PAYLOAD_LEN * 4);
            assert!(body.iter().all(|&b| b == b'z'));
        })
        .await;
    };

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);
        srv.recv_frame(
            frames::headers(1)
                .request("GET", "https", "http2.akamai.com", "/")
                .eos(),
        )
        .await;
        srv.send_frame(frames::headers(1).response(200))
            .await;
        srv.send_frame(frames::data(1, &payload[..]).padded())
            .await;
        srv.send_frame(frames::data(1, &payload[..]).padded())
            .await;
        srv.send_frame(frames::data(1, &payload[..]).padded())
            .await;
        // 2 * (16_378 + 5 + 1) = 32_768 >= 32_767
        srv.recv_frame(frames::window_update(0, 32_768))
            .await;
        srv.recv_frame(frames::window_update(1, 32_768))
            .await;
        srv.send_frame(
            frames::data(1, &payload[..])
                .padded()
                .eos(),
        )
        .await;
        // remaining 2 * 16_384 = 32_768 on connection;
        // stream is closed so no stream window update
        srv.recv_frame(frames::window_update(0, 32_768))
            .await;
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn release_capacity_of_small_amount_does_not_send_window_update() {
    support::trace_init!();
    let payload = [0u8; 16];

    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let request = build_test_request();
        let resp = client.send_request(request).unwrap();
        let resp = conn.drive(resp).await.unwrap();
        assert_eq!(resp.body_as_ref().unwrap().len(), 16)
    };

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);
        srv.recv_frame(
            frames::headers(1)
                .request("GET", "https", "http2.akamai.com", "/")
                .eos(),
        )
        .await;

        srv.send_frame(frames::headers(1).response(200))
            .await;
        srv.send_frame(frames::data(1, &payload[..]).eos())
            .await;
    };
    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn stream_error_release_connection_capacity() {
    support::trace_init!();

    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let request = build_test_request();
        let resp = client.send_request(request).unwrap();
        let resp = conn.drive(resp).await;
        assert!(resp.is_err());
    };

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);
        srv.recv_frame(
            frames::headers(1)
                .request("GET", "https", "http2.akamai.com", "/")
                .eos(),
        )
        .await;
        // we're sending the wrong content-length
        srv.send_frame(
            frames::headers(1)
                .response(200)
                .field("content-length", &*(16_384 * 3).to_string()),
        )
        .await;
        srv.send_frame(frames::data(1, vec![0; 16_384]))
            .await;
        srv.send_frame(frames::data(1, vec![0; 16_384]))
            .await;
        srv.send_frame(frames::data(1, vec![0; 10]).eos())
            .await;
        srv.recv_frame(frames::window_update(0, 16_384 * 2))
            .await;
        srv.recv_frame(frames::window_update(1, 32768))
            .await;
        // mismatched content-length is a protocol error
        srv.recv_frame(frames::reset(1).protocol_error())
            .await;
        // but then the capacity should be released automatically
    };
    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn padded_data_stream_error_releases_connection_capacity() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    // Padded EOS frame: 1 byte pad_len + 16378 bytes data + 5 bytes padding.
    // flow_controlled_len = 16384, payload (data only) = 16378.
    let mut padded_eos = vec![0u8; 16_384];
    padded_eos[0] = 5;

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);
        srv.recv_frame(
            frames::headers(1)
                .request("GET", "https", "http2.akamai.com", "/")
                .eos(),
        )
        .await;
        // Wrong content-length triggers a stream error on the padded EOS frame.
        srv.send_frame(
            frames::headers(1)
                .response(200)
                .field("content-length", &*(16_384 * 3).to_string()),
        )
        .await;
        srv.send_frame(frames::data(1, vec![0; 16_384]))
            .await;
        srv.send_frame(
            frames::data(1, &padded_eos[..])
                .padded()
                .eos(),
        )
        .await;
        // 16384 + 16384 = 32768 crosses the 32767 threshold, whereas omitting
        // the 6 padding bytes (32762) would not emit WINDOW_UPDATE.
        srv.recv_frame(frames::window_update(0, 16_384 * 2))
            .await;
        srv.recv_frame(frames::reset(1).protocol_error())
            .await;
    };

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();
        let request = build_test_request();
        let resp_fut = client.send_request(request).unwrap();
        let err = conn
            .drive(resp_fut)
            .await
            .expect_err("body");
        assert!(err.err().is_reset());
        assert!(err.err().is_library());
        assert_eq!(err.err().reason(), Some(Reason::PROTOCOL_ERROR));
        drop(client);
        conn.await.expect("client");
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn padded_data_on_forgotten_stream_releases_connection_capacity() {
    support::trace_init!();
    let (io, mut srv) = mock::new();
    let (drop_tx, drop_rx) = tokio::sync::oneshot::channel();

    // Padded frame: 1 byte pad_len + 16378 bytes data + 5 bytes padding.
    // flow_controlled_len = 16384, payload (data only) = 16378.
    let mut padded = vec![0u8; 16_384];
    padded[0] = 5;

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);
        srv.recv_frame(
            frames::headers(1)
                .request("GET", "https", "http2.akamai.com", "/")
                .eos(),
        )
        .await;
        srv.send_frame(frames::headers(1).response(200))
            .await;
        srv.send_frame(frames::data(1, vec![0; 16_384]))
            .await;
        srv.ping_pong([0; 8]).await;
        drop_tx.send(()).unwrap();
        srv.recv_frame(frames::reset(1).cancel())
            .await;
        // Wait for the reset to expire so the stream is forgotten.
        idle_ms(50).await;
        srv.ping_pong([1; 8]).await;
        // Stream 1 has been evicted. Send a padded DATA frame for it.
        srv.send_frame(
            frames::data(1, &padded[..])
                .padded()
                .eos(),
        )
        .await;
        // Released capacity must cover both frames using their full
        // flow_controlled_len (16384 * 2 = 32768).
        srv.recv_frame(frames::window_update(0, 16_384 * 2))
            .await;
        srv.recv_frame(frames::reset(1).stream_closed())
            .await;
    };

    let client_fut = async move {
        let (conn, mut client) = ClientBuilder::new()
            .reset_stream_duration(Duration::from_millis(10))
            .handshake(io)
            .await
            .unwrap();

        let req = async {
            let request = build_test_request();
            let resp = client.send_request(request).unwrap();
            drop_rx.await.unwrap();
            drop(resp);
        };

        let mut conn = Box::pin(async move { conn.await.expect("client") });
        conn.drive(req).await;
        conn.await;
        drop(client);
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn stream_close_by_send_reset_frame_releases_capacity() {
    support::trace_init!();

    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let request = build_test_request();
        let resp = client.send_request(request).unwrap();
        let resp = conn.drive(resp).await;
        assert!(resp.is_err());
    };

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);
        srv.recv_frame(
            frames::headers(1)
                .request("GET", "https", "http2.akamai.com", "/")
                .eos(),
        )
        .await;
        // we're sending the wrong content-length
        srv.send_frame(
            frames::headers(1)
                .response(200)
                .field("content-length", &*(16_384 * 3).to_string()),
        )
        .await;
        srv.send_frame(frames::data(1, vec![0; 16_384]))
            .await;
        srv.send_frame(frames::data(1, vec![0; 16_384]))
            .await;
        srv.send_frame(frames::data(1, vec![0; 10]).eos())
            .await;
        srv.recv_frame(frames::window_update(0, 16_384 * 2))
            .await;
        srv.recv_frame(frames::window_update(1, 32768))
            .await;
        // mismatched content-length is a protocol error
        srv.recv_frame(frames::reset(1).protocol_error())
            .await;
        // but then the capacity should be released automatically
    };
    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn recv_window_update_on_stream_closed_by_data_frame() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let mut request = build_test_request_post("http2.akamai.com");
        request.set_body(BytesMut::from("hello"));

        let resp_fut = client.send_request(request).unwrap();

        // Wait for response
        let response = conn.drive(resp_fut).await.unwrap();
        assert_eq!(response.status(), &StatusCode::OK);

        // Keep response alive until after WINDOW_UPDATE is received
        // Poll connection to receive the WINDOW_UPDATE frame
        poll_once(&mut conn).await.unwrap();

        drop(response);
        drop(client);

        assert!(conn.await.is_ok());
    };

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);

        // Receive request headers
        srv.recv_frame(frames::headers(1).request(
            "POST",
            "https",
            "http2.akamai.com",
            "/",
        ))
        .await;

        srv.send_frame(frames::headers(1).response(200).eos())
            .await;

        srv.recv_frame(frames::data(1, "hello").eos())
            .await;

        // send window update after stream is closed
        srv.send_frame(frames::window_update(1, 5))
            .await;
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn capacity_assigned_in_multi_window_updates() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let mut request = build_test_request_post("http2.akamai.com");
        let mut body =
            BytesMut::zeroed(frame::DEFAULT_INITIAL_WINDOW_SIZE as usize);
        body.extend_from_slice(b"helloworld");
        request.set_body(body);

        let resp_fut = client.send_request(request).unwrap();

        // Wait for response
        let response = conn.drive(resp_fut).await.unwrap();
        assert_eq!(response.status(), &StatusCode::OK);

        // Keep response alive until after WINDOW_UPDATE is received
        // Poll connection to receive the WINDOW_UPDATE frame
        poll_once(&mut conn).await.unwrap();

        drop(response);
        drop(client);

        assert!(conn.await.is_ok());
    };

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);

        // Receive request headers
        srv.recv_frame(frames::headers(1).request(
            "POST",
            "https",
            "http2.akamai.com",
            "/",
        ))
        .await;

        srv.recv_frame(frames::data(1, vec![0u8; 16_384]))
            .await;
        srv.recv_frame(frames::data(1, vec![0u8; 16_384]))
            .await;
        srv.recv_frame(frames::data(1, vec![0u8; 16_384]))
            .await;
        srv.recv_frame(frames::data(1, vec![0u8; 16_383]))
            .await;

        // Increase the connection window
        srv.send_frame(frames::window_update(0, 10))
            .await;
        // Incrementally increase the stream window
        srv.send_frame(frames::window_update(1, 4))
            .await;

        srv.send_frame(frames::window_update(1, 1))
            .await;
        // Receive first chunk
        srv.recv_frame(frames::data(1, "hello"))
            .await;
        srv.send_frame(frames::window_update(1, 5))
            .await;
        // Receive second chunk
        srv.recv_frame(frames::data(1, "world").eos())
            .await;

        srv.send_frame(frames::headers(1).response(200).eos())
            .await;
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn connection_notified_on_released_capacity() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let request = build_test_request();
        let resp_fut1 = client.send_request(request).unwrap();

        let request = build_test_request();
        let resp_fut2 = client.send_request(request).unwrap();

        let resp1 = conn.drive(resp_fut1).await.unwrap();
        assert_eq!(resp1.status(), &StatusCode::OK);

        let resp2 = conn.drive(resp_fut2).await.unwrap();
        assert_eq!(resp2.status(), &StatusCode::OK);

        assert_eq!(
            resp1.body_as_ref(),
            Some(BytesMut::zeroed(16_384)).as_ref()
        );
        assert_eq!(
            resp2.body_as_ref(),
            Some(BytesMut::zeroed(16_384)).as_ref()
        );

        drop(resp1);
        drop(resp2);

        poll_once(&mut conn).await.unwrap();

        drop(client);
        conn.await.unwrap();
    };

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);

        // Receive request headers
        srv.recv_frame(
            frames::headers(1)
                .request("GET", "https", "http2.akamai.com", "/")
                .eos(),
        )
        .await;

        srv.recv_frame(
            frames::headers(3)
                .request("GET", "https", "http2.akamai.com", "/")
                .eos(),
        )
        .await;

        // Send the first response
        srv.send_frame(frames::headers(1).response(200))
            .await;
        // Send the second response
        srv.send_frame(frames::headers(3).response(200))
            .await;

        // Fill the connection window
        srv.send_frame(frames::data(1, vec![0u8; 16_384]).eos())
            .await;
        idle_ms(100).await;
        srv.send_frame(frames::data(3, vec![0u8; 16_384]).eos())
            .await;

        // The window update is sent
        srv.recv_frame(frames::window_update(0, 32768))
            .await;
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn recv_settings_removes_available_capacity() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let mut request = build_test_request_post("http2.akamai.com");
        request.set_body(BytesMut::from("hello world"));

        let resp_fut = client.send_request(request).unwrap();

        let response = conn.drive(resp_fut).await.unwrap();
        assert_eq!(response.status(), &StatusCode::NO_CONTENT);

        conn.await.unwrap();
    };

    let srv_fut = async move {
        let mut settings = frame::Settings::default();
        // Streams start with 0 capacity
        settings.set_initial_window_size(Some(0));

        let settings = srv
            .assert_client_handshake_with_settings(settings)
            .await;
        assert_default_settings!(settings);

        srv.recv_frame(frames::headers(1).request(
            "POST",
            "https",
            "http2.akamai.com",
            "/",
        ))
        .await;

        // send window update
        srv.send_frame(frames::window_update(0, 11))
            .await;
        srv.send_frame(frames::window_update(1, 11))
            .await;

        // recv data
        srv.recv_frame(frames::data(1, "hello world").eos())
            .await;

        srv.send_frame(frames::headers(1).response(204).eos())
            .await;
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn recv_settings_keeps_assigned_capacity() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let (sent_settings_tx, sent_settings_rx) = oneshot::channel();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let mut request = build_test_request_post("http2.akamai.com");
        request.set_body(BytesMut::from("hello world"));

        let resp_fut = client.send_request(request).unwrap();

        // Poll once to send HEADERS
        poll_once(&mut conn).await.unwrap();

        // Wait for server to send SETTINGS
        sent_settings_rx.await.unwrap();

        // Poll to receive SETTINGS and send ACK
        poll_once(&mut conn).await.unwrap();

        let response = conn.drive(resp_fut).await.unwrap();
        assert_eq!(response.status(), &StatusCode::NO_CONTENT);
        conn.await.unwrap();
    };

    let srv_fut = async move {
        let mut initial_settings = frame::Settings::default();
        // intitial window size is set to 0
        initial_settings.set_initial_window_size(Some(0));

        let settings = srv
            .assert_client_handshake_with_settings(initial_settings)
            .await;
        assert_default_settings!(settings);

        // Receive request headers (no DATA yet, window is 0)
        srv.recv_frame(frames::headers(1).request(
            "POST",
            "https",
            "http2.akamai.com",
            "/",
        ))
        .await;

        // Send SETTINGS increasing window to 64 bytes (from 0)
        srv.send_frame(frames::settings().initial_window_size(64))
            .await;
        sent_settings_tx.send(()).unwrap();
        srv.recv_frame(frames::settings_ack())
            .await;

        srv.recv_frame(frames::data(1, "hello world").eos())
            .await;

        srv.send_frame(frames::headers(1).response(204).eos())
            .await;
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn recv_no_init_window_then_receive_some_init_window() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        // Create request with 11 byte body
        let mut request = build_test_request_post("http2.akamai.com");
        request.set_body(BytesMut::from("hello world"));

        let resp_fut = client.send_request(request).unwrap();

        // Poll to send HEADERS (no DATA yet, window is 0)
        poll_once(&mut conn).await.unwrap();
        // Poll to receive SETTINGS(10) and send 10 bytes
        poll_once(&mut conn).await.unwrap();

        // Poll to receive SETTINGS(11) and send last 1 byte
        poll_once(&mut conn).await.unwrap();

        // Drive to completion
        let response = conn.drive(resp_fut).await.unwrap();
        assert_eq!(response.status(), &StatusCode::NO_CONTENT);

        conn.await.unwrap();
    };

    let srv_fut = async move {
        // Start with 0 window
        let mut initial_settings = frame::Settings::default();
        initial_settings.set_initial_window_size(Some(0));

        let settings = srv
            .assert_client_handshake_with_settings(initial_settings)
            .await;
        assert_default_settings!(settings);

        // Receive HEADERS (no DATA yet)
        srv.recv_frame(frames::headers(1).request(
            "POST",
            "https",
            "http2.akamai.com",
            "/",
        ))
        .await;

        // Increase window to 10 bytes
        srv.send_frame(frames::settings().initial_window_size(10))
            .await;
        srv.recv_frame(frames::settings_ack())
            .await;

        // Client sends 10 bytes
        srv.recv_frame(frames::data(1, "hello worl"))
            .await;

        // Increase window to 11 bytes
        srv.send_frame(frames::settings().initial_window_size(11))
            .await;
        srv.recv_frame(frames::settings_ack())
            .await;

        // Client sends last byte
        srv.recv_frame(frames::data(1, "d").eos())
            .await;

        srv.send_frame(frames::headers(1).response(204).eos())
            .await;
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn recv_settings_increase_window_size_after_using_some() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let size = 16_384 * 4; // 65,536 bytes

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let mut request = build_test_request_post("http2.akamai.com");
        request.set_body(BytesMut::zeroed(size));
        let resp_fut = client.send_request(request).unwrap();
        let response = conn.drive(resp_fut).await.unwrap();
        assert_eq!(response.status(), &StatusCode::OK);
        conn.await.unwrap();
    };

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);

        srv.recv_frame(frames::headers(1).request(
            "POST",
            "https",
            "http2.akamai.com",
            "/",
        ))
        .await;

        // Receive data 65,535
        srv.recv_frame(frames::data(1, vec![0u8; 16_384]))
            .await;
        srv.recv_frame(frames::data(1, vec![0u8; 16_384]))
            .await;
        srv.recv_frame(frames::data(1, vec![0u8; 16_384]))
            .await;
        srv.recv_frame(frames::data(1, vec![0u8; 16_383]))
            .await;

        // Send SETTINGS to increase window
        srv.send_frame(frames::settings().initial_window_size(size as u32))
            .await;
        srv.recv_frame(frames::settings_ack())
            .await;

        // Grant connection capacity
        srv.send_frame(frames::window_update(0, 1))
            .await;

        // Client should send last byte without panicking
        srv.recv_frame(frames::data(1, vec![0u8; 1]).eos())
            .await;

        srv.send_frame(frames::headers(1).response(200).eos())
            .await;
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn reset_stream_waiting_for_capacity() {
    // Tests that receiving a reset on a stream that has some available
    // connection-level window reassigns that window to another stream.
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let mut request1 = build_test_request_post("example.com");
        request1.set_body(BytesMut::zeroed(65_535));
        let resp_fut1 = client.send_request(request1).unwrap();

        let mut request2 = build_test_request_post("example.com");
        request2.set_body(BytesMut::zeroed(1));
        let resp_fut2 = client.send_request(request2).unwrap();

        let mut request3 = build_test_request_post("example.com");
        request3.set_body(BytesMut::zeroed(1));
        let resp_fut3 = client.send_request(request3).unwrap();

        // Drive connection and all requests
        let (_, r1, r2, r3) = join4(
            async { conn.await.expect("conn") },
            async { resp_fut1.await.expect("req1") },
            resp_fut2,
            async { resp_fut3.await.expect("req3") },
        )
        .await;

        assert_eq!(r1.status(), &StatusCode::OK);
        assert_eq!(r3.status(), &StatusCode::OK);
        assert!(r2.is_err());
    };

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);

        // Receive headers for all 3 streams
        srv.recv_frame(frames::headers(1).request(
            "POST",
            "https",
            "example.com",
            "/",
        ))
        .await;
        srv.recv_frame(frames::headers(3).request(
            "POST",
            "https",
            "example.com",
            "/",
        ))
        .await;
        srv.recv_frame(frames::headers(5).request(
            "POST",
            "https",
            "example.com",
            "/",
        ))
        .await;

        // Receive all data from stream 1 (exhausts 65535 byte connection window)
        srv.recv_frame(frames::data(1, vec![0u8; 16_384]))
            .await;
        srv.recv_frame(frames::data(1, vec![0u8; 16_384]))
            .await;
        srv.recv_frame(frames::data(1, vec![0u8; 16_384]))
            .await;
        srv.recv_frame(frames::data(1, vec![0u8; 16_383]).eos())
            .await;

        // Send response to stream 1
        srv.send_frame(frames::headers(1).response(200).eos())
            .await;

        // Assign 1 byte of connection window (initially for stream 3)
        srv.send_frame(frames::window_update(0, 1))
            .await;

        // But then reset stream 3
        srv.send_frame(frames::reset(3).cancel())
            .await;

        // Stream 5 should use that window instead
        srv.recv_frame(frames::data(5, vec![0u8; 1]).eos())
            .await;

        // Send response to stream 5
        srv.send_frame(frames::headers(5).response(200).eos())
            .await;
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn data_padding() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let mut body = Vec::new();
    body.push(5); // pad length
    body.extend_from_slice(&[b'z'; 100][..]); // actual data
    body.extend_from_slice(&[b'0'; 5][..]); // padding

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);

        srv.recv_frame(
            frames::headers(1)
                .request("GET", "https", "http2.akamai.com", "/")
                .eos(),
        )
        .await;

        srv.send_frame(
            frames::headers(1)
                .response(200)
                .field("content-length", "100"),
        )
        .await;

        srv.send_frame(frames::data(1, body).padded().eos())
            .await;
    };

    let client_fut = async move {
        let (conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .expect("handshake");

        let request = build_test_request();
        let resp_fut = client.send_request(request).unwrap();

        join(async move { conn.await.expect("client") }, async move {
            let resp = resp_fut.await.expect("response");
            assert_eq!(resp.status(), &StatusCode::OK);

            let body = resp.body_as_ref().unwrap();

            // Verify padding was stripped - body should be exactly 100 bytes
            assert_eq!(body.len(), 100);
            // Verify it's all 'z' characters (no padding '0' bytes)
            assert!(body.iter().all(|&b| b == b'z'));
        })
        .await;
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn window_size_does_not_underflow() {
    support::trace_init!();
    let (io, mut client) = mock::new();

    let client_fut = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);

        // invalid HEADERS frame (missing mandatory fields).
        client
            .send_bytes(&[0, 0, 0, 1, 5, 0, 0, 0, 1])
            .await;

        // Send multiple SETTINGS with wildly varying window sizes
        client
            .send_frame(frames::settings().initial_window_size(1329018135))
            .await;

        client
            .send_frame(frames::settings().initial_window_size(3809661))
            .await;

        client
            .send_frame(frames::settings().initial_window_size(1467177332))
            .await;

        client
            .send_frame(frames::settings().initial_window_size(3844989))
            .await;
    };

    let srv_fut = async move {
        let mut srv = ServerBuilder::new()
            .handshake(io)
            .await
            .expect("handshake");

        poll_fn(move |cx| srv.poll_closed(cx))
            .await
            .unwrap();
    };

    join(client_fut, srv_fut).await;
}

#[tokio::test]
async fn too_many_window_update_resets_causes_go_away() {
    support::trace_init!();
    let (io, mut client) = mock::new();

    let client_fut = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);

        // Send 10 streams with invalid window updates
        for s in (1..21).step_by(2) {
            client
                .send_frame(
                    frames::headers(s)
                        .request("GET", "https", "example.com", "/")
                        .eos(),
                )
                .await;

            // Send invalid WINDOW_UPDATE that will cause flow control error
            client
                .send_frame(frames::window_update(s, u32::MAX - 2))
                .await;

            // Expect server to reset this stream
            client
                .recv_frame(frames::reset(s).flow_control())
                .await;
        }

        // 11th stream - should trigger GOAWAY
        client
            .send_frame(
                frames::headers(21)
                    .request("GET", "https", "example.com", "/")
                    .eos(),
            )
            .await;

        client
            .send_frame(frames::window_update(21, u32::MAX - 2))
            .await;

        // Expect GOAWAY instead of reset
        client
            .recv_frame(
                frames::go_away(21)
                    .calm()
                    .data("too_many_internal_resets"),
            )
            .await;
    };

    let srv_fut = async move {
        let mut srv = ServerBuilder::new()
            .max_local_error_reset_streams(Some(10))
            .handshake(io)
            .await
            .expect("handshake");

        // Process the first 10 streams that get reset
        for _ in (1..21).step_by(2) {
            let result = srv.accept().await;
            assert!(result.is_some()); // Stream accepted but will be reset
        }

        // 11th stream should cause connection-level GOAWAY
        let err = poll_fn(move |cx| srv.poll_closed(cx)).await;
        assert!(err.is_err());

        let err = err.unwrap_err();
        assert!(err.is_go_away());
        assert!(err.is_library());
        assert_eq!(err.reason(), Some(Reason::ENHANCE_YOUR_CALM));
    };

    join(client_fut, srv_fut).await;
}

#[tokio::test]
async fn capacity_not_assigned_to_unopened_streams() {
    support::trace_init!();

    let (io, mut srv) = mock::new();

    let srv_fut = async move {
        let mut settings = frame::Settings::default();
        settings.set_max_concurrent_streams(Some(1));
        settings.set_initial_window_size(Some(5));
        let settings = srv
            .assert_client_handshake_with_settings(settings)
            .await;
        assert_default_settings!(settings);

        srv.recv_frame(frames::headers(1).request(
            "POST",
            "https",
            "www.example.com",
            "/",
        ))
        .await;
        srv.recv_frame(frames::data(1, "hello"))
            .await;

        // Stream 3 is still pending_open. Its HEADERS have not been sent,
        // so it is idle from the peer's perspective and must not receive a
        // stream-level WINDOW_UPDATE yet.
        srv.send_frame(frames::window_update(1, 5))
            .await;
        srv.recv_frame(frames::data(1, "world").eos())
            .await;
        srv.send_frame(frames::headers(1).response(200).eos())
            .await;

        srv.recv_frame(frames::headers(3).request(
            "POST",
            "https",
            "www.example.com",
            "/",
        ))
        .await;
        // Stream 3 is open now. Its initial stream window is 5 bytes, so
        // grant the remaining 10 bytes after the first DATA frame.
        srv.recv_frame(frames::data(3, vec![0u8; 5]))
            .await;
        srv.send_frame(frames::window_update(3, 10))
            .await;
        srv.recv_frame(frames::data(3, vec![0u8; 10]))
            .await;
        srv.send_frame(frames::window_update(0, 10))
            .await;
        srv.send_frame(frames::window_update(
            3,
            frame::DEFAULT_INITIAL_WINDOW_SIZE - 15,
        ))
        .await;
        srv.recv_frame(frames::data(3, vec![0u8; 16_384]))
            .await;
        srv.recv_frame(frames::data(3, vec![0u8; 16_384]))
            .await;
        srv.recv_frame(frames::data(3, vec![0u8; 16_384]))
            .await;
        srv.recv_frame(frames::data(3, vec![0u8; 16_368]).eos())
            .await;
        srv.send_frame(frames::headers(3).response(200).eos())
            .await;
    };

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let mut req1 = build_test_request_post("www.example.com");
        req1.set_body(BytesMut::from("helloworld"));
        let mut req2 = build_test_request_post("www.example.com");
        req2.set_body(BytesMut::zeroed(
            frame::DEFAULT_INITIAL_WINDOW_SIZE as usize,
        ));

        let resp1_fut = client.send_request(req1).unwrap();
        let resp2_fut = client.send_request(req2).unwrap();

        let resp1 = conn.drive(resp1_fut).await.unwrap();
        assert_eq!(resp1.status(), &StatusCode::OK);

        let resp2 = conn.drive(resp2_fut).await.unwrap();
        assert_eq!(resp2.status(), &StatusCode::OK);

        drop(client);
        conn.await.unwrap();
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn new_initial_window_size_capacity_not_assigned_to_unopened_streams() {
    support::trace_init!();

    let (io, mut srv) = mock::new();

    let srv_fut = async move {
        let mut settings = frame::Settings::default();
        settings.set_max_concurrent_streams(Some(1));
        settings.set_initial_window_size(Some(5));
        let settings = srv
            .assert_client_handshake_with_settings(settings)
            .await;
        assert_default_settings!(settings);

        srv.recv_frame(frames::headers(1).request(
            "POST",
            "https",
            "www.example.com",
            "/",
        ))
        .await;
        srv.recv_frame(frames::data(1, "hello"))
            .await;
        srv.send_frame(
            frames::settings()
                .initial_window_size(frame::DEFAULT_INITIAL_WINDOW_SIZE),
        )
        .await;
        srv.recv_frame(frames::settings_ack())
            .await;
        srv.recv_frame(frames::data(1, "world").eos())
            .await;
        srv.send_frame(frames::headers(1).response(200).eos())
            .await;

        srv.recv_frame(frames::headers(3).request(
            "POST",
            "https",
            "www.example.com",
            "/",
        ))
        .await;
        srv.recv_frame(frames::data(3, vec![0u8; 16_384]))
            .await;
        srv.recv_frame(frames::data(3, vec![0u8; 16_384]))
            .await;
        srv.recv_frame(frames::data(3, vec![0u8; 16_384]))
            .await;
        srv.recv_frame(frames::data(3, vec![0u8; 16_373]))
            .await;
        srv.send_frame(frames::window_update(0, 10))
            .await;
        srv.recv_frame(frames::data(3, vec![0u8; 10]).eos())
            .await;
        srv.send_frame(frames::headers(3).response(200).eos())
            .await;
    };

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let mut req1 = build_test_request_post("www.example.com");
        req1.set_body(BytesMut::from("helloworld"));
        let mut req2 = build_test_request_post("www.example.com");
        req2.set_body(BytesMut::zeroed(
            frame::DEFAULT_INITIAL_WINDOW_SIZE as usize,
        ));

        let resp1_fut = client.send_request(req1).unwrap();
        let resp2_fut = client.send_request(req2).unwrap();

        let resp1 = conn.drive(resp1_fut).await.unwrap();
        assert_eq!(resp1.status(), &StatusCode::OK);

        let resp2 = conn.drive(resp2_fut).await.unwrap();
        assert_eq!(resp2.status(), &StatusCode::OK);

        drop(client);
        conn.await.unwrap();
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn cancel_stream_waiting_for_capacity_does_not_leak() {
    support::trace_init!();
    let (io, mut srv) = mock::new();
    let (cancelled_tx, cancelled_rx) = tokio::sync::oneshot::channel();

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);

        srv.recv_frame(frames::headers(1).request(
            "POST",
            "https",
            "example.com",
            "/",
        ))
        .await;
        srv.recv_frame(frames::headers(3).request(
            "POST",
            "https",
            "example.com",
            "/",
        ))
        .await;
        srv.recv_frame(frames::data(1, vec![0u8; 16_384]))
            .await;
        srv.recv_frame(frames::data(1, vec![0u8; 16_384]))
            .await;
        srv.recv_frame(frames::data(1, vec![0u8; 16_384]))
            .await;
        srv.recv_frame(frames::data(1, vec![0u8; 16_383]).eos())
            .await;
        srv.send_frame(frames::headers(1).response(200).eos())
            .await;

        cancelled_rx.await.unwrap();
        srv.send_frame(frames::window_update(0, 65_535))
            .await;

        let mut reset3_seen = false;
        let mut data5_bytes = 0;
        let mut data5_eos = false;
        while !(reset3_seen && data5_eos) {
            match srv.next().await.unwrap().unwrap() {
                two_plz::frame::Frame::Reset(r) => {
                    assert_eq!(r.stream_id(), 3);
                    assert_eq!(r.reason(), Reason::CANCEL);
                    reset3_seen = true;
                }
                two_plz::frame::Frame::Headers(h) => {
                    assert_eq!(h.stream_id(), 5);
                }
                two_plz::frame::Frame::Data(d) => {
                    assert_eq!(d.stream_id(), 5);
                    data5_bytes += d.payload().len();
                    if d.is_end_stream() {
                        data5_eos = true;
                    }
                }
                other => panic!("unexpected frame: {:?}", other),
            }
        }
        assert_eq!(data5_bytes, 65_535);
        srv.send_frame(frames::headers(5).response(200).eos())
            .await;
    };

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let mut req1 = build_test_request_post("example.com");
        req1.set_body(BytesMut::zeroed(65_535));
        let resp1_fut = client.send_request(req1).unwrap();

        let mut req3 = build_test_request_post("example.com");
        req3.set_body(BytesMut::zeroed(10));
        let resp3_fut = client.send_request(req3).unwrap();

        let resp1 = conn.drive(resp1_fut).await.unwrap();
        assert_eq!(resp1.status(), &StatusCode::OK);

        drop(resp3_fut);
        cancelled_tx.send(()).unwrap();

        let mut req5 = build_test_request_post("example.com");
        req5.set_body(BytesMut::zeroed(65_535));
        let resp5_fut = client.send_request(req5).unwrap();

        let resp5 = conn.drive(resp5_fut).await.unwrap();
        assert_eq!(resp5.status(), &StatusCode::OK);

        drop(client);
        conn.await.unwrap();
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn goaway_ignores_data_but_returns_connection_capacity() {
    support::trace_init!();

    for padded in [false, true] {
        let (io, mut client) = mock::new();

        // Test both with and without padding
        let data = if padded {
            let mut frame = vec![0u8; 16_384];
            frame[0] = 5; // 5 bytes of padding
            frame
        } else {
            vec![0u8; 16_384]
        };

        let client = async move {
            let _ = client.assert_server_handshake().await;

            client
                .send_frame(
                    frames::headers(1)
                        .request("GET", "https", "example.com", "/")
                        .eos(),
                )
                .await;

            // Receive GOAWAY(MAX) + PING from graceful shutdown.
            client
                .recv_frame(frames::go_away(2147483647))
                .await;
            client
                .recv_frame(frames::ping(frame::Ping::SHUTDOWN))
                .await;

            client
                .recv_frame(frames::headers(1).response(200).eos())
                .await;

            // Stream 3 arrives "in flight" before client processes GOAWAY.
            client
                .send_frame(frames::headers(3).request(
                    "POST",
                    "https",
                    "example.com",
                    "/",
                ))
                .await;

            // Complete the graceful shutdown handshake.
            client
                .send_frame(frames::ping(frame::Ping::SHUTDOWN).pong())
                .await;

            // Final GOAWAY(3): streams 1 and 3 are accepted; above rejected.
            client
                .recv_frame(frames::go_away(3))
                .await;

            // Stream 5 > last_stream_id=3; DATA is ignored,
            // but connection window must still be replenished.
            client
                .send_frame(frames::headers(5).request(
                    "POST",
                    "https",
                    "example.com",
                    "/",
                ))
                .await;
            client
                .send_frame(if padded {
                    frames::data(5, &data[..]).padded()
                } else {
                    frames::data(5, &data[..])
                })
                .await;
            client
                .send_frame(if padded {
                    frames::data(5, &data[..]).padded()
                } else {
                    frames::data(5, &data[..])
                })
                .await;

            client
                .recv_frame(frames::window_update(0, 16_384 * 2))
                .await;

            client
                .send_frame(frames::data(3, "").eos())
                .await;

            client
                .recv_frame(frames::headers(3).response(200).eos())
                .await;

            client.recv_eof().await;
        };

        let srv = async move {
            let mut srv = ServerBuilder::new()
                .handshake(io)
                .await
                .unwrap();

            let (_req, mut stream) = srv.accept().await.unwrap().unwrap();
            srv.graceful_shutdown();
            stream
                .send_response(build_test_response())
                .unwrap();

            let (req, mut stream) = srv.accept().await.unwrap().unwrap();
            assert!(
                req.body_as_ref()
                    .is_none_or(|b| b.is_empty())
            );
            stream
                .send_response(build_test_response())
                .unwrap();

            assert!(srv.accept().await.is_none(), "unexpected stream");
        };

        join(client, srv).await;
    }
}

#[tokio::test]
async fn scheduled_reset_with_buffered_data_sends_rst() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let srv_fut = async move {
        let settings = srv
            .assert_client_handshake_with_settings(
                frames::settings().initial_window_size(0),
            )
            .await;
        assert_default_settings!(settings);

        srv.recv_frame(frames::headers(1).request(
            "POST",
            "https",
            "example.com",
            "/",
        ))
        .await;
        srv.send_frame(frames::headers(1).response(200).eos())
            .await;

        tokio::time::timeout(
            Duration::from_secs(5),
            srv.recv_frame(frames::reset(1).cancel()),
        )
        .await
        .expect("RST_STREAM not received within 5s");
    };

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();
        let mut req = build_test_request_post("example.com");
        req.set_body(BytesMut::zeroed(10));
        let resp_fut = client.send_request(req).unwrap();
        let resp = conn.drive(resp_fut).await.unwrap();
        assert_eq!(resp.status(), &StatusCode::OK);
        drop(resp);
        conn.await.unwrap();
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn scheduled_reset_with_excess_buffered_data_is_cleaned_up() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let srv_fut = async move {
        let _ = srv.assert_client_handshake().await;
        srv.recv_frame(frames::headers(1).request(
            "POST",
            "https",
            "example.com",
            "/",
        ))
        .await;
        srv.recv_frame(frames::data(1, vec![0; 16_384]))
            .await;
        srv.recv_frame(frames::data(1, vec![0; 16_384]))
            .await;
        srv.recv_frame(frames::data(1, vec![0; 16_384]))
            .await;
        srv.recv_frame(frames::data(1, vec![0; 16_383]))
            .await;
        srv.send_frame(frames::window_update(0, 65_535))
            .await;
        srv.send_frame(frames::headers(1).response(200).eos())
            .await;
        srv.recv_frame(frames::reset(1).cancel())
            .await;
    };

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();
        let mut req = build_test_request_post("example.com");
        req.set_body(BytesMut::zeroed(65_535 + 1_000));
        let resp_fut = client.send_request(req).unwrap();
        let resp = conn.drive(resp_fut).await.unwrap();
        assert_eq!(resp.status(), &StatusCode::OK);
        drop(resp);
        drop(client);
        tokio::time::timeout(Duration::from_secs(5), conn)
            .await
            .expect("connection did not shut down within 5s")
            .unwrap();
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn window_updates_include_max_padded_length() {
    support::trace_init!();

    const PAD_LEN: usize = 255;
    const PAYLOAD_LEN: usize = 16_384 - (PAD_LEN + 1);
    let mut payload = Vec::with_capacity(PAYLOAD_LEN + PAD_LEN + 1);
    payload.push(PAD_LEN as u8);
    payload.extend_from_slice(&[b'z'; PAYLOAD_LEN][..]);
    payload.extend_from_slice(&[b'0'; PAD_LEN][..]);

    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let request = build_test_request();
        let resp_fut = client.send_request(request).unwrap();

        join(async move { conn.await.expect("client") }, async move {
            let resp = resp_fut.await.expect("response");
            assert_eq!(resp.status(), &StatusCode::OK);
            let body = resp.body_as_ref().unwrap();
            assert_eq!(body.len(), PAYLOAD_LEN * 4);
            assert!(body.iter().all(|&b| b == b'z'));
        })
        .await;
    };

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);
        srv.recv_frame(
            frames::headers(1)
                .request("GET", "https", "http2.akamai.com", "/")
                .eos(),
        )
        .await;
        srv.send_frame(frames::headers(1).response(200))
            .await;
        srv.send_frame(frames::data(1, &payload[..]).padded())
            .await;
        srv.send_frame(frames::data(1, &payload[..]).padded())
            .await;
        // 2 * (16_128 + 255 + 1) = 32_768 >= 32_767
        srv.recv_frame(frames::window_update(0, 32_768))
            .await;
        srv.recv_frame(frames::window_update(1, 32_768))
            .await;
        srv.send_frame(frames::data(1, &payload[..]).padded())
            .await;
        srv.send_frame(
            frames::data(1, &payload[..])
                .padded()
                .eos(),
        )
        .await;
        srv.recv_frame(frames::window_update(0, 32_768))
            .await;
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn send_enqueued_during_unlocked_flush_wakes_connection() {
    support::trace_init!();
    let (io, mut srv) = mock::new();
    let interleave = FlushInterleave::new();
    let io = FlushInterleaveIo {
        inner: io,
        interleave: interleave.clone(),
    };
    let (headers_received_tx, headers_received_rx) = oneshot::channel();

    let h2 = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();
        let setup_req = Request::builder()
            .method(Method::GET)
            .uri(build_test_uri())
            .build();
        let setup_resp = client.send_request(setup_req).unwrap();

        // Ensure the connection has finished flushing stream 1's HEADERS and
        // parked its task waker before the first DATA request consumes it.
        conn.drive(headers_received_rx)
            .await
            .unwrap();

        interleave.arm();
        let mut first_req = build_test_request_post("http2.akamai.com");
        first_req.set_body(BytesMut::from(LOST_WAKE_FIRST_DATA));
        let first_resp = client.send_request(first_req).unwrap();

        let mut producer_client = client.clone();
        let producer_interleave = interleave.clone();
        let producer = thread::spawn(move || {
            producer_interleave.wait_for_flush();
            let mut second_req = build_test_request_post("http2.akamai.com");
            second_req.set_body(BytesMut::from(LOST_WAKE_SECOND_DATA));
            let second_resp = producer_client.send_request(second_req);
            producer_interleave.resume_flush();
            second_resp.unwrap()
        });

        let first_resp = {
            // Suppress unrelated/spurious connection polls so only a wake
            // registered during the critical flush interval can make progress.
            let mut woken_conn = (&mut conn).wakened();
            tokio::time::timeout(
                Duration::from_secs(5),
                woken_conn.drive(first_resp),
            )
            .await
            .expect("connection was not woken for request queued during flush")
            .unwrap()
        };
        assert_eq!(first_resp.status(), &StatusCode::NO_CONTENT);

        let second_resp = producer.join().unwrap();
        let second_resp = conn.drive(second_resp).await.unwrap();
        assert_eq!(second_resp.status(), &StatusCode::NO_CONTENT);

        let setup_resp = conn.drive(setup_resp).await.unwrap();
        assert_eq!(setup_resp.status(), &StatusCode::NO_CONTENT);

        drop(client);
        conn.await.unwrap();
    };

    let srv = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);
        srv.recv_frame(
            frames::headers(1)
                .request("GET", "https", "http2.akamai.com", "/")
                .eos(),
        )
        .await;
        headers_received_tx.send(()).unwrap();
        srv.recv_frame(frames::headers(3).request(
            "POST",
            "https",
            "http2.akamai.com",
            "/",
        ))
        .await;
        srv.recv_frame(frames::data(3, LOST_WAKE_FIRST_DATA).eos())
            .await;
        srv.recv_frame(frames::headers(5).request(
            "POST",
            "https",
            "http2.akamai.com",
            "/",
        ))
        .await;
        srv.recv_frame(frames::data(5, LOST_WAKE_SECOND_DATA).eos())
            .await;
        srv.send_frame(frames::headers(3).response(204).eos())
            .await;
        srv.send_frame(frames::headers(5).response(204).eos())
            .await;
        srv.send_frame(frames::headers(1).response(204).eos())
            .await;
    };

    join(srv, h2).await;
}
