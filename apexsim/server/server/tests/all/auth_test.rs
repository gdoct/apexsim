//! Authentication and pre-auth gating tests against an in-process server.

use crate::common;

use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

use apexsim_server::config::{AuthMode, ServerConfig};
use apexsim_server::network::{ClientMessage, ServerMessage};
use apexsim_server::server::run_server;

async fn start_token_server(tokens: Vec<String>) -> apexsim_server::server::ServerHandle {
    let mut config = ServerConfig::default();
    config.network.tcp_bind = "127.0.0.1:0".to_string();
    config.network.udp_bind = "127.0.0.1:0".to_string();
    config.network.health_bind = "127.0.0.1:0".to_string();
    config.admin.enabled = false;
    config.network.require_tls = false;
    config.auth.mode = AuthMode::Token;
    config.auth.tokens = tokens;
    run_server(config).await.expect("server should start")
}

async fn send_msg(stream: &mut TcpStream, msg: &ClientMessage) {
    let data = rmp_serde::to_vec_named(msg).unwrap();
    stream
        .write_all(&(data.len() as u32).to_be_bytes())
        .await
        .unwrap();
    stream.write_all(&data).await.unwrap();
    stream.flush().await.unwrap();
}

async fn recv_msg(stream: &mut TcpStream) -> Option<ServerMessage> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await.ok()?;
    let len = u32::from_be_bytes(len_buf) as usize;
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await.ok()?;
    rmp_serde::from_slice(&buf).ok()
}

#[tokio::test]
async fn test_valid_token_accepted() {
    let server = start_token_server(vec!["secret123".to_string()]).await;
    let mut stream = TcpStream::connect(server.tcp_addr).await.unwrap();

    send_msg(
        &mut stream,
        &ClientMessage::Authenticate {
            token: "secret123".to_string(),
            player_name: "TokenPlayer".to_string(),
            protocol_version: apexsim_server::network::PROTOCOL_VERSION,
            resume_token: None,
            driver_id: None,
            driver_key: None,
        },
    )
    .await;

    let response = timeout(Duration::from_secs(5), recv_msg(&mut stream))
        .await
        .expect("timed out waiting for auth response")
        .expect("connection closed unexpectedly");
    assert!(
        matches!(response, ServerMessage::AuthSuccess(_)),
        "expected AuthSuccess, got {:?}",
        response
    );
}

#[tokio::test]
async fn test_invalid_token_rejected() {
    let server = start_token_server(vec!["secret123".to_string()]).await;
    let mut stream = TcpStream::connect(server.tcp_addr).await.unwrap();

    send_msg(
        &mut stream,
        &ClientMessage::Authenticate {
            token: "wrong".to_string(),
            player_name: "Imposter".to_string(),
            protocol_version: apexsim_server::network::PROTOCOL_VERSION,
            resume_token: None,
            driver_id: None,
            driver_key: None,
        },
    )
    .await;

    let response = timeout(Duration::from_secs(5), recv_msg(&mut stream))
        .await
        .expect("timed out waiting for auth response");
    match response {
        Some(ServerMessage::AuthFailure { reason }) => {
            assert!(reason.contains("token"), "unexpected reason: {}", reason)
        }
        Some(other) => panic!("expected AuthFailure, got {:?}", other),
        // The server closes the connection after rejecting; already-closed is fine
        None => {}
    }

    // Connection should be closed shortly after rejection
    let closed = timeout(Duration::from_secs(5), async {
        let mut buf = [0u8; 1];
        stream.read(&mut buf).await
    })
    .await;
    assert!(
        matches!(closed, Ok(Ok(0)) | Ok(Err(_))),
        "connection should be closed after auth rejection"
    );
}

#[tokio::test]
async fn test_empty_token_rejected_in_token_mode() {
    let server = start_token_server(vec!["secret123".to_string()]).await;
    let mut stream = TcpStream::connect(server.tcp_addr).await.unwrap();

    send_msg(
        &mut stream,
        &ClientMessage::Authenticate {
            token: String::new(),
            player_name: "NoToken".to_string(),
            protocol_version: apexsim_server::network::PROTOCOL_VERSION,
            resume_token: None,
            driver_id: None,
            driver_key: None,
        },
    )
    .await;

    let response = timeout(Duration::from_secs(5), recv_msg(&mut stream))
        .await
        .expect("timed out waiting for auth response");
    assert!(
        matches!(response, Some(ServerMessage::AuthFailure { .. }) | None),
        "empty token must not authenticate, got {:?}",
        response
    );
}

