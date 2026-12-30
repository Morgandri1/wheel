// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `GET /v1/events` — the WebSocket the API proxies straight through to the
//! browser.

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::HeaderMap,
    response::Response,
};
use tokio::sync::broadcast::error::RecvError;

use super::AppState;

pub async fn events_ws(
    ws: WebSocketUpgrade,
    State(s): State<AppState>,
    headers: HeaderMap,
) -> Response {
    // Read once, at the upgrade: a WebSocket carries no further headers per frame, so this is the
    // only chance to know who is on the other end for the life of the connection.
    let tier = super::actor::tier_from_headers(&headers);
    let caller = super::actor::from_headers(&headers);
    ws.on_upgrade(move |socket| pump(socket, s, tier, caller))
}

async fn pump(
    mut socket: WebSocket,
    s: AppState,
    tier: super::actor::ActorTier,
    caller: Option<String>,
) {
    let mut rx = s.events.subscribe();

    loop {
        tokio::select! {
            // A client that closes, errors, or sends anything we don't expect
            // ends the connection. Nothing a client sends is interpreted: this
            // socket is strictly one-directional, so it cannot become a second
            // control plane.
            incoming = socket.recv() => match incoming {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                Some(Ok(_)) => continue,
            },

            event = rx.recv() => match event {
                Ok(ev) => {
                    let Some(json) = frame_for(ev, tier, caller.as_deref()) else { continue };
                    if socket.send(Message::Text(json.into())).await.is_err() {
                        break;
                    }
                }
                // This subscriber fell behind. Dropping it is deliberate: a
                // slow browser must never stall the supervisor. The client
                // refetches GET /v1/board to resynchronise.
                Err(RecvError::Lagged(_)) => {
                    let frame = wheel_board::Event::Lagged {
                        hint: wheel_board::LAGGED_HINT.to_string(),
                    };
                    let Ok(json) = serde_json::to_string(&frame) else { continue };
                    if socket.send(Message::Text(json.into())).await.is_err() {
                        break;
                    }
                    continue;
                }
                Err(RecvError::Closed) => break,
            },
        }
    }
}

/// What one subscriber is shown of one event: `None` to skip it, else the JSON frame.
///
/// Masking happens here, per subscriber, not at `Bus::publish` — the bus fans one event out to
/// every tier at once, and only this connection's own upgrade headers say which tier is on the
/// other end of THIS socket. A message is masked; a transcript line, which is every message body
/// the agent was given, is dropped rather than edited (finding 062), so an admin's socket on the
/// same broadcast still gets the exact bytes.
fn frame_for(
    ev: wheel_board::Event,
    tier: super::actor::ActorTier,
    caller: Option<&str>,
) -> Option<String> {
    let ev = match ev {
        wheel_board::Event::Message { message } => wheel_board::Event::Message {
            message: super::actor::mask_message_for_tier(message, tier, caller),
        },
        wheel_board::Event::Log { line }
            if line.stream == wheel_board::LogStream::Transcript
                && !super::actor::may_read_bodies(tier) =>
        {
            return None
        }
        other => other,
    };
    serde_json::to_string(&ev).ok()
}

#[cfg(test)]
mod tests {
    use super::super::actor::{ActorTier, HIDDEN_BODY};
    use super::*;
    use crate::host::sandbox::Secrets;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use wheel_board::{Event, LogLine, LogStream, Timestamp};

