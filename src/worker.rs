//! Background Tokio WebSocket worker for the OBS audio filter.
//!
//! Owns the network lifecycle completely off the OBS audio thread:
//! - connects to `/overlay/ws` with `Authorization: Bearer <token>` and
//!   `Sec-WebSocket-Protocol: gstring-overlay` (token never in the URL);
//! - sends `hello` with `sample_rate: 16000` and `resume` session id;
//! - streams 20–100 ms PCM binary frames from the bounded channel;
//! - syncs mute state immediately so OBS mute closes the Soniox stream;
//! - handles pings, reconnect backoff with jitter, and fatal server verdicts.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, mpsc, watch};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{self, Message};

use crate::audio::{InputIssue, TARGET_SAMPLE_RATE};
use crate::config::{ConnectionConfig, fatal_verdict_message};

/// Capture timestamp survives a stalled socket writer.
pub(crate) type AudioFrame = (std::time::Instant, Bytes);

const BASE_BACKOFF_MS: u64 = 500;
const MAX_BACKOFF_MS: u64 = 15_000;
const PING_INTERVAL: Duration = Duration::from_secs(20);
const PING_TIMEOUT: Duration = Duration::from_secs(30);
/// Bounded shutdown close timeout so a stalled TCP connection can never freeze
/// OBS when removing the filter or closing OBS.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// Match the server's 64 KiB frame/message cap so a hostile or misconfigured
/// server cannot push multi-megabyte frames into the OBS process.
const MAX_WS_MESSAGE_BYTES: usize = 64 * 1024;

/// Lock-free runtime flags updated directly by OBS's real-time audio thread
/// (`filter_audio`) without taking any mutex, cloning settings, or parsing URLs.
pub struct RuntimeSignals {
    pub enabled: AtomicBool,
    origin: tokio::time::Instant,
    test_until: std::sync::atomic::AtomicU64,
    test_ok: AtomicBool,
    pub(crate) input_issue: std::sync::atomic::AtomicU8,
    pub muted: AtomicBool,
    pub changed: Notify,
    #[cfg(windows)]
    pub pair: Mutex<Option<ConnectionConfig>>,
}

impl Default for RuntimeSignals {
    fn default() -> Self {
        Self {
            enabled: AtomicBool::new(true),
            origin: tokio::time::Instant::now(),
            test_until: std::sync::atomic::AtomicU64::new(0),
            test_ok: AtomicBool::new(false),
            input_issue: std::sync::atomic::AtomicU8::new(0),
            muted: AtomicBool::new(false),
            changed: Notify::new(),
            #[cfg(windows)]
            pair: Mutex::new(None),
        }
    }
}

impl RuntimeSignals {
    pub fn set_test(&self, active: bool) {
        let end = if active {
            self.origin.elapsed().as_millis() as u64 + 30_000
        } else {
            0
        };
        self.input_issue.store(0, Ordering::Relaxed);
        self.test_ok.store(false, Ordering::Release);
        self.test_until.store(end, Ordering::Release);
        self.changed.notify_one();
    }
    fn remaining_ms(&self) -> u64 {
        self.test_until
            .load(Ordering::Acquire)
            .saturating_sub(self.origin.elapsed().as_millis() as u64)
    }
    pub fn testing(&self) -> bool {
        self.remaining_ms() > 0
    }

    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    /// Update enabled/muted from the real-time audio thread and wake the worker
    /// only when a flag actually changed.
    pub fn update_from_audio_thread(&self, enabled: bool, muted: bool) {
        let prev_enabled = self.enabled.swap(enabled, Ordering::Relaxed);
        let prev_muted = self.muted.swap(muted, Ordering::Relaxed);
        if prev_enabled != enabled || prev_muted != muted {
            self.changed.notify_one();
        }
    }
}

/// Severity shown in OBS's read-only status info widget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusTone {
    Normal,
    Warning,
    Error,
}

/// Live status reported back to OBS Filter Properties.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerStatus {
    pub tone: StatusTone,
    pub text: String,
}

impl WorkerStatus {
    pub fn normal(text: impl Into<String>) -> Self {
        Self {
            tone: StatusTone::Normal,
            text: text.into(),
        }
    }

    pub fn warning(text: impl Into<String>) -> Self {
        Self {
            tone: StatusTone::Warning,
            text: text.into(),
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            tone: StatusTone::Error,
            text: text.into(),
        }
    }
}