#[tokio::test]
async fn test_pre_auth_messages_dropped() {
    // Dev-mode server (any token works), but messages before Authenticate
    // must not be processed.
    let server = common::start_test_server().await;
    let mut stream = TcpStream::connect(server.tcp_addr).await.unwrap();

    // Send a control message without authenticating first
    send_msg(&mut stream, &ClientMessage::RequestLobbyState).await;

    // The server must not answer with lobby state; give it a moment
    let response = timeout(Duration::from_millis(500), recv_msg(&mut stream)).await;
    assert!(
        !matches!(response, Ok(Some(ServerMessage::LobbyState(_)))),
        "server answered a pre-auth request"
    );

    // Authenticating afterwards still works
    send_msg(
        &mut stream,
        &ClientMessage::Authenticate {
            token: "anything".to_string(),
            player_name: "LateAuth".to_string(),
            protocol_version: apexsim_server::network::PROTOCOL_VERSION,
            resume_token: None,
            driver_id: None,
            driver_key: None,
        },
    )
    .await;
    let response = timeout(Duration::from_secs(5), recv_msg(&mut stream))
        .await
        .expect("timed out waiting for auth response")
        .expect("connection closed unexpectedly");
    assert!(matches!(response, ServerMessage::AuthSuccess(_)));
}

fn authenticate_msg(token: &str, name: &str) -> ClientMessage {
    ClientMessage::Authenticate {
        token: token.to_string(),
        player_name: name.to_string(),
        protocol_version: apexsim_server::network::PROTOCOL_VERSION,
        resume_token: None,
        driver_id: None,
        driver_key: None,
    }
}

/// One login per connection: a second `Authenticate` is answered with an
/// `Error` and makes no second player.
#[tokio::test]
async fn test_second_authenticate_is_refused() {
    let server = common::start_test_server().await;
    let mut stream = TcpStream::connect(server.tcp_addr).await.unwrap();

    send_msg(&mut stream, &authenticate_msg("anything", "Once")).await;
    let first = timeout(Duration::from_secs(5), recv_msg(&mut stream))
        .await
        .expect("timed out waiting for auth response")
        .expect("connection closed unexpectedly");
    assert!(matches!(first, ServerMessage::AuthSuccess(_)));

    send_msg(&mut stream, &authenticate_msg("anything", "Twice")).await;
    timeout(Duration::from_secs(10), async {
        loop {
            match recv_msg(&mut stream).await {
                Some(ServerMessage::Error { code, .. }) => {
                    assert_eq!(code, 409);
                    return;
                }
                Some(ServerMessage::AuthSuccess(_)) => {
                    panic!("a second Authenticate made a second player")
                }
                Some(_) => continue,
                None => panic!("connection closed unexpectedly"),
            }
        }
    })
    .await
    .expect("timed out waiting for the refusal");
}

/// Before login a frame is capped well below the logged-in limit: a big
/// length prefix closes the connection before anything is allocated.
#[tokio::test]
async fn test_big_frame_before_login_closes_the_connection() {
    let server = common::start_test_server().await;
    let mut stream = TcpStream::connect(server.tcp_addr).await.unwrap();

    stream.write_all(&(500_000u32).to_be_bytes()).await.unwrap();
    stream.write_all(&[0u8; 1024]).await.unwrap();
    stream.flush().await.unwrap();

    let closed = timeout(Duration::from_secs(5), async {
        let mut buf = [0u8; 1];
        stream.read(&mut buf).await
    })
    .await;
    assert!(
        matches!(closed, Ok(Ok(0)) | Ok(Err(_))),
        "an oversized pre-login frame must close the connection"
    );
}

/// Wrong tokens are counted per address: after a few the address is
/// refused for a while, even with the right token.
#[tokio::test]
async fn test_repeated_bad_tokens_lock_the_address_out() {
    let server = start_token_server(vec!["secret123".to_string()]).await;
    for _ in 0..5 {
        let mut stream = TcpStream::connect(server.tcp_addr).await.unwrap();
        send_msg(&mut stream, &authenticate_msg("wrong", "Guesser")).await;
        let response = timeout(Duration::from_secs(5), recv_msg(&mut stream))
            .await
            .expect("timed out waiting for auth response");
        assert!(
            matches!(response, Some(ServerMessage::AuthFailure { .. }) | None),
            "a wrong token must not authenticate, got {:?}",
            response
        );
    }

    let mut stream = TcpStream::connect(server.tcp_addr).await.unwrap();
    send_msg(&mut stream, &authenticate_msg("secret123", "Guesser")).await;
    let response = timeout(Duration::from_secs(5), recv_msg(&mut stream))
        .await
        .expect("timed out waiting for auth response");
    match response {
        Some(ServerMessage::AuthFailure { reason }) => assert!(
            reason.contains("too many failed logins"),
            "unexpected reason: {}",
            reason
        ),
        other => panic!("a locked-out address must be refused, got {:?}", other),
    }
}
