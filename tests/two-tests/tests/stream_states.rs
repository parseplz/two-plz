use support::{prelude::*, util::yield_once};
use tokio::sync::{mpsc, oneshot};

// Skipped
// recv_next_stream_id_updated_by_malformed_headers

#[tokio::test]
async fn send_recv_headers_only() {
    support::trace_init!();

    let mock = mock_io::Builder::new()
        .handshake()
        // Write GET /
        .write(&[
            0, 0, 0x10, 1, 5, 0, 0, 0, 1, 0x82, 0x87, 0x41, 0x8B, 0x9D, 0x29,
            0xAC, 0x4B, 0x8F, 0xA8, 0xE9, 0x19, 0x97, 0x21, 0xE9, 0x84,
        ])
        // Read response
        .read(&[0, 0, 1, 1, 5, 0, 0, 0, 1, 0x89])
        .build();

    let (mut conn, mut client) = ClientBuilder::new()
        .handshake(mock)
        .await
        .unwrap();

    // Send the request
    let request = build_test_request();

    tracing::info!("sending request");
    let response = client.send_request(request).unwrap();
    let resp = conn.run(response).await.unwrap();
    assert_eq!(resp.status(), &StatusCode::NO_CONTENT);
    conn.await.unwrap();
}

#[tokio::test]
async fn send_recv_data() {
    support::trace_init!();

    let mock = mock_io::Builder::new()
        .handshake()
        .write(&[
            // POST /
            0, 0, 16, 1, 4, 0, 0, 0, 1, 131, 135, 65, 139, 157, 41, 172, 75,
            143, 168, 233, 25, 151, 33, 233, 132,
        ])
        .write(&[
            // DATA
            0, 0, 5, 0, 1, 0, 0, 0, 1, 104, 101, 108, 108, 111,
        ])
        // Read response
        .read(&[
            // HEADERS
            0, 0, 1, 1, 4, 0, 0, 0, 1, 136, // DATA
            0, 0, 5, 0, 1, 0, 0, 0, 1, 119, 111, 114, 108, 100,
        ])
        .build();

    let (mut conn, mut client) = ClientBuilder::new()
        .handshake(mock)
        .await
        .unwrap();

    let request = build_test_request_post("http2.akamai.com");
    let response = client.send_request(request).unwrap();

    let resp = conn.run(response).await.unwrap();
    assert_eq!(resp.status(), &StatusCode::OK);
    assert_eq!(resp.body_as_ref().unwrap(), "world");
    conn.await.unwrap();
}

#[tokio::test]
async fn send_headers_recv_data_single_frame() {
    support::trace_init!();

    let mock = mock_io::Builder::new()
        .handshake()
        // Write GET /
        .write(&[
            0, 0, 16, 1, 5, 0, 0, 0, 1, 130, 135, 65, 139, 157, 41, 172, 75,
            143, 168, 233, 25, 151, 33, 233, 132,
        ])
        // Read response
        .read(&[
            0, 0, 1, 1, 4, 0, 0, 0, 1, 136, 0, 0, 5, 0, 0, 0, 0, 0, 1, 104,
            101, 108, 108, 111, 0, 0, 5, 0, 1, 0, 0, 0, 1, 119, 111, 114, 108,
            100,
        ])
        .build();

    let (mut conn, mut client) = ClientBuilder::new()
        .handshake(mock)
        .await
        .unwrap();

    let request = build_test_request();
    let response = client.send_request(request).unwrap();
    let resp = conn.run(response).await.unwrap();
    assert_eq!(resp.status(), &StatusCode::OK);
    assert_eq!(resp.body_as_ref().unwrap(), "helloworld");
    conn.await.unwrap();
}

#[tokio::test]
async fn closed_streams_are_released() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        // send request
        let request = build_test_request();
        let response = client.send_request(request).unwrap();
        // there is one active stream
        assert_eq!(1, client.num_active_streams());
        let resp = conn.drive(response).await.unwrap();
        assert_eq!(resp.status(), &StatusCode::NO_CONTENT);
        // There are no active streams
        assert_eq!(0, client.num_active_streams());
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
        srv.send_frame(frames::headers(1).response(204).eos())
            .await;
    };
    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn reset_streams_dont_grow_memory_continuously() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    const N: u32 = 50;
    const MAX: usize = 20;

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);

        for n in (1..(N * 2)).step_by(2) {
            client
                .send_frame(
                    frames::headers(n)
                        .request("GET", "https", "a.b", "/")
                        .eos(),
                )
                .await;
            client
                .send_frame(frames::reset(n).protocol_error())
                .await;
        }

        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            client.recv_frame(
                frames::go_away((MAX * 2 + 1) as u32)
                    .data("too_many_resets")
                    .calm(),
            ),
        )
        .await
        .expect("client goaway");
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .max_pending_accept_reset_streams(MAX)
            .handshake(mock)
            .await
            .unwrap();
        poll_fn(|cx| s.poll_closed(cx))
            .await
            .expect_err("server should error");
        // specifically, not 50;
        assert_eq!(21, s.num_wired_streams());
    };

    join(client, srv).await;
}

