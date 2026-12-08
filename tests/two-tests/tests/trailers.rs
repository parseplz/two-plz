use support::prelude::*;

#[tokio::test]
async fn recv_trailers_only() {
    support::trace_init!();

    let mock = mock_io::Builder::new()
        .handshake()
        // Write GET /
        .write(&[
            0, 0, 0x10, 1, 5, 0, 0, 0, 1, 0x82, 0x87, 0x41, 0x8B, 0x9D, 0x29,
            0xAC, 0x4B, 0x8F, 0xA8, 0xE9, 0x19, 0x97, 0x21, 0xE9, 0x84,
        ])
        // Read response
        .read(&[
            0, 0, 1, 1, 4, 0, 0, 0, 1, 0x88, 0, 0, 9, 1, 5, 0, 0, 0, 1, 0x40,
            0x84, 0x42, 0x46, 0x9B, 0x51, 0x82, 0x3F, 0x5F,
        ])
        .build();

    let (mut conn, mut client) = ClientBuilder::new()
        .handshake(mock)
        .await
        .unwrap();

    // Send the request
    let request = build_test_request();
    let resp_fut = client.send_request(request).unwrap();
    let resp: Response = conn.run(resp_fut).await.unwrap();
    let trailers = resp.trailers().unwrap();
    assert_eq!(trailers.iter().len(), 1);
    let mut map = HeaderMap::new();
    map.insert("status", "ok");
    assert_eq!(trailers, &map);
    conn.await.unwrap();
}

#[tokio::test]
async fn send_trailers_immediately() {
    support::trace_init!();

    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();

        let mut request = build_test_request();

        let mut trailers = HeaderMap::new();
        trailers.insert("zomg", "hello");
        request.set_trailers(trailers);

        tracing::info!("sending request with trailers");
        let response_fut = client.send_request(request).unwrap();

        let response = conn.drive(response_fut).await.unwrap();
        assert_eq!(response.status(), &StatusCode::OK);
        assert_eq!(response.body_as_ref(), Some(&"hello world"[..].into()));
        assert!(response.trailers().is_none());
        idle_ms(100).await;
        conn.await.unwrap();
    };

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);

        srv.recv_frame(frames::headers(1).request(
            "GET",
            "https",
            "http2.akamai.com",
            "/",
        ))
        .await;

        srv.recv_frame(
            frames::headers(1)
                .field("zomg", "hello") // expected trailer
                .eos(),
        )
        .await;
        srv.send_frame(frames::headers(1).response(200))
            .await;
        srv.send_frame(frames::data(1, b"hello world").eos())
            .await;
        idle_ms(100).await;
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn send_trailers_rejects_connection_specific_headers() {
    // RFC 9113 §8.2.2: endpoints MUST NOT *generate* an HTTP/2 message containing
    // connection-specific header fields. That obligation applies to trailer HEADERS
    // blocks just as it does to the main header block.
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);
        // Rejected calls never hit the wire; the valid request opens stream 1
        // and closes cleanly with its valid trailer.
        srv.recv_frame(frames::headers(1).request(
            "POST",
            "https",
            "example.com",
            "/",
        ))
        .await;
        srv.recv_frame(frames::data(1, "hello"))
            .await;
        srv.recv_frame(
            frames::headers(1)
                .field("x-trailer", "ok")
                .eos(),
        )
        .await;
        srv.send_frame(frames::headers(1).response(200).eos())
            .await;
    };

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .expect("handshake");

        // Every connection-specific header must be rejected in a trailer block.
        for name in [
            "connection",
            "keep-alive",
            "proxy-connection",
            "transfer-encoding",
            "upgrade",
        ] {
            let mut request = build_test_request_post("example.com");
            let mut trailers = HeaderMap::new();
            trailers.insert(name, "x");
            request.set_trailers(trailers);
            let err = client
                .send_request(request)
                .expect_err(name);
            assert_eq!(err.to_string(), "user error: malformed headers");
        }
        // TE is connection-specific unless it is exactly `TE: trailers`.
        let mut request = build_test_request_post("example.com");
        let mut te_bad = HeaderMap::new();
        te_bad.insert("te", "chunked");
        request.set_trailers(te_bad);
        let err = client
            .send_request(request)
            .expect_err("te: chunked");
        assert_eq!(err.to_string(), "user error: malformed headers");

        // A subsequent request with a valid trailer opens stream 1 normally.
        let mut request = build_test_request_post("example.com");
        let mut good = HeaderMap::new();
        good.insert("x-trailer", "ok");
        request.set_trailers(good);
        let response = client
            .send_request(request)
            .expect("valid trailer should send");

        let response = conn.drive(response).await.unwrap();
        assert_eq!(response.status(), &StatusCode::OK);
        drop(client);
        conn.await.unwrap();
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn send_response_trailers_rejects_connection_specific_headers() {
    support::trace_init!();
    let (io, mut client) = mock::new();

    let client_fut = async move {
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
            .recv_frame(
                frames::headers(1)
                    .field("x-trailer", "ok")
                    .eos(),
            )
            .await;
    };

    let srv_fut = async move {
        let mut srv = ServerBuilder::new()
            .handshake(io)
            .await
            .expect("handshake");

        let (_req, mut resp_handle) = srv.accept().await.unwrap().unwrap();

        for name in [
            "connection",
            "keep-alive",
            "proxy-connection",
            "transfer-encoding",
            "upgrade",
        ] {
            let mut resp = build_test_response();
            let mut trailers = HeaderMap::new();
            trailers.insert(name, "x");
            resp.set_trailers(trailers);
            let err = resp_handle
                .send_response(resp)
                .expect_err(name);
            assert_eq!(err.to_string(), "malformed headers");
        }

        let mut resp = build_test_response();
        let mut te_bad = HeaderMap::new();
        te_bad.insert("te", "chunked");
        resp.set_trailers(te_bad);
        let err = resp_handle
            .send_response(resp)
            .expect_err("te: chunked");
        assert_eq!(err.to_string(), "malformed headers");

        // The rejections above must not have transitioned stream state:
        // a clean response with valid trailers still sends on the same stream.
        let mut resp = build_test_response();
        let mut good = HeaderMap::new();
        good.insert("x-trailer", "ok");
        resp.set_trailers(good);
        resp_handle
            .send_response(resp)
            .expect("valid trailer response should send");

        assert!(srv.accept().await.is_none());
    };

    join(client_fut, srv_fut).await;
}