/// Desired worker state driven by OBS filter settings + frontend events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesiredState {
    /// Parsed connection target, or an error string explaining what is missing.
    pub connection: Result<ConnectionConfig, String>,
    /// True when the filter is enabled and `CaptureMode` allows capturing.
    pub active: bool,
    /// Why capture is paused when `active == false`.
    pub inactive_reason: String,
    /// Incremented by the "Reconnect now" button to clear a fatal latch.
    pub reconnect_nonce: u64,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CaptureIn<'a> {
    Check {
        screen: Option<String>,
    },
    GuestHello {
        sample_rate: u32,
    },
    Hello {
        sample_rate: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        resume: Option<&'a str>,
    },
    Mute {
        muted: bool,
    },
    Stop,
    Ping,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServerOut {
    Check {
        audio: bool,
        recognized: bool,
        rendered: bool,
        displays: u32,
    },
    Snapshot {
        session: Option<String>,
        status: String,
    },
    Status {
        session: Option<String>,
        status: String,
    },
    Error {
        code: String,
        message: String,
    },
    #[serde(other)]
    Other,
}

enum SessionOutcome {
    /// Desired state changed (e.g. stopped, key changed, or shutting down).
    ControlChanged,
    /// Transient disconnect — retry with backoff.
    Retry { status: WorkerStatus },
    /// Terminal refusal (401/403 or fatal server verdict) — stop retrying until
    /// settings change or user clicks Reconnect.
    Fatal { status: WorkerStatus },
}

pub type StatusCallback = Arc<dyn Fn(&WorkerStatus) + Send + Sync>;

pub struct StatusSink {
    current: Mutex<WorkerStatus>,
    on_change: StatusCallback,
}

impl StatusSink {
    pub fn new(initial: WorkerStatus, on_change: StatusCallback) -> Self {
        Self {
            current: Mutex::new(initial),
            on_change,
        }
    }

    pub fn set(&self, next: WorkerStatus) {
        let changed = match self.current.lock() {
            Ok(mut guard) => {
                if *guard == next {
                    false
                } else {
                    *guard = next.clone();
                    true
                }
            }
            Err(_) => false,
        };
        if changed {
            (self.on_change)(&next);
        }
    }

    pub fn get(&self) -> WorkerStatus {
        self.current
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| WorkerStatus::normal("Starting…"))
    }
}

