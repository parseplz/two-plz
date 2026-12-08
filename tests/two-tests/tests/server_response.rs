use support::prelude::*;
use tokio::io::AsyncWriteExt;

const SETTINGS_ACK: &[u8] = &[0, 0, 0, 4, 1, 0, 0, 0, 0];

// skipped
// push_request
// push_request_disabled
// push_request_against_concurrency
// push_request_with_data
// push_request_between_data
// sends_reset_no_error_when_req_body_is_dropped
// poll_reset
// poll_reset_io_error
// poll_reset_after_send_response_is_user_error
// serve_when_request_in_response_extensions : TODO

#[tokio::test]
async fn read_preface_in_multiple_frames() {
    support::trace_init!();

    let mock = mock_io::Builder::new()
        .read(b"PRI * HTTP/2.0")
        .read(b"\r\n\r\nSM\r\n\r\n")
        .write(NEW_SETTINGS)
        .read(NEW_SETTINGS)
        .write(SETTINGS_ACK)
        .read(SETTINGS_ACK)
        .build();

    let mut s = ServerBuilder::new()
        .handshake(mock)
        .await
        .unwrap();

    assert!(s.next().await.is_none());
}

#[tokio::test]
async fn server_builder_set_max_concurrent_streams() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let mut settings = frame::Settings::default();
    settings.set_max_concurrent_streams(Some(1));
    settings.set_enable_push(false);

    let client = async move {
        let recv_settings = client.assert_server_handshake().await;
        assert_frame_eq(recv_settings, settings);
        client
            .send_frame(frames::headers(1).request(
                "GET",
                "https",
                "example.com",
                "/",
            ))
            .await;
        client
            .send_frame(frames::headers(3).request(
                "GET",
                "https",
                "example.com",
                "/",
            ))
            .await;
        client
            .send_frame(frames::data(1, &b"hello"[..]).eos())
            .await;
        client
            .recv_frame(frames::reset(3).refused())
            .await;
        client
            .recv_frame(frames::headers(1).response(200).eos())
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .max_concurrent_streams(1)
            .handshake(mock)
            .await
            .unwrap();
        let (req, mut resp) = s.accept().await.unwrap().unwrap();

        assert_eq!(req.method(), &Method::GET);
        resp.send_response(build_test_response())
            .unwrap();
        assert!(s.accept().await.is_none());
    };

    join(client, srv).await;
}