#[tokio::test]
async fn send_trailers_no_body_closes_stream() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let srv_fut = async move {
        let settings = srv
            .assert_client_handshake_with_settings(
                frames::settings().max_concurrent_streams(1),
            )
            .await;
        assert_default_settings!(settings);

        for (id, val) in [(1, "1"), (3, "2")] {
            srv.recv_frame(frames::headers(id).request(
                "GET",
                "https",
                "http2.akamai.com",
                "/",
            ))
            .await;
            srv.recv_frame(
                frames::headers(id)
                    .field("x-trailer", val)
                    .eos(),
            )
            .await;
            srv.send_frame(frames::headers(id).response(200).eos())
                .await;
            srv.ping_pong([id as u8; 8]).await;
        }
    };

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .expect("handshake");

        for val in ["1", "2"] {
            let mut req = build_test_request();
            let mut trailers = HeaderMap::new();
            trailers.insert("x-trailer", val);
            req.set_trailers(trailers);

            let resp_fut = client
                .send_request(req)
                .expect("send request");
            let resp = tokio::time::timeout(
                Duration::from_secs(1),
                conn.drive(resp_fut),
            )
            .await
            .expect("concurrency slot should be released")
            .expect("response");
            assert_eq!(resp.status(), &StatusCode::OK);
        }

        drop(client);
        conn.await
            .expect("connection closed cleanly");
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn send_response_trailers_no_body_closes_stream() {
    support::trace_init!();
    let (io, mut client) = mock::new();

    let client_fut = async move {
        let settings = client.assert_server_handshake().await;
        assert_frame_eq(
            settings,
            frames::settings()
                .max_concurrent_streams(1)
                .disable_push(),
        );

        for (id, val) in [(1, "1"), (3, "2")] {
            client
                .send_frame(
                    frames::headers(id)
                        .request("GET", "https", "example.com", "/")
                        .eos(),
                )
                .await;
            client
                .recv_frame(frames::headers(id).response(200))
                .await;
            client
                .recv_frame(
                    frames::headers(id)
                        .field("x-trailer", val)
                        .eos(),
                )
                .await;
        }
        client.ping_pong([1; 8]).await;
    };

    let srv_fut = async move {
        let mut srv = ServerBuilder::new()
            .max_concurrent_streams(1)
            .handshake(io)
            .await
            .expect("handshake");

        let mut held = Vec::new();
        for val in ["1", "2"] {
            let (_req, mut resp_handle) = srv
                .accept()
                .await
                .expect("accept")
                .expect("request");
            let mut resp = build_test_response();
            let mut trailers = HeaderMap::new();
            trailers.insert("x-trailer", val);
            resp.set_trailers(trailers);
            resp_handle
                .send_response(resp)
                .expect("send response");
            held.push(resp_handle);
        }
        drop(held);

        assert!(srv.accept().await.is_none());
    };

    join(client_fut, srv_fut).await;
}

#[tokio::test]
async fn recv_trailers_without_eos_resets_stream() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .unwrap();
        let r1 = client
            .send_request(build_test_request())
            .unwrap();
        let r3 = client
            .send_request(build_test_request())
            .unwrap();

        let err1 = conn.drive(r1).await.unwrap_err();
        assert!(err1.err().is_reset());
        assert_eq!(err1.err().reason(), Some(Reason::PROTOCOL_ERROR));

        let ok3 = conn.drive(r3).await.unwrap();
        assert_eq!(ok3.status(), &StatusCode::NO_CONTENT);
        conn.await.unwrap();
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
        srv.send_frame(frames::headers(1).response(200))
            .await;
        srv.send_frame(frames::headers(1).field("x-trailer", "bad"))
            .await;
        srv.recv_frame(frames::reset(1).protocol_error())
            .await;
        srv.send_frame(frames::headers(3).response(204).eos())
            .await;
    };

    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn server_recv_trailers_without_eos_resets_stream() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let srv_fut = async move {
        let mut srv = ServerBuilder::new()
            .handshake(mock)
            .await
            .unwrap();
        assert!(srv.accept().await.is_none());
    };

    let client_fut = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);
        client
            .send_frame(frames::headers(1).request(
                "POST",
                "https",
                "example.com",
                "/",
            ))
            .await;
        client
            .send_frame(frames::headers(1).field("x-trailer", "bad"))
            .await;
        client
            .recv_frame(frames::reset(1).protocol_error())
            .await;
    };

    join(client_fut, srv_fut).await;
}