#[tokio::test]
async fn go_away_with_pending_accepting() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let (sent_go_away_tx, sent_go_away_rx) = oneshot::channel();
    let (recv_go_away_tx, recv_go_away_rx) = oneshot::channel();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);

        client
            .send_frame(
                frames::headers(1)
                    .request("GET", "https", "baguette", "/")
                    .eos(),
            )
            .await;

        client
            .send_frame(
                frames::headers(3)
                    .request("GET", "https", "campag", "/")
                    .eos(),
            )
            .await;
        client
            .send_frame(frames::go_away(1).protocol_error())
            .await;
        sent_go_away_tx.send(()).unwrap();
        recv_go_away_rx.await.unwrap();
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .max_pending_accept_reset_streams(1)
            .handshake(mock)
            .await
            .unwrap();
        let (_req_1, _send_response_1) = s.accept().await.unwrap().unwrap();

        poll_fn(|cx| s.poll_closed(cx))
            .drive(sent_go_away_rx)
            .await
            .unwrap();

        let (_req_2, _send_response_2) = s.accept().await.unwrap().unwrap();

        recv_go_away_tx.send(()).unwrap();
    };

    join(client, srv).await;
}

#[tokio::test]
async fn pending_accept_reset_streams_decrement_too() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    // If it didn't decrement internally, this would eventually get
    // the count over MAX.
    const M: usize = 2;
    const N: usize = 5;
    const MAX: usize = 6;

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);

        let mut id = 1;
        for _ in 0..M {
            for _ in 0..N {
                client
                    .send_frame(
                        frames::headers(id)
                            .request("GET", "https", "a.b", "/")
                            .eos(),
                    )
                    .await;
                client
                    .send_frame(frames::reset(id).protocol_error())
                    .await;
                id += 2;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .max_pending_accept_reset_streams(MAX)
            .handshake(mock)
            .await
            .unwrap();
        while let Some(Ok(_)) = s.accept().await {}

        poll_fn(|cx| s.poll_closed(cx))
            .await
            .expect("server");
    };

    join(client, srv).await;
}

#[tokio::test]
async fn errors_if_recv_frame_exceeds_max_frame_size() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let req = async move {
            let request = build_test_request();
            let partial = client
                .send_request(request)
                .unwrap()
                .await
                .unwrap_err();
            assert_eq!(
                partial.err().to_string(),
                "connection error detected: frame with invalid size"
            );
        };

        // client should see a conn error
        let conn = async move {
            let err = conn.await.unwrap_err();
            assert_eq!(
                err.to_string(),
                "connection error detected: frame with invalid size"
            );
        };
        join(conn, req).await;
    };

    // a bad peer
    srv.codec_mut()
        .set_max_send_frame_size(16_384 * 4);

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
        srv.send_frame(frames::data(1, vec![0; 16_385]).eos())
            .await;
        srv.recv_frame(frames::go_away(0).frame_size())
            .await;
    };
    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn configure_max_frame_size() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (conn, mut client) = ClientBuilder::new()
            .max_frame_size(16_384 * 2)
            .handshake(io)
            .await
            .unwrap();

        let req = async move {
            let request = build_test_request();
            let resp = client
                .send_request(request)
                .unwrap()
                .await
                .unwrap();
            assert_eq!(resp.status(), &StatusCode::OK);
            assert_eq!(resp.body_as_ref().map(|b| b.len()), Some(16385));
        };

        join(async move { conn.await.expect("client") }, req).await;
    };

    // a good peer
    srv.codec_mut()
        .set_max_send_frame_size(16_384 * 2);

    let srv_fut = async move {
        let _ = srv.assert_client_handshake().await;
        srv.recv_frame(
            frames::headers(1)
                .request("GET", "https", "http2.akamai.com", "/")
                .eos(),
        )
        .await;
        srv.send_frame(frames::headers(1).response(200))
            .await;
        srv.send_frame(frames::data(1, vec![0; 16_385]).eos())
            .await;
    };
    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn recv_goaway_finishes_processed_streams() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let mut client_clone = client.clone();

        let req1 = async move {
            let request = build_test_request();
            let resp = client
                .send_request(request)
                .unwrap()
                .await
                .unwrap();
            assert_eq!(resp.status(), &StatusCode::OK);
            assert_eq!(resp.body_as_ref().map(|b| b.len()), Some(16384));
        };

        let req2 = async move {
            let request = build_test_request();
            let err = client_clone
                .send_request(request)
                .unwrap()
                .await
                .unwrap_err()
                .err()
                .to_string();
            assert_eq!(
                err,
                "connection error received: not a result of an error"
            );
        };

        join3(async move { conn.await.expect("client") }, req1, req2).await;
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
        srv.recv_frame(
            frames::headers(3)
                .request("GET", "https", "http2.akamai.com", "/")
                .eos(),
        )
        .await;
        srv.send_frame(frames::go_away(1)).await;
        srv.send_frame(frames::headers(1).response(200))
            .await;
        srv.send_frame(frames::data(1, vec![0; 16_384]).eos())
            .await;
        srv.recv_frame(frames::go_away(0)).await;
    };
    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn recv_goaway_with_higher_last_processed_id() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let request = build_test_request();
        let resp = client.send_request(request).unwrap();
        let partial = conn.drive(resp).await.unwrap_err();
        let err = partial.err();
        assert_eq!(err.reason(), Some(Reason::PROTOCOL_ERROR));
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
        srv.send_frame(frames::go_away(1)).await;
        // a bigger goaway? kaboom
        srv.send_frame(frames::go_away(3)).await;
        // expecting a goaway of 0, since server never initiated a stream
        srv.recv_frame(frames::go_away(0).protocol_error())
            .await;
    };
    join(srv_fut, client_fut).await;
}

