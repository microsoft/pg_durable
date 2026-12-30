// Copyright (c) Microsoft Corporation.
// Licensed under the PostgreSQL License.

//! ExecuteHTTP activity - makes HTTP requests
//!
//! `pg_durable.http_security` selects disabled, restricted (default), or
//! unrestricted outbound HTTP(S) access at server startup. The worker passes
//! an immutable policy snapshot to both HTTP activities.
//!
//! See docs/http-security.md for the full security model.

use duroxide::ActivityContext;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use sqlx::PgPool;
use tokio::sync::Semaphore;

use crate::origin::{retry_metadata, Route, RoutingError};
use crate::ssrf::{HttpPolicy, HttpSecurity};
use crate::types::HttpConfig;

/// Activity name for registration and scheduling
pub const NAME: &str = "pg_durable::activity::execute-http";

pub(super) async fn authorize_request(
    ctx: &ActivityContext,
    route: &Route,
    submitted_by: &str,
    endpoint: bool,
    multipart: bool,
) -> Result<(), String> {
    retry_metadata!(
        ctx.cancelled(),
        check_http_privilege(
            &route.pool,
            submitted_by,
            endpoint,
            multipart,
            route.origin.as_ref(),
        )
    )
    .await
}

/// Check the HTTP privilege required by the request's destination and body mode.
///
/// This closes the bypass path where a user crafts a raw Durofut JSON and
/// passes it directly to `df.start()`, inserting an HTTP node without going
/// through the DSL guard in `df.http()`.
pub(crate) async fn check_http_privilege(
    pool: &PgPool,
    submitted_by: &str,
    endpoint: bool,
    multipart: bool,
    origin: Option<&crate::origin::Origin>,
) -> Result<(), RoutingError> {
    let mut tx = crate::origin::begin_metadata(pool, origin)
        .await
        .map_err(|error| RoutingError::preflight("HTTP origin validation failed", error))?;
    // Resolve a search_path-independent spelling, but report the conventional
    // signature that users write in GRANT/REVOKE.
    let (qualified_signature, signature) = match (multipart, endpoint) {
        (false, false) => (
            "df.http(pg_catalog.text,pg_catalog.text,pg_catalog.text,pg_catalog.jsonb,pg_catalog.int4)",
            "df.http(text,text,text,jsonb,integer)",
        ),
        (false, true) => (
            "df.http(df.http_endpoint,pg_catalog.text,pg_catalog.text,pg_catalog.jsonb,pg_catalog.int4)",
            "df.http(df.http_endpoint,text,text,jsonb,integer)",
        ),
        (true, false) => (
            "df.http_multipart(pg_catalog.text,pg_catalog.text,pg_catalog.jsonb,pg_catalog.jsonb,pg_catalog.int4)",
            "df.http_multipart(text,text,jsonb,jsonb,integer)",
        ),
        (true, true) => (
            "df.http_multipart(df.http_endpoint,pg_catalog.text,pg_catalog.jsonb,pg_catalog.jsonb,pg_catalog.int4)",
            "df.http_multipart(df.http_endpoint,text,jsonb,jsonb,integer)",
        ),
    };
    let function = if multipart {
        "df.http_multipart"
    } else {
        "df.http"
    };
    let role: Option<(bool, bool)> = sqlx::query_as(
        "SELECT role.rolsuper, COALESCE(pg_catalog.has_function_privilege(
             role.oid, pg_catalog.to_regprocedure($2)::pg_catalog.oid, 'EXECUTE'), false)
         FROM pg_catalog.pg_roles AS role WHERE role.rolname OPERATOR(pg_catalog.=) $1",
    )
    .bind(submitted_by)
    .bind(qualified_signature)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| {
        RoutingError::preflight(
            &format!("HTTP privilege check failed for role '{submitted_by}'"),
            e,
        )
    })?;

    if let Some((is_super, has_priv)) = role {
        crate::types::reject_worker_execution_role(submitted_by, is_super)
            .map_err(RoutingError::Permanent)?;
        if has_priv {
            return tx.rollback().await.map_err(|error| {
                RoutingError::preflight("HTTP privilege check close failed", error)
            });
        }
    }
    Err(RoutingError::Permanent(format!(
        "Blocked: role '{submitted_by}' does not have EXECUTE privilege on {function}() for this request. \
         Required function: {signature}. Use df.grant_usage with include_http => true to allow HTTP requests."
    )))
}

