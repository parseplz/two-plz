use support::prelude::*;

#[tokio::test]
async fn send_100_continue() {
    support::trace_init!();
    let (io, mut client) = mock::new();

    let client = async move {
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
            .send_frame(frames::data(1, &b"request body"[..]).eos())
            .await;

        // Expect 100 Continue response first
        client
            .recv_frame(frames::headers(1).response(StatusCode::CONTINUE))
            .await;

        // Expect final response
        client
            .recv_frame(frames::headers(1).response(StatusCode::OK).eos())
            .await;
    };

    let srv = async move {
        let mut srv = ServerBuilder::new()
            .handshake(io)
            .await
            .expect("handshake");
        let (req, mut stream) = srv.accept().await.unwrap().unwrap();

        assert_eq!(req.method(), &Method::POST);

        let continue_response = Response::builder()
            .status(100)
            .build()
            .unwrap();
        stream
            .send_informational(continue_response)
            .unwrap();

        let rsp = Response::builder()
            .status(200)
            .build()
            .unwrap();
        stream.send_response(rsp).unwrap();

        assert!(srv.accept().await.is_none());
    };

    join(client, srv).await;
}

#[tokio::test]
async fn send_103_early_hints() {
    support::trace_init!();
    let (io, mut client) = mock::new();

    let link = "</style.css>; rel=preload; as=style, \
        </script.js>; rel=preload; as=script";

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
            .recv_frame(
                frames::headers(1)
                    .response(103)
                    .field("link", link),
            )
            .await;

        client
            .recv_frame(frames::headers(1).response(StatusCode::OK).eos())
            .await;
    };

    let srv = async move {
        let mut srv = ServerBuilder::new()
            .handshake(io)
            .await
            .expect("handshake");
        let (req, mut stream) = srv.accept().await.unwrap().unwrap();

        assert_eq!(req.method(), &Method::GET);

        let mut headers = HeaderMap::new();
        headers.insert("link", link);
        let early_hints = Response::builder()
            .status(103)
            .headers(headers)
            .build()
            .unwrap();
        stream
            .send_informational(early_hints)
            .unwrap();

        let rsp = Response::builder()
            .status(200)
            .build()
            .unwrap();
        stream.send_response(rsp).unwrap();

        assert!(srv.accept().await.is_none());
    };

    join(client, srv).await;
}

#[tokio::test]
async fn send_multiple_informational_responses() {
    support::trace_init!();
    let (io, mut client) = mock::new();

    let client = async move {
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
            .send_frame(frames::data(1, &b"request body"[..]).eos())
            .await;

        client
            .recv_frame(frames::headers(1).response(StatusCode::CONTINUE))
            .await;

        client
            .recv_frame(
                frames::headers(1)
                    .response(103)
                    .field("link", "</style.css>; rel=preload; as=style"),
            )
            .await;

        client
            .recv_frame(frames::headers(1).response(StatusCode::OK).eos())
            .await;
    };

    let srv = async move {
        let mut srv = ServerBuilder::new()
            .handshake(io)
            .await
            .expect("handshake");
        let (req, mut stream) = srv.accept().await.unwrap().unwrap();

        assert_eq!(req.method(), &Method::POST);

        let continue_response = Response::builder()
            .status(100)
            .build()
            .unwrap();
        stream
            .send_informational(continue_response)
            .unwrap();

        let mut headers = HeaderMap::new();
        headers.insert("link", "</style.css>; rel=preload; as=style");
        let early_hints = Response::builder()
            .status(103)
            .headers(headers)
            .build()
            .unwrap();
        stream
            .send_informational(early_hints)
            .unwrap();

        let rsp = Response::builder()
            .status(200)
            .build()
            .unwrap();
        stream.send_response(rsp).unwrap();

        assert!(srv.accept().await.is_none());
    };

    join(client, srv).await;
}

#[tokio::test]
async fn invalid_informational_status_returns_error() {
    support::trace_init!();
    let (io, mut client) = mock::new();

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
            .recv_frame(frames::headers(1).response(StatusCode::OK).eos())
            .await;
    };

    let srv = async move {
        let mut srv = ServerBuilder::new()
            .handshake(io)
            .await
            .expect("handshake");
        let (req, mut stream) = srv.accept().await.unwrap().unwrap();

        assert_eq!(req.method(), &Method::GET);

        let invalid_response = Response::builder()
            .status(200)
            .build()
            .unwrap();
        let result = stream.send_informational(invalid_response);

        assert!(result.is_err());
        let err_msg = format!("{}", result.unwrap_err());
        assert!(err_msg.contains("invalid informational status code"));

        let rsp = Response::builder()
            .status(200)
            .build()
            .unwrap();
        stream.send_response(rsp).unwrap();

        assert!(srv.accept().await.is_none());
    };

    join(client, srv).await;
}