// TODO(init): initial_stream_id
#[ignore]
#[tokio::test]
async fn skipped_stream_ids_are_implicitly_closed() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            //.initial_stream_id(5)
            .handshake(io)
            .await
            .unwrap();

        let req = async move {
            let request = build_test_request();
            let resp = client
                .send_request(request)
                .unwrap()
                .await
                .expect("response");
            assert_eq!(resp.status(), &StatusCode::OK);
        };
        conn.drive(req).await;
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
        // send the response on a lower-numbered stream, which should be
        // implicitly closed.
        srv.send_frame(frames::headers(3).response(299))
            .await;
        // however, our client choose to send a RST_STREAM because it
        // can't tell if it had previously reset '3'.
        srv.recv_frame(frames::reset(3).stream_closed())
            .await;
        srv.send_frame(frames::headers(5).response(200).eos())
            .await;
    };
    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn send_rst_stream_allows_recv_data() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (con, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let req = async {
            let request = build_test_request();
            let resp = client.send_request(request).unwrap();
            drop(resp);
        };

        let mut conn = Box::pin(async move {
            con.await.expect("client");
        });
        conn.drive(req).await;
        conn.await;
        drop(client);
    };

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);
        srv.recv_frame(frames::reset(1).cancel())
            .await;
        srv.send_frame(frames::headers(1).response(200).eos())
            .await;
        // sending frames after canceled!
        //   note: sending 2 to consume 50% of connection window
        srv.send_frame(frames::data(1, vec![0; 16_384]))
            .await;
        srv.send_frame(frames::data(1, vec![0; 16_384]).eos())
            .await;
        // make sure we automatically free the connection window
        srv.recv_frame(frames::window_update(0, 16_384 * 2))
            .await;
        // do a pingpong to ensure no other frames were sent
        srv.ping_pong([1; 8]).await;
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn send_rst_stream_allows_recv_trailers() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);
        srv.recv_frame(frames::reset(1).cancel())
            .await;
        srv.send_frame(frames::headers(1).response(200))
            .await;
        srv.send_frame(frames::data(1, vec![0; 16_384]))
            .await;
        // sending frames after canceled!
        srv.send_frame(
            frames::headers(1)
                .field("foo", "bar")
                .eos(),
        )
        .await;
        // do a pingpong to ensure no other frames were sent
        srv.ping_pong([1; 8]).await;
    };

    let client_fut = async move {
        let (conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let request = build_test_request();
        let resp = client.send_request(request).unwrap();
        drop(resp);

        conn.await.unwrap();
        drop(client);
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn rst_stream_expires() {
    support::trace_init!();
    let (io, mut srv) = mock::new();
    let client_fut = async move {
        let (conn, mut client) = ClientBuilder::new()
            .reset_stream_duration(Duration::from_millis(10))
            .handshake(io)
            .await
            .unwrap();
        let req = async {
            let request = build_test_request();
            let resp = client.send_request(request).unwrap();
            drop(resp);
        };

        let mut conn = Box::pin(async move { conn.await.expect("client") });
        conn.drive(req).await;
        conn.await;
        drop(client);
    };

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);
        //srv.recv_frame(
        //    frames::headers(1)
        //        .request("GET", "https", "http2.akamai.com", "/")
        //        .eos(),
        //)
        //.await;
        srv.send_frame(frames::headers(1).response(200))
            .await;
        srv.send_frame(frames::data(1, vec![0; 16_384]))
            .await;
        srv.recv_frame(frames::reset(1).cancel())
            .await;
        // wait till after the configured duration
        idle_ms(15).await;
        srv.ping_pong([1; 8]).await;
        // sending frame after canceled!
        srv.send_frame(frames::data(1, vec![0; 16_384]).eos())
            .await;
        // window capacity is returned
        srv.recv_frame(frames::window_update(0, 16_384 * 2))
            .await;
        // and then stream error
        srv.recv_frame(frames::reset(1).stream_closed())
            .await;
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn rst_stream_max() {
    support::trace_init!();
    let (io, mut srv) = mock::new();
    let (tx_headers, rx_headers) = oneshot::channel();
    let (tx_rst1, rx_rst1) = oneshot::channel();

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);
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
        srv.send_frame(frames::headers(1).response(200))
            .await;
        srv.send_frame(frames::data(1, vec![0; 16]))
            .await;
        srv.send_frame(frames::headers(3).response(200))
            .await;
        srv.send_frame(frames::data(3, vec![0; 16]))
            .await;
        tx_headers.send(()).unwrap();
        srv.recv_frame(frames::reset(1).cancel())
            .await;
        tx_rst1.send(()).unwrap();
        srv.recv_frame(frames::reset(3).cancel())
            .await;
        // The most recently reset stream still has its grace period.
        srv.send_frame(frames::data(3, vec![0; 16]).eos())
            .await;
        srv.ping_pong([1; 8]).await;
        // The oldest reset stream has lost its grace period.
        srv.send_frame(frames::data(1, vec![0; 16]).eos())
            .await;
        srv.recv_frame(frames::reset(1).stream_closed())
            .await;
    };

    let client_fut = async move {
        let (conn, mut client) = ClientBuilder::new()
            .max_concurrent_reset_streams(1)
            .handshake(io)
            .await
            .unwrap();

        let resp1 = client
            .send_request(build_test_request())
            .unwrap();
        let resp2 = client
            .send_request(build_test_request())
            .unwrap();

        let mut conn = Box::pin(async move {
            conn.await.expect("client");
        });
        conn.drive(async move {
            rx_headers.await.unwrap();
            drop(resp1);
            rx_rst1.await.unwrap();
            drop(resp2);
        })
        .await;
        conn.await;
        drop(client);
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn rst_while_closing() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    // Rendezvous when we've queued a trailers frame
    let (tx, rx) = oneshot::channel();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let mut request = build_test_request_post("example.com");
        request.set_body(BytesMut::zeroed(100_000));
        request.set_trailers(HeaderMap::new());
        let resp = client
            .send_request(request)
            .expect("send_request");
        let _resp = conn.drive(resp).await;
        // on receipt of an EOS response from the server, transition
        // the stream Open => Half Closed (remote).
        //let resp = conn.drive(resp).await;
        let _: () = tx.send(()).unwrap();
        yield_once().await;
        // yield once to allow the server mock to be polled
        // before the conn flushes its buffer
        drop(client);
        conn.await.expect("client");
    };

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
        srv.recv_frame(frames::data(1, vec![0u8; 16384]))
            .await;
        srv.send_frame(frames::headers(1).response(200))
            .await;
        srv.send_frame(frames::headers(1).eos())
            .await;
        // Idling for a moment here is necessary to ensure that the client
        // enqueues its TRAILERS frame *before* we send the RST_STREAM frame
        // which causes the panic.
        // Send the RST_STREAM frame which causes the client to panic.
        // data frames
        srv.recv_frame(frames::data(1, vec![0u8; 16384]))
            .await;
        srv.recv_frame(frames::data(1, vec![0u8; 16384]))
            .await;
        srv.recv_frame(frames::data(1, vec![0u8; 16383]))
            .await;
        rx.await.unwrap();
        srv.send_frame(frames::reset(1).cancel())
            .await;
        srv.ping_pong([1; 8]).await;
        srv.recv_frame(frames::go_away(0).no_error())
            .await;
    };
    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn rst_with_buffered_data() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    // Rendezvous when we've queued a trailers frame
    let (tx, rx) = oneshot::channel();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let mut request = build_test_request_post("example.com");
        // A large body
        let body =
            BytesMut::zeroed(2 * frame::DEFAULT_INITIAL_WINDOW_SIZE as usize);
        request.set_body(body);
        let resp = client
            .send_request(request)
            .expect("send_request");
        let _resp = conn.drive(resp).await;
        let _: () = tx.send(()).unwrap();
        conn.await.expect("client");
    };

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
        srv.recv_frame(frames::data(1, vec![0; 16_384]))
            .await;
        srv.send_frame(frames::headers(1).response(204).eos())
            .await;
        srv.send_frame(frames::reset(1).cancel())
            .await;
        rx.await.unwrap();
        srv.unbounded_bytes().await;
        srv.recv_frame(frames::data(1, vec![0; 16_384]))
            .await;
    };
    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn err_with_buffered_data() {
    support::trace_init!();

    let (io, mut srv) = mock::new_with_write_capacity(73);
    let (tx, rx) = oneshot::channel();
    let client_fut = async move {
        let (conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let conn = tokio::spawn(conn);

        let mut request = build_test_request_post("example.com");
        let body =
            BytesMut::zeroed(2 * frame::DEFAULT_INITIAL_WINDOW_SIZE as usize);
        request.set_body(body);

        let resp = client
            .send_request(request)
            .expect("send_request");
        drop(client);

        let res = resp.await.unwrap();
        assert_eq!(res.status(), &StatusCode::NO_CONTENT);
        tx.send(()).unwrap();

        let err = conn.await.unwrap().unwrap_err();
        assert!(err.is_go_away());
        assert!(err.is_library());
        assert_eq!(err.reason(), Some(Reason::PROTOCOL_ERROR));
    };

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
        srv.buffer_bytes(128).await;
        srv.send_frame(frames::headers(1).response(204).eos())
            .await;
        srv.send_bytes(b"\x00\x00\x00\x00\x00\x00\x00\x00\x00")
            .await;

        rx.await.unwrap();
        srv.unbounded_bytes().await;
        srv.recv_frame(frames::data(1, vec![0; 16_384]))
            .await;
        srv.recv_frame(frames::go_away(0).protocol_error())
            .await;
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn send_err_with_buffered_data() {
    // Data is buffered in `FramedWrite` and the stream is reset locally before
    // the data is fully flushed. Given that resetting a stream requires
    // clearing all associated state for that stream, this test ensures that the
    // buffered up frame is correctly handled.
    //support::trace_init!();
    let (io, mut srv) = mock::new();

    // Rendezvous when we've queued a trailers frame
    let (tx, rx) = oneshot::channel();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let mut request = build_test_request_post("example.com");
        // A large body
        let body = BytesMut::zeroed(10);
        request.set_body(body);
        let resp = client
            .send_request(request)
            .expect("send_request");
        // Hack to drive the connection, trying to flush data
        futures::future::lazy(|cx| {
            if let Poll::Ready(v) = conn.poll_unpin(cx) {
                v.unwrap();
            }
        })
        .await;
        drop(resp);
        drop(client);
        tx.send(()).unwrap();
        conn.await.unwrap();
    };

    let srv_fut = async move {
        let mut settings = frame::Settings::default();
        settings.set_initial_window_size(Some(1));
        let _ = srv
            .assert_client_handshake_with_settings(settings)
            .await;
        srv.recv_frame(frames::headers(1).request(
            "POST",
            "https",
            "example.com",
            "/",
        ))
        .await;
        srv.recv_frame(frames::data(1, vec![0; 1]))
            .await;
        rx.await.unwrap();
        srv.recv_frame(frames::reset(1).cancel())
            .await;
        srv.recv_frame(frames::go_away(0).no_error())
            .await;
    };
    join(srv_fut, client_fut).await;
}

// TODO(pp)
#[ignore]
#[tokio::test]
async fn srv_window_update_on_lower_stream_id() {}

#[tokio::test]
async fn reset_new_stream_before_send() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        // req 1
        let request = build_test_request();
        let resp = client.send_request(request).unwrap();
        let resp = conn.drive(resp).await.unwrap();
        assert_eq!(resp.status(), &StatusCode::OK);

        // req 2
        let request = build_test_request();
        let resp = client.send_request(request).unwrap();
        let resp = conn.drive(resp).await.unwrap();
        assert_eq!(resp.status(), &StatusCode::OK);

        conn.await.expect("client");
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
        srv.send_frame(frames::headers(1).response(200).eos())
            .await;
        // Send unexpected headers, that depends on itself, causing a framing
        // error.
        srv.send_bytes(&[
            0, 0, 0x6,  // len
            0x1,  // type (headers)
            0x25, // flags (eos, eoh, pri)
            0, 0, 0, 0x3, // stream id
            0, 0, 0, 0x3,  // dependency
            2,    // weight
            0x88, // HPACK :status=200
        ])
        .await;
        srv.recv_frame(frames::reset(3).protocol_error())
            .await;
        srv.recv_frame(
            frames::headers(5)
                .request("GET", "https", "http2.akamai.com", "/")
                .eos(),
        )
        .await;
        srv.send_frame(frames::headers(5).response(200).eos())
            .await;
    };
    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn explicit_reset_with_max_concurrent_stream() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        {
            // req 1
            let mut request = build_test_request_post("http2.akamai.com");
            request.set_body(BytesMut::zeroed(10));
            let resp = client.send_request(request).unwrap();
            let resp = conn.drive(resp).await.unwrap();
            drop(resp);
            poll_once(&mut conn).await.unwrap();
        }

        // req 2
        let mut request = build_test_request_post("http2.akamai.com");
        request.set_body(BytesMut::zeroed(1));
        let resp = client.send_request(request).unwrap();
        let _resp = conn.drive(resp).await;
        conn.await.expect("client");
    };

    let srv_fut = async move {
        let settings = srv
            .assert_client_handshake_with_settings(
                frames::settings()
                    .max_concurrent_streams(1)
                    .initial_window_size(1),
            )
            .await;
        assert_default_settings!(settings);

        // Receive request 1 headers
        srv.recv_frame(frames::headers(1).request(
            "POST",
            "https",
            "http2.akamai.com",
            "/",
        ))
        .await;

        // Send response to stream 1
        srv.send_frame(frames::headers(1).response(200).eos())
            .await;

        // Receive partial data (only 1 byte due to window size)
        srv.recv_frame(frames::data(1, vec![0; 1]))
            .await;

        // Receive reset for stream 1
        srv.recv_frame(frames::reset(1).cancel())
            .await;

        // Now stream 3 can be received (slot freed)
        srv.recv_frame(frames::headers(3).request(
            "POST",
            "https",
            "http2.akamai.com",
            "/",
        ))
        .await;

        srv.recv_frame(frames::data(3, vec![0; 1]).eos())
            .await;

        // Respond to stream 3
        srv.send_frame(frames::headers(3).response(200).eos())
            .await;
    };
    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn implicit_cancel_with_max_concurrent_stream() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        {
            let request = build_test_request_post("http2.akamai.com");
            //request.set_body(None);

            let resp = client.send_request(request).unwrap();
            drop(resp);

            poll_once(&mut conn).await.unwrap();
        }

        {
            let request = build_test_request_post("http2.akamai.com");
            //request.set_body(None);
            let resp_fut = client.send_request(request).unwrap();
            let resp = conn.drive(resp_fut).await.unwrap();
            assert_eq!(resp.status(), &StatusCode::OK);
        }

        conn.await.expect("client");
    };

    let srv_fut = async move {
        let settings = srv
            .assert_client_handshake_with_settings(
                frames::settings().max_concurrent_streams(1),
            )
            .await;
        assert_default_settings!(settings);

        // Receive request 1 headers with EOS (no body)
        srv.recv_frame(frames::reset(1).cancel())
            .await;

        // Send response to stream 1
        srv.send_frame(frames::headers(1).response(200).eos())
            .await;

        // Now stream 3 can be received (slot freed by reset)
        srv.recv_frame(frames::headers(3).request(
            "POST",
            "https",
            "http2.akamai.com",
            "/",
        ))
        .await;

        // Send response to stream 3
        srv.send_frame(frames::headers(3).response(200).eos())
            .await;
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn recv_end_stream_survives_reset() {
    assert_recv_end_stream_survives_reset(Reason::NO_ERROR).await;
}

#[tokio::test]
async fn recv_end_stream_preserves_reset_reason() {
    assert_recv_end_stream_survives_reset(Reason::INTERNAL_ERROR).await;
}

async fn assert_recv_end_stream_survives_reset(reset_reason: Reason) {
    support::trace_init!();
    let (io, mut srv) = mock::new();
    let (done_tx, done_rx) = oneshot::channel();

    let srv_fut = async move {
        let mut settings = frame::Settings::default();
        settings.set_initial_window_size(Some(5));
        let settings = srv
            .assert_client_handshake_with_settings(settings)
            .await;
        assert_default_settings!(settings);
        srv.recv_frame(frames::headers(1).request(
            "POST",
            "https",
            "example.com",
            "/",
        ))
        .await;
        srv.recv_frame(frames::data(1, "hello"))
            .await;
        srv.send_frame(frames::headers(1).response(200).eos())
            .await;
        srv.send_frame(frames::reset(1).reason(reset_reason))
            .await;
        srv.ping_pong([1; 8]).await;
        done_tx.send(()).unwrap();
    };

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();
        let mut request = build_test_request_post("example.com");
        request.set_body(BytesMut::from("helloworld"));
        let response = client.send_request(request).unwrap();

        // Process both the response EOS and RST_STREAM before polling response.
        conn.drive(done_rx).await.unwrap();

        let response = response.await.unwrap();
        assert_eq!(response.status(), &StatusCode::OK);
        assert!(response.body_as_ref().is_none());

        drop(client);
        conn.await.unwrap();
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn recv_end_stream_survives_go_away() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let srv = async move {
        let mut settings = frame::Settings::default();
        settings.set_initial_window_size(Some(5));
        let settings = srv
            .assert_client_handshake_with_settings(settings)
            .await;
        assert_default_settings!(settings);
        srv.recv_frame(frames::headers(1).request(
            "POST",
            "https",
            "example.com",
            "/",
        ))
        .await;
        srv.recv_frame(frames::data(1, "hello"))
            .await;
        srv.send_frame(frames::headers(1).response(200).eos())
            .await;
        // last_stream_id 0 makes the GOAWAY close stream 1.
        srv.send_frame(frames::go_away(0).reason(Reason::INTERNAL_ERROR))
            .await;
    };

    let client = async move {
        let (conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .expect("handshake");
        let mut request = build_test_request_post("example.com");
        request.set_body(BytesMut::from("helloworld"));
        let response = client.send_request(request).unwrap();

        // Process the GOAWAY before polling the response future.
        let err = conn.await.unwrap_err();
        assert!(err.is_go_away());
        assert_eq!(err.reason(), Some(Reason::INTERNAL_ERROR));

        let response = response.await.unwrap();
        assert_eq!(response.status(), &StatusCode::OK);
        assert!(response.body_as_ref().is_none());
    };

    join(srv, client).await;
}

#[tokio::test]
async fn recv_end_stream_survives_eof() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let srv = async move {
        let mut settings = frame::Settings::default();
        settings.set_initial_window_size(Some(5));
        let settings = srv
            .assert_client_handshake_with_settings(settings)
            .await;
        assert_default_settings!(settings);
        srv.recv_frame(frames::headers(1).request(
            "POST",
            "https",
            "example.com",
            "/",
        ))
        .await;
        srv.recv_frame(frames::data(1, "hello"))
            .await;
        srv.send_frame(frames::headers(1).response(200).eos())
            .await;
        // Dropping the mock closes the connection.
    };

    let client = async move {
        let (conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .expect("handshake");
        let mut request = build_test_request_post("example.com");
        request.set_body(BytesMut::from("helloworld"));
        let response = client.send_request(request).unwrap();

        // Run the connection until it sees EOF.
        conn.await.unwrap();

        let response = response.await.unwrap();
        assert_eq!(response.status(), &StatusCode::OK);
        assert!(response.body_as_ref().is_none());
    };

    join(srv, client).await;
}

#[tokio::test]
async fn recv_ignores_empty_data_without_end_stream() {
    support::trace_init!();

    let (io, mut srv) = mock::new();

    let mock = async move {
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
        for _ in 0..51 {
            srv.send_frame(frames::data(1, ""))
                .await;
        }
        for _ in 0..50 {
            srv.send_frame(frames::data(1, [1, 0]).padded())
                .await;
        }
        srv.send_frame(frames::data(1, "hello").eos())
            .await;
    };

    let h2 = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();
        let response = client
            .send_request(build_test_request())
            .unwrap();
        let response = conn.drive(response).await.unwrap();

        assert_eq!(
            response.body_as_ref().map(|b| &b[..]),
            Some(&b"hello"[..])
        );
        drop(client);
        conn.await.unwrap();
    };

    join(mock, h2).await;
}

#[tokio::test]
async fn allow_nonconsecutive_empty_frames_from_gcp() {
    support::trace_init!();

    const CYCLES: usize = 192;
    const BODY_CHUNK: [u8; 300] = [b'x'; 300];

    let (io, mut srv) = mock::new();

    let mock = async move {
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
        for _ in 0..CYCLES {
            srv.send_frame(frames::data(1, BODY_CHUNK))
                .await;
            srv.send_frame(frames::data(1, [1, 0]).padded())
                .await;
        }
        srv.send_frame(frames::data(1, "done").eos())
            .await;
    };

    let h2 = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();
        let response = client
            .send_request(build_test_request())
            .unwrap();
        let response = conn.drive(response).await.unwrap();

        let mut expected = BODY_CHUNK.repeat(CYCLES);
        expected.extend_from_slice(b"done");
        assert_eq!(
            response.body_as_ref().map(|b| &b[..]),
            Some(&expected[..])
        );
        drop(client);
        conn.await.unwrap();
    };

    join(mock, h2).await;
}