#[tokio::test]
async fn consecutive_refusals_survive_write_backpressure() {
    support::trace_init!();
    // Allow only the initial SETTINGS (21 bytes with enable_push=false) and ACK (9 bytes).
    let (io, mut client) = mock::new_with_write_capacity(30);
    let builder = ServerBuilder::new()
        .max_concurrent_streams(0)
        .max_local_error_reset_streams(None);

    client.write_preface().await;
    client
        .send_frame(frame::Settings::default())
        .await;
    let mut srv = builder.handshake(io).await.unwrap();
    poll_fn(|cx| {
        assert!(srv.poll_accept(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    let mut settings = frame::Settings::default();
    settings.set_enable_push(false);
    settings.set_max_concurrent_streams(Some(0));
    client.recv_frame(settings).await;
    client
        .recv_frame(frame::Settings::ack())
        .await;
    client
        .send_frame(frame::Settings::ack())
        .await;

    // Enough RST_STREAM frames to fill the codec's 16 KiB write buffer.
    const STREAMS: u32 = 2000;
    for n in 0..STREAMS {
        client
            .send_frame(
                frames::headers(2 * n + 1)
                    .request("GET", "https", "example.com", "/")
                    .eos(),
            )
            .await;
    }

    // Processing the requests fills the codec and stalls on the blocked writer.
    poll_fn(|cx| {
        assert!(srv.poll_accept(cx).is_pending());
        Poll::Ready(())
    })
    .await;

    client.unbounded_bytes().await;
    join(
        async move {
            for n in 0..STREAMS {
                client
                    .recv_frame(frames::reset(2 * n + 1).refused())
                    .await;
            }
            // Also detect a duplicated refusal after the expected sequence.
            client.ping_pong([42; 8]).await;
        },
        async move {
            assert!(srv.next().await.is_none());
        },
    )
    .await;
}

#[tokio::test]
async fn server_builder_header_table_size() {
    support::trace_init!();

    for size in [0, 10000] {
        let (io, mut client) = mock::new();

        let mut expected = frame::Settings::default();
        expected.set_header_table_size(Some(size));
        expected.set_enable_push(false);

        let client = async move {
            let recv_settings = client.assert_server_handshake().await;
            assert_frame_eq(recv_settings, expected);
            client
                .send_frame(
                    frames::headers(1)
                        .request("GET", "https", "example.com", "/")
                        .eos(),
                )
                .await;
            client
                .recv_frame(frames::headers(1).response(200).eos())
                .await;
        };

        let builder = ServerBuilder::new().header_table_size(size);

        let srv = async move {
            let mut s = builder
                .handshake(io)
                .await
                .expect("handshake");
            let (req, mut stream) = s.accept().await.unwrap().unwrap();
            assert_eq!(req.method(), &Method::GET);
            stream
                .send_response(build_test_response())
                .unwrap();
            assert!(s.accept().await.is_none());
        };

        join(client, srv).await;
    }
}

#[tokio::test]
async fn serve_request() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);
        client
            .send_frame(
                frames::headers(1)
                    .request("GET", "https", "example.com", "/")
                    .eos(),
            )
            .await;
        client
            .recv_frame(frames::headers(1).response(200).eos())
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .handshake(mock)
            .await
            .unwrap();
        let (req, mut resp) = s.accept().await.unwrap().unwrap();
        assert_eq!(req.method(), &Method::GET);
        resp.send_response(build_test_response())
            .unwrap();
        assert!(s.accept().await.is_none());
    };

    join(client, srv).await;
}

#[tokio::test]
async fn serve_connect() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);
        client
            .send_frame(
                frames::headers(1)
                    .request("CONNECT", "http", "localhost", "")
                    .eos(),
            )
            .await;
        client
            .recv_frame(frames::headers(1).response(200).eos())
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .handshake(mock)
            .await
            .unwrap();
        let (req, mut resp) = s.accept().await.unwrap().unwrap();
        assert_eq!(req.method(), &Method::CONNECT);
        resp.send_response(build_test_response())
            .unwrap();
        assert!(s.accept().await.is_none());
    };

    join(client, srv).await;
}

#[tokio::test]
async fn recv_invalid_authority() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let bad_auth = util::byte_str("not:a/good authority");
    let mut bad_headers: frame::Headers = frames::headers(1)
        .request("CONNECT", "http", "localhost", "")
        .eos()
        .into();
    bad_headers.pseudo_mut().authority = Some(bad_auth);

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);
        client.send_frame(bad_headers).await;
        client
            .recv_frame(frames::headers(1).response(200).eos())
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .handshake(mock)
            .await
            .unwrap();
        let (req, mut resp) = s.accept().await.unwrap().unwrap();
        assert_eq!(req.method(), &Method::CONNECT);
        assert_eq!(
            req.authority()
                .as_ref()
                .unwrap()
                .as_bytes(),
            b"not:a/good authority"
        );
        resp.send_response(build_test_response())
            .unwrap();
        assert!(s.accept().await.is_none());
    };

    join(client, srv).await;
}

#[tokio::test]
async fn recv_connection_header() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let req = |id, name, val| {
        frames::headers(id)
            .request("GET", "https", "example.com", "/")
            .field(name, val)
            .eos()
    };

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);
        client
            .send_frame(req(1, "connection", "foo"))
            .await;
        client
            .send_frame(req(3, "keep-alive", "5"))
            .await;
        client
            .send_frame(req(5, "proxy-connection", "bar"))
            .await;
        client
            .send_frame(req(7, "transfer-encoding", "chunked"))
            .await;
        client
            .send_frame(req(9, "upgrade", "HTTP/2"))
            .await;
        client
            .recv_frame(frames::reset(1).protocol_error())
            .await;
        client
            .recv_frame(frames::reset(3).protocol_error())
            .await;
        client
            .recv_frame(frames::reset(5).protocol_error())
            .await;
        client
            .recv_frame(frames::reset(7).protocol_error())
            .await;
        client
            .recv_frame(frames::reset(9).protocol_error())
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .handshake(mock)
            .await
            .unwrap();
        assert!(s.accept().await.is_none());
    };

    join(client, srv).await;
}