/// Run the background capture worker loop until `state_rx` is closed.
pub async fn run_worker(
    mut state_rx: watch::Receiver<DesiredState>,
    runtime: Arc<RuntimeSignals>,
    mut audio_rx: mpsc::Receiver<AudioFrame>,
    status: Arc<StatusSink>,
) {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let mut session_id: Option<String> = None;
    let mut attempt: u32 = 0;
    let mut fatal_latch: Option<(ConnectionConfig, u64, WorkerStatus)> = None;

    loop {
        if state_rx.has_changed().is_err() || audio_rx.is_closed() {
            break;
        }
        let desired = state_rx.borrow_and_update().clone();
        let enabled_now = runtime.is_enabled();
        let active_now = (desired.active || runtime.testing()) && enabled_now;

        let conn = match desired.connection {
            Ok(conn) => conn,
            Err(msg) => {
                session_id = None;
                attempt = 0;
                fatal_latch = None;
                drain_audio(&mut audio_rx);
                status.set(WorkerStatus::warning(msg));
                control_changed(&mut state_rx, &runtime).await;
                continue;
            }
        };

        #[cfg(windows)]
        if conn.token.starts_with("pair.") {
            let requested = runtime.pair.lock().ok().and_then(|mut slot| slot.take());
            if requested.as_ref() == Some(&conn) && crate::pairing::load(&conn).is_none() {
                status.set(WorkerStatus::normal("Pairing…"));
                // OBS refreshes settings during pairing. Ignore identical updates
                // so they cannot consume a one-use code and lose the response.
                let redeem = crate::pairing::redeem(&conn);
                tokio::pin!(redeem);
                let result = loop {
                    tokio::select! {
                        change = state_rx.changed() => {
                            if change.is_err() { return; }
                            if state_rx.borrow().connection.as_ref().ok() != Some(&conn) {
                                break Err("Pairing cancelled. Check the plugin key.");
                            }
                        }
                        result = &mut redeem => break result,
                    }
                };
                if state_rx.borrow().connection.as_ref().ok() != Some(&conn) {
                    continue;
                }
                if let Err(message) = result {
                    status.set(WorkerStatus::error(message));
                    control_changed(&mut state_rx, &runtime).await;
                }
                // Re-read streaming state before opening a connection.
                continue;
            }
            if crate::pairing::load(&conn).is_none() {
                status.set(WorkerStatus::warning(
                    "Click Pair to connect with a fresh code.",
                ));
                control_changed(&mut state_rx, &runtime).await;
                continue;
            }
        }
        if !active_now {
            session_id = None;
            attempt = 0;
            drain_audio(&mut audio_rx);
            let reason = if runtime.test_ok.load(Ordering::Acquire) && enabled_now {
                "Test passed. Audio, speech and display confirmed. Check the scene visually."
                    .to_owned()
            } else if !enabled_now {
                "Filter is disabled in OBS.".to_owned()
            } else if runtime.test_until.load(Ordering::Acquire) != 0 {
                "Test ended without a verified caption. Check the input and display, then retry."
                    .to_owned()
            } else if conn.token.starts_with("pair.") {
                format!("Paired. {}", desired.inactive_reason)
            } else {
                desired.inactive_reason
            };
            status.set(WorkerStatus::normal(reason));
            control_changed(&mut state_rx, &runtime).await;
            continue;
        }

        if let Some((latched_conn, latched_nonce, error)) = &fatal_latch {
            if *latched_conn == conn && *latched_nonce == desired.reconnect_nonce {
                status.set(error.clone());
                drain_audio(&mut audio_rx);
                control_changed(&mut state_rx, &runtime).await;
                continue;
            }
            fatal_latch = None;
            attempt = 0;
            session_id = None;
        }

        status.set(if attempt == 0 {
            WorkerStatus::normal("Connecting to captions server…")
        } else {
            WorkerStatus::warning("Reconnecting to captions server…")
        });

        match run_single_connection(
            &conn,
            desired.reconnect_nonce,
            &mut session_id,
            &mut state_rx,
            &runtime,
            &mut audio_rx,
            &status,
        )
        .await
        {
            SessionOutcome::ControlChanged => {
                // changed() consumed the notification. Read the new settings
                // immediately, and never resume a deliberately stopped session.
                session_id = None;
                attempt = 0;
            }
            SessionOutcome::Fatal { status: st } => {
                session_id = None;
                attempt = 0;
                runtime.test_ok.store(false, Ordering::Release);
                fatal_latch = Some((conn, desired.reconnect_nonce, st.clone()));
                status.set(st);
                control_changed(&mut state_rx, &runtime).await;
            }
            SessionOutcome::Retry { status: st } => {
                runtime.test_ok.store(false, Ordering::Release);
                status.set(st);
                let delay = backoff_delay(attempt);
                attempt = attempt.saturating_add(1);
                if wait_for_retry(
                    delay,
                    &mut state_rx,
                    &runtime,
                    &conn,
                    desired.reconnect_nonce,
                )
                .await
                {
                    session_id = None;
                    attempt = 0;
                }
            }
        }
    }
}

/// Return true if a stop or reconnect invalidated the failed connection.
async fn wait_for_retry(
    delay: Duration,
    state: &mut watch::Receiver<DesiredState>,
    runtime: &RuntimeSignals,
    conn: &ConnectionConfig,
    reconnect_nonce: u64,
) -> bool {
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            () = &mut sleep => return should_disconnect(state, runtime, conn, reconnect_nonce),
            () = control_changed(state, runtime) => {
                if should_disconnect(state, runtime, conn, reconnect_nonce) {
                    return true;
                }
            }
        }
    }
}