#[tokio::test]
async fn too_many_empty_data_frames_sends_goaway() {
    support::trace_init!();

    let (io, mut srv) = mock::new();

    let mock = async move {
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

        for _ in 0..102 {
            srv.send_frame(frames::data(1, ""))
                .await;
        }

        srv.recv_frame(
            frames::go_away(0)
                .calm()
                .data("too_many_data_frames"),
        )
        .await;
    };

    let h2 = async move {
        let (conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();
        let _response = client
            .send_request(build_test_request())
            .unwrap();
        let err = conn.await.unwrap_err();
        assert_eq!(err.reason(), Some(Reason::ENHANCE_YOUR_CALM));
    };

    join(mock, h2).await;
}

#[tokio::test]
async fn too_many_padded_empty_data_frames_sends_goaway() {
    support::trace_init!();

    let (io, mut srv) = mock::new();

    let mock = async move {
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

        for _ in 0..102 {
            srv.send_frame(frames::data(1, [1, 0]).padded())
                .await;
        }

        srv.recv_frame(
            frames::go_away(0)
                .calm()
                .data("too_many_data_frames"),
        )
        .await;
    };

    let h2 = async move {
        let (conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();
        let _response = client
            .send_request(build_test_request())
            .unwrap();
        let err = conn.await.unwrap_err();
        assert_eq!(err.reason(), Some(Reason::ENHANCE_YOUR_CALM));
    };

    join(mock, h2).await;
}

#[tokio::test]
async fn too_many_small_data_frames_sends_goaway() {
    support::trace_init!();

    let (io, mut srv) = mock::new();

    let mock = async move {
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

        for _ in 0..50 {
            srv.send_frame(frames::data(1, "a"))
                .await;
        }

        // A good-sized frame replenishes some of the budget.
        srv.send_frame(frames::data(1, vec![0; 2048]))
            .await;

        // One-byte frames still impose almost all of the overhead of an empty
        // frame. Even after replenishment, the 101st frame exhausts the
        // bounded budget.
        for _ in 0..101 {
            srv.send_frame(frames::data(1, "a"))
                .await;
        }

        srv.recv_frame(
            frames::go_away(0)
                .calm()
                .data("too_many_data_frames"),
        )
        .await;
    };

    let h2 = async move {
        let (conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();
        let _response = client
            .send_request(build_test_request())
            .unwrap();
        let err = conn.await.unwrap_err();
        assert_eq!(err.reason(), Some(Reason::ENHANCE_YOUR_CALM));
    };

    join(mock, h2).await;
}

#[tokio::test]
async fn discarded_small_data_frame_does_not_use_budget() {
    support::trace_init!();

    let (io, mut srv) = mock::new();

    let mock = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);
        srv.recv_frame(frames::reset(1).cancel())
            .await;
        srv.send_frame(frames::headers(1).response(200))
            .await;
        srv.send_frame(frames::data(1, "a"))
            .await;
        srv.ping_pong([1; 8]).await;
    };

    let h2 = async move {
        // No budget is needed for DATA that never enters the receive
        // buffer.
        let (mut conn, mut client) = ClientBuilder::new()
            .data_frame_budget(0)
            .handshake(io)
            .await
            .unwrap();
        let req = async {
            let response = client
                .send_request(build_test_request())
                .unwrap();
            drop(response);
        };

        conn.drive(req).await;
        conn.await.unwrap();
        drop(client);
    };

    join(mock, h2).await;
}

#[tokio::test]
async fn consumed_small_data_frames_release_budget() {
    support::trace_init!();

    let (io, mut srv) = mock::new();

    let mock = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);
        for id in (1..=250).step_by(2) {
            srv.recv_frame(
                frames::headers(id)
                    .request("GET", "https", "http2.akamai.com", "/")
                    .eos(),
            )
            .await;
            srv.send_frame(frames::headers(id).response(200))
                .await;
            srv.send_frame(frames::data(id, "a").eos())
                .await;
        }
    };

    let h2 = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();
        for _ in 0..125 {
            let response = client
                .send_request(build_test_request())
                .unwrap();
            let response = conn.drive(response).await.unwrap();
            assert_eq!(
                response.body_as_ref().map(|b| &b[..]),
                Some(&b"a"[..])
            );
        }
        drop(client);
        conn.await.unwrap();
    };

    join(mock, h2).await;
}