#[tokio::test]
async fn send_informational_after_send_response_returns_error() {
    support::trace_init!();
    let (io, mut client) = mock::new();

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
            .recv_frame(frames::headers(1).response(StatusCode::OK).eos())
            .await;
    };

    let srv = async move {
        let mut srv = ServerBuilder::new()
            .handshake(io)
            .await
            .expect("handshake");
        let (_req, mut stream) = srv.accept().await.unwrap().unwrap();

        let rsp = Response::builder()
            .status(200)
            .build()
            .unwrap();
        stream.send_response(rsp).unwrap();

        let late_1xx = Response::builder()
            .status(100)
            .build()
            .unwrap();
        assert!(matches!(
            stream.send_informational(late_1xx),
            Err(two_plz::codec::UserError::UnexpectedFrameType)
        ));

        assert!(srv.accept().await.is_none());
    };

    join(client, srv).await;
}

#[tokio::test]
async fn client_poll_informational_responses_none() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let (sync_sender, sync_receiver) = tokio::sync::oneshot::channel::<()>();

    let srv = async move {
        let recv_settings = srv.assert_client_handshake().await;
        assert_default_settings!(recv_settings);

        srv.recv_frame(
            frames::headers(1)
                .request("GET", "https", "http2.akamai.com", "/")
                .eos(),
        )
        .await;

        // Send final response directly
        srv.send_frame(frames::headers(1).response(StatusCode::OK))
            .await;

        // The server may not close the stream immediately.
        // Let's simulate this by waiting from client.
        // Continue after the client received the response headers
        tokio::time::timeout(Duration::from_secs(4), sync_receiver)
            .await
            .expect("Client blocked on informational headers")
            .unwrap();
        srv.send_frame(frames::data(1, &b"request body"[..]).eos())
            .await;
    };

    let client = async move {
        let (conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .expect("handshake");

        let request = build_test_request();
        let mut response_future = client.send_request(request).unwrap();

        let conn_fut = async move {
            conn.await.expect("connection error");
        };

        let response_fut = async move {
            // Poll for informational responses
            loop {
                match poll_fn(|cx| response_future.poll_informational(cx))
                    .await
                {
                    Some(Ok(rsp)) => {
                        panic!("Unexpected informational response {:?}", rsp)
                    }
                    Some(Err(e)) => {
                        panic!("Error polling informational: {:?}", e)
                    }
                    None => break,
                }
            }
            // Let the server continue sending responses
            sync_sender.send(()).unwrap();

            // Get the final response
            let response = response_future.await.expect("response error");
            assert_eq!(response.status(), &StatusCode::OK);
            assert_eq!(
                response.body_as_ref().unwrap().as_ref(),
                b"request body"
            );
        };

        join(conn_fut, response_fut).await;
    };

    join(srv, client).await;
}

#[tokio::test]
async fn client_poll_informational_responses() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let srv = async move {
        let recv_settings = srv.assert_client_handshake().await;
        assert_default_settings!(recv_settings);

        srv.recv_frame(
            frames::headers(1)
                .request("GET", "https", "http2.akamai.com", "/")
                .eos(),
        )
        .await;

        srv.send_frame(
            frames::headers(1)
                .response(103)
                .field("link", "</style.css>; rel=preload"),
        )
        .await;

        srv.send_frame(frames::headers(1).response(StatusCode::OK).eos())
            .await;
    };

    let client = async move {
        let (conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .expect("handshake");

        let request = build_test_request();
        let mut response_future = client.send_request(request).unwrap();

        let conn_fut = async move {
            conn.await.expect("connection error");
        };

        let response_fut = async move {
            loop {
                match poll_fn(|cx| response_future.poll_informational(cx)).await
                {
                    Some(Ok(info_response)) => {
                        assert_eq!(*info_response.status(), 103);
                        assert_eq!(
                            info_response
                                .headers()
                                .value_of_key("link")
                                .unwrap(),
                            b"</style.css>; rel=preload"
                        );
                        break;
                    }
                    Some(Err(e)) => {
                        panic!("Error polling informational: {:?}", e)
                    }
                    None => break,
                }
            }

            let response = response_future
                .await
                .expect("response error");
            assert_eq!(response.status(), &StatusCode::OK);
        };

        join(conn_fut, response_fut).await;
    };

    join(srv, client).await;
}