#[tokio::test]
async fn abrupt_shutdown() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);
        client
            .send_frame(
                frames::headers(1)
                    .request("POST", "https", "example.com", "/")
                    .eos(),
            )
            .await;
        client
            .recv_frame(frames::go_away(1).internal_error())
            .await;
        client.recv_eof().await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .handshake(mock)
            .await
            .unwrap();

        let (req, _resp) = s.accept().await.unwrap().unwrap();
        s.abrupt_shutdown(Reason::INTERNAL_ERROR);

        let srv_fut = async move {
            poll_fn(move |cx| s.poll_closed(cx))
                .await
                .expect("server");
        };

        drop(_resp);
        drop(req);

        srv_fut.await;
    };

    join(client, srv).await;
}

#[tokio::test]
async fn graceful_shutdown() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);
        client
            .send_frame(
                frames::headers(1)
                    .request("GET", "https", "example.com", "/")
                    .eos(),
            )
            .await;
        // 2^31 - 1 = 2147483647
        // Note: not using a constant in the library because library devs
        // can be unsmart.
        client
            .recv_frame(frames::go_away(2147483647))
            .await;
        client
            .recv_frame(frames::ping(frame::Ping::SHUTDOWN))
            .await;
        client
            .recv_frame(frames::headers(1).response(200).eos())
            .await;
        // Pretend this stream was sent while the GOAWAY was in flight
        client
            .send_frame(frames::headers(3).request(
                "POST",
                "https",
                "example.com",
                "/",
            ))
            .await;
        client
            .send_frame(frames::ping(frame::Ping::SHUTDOWN).pong())
            .await;
        client
            .recv_frame(frames::go_away(3))
            .await;
        // streams sent after GOAWAY receive no response
        client
            .send_frame(frames::headers(7).request(
                "POST",
                "https",
                "example.com",
                "/",
            ))
            .await;
        client
            .send_frame(frames::data(7, "").eos())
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
        let mut s = ServerBuilder::new()
            .handshake(mock)
            .await
            .unwrap();

        // req 1
        let (req, mut resp) = s.next().await.unwrap().unwrap();
        assert_eq!(req.method(), &Method::GET);

        s.graceful_shutdown();

        // send resp 1
        resp.send_response(build_test_response())
            .unwrap();

        // req 3
        let (req, mut resp) = s.next().await.unwrap().unwrap();
        assert_eq!(req.method(), &Method::POST);
        resp.send_response(build_test_response())
            .unwrap();

        assert!(s.next().await.is_none(), "unexpected request");
    };

    join(client, srv).await;
}

#[tokio::test]
async fn goaway_even_if_client_sent_goaway() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);
        client
            .send_frame(
                frames::headers(5)
                    .request("GET", "https", "example.com", "/")
                    .eos(),
            )
            .await;
        // Ping-pong so as to wait until server gets req
        client.ping_pong([0; 8]).await;
        client
            .send_frame(frames::go_away(0))
            .await;
        // 2^31 - 1 = 2147483647
        // Note: not using a constant in the library because library devs
        // can be unsmart.
        client
            .recv_frame(frames::go_away(2147483647))
            .await;
        client
            .recv_frame(frames::ping(frame::Ping::SHUTDOWN))
            .await;
        client
            .recv_frame(frames::headers(5).response(200).eos())
            .await;
        client
            .send_frame(frames::ping(frame::Ping::SHUTDOWN).pong())
            .await;
        client
            .recv_frame(frames::go_away(5))
            .await;
        client.recv_eof().await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .handshake(mock)
            .await
            .unwrap();

        // req 1
        let (req, mut resp) = s.next().await.unwrap().unwrap();
        assert_eq!(req.method(), &Method::GET);

        s.graceful_shutdown();

        // send resp 1
        resp.send_response(build_test_response())
            .unwrap();

        assert!(s.next().await.is_none(), "unexpected request");
    };

    join(client, srv).await;
}

