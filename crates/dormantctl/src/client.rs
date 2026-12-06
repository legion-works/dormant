//! IPC client for communicating with `dormantd`.
//!
//! Connects to the daemon's transport — a Unix domain socket on Unix, a
//! Windows named pipe on Windows — sends a single JSON [`IpcRequest`], and
//! reads the response (or event stream).

#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::Path;

use anyhow::Context;
use anyhow::Result;
use dormant_core::ipc_proto::{IpcRequest, IpcResponse};
use dormant_core::rules::DaemonEvent;
use std::io::BufReader;
use std::time::Duration;

/// The client's connection handle: a Unix-domain socket on Unix, a named-pipe
/// handle (a [`std::fs::File`]) on Windows.  Both implement `Read + Write`, so
/// the request/response plumbing is transport-agnostic; only [`connect`] and
/// the read-timeout helper differ per platform.
#[cfg(unix)]
type Transport = UnixStream;
#[cfg(windows)]
type Transport = std::fs::File;

/// Maximum line length for IPC frames (1 MB).  Must match the server's limit.
const MAX_LINE_BYTES: usize = 1_048_576;

/// Maximum wait for the daemon's per-connection event-stream readiness frame.
const EVENTS_READY_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum response wait for status and queued control requests.
///
/// The daemon bounds a status snapshot at two seconds and acknowledges
/// pause/resume/blank/wake/reload after queuing work (`dormantd/src/ipc.rs:314-341`,
/// `865-875`), so ten seconds leaves transport slack without hiding a wedged daemon.
const IPC_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

/// `Exercise` permits the daemon twenty seconds of hardware work
/// (`dormantd/src/ipc.rs:788-820`), plus five seconds for IPC scheduling.
const EXERCISE_RESPONSE_TIMEOUT: Duration = Duration::from_secs(25);

/// The daemon gives portal consent five minutes (`dormantd/src/active_sampler.rs:39`);
/// the extra ten seconds lets it finish and report the terminal flow outcome.
const CONSENT_INTERACTION_RESPONSE_TIMEOUT: Duration = Duration::from_secs(310);

/// `wear disable-sampling` has a thirty-second CLI wrapper
/// (`dormantctl/src/cmd_wear.rs:14`); this must outlive that outer contract.
const WEAR_SAMPLING_DISABLE_RESPONSE_TIMEOUT: Duration = Duration::from_secs(35);

/// No daemon-side bound exists for operator-configured switch hooks; this 120-second
/// pragmatic ceiling limits a wedged daemon while issue follow-up must add that bound.
const SWITCH_RESPONSE_TIMEOUT: Duration = Duration::from_secs(120);

/// Connect to the daemon's transport and send one request, returning the
/// response.
///
/// # Errors
///
/// - Connection refused / file not found → friendly error with exit-code hint.
/// - I/O or JSON errors.
pub fn send_request(socket_path: &Path, request: &IpcRequest) -> Result<IpcResponse> {
    use std::io::Write;

    let mut stream = connect(socket_path)?;
    #[cfg(unix)]
    set_response_timeout(&stream, request)?;
    let line = serde_json::to_string(request)?;
    writeln!(stream, "{line}")?;
    stream.flush()?;

    read_response(&stream, request)
}

/// Send one line-delimited JSON request and read one response.
///
/// The caller sets the deadline for the entire round trip.
///
/// # Errors
///
/// Returns connection, pipe owner, I/O, or JSON errors.
#[cfg(any(unix, windows))]
pub async fn send_request_async(socket_path: &Path, request: &IpcRequest) -> Result<IpcResponse> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[cfg(unix)]
    let mut stream = tokio::net::UnixStream::connect(socket_path)
        .await
        .with_context(|| format!("connect to {}", socket_path.display()))?;
    #[cfg(windows)]
    let mut stream = connect_pipe_async(socket_path).await?;

    let line = serde_json::to_string(request).context("serialize request")?;
    stream.write_all(line.as_bytes()).await?;
    stream.write_all(b"\n").await?;
    stream.flush().await?;

    let mut reader = BufReader::new(stream);
    let mut response_line = String::new();
    reader
        .read_line(&mut response_line)
        .await
        .context("read response from daemon")?;
    let trimmed = response_line.trim();
    let resp: IpcResponse = serde_json::from_str(trimmed).context("parse daemon response")?;
    Ok(resp)
}

/// The outcome of a typed IPC round-trip — distinguishes a connect-time
/// failure (the daemon socket is not listening) from a post-connect
/// error (the daemon accepted then dropped / garbled the response).
///
/// Issue #202 makes the distinction load-bearing: the cold offline
/// `probe_all_offline` is only safe to run on a connect failure
/// (daemon is not up — the serial port is not held by anyone). A
/// post-connect failure means the daemon IS up and likely owns the
/// port; reopening it for the cold probe set re-introduces the
/// frame-steal the fix targets.
#[derive(Debug)]
pub enum IpcSendOutcome {
    /// `connect(2)` failed — the daemon is not running on this socket.
    /// The only case the plan permits the cold offline probe set to
    /// run in.
    ConnectFailed(anyhow::Error),
    /// The connect succeeded but the round-trip did not (write failed,
    /// read EOF, malformed JSON). The daemon is reachable; its state is
    /// authoritative. Do NOT fall back to offline — respect the daemon's
    /// reachability.
    PostConnectError(anyhow::Error),
    /// The round-trip succeeded; the daemon's response is the third
    /// variant's payload. Boxed to keep the enum small (`IpcResponse`
    /// is hundreds of bytes once every optional report is in scope).
    Ok(Box<IpcResponse>),
}