#[tokio::test]
async fn informational_responses_with_body_streaming() {
    support::trace_init!();
    let (io, mut client) = mock::new();

    let client = async move {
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
            .send_frame(frames::data(1, &b"chunk1"[..]))
            .await;
        client
            .send_frame(frames::data(1, &b"chunk2"[..]).eos())
            .await;

        client
            .recv_frame(frames::headers(1).response(StatusCode::CONTINUE))
            .await;

        client
            .recv_frame(
                frames::headers(1)
                    .response(103)
                    .field("link", "</resource.js>; rel=preload"),
            )
            .await;

        client
            .recv_frame(frames::headers(1).response(StatusCode::OK))
            .await;

        client
            .recv_frame(frames::data(1, &b"response data"[..]).eos())
            .await;
    };

    let srv = async move {
        let mut srv = ServerBuilder::new()
            .handshake(io)
            .await
            .expect("handshake");
        let (req, mut stream) = srv.accept().await.unwrap().unwrap();

        assert_eq!(req.method(), &Method::POST);
        assert_eq!(req.body_as_ref().unwrap().as_ref(), b"chunk1chunk2");

        let continue_response = Response::builder()
            .status(100)
            .build()
            .unwrap();
        stream
            .send_informational(continue_response)
            .unwrap();

        let mut headers = HeaderMap::new();
        headers.insert("link", "</resource.js>; rel=preload");
        let early_hints = Response::builder()
            .status(103)
            .headers(headers)
            .build()
            .unwrap();
        stream
            .send_informational(early_hints)
            .unwrap();

        let rsp = Response::builder()
            .status(200)
            .body(BytesMut::from(&b"response data"[..]))
            .build()
            .unwrap();
        stream.send_response(rsp).unwrap();

        assert!(srv.accept().await.is_none());
    };

    join(client, srv).await;
}

#[tokio::test]
async fn client_recv_response_multiple_informational_then_final() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let (continue_tx, continue_rx) =
        tokio::sync::oneshot::channel::<()>();
    let (hints_tx, hints_rx) =
        tokio::sync::oneshot::channel::<()>();

    let srv = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);

        srv.recv_frame(
            frames::headers(1)
                .request("GET", "https", "http2.akamai.com", "/")
                .eos(),
        )
        .await;

        srv.send_frame(frames::headers(1).response(StatusCode::CONTINUE))
            .await;
        continue_rx.await.expect("client received 100");

        srv.send_frame(
            frames::headers(1)
                .response(103)
                .field("link", "</style.css>; rel=preload; as=style"),
        )
        .await;
        hints_rx.await.expect("client received 103");

        srv.send_frame(frames::headers(1).response(StatusCode::OK).eos())
            .await;
    };

    let client = async move {
        let (conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .expect("handshake");

        let mut responses = client
            .send_request(build_test_request())
            .unwrap();

        let conn_fut = async move {
            conn.await.expect("connection error");
        };

        let responses_fut = async move {
            let response = responses
                .recv_response()
                .await
                .expect("first response")
                .expect("first response error");
            assert_eq!(response.status(), &StatusCode::CONTINUE);
            continue_tx.send(()).unwrap();

            let response = responses
                .recv_response()
                .await
                .expect("second response")
                .expect("second response error");
            assert_eq!(response.status().as_u16(), 103);
            assert_eq!(
                response.headers().value_of_key("link").unwrap(),
                b"</style.css>; rel=preload; as=style"
            );
            hints_tx.send(()).unwrap();

            let response = responses
                .recv_response()
                .await
                .expect("final response")
                .expect("final response error");
            assert_eq!(response.status(), &StatusCode::OK);

            assert!(
                responses.recv_response().await.is_none(),
                "stream must end after the final response"
            );
        };

        join(conn_fut, responses_fut).await;
    };

    join(srv, client).await;
}

#[tokio::test]
async fn client_await_skips_multiple_informational_responses() {
    support::trace_init!();
    let (io, mut srv) = mock::new();

    let srv_fut = async move {
        let settings = srv.assert_client_handshake().await;
        assert_default_settings!(settings);

        srv.recv_frame(
            frames::headers(1)
                .request("GET", "https", "http2.akamai.com", "/")
                .eos(),
        )
        .await;

        // Multiple informational responses before the final response.
        srv.send_frame(frames::headers(1).response(StatusCode::CONTINUE))
            .await;
        srv.send_frame(
            frames::headers(1)
                .response(103)
                .field("link", "</style.css>; rel=preload; as=style"),
        )
        .await;

        srv.send_frame(
            frames::headers(1)
                .response(StatusCode::OK)
                .field("content-length", "2"),
        )
        .await;
        srv.send_frame(frames::data(1, "ok").eos())
            .await;
    };

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .handshake(io)
            .await
            .expect("handshake");

        let response_future =
            client.send_request(build_test_request()).unwrap();

        // Deliberately await the Future, not the Stream/recv_response API.
        // Both 1xx responses must be skipped and only the final 200 returned.
        let response = conn
            .drive(response_future)
            .await
            .expect("final response");

        assert_eq!(response.status(), &StatusCode::OK);
        assert_eq!(response.body_as_ref().unwrap().as_ref(), b"ok");

        conn.await.expect("connection");
    };

    join(srv_fut, client_fut).await;
}