#[tokio::test]
async fn many_small_final_data_frames_do_not_exhaust_budget() {
    support::trace_init!();

    const NUM_STREAMS: u32 = 200;

    let (io, mut srv) = mock::new();
    let (buf_ready_tx, buf_ready_rx) = oneshot::channel();
    let (done_tx, done_rx) = oneshot::channel();

    let mock = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);

        for i in 0..NUM_STREAMS {
            let stream_id = 1 + i * 2;
            srv.recv_frame(
                frames::headers(stream_id)
                    .request("GET", "https", "http2.akamai.com", "/")
                    .eos(),
            )
            .await;
        }

        for i in 0..NUM_STREAMS {
            let stream_id = 1 + i * 2;
            srv.send_frame(frames::headers(stream_id).response(200))
                .await;
            srv.send_frame(frames::data(stream_id, "a").eos())
                .await;
        }

        srv.ping_pong([1; 8]).await;
        buf_ready_tx.send(()).unwrap();
        done_rx.await.unwrap();
    };

    let h2 = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();
        let mut responses = Vec::new();
        for _ in 0..NUM_STREAMS {
            responses.push(
                client
                    .send_request(build_test_request())
                    .unwrap(),
            );
        }

        // Drive the connection until all final DATA frames are buffered before
        // awaiting any ResponseFuture.
        conn.drive(buf_ready_rx).await.unwrap();

        let mut received = Vec::new();
        for response in responses {
            let resp = response.await.unwrap();
            assert_eq!(resp.status(), &StatusCode::OK);
            assert_eq!(resp.body_as_ref().map(|b| &b[..]), Some(&b"a"[..]));
            received.push(resp);
        }
        assert_eq!(received.len(), NUM_STREAMS as usize);

        done_tx.send(()).unwrap();
        drop(client);
        conn.await.unwrap();
    };

    join(mock, h2).await;
}