/// `send_request` with the connect error classified separately. Lets
/// callers branch on `ConnectFailed` vs `PostConnectError` without
/// re-implementing the connect/serialize/send/recv/parse protocol.
///
/// # Panics
///
/// Panics if `serde_json::to_string(request)` itself fails — that
/// can only happen for a `serde_json::ser::Error` (recursion limit,
/// non-string map keys, etc.). `IpcRequest` is a flat enum of
/// trivially-serializable variants so this is unreachable in practice;
/// the `expect` is a belt-and-braces guard, not a normal failure mode.
#[must_use = "the typed outcome must be inspected; an Ok variant means a successful round-trip, a PostConnectError must be surfaced to the operator, only ConnectFailed is safe to fall back from"]
pub fn send_request_typed(socket_path: &Path, request: &IpcRequest) -> IpcSendOutcome {
    use std::io::Write;

    let mut stream = match connect(socket_path) {
        Ok(s) => s,
        Err(e) => return IpcSendOutcome::ConnectFailed(e),
    };
    #[cfg(unix)]
    if let Err(error) = set_response_timeout(&stream, request) {
        return IpcSendOutcome::PostConnectError(error);
    }
    if let Err(e) = (|| -> std::io::Result<()> {
        let line = serde_json::to_string(request).expect("IpcRequest is always serializable");
        writeln!(stream, "{line}")?;
        stream.flush()?;
        Ok(())
    })() {
        return IpcSendOutcome::PostConnectError(
            anyhow::Error::from(e).context("write doctor request to daemon"),
        );
    }

    match read_response(&stream, request) {
        Ok(resp) => IpcSendOutcome::Ok(Box::new(resp)),
        Err(error) => IpcSendOutcome::PostConnectError(error),
    }
}

/// Connect to the daemon's event stream: send an `Events` request and
/// return an iterator over [`DaemonEvent`] JSON lines plus a shutdown
/// handle.
///
/// The returned [`EventShutdown`] holds a clone of the underlying
/// transport handle.  Callers that want to abort the blocking read on the
/// stream (for early exit on cancellation or error) should invoke
/// [`EventShutdown::shutdown`] — on Unix that fires the FD's
/// `shutdown(Both)`, on Windows it cancels the pending pipe read — which
/// makes the in-flight `read_line` return EOF/Err so the iterator ends and
/// the pump thread exits.  Without this, a blocking read on a socket whose
/// remote end has already closed (or whose caller has stopped iterating)
/// leaks the pump thread.
///
/// # Errors
///
/// - Connection refused / file not found → friendly error.
/// - I/O or JSON errors on the initial response.
pub fn connect_events(socket_path: &Path) -> Result<(EventStream, EventShutdown)> {
    #[cfg(unix)]
    {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::io::AsRawFd;

        let mut stream = connect(socket_path)?;
        // Keep a clone of the FD just so we can shut the read direction
        // down on early exit — see the doc above.
        let shutdown_fd = stream.try_clone()?;
        let request = IpcRequest::Events;
        let line = serde_json::to_string(&request)?;
        writeln!(stream, "{line}")?;
        stream.flush()?;

        let mut reader = BufReader::new(stream);
        let fd = reader.get_ref().as_raw_fd();
        let timeout_ms = i32::try_from(EVENTS_READY_TIMEOUT.as_millis()).unwrap_or(i32::MAX);
        let readable = poll_event_stream_ready(
            || {
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: pfd is a valid, initialized single pollfd for the duration of the call.
                unsafe { libc::poll(&raw mut pfd, 1, timeout_ms) }
            },
            std::io::Error::last_os_error,
        )?;
        // poll(2) guarantees bytes are readable, not that a full line has arrived;
        // acceptable for this trusted, newline-framed local daemon protocol.
        let pending = if readable {
            let mut readiness_line = String::new();
            match reader.read_line(&mut readiness_line) {
                Ok(0) => None,
                Ok(_) => serde_json::from_str(readiness_line.trim())
                    .map(|event| match event {
                        DaemonEvent::Subscribed => None,
                        event => Some(event),
                    })
                    .context("parse event stream readiness")?,
                Err(error) => return Err(error.into()),
            }
        } else {
            None
        };

        Ok((
            EventStream { reader, pending },
            EventShutdown {
                stream: shutdown_fd,
            },
        ))
    }
    #[cfg(windows)]
    {
        use std::io::Write;

        let mut stream = connect(socket_path)?;
        // Keep a clone of the pipe handle so `EventShutdown` can cancel the
        // pump thread's parked read — see the doc above.
        let shutdown_handle = stream
            .try_clone()
            .context("clone event-stream pipe handle")?;
        let request = IpcRequest::Events;
        let line = serde_json::to_string(&request)?;
        writeln!(stream, "{line}")?;
        stream.flush()?;

        // Read the readiness frame under `EVENTS_READY_TIMEOUT`.  A timeout
        // here mirrors the Unix `poll` timeout: proceed with no pending event
        // rather than failing the connection.
        let pending = match read_line_with_timeout(&stream, EVENTS_READY_TIMEOUT) {
            Ok(None) => None,
            Ok(Some(readiness_line)) => serde_json::from_str(readiness_line.trim())
                .map(|event| match event {
                    DaemonEvent::Subscribed => None,
                    event => Some(event),
                })
                .context("parse event stream readiness")?,
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => None,
            Err(error) => return Err(error).context("read event stream readiness"),
        };

        Ok((
            EventStream {
                reader: BufReader::new(stream),
                pending,
            },
            EventShutdown {
                stream: shutdown_handle,
            },
        ))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = socket_path;
        anyhow::bail!(
            "{}: IPC is only supported on Unix and Windows platforms in this release",
            dormant_core::error::E_IPC
        );
    }
}

