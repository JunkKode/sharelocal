//! The local HTTP server: data plane, control plane and the browser UI.
//!
//! It binds `0.0.0.0` so LAN peers can reach it, but [`lan_guard`] rejects any
//! connection whose source address is not private. There is no setting that
//! relaxes this — the app is not designed to be exposed to the internet.

pub mod protocol;
pub mod routes;
pub mod tls;
pub mod ws;

use crate::state::AppState;
use crate::transfer::session::Control;
use crate::transfer::{spawn_file_reader, METER_SYNC_BYTES, METER_SYNC_INTERVAL};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Request};
use axum::http::{header, HeaderValue, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::Router;
use bytes::Bytes;
use include_dir::{include_dir, Dir};
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The built browser UI, compiled into the binary so a phone can load it with
/// no extra files on disk.
static WEB_UI: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/../dist");

/// Ports tried in order before falling back to an ephemeral one.
const PORT_ATTEMPTS: u16 = 12;
/// Target TCP socket buffer size (2 MiB). Best-effort: the OS clamps this to
/// its own ceiling if lower, which is fine.
const SOCKET_BUF_SIZE: usize = 2 * 1024 * 1024;

pub fn router(state: Arc<AppState>) -> Router {
    let api = Router::new()
        .route("/api/info", get(routes::info))
        .route("/api/web/session", post(routes::web_join))
        .route("/api/web/offer", post(routes::web_offer))
        .route("/api/offer/{session_id}", get(routes::offer_status))
        .route(
            "/api/transfer/{session_id}/{index}/status",
            get(routes::transfer_status),
        )
        .route(
            "/api/transfer/{session_id}/{index}",
            put(routes::transfer_upload).get(routes::transfer_download),
        )
        .route(
            "/api/transfer/{session_id}",
            delete(routes::transfer_cancel),
        )
        .route("/ws", get(ws::upgrade))
        // File bodies are streamed and can be many gigabytes; the per-file
        // ceiling is enforced against the *declared* size in `receive_file`.
        .layer(DefaultBodyLimit::disable());

    Router::new()
        .merge(api)
        .fallback(serve_web_ui)
        .layer(middleware::from_fn(security_headers))
        .layer(middleware::from_fn(lan_guard))
        .with_state(state)
}

/// Reject any request that did not come from a private address.
async fn lan_guard(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    if !crate::net::is_lan_ip(addr.ip()) {
        return (
            StatusCode::FORBIDDEN,
            "ShareLocal only accepts connections from the local network.",
        )
            .into_response();
    }
    next.run(request).await
}

/// Conservative headers for the browser client. The UI is entirely self-hosted,
/// so the policy can forbid every external origin.
async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; img-src 'self' data: blob:; style-src 'self' 'unsafe-inline'; \
             script-src 'self'; connect-src 'self' ws: wss:; frame-ancestors 'none'; \
             base-uri 'none'; form-action 'none'",
        ),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

/// Serve the embedded SPA, falling back to `index.html` for client routes.
async fn serve_web_ui(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };

    // The lookup is against an in-memory tree, so traversal is impossible, but
    // reject the obvious attempts anyway for clarity.
    if path.contains("..") {
        return (StatusCode::BAD_REQUEST, "bad path").into_response();
    }

    let file = WEB_UI
        .get_file(path)
        .or_else(|| WEB_UI.get_file("index.html"));

    match file {
        Some(file) => {
            let mime = mime_guess::from_path(file.path())
                .first_or_octet_stream()
                .to_string();
            let cache = if path == "index.html" {
                "no-cache"
            } else {
                // Vite emits content-hashed asset names.
                "public, max-age=31536000, immutable"
            };
            (
                [
                    (header::CONTENT_TYPE, mime),
                    (header::CACHE_CONTROL, cache.to_string()),
                ],
                file.contents(),
            )
                .into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            "ShareLocal's web interface has not been built. Run `npm run build`.",
        )
            .into_response(),
    }
}