#[tokio::test]
async fn client_goaway_does_not_kill_remote_initiated_streams() {
    support::trace_init!();
    let (mock, mut client) = mock::new();
    let (req_tx, req_rx) = tokio::sync::oneshot::channel();
    let (goaway_tx, goaway_rx) = tokio::sync::oneshot::channel();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);

        // Client sends a request on stream 1
        client
            .send_frame(
                frames::headers(1)
                    .request("GET", "https", "example.com", "/")
                    .eos(),
            )
            .await;
        req_rx.await.unwrap();

        // Client sends GOAWAY(0) and ping-pong to ensure server processed it
        client
            .send_frame(frames::go_away(0))
            .await;
        client.ping_pong([0; 8]).await;
        goaway_tx.send(()).unwrap();

        // Server should still be able to send the response + body
        client
            .recv_frame(frames::headers(1).response(200))
            .await;
        client
            .recv_frame(frames::data(1, "the response body").eos())
            .await;
        // Server sends its own GOAWAY and closes
        client
            .recv_frame(frames::go_away(1))
            .await;
        client.recv_eof().await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .handshake(mock)
            .await
            .unwrap();
        let (req, mut stream) = s.accept().await.unwrap().unwrap();
        assert_eq!(req.method(), &Method::GET);
        req_tx.send(()).unwrap();

        let send_body = async {
            goaway_rx.await.unwrap();
            let rsp = Response::builder()
                .status(200)
                .body(BytesMut::from(&b"the response body"[..]))
                .build()
                .unwrap();
            stream.send_response(rsp).unwrap();
        };

        let mut srv_fut = Box::pin(async move {
            assert!(s.accept().await.is_none(), "unexpected request");
        });
        srv_fut.drive(send_body).await;
        srv_fut.await;
    };

    join(client, srv).await;
}

#[tokio::test]
async fn sends_reset_cancel_when_res_is_dropped() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);
        client
            .send_frame(
                frames::headers(1)
                    .request("GET", "https", "example.com", "/")
                    .eos(),
            )
            .await;
        client
            .recv_frame(frames::reset(1).cancel())
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .handshake(mock)
            .await
            .unwrap();

        let (req, resp) = s.next().await.unwrap().unwrap();
        assert_eq!(req.method(), &Method::GET);

        drop(resp);

        assert!(s.next().await.is_none(), "unexpected request");
    };

    join(client, srv).await;
}

#[tokio::test]
async fn too_big_headers_sends_431() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_frame_eq(
            settings,
            frames::settings()
                .max_header_list_size(64)
                .disable_push(),
        );
        client
            .send_frame(
                frames::headers(1)
                    .request("GET", "https", "example.com", "/")
                    .field("some-header", "some-value")
                    .eos(),
            )
            .await;
        client
            .recv_frame(frames::headers(1).response(431).eos())
            .await;
        idle_ms(10).await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .max_header_list_size(64)
            .handshake(mock)
            .await
            .unwrap();

        let req = s.next().await;
        assert!(req.is_none(), "req is {:?}", req);
    };

    join(client, srv).await;
}

#[tokio::test]
async fn too_big_headers_sends_reset_after_431_if_not_eos() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_frame_eq(
            settings,
            frames::settings()
                .max_header_list_size(64)
                .disable_push(),
        );
        client
            .send_frame(
                frames::headers(1)
                    .request("GET", "https", "example.com", "/")
                    .field("some-header", "some-value"),
            )
            .await;
        client
            .recv_frame(frames::headers(1).response(431).eos())
            .await;
        client
            .recv_frame(frames::reset(1).protocol_error())
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .max_header_list_size(64)
            .handshake(mock)
            .await
            .unwrap();

        let req = s.next().await;
        assert!(req.is_none(), "req is {:?}", req);
    };

    join(client, srv).await;
}

#[tokio::test]
async fn abusive_headers_send_goaway() {
    support::trace_init!();
    let (io, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_frame_eq(
            settings,
            frames::settings()
                .max_header_list_size(64)
                .disable_push(),
        );
        client
            .send_frame(
                frames::headers(1)
                    .request("GET", "https", "example.com", "/")
                    .field("x-abuse", "a".repeat(200))
                    .eos(),
            )
            .await;
        client
            .recv_frame(
                frames::go_away(0)
                    .calm()
                    .data("header_list_way_too_large"),
            )
            .await;
    };

    let srv = async move {
        let mut srv = ServerBuilder::new()
            .max_header_list_size(64)
            .handshake(io)
            .await
            .unwrap();

        let err = srv
            .next()
            .await
            .unwrap()
            .expect_err("server");
        assert!(err.is_go_away());
        assert!(err.is_library());
        assert_eq!(err.reason(), Some(Reason::ENHANCE_YOUR_CALM));
    };

    join(client, srv).await;
}

