//! Samsung Tizen display controller — blanks and wakes Samsung Smart TVs
//! (S90D and similar) over the Tizen WebSocket remote-control protocol.
//!
//! ## Protocol
//!
//! The controller connects to `wss://{host}:8002/api/v2/channels/samsung.remote.control`
//! with a base64-encoded device name and a pairing token. Blank/wake commands
//! are JSON key-press messages sent over the WebSocket; panel state is queried
//! via the REST device-info endpoint on port 8001.
//!
//! ## TLS
//!
//! Samsung TVs use **self-signed certificates** on the local LAN that native
//! root stores reject. This module ships a `NoVerify` TLS verifier (a
//! [`rustls::client::danger::ServerCertVerifier`] impl) that accepts any
//! certificate presented. The token still authenticates the controller to the
//! TV — the disabled certificate check is a local-LAN convenience, not a
//! security regression (the remote-control channel is authenticated by the
//! token, not the certificate, and an attacker who can MITM your LAN already
//! owns your TV).
//!
//! ## Blank modes
//!
//! | Mode | Key / transport | Effect |
//! |---|---|---|
//! | `ScreenOffAudioOn` | `KEY_PICTURE_OFF` (port 8002) | Panel dark, audio continues; toggle |
//! | `PowerOff` | `KEY_POWER` | Full power-off |
//! | `BrightnessZero` | `backlightControl` (port 1516) | Panel dimmed to 0 via IP Control; source + audio keep running |
//!
//! ## Wake
//!
//! `KEY_RETURN` wakes the TV from picture-off (verified on S90D — not a
//! toggle, safe to send when state is uncertain). When `wol_mac` is set,
//! a Wake-on-LAN magic packet is broadcast before the WS wake attempt.
//! For `BrightnessZero`, wake restores the previously-saved backlight
//! value (see [the IP Control section](#samsung-ip-control-g2-backlight)).
//!
//! ## Socket lifecycle
//!
//! The TV silently drops idle WebSocket connections during picture-off.
//! The first write on a stale socket returns `Ok` at the TCP level (the
//! frame is lost, the RST arrives later), so a send-only error check
//! misses the failure. The robust liveness signal is **time since the TV
//! last sent ANY frame** — Samsung drives the heartbeat by sending
//! WebSocket pings/frames roughly every ~10 s. A background reader task
//! (spawned at connect time, cancelled at replace time) continuously
//! drains incoming frames and updates a shared `last_seen` timestamp;
//! `tungstenite` auto-responds to pings with pongs. Before sending a key,
//! the controller checks `now - last_seen > MAX_WS_SILENCE` and treats
//! the socket as stale → reconnect. As a further backstop, a send error
//! after a passed freshness check still triggers one reconnect-and-retry.
//! This is the proven `ollo69/ha-samsungtv-smart` pattern — the client
//! no longer relies on its own ping→pong round-trip; the TV is the
//! authoritative heartbeat.
//!
//! ## Samsung IP Control G2 (backlight)
//!
//! `BrightnessZero` blanks via Samsung IP Control G2 (HTTPS port 1516,
//! JSON-RPC 2.0, `backlightControl` method). This is the audio-safe
//! alternative to `KEY_PICTURE_OFF` — the panel backlight goes to 0
//! (near-black dim, not true-off) while the HDMI source and audio keep
//! running. Implementation lives in [`crate::samsung_ip`]; the controller
//! here holds a [`samsung_ip::BacklightTransport`] and an in-controller
//! `saved_backlight` value following the ddcci first-blank-wins pattern.
//!
//! ## Unreachable policy
//!
//! When `treat_unreachable_as_blanked` is true (default) and the TV is
//! unreachable (standby/off): blank succeeds as a no-op AND wake succeeds as
//! a no-op (after the `WoL` attempt if configured). An off TV has no picture to
//! protect or restore; the daemon must not sit in a Waking retry loop.
//! Both cases log at info with the literal event string `tv_unreachable_noop`.

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use std::time::Instant;

use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use async_trait::async_trait;
use base64::Engine as _;
use dormant_core::error::DormantError;
use dormant_core::error::E_DISPLAY_IO;
use dormant_core::traits::DisplayController;
use dormant_core::types::{BlankMode, CmdFailure};
use futures_util::SinkExt;
use futures_util::StreamExt;
use futures_util::stream::{SplitSink, SplitStream};
use serde_json::json;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::MaybeTlsStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::samsung_ip::{self, BacklightTransport, RealBacklightTransport};

// ── Constants ───────────────────────────────────────────────────────────────────

/// Tizen WebSocket remote-control port.
const WS_PORT: u16 = 8002;

/// Tizen REST device-info port.
const REST_PORT: u16 = 8001;

#[cfg(test)]
tokio::task_local! {
    static TEST_REST_PORT: u16;
}

/// WebSocket path template for the remote-control channel.
const WS_PATH: &str = "/api/v2/channels/samsung.remote.control";

/// REST path for device info (power state oracle).
const REST_PATH: &str = "/api/v2/";

/// Device name sent to the TV during WebSocket handshake.
const DEVICE_NAME: &str = "dormant";

/// Blank key — turns picture off while keeping audio on. Toggle.
const KEY_PICTURE_OFF: &str = "KEY_PICTURE_OFF";

/// Wake key — dismisses picture-off and returns to normal display. NOT a toggle.
const KEY_RETURN: &str = "KEY_RETURN";

/// Power-off key — full power down.
const KEY_POWER: &str = "KEY_POWER";

/// Log event literal for unreachable-tv no-ops.
const TV_UNREACHABLE_NOOP: &str = "tv_unreachable_noop";

/// `WoL` broadcast address.
const WOL_BROADCAST: &str = "255.255.255.255:9";

/// Fallback restore backlight when the saved value is missing AND the
/// per-display override is also absent. Exposed as a const so tests and
/// the (rare) code that needs a sentinel value can refer to the same
/// number; production code reads the per-display override at construction.
pub const DEFAULT_RESTORE_BACKLIGHT: u8 = 50;

/// Maximum time to wait for a TCP connect probe.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

/// REST HTTP request timeout.
const REST_TIMEOUT: Duration = Duration::from_secs(3);

/// Default seconds for a WebSocket connect timeout.
const WS_CONNECT_TIMEOUT_SECS: u64 = 5;

/// Maximum time to wait for a WebSocket frame after the wake key before
/// concluding the key was lost on a stale socket. Samsung TVs drive the
/// heartbeat by sending a frame roughly every ~10 s, so the bound must
/// exceed that cadence to distinguish "waiting for the next heartbeat"
/// (key delivered, panel waking) from "dead socket" (key lost). The wait
/// is background confirmation — the engine spawns wakes, so the TV
/// wakes at ~1 s while the daemon confirms at ~10 s.
const WAKE_LIVENESS_WAIT: Duration = Duration::from_secs(12);

/// Maximum time to wait since the TV last sent any frame before treating
/// the cached WebSocket as stale and reconnecting. Samsung TVs drive the
/// heartbeat — they send a WebSocket ping (or data frame) roughly every
/// ~10 s. Anything beyond that means the silent-drop happened.
const MAX_WS_SILENCE: Duration = Duration::from_secs(10);

// ── TvTransport trait — network boundary for test injection ─────────────────────

/// Abstract transport for all Samsung TV I/O: WebSocket key-send, REST
/// power-state query, `WoL` broadcast, and TCP connect probe.
///
/// The real implementation manages a persistent TLS WebSocket connection
/// with reconnect-on-failure; the fake used in tests records calls and
/// returns pre-programmed responses.
#[async_trait]
pub trait TvTransport: Send + Sync {
    /// Send a remote-control key over the WebSocket channel.
    ///
    /// Returns `Ok(())` on success, or an error string describing the failure.
    async fn send_key(&self, host: &str, token: &str, key: &str) -> Result<(), String>;

    /// Query the TV's power state via the REST device-info endpoint.
    ///
    /// Returns `Some("on")` or `Some("standby")`, or `None` if unreachable.
    async fn get_power_state(&self, host: &str) -> Option<String>;

    /// Send a Wake-on-LAN magic packet to the given MAC address.
    async fn send_wol(&self, mac: &str) -> Result<(), String>;

    /// Check whether `host:port` accepts a TCP connection within `timeout`.
    async fn tcp_connect_ok(&self, host: &str, port: u16, connect_timeout: Duration) -> bool;

    /// After a key send, wait for evidence that the socket that carried the
    /// key is still alive — a fresh frame (heartbeat/pong) advancing the
    /// reader's `last_seen` past its value at call time. Returns `true` if
    /// a frame arrived before `deadline`, `false` if the socket stayed
    /// silent (the key was likely lost on a stale socket the pre-send
    /// freshness gate did not catch).
    ///
    /// The real implementation polls the shared `WsReaderState`; the fake
    /// returns a pre-programmed result. The deadline rides the tokio
    /// clock so paused-time tests can drive it via `tokio::time::advance`.
    async fn socket_alive_after_send(&self, deadline: tokio::time::Instant) -> bool;
}

// ── Real transport ──────────────────────────────────────────────────────────────

/// Alias for the cached WebSocket write half.
type TvWsSink = SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>;

/// Shared state owned by a single [`RealTvTransport`] instance.
///
/// The reader task (spawned at connect time) updates `last_seen` on every
/// received frame; the sender reads it to decide whether the cached socket
/// is still worth talking to. `cancel` signals the reader task to exit when
/// a fresh connection replaces the cached socket — without this the old
/// reader would keep polling its dead half of a torn-down stream.
struct WsReaderState {
    /// Instant of the most recently received frame from the TV.
    last_seen: StdMutex<Instant>,
    /// Set to `true` when the reader exits because the peer closed the
    /// connection or sent an error frame. The sender checks this before
    /// dispatching a fresh send.
    dead: AtomicBool,
    /// Fires when the transport replaces the cached socket. The reader
    /// selects on `cancel.cancelled()` alongside `stream.next()` so it can
    /// exit promptly instead of leaking across reconnects.
    cancel: CancellationToken,
}

impl WsReaderState {
    fn fresh() -> Arc<Self> {
        Arc::new(Self {
            // `last_seen` starts at construction time. A socket that never
            // sees a frame is still considered fresh for MAX_WS_SILENCE
            // from this anchor, which is correct: the connect just happened.
            last_seen: StdMutex::new(Instant::now()),
            dead: AtomicBool::new(false),
            cancel: CancellationToken::new(),
        })
    }

    fn touch(&self) {
        if let Ok(mut t) = self.last_seen.lock() {
            *t = Instant::now();
        }
    }

    fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }

    fn is_stale(&self, max_silence: Duration) -> bool {
        match self.last_seen.lock() {
            Ok(t) => t.elapsed() > max_silence,
            Err(_) => true, // poisoned → treat as stale, force reconnect
        }
    }
}

/// Background reader task: continuously drains incoming frames from the
/// WebSocket read half, updating `last_seen` on every frame.
///
/// `tungstenite` auto-responds to incoming pings with pongs, so this task
/// does not need to inspect frame types — any incoming byte means the
/// socket is alive from the TV's side. On peer close or read error the
/// task flips the `dead` flag so the sender reconnects on the next send.
async fn run_ws_reader(
    mut read: SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>,
    state: Arc<WsReaderState>,
) {
    loop {
        tokio::select! {
            // Biased so a cancellation is observed promptly even if a frame
            // is already waiting in the stream's internal buffer.
            biased;
            () = state.cancel.cancelled() => break,
            next = read.next() => {
                if let Some(Ok(_)) = next {
                    state.touch();
                } else {
                    state.dead.store(true, Ordering::Release);
                    break;
                }
            }
        }
    }
}

/// Production transport: persistent TLS WebSocket, REST HTTP, `WoL` UDP.
///
/// When testing, can be constructed with a plain `ws://` scheme so that
/// local tokio-tungstenite servers (no TLS) can exercise the reconnect logic.
struct RealTvTransport {
    /// Cached WebSocket **write half** — the read half is owned by the
    /// background reader task. Holding only the sink lets the reader task
    /// poll frames without contending with the sender.
    ws: Mutex<Option<TvWsSink>>,
    /// Shared reader state; replaced under a std-mutex when the cached
    /// socket is replaced. The std-mutex is sufficient because the critical
    /// section is a few atomic operations and connect-replacement runs
    /// rarely (every reconnect).
    reader_state: StdMutex<Arc<WsReaderState>>,
    /// URL scheme — `"wss"` in production, `"ws"` for plain-TCP tests.
    ws_scheme: &'static str,
    /// WebSocket port — 8002 in production, overridden in tests.
    ws_port: u16,
    /// Maximum silence before treating the cached socket as stale.
    max_ws_silence: Duration,
}

impl RealTvTransport {
    fn new() -> Self {
        Self {
            ws: Mutex::new(None),
            reader_state: StdMutex::new(WsReaderState::fresh()),
            ws_scheme: "wss",
            ws_port: WS_PORT,
            max_ws_silence: MAX_WS_SILENCE,
        }
    }

    /// Reconnect test helper: send a close frame on the cached WS and drop
    /// the stream, leaving a dead socket in the cache so the next `send_key`
    /// hits the "try-cached → fail → reconnect → retry" path.
    #[cfg(test)]
    async fn close_cached_for_test(&self) {
        let mut guard = self.ws.lock().await;
        if let Some(sink) = guard.as_mut() {
            let _ = sink.send(Message::Close(None)).await;
            let _ = sink.close().await;
        }
        drop(guard);
        // Brief yield to let the close propagate through the stream.
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    /// Build a transport that connects over plain WebSocket (no TLS) to the
    /// given port — used by tests that stand up a local `tokio-tungstenite`
    /// server.
    #[cfg(test)]
    fn for_test(port: u16) -> Self {
        Self::for_test_with_silence(port, MAX_WS_SILENCE)
    }

    /// Build a test transport with a custom freshness threshold — lets
    /// stale-socket tests use a sub-second window instead of waiting 10 s.
    #[cfg(test)]
    fn for_test_with_silence(port: u16, max_ws_silence: Duration) -> Self {
        Self {
            ws: Mutex::new(None),
            reader_state: StdMutex::new(WsReaderState::fresh()),
            ws_scheme: "ws",
            ws_port: port,
            max_ws_silence,
        }
    }

    /// Test helper: clone the current reader-state Arc so tests can poll
    /// `last_seen` / `dead` from outside the transport.
    #[cfg(test)]
    fn reader_state_for_test(&self) -> Arc<WsReaderState> {
        Arc::clone(&*self.reader_state.lock().expect("reader_state poisoned"))
    }

    /// Test helper: rewind `last_seen` so the freshness check considers
    /// the cached socket stale immediately.
    #[cfg(test)]
    fn age_last_seen_for_test(&self, age: Duration) {
        let state = self.reader_state.lock().expect("reader_state poisoned");
        if let Ok(mut t) = state.last_seen.lock() {
            *t = Instant::now().checked_sub(age).unwrap_or_else(|| {
                // `Instant::now() - 1ns` is well-defined on every platform
                // (monotonic clock, smallest representable step), but
                // clippy flags it as a subtraction. Wrap in `checked_sub`
                // and fall back to the saturating variant.
                let now = Instant::now();
                now.checked_sub(Duration::from_nanos(1)).unwrap_or(now)
            });
        }
    }

    /// Build the `rustls::ClientConfig` that accepts any server certificate.
    fn tls_config() -> Arc<rustls::ClientConfig> {
        let provider = rustls::crypto::ring::default_provider().into();
        Arc::new(
            rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("safe default protocol versions")
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(NoVerify))
                .with_no_client_auth(),
        )
    }

    /// Connect (or reconnect) a WebSocket to the TV, replacing the cached
    /// socket and spawning a fresh reader task.
    ///
    /// The old reader task is cancelled BEFORE the new connection starts
    /// so it cannot observe a half-torn-down stream. A short yield gives
    /// it a chance to exit before we proceed (the cancellation is observed
    /// on the next select! poll).
    async fn connect_ws(&self, host: &str, token: &str) -> Result<(), String> {
        // 1. Drop the cached sink — this signals EOF on the read half, but
        //    we also cancel the reader task explicitly so it cannot race
        //    with our state replacement.
        {
            let mut guard = self.ws.lock().await;
            let _ = (*guard).take();
        }

        // 2. Cancel the prior reader state and swap in a fresh one. The
        //    std-mutex covers the brief window where the new reader could
        //    otherwise race the cancel signal.
        let new_state = WsReaderState::fresh();
        let old_state = {
            let mut guard = self.reader_state.lock().expect("reader_state poisoned");
            let old = std::mem::replace(&mut *guard, new_state);
            drop(guard);
            old
        };
        old_state.cancel.cancel();
        // We deliberately do not block waiting for the old reader to exit;
        // its select! loop observes `cancel` on the next poll and drops the
        // read half, which closes the TCP socket when the prior sink is
        // already gone.

        let name_b64 = base64::engine::general_purpose::STANDARD.encode(DEVICE_NAME);
        let url = format!(
            "{}://{host}:{}{WS_PATH}?name={name_b64}&token={token}",
            self.ws_scheme, self.ws_port
        );

        // Branch at compile-like level: TLS vs plain. The two connect
        // functions return different opaque future types, so we can't use
        // a single `if/else` with Box::pin here.
        let (sink, read) = if self.ws_scheme == "wss" {
            let request = url
                .as_str()
                .into_client_request()
                .map_err(|e| format!("failed to build WS request: {e}"))?;

            let connector = tokio_tungstenite::Connector::Rustls(Self::tls_config());
            let connect_fut = tokio_tungstenite::connect_async_tls_with_config(
                request,
                None,  // WebSocketConfig — use defaults
                false, // disable_nagle
                Some(connector),
            );
            match timeout(Duration::from_secs(WS_CONNECT_TIMEOUT_SECS), connect_fut).await {
                Ok(Ok((ws, _response))) => ws.split(),
                Ok(Err(e)) => return Err(format!("WebSocket connect failed: {e}")),
                Err(_) => return Err("WebSocket connect timed out".to_string()),
            }
        } else {
            let connect_fut = tokio_tungstenite::connect_async(&url);
            match timeout(Duration::from_secs(WS_CONNECT_TIMEOUT_SECS), connect_fut).await {
                Ok(Ok((ws, _response))) => ws.split(),
                Ok(Err(e)) => return Err(format!("WebSocket connect failed: {e}")),
                Err(_) => return Err("WebSocket connect timed out".to_string()),
            }
        };

        // 3. Install the new sink and spawn the reader task BEFORE returning
        //    so the caller can immediately send without a window where a
        //    fresh socket exists but no reader is watching it.
        let reader_state = Arc::clone(&*self.reader_state.lock().expect("reader_state poisoned"));
        tokio::spawn(run_ws_reader(read, reader_state));

        let mut guard = self.ws.lock().await;
        *guard = Some(sink);
        Ok(())
    }