#[cfg(unix)]
fn poll_event_stream_ready(
    mut poll: impl FnMut() -> libc::c_int,
    last_error: impl Fn() -> std::io::Error,
) -> Result<bool> {
    loop {
        let rc = poll();
        if rc < 0 {
            let error = last_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error).context("poll event stream readiness");
        }
        return Ok(rc > 0);
    }
}

/// A handle that can abort an in-flight event-stream read.
///
/// Constructed by [`connect_events`]; holds a clone of the underlying
/// Unix-stream FD.  Call [`EventShutdown::shutdown`] from a Drop guard
/// or cancellation path so the blocked `read_line` on the main stream
/// returns immediately and the pump thread exits cleanly.
#[cfg(unix)]
pub struct EventShutdown {
    /// Clone of the event-stream's Unix FD.  Held open so we can call
    /// `shutdown(Both)` on it; the kernel-level shutdown propagates to
    /// the original FD held by the iterator.
    stream: UnixStream,
}

#[cfg(unix)]
impl EventShutdown {
    /// Build an `EventShutdown` from an existing `UnixStream` clone.
    ///
    /// Useful for tests that drive the iterator against a
    /// `UnixStream::pair()` and need to construct both halves
    /// manually.  Production code uses [`connect_events`].
    #[must_use]
    pub fn from_stream(stream: UnixStream) -> Self {
        Self { stream }
    }

    /// Shutdown both directions of the underlying socket.  After this
    /// returns, any blocked read on the event-stream iterator will
    /// return `Ok(0)` (EOF) — unblocking the pump thread.
    ///
    /// # Errors
    ///
    /// Returns the same I/O errors as
    /// [`std::os::unix::net::UnixStream::shutdown`]: `ENOTCONN` /
    /// `EBADF` if the underlying socket is no longer connected or has
    /// already been shut down.  Callers (the `TickShutdown` drop
    /// guard in `dormant-tray`) treat the result as best-effort —
    /// the goal is to unblock the blocked read on the original FD,
    /// not to perform a clean half-close.
    pub fn shutdown(&self) -> std::io::Result<()> {
        self.stream.shutdown(std::net::Shutdown::Both)
    }
}

#[cfg(windows)]
pub struct EventShutdown {
    /// Clone of the event-stream's named-pipe handle.  Held open so
    /// [`EventShutdown::shutdown`] can cancel the pump thread's pending read
    /// on the shared pipe object.
    stream: Transport,
}

#[cfg(windows)]
impl EventShutdown {
    /// Cancel the pump thread's pending read on the named pipe.
    ///
    /// Windows has no `shutdown(2)` for a pipe handle; the equivalent is
    /// `CancelIoEx`, which cancels outstanding I/O on the file object from any
    /// thread.  The clone held here shares the pipe object with the reader, so
    /// cancelling through it unblocks the parked `read_line`.
    ///
    /// # Errors
    ///
    /// Returns the OS error when `CancelIoEx` fails.  Callers treat the result
    /// as best-effort — the goal is to unblock the read, not a clean close.
    pub fn shutdown(&self) -> std::io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::IO::CancelIoEx;

        let handle = self.stream.as_raw_handle();
        // SAFETY: `handle` is a valid open pipe handle owned by `self.stream`
        // for the duration of the call; a null OVERLAPPED cancels all pending
        // I/O on the file object.
        let cancelled = unsafe { CancelIoEx(handle, std::ptr::null()) };
        if cancelled == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

#[cfg(not(any(unix, windows)))]
pub struct EventShutdown {
    _marker: std::marker::PhantomData<()>,
}

#[cfg(not(any(unix, windows)))]
impl EventShutdown {
    /// No-op on unsupported platforms — IPC is not available there.
    ///
    /// # Errors
    ///
    /// Never returns an error. The `Result` exists so the signature matches
    /// the Unix arm, whose callers propagate with `?`.
    pub fn shutdown(&self) -> std::io::Result<()> {
        Ok(())
    }
}

/// An iterator over [`DaemonEvent`] JSON lines from the event stream.
///
/// Generic over the reader so tests can drive the parsing/line-length logic
/// against an in-memory buffer instead of a real transport; production
/// code always uses the default `R = Transport` (via [`EventStream::from_reader`]
/// / [`connect_events`]).
#[cfg(any(unix, windows))]
pub struct EventStream<R = Transport> {
    reader: BufReader<R>,
    pending: Option<DaemonEvent>,
}

#[cfg(not(any(unix, windows)))]
pub struct EventStream {
    _marker: std::marker::PhantomData<()>,
}

#[cfg(any(unix, windows))]
impl EventStream<Transport> {
    /// Build an `EventStream` from a pre-connected `BufReader<Transport>`.
    ///
    /// The caller is responsible for writing the `Events` request line
    /// to `reader.get_ref()` before constructing the stream — this
    /// constructor is primarily for tests that drive the iterator
    /// against a `UnixStream::pair()` or similar.
    #[must_use]
    pub fn from_reader(reader: BufReader<Transport>) -> Self {
        Self {
            reader,
            pending: None,
        }
    }
}

#[cfg(all(unix, test))]
impl<R: std::io::Read> EventStream<R> {
    /// Build an `EventStream` over any [`std::io::Read`] source — test infra
    /// only. Production callers always go through [`EventStream::from_reader`]
    /// / [`connect_events`], both pinned to `UnixStream`.
    pub(crate) fn from_reader_for_test(reader: BufReader<R>) -> Self {
        Self {
            reader,
            pending: None,
        }
    }
}

#[cfg(any(unix, windows))]
impl<R: std::io::Read> Iterator for EventStream<R> {
    type Item = Result<DaemonEvent>;

