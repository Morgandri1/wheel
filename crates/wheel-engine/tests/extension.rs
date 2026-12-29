// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! An engine carrying an extension written outside it, through the public entry point only.

use std::sync::Arc;
use std::time::Duration;

use wheel_core::program::ProgramSource;
use wheel_core::{
    Address, BoxFuture, CodecError, EncodedPacket, Extensions, Packet, PacketCodec, Program,
    ProgramError, ProgramInput, ProgramOutcome, RegistryError,
};
use wheel_engine::config::{Config, HarnessAuthPolicy, DEFAULT_STARTUP_DEADLINE_SECS};
use wheel_engine::EngineBuilder;

const SECRET: &str = "0123456789abcdef";

struct Plain;

impl PacketCodec for Plain {
    fn name(&self) -> &str {
        "plain"
    }

    fn encode(&self, packet: &dyn Packet) -> Result<EncodedPacket, CodecError> {
        Ok(EncodedPacket::new(
            packet.from(),
            packet.to(),
            packet.body().to_vec(),
        ))
    }

    fn decode(
        &self,
        from: Option<Address>,
        to: Address,
        bytes: Vec<u8>,
    ) -> Result<Box<dyn Packet>, CodecError> {
        Ok(Box::new(EncodedPacket::new(from, to, bytes)))
    }
}

struct Cobol;

impl Program for Cobol {
    fn language(&self) -> &str {
        "cobol"
    }

    fn source(&self) -> Option<&ProgramSource> {
        None
    }

    fn run<'a>(&'a self, _: ProgramInput) -> BoxFuture<'a, Result<ProgramOutcome, ProgramError>> {
        Box::pin(async {
            Err(ProgramError::NoSource {
                language: "cobol".into(),
            })
        })
    }
}

fn acme(extensions: &mut Extensions) -> Result<(), RegistryError> {
    extensions.register_codec("plain", Arc::new(Plain))?;
    extensions.register_program("cobol", Arc::new(Cobol))?;
    Ok(())
}

fn config(dir: &std::path::Path, port: u16) -> Config {
    Config {
        project_id: uuid::Uuid::new_v4(),
        engine_secret: SECRET.into(),
        vault_key: None,
        data_dir: dir.to_path_buf(),
        listen: wheel_board::ListenAddr::parse(&format!("tcp://127.0.0.1:{port}")).unwrap(),
        json_logs: false,
        tool_allow_hosts: Vec::new(),
        startup_deadline_secs: DEFAULT_STARTUP_DEADLINE_SECS,
        harness_auth: HarnessAuthPolicy::default(),
        script_execution_enabled: false,
        ingress_diagnostic_logging: false,
    }
}

#[tokio::test]
async fn what_an_extension_registers_is_served() {
    let dir = std::env::temp_dir().join(format!("wheel-ext-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let cfg = config(&dir, port);
    let engine = tokio::spawn(async move {
        let stopped = async move {
            let _ = stopped.await;
        };
        EngineBuilder::default()
            .extension("acme", acme)
            .serve_until(cfg, stopped, None)
            .await
    });

    let url = format!("http://127.0.0.1:{port}/v1/primitives");
    let client = reqwest::Client::new();
    let mut body = None;
    for _ in 0..500 {
        if let Ok(response) = client.get(&url).bearer_auth(SECRET).send().await {
            body = Some(response.text().await.unwrap());
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let body: serde_json::Value =
        serde_json::from_str(&body.expect("the engine never served")).unwrap();

    let has = |field: &str, name: &str| {
        body[field]
            .as_array()
            .is_some_and(|all| all.iter().any(|v| v == name))
    };
    assert!(has("codecs", "plain"), "{body}");
    assert!(has("codecs", "agent-prompt"), "{body}");
    assert!(has("programs", "cobol"), "{body}");
    assert!(has("programs", "python"), "{body}");

    stop.send(()).unwrap();
    engine.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

fn takes_a_built_in_name(extensions: &mut Extensions) -> Result<(), RegistryError> {
    // Ignored on purpose: that must not let the engine start.
    let _ = extensions.register_codec("agent-prompt", Arc::new(Plain));
    Ok(())
}

#[tokio::test]
async fn a_name_taken_twice_stops_the_engine_before_it_serves() {
    let dir = std::env::temp_dir().join(format!("wheel-ext-{}", uuid::Uuid::new_v4()));
    let error = EngineBuilder::default()
        .extension("acme", takes_a_built_in_name)
        .serve_until(config(&dir, 0), std::future::pending(), None)
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "codec \"agent-prompt\" is registered by both wheel-engine and acme"
    );
    assert!(!dir.exists(), "nothing was opened");
}