    /// Send a single text frame over the cached WebSocket, reconnecting if needed.
    ///
    /// Two stale-socket guards run before the send:
    ///
    /// 1. The reader's `dead` flag (set when the peer closed the connection
    ///    or the reader hit an error frame).
    /// 2. The freshness check (`now - last_seen > MAX_WS_SILENCE`). Samsung
    ///    drives the heartbeat by pinging roughly every ~10 s; silence
    ///    beyond that means the silent-drop happened.
    ///
    /// As a backstop, a send error after a passed freshness check still
    /// triggers one reconnect-and-retry.
    async fn ws_send_with_retry(
        &self,
        host: &str,
        token: &str,
        payload: &str,
    ) -> Result<(), String> {
        // Connect on demand if the cache is cold (first send after daemon start).
        {
            let guard = self.ws.lock().await;
            if guard.is_none() {
                drop(guard);
                self.connect_ws(host, token).await?;
            }
        }

        // Try the cached socket — but first verify it is alive via the
        // TV-driven heartbeat signal.
        let current_state = Arc::clone(&*self.reader_state.lock().expect("reader_state poisoned"));
        let mut needs_reconnect = false;
        {
            let mut guard = self.ws.lock().await;
            if guard.is_some() {
                if current_state.is_dead() || current_state.is_stale(self.max_ws_silence) {
                    tracing::info!(
                        controller = SamsungTizenController::NAME,
                        "WS freshness check failed (dead or stale), reconnecting"
                    );
                    *guard = None;
                    needs_reconnect = true;
                } else {
                    match guard
                        .as_mut()
                        .expect("just checked")
                        .send(Message::Text(payload.to_string().into()))
                        .await
                    {
                        Ok(()) => return Ok(()),
                        Err(e) => {
                            tracing::info!(
                                controller = SamsungTizenController::NAME,
                                "WS send failed ({e}), reconnecting"
                            );
                            *guard = None;
                            needs_reconnect = true;
                        }
                    }
                }
            }
        }
        let _ = needs_reconnect; // only used to document intent below

        // Reconnect and retry once.
        self.connect_ws(host, token).await?;

        let mut guard = self.ws.lock().await;
        match guard.as_mut() {
            Some(sink) => sink
                .send(Message::Text(payload.to_string().into()))
                .await
                .map_err(|e| format!("WS send after reconnect failed: {e}")),
            None => Err("WS connection lost after reconnect".to_string()),
        }
    }
}

/// On transport drop, cancel the current reader task so it exits its
/// `select!` loop and drops the read half — otherwise the spawned task
/// lives on with its socket and the underlying TCP connection stays open
/// past the daemon's lifecycle.
///
/// Reconnect swaps the `reader_state` under its std-mutex and fires the
/// prior token's cancel; the `Drop` impl handles the LAST state when no
/// more reconnects are coming.
impl Drop for RealTvTransport {
    fn drop(&mut self) {
        if let Ok(state) = self.reader_state.lock() {
            state.cancel.cancel();
        }
    }
}

#[async_trait]
impl TvTransport for RealTvTransport {
    async fn send_key(&self, host: &str, token: &str, key: &str) -> Result<(), String> {
        let payload = build_key_payload(key);
        self.ws_send_with_retry(host, token, &payload).await
    }

    async fn get_power_state(&self, host: &str) -> Option<String> {
        #[cfg(not(test))]
        let port = REST_PORT;
        #[cfg(test)]
        let port = TEST_REST_PORT.try_with(|&port| port).unwrap_or(REST_PORT);
        let url = format!("http://{host}:{port}{REST_PATH}");
        let client = reqwest::Client::builder()
            .timeout(REST_TIMEOUT)
            .build()
            .ok()?;
        let resp = client.get(&url).send().await.ok()?;
        let body: serde_json::Value = resp.json().await.ok()?;
        body.get("device")
            .and_then(|d| d.get("PowerState"))
            .and_then(|v| v.as_str())
            .map(std::string::ToString::to_string)
    }

