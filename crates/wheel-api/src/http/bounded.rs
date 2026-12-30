// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Reading an engine's response with a ceiling.
//!
//! Whatever answers on a project's engine socket is reachable by that project's agents, which share
//! its uid, so its response bodies are agent-controlled. This API's replicas are shared by every
//! tenant: a body read whole into memory without a ceiling lets one project take a replica down for
//! all of them. Every buffered read of an engine body goes through here, and a breach is an error
//! that names the ceiling, never a truncated body.

use bytes::{Bytes, BytesMut};

/// A small engine reply: an id, a warning, an error message, the capability list.
pub const SMALL_REPLY: usize = 64 * 1024;

#[derive(Debug)]
pub enum ReadError {
    /// The body is larger than `cap` bytes; nothing was kept.
    TooLarge {
        cap: usize,
    },
    Read(reqwest::Error),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::TooLarge { cap } => {
                write!(f, "the engine's response was larger than {cap} bytes")
            }
            ReadError::Read(e) => write!(f, "reading the engine's response failed: {e}"),
        }
    }
}

/// Read at most `cap` bytes of `resp`. `what` names the read in the log line a breach writes.
pub async fn read_capped(
    mut resp: reqwest::Response,
    cap: usize,
    what: &'static str,
) -> Result<Bytes, ReadError> {
    let breach = || {
        tracing::warn!(
            what,
            cap,
            "engine response over its size cap; refused, nothing relayed"
        );
        ReadError::TooLarge { cap }
    };
    if resp.content_length().is_some_and(|n| n > cap as u64) {
        return Err(breach());
    }
    let mut body = BytesMut::new();
    while let Some(chunk) = resp.chunk().await.map_err(ReadError::Read)? {
        if body.len() + chunk.len() > cap {
            return Err(breach());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body.freeze())
}

/// [`read_capped`], parsed as JSON. A body that is not JSON is `Ok(None)`, as callers treat an
/// unreadable reply as no reply.
pub async fn json_capped<T: serde::de::DeserializeOwned>(
    resp: reqwest::Response,
    cap: usize,
    what: &'static str,
) -> Result<Option<T>, ReadError> {
    let bytes = read_capped(resp, cap, what).await?;
    Ok(serde_json::from_slice(&bytes).ok())
}

impl From<ReadError> for crate::error::ApiError {
    fn from(e: ReadError) -> Self {
        match e {
            ReadError::TooLarge { cap } => crate::error::ApiError::EngineResponseTooLarge { cap },
            ReadError::Read(e) => {
                tracing::warn!(error = ?e, "reading the engine's response failed");
                crate::error::ApiError::BadGateway("engine response truncated")
            }
        }
    }
}

/// The MCP engine reads one replica buffers at once: a pool shared by every tenant, of which each
/// project may hold only its share. The share is what keeps one project whose engine trickles its
/// answers from holding every read and starving the others; the bounded wait keeps a full pool from
/// queueing calls without end.
pub struct McpReads {
    pool: std::sync::Arc<tokio::sync::Semaphore>,
    per_project: crate::http::bridges::BridgeCounter,
    share: usize,
    wait: std::time::Duration,
}

/// Held for the length of one MCP engine call, the read of its answer included.
pub struct McpRead {
    _pool: tokio::sync::OwnedSemaphorePermit,
    _project: crate::http::bridges::BridgeSlot,
}

impl McpReads {
    pub fn new(limits: &crate::config::EngineReads) -> Self {
        Self {
            pool: std::sync::Arc::new(tokio::sync::Semaphore::new(limits.mcp_max_in_flight)),
            per_project: crate::http::bridges::BridgeCounter::new(),
            share: limits.mcp_max_in_flight_per_project,
            wait: std::time::Duration::from_millis(limits.mcp_wait_ms),
        }
    }

    /// A read for `project`, or a 503 asking to retry: at once when the project already holds its
    /// share, after the bounded wait when the pool is full.
    pub async fn acquire(&self, project: uuid::Uuid) -> Result<McpRead, crate::error::ApiError> {
        let busy = crate::error::ApiError::EngineReadsBusy;
        let Some(slot) = self.per_project.acquire(project, self.share) else {
            tracing::warn!(%project, share = self.share, "project at its share of mcp engine reads");
            return Err(busy);
        };
        match tokio::time::timeout(self.wait, self.pool.clone().acquire_owned()).await {
            Ok(Ok(permit)) => Ok(McpRead {
                _pool: permit,
                _project: slot,
            }),
            _ => {
                tracing::warn!(%project, "mcp engine read pool full past its wait");
                Err(busy)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, routing::get, Router};

    async fn serve(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        format!("http://{addr}")
    }

    fn chunked(chunks: usize, size: usize) -> Body {
        let stream = futures_util::stream::iter(
            (0..chunks).map(move |_| Ok::<_, std::io::Error>(Bytes::from(vec![b'x'; size]))),
        );
        Body::from_stream(stream)
    }

    async fn fetch(path: &str) -> reqwest::Response {
        let base = serve(
            Router::new()
                .route("/exact", get(|| async { vec![b'x'; 100] }))
                .route("/declared", get(|| async { vec![b'x'; 101] }))
                .route("/chunked", get(|| async { chunked(11, 10) }))
                .route("/json", get(|| async { r#"{"a":1}"# }))
                .route("/junk", get(|| async { "not json" })),
        )
        .await;
        reqwest::get(format!("{base}{path}")).await.unwrap()
    }

    #[tokio::test]
    async fn a_body_at_the_cap_is_read_whole() {
        let body = read_capped(fetch("/exact").await, 100, "test")
            .await
            .unwrap();
        assert_eq!(body.len(), 100);
    }

    #[tokio::test]
    async fn a_declared_length_over_the_cap_is_refused_before_reading() {
        let err = read_capped(fetch("/declared").await, 100, "test")
            .await
            .unwrap_err();
        assert!(matches!(err, ReadError::TooLarge { cap: 100 }));
    }

    /// A server that declares 10 MiB and then sends nothing: only the declared length can refuse
    /// it, so a refusal that waited for the body would hang here instead.
    #[tokio::test]
    async fn a_declared_length_is_refused_without_waiting_for_the_body() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut conn, &mut req).await;
            conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10485760\r\n\r\n")
                .await
                .unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        });
        let resp = reqwest::get(format!("http://{addr}/")).await.unwrap();
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            read_capped(resp, 100, "test"),
        )
        .await
        .expect("refused at once, not after the body")
        .unwrap_err();
        assert!(matches!(err, ReadError::TooLarge { cap: 100 }));
    }

    #[tokio::test]
    async fn an_undeclared_body_is_refused_once_it_passes_the_cap() {
        let err = read_capped(fetch("/chunked").await, 100, "test")
            .await
            .unwrap_err();
        assert!(matches!(err, ReadError::TooLarge { cap: 100 }));
        assert!(err.to_string().contains("100 bytes"));
    }

    #[tokio::test]
    async fn json_is_parsed_and_junk_is_no_reply() {
        let v: Option<serde_json::Value> = json_capped(fetch("/json").await, 100, "test")
            .await
            .unwrap();
        assert_eq!(v, Some(serde_json::json!({"a": 1})));
        let v: Option<serde_json::Value> = json_capped(fetch("/junk").await, 100, "test")
            .await
            .unwrap();
        assert_eq!(v, None);
    }

    #[test]
    fn a_breach_is_a_named_502() {
        use axum::response::IntoResponse;
        let resp = crate::error::ApiError::from(ReadError::TooLarge { cap: 7 }).into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::BAD_GATEWAY);
    }
}