#[tokio::test]
async fn too_many_continuation_frames_sends_goaway() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_frame_eq(
            settings,
            frames::settings()
                .max_header_list_size(1024 * 32)
                .disable_push(),
        );
        client
            .send_frame(
                frames::headers(1)
                    .request("GET", "https", "example.com", "/")
                    .field("some-header", "some-value"),
            )
            .await;
        // the mock impl automatically splits into CONTINUATION frames if the
        // headers are too big for one frame. So without a max header list size
        // set, we'll send a bunch of headers that will eventually get nuked.
        client
            .send_frame(
                frames::headers(1)
                    .request("GET", "https", "example.com", "/")
                    .field("a".repeat(10_000), "b".repeat(10_000))
                    .field("c".repeat(10_000), "d".repeat(10_000))
                    .field("e".repeat(10_000), "f".repeat(10_000))
                    .field("g".repeat(10_000), "h".repeat(10_000))
                    .field("i".repeat(10_000), "j".repeat(10_000))
                    .field("k".repeat(10_000), "l".repeat(10_000))
                    .field("m".repeat(10_000), "n".repeat(10_000))
                    .field("o".repeat(10_000), "p".repeat(10_000))
                    .field("y".repeat(10_000), "z".repeat(10_000)),
            )
            .await;
        client
            .recv_frame(
                frames::go_away(1)
                    .calm()
                    .data("too_many_continuations"),
            )
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .max_header_list_size(1024 * 32)
            .handshake(mock)
            .await
            .unwrap();

        let err = s
            .next()
            .await
            .unwrap()
            .expect_err("server");
        assert!(err.is_go_away());
        assert!(err.is_library());
        assert_eq!(err.reason(), Some(Reason::ENHANCE_YOUR_CALM));
    };

    join(client, srv).await;
}

#[tokio::test]
async fn pending_accept_recv_illegal_content_length_data() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);
        client
            .send_frame(
                frames::headers(1)
                    .request("POST", "https", "example.com", "/")
                    .field("content-length", "1"),
            )
            .await;
        client
            .send_frame(frames::data(1, &b"hello"[..]).eos())
            .await;
        client
            .recv_frame(frames::reset(1).protocol_error())
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .handshake(mock)
            .await
            .unwrap();

        assert!(s.next().await.is_none());
    };

    join(client, srv).await;
}

#[tokio::test]
async fn server_error_on_unclean_shutdown() {
    support::trace_init!();
    let (mock, mut client) = mock::new();
    let s = ServerBuilder::new().handshake(mock);

    client
        .write_all(b"PRI *")
        .await
        .expect("write");
    drop(client);

    assert!(s.await.is_err());
}

#[tokio::test]
async fn server_error_on_status_in_request() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);
        client
            .send_frame(frames::headers(1).status(StatusCode::OK))
            .await;
        client
            .recv_frame(frames::reset(1).protocol_error())
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .handshake(mock)
            .await
            .unwrap();

        assert!(s.next().await.is_none());
    };

    join(client, srv).await;
}

#[tokio::test]
async fn request_without_authority() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);
        client
            .send_frame(
                frames::headers(1)
                    .request("GET", "https", "", "/just-a-path")
                    .eos(),
            )
            .await;
        client
            .recv_frame(frames::headers(1).response(200).eos())
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .handshake(mock)
            .await
            .unwrap();

        let (req, mut resp) = s.next().await.unwrap().unwrap();
        assert_eq!(req.path_and_query().as_str(), "/just-a-path");
        resp.send_response(build_test_response())
            .unwrap();
        assert!(s.next().await.is_none());
    };

    join(client, srv).await;
}

#[tokio::test]
async fn send_reset_explicitly() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);
        client
            .send_frame(
                frames::headers(1)
                    .request("GET", "https", "example.com", "/")
                    .eos(),
            )
            .await;
        client
            .recv_frame(frames::reset(1).reason(Reason::ENHANCE_YOUR_CALM))
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .handshake(mock)
            .await
            .unwrap();

        let (_req, mut resp) = s.next().await.unwrap().unwrap();
        resp.send_reset(Reason::ENHANCE_YOUR_CALM);
        assert!(s.next().await.is_none());
    };

    join(client, srv).await;
}

#[tokio::test]
async fn send_reset_explicitly_does_not_affect_local_limit() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);
        for s in (1..9).step_by(2) {
            client
                .send_frame(
                    frames::headers(s)
                        .request("GET", "https", "example.com", "/")
                        .eos(),
                )
                .await;
            client
                .recv_frame(frames::reset(s).reason(Reason::INTERNAL_ERROR))
                .await;
        }
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .max_local_error_reset_streams(Some(3))
            .handshake(mock)
            .await
            .unwrap();

        for _ in (1..9).step_by(2) {
            let (_req, mut resp) = s.next().await.unwrap().unwrap();
            resp.send_reset(Reason::INTERNAL_ERROR);
        }
        assert!(s.next().await.is_none());
    };

    join(client, srv).await;
}

