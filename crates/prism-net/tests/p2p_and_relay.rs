use prism_net::{
    connect_client, read_control, recv_video_uni_frame, send_video_frame, write_control,
    ConnectTarget, HostNetEndpoint,
};
use prism_proto::{
    ColorSpace, ControlMessage, EncodedFrame, InputEvent, LosslessTileDecoder, LosslessTileEncoder,
    TransportMode, VideoCodec,
};
use std::time::Duration;

#[tokio::test]
async fn signaling_p2p_hole_punch_and_encrypted_relay_end_to_end() {
    // 1. Spawn local signaling + STUN + E2EE relay server
    let server = prism_server::spawn_server("127.0.0.1:0".parse().unwrap())
        .await
        .expect("spawn prism-server");

    // 2. Spawn host registered with peer_id 123_456_789
    let peer_id = 123_456_789u64;
    let host = HostNetEndpoint::bind("127.0.0.1:0".parse().unwrap(), peer_id, Some(server.local_addr))
        .await
        .expect("bind host");

    // Give host a moment to complete RegisterHost -> RegisterAck
    tokio::time::sleep(Duration::from_millis(250)).await;

    // Accept two sequential clients: (A) P2P Hole-Punch, (B) Forced E2EE Relay
    let host_ep = host.endpoint.clone();
    let host_task = tokio::spawn(async move {
        for _ in 0..2 {
            let incoming = host_ep.accept().await.expect("incoming conn");
            let conn = incoming.await.expect("accept QUIC");
            let (mut send, mut recv) = conn.accept_bi().await.expect("accept bi");

            // Echo a Ping -> Pong and verify InputEvent arrives reliably
            let ping = read_control(&mut recv).await.expect("read ping");
            match ping {
                ControlMessage::Ping { client_ts_us } => {
                    write_control(
                        &mut send,
                        &ControlMessage::Pong {
                            client_ts_us,
                            host_ts_us: 999,
                        },
                    )
                    .await
                    .expect("write pong");
                }
                other => panic!("expected Ping, got {other:?}"),
            }

            let input = read_control(&mut recv).await.expect("read input");
            assert!(matches!(
                input,
                ControlMessage::Input(InputEvent::Key {
                    scancode: 0x1E,
                    extended: false,
                    pressed: true
                })
            ));

            // Encode a real 64x64 lossless RGB tile frame and send it over QUIC
            let mut bgra = vec![0u8; 64 * 64 * 4];
            for px in bgra.chunks_exact_mut(4) {
                px[0] = 10; // B
                px[1] = 200; // G
                px[2] = 250; // R
                px[3] = 255;
            }
            let mut enc = LosslessTileEncoder::new(1);
            let (tile_data, is_kf) = enc
                .encode(&bgra, 64, 64, 64 * 4, true)
                .unwrap()
                .unwrap();

            let frame = EncodedFrame {
                frame_id: 1,
                timestamp_us: 42,
                codec: VideoCodec::LosslessRgbTile,
                color_space: ColorSpace::Bgra8,
                width: 64,
                height: 64,
                is_keyframe: is_kf,
                data: tile_data,
            };
            send_video_frame(&conn, &frame, false)
                .await
                .expect("send lossless frame");
            // Keep connection alive until client confirms receipt and closes cleanly
            let _ = conn.closed().await;
        }
    });

    // Test A: P2P Hole Punching via prism-server
    run_client_check(
        ConnectTarget::ViaServer {
            server_addr: server.local_addr,
            peer_id,
            force_relay: false,
        },
        false,
    )
    .await;

    // Test B: Forced Encrypted Relay via prism-server (simulating symmetric NAT)
    run_client_check(
        ConnectTarget::ViaServer {
            server_addr: server.local_addr,
            peer_id,
            force_relay: true,
        },
        true,
    )
    .await;

    host_task.await.expect("host task clean");
    server.task.abort();
}

