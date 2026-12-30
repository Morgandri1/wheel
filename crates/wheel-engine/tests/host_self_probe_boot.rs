// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The boot self-probe (plan S0) is wired into `serve`, not only callable. Its own binary: the
//! report is process-global, so no other test here can have started it.

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wheel_engine::host::config::Config;

const SECRET: &str = "host-secret-at-least-16-chars";

/// Through `from_env`, as `main` builds it, so a field added to `Config` never breaks this.
/// Its own test binary, so setting the environment races nothing.
fn cfg(bind_addr: String, data_dir: &str) -> Config {
    for (k, v) in [
        ("WHEEL_HOST_SECRET", SECRET.to_string()),
        ("SANDBOX_BACKEND", "external".into()),
        ("WHEEL_ENV", "dev".into()),
        ("BIND_ADDR", bind_addr),
        ("WHEEL_DATA_DIR", data_dir.into()),
        ("WHEEL_RUN_DIR", format!("{data_dir}/run")),
        ("ENGINE_BASE_URL", "http://127.0.0.1:1".into()),
    ] {
        std::env::set_var(k, v);
    }
    std::env::remove_var("RAILWAY_PUBLIC_DOMAIN");
    Config::from_env().expect("a dev config")
}

async fn healthz(addr: &str) -> Option<serde_json::Value> {
    let mut conn = tokio::net::TcpStream::connect(addr).await.ok()?;
    let req = format!(
        "GET /host/v1/healthz HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {SECRET}\r\nConnection: close\r\n\r\n"
    );
    conn.write_all(req.as_bytes()).await.ok()?;
    let mut raw = String::new();
    conn.read_to_string(&mut raw).await.ok()?;
    let (head, body) = raw.split_once("\r\n\r\n")?;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    serde_json::from_str(body).ok()
}

/// Booted through `serve` on a backend that never drops to a uid block, healthz names why the
/// probe did not run. Were `serve` not to start it, healthz would say "not started" forever.
#[tokio::test(flavor = "multi_thread")]
async fn serve_starts_the_self_probe_and_healthz_reports_its_skip_reason() {
    let dir = std::env::temp_dir().join(format!("wheel-probe-boot-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let addr = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().to_string()
    };
    tokio::spawn(wheel_engine::host::serve(cfg(
        addr.clone(),
        dir.to_str().unwrap(),
    )));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let health = loop {
        if let Some(h) = healthz(&addr).await {
            break h;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the host never answered"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };

    let probe = &health["uid_split_probe"];
    assert_eq!(probe["state"], "not_run", "{health}");
    assert_ne!(probe["reason"], "not started", "{health}");
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        assert_eq!(
            probe["reason"], "only the process backend drops to a uid block",
            "{health}"
        );
    }
    std::fs::remove_dir_all(&dir).ok();
}
