use std::process::Stdio;
use std::time::{Duration, Instant};

use fdp_client::{ClientConfig, ClientEvent, ClientFramebuffer, FdpClient};
use fdp_protocol::codec::H264Decoder;
use fdp_protocol::{Modifiers, MouseButton};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

fn ferrumd_bin() -> &'static str {
    env!("CARGO_BIN_EXE_ferrumd")
}

fn has_xvfb() -> bool {
    std::process::Command::new("which")
        .arg("Xvfb")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[test]
fn probe_json_reports_host_compatibility() {
    let out = std::process::Command::new(ferrumd_bin())
        .args(["--probe", "--json"])
        .output()
        .expect("run ferrumd --probe --json");
    assert!(
        out.status.success(),
        "probe failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("valid JSON probe report");
    assert_eq!(report["version"], env!("CARGO_PKG_VERSION"));
    assert!(report["session"]["hostname"].is_string());
    assert!(report["recommended_chain"].is_array());
}

#[tokio::test]
async fn e2e_stdio_virtual_xvfb_streaming_input_and_ping() {
    if !has_xvfb() {
        eprintln!("skipping e2e_stdio_virtual_xvfb: Xvfb not installed");
        return;
    }

    let args: Vec<String> = vec![
        "--stdio".into(),
        "--virtual-session".into(),
        "--geometry".into(),
        "640x480".into(),
        "--virtual-wm".into(),
        "none".into(),
        "--fps".into(),
        "20".into(),
        "--log-level".into(),
        "warn".into(),
    ];

    let mut client = FdpClient::connect_child_stdio(
        ferrumd_bin(),
        &args,
        ClientConfig {
            client_name: "e2e-stdio-test".into(),
            preferred_fps: 20,
            preferred_quality: 85,
            ..Default::default()
        },
    )
    .await
    .expect("FDP handshake over --stdio failed");

    assert_eq!(client.server_hello.backend_name, "virtual-xvfb");
    assert!(!client.server_hello.displays.is_empty());
    assert_eq!(client.server_hello.displays[0].width, 640);
    assert_eq!(client.server_hello.displays[0].height, 480);

    // Receive and decode first real frame (tile or H.264 video)
    let mut fb = ClientFramebuffer::new();
    let mut h264_decoder = H264Decoder::new();
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut got_frame = false;
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(3), client.next_event())
            .await
            .expect("timed out waiting for frame")
            .expect("FDP event error")
        {
            ClientEvent::Frame(frame) => {
                let dirty = client
                    .decode_and_ack(&frame, &mut fb)
                    .await
                    .expect("decode and ack frame");
                assert_eq!(fb.width, 640);
                assert_eq!(fb.height, 480);
                assert_eq!(fb.rgba.len(), 640 * 480 * 4);
                assert!(!dirty.is_empty());
                got_frame = true;
                break;
            }
            ClientEvent::Video(video) => {
                let got_picture = client
                    .decode_video_and_ack(&video, &mut fb, &mut h264_decoder)
                    .await
                    .expect("decode and ack video");
                if got_picture {
                    assert_eq!(fb.width, 640);
                    assert_eq!(fb.height, 480);
                    assert_eq!(fb.rgba.len(), 640 * 480 * 4);
                    got_frame = true;
                    break;
                }
            }
            ClientEvent::Cursor(c) => fb.apply_cursor_update(&c),
            _ => {}
        }
    }
    assert!(got_frame, "did not receive initial virtual Xvfb frame");

    // Exercise XTest input injection (pointer move, click, scroll, Win32 VK key, UTF-8 text)
    client
        .send_pointer_move(0, 320, 240, 640, 480)
        .await
        .expect("pointer move");
    client
        .send_pointer_button(MouseButton::Left, true)
        .await
        .expect("mouse down");
    client
        .send_pointer_button(MouseButton::Left, false)
        .await
        .expect("mouse up");
    client
        .send_pointer_scroll(0, 120, false)
        .await
        .expect("scroll");
    client
        .send_windows_vk(0x41, true, Modifiers::default())
        .await
        .expect("key down");
    client
        .send_windows_vk(0x41, false, Modifiers::default())
        .await
        .expect("key up");

    // Verify Ping -> Pong roundtrip
    let nonce = 0xDEAD_BEEF_CAFE_1234;
    client.send_ping(nonce).await.expect("send ping");
    let mut got_pong = false;
    let pong_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < pong_deadline {
        if let Ok(Ok(ClientEvent::Pong(p))) =
            tokio::time::timeout(Duration::from_secs(2), client.next_event()).await
        {
            assert_eq!(p.nonce, nonce);
            got_pong = true;
            break;
        }
    }
    assert!(got_pong, "did not receive Pong for Ping");

    client
        .disconnect("e2e stdio test finished")
        .await
        .expect("clean disconnect");
}