#[tokio::test]
async fn dual_stack_host_accepts_both_ipv4_and_ipv6_direct_clients() {
    let host = HostNetEndpoint::bind("[::]:0".parse().unwrap(), 999_888_777, None)
        .await
        .expect("bind dual-stack [::]:0");
    let port = host.local_addr.port();

    let ep = host.endpoint.clone();
    let host_task = tokio::spawn(async move {
        for _ in 0..2 {
            let incoming = ep.accept().await.expect("incoming");
            let conn = incoming.await.expect("accept QUIC on dual-stack");
            let (mut s, mut r) = conn.accept_bi().await.expect("accept bi");
            let msg = read_control(&mut r).await.expect("read ping");
            if let ControlMessage::Ping { client_ts_us } = msg {
                write_control(
                    &mut s,
                    &ControlMessage::Pong {
                        client_ts_us,
                        host_ts_us: 1,
                    },
                )
                .await
                .expect("write pong");
            }
            let _ = conn.closed().await;
        }
    });

    // 1. Connect from IPv4 client to dual-stack [::]:port host
    let v4_addr = format!("127.0.0.1:{port}").parse().unwrap();
    let c4 = connect_client(ConnectTarget::Direct(v4_addr))
        .await
        .expect("IPv4 client connect to dual-stack host");
    let (mut s4, mut r4) = c4.connection.open_bi().await.unwrap();
    write_control(&mut s4, &ControlMessage::Ping { client_ts_us: 100 }).await.unwrap();
    let _ = read_control(&mut r4).await.unwrap();
    c4.connection.close(0u32.into(), b"ok");

    // 2. Connect from IPv6 client to dual-stack [::]:port host
    let v6_addr = format!("[::1]:{port}").parse().unwrap();
    let c6 = connect_client(ConnectTarget::Direct(v6_addr))
        .await
        .expect("IPv6 client connect to dual-stack host");
    let (mut s6, mut r6) = c6.connection.open_bi().await.unwrap();
    write_control(&mut s6, &ControlMessage::Ping { client_ts_us: 200 }).await.unwrap();
    let _ = read_control(&mut r6).await.unwrap();
    c6.connection.close(0u32.into(), b"ok");

    host_task.await.expect("dual-stack host task clean");
}

#[tokio::test]
#[ignore]
async fn probe_live_host() {
    let addr: std::net::SocketAddr = std::env::var("PRISM_ADDR")
        .unwrap()
        .parse()
        .unwrap();
    let pass = std::env::var("PRISM_PASS").unwrap();
    let client = connect_client(ConnectTarget::Direct(addr))
        .await
        .expect("QUIC connect to live host");
    println!("QUIC connected! mode={}", client.transport_mode);
    let (mut send, mut recv) = client.connection.open_bi().await.unwrap();
    write_control(
        &mut send,
        &ControlMessage::AuthRequest(prism_proto::AuthRequest {
            peer_id: 0,
            password_hash: prism_proto::hash_password(0, &pass),
            client_name: "ProbeClient".into(),
            preferred_config: prism_proto::StreamConfig {
                codec: VideoCodec::HevcHardware,
                bitrate_kbps: 25_000,
                target_fps: 60,
                cq: 14,
            },
        }),
    )
    .await
    .unwrap();
    let resp = read_control(&mut recv).await.expect("read AuthResponse");
    println!("AuthResponse: {resp:?}");
    let uni = tokio::time::timeout(Duration::from_secs(5), client.connection.accept_uni())
        .await
        .expect("timeout waiting for 1st frame")
        .expect("accept_uni");
    let item = prism_net::recv_uni_stream(uni).await.expect("recv uni");
    match item {
        prism_net::UniStreamItem::VideoStream(mut vs) => {
            let f = prism_net::read_video_stream_frame(&mut vs).await.expect("read frame 1");
            println!("RECEIVED PERSISTENT STREAM FRAME #{} {}x{} codec={:?} bytes={} kf={}", f.frame_id, f.width, f.height, f.codec, f.data.len(), f.is_keyframe);
        }
        prism_net::UniStreamItem::Video(f) => {
            println!("RECEIVED LIVE VIDEO FRAME #{} {}x{} codec={:?} bytes={} kf={}", f.frame_id, f.width, f.height, f.codec, f.data.len(), f.is_keyframe);
        }
        other => println!("RECEIVED OTHER UNI ITEM: {other:?}"),
    }
    client.connection.close(0u32.into(), b"probe done");
}

async fn run_client_check(target: ConnectTarget, expect_relay: bool) {
    let client = connect_client(target).await.expect("connect client");
    if expect_relay {
        assert_eq!(client.transport_mode, TransportMode::EncryptedRelay);
    } else {
        assert_ne!(client.transport_mode, TransportMode::EncryptedRelay);
    }

    let (mut send, mut recv) = client.connection.open_bi().await.expect("open bi");
    write_control(&mut send, &ControlMessage::Ping { client_ts_us: 777 })
        .await
        .expect("send ping");
    let pong = read_control(&mut recv).await.expect("read pong");
    assert!(matches!(
        pong,
        ControlMessage::Pong {
            client_ts_us: 777,
            host_ts_us: 999
        }
    ));

    write_control(
        &mut send,
        &ControlMessage::Input(InputEvent::Key {
            scancode: 0x1E,
            extended: false,
            pressed: true,
        }),
    )
    .await
    .expect("send key");

    let uni = client.connection.accept_uni().await.expect("accept uni");
    let frame = recv_video_uni_frame(uni).await.expect("recv frame");
    assert_eq!(frame.codec, VideoCodec::LosslessRgbTile);
    let mut dec = LosslessTileDecoder::new();
    let update = dec.decode(&frame.data).expect("decode lossless tile");
    let (w, h) = (update.width, update.height);
    assert_eq!((w, h), (64, 64));
    assert_eq!(&dec.rgba[0..4], &[250, 200, 10, 255]);

    client.connection.close(0u32.into(), b"done");
}