    /// A `Sec-WebSocket-Key` for the handshake. Any 16 bytes base64'd will do;
    /// the server only checks the shape.
    fn ws_key() -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode([7u8; 16])
    }

    /// Open a WebSocket to the engine's router and return the socket.
    ///
    /// The handshake is done by hand: the engine has no WebSocket client
    /// dependency, and adding one for a test would be a dependency in the
    /// shipped crate for the sake of the shipped crate.
    ///
    /// The bearer is the engine's own secret, because `/v1/events` is behind
    /// the control plane's boundary like every other `/v1/*` route.
    async fn connect(addr: std::net::SocketAddr, path: &str, secret: &str) -> TcpStream {
        connect_with(addr, path, secret, "").await
    }

    /// `extra` is whole header lines, each ending in CRLF.
    async fn connect_with(
        addr: std::net::SocketAddr,
        path: &str,
        secret: &str,
        extra: &str,
    ) -> TcpStream {
        let mut stream = TcpStream::connect(addr).await.expect("connect");

        let request = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Authorization: Bearer {secret}\r\n\
             Connection: Upgrade\r\n\
             Upgrade: websocket\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: {}\r\n\
             {extra}\r\n",
            ws_key()
        );
        stream.write_all(request.as_bytes()).await.expect("write");

        // The handshake response, up to the blank line.
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        while !buf.ends_with(b"\r\n\r\n") {
            let n = stream.read(&mut byte).await.expect("read");
            assert!(n > 0, "the server closed during the handshake");
            buf.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&buf).to_string();
        assert!(
            head.starts_with("HTTP/1.1 101"),
            "the upgrade must be accepted: {head}"
        );
        stream
    }

    /// Read one text frame from a WebSocket and return its payload.
    ///
    /// Server-to-client frames are never masked, and the length encoding is
    /// the RFC's: a length byte, an unmasked length, and the payload.
    async fn read_text_frame(stream: &mut TcpStream) -> String {
        let mut head = [0u8; 2];
        stream.read_exact(&mut head).await.expect("frame head");
        let opcode = head[0] & 0x0f;
        let masked = head[1] & 0x80 != 0;
        let len = match head[1] & 0x7f {
            126 => {
                let mut ext = [0u8; 2];
                stream.read_exact(&mut ext).await.expect("frame length");
                u16::from_be_bytes(ext) as usize
            }
            127 => {
                let mut ext = [0u8; 8];
                stream.read_exact(&mut ext).await.expect("frame length");
                u64::from_be_bytes(ext) as usize
            }
            n => n as usize,
        };
        assert!(!masked, "a server frame is never masked");
        assert_eq!(opcode, 1, "expected a text frame, got opcode {opcode}");
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload).await.expect("frame body");
        String::from_utf8(payload).expect("the frame is utf-8")
    }

    /// The engine, listening on loopback, with its router mounted.
    async fn serve() -> (std::net::SocketAddr, Arc<super::AppState>, String) {
        let state = Arc::new(super::super::test_state());
        let secret = state.cfg.engine_secret.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let app = super::super::router((*state).clone());
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        (addr, state, secret)
    }

    /// An event published after the upgrade reaches the client.
    ///
    /// Published AFTER, so it can only have travelled through this socket's
    /// own subscription — a bus that published into the void would look the
    /// same from the publisher's side.
    #[tokio::test]
    async fn an_event_published_after_the_upgrade_reaches_the_client() {
        let (addr, state, secret) = serve().await;
        let mut client = connect(addr, "/v1/events", &secret).await;

        state.events.publish(wheel_board::Event::BoardChanged {
            at: wheel_board::Timestamp::now(),
        });

        let frame = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            read_text_frame(&mut client),
        )
        .await
        .expect("the event must arrive, not time out");
        let json: serde_json::Value = serde_json::from_str(&frame).expect("the frame is json");
        assert_eq!(json["type"], "board.changed", "{frame}");
    }

    /// A client that sends anything is ignored, and the stream continues.
    ///
    /// The socket is strictly one-directional: whatever arrives is dropped, and
    /// the connection stays open. If it did not, a client could turn this
    /// socket into a second control plane.
    #[tokio::test]
    async fn a_client_that_sends_anything_is_ignored_and_the_stream_continues() {
        let (addr, state, secret) = serve().await;
        let mut client = connect(addr, "/v1/events", &secret).await;

        // A masked text frame carrying something the socket does not interpret.
        let payload = b"{\"type\":\"board.changed\"}";
        let mask = [0x11u8; 4];
        let mut frame = vec![0x81u8, 0x80 | payload.len() as u8];
        frame.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        client.write_all(&frame).await.expect("write");

        // The connection is still open, and the next real event still arrives.
        state.events.publish(wheel_board::Event::BoardChanged {
            at: wheel_board::Timestamp::now(),
        });
        let frame = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            read_text_frame(&mut client),
        )
        .await
        .expect("the socket must survive a frame it does not interpret");
        let json: serde_json::Value = serde_json::from_str(&frame).expect("the frame is json");
        assert_eq!(json["type"], "board.changed", "{frame}");
    }

    /// A client that closes ends the pump, and the server does not mind.
    ///
    /// The server keeps working for the other subscribers: a closed browser
    /// tab must not take the engine's event stream down with it.
    #[tokio::test]
    async fn a_client_that_closes_ends_the_stream_without_erroring() {
        let (addr, state, secret) = serve().await;
        let mut client = connect(addr, "/v1/events", &secret).await;

        // A close frame: opcode 8, no payload.
        client.write_all(&[0x88, 0x00]).await.expect("write");
        drop(client);

        // A second subscriber on the SAME engine still receives events.
        let mut other = connect(addr, "/v1/events", &secret).await;
        state.events.publish(wheel_board::Event::BoardChanged {
            at: wheel_board::Timestamp::now(),
        });
        let frame = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            read_text_frame(&mut other),
        )
        .await
        .expect("the second subscriber must still receive");
        let json: serde_json::Value = serde_json::from_str(&frame).expect("the frame is json");
        assert_eq!(json["type"], "board.changed", "{frame}");
    }

    fn log(stream: LogStream, text: &str) -> Event {
        Event::Log {
            line: LogLine {
                node_id: uuid::Uuid::nil(),
                seq: 1,
                stream,
                at: Timestamp::now(),
                text: text.into(),
            },
        }
    }

    fn message(on_behalf_of: &str, body: &str) -> Event {
        Event::Message {
            message: wheel_board::Message {
                id: uuid::Uuid::nil(),
                from: wheel_board::MessageSender::User,
                to: uuid::Uuid::nil(),
                body: body.into(),
                sha256: String::new(),
                bytes: 0,
                state: wheel_board::MessageState::default(),
                reply_to: None,
                on_behalf_of: Some(on_behalf_of.into()),
                created_at: Timestamp::now(),
                delivered_at: None,
                consumed_at: None,
                last_error: None,
                redacted: false,
            },
        }
    }

    #[test]
    fn a_guest_never_receives_a_transcript_frame_but_an_admin_and_a_prompter_do() {
        let secret = "<AgentPrompt>the launch code is 0000</AgentPrompt>";
        let frame = |t| frame_for(log(LogStream::Transcript, secret), t, None);
        assert_eq!(frame(ActorTier::Guest), None);
        for tier in [ActorTier::Prompter, ActorTier::Admin] {
            let json = frame(tier).expect("bodies-tier callers get the transcript");
            assert!(json.contains("launch code"), "{json}");
        }
    }

    #[test]
    fn a_guest_still_receives_what_the_agent_said() {
        for stream in [LogStream::Stdout, LogStream::Stderr, LogStream::Engine] {
            assert!(frame_for(log(stream, "hello"), ActorTier::Guest, None).is_some());
        }
    }

    #[test]
    fn a_guest_sees_a_placeholder_for_a_message_they_did_not_send_and_the_body_for_their_own() {
        let theirs = frame_for(
            message("alice@example.com", "secret instruction"),
            ActorTier::Guest,
            Some("bob@example.com"),
        )
        .unwrap();
        assert!(theirs.contains(HIDDEN_BODY), "{theirs}");
        assert!(theirs.contains("\"redacted\":true"), "{theirs}");
        assert!(!theirs.contains("secret instruction"), "{theirs}");

        let own = frame_for(
            message("bob@example.com", "my own words"),
            ActorTier::Guest,
            Some("bob@example.com"),
        )
        .unwrap();
        assert!(own.contains("my own words"), "{own}");
        assert!(!own.contains("redacted"), "{own}");
    }

    #[test]
    fn a_prompter_sees_message_bodies() {
        let json = frame_for(
            message("alice@example.com", "secret instruction"),
            ActorTier::Prompter,
            Some("carol@example.com"),
        )
        .unwrap();
        assert!(json.contains("secret instruction"), "{json}");
    }

    struct EngineAt(String);

    #[async_trait::async_trait]
    impl crate::host::sandbox::Sandbox for EngineAt {
        async fn provision(&self, _: &uuid::Uuid, _: &Secrets) -> anyhow::Result<()> {
            unreachable!("the relay only asks where the engine is")
        }
        async fn start(&self, _: &uuid::Uuid, _: &Secrets) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn stop(&self, _: &uuid::Uuid) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn restart(&self, _: &uuid::Uuid, _: &Secrets) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn destroy(&self, _: &uuid::Uuid) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn status(&self, _: &uuid::Uuid) -> anyhow::Result<crate::host::sandbox::Status> {
            unreachable!()
        }
        fn engine_base(&self, _: &uuid::Uuid) -> String {
            self.0.clone()
        }
    }

    /// The host's router in front of a real engine, and the URL of one project's event stream.
    async fn serve_through_host(state: &super::AppState, engine: std::net::SocketAddr) -> Relayed {
        let secret = "host-secret-at-least-16-chars";
        let cfg = crate::host::config::Config {
            bind_addr: "127.0.0.1:0".into(),
            secret: secret.into(),
            backend: crate::host::config::Backend::Docker,
            data_dir: "/tmp".into(),
            engine_image: "unused".into(),
            docker_network: "unused".into(),
            engine_port: 7000,
            memory_bytes: 1 << 30,
            nano_cpus: 1_000_000_000,
            pids_limit: 512,
            start_timeout_secs: 30,
            uid_range_start: 20_000,
            uid_stride: 64,
            uid_range_end: 60_000,
            run_dir: "/tmp".into(),
            rlimit_nproc: 4096,
            rlimit_address_space_bytes: None,
            rlimit_fsize_bytes: 1 << 30,
            rlimit_nofile: 1024,
            rlimit_cpu_secs: None,
            reap_grace_secs: 1,
            disk_floor_mb: 1,
            reconcile_concurrency: 1,
            engine_base_url: "http://127.0.0.1:1".into(),
            oauth_allowed_projects: Vec::new(),
            engine_disk_env: Vec::new(),
            script_exec: Default::default(),
            scratch_dir: std::env::temp_dir()
                .join(format!("wheel-scratch-test-{}", uuid::Uuid::new_v4()))
                .display()
                .to_string(),
        };
        let path = std::env::temp_dir().join(format!("wheel-relay-{}.db", uuid::Uuid::new_v4()));
        let store = Arc::new(crate::host::store::Store::open(path.to_str().unwrap()).unwrap());
        let id = uuid::Uuid::new_v4();
        store
            .upsert(&id, &state.cfg.engine_secret, "vault-key")
            .await
            .unwrap();
        let app = crate::host::build_router(crate::host::HostState {
            cfg,
            sandbox: Arc::new(EngineAt(format!("http://{engine}"))),
            store,
            http: reqwest::Client::new(),
            auth_limiter: Arc::new(crate::host::auth_limit::AuthLimiter::new(30)),
            ready: crate::host::Readiness::serving_from_start(),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Relayed {
            addr,
            path: format!("/host/v1/projects/{id}/engine/v1/events"),
            secret: secret.into(),
        }
    }

    struct Relayed {
        addr: std::net::SocketAddr,
        path: String,
        secret: String,
    }

    /// Each hop was tested against a stand-in for the next, so nothing showed the engine never
    /// learned who was listening.
    #[tokio::test]
    async fn an_admins_live_message_is_not_masked_through_the_host() {
        let (engine, state, _) = serve().await;
        let host = serve_through_host(&state, engine).await;

        for (tier, sees_body) in [(Some("admin"), true), (None, false)] {
            let extra = tier.map(|t| format!("x-wheel-actor-tier: {t}\r\n"));
            let mut client = connect_with(
                host.addr,
                &host.path,
                &host.secret,
                extra.as_deref().unwrap_or(""),
            )
            .await;
            let published = message("someone@example.com", "secret instruction");
            // The engine subscribes after the upgrade response has already crossed the host.
            let frame = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let read = read_text_frame(&mut client);
                tokio::pin!(read);
                loop {
                    state.events.publish(published.clone());
                    tokio::select! {
                        frame = &mut read => break frame,
                        _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
                    }
                }
            })
            .await
            .expect("the message must arrive");
            assert_eq!(frame.contains("secret instruction"), sees_body, "{frame}");
            assert_eq!(frame.contains(HIDDEN_BODY), !sees_body, "{frame}");
        }
    }
}