    fn next(&mut self) -> Option<Self::Item> {
        use std::io::{BufRead, Read};

        if let Some(event) = self.pending.take() {
            return Some(Ok(event));
        }

        loop {
            let mut line = String::new();
            // Cap the line buffer so a malicious or broken server cannot
            // cause unbounded memory growth.
            let mut reader = self
                .reader
                .by_ref()
                .take(u64::try_from(MAX_LINE_BYTES).unwrap_or(u64::MAX) + 1);
            match reader.read_line(&mut line) {
                Ok(0) => return None, // EOF
                Ok(n) => {
                    if n > MAX_LINE_BYTES {
                        // Drain the rest of the oversized line.
                        let _ = std::io::copy(
                            &mut self.reader.by_ref().take(u64::MAX),
                            &mut std::io::sink(),
                        );
                        return Some(Err(anyhow::anyhow!(
                            "event line exceeds maximum length of {MAX_LINE_BYTES} bytes"
                        )));
                    }
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        return Some(serde_json::from_str(trimmed).context("parse daemon event"));
                    }
                    // Empty line — continue reading.
                }
                Err(e) => return Some(Err(e.into())),
            }
        }
    }
}

#[cfg(not(any(unix, windows)))]
impl Iterator for EventStream {
    type Item = Result<DaemonEvent>;

    fn next(&mut self) -> Option<Self::Item> {
        let _ = self;
        None
    }
}

