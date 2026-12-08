use support::prelude::*;

#[tokio::test]
async fn buffer_limit() {
    support::trace_init!();
    let payload = [0u8; 10];

    let (io, mut srv) = mock::new();

    let client_fut = async move {
        let (mut conn, mut client) = ClientBuilder::new()
            .max_recv_buffer_size(20)
            .handshake(io)
            .await
            .unwrap();
        let request = build_test_request();
        let resp = client.send_request(request).unwrap();
        let mut err = conn.drive(resp).await.unwrap_err();
        assert!(err.err().is_buffer_limit_error());
        let partial = err.take_partial_response().unwrap();
        assert_eq!(partial.body_as_ref().unwrap().len(), 30);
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
    };
    join(srv_fut, client_fut).await;
}

#[tokio::test]
async fn local_reset_releases_data_frame_budget() {
    support::trace_init!();
    let (mock, mut client) = mock::new();

    let srv_fut = async move {
        let mut s = ServerBuilder::new()
            .max_recv_buffer_size(2)
            .data_frame_budget(600)
            .handshake(mock)
            .await
            .unwrap();

        // None of these streams is accepted: each body is reset locally
        // when it exceeds the receive buffer limit. The reset must release
        // the DATA-frame budget charged for the buffered frames.
        poll_fn(|cx| s.poll_closed(cx))
            .await
            .expect("server");
    };

    let client_fut = async move {
        let settings = client.assert_server_handshake().await;
        assert_default_settings!(settings);

        // Each 1-byte DATA frame charges 255 units of the connection-wide
        // budget (DEFAULT_DATA_FRAME_OVERHEAD_THRESHOLD - 1). If a reset
        // leaks that charge, stream 5 exhausts the 600-unit budget and the
        // server closes the connection with ENHANCE_YOUR_CALM.
        for id in [1u32, 3, 5] {
            client
                .send_frame(
                    frames::headers(id).request("POST", "https", "a.b", "/"),
                )
                .await;
            client
                .send_frame(frames::data(id, vec![0u8; 1]))
                .await;
            client
                .send_frame(frames::data(id, vec![0u8; 2]))
                .await;
            client
                .recv_frame(frames::reset(id).internal_error())
                .await;
        }

        client.ping_pong([9; 8]).await;
    };

    join(srv_fut, client_fut).await;
}
