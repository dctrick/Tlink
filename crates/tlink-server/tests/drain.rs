use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{Value, json};
use tlink_audio::{EncoderSettings, ResamplingQuality};
use tlink_player::{PlayerContext, PlayerSettings, Scheduler};
use tlink_protocol::Git;
use tlink_server::{ServerConfig, build_state, router};
use tlink_sources::{HttpClients, HttpSettings, Sources};
use tokio::net::TcpListener;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

async fn spawn_server() -> SocketAddr {
    let settings = HttpSettings {
        proxy:              None,
        connect_timeout:    Duration::from_secs(5),
        read_timeout:       Duration::from_secs(5),
        buffer_duration_ms: 400,
    };

    let clients = HttpClients::new(settings, None).expect("http clients build");
    let sources = Arc::new(Sources::new(clients, Vec::new()));

    let players = Arc::new(PlayerContext {
        sources:   Arc::clone(&sources),
        scheduler: Scheduler::new(1),
        runtime:   tokio::runtime::Handle::current(),
        settings:  PlayerSettings {
            encoder:            EncoderSettings { complexity: 5, bitrate: Some(64_000), packet_loss_perc: 0 },
            resampling:         ResamplingQuality::Low,
            frame_buffer:       5,
            stuck_threshold_ms: 10_000,
            use_seek_ghosting:  true,
            voice_receive:      false,
        },
    });

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ephemeral port");
    let address  = listener.local_addr().expect("local addr");

    let config = ServerConfig {
        address,
        password:               "testpass".to_owned(),
        player_update_interval: 5,
        enabled_filters:        HashSet::new(),
        plugins:                Vec::new(),
        metrics_path:           None,
        lyrics:                 false,
        sponsorblock:           false,
        lavasearch:             false,
        log_requests:           false,
        tls:                    None,
        build_time:             1_700_000_000_000,
        git:                    Git { branch: "main".into(), commit: "test123".into(), commit_time: 1_700_000_000_000 },
    };

    let state = build_state(config, sources, players);

    tokio::spawn(async move {
        let _ = axum::serve(listener, router(state).into_make_service_with_connect_info::<SocketAddr>()).await;
    });

    address
}

fn ws_request(address: SocketAddr, session_id: Option<&str>) -> tokio_tungstenite::tungstenite::http::Request<()> {
    let mut request = format!("ws://{address}/v4/websocket").into_client_request().expect("valid ws request");
    request.headers_mut().insert("Authorization", HeaderValue::from_static("testpass"));
    request.headers_mut().insert("User-Id", HeaderValue::from_static("123456789012345678"));
    request.headers_mut().insert("Client-Name", HeaderValue::from_static("drain-test/1.0"));

    if let Some(id) = session_id {
        request.headers_mut().insert("Session-Id", HeaderValue::from_str(id).expect("valid session header"));
    }

    request
}

#[tokio::test]
async fn drain_rejects_new_sessions_and_allows_resume() {
    let address = spawn_server().await;
    let http    = reqwest::Client::new();

    let healthy = http.get(format!("http://{address}/health")).send().await.expect("health before drain");
    assert_eq!(healthy.status(), 200);

    let (mut socket, _) = connect_async(ws_request(address, None)).await.expect("initial ws connect");
    let first           = socket.next().await.expect("ready frame").expect("valid ws message");

    let Message::Text(text) = first else {
        panic!("expected text ready message");
    };

    let ready: Value = serde_json::from_str(&text).expect("ready json");
    assert_eq!(ready["op"], "ready");
    assert_eq!(ready["resumed"], false);
    let session_id = ready["sessionId"].as_str().expect("sessionId string").to_owned();

    let patch = http
        .patch(format!("http://{address}/v4/sessions/{session_id}"))
        .header("Authorization", "testpass")
        .json(&json!({ "resuming": true, "timeout": 60 }))
        .send()
        .await
        .expect("patch session");

    assert_eq!(patch.status(), 200);

    socket.close(None).await.expect("close initial ws");
    drop(socket);
    tokio::time::sleep(Duration::from_millis(50)).await;

    let drain = http
        .post(format!("http://{address}/v4/tlink/drain"))
        .header("Authorization", "testpass")
        .send()
        .await
        .expect("post drain");

    assert_eq!(drain.status(), 200);

    let unhealthy = http.get(format!("http://{address}/health")).send().await.expect("health after drain");
    assert_eq!(unhealthy.status(), 503);

    let fresh = connect_async(ws_request(address, None)).await;

    match fresh {
        Err(WsError::Http(response)) => assert_eq!(response.status().as_u16(), 503),
        Err(other) => panic!("expected HTTP 503, got error: {other}"),
        Ok(_) => panic!("expected HTTP 503, but fresh connection succeeded"),
    }

    let (mut resumed_socket, response) = connect_async(ws_request(address, Some(&session_id))).await.expect("resume ws connect");
    assert_eq!(response.headers().get("Session-Resumed").and_then(|v| v.to_str().ok()), Some("true"));

    let next = resumed_socket.next().await.expect("resumed ready frame").expect("valid ws message");

    let Message::Text(resumed_text) = next else {
        panic!("expected text ready message on resume");
    };

    let resumed_ready: Value = serde_json::from_str(&resumed_text).expect("resumed ready json");
    assert_eq!(resumed_ready["op"], "ready");
    assert_eq!(resumed_ready["resumed"], true);
    assert_eq!(resumed_ready["sessionId"], session_id);
}