#[cfg(all(unix, test))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    fn spawn_nonresponding_server(
        socket_path: &Path,
        expected: IpcRequest,
    ) -> (thread::JoinHandle<()>, mpsc::Sender<()>) {
        let listener = UnixListener::bind(socket_path).expect("bind fake socket");
        let (release_tx, release_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept client");
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).expect("read request");
            assert_eq!(
                serde_json::from_str::<IpcRequest>(line.trim()).expect("parse request"),
                expected
            );
            let _ = release_rx.recv_timeout(Duration::from_secs(11));
        });
        (handle, release_tx)
    }

    #[test]
    fn send_request_times_out_when_daemon_accepts_but_never_replies() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("dormant.sock");
        let request = IpcRequest::Status;
        let (server, release) = spawn_nonresponding_server(&socket, request.clone());

        let error = send_request(&socket, &request).expect_err("stalled daemon must time out");

        drop(release);
        server.join().expect("fake daemon must finish");
        assert!(
            format!("{error:#}").contains("timed out"),
            "timeout must be explicit: {error:#}"
        );
    }

    #[test]
    fn send_request_typed_reports_post_connect_timeout_when_daemon_stalls() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("dormant.sock");
        let request = IpcRequest::Doctor;
        let (server, release) = spawn_nonresponding_server(&socket, request.clone());

        let outcome = send_request_typed(&socket, &request);

        drop(release);
        server.join().expect("fake daemon must finish");
        match outcome {
            IpcSendOutcome::PostConnectError(error) => assert!(
                format!("{error:#}").contains("timed out"),
                "timeout must be explicit: {error:#}"
            ),
            IpcSendOutcome::ConnectFailed(error) => {
                panic!("accepted connection must not be classified as connect failure: {error:#}")
            }
            IpcSendOutcome::Ok(response) => {
                panic!("stalled daemon must not return a response: {response:?}")
            }
        }
    }

    #[test]
    fn consent_requests_outlive_the_daemon_consent_window() {
        let daemon_consent_window = Duration::from_secs(300);

        for request in [
            IpcRequest::WearSamplingEnable,
            IpcRequest::WearSamplingEnableFor {
                display: "oled".to_owned(),
            },
        ] {
            assert!(
                response_timeout(&request) > daemon_consent_window,
                "{request:?} must outlive the daemon's consent window"
            );
        }
    }

    #[test]
    fn set_response_timeout_applies_the_deadline_for_each_request() {
        use dormant_core::ipc_proto::BlankRequestMode;
        use std::io::Write;

        let display = || "oled".to_owned();
        let deadlines = [
            (IpcRequest::Status, 10),
            (
                IpcRequest::Pause {
                    rule: None,
                    duration_s: None,
                },
                10,
            ),
            (IpcRequest::Resume { rule: None }, 10),
            (
                IpcRequest::Blank {
                    display: display(),
                    mode: BlankRequestMode::Soft,
                },
                10,
            ),
            (IpcRequest::Wake { display: display() }, 10),
            (IpcRequest::Events, 10),
            (IpcRequest::Reload, 10),
            (IpcRequest::Doctor, 10),
            (IpcRequest::EmergencyWake, 10),
            (
                IpcRequest::Exercise {
                    display: display(),
                    force_unobserved: false,
                },
                25,
            ),
            (
                IpcRequest::SwitchToLocal {
                    display: display(),
                    force: true,
                },
                120,
            ),
            (
                IpcRequest::SwitchToPeer {
                    display: display(),
                    force: true,
                },
                120,
            ),
            (IpcRequest::WearSamplingEnable, 310),
            (
                IpcRequest::WearSamplingEnableFor { display: display() },
                310,
            ),
            (IpcRequest::WearSamplingStatus, 10),
            (IpcRequest::WearSamplingStatusFor { display: display() }, 10),
            (IpcRequest::WearSamplingDisable { forget: false }, 35),
            (
                IpcRequest::WearSamplingDisableFor {
                    display: display(),
                    forget: false,
                },
                35,
            ),
        ];

        for (request, seconds) in deadlines {
            let (client, mut daemon) = UnixStream::pair().expect("local socket pair");
            set_response_timeout(&client, &request).expect("set response timeout");
            daemon.write_all(b"{\"ok\":true}\n").expect("write reply");
            let response = read_response(&client, &request).expect("read successful reply");

            assert!(response.ok);
            assert_eq!(
                client.read_timeout().expect("read socket option"),
                Some(Duration::from_secs(seconds)),
                "{request:?} must apply its response deadline"
            );
        }
    }

    #[test]
    fn read_response_preserves_the_configured_socket_timeout() {
        use std::io::Write;

        let (client, mut daemon) = UnixStream::pair().expect("local socket pair");
        let configured = Some(Duration::from_secs(1));
        client
            .set_read_timeout(configured)
            .expect("set socket timeout");
        daemon.write_all(b"{\"ok\":true}\n").expect("write reply");

        assert!(read_response(&client, &IpcRequest::Status).unwrap().ok);
        assert_eq!(
            client.read_timeout().expect("read socket option"),
            configured,
            "reading the reply must not set a socket option after the request"
        );
    }

    #[test]
    fn read_response_distinguishes_eof_invalid_json_and_invalid_utf8() {
        use std::io::Write;

        let cases = [
            (&b"not JSON\n"[..], "parse daemon response"),
            (&b"\xff\n"[..], "read response from daemon"),
            (
                &b""[..],
                "daemon closed connection before sending a response",
            ),
        ];
        for (frame, message) in cases {
            let (client, mut daemon) = UnixStream::pair().expect("local socket pair");
            set_response_timeout(&client, &IpcRequest::Status).expect("set response timeout");
            daemon.write_all(frame).expect("write reply fixture");
            drop(daemon);

            let error = read_response(&client, &IpcRequest::Status).expect_err("bad daemon reply");
            assert_eq!(
                error.to_string(),
                message,
                "bad daemon reply {frame:?} must not be misclassified"
            );
        }
    }

    #[test]
    fn missing_daemon_has_a_socket_hint_and_is_a_connect_failure() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("absent.sock");

        let error = send_request(&socket, &IpcRequest::Status)
            .expect_err("the missing socket must fail to connect");
        let message = error.to_string();
        assert!(
            message.contains("daemon not running") && message.contains("--socket"),
            "the connection error must retain the daemon and socket hints: {message}"
        );
        assert!(message.contains(&*socket.to_string_lossy()));

        let outcome = send_request_typed(&socket, &IpcRequest::Doctor);
        assert!(
            matches!(outcome, IpcSendOutcome::ConnectFailed(_)),
            "an absent daemon must not appear to accept the request: {outcome:?}"
        );
    }

    /// A foreign/unrecognized `"event"` tag must deserialize to
    /// `DaemonEvent::Unknown` instead of erroring the iterator — an older
    /// `dormantctl` talking to a newer daemon must keep streaming past
    /// event kinds it doesn't understand yet.
    #[test]
    fn event_stream_yields_ok_unknown_for_foreign_tag() {
        let lines = b"{\"event\":\"from_the_future\",\"x\":1}\n" as &[u8];
        let mut s = EventStream::from_reader_for_test(BufReader::new(lines));
        assert!(matches!(s.next(), Some(Ok(DaemonEvent::Unknown))));
    }

    #[test]
    fn subscribed_sentinel_deserializes_to_known_event() {
        let event: DaemonEvent = serde_json::from_str("{\"event\":\"subscribed\"}").unwrap();
        assert!(matches!(event, DaemonEvent::Subscribed));
    }

    #[test]
    fn future_event_tag_deserializes_to_unknown() {
        let event: DaemonEvent = serde_json::from_str("{\"event\":\"some_future_tag\"}").unwrap();
        assert!(matches!(event, DaemonEvent::Unknown));
    }

    // ── Fix C (#138): exit code stability ─────────────────────────────

    /// `check_response` on a non-ok `IpcResponse` must return `Err` so the
    /// CLI exits non-zero.  This is the client-side half of the exit-code
    /// contract; the server-side asserts the mapping.
    #[test]
    fn check_response_errors_on_non_ok_response() {
        let resp = IpcResponse {
            ok: false,
            error: Some("write failed: E_DISPLAY_IO".to_string()),
            snapshot: None,
            doctor_report: None,
            emergency_report: None,
            exercise_report: None,
            wear_sampling: None,
            wear_sampling_status: None,
            wear_sampling_statuses: None,
            switch_outcome: None,
        };
        let result = check_response(&resp);
        assert!(result.is_err(), "non-ok response must produce an error");
        let err = format!("{}", result.unwrap_err());
        assert!(
            err.contains("write failed"),
            "error must preserve the failure detail, got: {err}"
        );
    }

    #[test]
    fn check_response_ok_on_success_response() {
        let resp = IpcResponse {
            ok: true,
            error: None,
            snapshot: None,
            doctor_report: None,
            emergency_report: None,
            exercise_report: None,
            wear_sampling: None,
            wear_sampling_status: None,
            wear_sampling_statuses: None,
            switch_outcome: None,
        };
        assert!(check_response(&resp).is_ok());
    }

    #[test]
    fn event_stream_yields_pending_event_before_reader() {
        let lines = b"{\"event\":\"from_the_future\"}\n" as &[u8];
        let mut stream = EventStream {
            reader: BufReader::new(lines),
            pending: Some(DaemonEvent::ConfigReloaded),
        };

        assert!(matches!(
            stream.next(),
            Some(Ok(DaemonEvent::ConfigReloaded))
        ));
        assert!(matches!(stream.next(), Some(Ok(DaemonEvent::Unknown))));
    }

    #[test]
    fn event_shutdown_ends_reads_while_daemon_socket_is_still_open() {
        let (reader, _daemon) = UnixStream::pair().expect("local socket pair");
        reader.set_nonblocking(true).unwrap();
        let shutdown = EventShutdown::from_stream(reader.try_clone().unwrap());
        let mut stream = EventStream::from_reader(BufReader::new(reader));

        shutdown.shutdown().unwrap();

        let event = stream.next();
        assert!(
            event.is_none(),
            "shutdown must end reads without waiting for the peer to close: {event:?}"
        );
    }

    #[test]
    fn event_stream_accepts_a_frame_at_the_limit_and_rejects_one_byte_more() {
        const MAX_FRAME_BYTES: usize = 1_048_576;

        for frame_bytes in [MAX_FRAME_BYTES, MAX_FRAME_BYTES + 1] {
            let mut frame = b"{\"event\":\"config_reloaded\"}".to_vec();
            frame.resize(frame_bytes - 1, b' ');
            frame.push(b'\n');
            let mut stream = EventStream::from_reader_for_test(BufReader::new(frame.as_slice()));
            let item = stream
                .next()
                .expect("a frame must produce an event or error");

            if frame_bytes == MAX_FRAME_BYTES {
                assert!(
                    matches!(item, Ok(DaemonEvent::ConfigReloaded)),
                    "an event frame at the byte limit must be accepted: {item:?}"
                );
            } else {
                let error = item.expect_err("an event frame over the byte limit must be rejected");
                assert!(
                    error.to_string().contains("exceeds maximum length"),
                    "oversize must be reported as a length error: {error:#}"
                );
            }
        }
    }

    #[test]
    fn event_stream_readiness_treats_timeout_as_idle_and_retries_only_interrupts() {
        use std::io::{Error, ErrorKind};

        assert!(
            !poll_event_stream_ready(|| 0, || ErrorKind::PermissionDenied.into())
                .expect("a poll timeout is not an I/O error"),
            "a poll timeout must not start a blocking read"
        );

        let mut responses = [-1, 1].into_iter();
        let ready = poll_event_stream_ready(
            || responses.next().expect("the second poll succeeds"),
            || ErrorKind::Interrupted.into(),
        )
        .expect("an interrupted poll must be retried");
        assert!(ready, "the poll after interruption must report readiness");

        let mut failed = Some(-1);
        let error = poll_event_stream_ready(
            || failed.take().expect("a permanent error must not retry"),
            || ErrorKind::PermissionDenied.into(),
        )
        .expect_err("a permanent error must propagate");
        assert_eq!(
            error.downcast_ref::<Error>().map(Error::kind),
            Some(ErrorKind::PermissionDenied)
        );
    }
}