#[tokio::test]
async fn refused_requests_count_toward_local_reset_limit() {
    support::trace_init!();
    let (io, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_frame_eq(
            settings,
            frames::settings()
                .max_concurrent_streams(0)
                .disable_push(),
        );
        for id in [1, 3, 5] {
            client
                .send_frame(
                    frames::headers(id)
                        .request("GET", "https", "example.com", "/")
                        .eos(),
                )
                .await;
            if id < 5 {
                client
                    .recv_frame(frames::reset(id).refused())
                    .await;
            } else {
                client
                    .recv_frame(
                        frames::go_away(0)
                            .calm()
                            .data("too_many_internal_resets"),
                    )
                    .await;
            }
        }
    };

    let srv = async move {
        let mut conn = ServerBuilder::new()
            .max_concurrent_streams(0)
            .max_local_error_reset_streams(Some(2))
            .handshake(io)
            .await
            .unwrap();
        let err = conn.next().await.unwrap().unwrap_err();
        assert!(err.is_go_away());
        assert!(err.is_library());
        assert_eq!(err.reason(), Some(Reason::ENHANCE_YOUR_CALM));
    };

    join(client, srv).await;
}

#[tokio::test]
async fn extended_connect_protocol_disabled_by_default() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_eq!(settings.is_extended_connect_protocol_enabled(), None);

        client
            .send_frame(frames::headers(1).pseudo(Pseudo::request(
                Method::CONNECT,
                build_test_uri(),
                Protocol::from_static("the-bread-protocol").into(),
            )))
            .await;

        client
            .recv_frame(frames::reset(1).protocol_error())
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .handshake(mock)
            .await
            .unwrap();

        poll_fn(move |cx| s.poll_closed(cx))
            .await
            .expect("server");
    };

    join(client, srv).await;
}

// TODO: Connect request EOS ?
#[ignore]
#[tokio::test]
async fn extended_connect_protocol_enabled_during_handshake() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_eq!(
            settings.is_extended_connect_protocol_enabled(),
            Some(true)
        );

        client
            .send_frame(frames::headers(1).pseudo(Pseudo::request(
                Method::CONNECT,
                build_test_uri(),
                Protocol::from_static("the-bread-protocol").into(),
            )))
            .await;

        client
            .recv_frame(frames::reset(1).protocol_error())
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .enable_connect_protocol()
            .handshake(mock)
            .await
            .unwrap();

        //let (req, resp) = s.next().await.unwrap().unwrap();
        //assert_eq!(req.method(), Method::CONNECT);
        //dbg!(&req);

        // TODO: implement
        //assert_eq!(
        //    req.extensions()
        //        .get::<crate::ext::Protocol>(),
        //    Some(&crate::ext::Protocol::from_static("the-bread-protocol"))
        //);

        poll_fn(move |cx| s.poll_closed(cx))
            .await
            .expect("server");
    };

    join(client, srv).await;
}

#[tokio::test]
async fn reject_pseudo_protocol_on_non_connect_request() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_eq!(
            settings.is_extended_connect_protocol_enabled(),
            Some(true)
        );

        client
            .send_frame(frames::headers(1).pseudo(Pseudo::request(
                Method::GET,
                build_test_uri(),
                Some(Protocol::from_static("the-bread-protocol")),
            )))
            .await;

        client
            .recv_frame(frames::reset(1).protocol_error())
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .enable_connect_protocol()
            .handshake(mock)
            .await
            .unwrap();

        assert!(s.next().await.is_none());

        poll_fn(move |cx| s.poll_closed(cx))
            .await
            .expect("server");
    };

    join(client, srv).await;
}

#[tokio::test]
async fn reject_extended_connect_request_without_scheme() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_eq!(
            settings.is_extended_connect_protocol_enabled(),
            Some(true)
        );

        client
            .send_frame(frames::headers(1).pseudo(Pseudo {
                method: Method::CONNECT.into(),
                path: util::byte_str("/").into(),
                protocol: Protocol::from("the-bread-protocol").into(),
                ..Default::default()
            }))
            .await;

        client
            .recv_frame(frames::reset(1).protocol_error())
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .enable_connect_protocol()
            .handshake(mock)
            .await
            .unwrap();

        assert!(s.next().await.is_none());

        poll_fn(move |cx| s.poll_closed(cx))
            .await
            .expect("server");
    };

    join(client, srv).await;
}