/// Run the server, rebuilding the listener whenever the port or TLS setting
/// changes.
pub async fn run(state: Arc<AppState>) {
    // rustls needs one process-wide crypto provider. Installing it here (and
    // ignoring a second attempt) keeps the server, the WebSocket dialer and
    // reqwest on the same backend.
    let _ = rustls::crypto::ring::default_provider().install_default();

    loop {
        let (requested_port, use_tls) = {
            let s = state.settings.read().await;
            (s.port, s.tls)
        };

        let listener = match bind(requested_port).await {
            Some(l) => l,
            None => {
                state.publish(crate::events::AppEvent::notice(
                    crate::events::NoticeLevel::Error,
                    "port-unavailable",
                    format!(
                        "Could not open port {requested_port}. Try a different port in Settings."
                    ),
                ));
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };

        let actual = listener
            .local_addr()
            .map(|a| a.port())
            .unwrap_or(requested_port);
        state.bound_port.store(actual, Ordering::SeqCst);
        state.server_ready.store(true, Ordering::SeqCst);
        state.publish_network().await;
        state.network_changed.notify_waiters();

        let app = router(state.clone());

        if use_tls {
            serve_tls(state.clone(), listener, app).await;
        } else {
            serve_plain(state.clone(), listener, app).await;
        }

        state.server_ready.store(false, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

/// Raise HTTP/1.1 read buffers and HTTP/2 flow-control windows so Wi-Fi jitter
/// does not stall large transfers against hyper's small defaults.
fn configure_http<A>(server: &mut axum_server::Server<A>) {
    server
        .http_builder()
        .http1()
        .max_buf_size(1024 * 1024)
        .writev(true)
        .http2()
        .initial_stream_window_size(4 * 1024 * 1024)
        .initial_connection_window_size(8 * 1024 * 1024)
        .adaptive_window(true)
        .max_frame_size(64 * 1024)
        .max_send_buf_size(1024 * 1024);
}

async fn serve_plain(state: Arc<AppState>, listener: std::net::TcpListener, app: Router) {
    let handle = axum_server::Handle::new();
    let shutdown_handle = handle.clone();
    let shutdown_state = state.clone();
    let shutdown_task = tokio::spawn(async move {
        shutdown_state.restart_server.notified().await;
        shutdown_handle.graceful_shutdown(Some(Duration::from_secs(2)));
    });

    let mut server = axum_server::from_tcp(listener)
        .acceptor(axum_server::accept::NoDelayAcceptor::new())
        .handle(handle);
    configure_http(&mut server);

    if let Err(err) = server
        .serve(app.into_make_service_with_connect_info::<SocketAddr>())
        .await
    {
        eprintln!("[server] stopped: {err}");
    }
    shutdown_task.abort();
}

async fn serve_tls(state: Arc<AppState>, listener: std::net::TcpListener, app: Router) {
    let material = match tls::ensure_certificate(&state.data_dir) {
        Ok(m) => m,
        Err(err) => {
            state.publish(crate::events::AppEvent::notice(
                crate::events::NoticeLevel::Error,
                "tls-failed",
                format!("Could not create a TLS certificate ({err}); serving without TLS."),
            ));
            serve_plain(state, listener, app).await;
            return;
        }
    };

    let config = match axum_server::tls_rustls::RustlsConfig::from_pem(
        material.cert_pem.into_bytes(),
        material.key_pem.into_bytes(),
    )
    .await
    {
        Ok(c) => c,
        Err(err) => {
            eprintln!("[server] TLS config failed: {err}");
            return;
        }
    };

    let handle = axum_server::Handle::new();
    let shutdown_handle = handle.clone();
    let shutdown_state = state.clone();
    let shutdown_task = tokio::spawn(async move {
        shutdown_state.restart_server.notified().await;
        shutdown_handle.graceful_shutdown(Some(Duration::from_secs(2)));
    });

    let acceptor = axum_server::tls_rustls::RustlsAcceptor::new(config)
        .acceptor(axum_server::accept::NoDelayAcceptor::new());
    let mut server = axum_server::from_tcp(listener)
        .acceptor(acceptor)
        .handle(handle);
    configure_http(&mut server);

    if let Err(err) = server
        .serve(app.into_make_service_with_connect_info::<SocketAddr>())
        .await
    {
        eprintln!("[server] TLS server stopped: {err}");
    }
    shutdown_task.abort();
}

fn bind_socket(port: u16) -> std::io::Result<std::net::TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};

    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    // Match `std::net::TcpListener::bind`: `SO_REUSEADDR` on Unix lets us
    // rebind a port in TIME_WAIT after a restart, while on Windows omitting it
    // avoids silently sharing a port that is already in use.
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    let _ = socket.set_tcp_nodelay(true);
    let _ = socket.set_recv_buffer_size(SOCKET_BUF_SIZE);
    let _ = socket.set_send_buffer_size(SOCKET_BUF_SIZE);
    socket.set_nonblocking(true)?;
    let addr: SocketAddr = ([0, 0, 0, 0], port).into();
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    Ok(socket.into())
}

/// Try the configured port, then a small range after it, then any free port.
async fn bind(preferred: u16) -> Option<std::net::TcpListener> {
    for offset in 0..PORT_ATTEMPTS {
        let port = preferred.saturating_add(offset);
        if let Ok(listener) = bind_socket(port) {
            return Some(listener);
        }
    }
    bind_socket(0).ok()
}

/// Stream a file out to a downloading peer, updating session progress as it
/// goes. Like the upload path, memory stays bounded to a few chunks regardless
/// of file size while disk reads overlap with TCP writes.
#[allow(clippy::too_many_arguments)]
pub fn download_stream(
    file: tokio::fs::File,
    remaining: u64,
    state: Arc<AppState>,
    session_id: String,
    index: usize,
    control: Arc<Control>,
    start_offset: u64,
) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static {
    struct Source {
        rx: tokio::sync::mpsc::Receiver<std::io::Result<Bytes>>,
        remaining: u64,
        state: Arc<AppState>,
        session_id: String,
        index: usize,
        control: Arc<Control>,
        sent: u64,
        pending_bytes: u64,
        first_chunk: bool,
        last_sync: Instant,
        last_publish: Instant,
        /// Guards the completion bookkeeping, which must run exactly once.
        settled: bool,
    }

    async fn flush_meter(src: &mut Source) {
        if src.pending_bytes == 0 {
            return;
        }
        let delta = std::mem::take(&mut src.pending_bytes);
        src.last_sync = Instant::now();
        let mut sessions = src.state.sessions.write().await;
        if let Some(s) = sessions.get_mut(&src.session_id) {
            s.meter.record(delta);
            s.file_index = src.index;
            s.file_bytes_done = src.sent;
        }
    }

    /// Fold the finished file into the session and conclude if it was the last.
    async fn settle(src: &mut Source) {
        if src.settled {
            return;
        }
        src.settled = true;
        let delta = std::mem::take(&mut src.pending_bytes);
        let all_done = {
            let mut sessions = src.state.sessions.write().await;
            match sessions.get_mut(&src.session_id) {
                Some(s) => {
                    if delta > 0 {
                        s.meter.record(delta);
                    }
                    s.complete_current_file(None);
                    s.files_done >= s.files.len()
                }
                None => false,
            }
        };
        if all_done {
            crate::transfer::conclude(
                &src.state,
                &src.session_id,
                crate::model::SessionStatus::Completed,
                None,
            )
            .await;
        } else {
            src.state.publish_session(&src.session_id).await;
        }
    }

    let rx = spawn_file_reader(file, remaining, control.clone());
    let source = Source {
        rx,
        remaining,
        state,
        session_id,
        index,
        control,
        sent: start_offset,
        pending_bytes: 0,
        first_chunk: true,
        last_sync: Instant::now(),
        last_publish: Instant::now(),
        settled: false,
    };

    futures_util::stream::unfold(Some(source), |maybe| async move {
        let mut src = maybe?;
        if src.remaining == 0 {
            settle(&mut src).await;
            return None;
        }
        if !src.control.wait_if_paused().await {
            flush_meter(&mut src).await;
            return Some((Err(std::io::Error::other("transfer cancelled")), None));
        }

        match src.rx.recv().await {
            None => {
                // The file ended earlier than its declared size; still settle
                // so the session does not hang in `Transferring` forever.
                settle(&mut src).await;
                None
            }
            Some(Ok(chunk)) => {
                let n = chunk.len() as u64;
                src.remaining = src.remaining.saturating_sub(n);
                src.sent += n;
                src.pending_bytes += n;

                // Settle on the *last* chunk rather than waiting for another
                // poll: once Content-Length bytes have been handed over, hyper
                // stops polling the body and that poll would never arrive.
                if src.remaining == 0 {
                    settle(&mut src).await;
                } else {
                    let due_publish = src.last_publish.elapsed() >= Duration::from_millis(200);
                    if src.first_chunk
                        || due_publish
                        || src.pending_bytes >= METER_SYNC_BYTES
                        || src.last_sync.elapsed() >= METER_SYNC_INTERVAL
                    {
                        src.first_chunk = false;
                        flush_meter(&mut src).await;
                        if due_publish {
                            src.last_publish = Instant::now();
                            src.state.publish_session(&src.session_id).await;
                        }
                    }
                }

                Some((Ok(chunk), Some(src)))
            }
            Some(Err(err)) => {
                flush_meter(&mut src).await;
                Some((Err(err), None))
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bind_falls_back_when_the_port_is_taken() {
        // Must be the same wildcard address `bind` uses; holding only
        // 127.0.0.1 would not actually conflict with a 0.0.0.0 bind.
        let Ok(taken) = tokio::net::TcpListener::bind(("0.0.0.0", 0)).await else {
            return;
        };
        let port = taken.local_addr().unwrap().port();

        let listener = bind(port).await.expect("a listener is always produced");
        assert_ne!(
            listener.local_addr().unwrap().port(),
            port,
            "a busy port must not be reused"
        );
    }

    #[test]
    fn the_web_ui_is_embedded() {
        assert!(
            WEB_UI.get_file("index.html").is_some(),
            "the browser client must be compiled into the binary"
        );
    }
}