#[cfg(all(windows, test))]
mod windows_tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    /// Unique pipe name per test so parallel runs cannot collide.
    fn unique_pipe_name(tag: &str) -> String {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        format!(
            r"\\.\pipe\dormant-client-test-{tag}-{}-{n}",
            std::process::id()
        )
    }

    fn ok_response() -> IpcResponse {
        IpcResponse {
            ok: true,
            error: None,
            snapshot: None,
            doctor_report: None,
            emergency_report: None,
            exercise_report: None,
            wear_sampling: None,
            wear_sampling_status: None,
            wear_sampling_statuses: None,
            switch_outcome: None,
        }
    }

    /// Round-trip over a real Windows named pipe: the client opens the pipe,
    /// sends a request, and reads the response the server writes back.
    // `#[tokio::test]`, not `#[test]`: `ServerOptions::create` registers the
    // pipe handle with the Tokio reactor, so it panics with "there is no
    // reactor running" outside a runtime context.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn windows_named_pipe_round_trip() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let pipe_name = unique_pipe_name("round-trip");
        let server = crate::ipc_pipe_security::create_current_user_test_pipe(&pipe_name)
            .expect("create a pipe with the current user as owner");

        let server_task = tokio::spawn(async move {
            server.connect().await.expect("client connects to the pipe");
            let mut reader = BufReader::new(server);
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("read request");
            let response = serde_json::to_string(&ok_response()).unwrap();
            reader
                .get_mut()
                .write_all(format!("{response}\n").as_bytes())
                .await
                .expect("write response");
        });

        let path = PathBuf::from(&pipe_name);
        let request = IpcRequest::Status;
        let response = tokio::task::spawn_blocking(move || send_request(&path, &request))
            .await
            .expect("client task joins")
            .expect("round-trip succeeds");

        assert!(response.ok, "server response must round-trip");
        server_task.await.expect("server task completes");
    }

    /// A server that accepts but never answers must make the client return the
    /// timeout error within the expected window.  The client runs on a std
    /// thread and the test waits on a channel with a hard bound, so a broken
    /// timeout fails the test instead of parking the suite.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn windows_send_request_times_out_when_daemon_never_replies() {
        let pipe_name = unique_pipe_name("timeout");
        let server = crate::ipc_pipe_security::create_current_user_test_pipe(&pipe_name)
            .expect("create a pipe with the current user as owner");

        let server_task = tokio::spawn(async move {
            server.connect().await.expect("client connects to the pipe");
            // Hold the connection open and never answer.
            tokio::time::sleep(Duration::from_secs(60)).await;
        });

        let path = PathBuf::from(&pipe_name);
        let request = IpcRequest::Status;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(send_request(&path, &request));
        });

        let start = Instant::now();
        let result = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("client must return within 30s");
        let elapsed = start.elapsed();

        server_task.abort();
        let error = result.expect_err("a stalled daemon must time out");
        assert!(
            format!("{error:#}").contains("timed out"),
            "timeout must be explicit: {error:#}"
        );
        assert!(
            elapsed < Duration::from_secs(30),
            "timeout must fire within the bound, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn windows_named_pipe_rejects_another_owner() {
        let pipe_name = unique_pipe_name("other-owner");
        let _server = crate::ipc_pipe_security::create_test_pipe(&pipe_name, "O:BAD:(A;;FA;;;WD)")
            .expect(
                "test runner must be elevated to create a pipe owned by BUILTIN\\Administrators",
            );

        let error = connect(Path::new(&pipe_name))
            .expect_err("the client must refuse a pipe not owned by the current user");
        let error = error.to_string();
        assert!(
            error.contains(&pipe_name),
            "error must name the pipe: {error}"
        );
        assert!(
            error.contains("not owned by the current user"),
            "error must identify the owner mismatch: {error}"
        );
    }

    #[tokio::test]
    async fn windows_emergency_wake_rejects_another_owner() {
        let pipe_name = unique_pipe_name("emergency-other-owner");
        let server = crate::ipc_pipe_security::create_test_pipe(&pipe_name, "O:BAD:(A;;FA;;;WD)")
            .expect(
                "test runner must be elevated to create a pipe owned by BUILTIN\\Administrators",
            );

        let error = tokio::time::timeout(
            Duration::from_secs(2),
            send_request_async(Path::new(&pipe_name), &IpcRequest::EmergencyWake),
        )
        .await
        .expect("reject the owner before waiting for a response")
        .expect_err("the client must reject a pipe owned by another SID");
        drop(server);
        assert!(
            error.to_string().contains("not owned by the current user"),
            "expected named-pipe owner rejection: {error:#}"
        );
    }

    /// A missing pipe must produce the same "is the daemon running?" hint the
    /// Unix `ENOENT` path produces.
    #[test]
    fn windows_missing_pipe_reports_daemon_not_running() {
        let pipe_name = unique_pipe_name("missing");
        let path = PathBuf::from(&pipe_name);
        let error = send_request(&path, &IpcRequest::Status)
            .expect_err("a missing pipe must fail to connect");
        assert!(
            format!("{error:#}").contains("daemon not running"),
            "missing pipe must produce the friendly hint: {error:#}"
        );
    }
}