/// Build a reqwest Client with optional SSRF-safe DNS resolver.
///
/// No client-level timeout is set: the timeout is per-node config, so callers
/// apply it with `RequestBuilder::timeout`.
///
/// A default `User-Agent` is set so requests are not anonymous: some endpoints
/// (e.g. fly.io-hosted services) reject requests that omit it. Nodes may still
/// override it via an explicit `User-Agent` header.
///
/// Redirects are disabled to prevent redirect-based SSRF bypasses: an attacker
/// could host a 302 redirecting to `http://169.254.169.254/...`, and reqwest
/// would follow it without calling our DNS resolver (since the target is an IP
/// literal).
///
/// Restricted mode also disables environment/system proxies. A proxy resolves
/// the destination itself, which would bypass `SsrfSafeResolver`'s check of the
/// address reqwest ultimately reaches.
fn build_client(security: HttpSecurity) -> Result<reqwest::Client, String> {
    if security == HttpSecurity::Disabled {
        return Err("Blocked: outbound HTTP requests are disabled.".to_string());
    }
    let builder = reqwest::Client::builder()
        .user_agent(concat!("pg_durable/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none());

    let builder = if security == HttpSecurity::Restricted {
        use crate::ssrf::{SsrfSafeResolver, SystemResolver};
        let resolver = SsrfSafeResolver::wrapping(Arc::new(SystemResolver));
        builder.no_proxy().dns_resolver(Arc::new(resolver))
    } else {
        builder
    };

    builder
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {e}"))
}

static RESTRICTED_HTTP_CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
static UNRESTRICTED_HTTP_CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();

/// The process-wide HTTP client for this security mode, built on first use.
///
/// The client owns reqwest's connection pool, so building it per request meant
/// a fresh TCP and TLS handshake every time. Caching it keeps connections alive
/// across requests and builds the SSRF-safe resolver and TLS connector once.
/// Construction errors are also cached until the worker process restarts;
/// request-time failures do not affect the cached client.
pub(crate) fn http_client(security: HttpSecurity) -> Result<&'static reqwest::Client, String> {
    let client = match security {
        HttpSecurity::Disabled => {
            return Err("Blocked: outbound HTTP requests are disabled.".to_string());
        }
        HttpSecurity::Restricted => &RESTRICTED_HTTP_CLIENT,
        HttpSecurity::Unrestricted => &UNRESTRICTED_HTTP_CLIENT,
    };
    client
        .get_or_init(|| build_client(security))
        .as_ref()
        .map_err(|e| e.clone())
}

/// Execute an HTTP request and return the response as JSON
pub(crate) async fn execute(
    ctx: ActivityContext,
    route: &mut crate::origin::Route,
    semaphore: Arc<Semaphore>,
    policy: Arc<HttpPolicy>,
    config_json: String,
) -> Result<String, String> {
    let config: HttpConfig =
        serde_json::from_str(&config_json).map_err(|e| format!("Invalid HTTP config: {e}"))?;

    // Audit context — submitted_by is always set by the orchestration (from
    // FunctionNode.submitted_by which is non-optional), but guard explicitly
    // so a missing value produces a clear error instead of a confusing
    // 'role "unknown" does not exist' from the regrole cast.
    let audit_user = config
        .submitted_by
        .as_deref()
        .ok_or("Blocked: HTTP node has no submitted_by \u{2014} cannot verify privilege")?;

    // Every log line and error below reports this, never `config.url`: an Azure
    // SAS token lives entirely in the query string, and both sinks outlive the
    // instance (the server log has no retention bound; errors are persisted to
    // df.nodes.result and into duroxide history).
    let safe_url = crate::redact::redact_url(&config.url);

    // Validation chain — order is security-critical:
    //   0. Privilege: submitted_by must hold EXECUTE on df.http(). Closes the
    //                 bypass path where a user crafts raw Durofut JSON and passes
    //                 it to df.start() without going through the DSL guard.
    //   1. Scheme:    blocks file://, gopher://, etc.
    //   2. Allowlist: blocks ALL bare IPs (public and private) + unlisted
    //                 domains. Fails-closed on malformed URLs. Because bare IPs
    //                 bypass the DNS resolver entirely in reqwest, this is the
    //                 definitive gate for IP-literal URLs.
    //   3. DNS resolver (SsrfSafeResolver): catches DNS rebinding — a hostname
    //                 that passes the allowlist but resolves to a private IP at
    //                 connect time.
    //
    // Steps 1 and 2 inspect the parsed URL that step 4 sends, so no parser
    // differential can separate what we approve from what we request.

    // --- Privilege check (Layer 0): submitted_by must have EXECUTE on df.http() ---
    authorize_request(&ctx, route, audit_user, config.endpoint.is_some(), false)
        .await
        .inspect_err(|_| {
            ctx.trace_info(format!(
                "HTTP BLOCKED (privilege) url={safe_url} submitted_by={audit_user}"
            ));
        })?;

    config.secret_options.validate(
        config.body.is_some(),
        &config.method,
        false,
        config.headers.as_ref(),
    )?;
    config.body_options.validate()?;
    ctx.trace_info("HTTP authorization checked; preparing request");
    let mut catalog = crate::endpoints::EndpointCatalog::new(
        audit_user,
        &semaphore,
        route.database.as_deref(),
        route.origin.as_ref(),
    );
    let mut prepared = crate::endpoints::prepare_request(
        &mut catalog,
        config.endpoint.as_deref(),
        &config.url,
        config.headers.as_ref(),
    )
    .await
    .inspect_err(|_| {
        ctx.trace_info(format!(
            "HTTP BLOCKED (malformed) url={safe_url} submitted_by={audit_user}"
        ));
    })?;
    let request_url = &prepared.url;
    let safe_url = if config.endpoint.is_some() {
        crate::redact::redact_url(request_url.as_str())
    } else {
        safe_url
    };

    // --- Scheme validation (always enforced) ---
    crate::ssrf::validate_scheme(request_url, policy.security).inspect_err(|_| {
        ctx.trace_info(format!(
            "HTTP BLOCKED (scheme) url={safe_url} submitted_by={audit_user}"
        ));
    })?;

    // --- Endpoint allow-list (blocks all bare IPs + unlisted domains) ---
    crate::ssrf::validate_allowlist(request_url, &policy).inspect_err(|_| {
        ctx.trace_info(format!(
            "HTTP BLOCKED (allowlist) url={safe_url} submitted_by={audit_user}"
        ));
    })?;

    let resolved = config
        .secret_options
        .resolve(&mut catalog, &mut prepared, config.headers.as_ref())
        .await?;
    catalog.close().await?;
    let safe_url = if config
        .secret_options
        .secret_bindings
        .as_ref()
        .is_some_and(|bindings| !bindings.query.is_empty())
    {
        crate::redact::redact_url(prepared.url.as_str())
    } else {
        safe_url
    };
    let request_url = prepared.url;
    let start = std::time::Instant::now();
    ctx.trace_info(format!(
        "HTTP {} {safe_url} submitted_by={audit_user}",
        config.method
    ));

    // Shared client with SSRF-safe resolver in restricted mode; the
    // per-node timeout is applied to the request, not the client.
    let client = http_client(policy.security)?;

    // Build request based on method
    let mut request = match config.method.as_str() {
        "GET" => client.get(request_url),
        "POST" => client.post(request_url),
        "PUT" => client.put(request_url),
        "DELETE" => client.delete(request_url),
        "PATCH" => client.patch(request_url),
        _ => return Err(format!("Unsupported HTTP method: {}", config.method)),
    }
    .timeout(Duration::from_secs(config.timeout_seconds));

    // Add headers
    if let Some(headers) = &config.headers {
        if let Some(obj) = headers.as_object() {
            for (key, value) in obj {
                if resolved.form_body.is_some() && key.eq_ignore_ascii_case("content-type") {
                    continue;
                }
                if let Some(v) = value.as_str() {
                    request = request.header(key, v);
                }
            }
        }
    }

    if let Some((name, value)) = prepared.credential_header {
        request = request.header(name, value);
    }
    request = request.headers(resolved.headers);

    // Add body (for POST/PUT/PATCH)
    if let Some(body) = resolved.form_body {
        config.body_options.check_request_bytes(body.len() as u64)?;
        request = request
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body);
    } else if let Some(body) = config.body {
        config.body_options.check_request_bytes(body.len() as u64)?;
        request = request.body(body);
    }

    // Execute request
    authorize_request(&ctx, route, audit_user, config.endpoint.is_some(), false).await?;
    super::check_dispatch(&ctx)?;
    let response = request.send().await.map_err(|e| {
        let e = e.without_url();
        let err_string = e.to_string();

        // Detect SSRF IP-blocklist rejections from the resolver and emit
        // a structured audit log (mirrors the scheme-block log above).
        if crate::ssrf::is_ssrf_block_error(&err_string) {
            ctx.trace_info(format!(
                "HTTP BLOCKED (ip) url={safe_url} submitted_by={audit_user}"
            ));
            return err_string;
        }

        // Try to extract status code from error if available
        let status_info = e
            .status()
            .map(|s| format!(" (HTTP {})", s.as_u16()))
            .unwrap_or_default();

        if e.is_timeout() {
            format!(
                "HTTP timeout after {}s{}: {}",
                config.timeout_seconds, status_info, safe_url
            )
        } else if e.is_connect() {
            format!("HTTP connection failed{status_info}: {safe_url} - {err_string}")
        } else {
            format!("HTTP request failed{status_info}: {safe_url} - {err_string}")
        }
    })?;

    let status = response.status();
    let status_code = status.as_u16();

    // Collect response headers
    let response_headers =
        crate::activities::http_response::collect_headers(&response, &config.body_options);

    // Text or base64 depending on Content-Type — see activities::http_response.
    let mut response_body =
        crate::activities::http_response::read_body(response, &config.body_options).await?;

    if !status.is_server_error() {
        response_body
            .store_in_sink(
                &config.body_options,
                audit_user,
                super::http_response::SinkDestination {
                    database: config.database.as_deref(),
                    source: route,
                    ctx: &ctx,
                },
                &semaphore,
                Duration::from_secs(config.timeout_seconds),
            )
            .await?;
    }

    let duration_ms = start.elapsed().as_millis() as u64;
    let is_ok = status.is_success();

    ctx.trace_info(format!(
        "HTTP {} completed: status={}, ok={}, encoding={}, duration={}ms",
        config.method,
        status_code,
        is_ok,
        response_body.encoding(),
        duration_ms
    ));

    // Fail on 5xx server errors (transient, should retry)
    if status.is_server_error() {
        return Err(format!(
            "HTTP {} {safe_url} returned {}: {}",
            config.method,
            status_code,
            response_body.error_preview()
        ));
    }

    // Return response for all other cases (including 4xx)
    // 4xx are client errors - user should handle in workflow logic
    crate::activities::http_response::serialize_envelope(
        status_code,
        &response_body,
        &response_headers,
        is_ok,
        duration_ms,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct EnvGuard {
        name: &'static str,
        original: Option<OsString>,
    }

    impl EnvGuard {
        fn set(name: &'static str, value: &str) -> Self {
            let original = std::env::var_os(name);
            std::env::set_var(name, value);
            Self { name, original }
        }

        fn remove(name: &'static str) -> Self {
            let original = std::env::var_os(name);
            std::env::remove_var(name);
            Self { name, original }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.original {
                Some(value) => std::env::set_var(self.name, value),
                None => std::env::remove_var(self.name),
            }
        }
    }

    #[tokio::test]
    async fn restricted_mode_ignores_environment_proxy() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let proxy_url = format!("http://{}", listener.local_addr().unwrap());

        let _http_proxy_upper = EnvGuard::set("HTTP_PROXY", &proxy_url);
        let _http_proxy_lower = EnvGuard::set("http_proxy", &proxy_url);
        let _no_proxy_upper = EnvGuard::remove("NO_PROXY");
        let _no_proxy_lower = EnvGuard::remove("no_proxy");

        let (stop_tx, stop_rx) = mpsc::channel();
        let proxy_thread = std::thread::spawn(move || loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    let mut request = [0; 1024];
                    let _ = stream.read(&mut request);
                    stream
                        .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                        .unwrap();
                    return true;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if stop_rx.try_recv().is_ok() {
                        return false;
                    }
                    std::thread::yield_now();
                }
                Err(error) => panic!("proxy listener failed: {error}"),
            }
        });

        let client = build_client(HttpSecurity::Restricted).unwrap();
        let _ = client
            .get("http://pg-durable-proxy-test.invalid/")
            .timeout(Duration::from_secs(1))
            .send()
            .await;
        stop_tx.send(()).unwrap();
        let proxy_was_used = proxy_thread.join().unwrap();

        assert!(
            !proxy_was_used,
            "restricted HTTP modes must bypass system proxies"
        );
    }

    /// Kept as a single test because `http_client()` caches into a process-wide
    /// `OnceLock`; a second `#[tokio::test]` touching it could reuse a client
    /// bound to another test's runtime.
    #[tokio::test]
    async fn shared_client_reuses_connections_without_sharing_request_options() {
        assert!(build_client(HttpSecurity::Disabled).is_err());
        assert!(http_client(HttpSecurity::Disabled).is_err());
        let unrestricted = http_client(HttpSecurity::Unrestricted).unwrap();
        let restricted = http_client(HttpSecurity::Restricted).unwrap();
        assert!(!std::ptr::eq(unrestricted, restricted));
        assert!(std::ptr::eq(
            restricted,
            http_client(HttpSecurity::Restricted).unwrap()
        ));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();

        let keep_alive_thread = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut connections = Vec::new();
            let mut requests = Vec::new();
            while requests.len() < 2 && std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_millis(20)))
                            .unwrap();
                        stream
                            .set_write_timeout(Some(Duration::from_secs(1)))
                            .unwrap();
                        connections.push((stream, Vec::new()));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(error) => panic!("keep-alive listener failed: {error}"),
                }
                for (stream, request) in &mut connections {
                    let mut buffer = [0; 1024];
                    match stream.read(&mut buffer) {
                        Ok(n) => request.extend_from_slice(&buffer[..n]),
                        Err(error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) => {}
                        Err(error) => panic!("keep-alive read failed: {error}"),
                    }
                    if request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                        requests.push(std::mem::take(request));
                        stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\
                                  Set-Cookie: pooled=not-for-next-request; Path=/\r\n\r\nok",
                            )
                            .unwrap();
                    }
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            (connections.len(), requests)
        });

        // Reacquire the client and consume each body: retaining one local client
        // or timing out both responses would not prove cross-lookup TCP reuse.
        let responses = tokio::time::timeout(Duration::from_secs(5), async {
            let first = http_client(HttpSecurity::Restricted)
                .unwrap()
                .get(&url)
                .header("Authorization", "Bearer first-only")
                .header("Cookie", "caller=first-only")
                .timeout(Duration::from_secs(2))
                .send()
                .await?
                .text()
                .await?;
            let second = http_client(HttpSecurity::Restricted)
                .unwrap()
                .get(&url)
                .timeout(Duration::from_secs(2))
                .send()
                .await?
                .text()
                .await?;
            Ok::<_, reqwest::Error>([first, second])
        })
        .await;

        let (connection_count, requests) = keep_alive_thread.join().unwrap();
        assert_eq!(responses.unwrap().unwrap(), ["ok", "ok"]);
        assert_eq!(requests.len(), 2);
        assert_eq!(
            connection_count, 1,
            "separate client lookups must reuse TCP"
        );
        let first = String::from_utf8(requests[0].clone())
            .unwrap()
            .to_ascii_lowercase();
        let second = String::from_utf8(requests[1].clone())
            .unwrap()
            .to_ascii_lowercase();
        assert!(first.contains("\r\nauthorization: bearer first-only\r\n"));
        assert!(first.contains("\r\ncookie: caller=first-only\r\n"));
        assert!(!second.contains("\r\nauthorization:"));
        assert!(!second.contains("\r\ncookie:"));

        // Accept connections and never reply, so only the timeout can end a request.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let (stop_tx, stop_rx) = mpsc::channel();
        let stall_thread = std::thread::spawn(move || {
            let mut accepted = Vec::new();
            loop {
                match listener.accept() {
                    Ok((stream, _)) => accepted.push(stream),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if !matches!(stop_rx.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(error) => panic!("stall listener failed: {error}"),
                }
            }
        });

        // An IP-literal URL never reaches the DNS resolver, so loopback is
        // reachable in this client-only test, unlike a validated HTTP activity.
        let url = format!("http://{addr}/");

        let timeouts = tokio::time::timeout(Duration::from_secs(5), async {
            let short_started = std::time::Instant::now();
            let short_result = http_client(HttpSecurity::Restricted)
                .unwrap()
                .get(url.as_str())
                .timeout(Duration::from_millis(200))
                .send()
                .await;
            let short_elapsed = short_started.elapsed();

            let long_started = std::time::Instant::now();
            let long_result = http_client(HttpSecurity::Restricted)
                .unwrap()
                .get(url.as_str())
                .timeout(Duration::from_millis(900))
                .send()
                .await;
            (
                short_result,
                short_elapsed,
                long_result,
                long_started.elapsed(),
            )
        })
        .await;

        stop_tx.send(()).unwrap();
        stall_thread.join().unwrap();
        let (short_result, short_elapsed, long_result, long_elapsed) = timeouts.unwrap();
        let short_error = short_result.expect_err("a stalled response must fail");
        let long_error = long_result.expect_err("a stalled response must fail");

        // execute() branches on is_timeout() to build its error message.
        assert!(
            short_error.is_timeout(),
            "expected a timeout error, got: {short_error}"
        );
        assert!(
            long_error.is_timeout(),
            "expected a timeout error, got: {long_error}"
        );

        assert!(
            short_elapsed < Duration::from_millis(600),
            "first request overran its 200ms deadline: {short_elapsed:?}"
        );
        assert!(
            long_elapsed > Duration::from_millis(600),
            "second request inherited the first request's deadline: {long_elapsed:?}"
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let body_server = async {
            let mut connections = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    let mut buffer = [0; 1024];
                    let bytes_read = stream.read(&mut buffer).await.unwrap();
                    assert!(bytes_read > 0, "connection closed before request headers");
                    request.extend_from_slice(&buffer[..bytes_read]);
                }
                let is_long = request.starts_with(b"GET /long HTTP/1.1\r\n");
                connections.push((stream, is_long));
            }

            for (stream, _) in &mut connections {
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\no")
                    .await
                    .unwrap();
            }
            tokio::time::sleep(Duration::from_millis(700)).await;
            for (stream, is_long) in &mut connections {
                if *is_long {
                    stream.write_all(b"k").await.unwrap();
                }
            }
        };

        let body_requests = async {
            let started = std::time::Instant::now();
            let (short_response, long_response) = tokio::join!(
                http_client(HttpSecurity::Restricted)
                    .unwrap()
                    .get(format!("{url}/short"))
                    .timeout(Duration::from_millis(200))
                    .send(),
                http_client(HttpSecurity::Restricted)
                    .unwrap()
                    .get(format!("{url}/long"))
                    .timeout(Duration::from_secs(2))
                    .send(),
            );
            let short_response =
                short_response.expect("short request must receive headers before its deadline");
            let long_response =
                long_response.expect("long request must receive headers before its deadline");

            tokio::join!(
                async {
                    let result = short_response.bytes().await;
                    (result, started.elapsed())
                },
                long_response.text(),
            )
        };
        let ((), ((short_body, short_elapsed), long_body)) =
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(body_server, body_requests)
            })
            .await
            .expect("body deadline fixture did not finish");

        let body_error = short_body.expect_err("a stalled response body must fail");
        assert!(
            body_error.is_timeout(),
            "expected a body timeout error, got: {body_error}"
        );
        assert!(
            short_elapsed < Duration::from_millis(600),
            "body read overran the short request's 200ms deadline: {short_elapsed:?}"
        );
        assert_eq!(
            long_body.expect("the overlapping long request must complete"),
            "ok"
        );
    }
}