/// Spawn `ferrumd --listen 127.0.0.1:0` on a private virtual display, wait for its ready banner
/// and return the child together with the address it is listening on.
async fn spawn_tcp_server(extra_args: &[&str]) -> (tokio::process::Child, String) {
    let mut child = Command::new(ferrumd_bin())
        .args([
            "--listen",
            "127.0.0.1:0",
            "--json",
            "--virtual-session",
            "--geometry",
            "320x240",
            "--virtual-wm",
            "none",
            "--log-level",
            "warn",
        ])
        .args(extra_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn ferrumd --listen 127.0.0.1:0");

    let stdout = child.stdout.take().expect("child stdout");
    let mut lines = BufReader::new(stdout).lines();
    let ready_line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
        .await
        .expect("timeout waiting for ready banner")
        .expect("read ready banner")
        .expect("EOF before ready banner");

    let ready: serde_json::Value =
        serde_json::from_str(&ready_line).expect("ready banner must be JSON");
    assert_eq!(ready["event"], "ready");
    assert_eq!(ready["protocol"], "FDP1");
    let addr = ready["address"]
        .as_str()
        .expect("listen address")
        .to_string();
    (child, addr)
}

#[tokio::test]
async fn e2e_tcp_ephemeral_port_and_blake3_auth() {
    if !has_xvfb() {
        eprintln!("skipping e2e_tcp_ephemeral_port_and_blake3_auth: Xvfb not installed");
        return;
    }

    let token = "ferrum-e2e-secret-token";
    let (mut child, addr) = spawn_tcp_server(&["--auth-token", token]).await;

    // 1. Wrong auth token MUST be rejected
    let bad_res = FdpClient::connect_tcp(
        &addr,
        ClientConfig {
            auth_token: Some("wrong-token".into()),
            ..Default::default()
        },
    )
    .await;
    assert!(bad_res.is_err(), "wrong auth token should be rejected");

    // 2. Correct auth token succeeds and streams frames
    let mut client = FdpClient::connect_tcp(
        &addr,
        ClientConfig {
            client_name: "e2e-tcp-auth-test".into(),
            auth_token: Some(token.into()),
            ..Default::default()
        },
    )
    .await
    .expect("valid auth token should succeed");

    assert!(client.server_hello.auth_required);
    assert_eq!(client.server_hello.backend_name, "virtual-xvfb");

    let mut fb = ClientFramebuffer::new();
    let mut h264_decoder = H264Decoder::new();
    let mut got_frame = false;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(3), client.next_event())
            .await
            .expect("frame timeout")
            .expect("event error")
        {
            ClientEvent::Frame(f) => {
                let dirty = client
                    .decode_and_ack(&f, &mut fb)
                    .await
                    .expect("decode TCP frame");
                assert!(!dirty.is_empty());
                got_frame = true;
                break;
            }
            ClientEvent::Video(v) => {
                if client
                    .decode_video_and_ack(&v, &mut fb, &mut h264_decoder)
                    .await
                    .expect("decode TCP video")
                {
                    got_frame = true;
                    break;
                }
            }
            _ => continue,
        }
    }
    assert!(got_frame, "did not receive TCP frame");
    assert_eq!(fb.width, 320);
    assert_eq!(fb.height, 240);

    client.disconnect("done").await.expect("disconnect");
    let _ = child.kill().await;
}

/// SIGTERM must stop the daemon even while a session is streaming. The signal used to be
/// watched only while waiting for a connection, so `kill` and `systemctl stop` were ignored for
/// as long as a client was connected.
#[tokio::test]
async fn e2e_tcp_sigterm_stops_an_active_session() {
    if !has_xvfb() {
        eprintln!("skipping e2e_tcp_sigterm_stops_an_active_session: Xvfb not installed");
        return;
    }

    let (mut child, addr) = spawn_tcp_server(&[]).await;
    let mut client = FdpClient::connect_tcp(
        &addr,
        ClientConfig {
            client_name: "e2e-sigterm-test".into(),
            ..Default::default()
        },
    )
    .await
    .expect("connect for SIGTERM test");

    // Wait for the first frame so the session is really streaming, then signal the server.
    let mut fb = ClientFramebuffer::new();
    let mut h264_decoder = H264Decoder::new();
    let mut streaming = false;
    let deadline = Instant::now() + Duration::from_secs(8);
    while !streaming && Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(3), client.next_event())
            .await
            .expect("frame timeout")
            .expect("event error")
        {
            ClientEvent::Frame(f) => {
                client
                    .decode_and_ack(&f, &mut fb)
                    .await
                    .expect("decode first frame");
                streaming = true;
            }
            ClientEvent::Video(v) => {
                streaming = client
                    .decode_video_and_ack(&v, &mut fb, &mut h264_decoder)
                    .await
                    .expect("decode first video frame");
            }
            _ => continue,
        }
    }
    assert!(streaming, "did not receive a frame before signalling");

    let pid = child.id().expect("server pid");
    // SAFETY: `pid` is the live child spawned above; SIGTERM is its documented stop request.
    let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    assert_eq!(rc, 0, "SIGTERM should be deliverable to ferrumd");

    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("ferrumd must exit promptly on SIGTERM while a session is active")
        .expect("wait for ferrumd");
    assert!(status.success(), "ferrumd exited with {status}");
}