/// Check an [`IpcResponse`] for success, printing "ok" or returning an error.
///
/// # Errors
///
/// Returns an error with the daemon's error message if `resp.ok` is false.
pub fn check_response(resp: &IpcResponse) -> Result<()> {
    if resp.ok {
        println!("ok");
        Ok(())
    } else {
        anyhow::bail!("{}", resp.error.as_deref().unwrap_or("unknown error"))
    }
}

#[cfg(unix)]
fn set_response_timeout(stream: &UnixStream, request: &IpcRequest) -> Result<()> {
    // Set the timeout before writing the request. On macOS, this socket
    // option cannot be set after the daemon closes the connection.
    stream
        .set_read_timeout(Some(response_timeout(request)))
        .context("set daemon response timeout")
}

#[cfg(unix)]
fn read_response(stream: &UnixStream, request: &IpcRequest) -> Result<IpcResponse> {
    use std::io::BufRead;

    let timeout = response_timeout(request);
    let mut reader = BufReader::new(stream);
    let mut response_line = String::new();
    match reader.read_line(&mut response_line) {
        Ok(0) => anyhow::bail!("daemon closed connection before sending a response"),
        Ok(_) => serde_json::from_str(response_line.trim()).context("parse daemon response"),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) =>
        {
            anyhow::bail!(
                "daemon response timed out after {} seconds",
                timeout.as_secs()
            )
        }
        Err(error) => Err(error).context("read response from daemon"),
    }
}

/// Read one newline-terminated line from a Windows named-pipe handle with a
/// deadline.
///
/// `std::fs::File` has no `set_read_timeout`, and a Windows named pipe has no
/// synchronous read-timeout primitive, so the blocking `read_line` runs on a
/// dedicated thread and the caller waits on a channel with `recv_timeout`.
///
/// Cost: if the daemon never answers, the reader thread stays parked in
/// `read_line` until the process exits.  `dormantctl` is a short-lived CLI, so
/// that is acceptable; the long-lived tray uses the event stream, not this
/// path.
///
/// Returns `Ok(None)` on EOF, `Ok(Some(line))` on a line, and an
/// [`std::io::ErrorKind::TimedOut`] error when the deadline elapses — the same
/// shape the Unix `set_read_timeout` path produces.
#[cfg(windows)]
fn read_line_with_timeout(
    stream: &Transport,
    timeout: Duration,
) -> std::io::Result<Option<String>> {
    use std::io::BufRead;

    let mut reader = stream.try_clone()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let result = BufReader::new(&mut reader).read_line(&mut line);
        let _ = tx.send((result, line));
    });

    match rx.recv_timeout(timeout) {
        Ok((Ok(0), _)) => Ok(None),
        Ok((Ok(_), line)) => Ok(Some(line)),
        Ok((Err(error), _)) => Err(error),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "daemon response timed out",
        )),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(std::io::Error::other(
            "daemon reader thread exited unexpectedly",
        )),
    }
}

/// Read the daemon's response over a Windows named pipe.
///
/// Mirrors the Unix `set_read_timeout` path: EOF, a parse error, and a
/// deadline expiry produce the same messages.
#[cfg(windows)]
fn read_response(stream: &Transport, request: &IpcRequest) -> Result<IpcResponse> {
    let timeout = response_timeout(request);

    match read_line_with_timeout(stream, timeout) {
        Ok(None) => anyhow::bail!("daemon closed connection before sending a response"),
        Ok(Some(response_line)) => {
            serde_json::from_str(response_line.trim()).context("parse daemon response")
        }
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => anyhow::bail!(
            "daemon response timed out after {} seconds",
            timeout.as_secs()
        ),
        Err(error) => Err(error).context("read response from daemon"),
    }
}