#[tokio::test]
async fn reject_extended_connect_request_without_path() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_eq!(
            settings.is_extended_connect_protocol_enabled(),
            Some(true)
        );

        client
            .send_frame(frames::headers(1).pseudo(Pseudo {
                method: Method::CONNECT.into(),
                scheme: util::byte_str("https").into(),
                protocol: Protocol::from("the-bread-protocol").into(),
                ..Default::default()
            }))
            .await;

        client
            .recv_frame(frames::reset(1).protocol_error())
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .enable_connect_protocol()
            .handshake(mock)
            .await
            .unwrap();

        assert!(s.next().await.is_none());

        poll_fn(move |cx| s.poll_closed(cx))
            .await
            .expect("server");
    };

    join(client, srv).await;
}

#[tokio::test]
async fn reject_informational_status_header_in_request() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let _ = client.assert_server_handshake().await;
        let status_code = 128;
        assert!(
            StatusCode::from_u16(status_code)
                .unwrap()
                .is_informational()
        );

        client
            .send_frame(frames::headers(1).response(status_code))
            .await;

        client
            .recv_frame(frames::reset(1).protocol_error())
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .handshake(mock)
            .await
            .unwrap();

        poll_fn(move |cx| s.poll_closed(cx))
            .await
            .expect("server");
    };

    join(client, srv).await;
}

#[tokio::test]
async fn client_drop_connection_without_close_notify() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let _ = client.assert_server_handshake().await;
        client
            .send_frame(
                frames::headers(1)
                    .request("GET", "https", "example.com", "/")
                    .eos(),
            )
            .await;
        client
            .recv_frame(frames::headers(1).response(200).eos())
            .await;

        // Client closed without notify causing UnexpectedEof
        client.close_without_notify();
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .max_concurrent_streams(1)
            .handshake(mock)
            .await
            .unwrap();

        let (req, mut resp) = s.next().await.unwrap().unwrap();
        assert_eq!(req.method(), &Method::GET);
        resp.send_response(build_test_response())
            .unwrap();

        // Step the conn state forward and hitting the EOF
        // But we have no outstanding request from client to be satisfied,
        // so we should not return an error
        poll_fn(move |cx| s.poll_closed(cx))
            .await
            .expect("server");
    };

    join(client, srv).await;
}

#[tokio::test]
async fn init_window_size_smaller_than_default_should_use_default_before_ack()
{
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        // Client can send in some data before ACK;
        // Server needs to make sure the Recv stream has default window size
        // as per https://datatracker.ietf.org/doc/html/rfc9113#name-initial-flow-control-window
        client.write_preface().await;
        client
            .send(frame::Settings::default().into())
            .await
            .unwrap();
        client
            .next()
            .await
            .expect("unexpected EOF")
            .unwrap();
        client
            .send_frame(frames::headers(1).request(
                "GET",
                "https",
                "example.com",
                "/",
            ))
            .await;
        client
            .send_frame(frames::data(1, &b"hello"[..]).eos())
            .await;
        client
            .send(frame::Settings::ack().into())
            .await
            .unwrap();
        client.next().await;
        client
            .recv_frame(frames::headers(1).response(200).eos())
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .max_concurrent_streams(1)
            .initial_window_size(1)
            .handshake(mock)
            .await
            .unwrap();

        let (req, mut resp) = s.next().await.unwrap().unwrap();
        assert_eq!(req.method(), &Method::GET);
        resp.send_response(build_test_response())
            .unwrap();

        // Step the conn state forward and hitting the EOF
        // But we have no outstanding request from client to be satisfied,
        // so we should not return an error
        poll_fn(move |cx| s.poll_closed(cx))
            .await
            .expect("server");
    };

    join(client, srv).await;
}

#[tokio::test]
async fn serve_response_empty_body() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);
        client
            .send_frame(
                frames::headers(1)
                    .request("GET", "https", "example.com", "/")
                    .eos(),
            )
            .await;
        client
            .recv_frame(frames::headers(1).response(200))
            .await;
        client
            .recv_frame(frames::data(1, vec![]).eos())
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .handshake(mock)
            .await
            .unwrap();
        let (req, mut sender) = s.accept().await.unwrap().unwrap();
        assert_eq!(req.method(), &Method::GET);
        let mut resp = build_test_response();
        resp.set_body(BytesMut::new());
        sender.send_response(resp).unwrap();
        assert!(s.accept().await.is_none());
    };

    join(client, srv).await;
}