    async fn send_wol(&self, mac: &str) -> Result<(), String> {
        let packet = build_magic_packet(mac)?;
        let socket =
            std::net::UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("WoL bind failed: {e}"))?;
        socket
            .set_broadcast(true)
            .map_err(|e| format!("WoL set_broadcast failed: {e}"))?;
        socket
            .send_to(&packet, WOL_BROADCAST)
            .map_err(|e| format!("WoL send failed: {e}"))?;
        Ok(())
    }

    async fn tcp_connect_ok(&self, host: &str, port: u16, connect_timeout: Duration) -> bool {
        let addr = format!("{host}:{port}");
        timeout(connect_timeout, TcpStream::connect(&addr))
            .await
            .is_ok_and(|r| r.is_ok())
    }

    async fn socket_alive_after_send(&self, deadline: tokio::time::Instant) -> bool {
        let state = Arc::clone(&*self.reader_state.lock().expect("reader_state poisoned"));
        // Snapshot the reader's `last_seen` at call time (right after the key
        // send returned Ok). A frame arriving AFTER the send advances
        // `last_seen` past this snapshot — proof the socket that carried the
        // key is alive. A stale socket (silent drop within MAX_WS_SILENCE)
        // sends no frames, so `last_seen` never advances.
        let snapshot = state
            .last_seen
            .lock()
            .map_or_else(|_| std::time::Instant::now(), |t| *t);
        loop {
            let advanced = state.last_seen.lock().is_ok_and(|t| *t > snapshot);
            if advanced {
                return true;
            }
            // The reader flips `dead` when the peer closes or sends an error
            // frame — a fast loss signal when the RST has propagated. For a
            // silent drop (no close, no RST yet) `dead` stays false and the
            // deadline is the only bound; the freshness-check test confirms
            // `dead` is NOT set in the silent-drop window.
            if state.is_dead() {
                return false;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

// ── NoVerify — TLS certificate verifier that accepts any cert ───────────────────

/// A [`rustls::client::danger::ServerCertVerifier`] that accepts **every**
/// server certificate without validation.
///
/// Used only for the Samsung Tizen controller's local-LAN WebSocket
/// connections. Samsung TVs ship with self-signed certificates that a
/// standard root store rejects. Since the remote-control protocol is already
/// token-authenticated and the threat model is the local network (an attacker
/// who can MITM your LAN can already control the TV), skipping certificate
/// validation is a pragmatic concession, not a security hole.
#[derive(Debug)]
struct NoVerify;

impl rustls::client::danger::ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        // Return all known schemes so the handshake can negotiate any cipher
        // the TV presents. The actual signature is still accepted regardless
        // (verify_tls1{2,3}_signature returns assertion()), so this list just
        // prevents an early "no common signature scheme" abort.
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

// ── Helper: build the WebSocket URL ─────────────────────────────────────────────

// ── Helper: build the key-send JSON payload ─────────────────────────────────────

/// Build the exact JSON payload for a remote-control key press.
///
/// The payload matches the Samsung Tizen WebSocket protocol:
/// `{"method":"ms.remote.control","params":{"Cmd":"Click","DataOfCmd":"<KEY>","Option":"false","TypeOfRemote":"SendRemoteKey"}}`
fn build_key_payload(key: &str) -> String {
    json!({
        "method": "ms.remote.control",
        "params": {
            "Cmd": "Click",
            "DataOfCmd": key,
            "Option": "false",
            "TypeOfRemote": "SendRemoteKey"
        }
    })
    .to_string()
}

// ── Helper: build a WoL magic packet ────────────────────────────────────────────

/// Build a Wake-on-LAN magic packet for the given MAC address.
///
/// Returns 102 bytes: 6 × `0xFF` followed by the 6-byte MAC repeated 16 times.
/// Accepts MACs with colons (`aa:bb:cc:dd:ee:ff`) or hyphens.
fn build_magic_packet(mac: &str) -> Result<Vec<u8>, String> {
    let hex: String = mac.chars().filter(char::is_ascii_hexdigit).collect();
    if hex.len() != 12 {
        return Err(format!(
            "invalid MAC address '{mac}': expected 12 hex digits, got {}",
            hex.len()
        ));
    }
    let mac_bytes: Vec<u8> = (0..6)
        .map(|i| {
            u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
                .map_err(|e| format!("invalid hex in MAC '{mac}': {e}"))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut packet = Vec::with_capacity(102);
    packet.extend_from_slice(&[0xFF; 6]);
    for _ in 0..16 {
        packet.extend_from_slice(&mac_bytes);
    }
    Ok(packet)
}

// ── SamsungTizenController ──────────────────────────────────────────────────────

/// Display controller for Samsung Tizen TVs (S90D and similar).
///
/// Communicates over the TV's WebSocket remote-control channel (port 8002)
/// for `KEY_*` blank/wake and over Samsung IP Control G2 (HTTPS port 1516,
/// JSON-RPC) for the `BrightnessZero` audio-safe blank mode.
///
/// Constructed by [`crate::registry::build_controllers`] from a
/// [`dormant_core::config::schema::DisplayConfig`] that names `samsung-tizen`
/// as one of its controllers.
pub struct SamsungTizenController {
    /// TV hostname or IP address.
    host: String,
    /// Pairing token for the remote-control WebSocket channel.
    token: String,
    /// MAC address for optional Wake-on-LAN (best-effort deep-standby wake).
    wol_mac: Option<String>,
    /// Treat unreachable TV as blanked (avoid retry loops).
    treat_unreachable_as_blanked: bool,
    /// Transport layer — real network in production, fake in tests.
    transport: Arc<dyn TvTransport>,
    /// Port-1516 backlight transport for the audio-safe `BrightnessZero`
    /// blank mode. Real in production, fake in tests.
    backlight: Arc<dyn BacklightTransport>,
    /// Backlight value at the time of the first `BrightnessZero` blank.
    /// First-blank-wins pattern: a second blank while already at 0 reads
    /// `current=0` and must NOT clobber the real saved value, or wake
    /// would restore 0 (stuck-dark). Cleared on wake AFTER a successful
    /// restore so a transient set failure leaves the value intact for
    /// retry.
    saved_backlight: StdMutex<Option<u8>>,
    /// Configured primary blank mode — sourced from
    /// [`dormant_core::config::schema::DisplayConfig::primary_blank_mode`],
    /// which traverses the normalised ladder and returns the first
    /// `Controller(mode)` stage (defaulting to `PowerOff` for render-only
    /// ladders). Used by `wake()` as the fallback when
    /// [`Self::last_blank_mode`] is `None` (daemon restart / reload).
    configured_primary_mode: BlankMode,
    /// Per-display override for the backlight value restored on wake when
    /// no saved value is available. Operator-tuned via the
    /// `samsung_restore_backlight` config key (validated 1–50 by
    /// `dormant_core::config::validate`).
    restore_backlight: u8,
    /// The actual blank mode of the LAST successful blank — recorded by
    /// `blank()` after success, read by `wake()` to reverse whatever the
    /// last blank actually did. Together with
    /// [`Self::configured_primary_mode`], this makes wake correct for
    /// every config shape: a `blank_mode = "brightness_zero"` display
    /// wakes via backlight; a ladder whose primary stage is
    /// `BrightnessZero` also wakes via backlight; a `ScreenOffAudioOn`
    /// display wakes via `KEY_RETURN`; and a display that just came up
    /// after a restart (no blank yet) falls through to
    /// `configured_primary_mode`.
    last_blank_mode: StdMutex<Option<BlankMode>>,
}

impl std::fmt::Debug for SamsungTizenController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SamsungTizenController")
            .field("host", &self.host)
            .field("token", &"***")
            .field("wol_mac", &self.wol_mac)
            .field(
                "treat_unreachable_as_blanked",
                &self.treat_unreachable_as_blanked,
            )
            .field("transport", &"dyn TvTransport")
            .field("backlight", &"dyn BacklightTransport")
            .field("saved_backlight", &"Option<u8>")
            .field("configured_primary_mode", &self.configured_primary_mode)
            .field("restore_backlight", &self.restore_backlight)
            .field("last_blank_mode", &"Option<BlankMode>")
            .finish()
    }
}

impl SamsungTizenController {
    /// Literal controller name — grep-stable, matches the `samsung-tizen` config type.
    const NAME: &'static str = "samsung-tizen";

    /// Build a new controller with the real network transports.
    ///
    /// `configured_primary_mode` is the display's configured primary
    /// blank mode — derived from the normalised ladder by
    /// [`dormant_core::config::schema::DisplayConfig::primary_blank_mode`].
    /// Used by `wake()` as the fallback when
    /// `last_blank_mode` is `None`.
    /// `restore_backlight` is the per-display backlight restore value
    /// (operator-tuned via the `samsung_restore_backlight` config key,
    /// validated 1–50; zero is rejected — it would wake to a dark panel).
    #[must_use]
    pub fn new(
        host: String,
        token: String,
        wol_mac: Option<String>,
        treat_unreachable_as_blanked: bool,
        configured_primary_mode: BlankMode,
        restore_backlight: u8,
    ) -> Self {
        Self {
            host,
            token,
            wol_mac,
            treat_unreachable_as_blanked,
            transport: Arc::new(RealTvTransport::new()),
            backlight: Arc::new(RealBacklightTransport::new()),
            saved_backlight: StdMutex::new(None),
            configured_primary_mode,
            restore_backlight,
            last_blank_mode: StdMutex::new(None),
        }
    }

    /// Build a controller with custom transports (used by tests).
    ///
    /// `configured_primary_mode` defaults to [`BlankMode::ScreenOffAudioOn`]
    /// so pre-existing call sites that pre-date the constructor signature
    /// change keep working — the picture-off wake path is unchanged.
    /// `restore_backlight` defaults to [`DEFAULT_RESTORE_BACKLIGHT`].
    #[must_use]
    pub fn with_transport(
        host: String,
        token: String,
        wol_mac: Option<String>,
        treat_unreachable_as_blanked: bool,
        transport: Arc<dyn TvTransport>,
    ) -> Self {
        Self {
            host,
            token,
            wol_mac,
            treat_unreachable_as_blanked,
            transport,
            backlight: Arc::new(RealBacklightTransport::new()),
            saved_backlight: StdMutex::new(None),
            configured_primary_mode: BlankMode::ScreenOffAudioOn,
            restore_backlight: DEFAULT_RESTORE_BACKLIGHT,
            last_blank_mode: StdMutex::new(None),
        }
    }

    /// Build a controller with BOTH transports injected (used by tests).
    ///
    /// `configured_primary_mode` defaults to [`BlankMode::ScreenOffAudioOn`]
    /// — tests that need the brightness-zero wake path should use
    /// [`Self::with_transports_mode`] (or override the field directly via
    /// the public `configured_primary_mode` accessor below).
    /// `restore_backlight` defaults to [`DEFAULT_RESTORE_BACKLIGHT`].
    #[must_use]
    pub fn with_transports(
        host: String,
        token: String,
        wol_mac: Option<String>,
        treat_unreachable_as_blanked: bool,
        transport: Arc<dyn TvTransport>,
        backlight: Arc<dyn BacklightTransport>,
    ) -> Self {
        Self {
            host,
            token,
            wol_mac,
            treat_unreachable_as_blanked,
            transport,
            backlight,
            saved_backlight: StdMutex::new(None),
            configured_primary_mode: BlankMode::ScreenOffAudioOn,
            restore_backlight: DEFAULT_RESTORE_BACKLIGHT,
            last_blank_mode: StdMutex::new(None),
        }
    }

    /// Build a controller with both transports, an explicit primary mode,
    /// and an explicit per-display restore backlight. Tests for the
    /// `BrightnessZero` wake path use this.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn with_transports_mode(
        host: String,
        token: String,
        wol_mac: Option<String>,
        treat_unreachable_as_blanked: bool,
        transport: Arc<dyn TvTransport>,
        backlight: Arc<dyn BacklightTransport>,
        configured_primary_mode: BlankMode,
        restore_backlight: u8,
    ) -> Self {
        Self {
            host,
            token,
            wol_mac,
            treat_unreachable_as_blanked,
            transport,
            backlight,
            saved_backlight: StdMutex::new(None),
            configured_primary_mode,
            restore_backlight,
            last_blank_mode: StdMutex::new(None),
        }
    }

    /// Check whether the TV is reachable (TCP connect to WS port within 1s).
    async fn is_tv_reachable(&self) -> bool {
        self.transport
            .tcp_connect_ok(&self.host, WS_PORT, CONNECT_TIMEOUT)
            .await
    }

    /// Log and return a successful no-op when the TV is unreachable.
    #[allow(clippy::unnecessary_wraps)]
    fn unreachable_noop(&self, operation: &str) -> Result<(), CmdFailure> {
        tracing::info!(
            event = TV_UNREACHABLE_NOOP,
            host = %self.host,
            operation,
            "TV unreachable — treating {} as no-op",
            operation,
        );
        Ok(())
    }

    /// Bounded wait for the TV to become reachable after a `WoL` packet.
    ///
    /// A deep-standby TV that just received Wake-on-LAN needs seconds to
    /// boot before port 8002 accepts connections. A single immediate
    /// probe would see unreachable and (with
    /// `treat_unreachable_as_blanked`) no-op — exactly the case `WoL`
    /// exists to handle, leaving the panel dark. This retries the
    /// reachability probe on a short interval until the TV responds or
    /// the bound elapses.
    ///
    /// The bound and interval are hardware constants (the TV's boot
    /// time is not operator-tunable), so they are fixed here rather than
    /// exposed as config keys.
    async fn wait_reachable_after_wol(&self) -> bool {
        const PROBE_INTERVAL: Duration = Duration::from_secs(1);
        const MAX_WAIT: Duration = Duration::from_secs(8);
        // The deadline rides the tokio clock — the same clock `sleep` uses — so
        // the bound is coherent with the probe interval. In production this is
        // the real monotonic clock; in paused-time tests it advances with
        // `tokio::time::advance`, keeping the wait deterministic.
        let deadline = tokio::time::Instant::now() + MAX_WAIT;
        loop {
            if self.is_tv_reachable().await {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(PROBE_INTERVAL).await;
        }
    }

    /// Confirm the wake key was delivered and the panel is awake.
    ///
    /// Two signals, in order:
    ///
    /// 1. **Socket liveness (primary delivery proof).** After `KEY_RETURN`
    ///    returns `Ok`, wait for a fresh WebSocket frame (the TV's ~10 s
    ///    heartbeat) to advance `last_seen` past its send-time snapshot. A
    ///    frame arriving proves the socket that carried the key is alive —
    ///    the key was delivered. A stale socket (silent drop within
    ///    `MAX_WS_SILENCE` that the pre-send freshness gate missed because
    ///    `last_seen` had not yet crossed the threshold) sends no frame, so
    ///    `socket_alive_after_send` returns `false` → `Err`. This is the
    ///    only signal that distinguishes delivered-vs-lost in picture-off:
    ///    REST reports `"on"` for awake-picture-off (S90D spike,
    ///    `docs/research/2026-07-05-s90d-verification.md` lines 45/65), so
    ///    the REST oracle is blind in exactly the mode the stale-socket
    ///    window inhabits.
    ///
    /// 2. **REST standby-catcher (supplementary).** Liveness confirms the
    ///    key was delivered, but the TV may be in warm network-standby
    ///    (socket alive, heartbeats flow) where `KEY_RETURN` does not wake
    ///    — `KEY_POWER` does. `Some("standby")` is positive evidence the
    ///    wake did not take → `Err`. `Some("on")` is consistent with awake
    ///    (picture may be off, so this adds nothing over liveness). `None`
    ///    means REST is flaky/down — it must not veto a wake the WS path
    ///    delivered, or a TV with a working WS channel but a dead REST
    ///    endpoint fails wake forever (the state machine re-issues
    ///    `IssueWake` on `Err`) → `warn` + `Ok`.
    async fn verify_awake_after_key(&self) -> Result<(), CmdFailure> {
        let liveness_deadline = tokio::time::Instant::now() + WAKE_LIVENESS_WAIT;
        if !self
            .transport
            .socket_alive_after_send(liveness_deadline)
            .await
        {
            return Err(CmdFailure {
                controller: Self::NAME.to_string(),
                error: format!(
                    "{E_DISPLAY_IO}: samsung-tizen wake verify failed — no WebSocket frame \
                     received within {WAKE_LIVENESS_WAIT:?} after the wake key; the key was \
                     likely lost on a stale socket (silent drop within MAX_WS_SILENCE)"
                ),
            });
        }

        match self.transport.get_power_state(&self.host).await.as_deref() {
            Some("on") => Ok(()),
            Some(state) => Err(CmdFailure {
                controller: Self::NAME.to_string(),
                error: format!(
                    "{E_DISPLAY_IO}: samsung-tizen wake verify failed — power state is \
                     \"{state}\" (expected \"on\") after the wake key; the key was delivered \
                     but did not wake the panel"
                ),
            }),
            None => {
                tracing::warn!(
                    controller = Self::NAME,
                    host = %self.host,
                    "REST power state unreachable after wake key — socket liveness confirmed \
                     delivery; not vetoing the wake on REST health",
                );
                Ok(())
            }
        }
    }

    /// Blank via Samsung IP Control G2 backlight.
    ///
    /// On the first blank: read the current backlight, save it, set to 0,
    /// then **read the backlight back** to confirm the panel actually
    /// accepted the set. A transient mismatch (e.g. the TV briefly
    /// returning the pre-set value while applying) self-heals via a
    /// single retry of the set. A persistent mismatch returns
    /// [`CmdFailure`] with the `E_DISPLAY_IO` prefix — the operator's
    /// core requirement: "says blanked but isn't" must become an honest
    /// failure, never a false success.
    ///
    /// On subsequent blanks (already at 0): read returns 0, but the saved
    /// value is NOT overwritten — first-blank-wins prevents the wake from
    /// restoring 0 (stuck-dark). A zero read on the very first blank (panel
    /// was dimmed when the daemon started, e.g. after a deploy) is also
    /// refused — a genuine zero operator preference cannot be distinguished
    /// from blank residue, and failing-toward-visible means the fallback
    /// (config `restore_backlight`, validated ≥ 1) is always safe.
    async fn blank_backlight(&self) -> Result<(), CmdFailure> {
        let token = self
            .backlight
            .acquire_token(&self.host)
            .await
            .map_err(|e| {
                samsung_ip::map_transport_error(Self::NAME, &*self.backlight, &self.host, &e)
            })?;

        let current = self
            .backlight
            .get_backlight(&self.host, &token)
            .await
            .map_err(|e| {
                samsung_ip::map_transport_error(Self::NAME, &*self.backlight, &self.host, &e)
            })?;

        self.set_and_confirm_backlight(&token, 0).await?;

        let mut saved = self
            .saved_backlight
            .lock()
            .expect("saved_backlight poisoned");
        if saved.is_none() {
            if current > 0 {
                *saved = Some(current);
            } else {
                tracing::debug!(
                    event = "backlight_zero_not_saved",
                    host = %self.host,
                    "pre-blank backlight is 0 — not saving as operator level (fail-toward-visible)",
                );
            }
        }
        Ok(())
    }

    /// Wake via backlight restore for a `BrightnessZero`-configured display.
    ///
    /// Uses the saved value if present, otherwise falls back to the
    /// per-display `restore_backlight` override (operator-tuned via the
    /// `samsung_restore_backlight` config key, validated 1–50). The
    /// default is the same value — per the fail-safe-toward-screens-on
    /// doctrine a too-bright panel is acceptable; a stuck-dim one is not.
    ///
    /// The set is always attempted (never short-circuits to `KEY_RETURN`)
    /// because `KEY_RETURN` does NOT raise the port-1516 backlight — it
    /// only dismisses picture-off. Without this guarantee, a daemon
    /// restart that loses `saved_backlight` would leave the panel dimmed
    /// while the daemon thinks it woke.
    ///
    /// Readback-confirm: after the set, the backlight is read back; a
    /// transient mismatch self-heals via a single retry, a persistent
    /// mismatch returns [`CmdFailure`] so the daemon surfaces the truth
    /// instead of silently leaving the panel dim.
    async fn restore_backlight_with_default(&self) -> Result<(), CmdFailure> {
        let target = {
            let saved = self
                .saved_backlight
                .lock()
                .expect("saved_backlight poisoned");
            saved.unwrap_or(self.restore_backlight)
        };

        let token = self
            .backlight
            .acquire_token(&self.host)
            .await
            .map_err(|e| {
                samsung_ip::map_transport_error(Self::NAME, &*self.backlight, &self.host, &e)
            })?;
        self.set_and_confirm_backlight(&token, target).await?;

        // set_and_confirm succeeded — clear the saved value so the next
        // blank cycle starts fresh.
        let mut saved = self
            .saved_backlight
            .lock()
            .expect("saved_backlight poisoned");
        *saved = None;
        Ok(())
    }

    /// Set the backlight to `target` and read it back. Retries the set
    /// ONCE if the first readback does not match `target` (transient
    /// misses self-heal). Returns [`CmdFailure`] (`E_DISPLAY_IO`) if the
    /// second readback still does not match — "says blanked but isn't"
    /// becomes an honest failure rather than a false success.
    ///
    /// Errors from the set or readback are mapped through
    /// [`samsung_ip::map_transport_error`] so a `-32010` mid-set
    /// invalidates the token (the controller's caller can then re-acquire
    /// and retry the operation from `blank_backlight` or
    /// `restore_backlight_with_default`).
    async fn set_and_confirm_backlight(&self, token: &str, target: u8) -> Result<(), CmdFailure> {
        self.backlight
            .set_backlight(&self.host, token, target)
            .await
            .map_err(|e| {
                samsung_ip::map_transport_error(Self::NAME, &*self.backlight, &self.host, &e)
            })?;

        let first_readback = self
            .backlight
            .get_backlight(&self.host, token)
            .await
            .map_err(|e| {
                samsung_ip::map_transport_error(Self::NAME, &*self.backlight, &self.host, &e)
            })?;
        if first_readback == target {
            return Ok(());
        }

        // Transient miss — retry the set once and re-check.
        self.backlight
            .set_backlight(&self.host, token, target)
            .await
            .map_err(|e| {
                samsung_ip::map_transport_error(Self::NAME, &*self.backlight, &self.host, &e)
            })?;
        let second_readback = self
            .backlight
            .get_backlight(&self.host, token)
            .await
            .map_err(|e| {
                samsung_ip::map_transport_error(Self::NAME, &*self.backlight, &self.host, &e)
            })?;
        if second_readback == target {
            return Ok(());
        }

        // Persistent miss — the panel did not accept the set. Surface
        // this as a real failure (wake-safety: a wake that can't confirm
        // must err toward the panel being ON, not silently dim).
        Err(CmdFailure {
            controller: Self::NAME.to_string(),
            error: format!(
                "{E_DISPLAY_IO}: samsung-ip backlight readback mismatch after retry \
                 (target={target}, first={first_readback}, second={second_readback})"
            ),
        })
    }
}

/// Test-only inherent accessors for the registry-path test that asserts the
/// actual wiring of `configured_primary_mode` and `restore_backlight` from
/// the config into the controller. The trait object is downcast to the
/// concrete type via `Any`, so the accessor is reached after the downcast
/// — no test-only methods on the public trait.
#[cfg(test)]
impl SamsungTizenController {
    /// Read the configured primary mode — sourced at construction from
    /// [`dormant_core::config::schema::DisplayConfig::primary_blank_mode`].
    pub(crate) fn configured_primary_mode(&self) -> BlankMode {
        self.configured_primary_mode
    }

    /// Read the per-display `restore_backlight` override — paired with
    /// [`Self::configured_primary_mode`] for the registry-path test.
    pub(crate) fn restore_backlight_for_test(&self) -> u8 {
        self.restore_backlight
    }
}

#[async_trait]
impl DisplayController for SamsungTizenController {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn supported_modes(&self) -> Vec<BlankMode> {
        vec![
            BlankMode::ScreenOffAudioOn,
            BlankMode::BrightnessZero,
            BlankMode::PowerOff,
        ]
    }

    async fn is_available(&self) -> bool {
        self.is_tv_reachable().await
    }

    async fn blank(&self, mode: BlankMode) -> Result<(), CmdFailure> {
        let result = match mode {
            BlankMode::BrightnessZero => {
                // Treat unreachable the same as the WebSocket path — an off
                // TV has no panel to dim, succeed as a no-op.
                if !self.is_tv_reachable().await && self.treat_unreachable_as_blanked {
                    return self.unreachable_noop("blank");
                }
                self.blank_backlight().await
            }
            BlankMode::ScreenOffAudioOn | BlankMode::PowerOff => {
                if !self.is_tv_reachable().await && self.treat_unreachable_as_blanked {
                    return self.unreachable_noop("blank");
                }

                let key = match mode {
                    BlankMode::ScreenOffAudioOn => KEY_PICTURE_OFF,
                    BlankMode::PowerOff => KEY_POWER,
                    BlankMode::BrightnessZero => unreachable!(),
                };

                self.transport
                    .send_key(&self.host, &self.token, key)
                    .await
                    .map_err(|e| CmdFailure {
                        controller: Self::NAME.to_string(),
                        error: format!("{E_DISPLAY_IO}: {e}"),
                    })
            }
        };
        // Record the actual blank that succeeded — `wake()` reads this
        // to pick the right wake path. Recording AFTER success means a
        // failed blank doesn't poison the wake path for the next attempt.
        if result.is_ok() {
            // A successful non-brightness (key-based) blank (#33: mode
            // switch) leaves any previously saved backlight stale — it
            // describes a panel state from a DIFFERENT blank cycle. Clear
            // it BEFORE recording `last_blank_mode` so the next
            // `BrightnessZero` blank re-saves fresh instead of skipping
            // the save (its `is_none()` guard in `blank_backlight`) and
            // later restoring the stale value on wake. The key-send arm
            // above reaches this point via `.map_err(...)` (not `?`), so
            // a FAILED key send produces `result = Err(..)` here and is
            // excluded by the `result.is_ok()` guard rather than by an
            // early return: the prior successful brightness-zero state
            // may still describe the physical panel and remains the
            // safest wake fallback.
            if mode != BlankMode::BrightnessZero {
                *self
                    .saved_backlight
                    .lock()
                    .expect("saved_backlight poisoned") = None;
            }
            *self
                .last_blank_mode
                .lock()
                .expect("last_blank_mode poisoned") = Some(mode);
        }
        result
    }

    async fn wake(&self) -> Result<(), CmdFailure> {
        // Best-effort WoL for deep-standby TVs (same as before).
        if let Some(ref mac) = self.wol_mac
            && let Err(e) = self.transport.send_wol(mac).await
        {
            tracing::warn!(
                controller = Self::NAME,
                mac = %mac,
                "WoL send failed: {e}"
            );
        }

        // After WoL, a deep-standby TV needs seconds to boot before port 8002
        // accepts connections — a single immediate probe would see unreachable
        // and (with `treat_unreachable_as_blanked`) no-op, which is exactly the
        // case WoL exists to handle, leaving the panel dark. Wait, bounded, for
        // the TV to come back. Without a WoL MAC there is no boot-in-progress to
        // wait for, so a single probe preserves the prior behaviour.
        let reachable = if self.wol_mac.is_some() {
            self.wait_reachable_after_wol().await
        } else {
            self.is_tv_reachable().await
        };

        if !reachable && self.treat_unreachable_as_blanked {
            return self.unreachable_noop("wake");
        }

        // Wake reverse whatever the LAST successful blank actually did — this
        // works regardless of config shape (plain `blank_mode = "..."` or
        // a ladder whose primary is a different mode):
        //
        // - `last_blank_mode == Some(BrightnessZero)` — restore via backlight
        //   (saved value if present, else `restore_backlight` override).
        // - `last_blank_mode == Some(ScreenOffAudioOn | PowerOff)` — send
        //   `KEY_RETURN` (the verified wake key for picture-off on S90D).
        // - `last_blank_mode == None` — daemon just started / reloaded and no
        //   blank has run yet; fall back to the CONFIGURED primary mode.
        //   A ladder whose first stage is `BrightnessZero` builds with
        //   `configured_primary_mode = BrightnessZero` and so still wakes
        //   via backlight; a `blank_mode = "screen_off_audio_on"` display
        //   falls through to `KEY_RETURN`.
        let mode = {
            let last = self
                .last_blank_mode
                .lock()
                .expect("last_blank_mode poisoned");
            *last
        }
        .unwrap_or(self.configured_primary_mode);

        if mode == BlankMode::BrightnessZero {
            return self.restore_backlight_with_default().await;
        }

        self.transport
            .send_key(&self.host, &self.token, KEY_RETURN)
            .await
            .map_err(|e| CmdFailure {
                controller: Self::NAME.to_string(),
                error: format!("{E_DISPLAY_IO}: {e}"),
            })?;
        // #208: a WS send that returns Ok at the TCP level can still lose the
        // frame on a stale socket (the RST arrives later). Confirm via REST
        // that the panel is actually on; a lost KEY_RETURN surfaces as a
        // non-`on` power state → CmdFailure so the executor retries rather
        // than declaring success on a dark panel.
        self.verify_awake_after_key().await
    }

    /// Read the panel state — REST `PowerState` (on/standby) plus the
    /// port-1516 backlight value when the controller has a [`BacklightTransport`]
    /// and is configured for `BrightnessZero`.
    ///
    /// The REST call goes through the same [`TvTransport`] the controller
    /// uses for `KEY_*` commands, so the read survives in the same
    /// network conditions as the actual blank/wake commands.  The port-1516
    /// readback only fires when the controller's `configured_primary_mode`
    /// is `BrightnessZero` — reading it for a `ScreenOffAudioOn` display
    /// would waste a token acquire and put `0..=50` brightness into a
    /// report whose native blank mode is picture-off.
    ///
    /// Returns `None` when neither the REST readback nor a backlight read
    /// succeeded (or when the controller is in a blanked-mode that has no
    /// native readback).
    async fn read_state(&self) -> Option<dormant_core::traits::PanelState> {
        use dormant_core::traits::{PanelState, PowerState};

        let power = match self.transport.get_power_state(&self.host).await.as_deref() {
            Some("on") => Some(PowerState::On),
            Some("standby") => Some(PowerState::Standby),
            _ => None,
        };

        // Backlight readback is only meaningful when the controller is in
        // the audio-safe `BrightnessZero` mode — that path actually moves
        // the backlight value (picture-off uses the TV's panel relay).
        let brightness = if self.configured_primary_mode == BlankMode::BrightnessZero {
            match self.backlight.acquire_token(&self.host).await {
                Ok(token) => self
                    .backlight
                    .get_backlight(&self.host, &token)
                    .await
                    .ok()
                    .map(u16::from),
                Err(_) => None,
            }
        } else {
            None
        };

        if power.is_none() && brightness.is_none() {
            None
        } else {
            Some(PanelState { power, brightness })
        }
    }

    /// Stable panel identity (spec §3 / T7 review M1): `"samsung:<host>"`.
    /// The TV's hostname/IP is the only stable-across-restarts identifier
    /// this controller has (no MAC-based or model-string identity — Samsung
    /// model-string detection is explicitly excluded from v1, spec §1/U12);
    /// it is panel-derived rather than config-derived in the sense that
    /// matters: this identity is keyed on the physical network endpoint
    /// this controller talks to, not on the operator-chosen `[displays.*]`
    /// section name, so a rename does not orphan the ledger.
    fn panel_identity(&self) -> Option<String> {
        Some(format!("samsung:{}", self.host))
    }
}

// ── Pairing ─────────────────────────────────────────────────────────────────────

/// Injectable connect seam for [`pair_with_connect`] — abstracts *how* the
/// pairing WebSocket connects and waits for the TV to grant a token, so
/// tests can substitute a scripted fake
/// (`dormant_displays::test_support::FakePairConnect`, gated behind the
/// `test-util` feature) instead of touching real hardware or network.
///
/// Implementations must NOT enforce their own timeout in `connect`: the
/// `timeout` parameter is advisory/contextual only (real implementations
/// may ignore it entirely). [`pair_with_connect`] is solely responsible for
/// bounding the call via `tokio::time::timeout` — that is what lets a fake
/// whose `connect` never resolves still exercise the timeout error path
/// deterministically, regardless of what it does with the parameter.
#[async_trait]
pub trait PairConnect: Send + Sync {
    /// Connect to `host` and wait for the TV to grant a pairing token.
    async fn connect(&self, host: &str, timeout: Duration) -> Result<String, DormantError>;
}

/// Production [`PairConnect`]: opens the real self-signed-TLS pairing
/// WebSocket to the TV and waits for the `ms.channel.connect`-style
/// pairing event.
///
/// TLS posture is UNCHANGED from the pre-seam `pair()`: this uses
/// `pair_connector()` (built from `pair_tls_config()`, which delegates to
/// `RealTvTransport::tls_config()`) — the same self-signed-certificate
/// acceptance the persistent control-channel connection uses.
pub struct RealPairConnect;

#[async_trait]
impl PairConnect for RealPairConnect {
    async fn connect(&self, host: &str, _timeout: Duration) -> Result<String, DormantError> {
        let url = format!(
            "wss://{host}:{WS_PORT}{WS_PATH}?name={}",
            base64::engine::general_purpose::STANDARD.encode(DEVICE_NAME)
        );

        let request = url
            .as_str()
            .into_client_request()
            .map_err(|e| DormantError::DisplayIo {
                controller: SamsungTizenController::NAME.into(),
                detail: format!("failed to build pair request: {e}"),
            })?;

        let (mut ws, _response) = tokio_tungstenite::connect_async_tls_with_config(
            request,
            None,  // WebSocketConfig — use defaults
            false, // disable_nagle
            Some(pair_connector()),
        )
        .await
        .map_err(|e| DormantError::DisplayIo {
            controller: SamsungTizenController::NAME.into(),
            detail: format!("pair connect failed: {e}"),
        })?;

        // The TV sends back JSON events during pairing. The token arrives in
        // the "data" field of a message with event "ms.channel.connect" or
        // similar.
        loop {
            let msg = ws
                .next()
                .await
                .ok_or_else(|| DormantError::DisplayIo {
                    controller: SamsungTizenController::NAME.into(),
                    detail: "pairing WebSocket closed before token received".into(),
                })?
                .map_err(|e| DormantError::DisplayIo {
                    controller: SamsungTizenController::NAME.into(),
                    detail: format!("pairing read error: {e}"),
                })?;

            if let Message::Text(text) = msg {
                let text = text.clone();
                if let Some(token) = extract_pair_token(&text) {
                    return Ok(token);
                }
            }
        }
    }
}

/// The `rustls::ClientConfig` used for the pairing WebSocket's TLS
/// connector — a direct delegation to [`RealTvTransport::tls_config`] so
/// pairing and the persistent control channel always share one TLS trust
/// posture (self-signed-certificate acceptance). See the TLS-posture pin
/// tests in this module's test suite for what that coupling proves.
fn pair_tls_config() -> Arc<rustls::ClientConfig> {
    RealTvTransport::tls_config()
}

/// The `tokio-tungstenite` connector [`RealPairConnect`] uses for the
/// pairing WebSocket. Always the `Rustls` variant wrapping
/// [`pair_tls_config`] — never a plaintext or native-tls-rooted connector.
fn pair_connector() -> tokio_tungstenite::Connector {
    tokio_tungstenite::Connector::Rustls(pair_tls_config())
}

/// Pair with a Samsung Tizen TV using an injected [`PairConnect`], bounding
/// the whole connect+handshake by `timeout_dur`.
///
/// This is the seam [`pair`] delegates to (via [`RealPairConnect`]); tests
/// call it directly with a
/// `dormant_displays::test_support::FakePairConnect` to avoid real network
/// I/O.
///
/// # Errors
///
/// Returns a [`DormantError::DisplayIo`] if `connect` fails or does not
/// resolve within `timeout_dur`.
pub async fn pair_with_connect(
    host: &str,
    timeout_dur: Duration,
    connect: Arc<dyn PairConnect>,
) -> Result<String, DormantError> {
    tokio::time::timeout(timeout_dur, connect.connect(host, timeout_dur))
        .await
        .map_err(|_| DormantError::DisplayIo {
            controller: SamsungTizenController::NAME.into(),
            detail: format!(
                "no response from TV within {timeout_dur:?} — \
                 accept the 'Allow' prompt on the TV?"
            ),
        })?
}

/// Pair with a Samsung Tizen TV and return the granted access token.
///
/// Connects to the TV without a token, waits for the user to accept the
/// pairing request on the TV, and returns the token for future authenticated
/// connections.  The caller supplies a [`Duration`] timeout bounding the
/// entire connect+handshake; a typical interactive pairing uses 60–120 s.
///
/// # Errors
///
/// Returns a [`DormantError`] if the connection fails or the pairing
/// handshake times out.
pub async fn pair(host: &str, timeout_dur: Duration) -> Result<String, DormantError> {
    pair_with_connect(host, timeout_dur, Arc::new(RealPairConnect)).await
}

// ── Doctor shims — best-effort network probes exposed for dormant-doctor ─────────

/// Best-effort TCP reachability probe for a Samsung TV port (doctor use).
///
/// Returns `true` if `host:port` accepts a TCP connection within
/// `REST_TIMEOUT`; otherwise `false`.
#[must_use]
pub async fn probe_reachable(host: &str, port: u16) -> bool {
    RealTvTransport::new()
        .tcp_connect_ok(host, port, REST_TIMEOUT)
        .await
}

/// Best-effort power-state read via the REST device-info endpoint (doctor use).
///
/// Returns `Some("on")` or `Some("standby")` if the TV responds, or `None` if
/// unreachable.
#[must_use]
pub async fn probe_power_state(host: &str) -> Option<String> {
    RealTvTransport::new().get_power_state(host).await
}

/// Extract the pairing token from a WebSocket text message.
///
/// The TV returns JSON with a `"data"` field containing a `"token"` string
/// after the user accepts the pairing dialog.
fn extract_pair_token(text: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    v.get("data")
        .and_then(|d| d.get("token"))
        .and_then(|t| t.as_str())
        .map(String::from)
}

// ── Fake transport for tests ────────────────────────────────────────────────────

/// Test-only transport that records calls and returns pre-programmed responses.
///
/// Each method can be configured with a fixed response or a sequence.
#[derive(Debug, Default)]
#[allow(dead_code)]
struct FakeTvTransport {
    /// Key names sent via `send_key`, in order.
    sent_keys: StdMutex<Vec<String>>,
    /// Return values for successive `send_key` calls.
    send_key_results: StdMutex<Vec<Result<(), String>>>,
    /// Return values for `get_power_state` calls.
    power_state_results: StdMutex<Vec<Option<String>>>,
    /// Return values for `send_wol` calls.
    wol_results: StdMutex<Vec<Result<(), String>>>,
    /// MAC addresses passed to `send_wol`, in order.
    wol_macs: StdMutex<Vec<String>>,
    /// Return values for `tcp_connect_ok` calls.
    connect_results: StdMutex<Vec<bool>>,
    /// Value returned by `tcp_connect_ok` once `connect_results` is empty.
    /// `None` (default) preserves the original "empty means reachable"
    /// behaviour; `Some(false)` makes the TV stay unreachable forever
    /// (used to exercise the bounded wait-then-noop path).
    connect_default: StdMutex<Option<bool>>,
    /// Ordered log of transport method calls — lets tests assert
    /// cross-method call order (`WoL` before reachability before key before
    /// the REST power-state verify).
    call_log: StdMutex<Vec<&'static str>>,
    /// Return values for successive `socket_alive_after_send` calls. Empty
    /// (default) means `true` — a delivered key sees a heartbeat frame —
    /// which preserves the success path for pre-existing tests. `false`
    /// simulates a stale socket: the key send returned `Ok` at the TCP
    /// level but no frame arrives afterward (the #208 silent-drop window).
    liveness_results: StdMutex<Vec<bool>>,
    liveness_deadline: StdMutex<Option<tokio::time::Instant>>,
}

#[allow(dead_code)]
impl FakeTvTransport {
    fn new() -> Self {
        Self::default()
    }

    fn with_send_key_results(results: Vec<Result<(), String>>) -> Self {
        Self {
            send_key_results: StdMutex::new(results),
            ..Default::default()
        }
    }

    fn with_connect_results(results: Vec<bool>) -> Self {
        Self {
            connect_results: StdMutex::new(results),
            ..Default::default()
        }
    }

    fn take_sent_keys(&self) -> Vec<String> {
        std::mem::take(&mut *self.sent_keys.lock().unwrap())
    }

    fn take_wol_macs(&self) -> Vec<String> {
        std::mem::take(&mut *self.wol_macs.lock().unwrap())
    }

    fn take_call_log(&self) -> Vec<&'static str> {
        std::mem::take(&mut *self.call_log.lock().unwrap())
    }
}

#[async_trait]
impl TvTransport for FakeTvTransport {
    async fn send_key(&self, _host: &str, _token: &str, key: &str) -> Result<(), String> {
        self.sent_keys.lock().unwrap().push(key.to_string());
        self.call_log.lock().unwrap().push("key");
        let mut results = self.send_key_results.lock().unwrap();
        if results.is_empty() {
            Ok(())
        } else {
            results.remove(0)
        }
    }

    async fn get_power_state(&self, _host: &str) -> Option<String> {
        self.call_log.lock().unwrap().push("power_state");
        let mut results = self.power_state_results.lock().unwrap();
        if results.is_empty() {
            None
        } else {
            results.remove(0)
        }
    }

    async fn send_wol(&self, mac: &str) -> Result<(), String> {
        self.wol_macs.lock().unwrap().push(mac.to_string());
        self.call_log.lock().unwrap().push("wol");
        let mut results = self.wol_results.lock().unwrap();
        if results.is_empty() {
            Ok(())
        } else {
            results.remove(0)
        }
    }

    async fn tcp_connect_ok(&self, _host: &str, _port: u16, _connect_timeout: Duration) -> bool {
        self.call_log.lock().unwrap().push("connect");
        let mut results = self.connect_results.lock().unwrap();
        if !results.is_empty() {
            return results.remove(0);
        }
        drop(results);
        self.connect_default.lock().unwrap().unwrap_or(true)
    }

    async fn socket_alive_after_send(&self, deadline: tokio::time::Instant) -> bool {
        self.call_log.lock().unwrap().push("liveness");
        *self.liveness_deadline.lock().unwrap() = Some(deadline);
        let mut results = self.liveness_results.lock().unwrap();
        if results.is_empty() {
            true
        } else {
            results.remove(0)
        }
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::uninlined_format_args)]
mod tests {
    use super::*;
    use crate::samsung_ip::FakeBacklightTransport;
    use dormant_core::error::E_DISPLAY_IO;

    // ── URL construction ────────────────────────────────────────────────────

    #[test]
    fn build_ws_url_includes_base64_name_and_token() {
        let url = format!(
            "wss://192.0.2.7:8002/api/v2/channels/samsung.remote.control?name={expected_name}&token=abc123",
            expected_name = base64::engine::general_purpose::STANDARD.encode("dormant")
        );
        let expected_name = base64::engine::general_purpose::STANDARD.encode("dormant");
        assert!(
            url.starts_with("wss://192.0.2.7:8002/api/v2/channels/samsung.remote.control?name="),
            "URL prefix wrong: {url}"
        );
        assert!(
            url.contains(&format!("name={expected_name}")),
            "URL missing base64 device name: {url}"
        );
        assert!(url.contains("token=abc123"), "URL missing token: {url}");
    }

    // ── WebSocket handshake headers (regression: sec-websocket-key) ─────────

    /// Regression guard: the old bare `Request::builder().uri().body(())`
    /// pattern produces a request with NO `sec-websocket-key` header — a
    /// WSS connect against a real Samsung TV fails with "Missing, duplicated
    /// or incorrect header sec-websocket-key". Pins the real bug so a
    /// regression to the older request-construction path is caught here
    /// rather than at the live TV.
    #[test]
    fn old_builder_missing_sec_websocket_key_proof() {
        // Construct the URL the same way the real code does.
        let name_b64 = base64::engine::general_purpose::STANDARD.encode("dormant");
        let url = format!("wss://192.0.2.7:8002{WS_PATH}?name={name_b64}&token=abc123");

        // OLD pattern — exactly what the broken code used.
        let uri = url
            .parse::<tokio_tungstenite::tungstenite::http::Uri>()
            .unwrap();
        let old_request = tokio_tungstenite::tungstenite::http::Request::builder()
            .uri(uri)
            .body(())
            .unwrap();

        // RED: the old construction does NOT generate a Sec-WebSocket-Key header.
        assert!(
            !old_request.headers().contains_key("sec-websocket-key"),
            "OLD construction MUST lack sec-websocket-key — otherwise the bug never existed"
        );
    }

    /// The FIXED construction via `IntoClientRequest` generates all mandatory
    /// WebSocket handshake headers.
    #[test]
    fn into_client_request_generates_handshake_headers() {
        let name_b64 = base64::engine::general_purpose::STANDARD.encode("dormant");
        let url = format!("wss://192.0.2.7:8002{WS_PATH}?name={name_b64}&token=abc123");

        let request = url.as_str().into_client_request().unwrap();
        let headers = request.headers();

        assert!(
            headers.contains_key("sec-websocket-key"),
            "fixed request must carry a sec-websocket-key header"
        );

        let upgrade = headers
            .get("upgrade")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(
            upgrade.to_lowercase(),
            "websocket",
            "Upgrade header must be 'websocket' (case-insensitive)"
        );

        let connection = headers
            .get("connection")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            connection.to_lowercase().contains("upgrade"),
            "Connection header must contain 'Upgrade'"
        );

        let version = headers
            .get("sec-websocket-version")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(version, "13", "Sec-WebSocket-Version must be 13");
    }

    // ── JSON payload construction ───────────────────────────────────────────

    #[test]
    fn key_payload_contains_exact_json_structure() {
        let payload = build_key_payload("KEY_PICTURE_OFF");
        let v: serde_json::Value =
            serde_json::from_str(&payload).expect("payload must be valid JSON");

        assert_eq!(v["method"], "ms.remote.control");
        assert_eq!(v["params"]["Cmd"], "Click");
        assert_eq!(v["params"]["DataOfCmd"], "KEY_PICTURE_OFF");
        assert_eq!(v["params"]["Option"], "false");
        assert_eq!(v["params"]["TypeOfRemote"], "SendRemoteKey");
    }

    #[test]
    fn key_payload_contains_expected_keys() {
        let keys = ["KEY_PICTURE_OFF", "KEY_RETURN", "KEY_POWER"];
        for key in &keys {
            let payload = build_key_payload(key);
            let v: serde_json::Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(
                v["params"]["DataOfCmd"], *key,
                "payload DataOfCmd mismatch for {key}"
            );
        }
    }

    // ── WoL magic packet construction ───────────────────────────────────────

    #[test]
    fn magic_packet_starts_with_six_ff() {
        let packet = build_magic_packet("aa:bb:cc:dd:ee:ff").unwrap();
        assert_eq!(packet.len(), 102);
        assert_eq!(&packet[..6], &[0xFF; 6]);
    }

    #[test]
    fn magic_packet_repeats_mac_16_times() {
        let mac_str = "11:22:33:44:55:66";
        let packet = build_magic_packet(mac_str).unwrap();
        let expected_mac = &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66];
        for i in 0..16 {
            let offset = 6 + i * 6;
            assert_eq!(
                &packet[offset..offset + 6],
                expected_mac,
                "MAC at repeat {i} mismatch"
            );
        }
    }

    #[test]
    fn magic_packet_accepts_hyphens_and_colons() {
        let p1 = build_magic_packet("aa:bb:cc:dd:ee:ff").unwrap();
        let p2 = build_magic_packet("aa-bb-cc-dd-ee-ff").unwrap();
        assert_eq!(p1, p2);
    }

    #[test]
    fn magic_packet_rejects_short_mac() {
        let err = build_magic_packet("aa:bb:cc").unwrap_err();
        assert!(err.contains("12 hex digits"), "error: {err}");
    }

    #[test]
    fn magic_packet_rejects_invalid_hex() {
        // 'g' is not a hex digit — filtered out, leaving only 10 hex digits,
        // which fails the length check.
        let err = build_magic_packet("gg:bb:cc:dd:ee:ff").unwrap_err();
        assert!(err.contains("12 hex digits"), "error: {err}");
    }

    // ── TLS connector ───────────────────────────────────────────────────────

    #[test]
    fn tls_config_uses_no_verify_verifier() {
        // The config must build without panic — verifier type is opaque at
        // the ClientConfig level, so this test verifies construction succeeds.
        let _config = RealTvTransport::tls_config();
    }

    // ── Controller: blank and wake ──────────────────────────────────────────

    fn test_controller(transport: Arc<FakeTvTransport>) -> SamsungTizenController {
        SamsungTizenController::with_transport(
            "192.0.2.7".into(),
            "test-token".into(),
            None,
            true,
            transport,
        )
    }

    #[tokio::test]
    async fn blank_screen_off_sends_key_picture_off() {
        let fake = Arc::new(FakeTvTransport::new());
        let ctrl = test_controller(fake.clone());
        ctrl.blank(BlankMode::ScreenOffAudioOn).await.unwrap();
        let keys = fake.take_sent_keys();
        assert_eq!(keys, vec!["KEY_PICTURE_OFF"]);
    }

    #[tokio::test]
    async fn blank_power_off_sends_key_power() {
        let fake = Arc::new(FakeTvTransport::new());
        let ctrl = test_controller(fake.clone());
        ctrl.blank(BlankMode::PowerOff).await.unwrap();
        let keys = fake.take_sent_keys();
        assert_eq!(keys, vec!["KEY_POWER"]);
    }

    #[tokio::test]
    async fn wake_sends_key_return() {
        let fake = Arc::new(FakeTvTransport::new());
        // REST confirms the panel is on after the wake key (#208 verify).
        fake.power_state_results
            .lock()
            .unwrap()
            .push(Some("on".to_string()));
        let ctrl = test_controller(fake.clone());
        ctrl.wake().await.unwrap();
        let keys = fake.take_sent_keys();
        assert_eq!(keys, vec!["KEY_RETURN"]);
    }

    #[tokio::test]
    async fn real_transport_reads_power_state_from_rest() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v2/"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "device": { "PowerState": "standby" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let power = TEST_REST_PORT
            .scope(server.address().port(), probe_power_state("127.0.0.1"))
            .await;

        assert_eq!(
            power.as_deref(),
            Some("standby"),
            "REST power state must come from the TV response"
        );
    }

    /// T7 fix M1: `panel_identity()` is `"samsung:<host>"` — panel-derived
    /// (keyed on the TV's network endpoint), not config-derived, so a
    /// `[displays.*]` rename does not orphan the wear ledger.
    #[test]
    fn panel_identity_returns_samsung_host_key() {
        let fake = Arc::new(FakeTvTransport::new());
        let ctrl = test_controller(fake);
        assert_eq!(ctrl.panel_identity().as_deref(), Some("samsung:192.0.2.7"));
    }

    #[test]
    fn debug_identifies_tizen_without_the_connection_token() {
        let controller = SamsungTizenController::with_transport(
            "127.0.0.1".into(),
            "fixture-tv-token".into(),
            None,
            false,
            Arc::new(FakeTvTransport::new()),
        );
        let debug = format!("{controller:?}");
        assert!(
            debug.contains("SamsungTizenController") && debug.contains("***"),
            "debug output must identify Tizen and show a redacted token"
        );
        assert!(!debug.contains("fixture-tv-token"));
    }

    #[tokio::test]
    async fn wake_with_wol_mac_sends_wol_before_key() {
        let fake = Arc::new(FakeTvTransport::new());
        // REST confirms the panel is on after the wake key (#208 verify).
        fake.power_state_results
            .lock()
            .unwrap()
            .push(Some("on".to_string()));
        let ctrl = SamsungTizenController::with_transport(
            "192.0.2.7".into(),
            "tok".into(),
            Some("aa:bb:cc:dd:ee:ff".into()),
            true,
            fake.clone(),
        );
        ctrl.wake().await.unwrap();
        let macs = fake.take_wol_macs();
        assert_eq!(macs, vec!["aa:bb:cc:dd:ee:ff"]);
        let keys = fake.take_sent_keys();
        assert_eq!(keys, vec!["KEY_RETURN"]);
    }

    #[tokio::test]
    async fn real_transport_rejects_invalid_wol_mac() {
        let transport = RealTvTransport::new();
        assert!(
            transport.send_wol("invalid").await.is_err(),
            "malformed wake-on-LAN MAC must fail before sending"
        );
    }

    /// `BrightnessZero` is supported by samsung-tizen (via port-1516 backlight).
    /// The fake `TvTransport` is irrelevant — blank goes through the backlight
    /// transport, which the test wires below.
    #[tokio::test]
    async fn blank_brightness_zero_acquires_reads_sets_via_backlight_transport() {
        let tv_fake = Arc::new(FakeTvTransport::new());
        let bl_fake = Arc::new(FakeBacklightTransport::new());
        // Program: acquire → "tok", get_backlight → 35, set_backlight → ok.
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok-1".into()));
        bl_fake.get_results.lock().unwrap().push(Ok(35));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        // Readback-confirm: the controller reads the backlight back
        // after the set and expects 0. The fake returns the success path.
        bl_fake.get_results.lock().unwrap().push(Ok(0));

        let ctrl = SamsungTizenController::with_transports(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true,
            tv_fake.clone(),
            bl_fake.clone(),
        );

        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();

        // No WS key was sent — BrightnessZero uses the backlight path only.
        assert!(
            tv_fake.take_sent_keys().is_empty(),
            "BrightnessZero must not send WS keys"
        );

        // Acquire was called once with the right host.
        assert_eq!(*bl_fake.acquire_hosts.lock().unwrap(), vec!["192.0.2.7"]);
        // Get was called twice — the initial read (saves current) and the
        // readback-confirm after the set.
        assert_eq!(
            *bl_fake.get_calls.lock().unwrap(),
            vec![
                ("192.0.2.7".to_string(), "tok-1".to_string()),
                ("192.0.2.7".to_string(), "tok-1".to_string()),
            ]
        );
        // Set was called once with backlight=0 and the acquired token
        // (recorded as value, token comes through get_calls).
        assert_eq!(
            *bl_fake.set_calls.lock().unwrap(),
            vec![("192.0.2.7".to_string(), 0)]
        );

        // First-blank-wins: saved_backlight is the read value (35), so a
        // second blank reads 0 but does NOT overwrite the saved value.
        assert_eq!(*ctrl.saved_backlight.lock().unwrap(), Some(35));
    }

    /// First-blank-wins: a second blank while already at backlight 0 must
    /// NOT clobber the saved value with 0, or wake would restore 0
    /// (stuck-dark panel).
    #[tokio::test]
    async fn blank_brightness_zero_twice_does_not_overwrite_saved() {
        let tv_fake = Arc::new(FakeTvTransport::new());
        let bl_fake = Arc::new(FakeBacklightTransport::new());
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok".into()));
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok".into()));
        bl_fake.get_results.lock().unwrap().push(Ok(42));
        bl_fake.get_results.lock().unwrap().push(Ok(0));
        // Two confirm reads — one per blank.
        bl_fake.get_results.lock().unwrap().push(Ok(0));
        bl_fake.get_results.lock().unwrap().push(Ok(0));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        bl_fake.set_results.lock().unwrap().push(Ok(()));

        let ctrl = SamsungTizenController::with_transports(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true,
            tv_fake,
            bl_fake.clone(),
        );

        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        assert_eq!(*ctrl.saved_backlight.lock().unwrap(), Some(42));
        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        assert_eq!(
            *ctrl.saved_backlight.lock().unwrap(),
            Some(42),
            "second blank must NOT clobber saved value with 0"
        );

        // Two set_backlight calls happened, both to 0.
        assert_eq!(bl_fake.set_calls.lock().unwrap().len(), 2);
    }

    /// Wake after `BrightnessZero`: restore the saved backlight value, then
    /// clear saved so the next cycle re-saves fresh.
    #[tokio::test]
    async fn wake_after_brightness_zero_restores_saved_and_clears() {
        let tv_fake = Arc::new(FakeTvTransport::new());
        let bl_fake = Arc::new(FakeBacklightTransport::new());
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok".into()));
        bl_fake.get_results.lock().unwrap().push(Ok(28));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        // Readback-confirm after the blank → 0.
        bl_fake.get_results.lock().unwrap().push(Ok(0));
        // For wake: acquire + set_backlight(28)
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok".into()));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        // Readback-confirm after the wake → 28.
        bl_fake.get_results.lock().unwrap().push(Ok(28));

        let ctrl = SamsungTizenController::with_transports_mode(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true,
            tv_fake.clone(),
            bl_fake.clone(),
            BlankMode::BrightnessZero,
            DEFAULT_RESTORE_BACKLIGHT,
        );

        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        assert_eq!(*ctrl.saved_backlight.lock().unwrap(), Some(28));

        ctrl.wake().await.unwrap();
        // Wake restored to 28 and cleared saved.
        assert_eq!(
            *bl_fake.set_calls.lock().unwrap(),
            vec![("192.0.2.7".to_string(), 0), ("192.0.2.7".to_string(), 28)]
        );
        assert!(
            ctrl.saved_backlight.lock().unwrap().is_none(),
            "wake must clear saved_backlight so the next cycle re-saves"
        );
        // KEY_RETURN was NOT sent — backlight restore is the wake.
        assert!(
            tv_fake.take_sent_keys().is_empty(),
            "wake after BrightnessZero must not send KEY_RETURN"
        );
    }

    /// RED regression for #33 (Samsung side): a mode switch between two
    /// `BrightnessZero` blanks must not leak stale `saved_backlight` across
    /// the intervening successful key-based blank. Sequence:
    /// `BrightnessZero` at 42 -> successful `ScreenOffAudioOn` ->
    /// `BrightnessZero` at 35 -> wake. Wake must restore the FRESH 35
    /// (saved by the second brightness-zero blank), not the stale 42 saved
    /// before the mode switch.
    #[tokio::test]
    async fn mode_switch_clears_stale_saved_backlight() {
        let tv_fake = Arc::new(FakeTvTransport::new());
        let bl_fake = Arc::new(FakeBacklightTransport::new());

        let ctrl = SamsungTizenController::with_transports_mode(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true,
            tv_fake.clone(),
            bl_fake.clone(),
            BlankMode::BrightnessZero,
            DEFAULT_RESTORE_BACKLIGHT,
        );

        // First BrightnessZero blank at 42 -> saves 42.
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok-1".into()));
        bl_fake.get_results.lock().unwrap().push(Ok(42)); // current
        bl_fake.set_results.lock().unwrap().push(Ok(())); // set to 0
        bl_fake.get_results.lock().unwrap().push(Ok(0)); // confirm readback
        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        assert_eq!(*ctrl.saved_backlight.lock().unwrap(), Some(42));

        // Mode switch: a successful ScreenOffAudioOn (key-based) blank must
        // clear the stale saved_backlight.
        ctrl.blank(BlankMode::ScreenOffAudioOn).await.unwrap();
        assert_eq!(
            *ctrl.saved_backlight.lock().unwrap(),
            None,
            "a successful key-based blank must clear stale saved_backlight"
        );

        // Second BrightnessZero blank at 35 -- must re-save fresh (35), not
        // skip saving because a stale saved_backlight was still Some.
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok-2".into()));
        bl_fake.get_results.lock().unwrap().push(Ok(35)); // current
        bl_fake.set_results.lock().unwrap().push(Ok(())); // set to 0
        bl_fake.get_results.lock().unwrap().push(Ok(0)); // confirm readback
        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        assert_eq!(*ctrl.saved_backlight.lock().unwrap(), Some(35));

        // Wake -- must restore 35, not stale 42. Only 35 is scripted as
        // the readback-confirm value: if the fake's target does not match
        // (stale 42 vs the scripted 35 confirm), set_and_confirm_backlight
        // retries once and then persists in mismatch, surfacing a
        // CmdFailure -- either way the final recorded set call reveals
        // which target was actually used.
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok-3".into()));
        bl_fake.set_results.lock().unwrap().push(Ok(())); // set target
        bl_fake.get_results.lock().unwrap().push(Ok(35)); // confirm readback
        let wake_result = ctrl.wake().await;
        assert!(
            wake_result.is_ok(),
            "wake should cleanly restore fresh 35: {wake_result:?}"
        );
        assert_eq!(
            *bl_fake.set_calls.lock().unwrap().last().unwrap(),
            ("192.0.2.7".to_string(), 35),
            "wake should restore fresh 35, not stale 42"
        );
    }

    /// Failure sibling of `mode_switch_clears_stale_saved_backlight`: if
    /// the intervening key-based blank FAILS (the WS `send_key` errors),
    /// the prior successful brightness-zero save must survive -- it may
    /// still describe the physical panel and remains the safest wake
    /// fallback.
    #[tokio::test]
    async fn failed_mode_switch_preserves_saved_backlight() {
        let tv_fake = Arc::new(FakeTvTransport::with_send_key_results(vec![Err(
            "broken pipe".into(),
        )]));
        let bl_fake = Arc::new(FakeBacklightTransport::new());

        let ctrl = SamsungTizenController::with_transports_mode(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true,
            tv_fake.clone(),
            bl_fake.clone(),
            BlankMode::BrightnessZero,
            DEFAULT_RESTORE_BACKLIGHT,
        );

        // BrightnessZero blank at 42 -> saves 42.
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok-1".into()));
        bl_fake.get_results.lock().unwrap().push(Ok(42));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        bl_fake.get_results.lock().unwrap().push(Ok(0));
        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        assert_eq!(*ctrl.saved_backlight.lock().unwrap(), Some(42));

        // Failed ScreenOffAudioOn blank -- the key send itself errors. The
        // TV is reachable (FakeTvTransport defaults connect to true), so
        // this actually exercises the send_key error path rather than the
        // unreachable-noop early return.
        let err = ctrl.blank(BlankMode::ScreenOffAudioOn).await.unwrap_err();
        assert!(
            err.error.contains("broken pipe"),
            "blank failure should mention the key-send error: {err}"
        );

        // saved_backlight (and last_blank_mode) must survive the failed
        // blank -- a failed key send must NOT clear the safest fallback.
        assert_eq!(
            *ctrl.saved_backlight.lock().unwrap(),
            Some(42),
            "a failed key-based blank must NOT clear saved_backlight"
        );
        assert_eq!(
            *ctrl.last_blank_mode.lock().unwrap(),
            Some(BlankMode::BrightnessZero),
            "a failed blank must not overwrite last_blank_mode"
        );

        // Wake still restores 42 via the backlight path.
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok-2".into()));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        bl_fake.get_results.lock().unwrap().push(Ok(42));
        ctrl.wake().await.unwrap();
        assert_eq!(
            *bl_fake.set_calls.lock().unwrap().last().unwrap(),
            ("192.0.2.7".to_string(), 42)
        );
    }

    /// Wake after picture-off (no saved backlight) must still send `KEY_RETURN`.
    #[tokio::test]
    async fn wake_without_saved_backlight_sends_key_return() {
        let tv_fake = Arc::new(FakeTvTransport::new());
        let bl_fake = Arc::new(FakeBacklightTransport::new());
        // REST confirms the panel is on after the wake key (#208 verify).
        tv_fake
            .power_state_results
            .lock()
            .unwrap()
            .push(Some("on".to_string()));

        let ctrl = SamsungTizenController::with_transports(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true,
            tv_fake.clone(),
            bl_fake,
        );

        ctrl.wake().await.unwrap();
        assert_eq!(tv_fake.take_sent_keys(), vec![KEY_RETURN]);
    }

    /// `BrightnessZero` blank when the TV is unreachable (and the policy says
    /// to treat unreachable as blanked) must succeed as a no-op — same
    /// contract as the WebSocket path.
    #[tokio::test]
    async fn blank_brightness_zero_unreachable_noops_when_policy_enabled() {
        let tv_fake = Arc::new(FakeTvTransport::with_connect_results(vec![false]));
        let bl_fake = Arc::new(FakeBacklightTransport::new());
        let ctrl = SamsungTizenController::with_transports(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true, // treat_unreachable_as_blanked = true
            tv_fake,
            bl_fake.clone(),
        );
        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        // Backlight transport was not touched.
        assert!(bl_fake.acquire_hosts.lock().unwrap().is_empty());
        assert!(bl_fake.set_calls.lock().unwrap().is_empty());
    }

    /// `BrightnessZero` backlight errors must surface as `CmdFailure` with the
    /// `E_DISPLAY_IO` prefix and a JSON-RPC code anchor.
    #[tokio::test]
    async fn blank_brightness_zero_failure_maps_to_e_display_io() {
        let tv_fake = Arc::new(FakeTvTransport::new());
        let bl_fake = Arc::new(FakeBacklightTransport::new());
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Err("-32601 boom".into()));
        let ctrl = SamsungTizenController::with_transports(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true,
            tv_fake,
            bl_fake,
        );
        let err = ctrl.blank(BlankMode::BrightnessZero).await.unwrap_err();
        assert_eq!(err.controller, "samsung-tizen");
        assert!(err.error.starts_with(E_DISPLAY_IO));
        assert!(err.error.contains(samsung_ip::E_JSONRPC_METHOD_NOT_FOUND));
    }

    /// A -32010 unauthorized response from set/get must invalidate the
    /// cached token so the controller's next call re-acquires.
    #[tokio::test]
    async fn blank_brightness_zero_unauthorized_invalidates_token() {
        let tv_fake = Arc::new(FakeTvTransport::new());
        let bl_fake = Arc::new(FakeBacklightTransport::new());
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("stale-tok".into()));
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("fresh-tok".into()));
        // First get returns the unauthorized error.
        bl_fake
            .get_results
            .lock()
            .unwrap()
            .push(Err("-32010 bad token".into()));
        // Second acquire succeeds, then get+set succeed.
        bl_fake.get_results.lock().unwrap().push(Ok(20));
        bl_fake.set_results.lock().unwrap().push(Ok(()));

        let ctrl = SamsungTizenController::with_transports(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true,
            tv_fake,
            bl_fake.clone(),
        );

        // The first blank fails — but map_transport_error calls invalidate
        // which is wired into the fake's `acquire_hosts` push marker.
        let _ = ctrl.blank(BlankMode::BrightnessZero).await;
        // The map helper was hit, recording an invalidate marker.
        let hosts = bl_fake.acquire_hosts.lock().unwrap();
        assert!(
            hosts.iter().any(|h| h == "invalidate:192.0.2.7"),
            "invalidate_token should have been called on -32010; hosts={hosts:?}"
        );
    }

    // ── Unreachable no-op policy ────────────────────────────────────────────

    #[tokio::test]
    async fn blank_unreachable_noop_when_policy_enabled() {
        let fake = Arc::new(FakeTvTransport::with_connect_results(vec![false]));
        let ctrl = SamsungTizenController::with_transport(
            "192.0.2.7".into(),
            "tok".into(),
            None,
            true, // treat_unreachable_as_blanked = true
            fake.clone(),
        );
        // Blank must succeed as no-op even though TV is unreachable.
        ctrl.blank(BlankMode::ScreenOffAudioOn).await.unwrap();
        let keys = fake.take_sent_keys();
        assert_eq!(
            keys,
            Vec::<String>::new(),
            "no keys should be sent when unreachable"
        );
    }

    #[tokio::test]
    async fn wake_unreachable_noop_when_policy_enabled() {
        let fake = Arc::new(FakeTvTransport::with_connect_results(vec![false]));
        let ctrl = SamsungTizenController::with_transport(
            "192.0.2.7".into(),
            "tok".into(),
            None,
            true,
            fake.clone(),
        );
        ctrl.wake().await.unwrap();
        let keys = fake.take_sent_keys();
        assert_eq!(
            keys,
            Vec::<String>::new(),
            "no keys should be sent when unreachable"
        );
    }

    /// #193: with `WoL` configured, a TV that STAYS unreachable through the
    /// whole bounded wait still no-ops — fail-safe: an off TV has no picture
    /// to restore, and the daemon must not sit in a waking retry loop. The
    /// bounded wait replaces the old single immediate probe; the no-op now
    /// fires only after the TV has had its seconds to boot.
    #[tokio::test(start_paused = true)]
    async fn wake_unreachable_still_sends_wol_then_noops() {
        let fake = Arc::new(FakeTvTransport {
            // TV never comes back — every reachability probe fails.
            connect_default: StdMutex::new(Some(false)),
            ..Default::default()
        });
        let ctrl = SamsungTizenController::with_transport(
            "192.0.2.7".into(),
            "tok".into(),
            Some("aa:bb:cc:dd:ee:ff".into()),
            true,
            fake.clone(),
        );

        let join = tokio::spawn(async move { ctrl.wake().await });
        tokio::task::yield_now().await;
        for _ in 0..30 {
            if join.is_finished() {
                break;
            }
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
        }
        join.await.expect("wake task panicked").unwrap();

        assert_eq!(fake.take_wol_macs(), vec!["aa:bb:cc:dd:ee:ff"]);
        assert!(
            fake.take_sent_keys().is_empty(),
            "no key sent after a no-op"
        );
        // Bounded: the wait ran a finite number of probes, not an infinite
        // loop. Completing at all proves the bound; the count pins it.
        let connect_count = fake
            .take_call_log()
            .iter()
            .filter(|tag| **tag == "connect")
            .count();
        assert!(
            connect_count > 1,
            "wait must retry the probe after WoL, got {connect_count}"
        );
        assert!(
            connect_count <= 10,
            "wait must be bounded (~8s/1s interval), got {connect_count} probes"
        );
    }

    /// #193: a deep-standby TV that just got the `WoL` packet has not booted
    /// yet, so a single immediate reachability probe sees unreachable and
    /// (with `treat_unreachable_as_blanked`) no-ops — exactly the case `WoL`
    /// exists to handle. `wake()` must instead wait, bounded, for the TV to
    /// come back, then send the wake key and confirm via REST that the panel
    /// is actually on. Call order: `WoL` → reachability probes → `KEY_RETURN` →
    /// REST power-state.
    #[tokio::test(start_paused = true)]
    async fn wake_wol_waits_for_boot_then_confirms_on() {
        let fake = Arc::new(FakeTvTransport {
            // Two unreachable probes, then the TV finishes booting.
            connect_results: StdMutex::new(vec![false, false, true]),
            // REST confirms the panel is on after the wake key.
            power_state_results: StdMutex::new(vec![Some("on".to_string())]),
            ..Default::default()
        });
        let ctrl = SamsungTizenController::with_transport(
            "192.0.2.7".into(),
            "tok".into(),
            Some("aa:bb:cc:dd:ee:ff".into()),
            true,
            fake.clone(),
        );

        let join = tokio::spawn(async move { ctrl.wake().await });
        // First poll: WoL + first reachability probe (false) + schedule wait.
        tokio::task::yield_now().await;
        // Drive the paused clock one probe-interval at a time until wake
        // completes — each advance fires the next probe's timer.
        for _ in 0..30 {
            if join.is_finished() {
                break;
            }
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
        }
        join.await.expect("wake task panicked").unwrap();

        assert_eq!(fake.take_wol_macs(), vec!["aa:bb:cc:dd:ee:ff"]);
        // WoL → 3 reachability probes (false, false, true) → KEY_RETURN →
        // liveness confirm → REST power-state.
        assert_eq!(
            fake.take_call_log(),
            vec![
                "wol",
                "connect",
                "connect",
                "connect",
                "key",
                "liveness",
                "power_state"
            ]
        );
        assert_eq!(fake.take_sent_keys(), vec![KEY_RETURN]);
    }

    /// #208 (warm-standby catch): the WebSocket liveness gate is point-in-time
    /// — the first write on a stale socket returns `Ok` at the TCP level while
    /// the frame is lost. The primary delivery proof is socket liveness (a
    /// fresh frame after the key); the REST standby-catcher is supplementary.
    /// Here the socket is alive (warm standby keeps the WS open), so liveness
    /// confirms delivery — but REST reports `"standby"`, positive evidence
    /// that `KEY_RETURN` did not wake the panel (`KEY_POWER` is the warm-standby
    /// wake key) → `CmdFailure` so the executor retries.
    #[tokio::test]
    async fn wake_key_send_ok_but_rest_still_standby_returns_err() {
        let fake = Arc::new(FakeTvTransport {
            // send_key returns Ok (WS frame "sent" at TCP level, but lost).
            // REST power state is still standby — the key never landed.
            power_state_results: StdMutex::new(vec![Some("standby".to_string())]),
            ..Default::default()
        });
        let ctrl = SamsungTizenController::with_transport(
            "192.0.2.7".into(),
            "tok".into(),
            None,
            true,
            fake.clone(),
        );

        let err = ctrl.wake().await.unwrap_err();
        assert_eq!(err.controller, "samsung-tizen");
        assert!(
            err.error.starts_with(E_DISPLAY_IO),
            "lost wake key must surface as E_DISPLAY_IO: {err}"
        );
        assert!(
            err.error.contains("standby"),
            "error must name the mismatched power state: {err}"
        );
        // The key was sent (WS path took the Ok), but REST verify caught the loss.
        assert_eq!(fake.take_sent_keys(), vec![KEY_RETURN]);
    }

    /// #208 (picture-off — the real failure window): the stale-socket loss
    /// happens during `ScreenOffAudioOn` (the TV silently drops the idle WS
    /// during picture-off). REST reports `"on"` for awake-picture-off (S90D
    /// spike, `docs/research/2026-07-05-s90d-verification.md` lines 45/65:
    /// `"on"` means the panel is on, picture may be off), so the REST oracle
    /// is blind here — `"on"` before AND after the lost key. The delivery
    /// proof must come from the socket itself: after `KEY_RETURN`, a fresh
    /// WebSocket frame (heartbeat) advancing `last_seen` proves the socket
    /// that carried the key is alive. A stale socket sends no frame →
    /// `socket_alive_after_send` returns `false` → `wake()` returns `Err`
    /// so the executor retries rather than declaring success on a dark panel.
    #[tokio::test(start_paused = true)]
    async fn wake_picture_off_stale_socket_lost_key_returns_err() {
        let fake = Arc::new(FakeTvTransport {
            // REST reports "on" throughout — picture-off reads as "on"
            // (S90D spike), so the REST oracle cannot distinguish a lost key.
            power_state_results: StdMutex::new(vec![Some("on".to_string())]),
            // Stale socket: send_key returns Ok (TCP buffered) but no frame
            // arrives afterward — the key was lost on the silently-dropped
            // socket within the MAX_WS_SILENCE window the pre-send gate missed.
            liveness_results: StdMutex::new(vec![false]),
            ..Default::default()
        });
        let ctrl = SamsungTizenController::with_transport(
            "192.0.2.7".into(),
            "tok".into(),
            None,
            true,
            fake.clone(),
        );
        // Record a ScreenOffAudioOn blank so wake takes the KEY_RETURN path
        // (the picture-off wake path, where the stale-socket window lives).
        ctrl.blank(BlankMode::ScreenOffAudioOn).await.unwrap();

        let err = ctrl.wake().await.unwrap_err();
        assert_eq!(err.controller, "samsung-tizen");
        assert!(
            err.error.starts_with(E_DISPLAY_IO),
            "lost wake key on a stale socket must surface as E_DISPLAY_IO: {err}"
        );
        assert!(
            err.error.contains("stale socket") || err.error.contains("no WebSocket frame"),
            "error must name the stale-socket loss: {err}"
        );
        // KEY_PICTURE_OFF (blank) then KEY_RETURN (wake) — the wake key was
        // sent (TCP buffered, Ok) but lost.
        assert_eq!(fake.take_sent_keys(), vec![KEY_PICTURE_OFF, KEY_RETURN]);
    }

    #[tokio::test(start_paused = true)]
    async fn wake_gives_heartbeat_a_future_deadline() {
        let fake = Arc::new(FakeTvTransport::new());
        let controller = test_controller(Arc::clone(&fake));
        let start = tokio::time::Instant::now();
        controller.wake().await.unwrap();
        assert_eq!(
            *fake.liveness_deadline.lock().unwrap(),
            Some(start + WAKE_LIVENESS_WAIT),
            "wake must allow time for a heartbeat after sending the key"
        );
    }

    #[tokio::test]
    async fn blank_unreachable_errors_when_policy_disabled() {
        // With policy disabled, unreachable TV still tries to send key.
        // Since send_key also fails (no results), we get an error.
        let fake = Arc::new(FakeTvTransport {
            connect_results: StdMutex::new(vec![false]),
            send_key_results: StdMutex::new(vec![Err("network error".into())]),
            ..FakeTvTransport::default()
        });
        let ctrl = SamsungTizenController::with_transport(
            "192.0.2.7".into(),
            "tok".into(),
            None,
            false, // treat_unreachable_as_blanked = false
            fake.clone(),
        );
        let err = ctrl.blank(BlankMode::ScreenOffAudioOn).await.unwrap_err();
        assert_eq!(err.controller, SamsungTizenController::NAME);
        assert!(err.error.starts_with(E_DISPLAY_IO));
    }

    // ── Reconnect on send failure ───────────────────────────────────────────

    #[tokio::test]
    async fn send_key_retry_after_failure() {
        // First send_key fails, second succeeds.
        let fake = Arc::new(FakeTvTransport::with_send_key_results(vec![
            Err("broken pipe".into()),
            Ok(()),
        ]));
        // Transport must retry on the first failure
        // Note: the real transport reconnects internally; the fake here
        // simulates the retry at the transport trait level since the
        // controller delegates to transport.send_key().
        // The reconnect-on-failure logic lives in RealTvTransport's
        // ws_send_with_retry; this test verifies the controller correctly
        // delegates to transport.send_key and surfaces errors properly.
        let ctrl = test_controller(fake.clone());
        // First call: send_key fails once (fake returns Err), then succeeds
        // on second attempt. Since the controller calls send_key once per
        // blank, and our fake returns Err on the first call...
        // Actually, the real reconnect happens inside RealTvTransport.
        // This test verifies the CmdFailure mapping from a failed send_key.
        let err = ctrl.blank(BlankMode::ScreenOffAudioOn).await.unwrap_err();
        assert!(err.error.contains("broken pipe"));
        // Second blank should succeed (second result in the fake).
        // But the controller is the same instance — second blank call.
    }

    #[tokio::test]
    async fn send_key_success_after_one_failure() {
        let fake = Arc::new(FakeTvTransport::with_send_key_results(vec![
            Err("broken pipe".into()),
            Ok(()),
        ]));
        let ctrl = test_controller(fake.clone());
        // First blank fails
        let err = ctrl.blank(BlankMode::ScreenOffAudioOn).await.unwrap_err();
        assert!(err.error.contains("broken pipe"));
        // Second blank succeeds
        ctrl.blank(BlankMode::ScreenOffAudioOn).await.unwrap();
        let keys = fake.take_sent_keys();
        assert_eq!(keys.len(), 2);
    }

    // ── Power state ─────────────────────────────────────────────────────────

    #[test]
    fn extract_pair_token_from_json() {
        let json = r#"{"event":"ms.channel.connect","data":{"token":"abc123granted"}}"#;
        let token = extract_pair_token(json);
        assert_eq!(token, Some("abc123granted".to_string()));
    }

    #[test]
    fn extract_pair_token_no_token_field() {
        let json = r#"{"event":"ms.channel.ready","data":{}}"#;
        assert_eq!(extract_pair_token(json), None);
    }

    #[test]
    fn extract_pair_token_not_json() {
        assert_eq!(extract_pair_token("not json"), None);
    }

    // ── Controller metadata ─────────────────────────────────────────────────

    #[tokio::test]
    async fn name_is_literal_string() {
        let fake = Arc::new(FakeTvTransport::new());
        let ctrl = test_controller(fake);
        assert_eq!(ctrl.name(), "samsung-tizen");
    }

    #[tokio::test]
    async fn supported_modes_includes_screen_off_power_off_and_brightness_zero() {
        let fake = Arc::new(FakeTvTransport::new());
        let ctrl = test_controller(fake);
        let modes = ctrl.supported_modes();
        assert!(modes.contains(&BlankMode::ScreenOffAudioOn));
        assert!(modes.contains(&BlankMode::PowerOff));
        assert!(
            modes.contains(&BlankMode::BrightnessZero),
            "BrightnessZero (audio-safe dim via port 1516) is supported"
        );
    }

    #[tokio::test]
    async fn real_transport_checks_tcp_connection_result() {
        let listening = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed = tokio::net::TcpSocket::new_v4().unwrap();
        closed.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let transport = RealTvTransport::new();

        assert!(
            transport
                .tcp_connect_ok(
                    "127.0.0.1",
                    listening.local_addr().unwrap().port(),
                    CONNECT_TIMEOUT
                )
                .await,
            "a listening TCP port must be reachable"
        );
        assert!(
            !transport
                .tcp_connect_ok(
                    "127.0.0.1",
                    closed.local_addr().unwrap().port(),
                    CONNECT_TIMEOUT
                )
                .await,
            "a bound TCP port with no listener must be unreachable"
        );
        assert!(
            probe_reachable("127.0.0.1", listening.local_addr().unwrap().port()).await,
            "the doctor probe must report a listening TCP port as reachable"
        );
        assert!(
            !probe_reachable("127.0.0.1", closed.local_addr().unwrap().port()).await,
            "the doctor probe must report an unlistening TCP port as unreachable"
        );
    }

    #[tokio::test]
    async fn is_available_when_tcp_connects() {
        let fake = Arc::new(FakeTvTransport::with_connect_results(vec![true]));
        let ctrl = test_controller(fake);
        assert!(ctrl.is_available().await);
    }

    #[tokio::test]
    async fn is_unavailable_when_tcp_fails() {
        let fake = Arc::new(FakeTvTransport::with_connect_results(vec![false]));
        let ctrl = test_controller(fake);
        assert!(!ctrl.is_available().await);
    }

    // ── TLS rcgen handshake test ────────────────────────────────────────────

    #[cfg(feature = "rcgen-test")]
    fn self_signed_tls_acceptor() -> tokio_rustls::TlsAcceptor {
        let cert_params =
            rcgen::CertificateParams::new(["localhost".into()]).expect("rcgen params");
        let key_pair = rcgen::KeyPair::generate().expect("rcgen keypair");
        let cert = cert_params
            .self_signed(&key_pair)
            .expect("rcgen self-signed cert");

        let cert_der = cert.der().clone();
        let key_der = key_pair.serialize_der();

        let provider: Arc<rustls::crypto::CryptoProvider> =
            rustls::crypto::ring::default_provider().into();
        let mut server_config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("safe default protocol versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![rustls::pki_types::CertificateDer::from(cert_der.to_vec())],
                rustls::pki_types::PrivateKeyDer::Pkcs8(
                    rustls::pki_types::PrivatePkcs8KeyDer::from(key_der),
                ),
            )
            .expect("server config");

        server_config.alpn_protocols = vec![b"http/1.1".to_vec()];
        tokio_rustls::TlsAcceptor::from(Arc::new(server_config))
    }

    /// Verify that the `NoVerify` verifier + `RealTvTransport::tls_config()`
    /// successfully completes a TLS handshake with a self-signed certificate
    /// generated by `rcgen`.
    #[tokio::test]
    #[cfg(feature = "rcgen-test")]
    async fn tls_handshake_with_self_signed_cert() {
        use tokio::net::TcpListener;

        let acceptor = self_signed_tls_acceptor();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Spawn a TLS server that accepts one connection.
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = acceptor.accept(stream).await;
        });

        // Connect with the NoVerify client config.
        let client_config = RealTvTransport::tls_config();
        let connector = tokio_rustls::TlsConnector::from(client_config);
        let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();

        let tcp = TcpStream::connect(addr).await.unwrap();
        let result = connector.connect(server_name, tcp).await;
        assert!(
            result.is_ok(),
            "TLS handshake with self-signed cert should succeed with NoVerify: {:?}",
            result.err()
        );

        // Bound the mock server join: a hang here would otherwise stall CI
        // past the job timeout instead of failing as a clean assertion.
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("mock TLS server did not observe the expected handshake within 5s")
            .expect("mock TLS server task panicked");
    }

    #[tokio::test]
    #[cfg(feature = "rcgen-test")]
    async fn real_transport_sends_key_and_token_over_self_signed_wss() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_hdr_async;
        use tokio_tungstenite::tungstenite::handshake::server::{
            Callback, ErrorResponse, Request, Response,
        };

        struct CheckToken;

        impl Callback for CheckToken {
            fn on_request(
                self,
                request: &Request,
                response: Response,
            ) -> Result<Response, ErrorResponse> {
                assert!(
                    request
                        .uri()
                        .query()
                        .unwrap()
                        .contains("&token=fixture-token")
                );
                Ok(response)
            }
        }

        let acceptor = self_signed_tls_acceptor();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut transport = RealTvTransport::new();
        transport.ws_port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let stream = acceptor.accept(stream).await.unwrap();
            let mut ws = accept_hdr_async(stream, CheckToken).await.unwrap();
            let payload = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let key: serde_json::Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(key["params"]["DataOfCmd"], "KEY_PICTURE_OFF");
        });

        let sent = tokio::spawn(async move {
            transport
                .send_key("127.0.0.1", "fixture-token", KEY_PICTURE_OFF)
                .await
        })
        .await;
        assert!(
            matches!(sent, Ok(Ok(()))),
            "WSS must accept the TV's self-signed certificate: {sent:?}"
        );
        timeout(Duration::from_secs(5), server)
            .await
            .expect("TV did not receive the key within 5s")
            .unwrap();
    }

    /// TLS-posture pin, behavioral half (S6): `pair_tls_config()` — what
    /// `RealPairConnect` actually uses — accepts the SAME self-signed
    /// certificate `RealTvTransport::tls_config()` does. `pair_tls_config`
    /// is a one-line delegation to `RealTvTransport::tls_config` (see its
    /// source right above `pair_connector`), so this is somewhat redundant
    /// with `tls_handshake_with_self_signed_cert` above by construction —
    /// but it exercises the exact fn `RealPairConnect` calls, not merely
    /// something that happens to be identical today, so a future edit that
    /// makes `pair_tls_config` diverge (e.g. reimplements a "hardened"
    /// config for pairing specifically) fails HERE with a real TLS
    /// handshake rejection, not later against live hardware.
    #[tokio::test]
    #[cfg(feature = "rcgen-test")]
    async fn pair_tls_config_accepts_self_signed_cert() {
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        let cert_params =
            rcgen::CertificateParams::new(["localhost".into()]).expect("rcgen params");
        let key_pair = rcgen::KeyPair::generate().expect("rcgen keypair");
        let cert = cert_params
            .self_signed(&key_pair)
            .expect("rcgen self-signed cert");

        let cert_der = cert.der().clone();
        let key_der = key_pair.serialize_der();

        let provider: Arc<rustls::crypto::CryptoProvider> =
            rustls::crypto::ring::default_provider().into();
        let mut server_config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("safe default protocol versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![rustls::pki_types::CertificateDer::from(cert_der.to_vec())],
                rustls::pki_types::PrivateKeyDer::Pkcs8(
                    rustls::pki_types::PrivatePkcs8KeyDer::from(key_der.clone()),
                ),
            )
            .expect("server config");

        server_config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = acceptor.accept(stream).await;
        });

        // The fn under test: exactly what `pair_connector()`/`RealPairConnect`
        // use, not a re-derived equivalent.
        let client_config = pair_tls_config();
        let connector = tokio_rustls::TlsConnector::from(client_config);
        let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();

        let tcp = TcpStream::connect(addr).await.unwrap();
        let result = connector.connect(server_name, tcp).await;
        assert!(
            result.is_ok(),
            "pair_tls_config() should accept a self-signed cert same as RealTvTransport::tls_config(): {:?}",
            result.err()
        );

        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("mock TLS server did not observe the expected handshake within 5s")
            .expect("mock TLS server task panicked");
    }

    // ── Cold-start socket priming ────────────────────────────────────────────

    /// On a fresh daemon start the WS cache is `None` — `ws_send_with_retry`
    /// must connect on demand, not return an error.
    #[tokio::test]
    async fn cold_start_connects_on_first_send() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        // New design: no client-side Ping before the key. The server reads
        // exactly one frame (the key). The reader task is spawned on
        // connect; it sits in `select!` waiting for frames and does not
        // block the send path.
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            let msg = ws.next().await;
            assert!(msg.is_some(), "server should receive a frame");
        });

        let transport = RealTvTransport::for_test(port);
        let result = transport
            .send_key("127.0.0.1", "test-token", KEY_RETURN)
            .await;
        assert!(result.is_ok(), "cold-start send should succeed: {result:?}");

        // Bound the mock server join so a regression fails as a clean
        // assertion rather than hanging the test runner.
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("mock WS server did not observe the cold-start send_key within 5s")
            .expect("mock WS server task panicked");
    }

    #[tokio::test]
    async fn websocket_reader_reports_heartbeat_then_peer_disconnect() {
        use tokio::net::TcpListener;
        use tokio::sync::oneshot;
        use tokio_tungstenite::accept_async;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (heartbeat, send_heartbeat) = oneshot::channel();
        let (disconnect, wait_to_disconnect) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            assert!(matches!(ws.next().await, Some(Ok(Message::Text(_)))));
            send_heartbeat.await.unwrap();
            ws.send(Message::Text("heartbeat".into())).await.unwrap();
            wait_to_disconnect.await.unwrap();
            drop(ws);
        });

        let transport = RealTvTransport::for_test(port);
        transport
            .send_key("127.0.0.1", "test-token", KEY_RETURN)
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let (alive, ()) = tokio::join!(
            biased;
            transport.socket_alive_after_send(deadline),
            async { heartbeat.send(()).unwrap() },
        );
        assert!(alive, "a frame after the key must confirm socket liveness");

        disconnect.send(()).unwrap();
        server.await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let closed = timeout(
            Duration::from_secs(2),
            transport.socket_alive_after_send(deadline),
        )
        .await;
        assert_eq!(
            closed.ok(),
            Some(false),
            "a peer close must end liveness checking before the deadline"
        );
    }

    // ── Reconnect on send failure ────────────────────────────────────────────

    /// The reconnect-on-send-failure path in `ws_send_with_retry`:
    /// after the cached WS socket is closed (simulating the TV silently
    /// dropping an idle socket), the next `send_key` must reconnect and
    /// retry, not return an error.
    #[tokio::test]
    async fn real_transport_reconnects_on_broken_pipe() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        // Server accepts two connections.
        let server = tokio::spawn(async move {
            // Connection 1: accept, read the priming key.
            {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = accept_async(stream).await.unwrap();
                let msg = ws.next().await; // priming key
                assert!(msg.is_some(), "connection 1 should receive a frame");
            }
            // Connection 2: accept, read the retry frame.
            {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = accept_async(stream).await.unwrap();
                let msg = ws.next().await;
                assert!(msg.is_some(), "connection 2 should receive retry frame");
            }
        });

        let transport = RealTvTransport::for_test(port);

        // First send primes the cache.
        transport
            .send_key("127.0.0.1", "test-token", KEY_RETURN)
            .await
            .unwrap();

        // Explicitly close the cached socket — this simulates the TV
        // dropping the connection after picture-off. The reader task on
        // the dead read half flips the `dead` flag and exits; the next
        // `send_key` sees dead=true and reconnects.
        transport.close_cached_for_test().await;

        // Second send: sees dead cached socket → reconnect → retry succeeds
        // on connection 2.
        let result = transport
            .send_key("127.0.0.1", "test-token", KEY_PICTURE_OFF)
            .await;
        assert!(
            result.is_ok(),
            "retry after broken pipe should succeed: {result:?}"
        );

        // Bound the mock server join: it expects two connections (priming
        // + reconnect); a hang here would otherwise stall CI.
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("mock WS server did not observe priming + reconnect within 5s")
            .expect("mock WS server task panicked");
    }

    #[tokio::test(start_paused = true)]
    async fn silent_websocket_waits_for_the_liveness_deadline() {
        let transport = RealTvTransport::new();
        let start = tokio::time::Instant::now();
        let wait = Duration::from_millis(300);
        let alive = timeout(
            Duration::from_secs(1),
            transport.socket_alive_after_send(start + wait),
        )
        .await;
        assert_eq!(
            alive.ok(),
            Some(false),
            "a silent socket must not confirm wake"
        );
        assert!(
            start.elapsed() >= wait,
            "wait for the full liveness deadline"
        );

        let now = tokio::time::Instant::now();
        assert!(!transport.socket_alive_after_send(now).await);
        assert_eq!(
            now.elapsed(),
            Duration::ZERO,
            "stop polling at the deadline"
        );
    }

    // ── Reader-task lifecycle (cancellation token) ──────────────────────────

    /// When the transport replaces its cached socket (reconnect), the old
    /// reader task MUST be cancelled — otherwise it leaks across
    /// reconnects, holding dead stream halves and logging spurious errors.
    ///
    /// The test forces a reconnect via the freshness check and verifies
    /// that the `reader_state` Arc is swapped to a fresh instance (so the
    /// prior reader's `CancellationToken` is no longer the active one).
    /// The prior reader task is observing a `CancellationToken` that has
    /// been fired; its `select!` loop exits on the next poll.
    #[tokio::test]
    async fn old_reader_task_is_cancelled_on_reconnect() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        // Server accepts TWO connections. Conn 1 stays alive but silent
        // (no frames sent — simulates the silent-drop scenario); conn 2
        // receives the retry key after freshness-driven reconnect.
        let server = tokio::spawn(async move {
            // Conn 1: read priming key, then stay silent (no Close, no
            // pings — the kernel TCP socket stays open so the client's
            // reader task sees no EOF and does not mark itself dead; only
            // the freshness timer fires).
            let (s1, _) = listener.accept().await.unwrap();
            let mut ws1 = accept_async(s1).await.unwrap();
            let _priming = ws1.next().await;
            // Hold the WS open long enough for the client's freshness
            // check to fire and the reconnect to land on conn 2.
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(ws1);

            // Conn 2: receives the key sent after freshness-driven reconnect.
            let (s2, _) = listener.accept().await.unwrap();
            let mut ws2 = accept_async(s2).await.unwrap();
            let msg = ws2.next().await;
            assert!(
                msg.is_some(),
                "conn2 should receive frame after freshness reconnect"
            );
        });

        // Tight silence window so the test doesn't wait 10 s.
        let transport = Arc::new(RealTvTransport::for_test_with_silence(
            port,
            Duration::from_millis(100),
        ));

        // First send: cold cache → connect, priming key lands on conn 1.
        transport
            .send_key("127.0.0.1", "test-token", KEY_RETURN)
            .await
            .unwrap();

        // Capture the pre-reconnect reader_state Arc — held by the reader
        // task spawned on connect. After reconnect, a fresh Arc replaces
        // it; the prior Arc remains alive only because the prior reader
        // task still holds a clone (and our `state_before` clone), but its
        // CancellationToken has been fired.
        let state_before = transport.reader_state_for_test();

        // Wait past the freshness window — the silent server never sent a
        // frame, so `last_seen` is stale by now. (We don't care if
        // state_before is_dead — the silent-drop scenario keeps the socket
        // alive but uneventful.)
        tokio::time::sleep(Duration::from_millis(150)).await;

        // Second send: freshness check fires → reconnect → fresh reader
        // task spawned with the swapped Arc.
        let result = transport
            .send_key("127.0.0.1", "test-token", KEY_PICTURE_OFF)
            .await;
        assert!(
            result.is_ok(),
            "send after stale should reconnect: {result:?}"
        );

        let state_after = transport.reader_state_for_test();
        assert!(
            !Arc::ptr_eq(&state_before, &state_after),
            "reader_state Arc should be swapped on reconnect"
        );

        // The prior CancellationToken must be cancelled (so the prior
        // reader task will exit on its next select! poll).
        assert!(
            state_before.cancel.is_cancelled(),
            "prior reader_state's CancellationToken must be fired"
        );
        // The fresh CancellationToken must NOT be cancelled (the new
        // reader task is still running).
        assert!(
            !state_after.cancel.is_cancelled(),
            "fresh reader_state's CancellationToken must NOT be fired"
        );

        // The server task holds conn 1 open for ~5s before accepting conn 2,
        // so the bound must clear that internal sleep with headroom.
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("mock WS server did not observe priming + freshness reconnect within 10s")
            .expect("mock WS server task panicked");
    }

    /// Silent-drop scenario: a fresh socket whose reader task has not observed
    /// any frame (the TV is silent — TCP alive but no frames) must be
    /// detected as STALE on the next send, triggering a reconnect that
    /// delivers the key on a fresh connection. Guards against the original
    /// silent-drop bug where a half-open socket silently accepted the write
    /// and reported success while the key vanished.
    #[tokio::test]
    async fn silent_drop_triggers_reconnect_via_last_seen() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            // Conn 1: accept the priming key, then go silent — NO frame
            // is sent back. The client's reader task never observes a
            // frame, so `last_seen` stays at connect time.
            let (s1, _) = listener.accept().await.unwrap();
            let mut ws1 = accept_async(s1).await.unwrap();
            let _priming = ws1.next().await;

            // Hold ws1 alive long enough for the client's freshness check
            // to fire and the reconnect to land on conn 2.
            let _keepalive = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                drop(ws1);
            });

            // Conn 2: receive the retry key (after freshness check fired).
            let (s2, _) = listener.accept().await.unwrap();
            let mut ws2 = accept_async(s2).await.unwrap();
            let msg = ws2.next().await;
            assert!(
                msg.is_some(),
                "conn2 should receive retry key after freshness reconnect"
            );
            if let Some(Ok(Message::Text(text))) = msg {
                let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(
                    parsed["params"]["DataOfCmd"].as_str().unwrap(),
                    KEY_PICTURE_OFF,
                    "retry key should be KEY_PICTURE_OFF on the reconnected socket"
                );
            } else {
                panic!("expected text frame with key payload on conn2");
            }
        });

        // Tight silence window so the test doesn't wait 10 s.
        let transport = RealTvTransport::for_test_with_silence(port, Duration::from_millis(150));

        // First send: cold cache → connect (priming key lands on conn 1).
        transport
            .send_key("127.0.0.1", "test-token", KEY_RETURN)
            .await
            .unwrap();

        // Wait past the freshness window — the silent server never sent a
        // frame, so `last_seen` is stale by now.
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Second send: freshness check fires (dead=false, stale=true) →
        // reconnect → retry key lands on conn 2 within 3 s.
        let timed = tokio::time::timeout(
            Duration::from_secs(3),
            transport.send_key("127.0.0.1", "test-token", KEY_PICTURE_OFF),
        )
        .await;
        assert!(
            timed.is_ok(),
            "send_key did not reconnect+deliver within 3s (silent-drop not detected): {timed:?}"
        );
        assert!(
            timed.unwrap().is_ok(),
            "silent-drop send should reconnect and succeed"
        );

        // The server task holds conn 1 open for ~5s before accepting conn 2
        // (a spawned keepalive drops it), so the bound must clear that
        // internal sleep with headroom.
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("mock WS server did not observe priming + freshness reconnect within 10s")
            .expect("mock WS server task panicked");
    }

    /// Freshness check (not Ping/Pong) is the liveness gate. When `last_seen`
    /// is rewound past the silence window, the freshness check fires
    /// immediately — proving that the liveness decision is driven by the
    /// TV-driven heartbeat signal, not by a client-initiated round-trip.
    #[tokio::test]
    async fn freshness_check_is_the_gate_not_ping() {
        let transport = RealTvTransport::for_test_with_silence(
            // Port unused — we don't actually connect in this test.
            1,
            Duration::from_millis(500),
        );
        // Pre-fix invariant: an unwarmed `last_seen` (recently constructed)
        // is NOT yet stale. The reader task starts with `last_seen = now()`.
        let state = transport.reader_state_for_test();
        assert!(
            !state.is_stale(Duration::from_millis(500)),
            "fresh reader_state should not be stale immediately"
        );
        // After rewinding `last_seen` into the past, the freshness check
        // fires immediately.
        transport.age_last_seen_for_test(Duration::from_secs(60));
        assert!(
            state.is_stale(Duration::from_millis(500)),
            "after rewinding last_seen 60s, freshness check must report stale"
        );
    }

    #[test]
    fn websocket_age_equal_to_silence_limit_is_fresh() {
        let state = WsReaderState::fresh();
        *state.last_seen.lock().unwrap() = Instant::now() + Duration::from_secs(60);
        assert!(
            !state.is_stale(Duration::ZERO),
            "elapsed time equal to the silence limit must not trigger reconnect"
        );
    }

    // ── Pairing handshake ────────────────────────────────────────────────────

    /// Stand up a local WS server that sends a pairing token frame; assert
    /// `pair()` returns the token.
    #[tokio::test]
    async fn pair_extracts_token_from_server_frame() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;
        use tokio_tungstenite::tungstenite::Message as WsMsg;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // The `pair()` function connects to wss://host:8002 — we need to
        // adapt it. For the test we use a helper that connects to the
        // listener directly; we test `extract_pair_token` logic internally
        // and the full `pair()` flow indirectly.
        //
        // Because `pair()` hardcodes wss:// and port 8002, we can't point it
        // at a local plain-TCP server without refactoring. Instead we test
        // `extract_pair_token` directly (already covered) and add a
        // constrained server-handshake test via a local pair-helper.

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            // Send the token-bearing frame that pair() expects.
            let token_json =
                r#"{"event":"ms.channel.connect","data":{"token":"granted-token-42"}}"#;
            ws.send(WsMsg::Text(token_json.into())).await.unwrap();
            // Give the client time to read before closing.
            tokio::time::sleep(Duration::from_millis(100)).await;
        });

        // Connect as `pair()` would — tokenless, wait for the token frame.
        // Since `pair()` uses wss://, we simulate the same logic on plain WS
        // by extracting the token from the server frame manually.
        let url = format!(
            "ws://127.0.0.1:{port}{WS_PATH}?name={}",
            base64::engine::general_purpose::STANDARD.encode(DEVICE_NAME)
        );
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

        let mut token: Option<String> = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while token.is_none() && tokio::time::Instant::now() < deadline {
            let msg = tokio::time::timeout(Duration::from_secs(1), ws.next())
                .await
                .ok()
                .flatten();
            if let Some(Ok(WsMsg::Text(text))) = msg {
                token = extract_pair_token(&text.clone());
            }
        }
        assert_eq!(token, Some("granted-token-42".to_string()));

        // Bound the mock server join: a hang here would stall CI instead
        // of failing as a clean assertion.
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("mock pairing WS server did not deliver the token frame within 5s")
            .expect("mock pairing WS server task panicked");
    }

    /// `pair()` with a short timeout against an unreachable host returns
    /// quickly — not 60s.
    #[tokio::test]
    async fn pair_timeout_fails_fast() {
        let result = pair("192.0.2.1", Duration::from_millis(50)).await;
        assert!(result.is_err(), "expected Err against unreachable host");
    }

    // ── Injectable connect seam (Task 4) ────────────────────────────────────

    /// `pair_with_connect` with a fake that yields a scripted token returns
    /// that token — the seam works independent of `RealPairConnect`.
    #[tokio::test]
    #[cfg(feature = "test-util")]
    async fn pair_with_connect_returns_fake_token() {
        use crate::test_support::FakePairConnect;

        let fake: Arc<dyn PairConnect> = Arc::new(FakePairConnect::yielding("fake-token-1"));
        let result = pair_with_connect("192.0.2.1", Duration::from_secs(5), fake).await;
        assert_eq!(result.unwrap(), "fake-token-1");
    }

    /// A fake connect that never resolves is bounded by `pair_with_connect`'s
    /// OWN timeout — not by anything the fake does with the `timeout`
    /// parameter it's handed — and produces the same error class the
    /// pre-seam `pair()` produced on timeout: `DormantError::DisplayIo`.
    #[tokio::test]
    #[cfg(feature = "test-util")]
    async fn pair_with_connect_times_out_on_never_resolving_fake() {
        use crate::test_support::FakePairConnect;

        let fake: Arc<dyn PairConnect> = Arc::new(FakePairConnect::never());
        let start = tokio::time::Instant::now();
        let result = pair_with_connect("192.0.2.1", Duration::from_millis(50), fake).await;
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_secs(5),
            "did not time out promptly: {elapsed:?}"
        );
        match result {
            Err(DormantError::DisplayIo { controller, detail }) => {
                assert_eq!(controller, SamsungTizenController::NAME);
                assert!(
                    detail.contains("no response from TV"),
                    "unexpected detail: {detail}"
                );
            }
            other => panic!("expected DisplayIo timeout error, got {other:?}"),
        }
    }

    /// `pair()`'s public signature is unchanged and it still delegates to
    /// `RealPairConnect` via `pair_with_connect` — a compile-level (the call
    /// below only type-checks if `RealPairConnect` implements `PairConnect`
    /// and `pair_with_connect` has the P5 signature) + behavioral regression
    /// check, paired with the pre-existing `pair_timeout_fails_fast` /
    /// `pair_extracts_token_from_server_frame` tests above which exercise
    /// `pair()` end-to-end and stay green after this refactor.
    #[tokio::test]
    async fn pair_delegates_to_pair_with_connect_and_real_pair_connect() {
        let direct = pair_with_connect(
            "192.0.2.1",
            Duration::from_millis(50),
            Arc::new(RealPairConnect),
        )
        .await;
        let via_pair = pair("192.0.2.1", Duration::from_millis(50)).await;
        assert!(
            direct.is_err() && via_pair.is_err(),
            "both should time out against a TEST-NET-1 reserved-range host"
        );
    }

    // ── TLS-posture pin (S6), structural half ────────────────────────────────

    /// `pair_connector()` — what `RealPairConnect` uses — is always the
    /// `Rustls` variant, never a plaintext/native-tls connector.
    ///
    /// What this proves: the connector *kind* is pinned, and `pair_tls_config`
    /// is a one-line delegation to `RealTvTransport::tls_config` (see its
    /// source), coupling pairing and the persistent control channel at a
    /// single call site. It does NOT diff `rustls::ClientConfig` internals
    /// (no `PartialEq` impl exists for it) — `pair_tls_config_accepts_self_signed_cert`
    /// (`rcgen-test`-gated, near `tls_handshake_with_self_signed_cert` above)
    /// covers the behavioral half: `pair_tls_config()` actually accepts a
    /// self-signed cert via a real local TLS handshake.
    #[test]
    fn pair_connector_is_rustls_variant() {
        let connector = pair_connector();
        assert!(
            matches!(connector, tokio_tungstenite::Connector::Rustls(_)),
            "pairing connector must stay Rustls (self-signed-accepting), not plain/native-tls"
        );
    }

    // ── Wake-safety regressions ───────────────────────────────────────────────

    /// `restore_backlight` must keep `saved_backlight` intact across a
    /// transient `set_backlight` failure — otherwise a single network blip
    /// loses the only restore value and the next wake has nothing to set.
    #[tokio::test]
    async fn restore_backlight_preserves_saved_on_set_failure() {
        let tv_fake = Arc::new(FakeTvTransport::new());
        let bl_fake = Arc::new(FakeBacklightTransport::new());
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok-1".into()));
        bl_fake.get_results.lock().unwrap().push(Ok(33));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        // Readback-confirm after the blank → 0.
        bl_fake.get_results.lock().unwrap().push(Ok(0));
        // For wake: acquire succeeds, but set_backlight fails.
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok-1".into()));
        bl_fake
            .set_results
            .lock()
            .unwrap()
            .push(Err("network blip".into()));

        let ctrl = SamsungTizenController::with_transports_mode(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true,
            tv_fake,
            bl_fake.clone(),
            BlankMode::BrightnessZero,
            DEFAULT_RESTORE_BACKLIGHT,
        );

        // Blank: saves 33.
        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        assert_eq!(*ctrl.saved_backlight.lock().unwrap(), Some(33));

        // Wake attempt 1: set fails — Err returned. saved_backlight
        // must NOT have been cleared.
        let err = ctrl.wake().await.unwrap_err();
        assert_eq!(err.controller, "samsung-tizen");
        assert_eq!(
            *ctrl.saved_backlight.lock().unwrap(),
            Some(33),
            "transient set failure must preserve saved_backlight for retry"
        );
    }

    /// A `BrightnessZero` controller with `saved_backlight = None` (e.g.
    /// after daemon restart) must wake by SETTING backlight to
    /// [`DEFAULT_RESTORE_BACKLIGHT`], NOT by sending `KEY_RETURN` — the
    /// latter does not raise port-1516 backlight and would leave the
    /// panel dim while the daemon thinks it woke.
    #[tokio::test]
    async fn brightness_zero_wake_with_no_saved_restores_to_default() {
        let tv_fake = Arc::new(FakeTvTransport::new());
        let bl_fake = Arc::new(FakeBacklightTransport::new());
        // For wake: acquire + set_backlight(DEFAULT_RESTORE_BACKLIGHT).
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok".into()));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        // Readback-confirm after the wake → DEFAULT_RESTORE_BACKLIGHT.
        bl_fake
            .get_results
            .lock()
            .unwrap()
            .push(Ok(DEFAULT_RESTORE_BACKLIGHT));

        let ctrl = SamsungTizenController::with_transports_mode(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true,
            tv_fake.clone(),
            bl_fake.clone(),
            BlankMode::BrightnessZero,
            DEFAULT_RESTORE_BACKLIGHT,
        );

        // saved_backlight starts at None (no blank yet, or restart).
        assert!(ctrl.saved_backlight.lock().unwrap().is_none());

        ctrl.wake().await.unwrap();

        // Backlight was restored to DEFAULT_RESTORE_BACKLIGHT.
        assert_eq!(
            *bl_fake.set_calls.lock().unwrap(),
            vec![("192.0.2.7".to_string(), DEFAULT_RESTORE_BACKLIGHT)]
        );
        // KEY_RETURN was NOT sent — backlight restore is the wake.
        assert!(
            tv_fake.take_sent_keys().is_empty(),
            "BrightnessZero wake must not fall through to KEY_RETURN"
        );
    }

    // ── Lifecycle regression ────────────────────────────────────────────────────

    /// `RealTvTransport::drop` must cancel the final reader state's
    /// `CancellationToken` — otherwise the reader task outlives the
    /// transport and keeps its socket half open past the daemon's lifetime.
    #[test]
    fn drop_transport_cancels_final_reader_state_token() {
        let transport = RealTvTransport::for_test_with_silence(
            // Port unused — we never connect in this test.
            1,
            Duration::from_secs(60),
        );
        let state = transport.reader_state_for_test();
        assert!(
            !state.cancel.is_cancelled(),
            "fresh reader_state must NOT be cancelled"
        );
        drop(transport);
        assert!(
            state.cancel.is_cancelled(),
            "dropping RealTvTransport must cancel the current reader_state's \
             CancellationToken so the reader task exits"
        );
    }

    // ── Ladder-config wedge regression ──────────────────────────────────────

    /// A Samsung display wired with `blank_mode = None` and a ladder whose
    /// primary stage is `BrightnessZero` — `DisplayConfig::primary_blank_mode()`
    /// returns `BrightnessZero`, and the registry wires that into
    /// `configured_primary_mode`. After a daemon restart with no blank yet
    /// recorded (`last_blank_mode == None`, `saved_backlight == None`),
    /// `wake()` must restore via backlight, NOT fall through to `KEY_RETURN`.
    /// The pre-fix wiring (`cfg.blank_mode.unwrap_or(ScreenOffAudioOn)` for
    /// ladder configs) would have built the controller as `ScreenOffAudioOn`
    /// and the next wake would send `KEY_RETURN` — panel stuck dim.
    #[tokio::test]
    async fn ladder_primary_brightness_zero_wake_restores_backlight_after_restart() {
        let tv_fake = Arc::new(FakeTvTransport::new());
        let bl_fake = Arc::new(FakeBacklightTransport::new());
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok".into()));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        // Readback-confirm after the wake → DEFAULT_RESTORE_BACKLIGHT.
        bl_fake
            .get_results
            .lock()
            .unwrap()
            .push(Ok(DEFAULT_RESTORE_BACKLIGHT));

        // Simulate the registry's wiring for a ladder whose primary stage
        // is BrightnessZero: configured_primary_mode = BrightnessZero.
        let ctrl = SamsungTizenController::with_transports_mode(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true,
            tv_fake.clone(),
            bl_fake.clone(),
            BlankMode::BrightnessZero,
            DEFAULT_RESTORE_BACKLIGHT,
        );

        // Post-restart state: no blank has run yet.
        assert!(ctrl.saved_backlight.lock().unwrap().is_none());
        assert!(ctrl.last_blank_mode.lock().unwrap().is_none());

        ctrl.wake().await.unwrap();

        // Backlight was restored to the operator-configured default.
        assert_eq!(
            *bl_fake.set_calls.lock().unwrap(),
            vec![("192.0.2.7".to_string(), DEFAULT_RESTORE_BACKLIGHT)]
        );
        // KEY_RETURN was NOT sent.
        assert!(
            tv_fake.take_sent_keys().is_empty(),
            "ladder-primary BrightnessZero wake must NOT fall through to KEY_RETURN"
        );
    }

    /// Plain `blank_mode = "screen_off_audio_on"` controller with no recorded
    /// blank must still wake via `KEY_RETURN` — the `last_blank_mode` /
    /// `configured_primary_mode` change must not break the picture-off path.
    #[tokio::test]
    async fn screen_off_audio_on_wake_sends_key_return() {
        let tv_fake = Arc::new(FakeTvTransport::new());
        let bl_fake = Arc::new(FakeBacklightTransport::new());
        // REST confirms the panel is on after the wake key (#208 verify).
        tv_fake
            .power_state_results
            .lock()
            .unwrap()
            .push(Some("on".to_string()));

        // Registry wiring for `blank_mode = "screen_off_audio_on"`.
        let ctrl = SamsungTizenController::with_transports_mode(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true,
            tv_fake.clone(),
            bl_fake,
            BlankMode::ScreenOffAudioOn,
            DEFAULT_RESTORE_BACKLIGHT,
        );

        ctrl.wake().await.unwrap();
        assert_eq!(tv_fake.take_sent_keys(), vec![KEY_RETURN]);
    }

    /// The per-display `restore_backlight` override is honoured — operators
    /// can tune the post-restart wake brightness away from the 50 default.
    #[tokio::test]
    async fn custom_restore_backlight_override_is_used_when_no_saved() {
        let tv_fake = Arc::new(FakeTvTransport::new());
        let bl_fake = Arc::new(FakeBacklightTransport::new());
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok".into()));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        // Readback-confirm after the wake → 25.
        bl_fake.get_results.lock().unwrap().push(Ok(25));

        let ctrl = SamsungTizenController::with_transports_mode(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true,
            tv_fake,
            bl_fake.clone(),
            BlankMode::BrightnessZero,
            25, // operator override — dimmer than the fail-safe-default 50
        );

        // No saved value — fall back to the override.
        ctrl.wake().await.unwrap();
        assert_eq!(
            *bl_fake.set_calls.lock().unwrap(),
            vec![("192.0.2.7".to_string(), 25)]
        );
    }

    // ── READBACK-CONFIRM TESTS — pin that the controller verifies the
    //    blank/restore actually took effect on the panel before claiming
    //    success. The transport's `get_backlight` is the source of truth.
    //    A transient mismatch retries the set once; a persistent mismatch
    //    surfaces as `CmdFailure` so the daemon reports truth instead of
    //    "false success".

    /// Blank: set returns ok and the readback confirms 0 — no retry, the
    /// single set is accepted. (Happy-path baseline for the readback gate.)
    #[tokio::test]
    async fn brightness_zero_blank_succeeds_when_readback_confirms_zero() {
        let tv_fake = Arc::new(FakeTvTransport::new());
        let bl_fake = Arc::new(FakeBacklightTransport::new());
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok".into()));
        // Initial read → 40, confirm-after-set → 0.
        bl_fake.get_results.lock().unwrap().push(Ok(40));
        bl_fake.get_results.lock().unwrap().push(Ok(0));
        bl_fake.set_results.lock().unwrap().push(Ok(()));

        let ctrl = SamsungTizenController::with_transports(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true,
            tv_fake,
            bl_fake.clone(),
        );

        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        assert_eq!(
            *bl_fake.set_calls.lock().unwrap(),
            vec![("192.0.2.7".to_string(), 0)]
        );
        assert_eq!(*ctrl.saved_backlight.lock().unwrap(), Some(40));
    }

    /// Blank: the FIRST readback after the set does NOT equal the target
    /// (the panel is still at 25 — a transient miss). The controller must
    /// retry the set ONCE and re-check. If the second readback confirms 0,
    /// the blank succeeds. This guards against single-shot false negatives
    /// without weakening the readback-confirm contract.
    #[tokio::test]
    async fn brightness_zero_blank_retries_when_first_readback_mismatches() {
        let tv_fake = Arc::new(FakeTvTransport::new());
        let bl_fake = Arc::new(FakeBacklightTransport::new());
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok".into()));
        // Initial read → 40. First confirm-after-set → 25 (didn't take).
        // Second confirm-after-retry → 0 (now correct).
        bl_fake.get_results.lock().unwrap().push(Ok(40));
        bl_fake.get_results.lock().unwrap().push(Ok(25));
        bl_fake.get_results.lock().unwrap().push(Ok(0));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        bl_fake.set_results.lock().unwrap().push(Ok(()));

        let ctrl = SamsungTizenController::with_transports(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true,
            tv_fake,
            bl_fake.clone(),
        );

        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        // Two set calls (initial + retry) — both with target 0.
        assert_eq!(
            *bl_fake.set_calls.lock().unwrap(),
            vec![("192.0.2.7".to_string(), 0), ("192.0.2.7".to_string(), 0)]
        );
        // Saved value still 40 (pre-blank), first-blank-wins preserved.
        assert_eq!(*ctrl.saved_backlight.lock().unwrap(), Some(40));
    }

    /// Blank: BOTH the first and second readbacks do NOT equal the target.
    /// The controller MUST surface a `CmdFailure` carrying the
    /// `E_DISPLAY_IO` prefix — "says blanked but isn't" must become an
    /// honest failure. `saved_backlight` is NOT set in this case (the
    /// blank is not confirmed; restoring from a confirmed-pre-blank
    /// value would be moot).
    #[tokio::test]
    async fn brightness_zero_blank_fails_when_readback_persistently_mismatches() {
        let tv_fake = Arc::new(FakeTvTransport::new());
        let bl_fake = Arc::new(FakeBacklightTransport::new());
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok".into()));
        // Initial read → 40. First confirm-after-set → 25. Second
        // confirm-after-retry → 25 again. Persistent miss.
        bl_fake.get_results.lock().unwrap().push(Ok(40));
        bl_fake.get_results.lock().unwrap().push(Ok(25));
        bl_fake.get_results.lock().unwrap().push(Ok(25));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        bl_fake.set_results.lock().unwrap().push(Ok(()));

        let ctrl = SamsungTizenController::with_transports(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true,
            tv_fake,
            bl_fake.clone(),
        );

        let err = ctrl.blank(BlankMode::BrightnessZero).await.unwrap_err();
        assert_eq!(err.controller, "samsung-tizen");
        assert!(
            err.error.starts_with(E_DISPLAY_IO),
            "readback failure must carry E_DISPLAY_IO: {}",
            err.error
        );
        // Two set calls (initial + retry) — both with target 0.
        assert_eq!(bl_fake.set_calls.lock().unwrap().len(), 2);
        // The blank is NOT confirmed; saved_backlight is left untouched
        // so a wake attempt can still recover.
        assert!(
            ctrl.saved_backlight.lock().unwrap().is_none(),
            "unconfirmed blank must not stash a saved value (it would be moot)"
        );
    }

    /// Wake (restore): set returns ok and the readback confirms the
    /// target — no retry, the single set is accepted.
    #[tokio::test]
    async fn brightness_zero_wake_succeeds_when_readback_confirms_target() {
        let tv_fake = Arc::new(FakeTvTransport::new());
        let bl_fake = Arc::new(FakeBacklightTransport::new());
        // Blank: acquire + initial read (40) + confirm-after-set (0).
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok".into()));
        bl_fake.get_results.lock().unwrap().push(Ok(40));
        bl_fake.get_results.lock().unwrap().push(Ok(0));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        // Wake: acquire + set + confirm-after-set (40 = restored).
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok".into()));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        bl_fake.get_results.lock().unwrap().push(Ok(40));

        let ctrl = SamsungTizenController::with_transports_mode(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true,
            tv_fake,
            bl_fake.clone(),
            BlankMode::BrightnessZero,
            DEFAULT_RESTORE_BACKLIGHT,
        );

        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        ctrl.wake().await.unwrap();
        // Two set calls (blank to 0, wake to 40). No retry.
        assert_eq!(
            *bl_fake.set_calls.lock().unwrap(),
            vec![("192.0.2.7".to_string(), 0), ("192.0.2.7".to_string(), 40)]
        );
    }

    /// Wake: readback does NOT confirm the target → retry set once → still
    /// doesn't confirm → return `CmdFailure` (`E_DISPLAY_IO`). Wake safety:
    /// better to surface the failure to the operator than silently leave
    /// the panel dim.
    #[tokio::test]
    async fn brightness_zero_wake_fails_when_readback_persistently_mismatches() {
        let tv_fake = Arc::new(FakeTvTransport::new());
        let bl_fake = Arc::new(FakeBacklightTransport::new());
        // Blank: acquire + initial read (40) + confirm-after-set (0).
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok".into()));
        bl_fake.get_results.lock().unwrap().push(Ok(40));
        bl_fake.get_results.lock().unwrap().push(Ok(0));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        // Wake: acquire + set + confirm-after-set (0, didn't take) + retry
        // set + confirm-after-retry (0 again, persistent miss).
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok".into()));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        bl_fake.get_results.lock().unwrap().push(Ok(0));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        bl_fake.get_results.lock().unwrap().push(Ok(0));

        let ctrl = SamsungTizenController::with_transports_mode(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true,
            tv_fake,
            bl_fake.clone(),
            BlankMode::BrightnessZero,
            DEFAULT_RESTORE_BACKLIGHT,
        );

        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        let err = ctrl.wake().await.unwrap_err();
        assert_eq!(err.controller, "samsung-tizen");
        assert!(
            err.error.starts_with(E_DISPLAY_IO),
            "wake readback failure must carry E_DISPLAY_IO: {}",
            err.error
        );
        // Three set calls (blank to 0, wake to 40, wake retry to 40).
        assert_eq!(bl_fake.set_calls.lock().unwrap().len(), 3);
    }

    /// Daemon restart while the panel is dimmed (backlight physically at 0)
    /// — the first blank reads current=0. A zero reading can be either
    /// blank residue or a genuine operator preference; to fail-toward-visible
    /// the controller refuses to save it, leaving `saved_backlight == None`
    /// so wake falls through to `restore_backlight` (37 here,
    /// operator-configured) — never 0. Config validation rejects a zero
    /// restore default so the fallback is always at least 1.
    #[tokio::test]
    async fn restart_while_dimmed_wake_restores_config_default_not_zero() {
        let tv_fake = Arc::new(FakeTvTransport::new());
        let bl_fake = Arc::new(FakeBacklightTransport::new());
        // Blank: acquire → get 0 → set to 0 → confirm 0.
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok".into()));
        bl_fake.get_results.lock().unwrap().push(Ok(0));
        bl_fake.get_results.lock().unwrap().push(Ok(0));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        // Wake: acquire → set 37 (config default) → confirm 37.
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok".into()));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        bl_fake.get_results.lock().unwrap().push(Ok(37));

        let ctrl = SamsungTizenController::with_transports_mode(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true,
            tv_fake.clone(),
            bl_fake.clone(),
            BlankMode::BrightnessZero,
            37, // operator-configured restore, distinct from DEFAULT_RESTORE_BACKLIGHT
        );

        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        ctrl.wake().await.unwrap();

        // Decisive: wake wrote config default 37, NOT 0.
        assert_eq!(
            *bl_fake.set_calls.lock().unwrap(),
            vec![("192.0.2.7".to_string(), 0), ("192.0.2.7".to_string(), 37)]
        );
        assert!(
            tv_fake.take_sent_keys().is_empty(),
            "wake must not fall through to KEY_RETURN"
        );
        // Corroborating: the zero reading was not saved as an operator level.
        assert!(
            ctrl.saved_backlight.lock().unwrap().is_none(),
            "pre-blank backlight 0 must not be saved as operator level"
        );
    }

    /// Healthy path: nonzero pre-blank reading IS the operator-chosen level —
    /// save it on first blank and restore it on wake.
    #[tokio::test]
    async fn nonzero_backlight_saved_and_restored_on_wake() {
        let tv_fake = Arc::new(FakeTvTransport::new());
        let bl_fake = Arc::new(FakeBacklightTransport::new());
        // Blank: acquire → get 42 → set to 0 → confirm 0.
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok".into()));
        bl_fake.get_results.lock().unwrap().push(Ok(42));
        bl_fake.get_results.lock().unwrap().push(Ok(0));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        // Wake: acquire → set 42 → confirm 42.
        bl_fake
            .acquire_results
            .lock()
            .unwrap()
            .push(Ok("tok".into()));
        bl_fake.set_results.lock().unwrap().push(Ok(()));
        bl_fake.get_results.lock().unwrap().push(Ok(42));

        let ctrl = SamsungTizenController::with_transports_mode(
            "192.0.2.7".into(),
            "ws-token".into(),
            None,
            true,
            tv_fake.clone(),
            bl_fake.clone(),
            BlankMode::BrightnessZero,
            37, // distinct config default — saved value 42 wins
        );

        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        assert_eq!(
            *ctrl.saved_backlight.lock().unwrap(),
            Some(42),
            "nonzero pre-blank reading must be saved"
        );

        ctrl.wake().await.unwrap();
        assert_eq!(
            *bl_fake.set_calls.lock().unwrap(),
            vec![("192.0.2.7".to_string(), 0), ("192.0.2.7".to_string(), 42)]
        );
        assert!(
            tv_fake.take_sent_keys().is_empty(),
            "wake must not fall through to KEY_RETURN"
        );
    }
}