#[tokio::test]
async fn dropping_buffered_data_frames_releases_budget() {
    support::trace_init!();

    const NUM_STREAMS: u32 = 200;

    let (io, mut srv) = mock::new();
    let (ready_tx, mut ready_rx) = mpsc::unbounded_channel();
    let (done_tx, done_rx) = oneshot::channel();

    let mock = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);

        for i in 0..NUM_STREAMS {
            let stream_id = 1 + i * 2;
            srv.recv_frame(
                frames::headers(stream_id)
                    .request("GET", "https", "http2.akamai.com", "/")
                    .eos(),
            )
            .await;
            srv.send_frame(frames::headers(stream_id).response(409))
                .await;
            srv.send_frame(frames::data(stream_id, "a"))
                .await;
            srv.send_frame(frames::data(stream_id, "b").eos())
                .await;
            srv.ping_pong([1; 8]).await;
            ready_tx.send(()).unwrap();
        }

        done_rx.await.unwrap();
    };

    let h2 = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        for _ in 0..NUM_STREAMS {
            let response = client
                .send_request(build_test_request())
                .unwrap();
            conn.drive(ready_rx.recv())
                .await
                .unwrap();
            drop(response);
        }

        done_tx.send(()).unwrap();
        drop(client);
        conn.await.unwrap();
    };

    join(mock, h2).await;
}