#[tokio::test]
async fn reject_malformed_path() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);

        client
            .send_frame(
                frames::headers(1)
                    .pseudo(Pseudo {
                        method: Method::GET.into(),
                        scheme: util::byte_str("https").into(),
                        authority: util::byte_str("example.com").into(),
                        path: util::byte_str("/bad path").into(),
                        ..Default::default()
                    })
                    .eos(),
            )
            .await;

        client
            .recv_frame(frames::reset(1).protocol_error())
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .handshake(mock)
            .await
            .unwrap();
        assert!(s.accept().await.is_none());
    };

    join(client, srv).await;
}

#[tokio::test]
async fn server_enforces_max_header_list_size_before_settings_ack() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        client.write_preface().await;
        client
            .send_frame(frames::settings())
            .await;
        client
            .recv_frame(
                frames::settings()
                    .max_header_list_size(64)
                    .disable_push(),
            )
            .await;
        client
            .recv_frame(frames::settings_ack())
            .await;

        // Send abusive headers before sending SETTINGS ACK to the server.
        client
            .send_frame(
                frames::headers(1)
                    .request("GET", "https", "example.com", "/")
                    .field("x-abuse", "a".repeat(200))
                    .eos(),
            )
            .await;

        client
            .recv_frame(
                frames::go_away(0)
                    .calm()
                    .data("header_list_way_too_large"),
            )
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .max_header_list_size(64)
            .handshake(mock)
            .await
            .unwrap();

        let err = s
            .next()
            .await
            .unwrap()
            .expect_err("server");
        assert!(err.is_go_away());
        assert!(err.is_library());
        assert_eq!(err.reason(), Some(Reason::ENHANCE_YOUR_CALM));
    };

    join(client, srv).await;
}

#[tokio::test]
async fn reject_initial_settings_ack_in_server_handshake() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let client = async move {
        client.write_preface().await;
        client
            .send_frame(frames::settings_ack())
            .await;
        client
            .recv_frame(frames::settings().disable_push())
            .await;
        client.recv_eof().await;
    };

    let srv = async move {
        let Err(err) = ServerBuilder::new()
            .handshake(mock)
            .await
        else {
            panic!("initial SETTINGS ACK must fail server handshake");
        };
        assert!(matches!(
            err,
            preface::PrefaceError::WrongFrame(frame::Kind::Settings)
        ));
    };

    join(client, srv).await;
}

#[tokio::test]
async fn send_response_stalled_on_window_survives_drop() {
    support::trace_init!();
    let (mock, mut client) = mock::new();
    let (stalled_tx, stalled_rx) = tokio::sync::oneshot::channel::<()>();

    let client = async move {
        let settings = client
            .assert_server_handshake_with_settings(
                frames::settings().initial_window_size(5),
            )
            .await;
        assert_default_settings!(settings);
        client
            .send_frame(
                frames::headers(1)
                    .request("GET", "https", "example.com", "/")
                    .eos(),
            )
            .await;
        client
            .recv_frame(frames::headers(1).response(200))
            .await;
        client
            .recv_frame(frames::data(1, "hello"))
            .await;
        stalled_tx.send(()).unwrap();

        // Dropping SendResponse while stalled must not emit RST_STREAM.
        client.ping_pong([1; 8]).await;
        client
            .send_frame(frames::window_update(1, 5))
            .await;
        client
            .recv_frame(frames::data(1, "world").eos())
            .await;
    };

    let srv = async move {
        let mut s = ServerBuilder::new()
            .handshake(mock)
            .await
            .unwrap();
        let (_req, mut resp) = s.accept().await.unwrap().unwrap();
        let rsp = Response::builder()
            .status(200)
            .body(BytesMut::from(&b"helloworld"[..]))
            .build()
            .unwrap();
        resp.send_response(rsp).unwrap();

        match select(
            Box::pin(stalled_rx),
            Box::pin(poll_fn(|cx| s.poll_closed(cx))),
        )
        .await
        {
            Either::Left((res, _)) => res.unwrap(),
            Either::Right((res, _)) => panic!("unexpected close: {res:?}"),
        }
        drop(resp);

        assert!(s.accept().await.is_none());
    };

    join(client, srv).await;
}