fn response_timeout(request: &IpcRequest) -> Duration {
    match request {
        // Status bounds its snapshot at two seconds; pause/resume/blank/wake/reload
        // acknowledge queued work; events owns a two-second readiness handshake;
        // doctor caps its snapshot/probes at two/five seconds; and emergency-wake
        // caps the daemon fast-path at two (`dormantd/src/ipc.rs:313-341`, `656-786`,
        // `865-875`; `dormant-doctor/src/service.rs:68-75`; `client.rs:27-29`).
        IpcRequest::Status
        | IpcRequest::Pause { .. }
        | IpcRequest::Resume { .. }
        | IpcRequest::Blank { .. }
        | IpcRequest::Wake { .. }
        | IpcRequest::Lock { .. }
        | IpcRequest::Unlock { .. }
        | IpcRequest::Events
        | IpcRequest::Reload
        | IpcRequest::Doctor
        | IpcRequest::EmergencyWake => IPC_RESPONSE_TIMEOUT,
        // The daemon's hardware exercise bound is twenty seconds
        // (`dormantd/src/ipc.rs:788-820`).
        IpcRequest::Exercise { .. } => EXERCISE_RESPONSE_TIMEOUT,
        // No daemon-side bound exists for operator-configured switch hooks; this
        // pragmatic ceiling is tracked as a follow-up daemon issue.
        IpcRequest::SwitchToLocal { .. } | IpcRequest::SwitchToPeer { .. } => {
            SWITCH_RESPONSE_TIMEOUT
        }
        // The daemon gives portal consent five minutes
        // (`dormantd/src/active_sampler.rs:39`).
        IpcRequest::WearSamplingEnable | IpcRequest::WearSamplingEnableFor { .. } => {
            CONSENT_INTERACTION_RESPONSE_TIMEOUT
        }
        // Status only borrows the sampler registry
        // (`dormantd/src/ipc.rs:458-472`, `540-568`).
        IpcRequest::WearSamplingStatus | IpcRequest::WearSamplingStatusFor { .. } => {
            IPC_RESPONSE_TIMEOUT
        }
        // The CLI's outer disable wrapper permits thirty seconds
        // (`dormantctl/src/cmd_wear.rs:14`, `233-248`).
        IpcRequest::WearSamplingDisable { .. } | IpcRequest::WearSamplingDisableFor { .. } => {
            WEAR_SAMPLING_DISABLE_RESPONSE_TIMEOUT
        }
    }
}

/// Connect to the daemon's Unix socket.
#[cfg(unix)]
fn connect(socket_path: &Path) -> Result<Transport> {
    UnixStream::connect(socket_path).with_context(|| {
        format!(
            "daemon not running at '{}'?\n\
             Start dormantd first, or check the socket path with --socket",
            socket_path.display(),
        )
    })
}

#[cfg(windows)]
const ERROR_PIPE_BUSY: i32 = 231;
#[cfg(windows)]
const PIPE_BUSY_RETRIES: u32 = 5;
#[cfg(windows)]
const PIPE_BUSY_BACKOFF: Duration = Duration::from_millis(50);

/// Connect to the daemon's named pipe.
///
/// Opening a pipe can fail with `ERROR_PIPE_BUSY` (231) when every instance is
/// momentarily taken; the daemon creates the next instance immediately after
/// accepting, so a short bounded retry rides that out.  A missing pipe
/// (`ERROR_FILE_NOT_FOUND`) produces the same "is the daemon running?" hint the
/// Unix `ENOENT` path produces.
#[cfg(windows)]
fn connect(socket_path: &Path) -> Result<Transport> {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;

    // A server must not get an impersonation-level token before the owner check.
    // security_qos_flags adds SECURITY_SQOS_PRESENT.
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .security_qos_flags(SECURITY_IDENTIFICATION);
    let mut attempt = 0;
    loop {
        match options.open(socket_path) {
            Ok(file) => {
                crate::ipc_pipe_security::require_current_user_owner(&file, socket_path)?;
                return Ok(file);
            }
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempt < PIPE_BUSY_RETRIES =>
            {
                attempt += 1;
                std::thread::sleep(PIPE_BUSY_BACKOFF);
            }
            Err(error) => {
                return Err(anyhow::Error::new(error).context(format!(
                    "daemon not running at '{}'?\n\
                     Start dormantd first, or check the socket path with --socket",
                    socket_path.display(),
                )));
            }
        }
    }
}

#[cfg(windows)]
async fn connect_pipe_async(
    socket_path: &Path,
) -> Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use tokio::net::windows::named_pipe::ClientOptions;
    use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;

    // The server must not get an impersonation-level token before the owner check.
    let mut options = ClientOptions::new();
    options.security_qos_flags(SECURITY_IDENTIFICATION);
    let mut attempt = 0;
    loop {
        match options.open(socket_path) {
            Ok(pipe) => {
                crate::ipc_pipe_security::require_current_user_owner(&pipe, socket_path)?;
                return Ok(pipe);
            }
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempt < PIPE_BUSY_RETRIES =>
            {
                attempt += 1;
                tokio::time::sleep(PIPE_BUSY_BACKOFF).await;
            }
            Err(error) => {
                return Err(error).with_context(|| format!("connect to {}", socket_path.display()));
            }
        }
    }
}