async fn run_single_connection(
    conn: &ConnectionConfig,
    reconnect_nonce: u64,
    session_id: &mut Option<String>,
    state_rx: &mut watch::Receiver<DesiredState>,
    runtime: &Arc<RuntimeSignals>,
    audio_rx: &mut mpsc::Receiver<AudioFrame>,
    status: &Arc<StatusSink>,
) -> SessionOutcome {
    let mut request = match conn.ws_url.as_str().into_client_request() {
        Ok(req) => req,
        Err(_) => {
            return SessionOutcome::Fatal {
                status: WorkerStatus::error(
                    "Server URL is invalid — check the GString Captions filter settings.",
                ),
            };
        }
    };

    #[cfg(windows)]
    let account = crate::pairing::load(conn);
    #[cfg(not(windows))]
    let account: Option<ConnectionConfig> = None;
    let bearer = if conn.token.starts_with("pair.") {
        let Some(account) = account.as_ref() else {
            return SessionOutcome::Fatal {
                status: WorkerStatus::error("Pair on Windows or use a manual plugin key."),
            };
        };
        &account.token
    } else {
        &conn.token
    };
    let Ok(auth_header) = HeaderValue::from_str(&format!("Bearer {bearer}")) else {
        return SessionOutcome::Fatal {
            status: WorkerStatus::error(
                "Capture key contains invalid characters — copy a fresh OBS plugin key from the dashboard.",
            ),
        };
    };
    request.headers_mut().insert("Authorization", auth_header);
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_static("gstring-overlay"),
    );

    let ws_config = WebSocketConfig::default()
        .max_message_size(Some(MAX_WS_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_WS_MESSAGE_BYTES));
    let connect_fut = tokio_tungstenite::connect_async_with_config(request, Some(ws_config), false);
    // Mute changes do not invalidate the handshake or restart its timeout.
    let connect = tokio::time::timeout(Duration::from_secs(12), connect_fut);
    tokio::pin!(connect);
    let connect_result = loop {
        tokio::select! {
            result = &mut connect => break result,
            () = control_changed(state_rx, runtime) => {
                if should_disconnect(state_rx, runtime, conn, reconnect_nonce) {
                    return SessionOutcome::ControlChanged;
                }
            }
        }
    };

    let (ws, _) = match connect_result {
        Ok(Ok(pair)) => pair,
        Ok(Err(tungstenite::Error::Http(resp))) => {
            let code = resp.status().as_u16();
            return match code {
                401 => SessionOutcome::Fatal {
                    status: WorkerStatus::error(
                        "Invalid or revoked OBS plugin key — copy a fresh key from the GString dashboard.",
                    ),
                },
                403 => SessionOutcome::Fatal {
                    status: WorkerStatus::error(
                        "Captions are turned off in the dashboard. Turn them on, then click Reconnect.",
                    ),
                },
                _ => SessionOutcome::Retry {
                    status: WorkerStatus::warning(format!(
                        "Captions server returned HTTP {code}. Retrying…"
                    )),
                },
            };
        }
        Ok(Err(_)) | Err(_) => {
            return SessionOutcome::Retry {
                status: WorkerStatus::warning("Can't reach the captions server. Retrying…"),
            };
        }
    };

    let (mut sink, mut stream) = ws.split();

    let hello = if conn.guest {
        CaptureIn::GuestHello {
            sample_rate: TARGET_SAMPLE_RATE,
        }
    } else {
        CaptureIn::Hello {
            sample_rate: TARGET_SAMPLE_RATE,
            resume: session_id.as_deref(),
        }
    };
    if send_json(&mut sink, &hello).await.is_err() {
        return SessionOutcome::Retry {
            status: WorkerStatus::warning("Connection closed during handshake. Retrying…"),
        };
    }

    // The audio callback updates the runtime flag independently of settings.
    let mut current_muted = runtime.is_muted();
    if current_muted {
        if send_json(&mut sink, &CaptureIn::Mute { muted: true })
            .await
            .is_err()
        {
            return SessionOutcome::Retry {
                status: WorkerStatus::warning("Connection closed during handshake. Retrying…"),
            };
        }
        status.set(WorkerStatus::warning("Muted in OBS — not sending audio"));
    }

    // Flush any audio buffered while disconnected so stale words aren't sent.
    drain_audio(audio_rx);

    #[cfg(windows)]
    let screen = account
        .as_ref()
        .and_then(|a| url::Url::parse(&a.display).ok())
        .and_then(|u| {
            u.query_pairs()
                .find(|(key, _)| key == "screen")
                .map(|(_, v)| v.into_owned())
        });
    #[cfg(not(windows))]
    let screen = None;
    let mut checks = tokio::time::interval(Duration::from_secs(1));
    checks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut ping_interval = tokio::time::interval(PING_INTERVAL);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume immediate first tick.
    ping_interval.tick().await;
    let mut awaiting_pong_since: Option<tokio::time::Instant> = None;

    loop {
        if should_disconnect(state_rx, runtime, conn, reconnect_nonce) {
            close_gracefully(&mut sink).await;
            return SessionOutcome::ControlChanged;
        }
        tokio::select! {
            _ = checks.tick(), if runtime.testing() && !conn.guest => {
                if send_json(&mut sink, &CaptureIn::Check { screen: screen.clone() }).await.is_err() {
                    return SessionOutcome::Retry {
                        status: WorkerStatus::warning("Test disconnected. Retrying…"),
                    };
                }
            }
            () = control_changed(state_rx, runtime) => {
                if should_disconnect(state_rx, runtime, conn, reconnect_nonce) {
                    close_gracefully(&mut sink).await;
                    return SessionOutcome::ControlChanged;
                }
                let next_muted = runtime.is_muted();
                if next_muted != current_muted {
                    current_muted = next_muted;
                    if current_muted {
                        drain_audio(audio_rx);
                        status.set(WorkerStatus::warning("Muted in OBS — not sending audio"));
                    } else {
                        status.set(WorkerStatus::normal("Connected — listening"));
                    }
                    if send_json(&mut sink, &CaptureIn::Mute { muted: current_muted }).await.is_err() {
                        return SessionOutcome::Retry {
                            status: WorkerStatus::warning("Connection lost. Reconnecting…"),
                        };
                    }
                }
            }

            maybe_frame = audio_rx.recv() => {
                let Some((captured, frame)) = maybe_frame else {
                    close_gracefully(&mut sink).await;
                    return SessionOutcome::ControlChanged;
                };
                if !state_rx.borrow().active && !runtime.testing() {
                    close_gracefully(&mut sink).await;
                    return SessionOutcome::ControlChanged;
                }
                if current_muted || runtime.is_muted() || !runtime.is_enabled()
                    || captured.elapsed() > Duration::from_secs(1)
                {
                    continue;
                }
                if send_message(&mut sink, Message::Binary(frame)).await.is_err() {
                    return SessionOutcome::Retry {
                        status: WorkerStatus::warning("Connection lost. Reconnecting…"),
                    };
                }
            }

            _ = ping_interval.tick() => {
                if let Some(since) = awaiting_pong_since
                    && since.elapsed() >= PING_TIMEOUT
                {
                    return SessionOutcome::Retry {
                        status: WorkerStatus::warning("Captions server stopped responding. Reconnecting…"),
                    };
                }
                if awaiting_pong_since.is_none() {
                    awaiting_pong_since = Some(tokio::time::Instant::now());
                    if send_json(&mut sink, &CaptureIn::Ping).await.is_err() {
                        return SessionOutcome::Retry {
                            status: WorkerStatus::warning("Connection lost. Reconnecting…"),
                        };
                    }
                }
            }

            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        awaiting_pong_since = None;
                        if let Ok(msg) = serde_json::from_str::<ServerOut>(&text) {
                            match msg {
                                ServerOut::Status { session, status: s }
                                | ServerOut::Snapshot { session, status: s } => {
                                    *session_id = session;
                                    if !current_muted {
                                        status.set(status_from_server(&s));
                                    }
                                }
                                ServerOut::Error { code, message } => {
                                    if conn.guest && code == "provider" && message == "waiting for primary capture" {
                                        return SessionOutcome::Retry {
                                            status: WorkerStatus::warning("Waiting for the primary caption filter…"),
                                        };
                                    } else if code == "provider" {
                                        status.set(WorkerStatus::warning(
                                            "Speech service temporarily unavailable — retrying…",
                                        ));
                                    } else {
                                        return SessionOutcome::Fatal {
                                            status: WorkerStatus::error(fatal_verdict_message(&code, &message)),
                                        };
                                    }
                                }
                                ServerOut::Check { audio, recognized, rendered, displays } => {
                                    if runtime.testing() && !current_muted {
                                        let passed = displays > 0 && audio && recognized && rendered;
                                        runtime.test_ok.store(passed, Ordering::Release);
                                        let advice = InputIssue::advice(runtime.input_issue.load(Ordering::Relaxed));
                                        let result = if displays == 0 {
                                            "No display connected. Add the browser source."
                                        } else if passed {
                                            "Test passed. Audio, speech and display confirmed. Check the scene visually."
                                        } else if let Some(hint) = advice {
                                            hint
                                        } else if !audio {
                                            "Speak to test the selected input."
                                        } else if !recognized {
                                            "Audio received. Waiting for recognition…"
                                        } else if screen.is_some() {
                                            "Waiting for the paired display. Check the source created by this filter."
                                        } else {
                                            "Speech recognized. Waiting for the display…"
                                        };
                                        status.set(WorkerStatus::normal(result));
                                    }
                                }
                                ServerOut::Other => {}
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        awaiting_pong_since = None;
                        if send_message(&mut sink, Message::Pong(payload)).await.is_err() {
                            return SessionOutcome::Retry {
                                status: WorkerStatus::warning("Connection lost. Reconnecting…"),
                            };
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        awaiting_pong_since = None;
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        return SessionOutcome::Retry {
                            status: WorkerStatus::warning("Connection closed. Reconnecting…"),
                        };
                    }
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

async fn control_changed(state: &mut watch::Receiver<DesiredState>, runtime: &RuntimeSignals) {
    let remaining = runtime.remaining_ms();
    tokio::select! {
        () = tokio::time::sleep(Duration::from_millis(remaining)), if remaining > 0 => {}
        _ = state.changed() => {}
        () = runtime.changed.notified() => {}
    }
}

fn should_disconnect(
    state: &watch::Receiver<DesiredState>,
    runtime: &RuntimeSignals,
    conn: &ConnectionConfig,
    reconnect_nonce: u64,
) -> bool {
    let next = state.borrow();
    state.has_changed().is_err()
        || (!next.active && !runtime.testing())
        || !runtime.is_enabled()
        || next.connection.as_ref().ok() != Some(conn)
        || next.reconnect_nonce != reconnect_nonce
}

fn status_from_server(status: &str) -> WorkerStatus {
    match status {
        "speaking" => WorkerStatus::normal("Live — audio reaching captions server"),
        "listening" => WorkerStatus::normal("Connected — listening"),
        "idle" => WorkerStatus::normal("Connected — waiting for speech"),
        "reconnecting" => WorkerStatus::warning("Reconnecting speech service…"),
        "error" => WorkerStatus::error("Speech service unavailable — retrying…"),
        _ => WorkerStatus::normal("Connected"),
    }
}

async fn close_gracefully<S, E>(sink: &mut S)
where
    S: futures_util::Sink<Message, Error = E> + Unpin,
{
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, async {
        let _ = send_json(sink, &CaptureIn::Stop).await;
        let _ = sink.close().await;
    })
    .await;
}

async fn send_json<S, E>(sink: &mut S, value: &impl Serialize) -> Result<(), ()>
where
    S: futures_util::Sink<Message, Error = E> + Unpin,
{
    let text = serde_json::to_string(value).map_err(|_| ())?;
    send_message(sink, Message::Text(text.into())).await
}

async fn send_message<S, E>(sink: &mut S, message: Message) -> Result<(), ()>
where
    S: futures_util::Sink<Message, Error = E> + Unpin,
{
    tokio::time::timeout(Duration::from_secs(5), sink.send(message))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

fn drain_audio(rx: &mut mpsc::Receiver<AudioFrame>) {
    while rx.try_recv().is_ok() {}
}

fn backoff_delay(attempt: u32) -> Duration {
    let shift = attempt.min(6);
    let base = BASE_BACKOFF_MS
        .saturating_mul(1u64 << shift)
        .min(MAX_BACKOFF_MS);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    // ±25% jitter without pulling in `rand`.
    let jitter_pct = 75 + u64::from(nanos % 51);
    Duration::from_millis((base * jitter_pct) / 100)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_hdr_async;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    fn test_controls() -> (watch::Sender<DesiredState>, watch::Receiver<DesiredState>) {
        watch::channel(DesiredState {
            connection: Ok(ConnectionConfig {
                guest: false,
                ws_url: "ws://127.0.0.1/overlay/ws".into(),
                token: "invalid\nheader".into(),
            }),
            active: true,
            inactive_reason: "idle".into(),
            reconnect_nonce: 0,
        })
    }

    #[tokio::test(start_paused = true)]
    async fn test_window_expires_without_audio_and_never_changes_streaming_mode() {
        let (tx, mut rx) = test_controls();
        tx.send_modify(|state| state.active = false);
        let conn = rx.borrow_and_update().connection.clone().unwrap();
        let runtime = RuntimeSignals::default();
        runtime.set_test(true);
        assert!(!should_disconnect(&rx, &runtime, &conn, 0));
        tokio::time::advance(Duration::from_millis(29999)).await;
        assert!(runtime.testing());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(should_disconnect(&rx, &runtime, &conn, 0));
        runtime.set_test(true);
        runtime.set_test(false);
        assert!(!runtime.testing());
        tx.send_modify(|state| state.active = true);
        assert!(!should_disconnect(&rx, &runtime, &conn, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn mute_and_settings_keep_the_original_retry_deadline() {
        let (tx, mut rx) = test_controls();
        let conn = rx.borrow().connection.clone().unwrap();
        let runtime = RuntimeSignals::default();
        let start = tokio::time::Instant::now();
        let changes = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            runtime.update_from_audio_thread(true, true);
            tokio::time::sleep(Duration::from_secs(1)).await;
            tx.send_modify(|state| state.inactive_reason = "waiting".into());
        };
        let delay = Duration::from_secs(10);
        let (cancelled, ()) =
            tokio::join!(wait_for_retry(delay, &mut rx, &runtime, &conn, 0), changes);
        assert!(!cancelled);
        assert_eq!(start.elapsed(), delay);
        tx.send_modify(|state| state.reconnect_nonce += 1);
        assert!(wait_for_retry(delay, &mut rx, &runtime, &conn, 0).await);
        assert_eq!(start.elapsed(), delay);
    }

    #[tokio::test]
    async fn reactivation_restores_the_latched_error() {
        let (tx, rx) = test_controls();
        let (_audio_tx, audio_rx) = mpsc::channel(1);
        let (updates, mut statuses) = mpsc::unbounded_channel();
        let sink = Arc::new(StatusSink::new(
            WorkerStatus::normal("init"),
            Arc::new(move |status| {
                updates.send(status.clone()).unwrap();
            }),
        ));
        let worker = tokio::spawn(run_worker(
            rx,
            Arc::new(RuntimeSignals::default()),
            audio_rx,
            sink,
        ));
        tokio::time::timeout(Duration::from_secs(3), async {
            statuses.recv().await.unwrap(); // Connecting
            let error = statuses.recv().await.unwrap();
            assert_eq!(error.tone, StatusTone::Error);
            tx.send_modify(|state| state.active = false);
            assert_eq!(statuses.recv().await.unwrap().text, "idle");
            tx.send_modify(|state| state.active = true);
            assert_eq!(statuses.recv().await.unwrap(), error);
            drop(tx);
            worker.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn audio_send_propagates_immediate_write_failures() {
        let sink =
            futures_util::sink::unfold((), |(), _: Message| async { Err::<(), _>("closed") });
        tokio::pin!(sink);
        assert!(
            send_message(&mut sink, Message::Binary(Bytes::new()))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    #[expect(
        clippy::result_large_err,
        reason = "tungstenite defines the handshake callback error"
    )]
    async fn reconnect_while_muted_then_unmute_from_audio_thread() {
        async fn next_json(
            ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        ) -> serde_json::Value {
            let msg = ws.next().await.unwrap().unwrap();
            serde_json::from_str(msg.to_text().unwrap()).unwrap()
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let initial = DesiredState {
            connection: Ok(ConnectionConfig {
                guest: false,
                ws_url: format!("ws://{}/overlay/ws", listener.local_addr().unwrap()),
                token: "v1.test.token".into(),
            }),
            active: true,
            inactive_reason: String::new(),
            reconnect_nonce: 0,
        };
        let (tx, rx) = watch::channel(initial);
        let runtime = Arc::new(RuntimeSignals::default());
        runtime.muted.store(true, Ordering::Relaxed);
        let (_audio_tx, audio_rx) = mpsc::channel(1);
        let status = Arc::new(StatusSink::new(
            WorkerStatus::normal("init"),
            Arc::new(|_| {}),
        ));
        let worker = tokio::spawn(run_worker(rx, Arc::clone(&runtime), audio_rx, status));

        tokio::time::timeout(Duration::from_secs(5), async {
            for attempt in 0..2 {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut ws = accept_hdr_async(tcp, |_: &Request, mut response: Response| {
                    response.headers_mut().insert(
                        "sec-websocket-protocol",
                        HeaderValue::from_static("gstring-overlay"),
                    );
                    Ok(response)
                })
                .await
                .unwrap();
                let hello = next_json(&mut ws).await;
                assert_eq!(hello["type"], "hello");
                assert!(hello.get("resume").is_none());
                assert_eq!(next_json(&mut ws).await["muted"], true);
                if attempt == 0 {
                    ws.send(Message::Text(
                        r#"{"type":"status","session":"0000000000000001","status":"listening"}"#
                            .into(),
                    ))
                    .await
                    .unwrap();
                    // Receiving the pong confirms the worker processed the session id
                    // before the deliberate reconnect.
                    ws.send(Message::Ping(Bytes::new())).await.unwrap();
                    assert!(matches!(
                        ws.next().await.unwrap().unwrap(),
                        Message::Pong(_)
                    ));
                    tx.send_modify(|state| state.reconnect_nonce += 1);
                } else {
                    runtime.update_from_audio_thread(true, false);
                    assert_eq!(next_json(&mut ws).await["muted"], false);
                    tx.send_modify(|state| state.active = false);
                }
                assert_eq!(next_json(&mut ws).await["type"], "stop");
            }
            drop(tx);
            worker.await.unwrap();
        })
        .await
        .expect("a single reconnect action must open a new socket");
    }

    #[tokio::test]
    #[allow(clippy::result_large_err)]
    async fn worker_authenticates_with_bearer_sends_hello_audio_mute_and_stop() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut seen_auth = String::new();
            let mut seen_proto = String::new();
            let mut ws = accept_hdr_async(stream, |req: &Request, mut resp: Response| {
                seen_auth = req
                    .headers()
                    .get("authorization")
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned();
                seen_proto = req
                    .headers()
                    .get("sec-websocket-protocol")
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned();
                resp.headers_mut().insert(
                    "sec-websocket-protocol",
                    HeaderValue::from_static("gstring-overlay"),
                );
                Ok(resp)
            })
            .await
            .unwrap();

            assert_eq!(seen_auth, "Bearer v1.test.token");
            assert_eq!(seen_proto, "gstring-overlay");

            // Expect hello first.
            let hello = match ws.next().await.unwrap().unwrap() {
                Message::Text(t) => t.to_string(),
                other => panic!("expected hello text, got {other:?}"),
            };
            let v: serde_json::Value = serde_json::from_str(&hello).unwrap();
            assert_eq!(v["type"], "hello");
            assert_eq!(v["sample_rate"], 16_000);

            // Reply with status.
            ws.send(Message::Text(
                r#"{"type":"status","session":"0000000000000001","status":"listening"}"#.into(),
            ))
            .await
            .unwrap();

            // Expect binary PCM frame.
            let pcm = match ws.next().await.unwrap().unwrap() {
                Message::Binary(b) => b,
                other => panic!("expected binary pcm, got {other:?}"),
            };
            assert_eq!(pcm.as_ref(), &[1, 2, 3, 4]);

            // Expect mute.
            let mute = match ws.next().await.unwrap().unwrap() {
                Message::Text(t) => t.to_string(),
                other => panic!("expected mute text, got {other:?}"),
            };
            let mv: serde_json::Value = serde_json::from_str(&mute).unwrap();
            assert_eq!(mv["type"], "mute");
            assert_eq!(mv["muted"], true);

            // Expect stop when deactivated.
            let stop = match ws.next().await.unwrap().unwrap() {
                Message::Text(t) => t.to_string(),
                other => panic!("expected stop text, got {other:?}"),
            };
            let sv: serde_json::Value = serde_json::from_str(&stop).unwrap();
            assert_eq!(sv["type"], "stop");
        });

        let initial = DesiredState {
            connection: Ok(ConnectionConfig {
                guest: false,
                ws_url: format!("ws://{addr}/overlay/ws"),
                token: "v1.test.token".to_owned(),
            }),
            active: true,
            inactive_reason: String::new(),
            reconnect_nonce: 0,
        };
        let (state_tx, state_rx) = watch::channel(initial.clone());
        let runtime = Arc::new(RuntimeSignals::default());
        let (audio_tx, audio_rx) = mpsc::channel(8);
        let status = Arc::new(StatusSink::new(
            WorkerStatus::normal("init"),
            Arc::new(|_| {}),
        ));

        let worker_task = tokio::spawn(run_worker(
            state_rx,
            Arc::clone(&runtime),
            audio_rx,
            Arc::clone(&status),
        ));

        // Wait briefly for status to reach listening.
        for _ in 0..50 {
            if status.get().text.contains("listening") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(status.get().text.contains("listening"));

        // A stalled connection must skip stale speech and deliver the fresh frame.
        audio_tx
            .send((
                std::time::Instant::now() - Duration::from_secs(2),
                Bytes::from_static(b"stale"),
            ))
            .await
            .unwrap();
        audio_tx
            .send((std::time::Instant::now(), Bytes::from_static(&[1, 2, 3, 4])))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        runtime.update_from_audio_thread(true, true);
        tokio::time::sleep(Duration::from_millis(30)).await;

        let mut stopped_state = initial;
        stopped_state.active = false;
        stopped_state.inactive_reason = "Waiting for stream".to_owned();
        state_tx.send(stopped_state).unwrap();

        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();

        drop(state_tx);
        drop(audio_tx);
        tokio::time::timeout(Duration::from_secs(5), worker_task)
            .await
            .unwrap()
            .unwrap();
    }
}
