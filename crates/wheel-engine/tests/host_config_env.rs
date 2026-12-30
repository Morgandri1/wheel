// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Host configuration validation.
//!
//! One test, sequenced internally: environment variables are process-global, so parallel cases
//! would race each other rather than test anything.

use wheel_engine::host::config::{Backend, Config};

fn base() {
    std::env::set_var("WHEEL_HOST_SECRET", "host-secret-at-least-16-chars");
    std::env::remove_var("SANDBOX_BACKEND");
    std::env::remove_var("WHEEL_ENV");
    std::env::remove_var("ENGINE_BASE_URL");
    std::env::remove_var("CONTAINER_MEMORY_MB");
    std::env::remove_var("BIND_ADDR");
    std::env::remove_var("PORT");
    std::env::remove_var("WHEEL_HARNESS_AUTH_OAUTH_PROJECTS");
}

#[test]
fn host_config_validation() {
    // --- the secret ---------------------------------------------------------------------------
    // This bearer is the only thing between anything that can reach the port and control of every
    // tenant's sandbox, so a short one is refused rather than warned about.
    base();
    std::env::set_var("WHEEL_HOST_SECRET", "short");
    assert!(
        Config::from_env().is_err(),
        "a 5-char host secret must be refused"
    );

    base();
    std::env::remove_var("WHEEL_HOST_SECRET");
    assert!(
        Config::from_env().is_err(),
        "a missing host secret must be refused"
    );

    // --- backend selection --------------------------------------------------------------------
    base();
    let cfg = Config::from_env().expect("docker is the default backend");
    assert_eq!(cfg.backend, Backend::Docker);

    base();
    std::env::set_var("SANDBOX_BACKEND", "process");
    assert_eq!(Config::from_env().unwrap().backend, Backend::Process);

    base();
    std::env::set_var("SANDBOX_BACKEND", "nonsense");
    assert!(
        Config::from_env().is_err(),
        "an unrecognised backend must fail loudly rather than fall back to a default"
    );

    // The external backend performs no isolation at all — it just forwards to a URL — so it is
    // only allowed when dev has been asked for explicitly.
    base();
    std::env::set_var("SANDBOX_BACKEND", "external");
    assert!(
        Config::from_env().is_err(),
        "external must be refused outside dev: it is not a sandbox"
    );

    base();
    std::env::set_var("SANDBOX_BACKEND", "external");
    std::env::set_var("WHEEL_ENV", "dev");
    let cfg = Config::from_env().expect("external is allowed in dev");
    assert_eq!(cfg.backend, Backend::External);
    assert_eq!(
        cfg.engine_base_url, "http://127.0.0.1:7000",
        "default engine base"
    );

    base();
    std::env::set_var("SANDBOX_BACKEND", "external");
    std::env::set_var("WHEEL_ENV", "dev");
    std::env::set_var("ENGINE_BASE_URL", "http://engine.test:9999");
    assert_eq!(
        Config::from_env().unwrap().engine_base_url,
        "http://engine.test:9999"
    );

    // --- numeric parsing ----------------------------------------------------------------------
    base();
    std::env::set_var("CONTAINER_MEMORY_MB", "not-a-number");
    assert!(
        Config::from_env().is_err(),
        "a non-numeric limit must fail rather than silently default"
    );

    base();
    std::env::set_var("CONTAINER_MEMORY_MB", "2048");
    assert_eq!(Config::from_env().unwrap().memory_bytes, 2048 * 1024 * 1024);

    // --- derived names ------------------------------------------------------------------------
    base();
    let cfg = Config::from_env().unwrap();
    let id = uuid::Uuid::nil();
    assert_eq!(cfg.container_name(&id), format!("wheel-p-{id}"));
    assert_eq!(cfg.volume_name(&id), format!("wheel-p-{id}-data"));
    assert_eq!(cfg.engine_url(&id), format!("http://wheel-p-{id}:7000"));
    // --- where we listen ------------------------------------------------------------------------
    // The platform tells the app which port to use through $PORT, and probes that port. Binding
    // 7100 while the checker probes $PORT means every probe reaches nothing, the replica is
    // declared unhealthy and the container is stopped — which took this service down twice, once
    // per health-check path tried, before the cause turned out to be the port and not the path.
    base();
    assert_eq!(
        Config::from_env().unwrap().bind_addr,
        "0.0.0.0:7100",
        "the documented default, when the platform says nothing"
    );

    base();
    std::env::set_var("PORT", "8080");
    assert_eq!(Config::from_env().unwrap().bind_addr, "0.0.0.0:8080");

    base();
    std::env::set_var("PORT", " 7100 ");
    assert_eq!(
        Config::from_env().unwrap().bind_addr,
        "0.0.0.0:7100",
        "a padded PORT must not produce an unparseable address"
    );

    // An explicit BIND_ADDR still wins, for anyone binding a specific interface.
    base();
    std::env::set_var("PORT", "8080");
    std::env::set_var("BIND_ADDR", "127.0.0.1:9000");
    assert_eq!(Config::from_env().unwrap().bind_addr, "127.0.0.1:9000");

    // --- WHEEL_HARNESS_AUTH_OAUTH_PROJECTS ("docs/proposals/wheeld-first-class-cloud-api-key-
    // policy.md", wow-agent-brief task 4) — fail-secure: unset means nobody is exempted, and a
    // malformed entry fails the boot naming the token rather than being silently dropped, the same
    // discipline `SANDBOX_BACKEND=nonsense` gets above.
    base();
    assert!(
        Config::from_env()
            .unwrap()
            .oauth_allowed_projects
            .is_empty(),
        "unset must mean no exemptions, not \"unrestricted\""
    );

    base();
    let a = uuid::Uuid::new_v4();
    let b = uuid::Uuid::new_v4();
    std::env::set_var("WHEEL_HARNESS_AUTH_OAUTH_PROJECTS", format!(" {a}, {b} "));
    assert_eq!(
        Config::from_env().unwrap().oauth_allowed_projects,
        vec![a, b],
        "comma-separated ids, whitespace trimmed"
    );

    base();
    std::env::set_var("WHEEL_HARNESS_AUTH_OAUTH_PROJECTS", "not-a-uuid");
    match Config::from_env() {
        Ok(_) => panic!("a malformed project id must fail boot, not be silently dropped"),
        Err(e) => assert!(
            e.to_string().contains("not-a-uuid"),
            "error should name the bad token: {e}"
        ),
    }

    base();

    // --- the scratch root ---------------------------------------------------------------------
    // Agents' TMPDIR lives under it, and tools make unix sockets there.
    base();
    std::env::set_var("SANDBOX_BACKEND", "process");
    assert_eq!(
        Config::from_env().unwrap().scratch_dir,
        "/tmp/wheel-scratch",
        "pinned by default"
    );
    std::env::set_var("WHEEL_SCRATCH_ROOT", "/tmp/wheel-scratch");
    assert!(Config::from_env().is_ok());
    for other in ["/var/lib/wheel/s", "/tmp/wheel-scratch/", "/tmp/s"] {
        std::env::set_var("WHEEL_SCRATCH_ROOT", other);
        let refused = Config::from_env()
            .err()
            .expect("any other root is refused at boot")
            .to_string();
        assert!(
            refused.contains("WHEEL_SCRATCH_ROOT") && refused.contains("/tmp/wheel-scratch"),
            "{refused}"
        );
    }
    std::env::set_var("SANDBOX_BACKEND", "docker");
    assert!(Config::from_env().is_ok(), "docker makes no scratch root");
    std::env::remove_var("WHEEL_SCRATCH_ROOT");

    // --- the migration's own timeout, apart from the start timeout --------------------------
    base();
    use wheel_engine::host::config::migrate_timeout;
    assert_eq!(migrate_timeout().unwrap().as_secs(), 1800, "the default");
    std::env::set_var("START_TIMEOUT_SECS", "5");
    assert_eq!(
        migrate_timeout().unwrap().as_secs(),
        1800,
        "not the start timeout"
    );
    std::env::set_var("WHEEL_MIGRATE_TIMEOUT_SECS", "3600");
    assert_eq!(migrate_timeout().unwrap().as_secs(), 3600);
    for bad in ["0", "-1", "soon"] {
        std::env::set_var("WHEEL_MIGRATE_TIMEOUT_SECS", bad);
        let refused = Config::from_env()
            .err()
            .expect("refused at boot")
            .to_string();
        assert!(refused.contains("WHEEL_MIGRATE_TIMEOUT_SECS"), "{refused}");
    }
    std::env::remove_var("WHEEL_MIGRATE_TIMEOUT_SECS");
    std::env::remove_var("START_TIMEOUT_SECS");
}