#[tokio::test]
async fn client_cancel_while_pending_send_resets_stream() {
    support::trace_init!();
    let (client_io, mut srv_io) = tokio::io::duplex(64);
    let (ready_tx, ready_rx) = oneshot::channel();
    let (paused_tx, paused_rx) = oneshot::channel();

    let srv_fut = async move {
        use support::prelude::futures::SinkExt;
        use tokio::io::AsyncReadExt;

        let mut preface = [0u8; 24];
        srv_io
            .read_exact(&mut preface)
            .await
            .unwrap();
        assert_eq!(&preface, MAGIC_PREFACE);

        let mut srv = Codec::new(srv_io);
        assert_settings!(srv.next().await.unwrap().unwrap());
        srv.send(frame::Settings::default().into())
            .await
            .unwrap();
        srv.send(frame::Settings::ack().into())
            .await
            .unwrap();
        let ack = assert_settings!(srv.next().await.unwrap().unwrap());
        assert!(ack.is_ack());
        ready_tx.send(()).unwrap();

        paused_rx.await.unwrap();

        let headers = assert_headers!(srv.next().await.unwrap().unwrap());
        assert_eq!(headers.stream_id(), 1);
        assert!(!headers.is_end_stream());

        let data = assert_data!(srv.next().await.unwrap().unwrap());
        assert_eq!(data.stream_id(), 1);
        assert_eq!(data.payload().len(), 16_384);
        assert!(!data.is_end_stream());

        match srv.next().await.unwrap().unwrap() {
            frame::Frame::Reset(rst) => {
                assert_eq!(rst.stream_id(), 1);
                assert_eq!(rst.reason(), Reason::CANCEL);
            }
            other => panic!("expected RST_STREAM(CANCEL), got {other:?}"),
        }
        let goaway = assert_go_away!(srv.next().await.unwrap().unwrap());
        assert_eq!(goaway.reason(), Reason::NO_ERROR);
    };

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(client_io)
            .await
            .unwrap();
        match select(Box::pin(ready_rx), Box::pin(&mut conn)).await {
            Either::Left((res, _)) => res.unwrap(),
            Either::Right((res, _)) => panic!("unexpected close: {res:?}"),
        }

        let mut req = build_test_request_post("example.com");
        req.set_body(BytesMut::zeroed(16_384 * 2));
        let resp = client.send_request(req).unwrap();

        poll_once(&mut conn).await.unwrap();
        drop(resp);
        paused_tx.send(()).unwrap();

        drop(client);
        conn.await.unwrap();
    };

    join(srv_fut, client_fut).await;
}
