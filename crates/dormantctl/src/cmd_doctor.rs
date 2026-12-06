//! `dormantctl doctor` — hardware/connectivity verification.
//!
//! Runs probes against configured sensors, displays, and credentials to
//! diagnose connectivity and capability issues without needing a running
//! daemon.  Probe logic is delegated to the `dormant-doctor` crate; this
//! module handles CLI argument parsing, config loading, table rendering, and
//! exit-code mapping.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Parser;
use comfy_table::Color;
use comfy_table::ContentArrangement;
use comfy_table::{Cell, Row, Table};
use dormant_core::config::schema::Credentials;
use dormant_core::config::{Strictness, load_config, load_credentials};
use dormant_core::ipc_proto::IpcRequest;
use dormant_core::paths;
use dormant_core::rules::{ExerciseReport, ExerciseStep, ExerciseVerdict};
use dormant_doctor::{DraftContext, ProbeResult, ProbeStatus};
use serde::Deserialize;

use dormantctl::client;
use std::io;

#[derive(Deserialize)]
struct DraftConsent {
    token: String,
    #[serde(default)]
    portal_persistent_ids: Vec<String>,
}

impl dormant_doctor::ConsentSecrets for DraftConsent {
    fn token(&self) -> &str {
        &self.token
    }

    fn persistent_ids(&self) -> &[String] {
        &self.portal_persistent_ids
    }
}

fn load_draft_consent() -> Option<DraftConsent> {
    let path = paths::state_dir().join("screencast-consent.json");
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

// ── DoctorOutcome ───────────────────────────────────────────────────────────────

/// The outcome of a `doctor` invocation: exit code + optional message.
#[derive(Debug, Clone, PartialEq)]
pub enum DoctorOutcome {
    /// All probes passed or were skipped.
    AllOk,
    /// At least one probe failed.
    SomeFailed,
    /// The subcommand is not yet supported (exit 3).
    NotSupported(String),
}

// ── CLI ─────────────────────────────────────────────────────────────────────────

/// Diagnose hardware and connectivity.
#[derive(Parser, Debug, Clone)]
pub struct DoctorArgs {
    /// Path to the config file.
    #[arg(long)]
    pub config: Option<PathBuf>,

    /// Path to the credentials file.
    #[arg(long)]
    pub credentials: Option<PathBuf>,

    /// After running the full offline probe set, write a ready-to-file bug
    /// report draft to PATH (default `./dormant-issue-<YYYY-MM-DD>.md`).
    /// Mutually exclusive with `--draft-feature` and any subcommand — the
    /// draft always runs the full offline probe set (checked at runtime,
    /// not by clap, since a subcommand can't be a `conflicts_with` target
    /// in derive).
    ///
    /// `String`, not `PathBuf`: clap v4's `PathBuf` value parser rejects an
    /// empty string outright (even via `default_missing_value`), so an
    /// empty marker for "use the default filename" has to travel as a
    /// plain string and get converted at the call site.
    #[arg(
        long,
        value_name = "PATH",
        num_args = 0..=1,
        default_missing_value = "",
        conflicts_with = "draft_feature"
    )]
    pub report_issue: Option<String>,

    /// After running the full offline probe set, write a ready-to-file
    /// feature request draft to PATH (default
    /// `./dormant-feature-<YYYY-MM-DD>.md`). Mutually exclusive with
    /// `--report-issue` and any subcommand.
    #[arg(long, value_name = "PATH", num_args = 0..=1, default_missing_value = "")]
    pub draft_feature: Option<String>,

    #[command(subcommand)]
    pub subcommand: Option<DoctorSubcommand>,
}

#[derive(clap::Subcommand, Debug, Clone)]
pub enum DoctorSubcommand {
    /// Probe DDC/CI displays.
    Ddcci,
    /// Probe a USB LD2410 radar sensor.
    Usb {
        /// Serial port path (e.g. `/dev/ttyUSB0`).
        port: String,
        /// Baud rate (default 256000).
        #[arg(long, default_value = "256000")]
        baud: u32,
    },
    /// Probe MQTT sensors.
    Mqtt,
    /// Probe Home Assistant WebSocket sensors.
    Ha,
    /// Validate configuration.
    Config,
    /// Probe `KWin` DPMS (not yet supported).
    Kwin,
    /// Probe the macOS idle clock (two bounded raw readings, `Fail` when
    /// they are identical). macOS only.
    MacosIdle,
    /// Probe macOS display-sleep API availability and current per-display
    /// asleep/awake state. Read-only — never blanks or wakes a display.
    /// macOS only.
    MacosDisplaySleep,
    /// List stable CoreGraphics display selectors. macOS only.
    MacosDisplayCatalog,
    /// Probe active macOS power assertions preventing display sleep.
    /// `Fail` when a dormant-owned assertion is still active. macOS only.
    MacosPower,
    /// Probe the Windows idle clock (two bounded raw readings, `Fail` when
    /// they are identical). Windows only.
    WindowsIdle,
    /// Probe Samsung Tizen displays (reachability, power state, token).
    Samsung,
    /// Probe the evdev input-filter backend — confirms `/dev/input/event*`
    /// nodes are readable when `ignore_devices` is configured.
    InputFilter,
    /// Control-path verification: blank → read → wake → read → restore a
    /// single display and report whether each step demonstrably moved the
    /// panel.
    ///
    /// Routes through the daemon (Option B per the design doc). The
    /// daemon pauses the target's rule(s) for the exercise window, runs
    /// the sequence on its live controllers, and replies with a per-step
    /// report. Exit code is non-zero only when at least one step verdict
    /// is `Failed` — a confirmable panel that did not move despite the
    /// command returning `Ok`.
    Exercise {
        /// Display id to exercise (must match a `[displays.<id>]` key in
        /// the daemon's loaded config).
        display: String,
        /// Let the test run before the first input observation on a shared display.
        #[arg(long)]
        force_unobserved: bool,
    },
}

// ── Run ─────────────────────────────────────────────────────────────────────────

/// Run the `doctor` command.
///
/// # Errors
///
/// Propagates I/O and config-loading errors.
pub fn run(args: &DoctorArgs) -> Result<DoctorOutcome> {
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(run_async(args))
}

#[allow(clippy::too_many_lines)] // match arms are mechanical dispatches, not logic
async fn run_async(args: &DoctorArgs) -> Result<DoctorOutcome> {
    if args.report_issue.is_some() || args.draft_feature.is_some() {
        if args.subcommand.is_some() {
            anyhow::bail!(
                "--report-issue / --draft-feature run the full offline probe set and \
                 cannot be combined with a doctor subcommand"
            );
        }
        // The space form (`--report-issue ddcci`) is syntactically
        // ambiguous to clap — an optional-value flag greedily consumes the
        // next bare token as its PATH, so `ddcci` never reaches
        // `args.subcommand` and the check above can't catch it. Reject it
        // explicitly here by name, built from the actual subcommand list
        // (not a hand-maintained parallel list that can drift).
        for (flag, requested) in [
            ("--report-issue", args.report_issue.as_deref()),
            ("--draft-feature", args.draft_feature.as_deref()),
        ] {
            if let Some(value) = requested
                && is_known_subcommand_name(value)
            {
                anyhow::bail!(
                    "'{value}' looks like a doctor subcommand name, not a file path — \
                     {flag} runs the full offline probe set and cannot take a \
                     subcommand as its argument. Use `{flag}=./{value}` if you really \
                     want a file named '{value}'."
                );
            }
        }
        return run_draft(args).await;
    }

    // Bare doctor (no subcommand, no draft flag) routes through the live
    // daemon when reachable — see `run_bare_with_socket` for the contract.
    // This branch is hit only for explicit subcommands; the dispatch in
    // `main.rs` takes the bare path before reaching here.
    if args.subcommand.is_none() && args.report_issue.is_none() && args.draft_feature.is_none() {
        unreachable!("bare doctor is dispatched by main.rs with the resolved socket path")
    }

    match &args.subcommand {
        Some(DoctorSubcommand::Ddcci) => {
            #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
            {
                let results = vec![dormant_doctor::probe_ddcci().await];
                print_table(&results);
                Ok(outcome(&results))
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
            {
                Ok(DoctorOutcome::NotSupported("ddcci".into()))
            }
        }
        Some(DoctorSubcommand::Usb { port, baud }) => {
            let results = vec![dormant_doctor::probe_usb(port, *baud).await];
            print_table(&results);
            Ok(outcome(&results))
        }
        Some(DoctorSubcommand::Mqtt) => {
            let (cfg, creds, note) = load_config_and_creds(args)?;
            if let Some(n) = &note {
                println!("{n}");
            }
            let results = dormant_doctor::probe_mqtt_all(&cfg, &creds).await;
            print_table(&results);
            Ok(outcome(&results))
        }
        Some(DoctorSubcommand::Ha) => {
            let (cfg, creds, note) = load_config_and_creds(args)?;
            if let Some(n) = &note {
                println!("{n}");
            }
            let results = dormant_doctor::probe_ha_all(&cfg, &creds).await;
            print_table(&results);
            Ok(outcome(&results))
        }
        Some(DoctorSubcommand::Config) => {
            let (results, note) = probe_config(args);
            if let Some(n) = &note {
                println!("{n}");
            }
            print_table(&results);
            Ok(outcome(&results))
        }
        Some(DoctorSubcommand::Kwin) => Ok(DoctorOutcome::NotSupported("kwin-dpms".into())),
        Some(DoctorSubcommand::MacosIdle) => run_macos_idle().await,
        Some(DoctorSubcommand::MacosDisplaySleep) => run_macos_display_sleep().await,
        Some(DoctorSubcommand::MacosDisplayCatalog) => run_macos_display_catalog().await,
        Some(DoctorSubcommand::MacosPower) => run_macos_power().await,
        Some(DoctorSubcommand::WindowsIdle) => run_windows_idle().await,
        Some(DoctorSubcommand::Samsung) => {
            let (cfg, creds, note) = load_config_and_creds(args)?;
            if let Some(n) = &note {
                println!("{n}");
            }
            let results = dormant_doctor::probe_samsung(&cfg, &creds).await;
            print_table(&results);
            Ok(outcome(&results))
        }
        Some(DoctorSubcommand::InputFilter) => {
            let (cfg, _creds, note) = load_config_and_creds(args)?;
            if let Some(n) = &note {
                println!("{n}");
            }
            let ignore_devices: Option<Vec<String>> = Some(cfg.input_filter.ignore_devices.clone());
            let results = vec![dormant_doctor::probe_input_filter(
                ignore_devices.as_deref(),
            )];
            print_table(&results);
            Ok(outcome(&results))
        }
        Some(DoctorSubcommand::Exercise { .. }) => {
            // The doctor's CLI shape doesn't surface `--socket` (that's a
            // global on the parent `dormantctl` parser), so the exercise
            // subcommand is handled in `main.rs` after the socket path is
            // resolved.  Any path that reaches here means the parser was
            // wired up wrong.
            unreachable!("doctor exercise is dispatched by main.rs with the resolved socket path")
        }
        None => {
            // Bare doctor is dispatched by `main.rs` with the resolved
            // socket path (see [`run_bare_with_socket`]). The bare
            // route is structurally different from the explicit
            // subcommands — it consults the live daemon's owned-state
            // snapshot via IPC first and only opens the cold offline
            // probe set on a connection failure — so it can't share
            // the entry point. Any path that reaches here means the
            // parser was wired up wrong.
            unreachable!("bare doctor is dispatched by main.rs with the resolved socket path")
        }
    }
}

// ── Bare doctor (live daemon first, offline fallback) ────────────────────────────
//
// Issue #202: bare `dormantctl doctor` previously opened the configured USB
// serial port directly, stealing frames from the live sensor that the daemon
// already owns. The fix routes bare doctor through IPC (`IpcRequest::Doctor`)
// and only opens the cold offline probe set when the daemon is unreachable.

/// Test-only seam: incremented every time the bare doctor enters the offline
/// fallback. Asserting `0` after a reachable-daemon test is the red-green
/// evidence that the live path is actually being taken (not just the
/// unreachable-daemon fallback). Mirrors the `probe_usb` contract spelled
/// out in the Task 12 plan.
#[cfg(test)]
type OfflineInvocationCounter = std::sync::atomic::AtomicUsize;

pub fn run_bare_with_socket(args: &DoctorArgs, socket_path: &Path) -> Result<DoctorOutcome> {
    run_bare_with_socket_inner(args, socket_path, None)
}

fn run_bare_with_socket_inner(
    args: &DoctorArgs,
    socket_path: &Path,
    #[cfg(test)] offline_counter: Option<&OfflineInvocationCounter>,
    #[cfg(not(test))] _offline_counter: Option<&()>,
) -> Result<DoctorOutcome> {
    // 1. Try the live daemon. A `Doctor` request goes to the
    //    `DoctorService` which reports owned USB / DDC / etc from the
    //    live `StateSnapshot` (never re-opens the port).
    //
    //    Issue #202 makes the connect/post-connect distinction
    //    load-bearing: the cold offline probe set is only safe to run
    //    on a CONNECT failure (the daemon is not up, the serial port
    //    is not held by anyone). A post-connect failure means the
    //    daemon IS up and likely owns the port — reopening for the
    //    cold probe set re-introduces the #202 frame-steal.
    match client::send_request_typed(socket_path, &IpcRequest::Doctor) {
        client::IpcSendOutcome::Ok(resp) if resp.ok => {
            if let Some(report) = &resp.doctor_report {
                let results = doctor_report_to_probe_results(report);
                print_table(&results);
                return Ok(outcome(&results));
            }
            // `ok: true` with no report is a wire-shape bug on the daemon
            // side. The daemon is reachable, so do not reopen hardware
            // through the cold probe set.
            eprintln!("error: daemon returned ok but no doctor_report");
            return Ok(DoctorOutcome::SomeFailed);
        }
        client::IpcSendOutcome::Ok(resp) => {
            // Daemon reachable, but it rejected the request. Respect the
            // verdict — do NOT reopen the port.
            eprintln!(
                "error: doctor failed: {}",
                resp.error.as_deref().unwrap_or("unknown")
            );
            return Ok(DoctorOutcome::SomeFailed);
        }
        client::IpcSendOutcome::ConnectFailed(_) => {
            // Only case the plan permits the cold probe set to run in.
        }
        client::IpcSendOutcome::PostConnectError(e) => {
            // Daemon accepted the connection then dropped / garbled the
            // response. The daemon is reachable (and likely owns the
            // port); re-opening for the cold probe set would re-create
            // #202. Respect the daemon's reachability.
            eprintln!(
                "error: doctor failed after connecting to daemon: {e:#} \
                 (not falling back to offline — the daemon is reachable \
                  and likely owns the sensor)"
            );
            return Ok(DoctorOutcome::SomeFailed);
        }
    }

    run_bare_offline(
        args,
        #[cfg(test)]
        offline_counter,
    )
}

fn run_bare_offline(
    args: &DoctorArgs,
    #[cfg(test)] offline_counter: Option<&OfflineInvocationCounter>,
) -> Result<DoctorOutcome> {
    #[cfg(test)]
    if let Some(counter) = offline_counter {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    // Clone the args so the future owns its inputs (the future may be
    // moved to a worker thread when the caller is inside an existing
    // tokio runtime).
    let args_owned: DoctorArgs = args.clone();
    if tokio::runtime::Handle::try_current().is_ok() {
        // Caller is in a runtime — offload to a dedicated `std::thread`
        // with its own current-thread runtime to avoid re-entering the
        // caller's runtime.  The closure captures only `args_owned`
        // (Send + 'static); the non-Send `probe_all_offline` future
        // is constructed inside `rt.block_on(...)` and never crosses
        // the thread boundary, so safe `std::thread::Builder::spawn`
        // is enough.
        let join = std::thread::Builder::new()
            .spawn(move || -> Result<DoctorOutcome> {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                rt.block_on(async move {
                    let (cfg, creds, note) = load_config_and_creds(&args_owned)?;
                    if let Some(n) = &note {
                        println!("{n}");
                    }
                    let results = dormant_doctor::probe_all_offline(&cfg, &creds).await;
                    print_table(&results);
                    Ok(outcome(&results))
                })
            })
            .map_err(|e| anyhow::anyhow!("spawn bare-offline worker: {e}"))?;
        join.join()
            .map_err(|e| anyhow::anyhow!("bare-offline worker thread panicked: {e:?}"))?
    } else {
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(async move {
            let (cfg, creds, note) = load_config_and_creds(&args_owned)?;
            if let Some(n) = &note {
                println!("{n}");
            }
            let results = dormant_doctor::probe_all_offline(&cfg, &creds).await;
            print_table(&results);
            Ok(outcome(&results))
        })
    }
}

/// Map a wire `DoctorReport` back to the same `ProbeResult` shape the offline
/// path produces so `print_table` / `outcome` stay the single source of
/// truth for rendering. The mapping is the inverse of
/// `dormant_doctor::to_report`; the names + details + category + subject
/// fields are preserved verbatim so the rendered table is byte-for-byte
/// equivalent to the offline path's output (no divergent shape).
fn doctor_report_to_probe_results(report: &dormant_core::doctor::DoctorReport) -> Vec<ProbeResult> {
    use dormant_core::doctor::CheckStatus;
    report
        .checks
        .iter()
        .map(|c| ProbeResult {
            name: c.name.clone(),
            status: match c.status {
                CheckStatus::Ok => ProbeStatus::Pass,
                CheckStatus::Fail => ProbeStatus::Fail,
                CheckStatus::Skip => ProbeStatus::Skip,
                CheckStatus::NotSupported => ProbeStatus::NotSupported,
            },
            detail: c.detail.clone().unwrap_or_default(),
            category: c.category.clone(),
            subject: c.subject.clone(),
        })
        .collect()
}

// ── Doctor-assisted issue drafting ────────────────────────────────────────────────

/// Which draft shape to render — replaces a `"issue"`/`"feature"` string
/// tag so the two paths can't silently drift out of sync (a mistyped
/// literal used to be a one-character bug with no compiler catch).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DraftKind {
    Issue,
    Feature,
}

impl DraftKind {
    fn default_filename(self, today: &str) -> String {
        match self {
            Self::Issue => format!("dormant-issue-{today}.md"),
            Self::Feature => format!("dormant-feature-{today}.md"),
        }
    }
}

/// `doctor --report-issue [PATH]` / `--draft-feature [PATH]`: run the full
/// offline probe set, print the normal table, then write a ready-to-file
/// issue draft. The two flags are mutually exclusive (enforced by clap's
/// `conflicts_with` plus the subcommand check in [`run_async`]).
async fn run_draft(args: &DoctorArgs) -> Result<DoctorOutcome> {
    // Resolve the config path up front — it's needed for the draft context
    // even when load_config_and_creds fails.
    let config_path = paths::resolve_config_path(args.config.as_deref()).map_or_else(
        |_| {
            args.config
                .as_deref()
                .unwrap_or_else(|| std::path::Path::new("<default>"))
                .display()
                .to_string()
        },
        |p| p.display().to_string(),
    );

    // Catch config-load failures so a draft is written even when the config
    // is broken — the user needs a draft to file an issue about it.
    let (ctx, results) = match load_config_and_creds(args) {
        Ok((cfg, creds, note)) => {
            if let Some(n) = &note {
                println!("{n}");
            }
            let results = dormant_doctor::probe_all_offline(&cfg, &creds).await;
            print_table(&results);
            let config_ok = results
                .iter()
                .filter(|r| r.name == "config")
                .all(|r| r.status != ProbeStatus::Fail);
            let consent = load_draft_consent();
            let ctx = DraftContext {
                version: env!("CARGO_PKG_VERSION").to_string(),
                env: dormant_doctor::collect_env(),
                config_path,
                config_ok,
                displays: dormant_doctor::build_display_inventory(&cfg),
                probes: results.clone(),
                secrets: dormant_doctor::SecretSet::collect(
                    &cfg,
                    &creds,
                    consent
                        .as_ref()
                        .map(|record| record as &dyn dormant_doctor::ConsentSecrets),
                ),
            };
            (ctx, results)
        }
        Err(e) => {
            let detail = format!("config load failed: {e:#}");
            let results = vec![ProbeResult::fail("config", &detail)];
            println!("{detail}");
            print_table(&results);
            let ctx = DraftContext {
                version: env!("CARGO_PKG_VERSION").to_string(),
                env: dormant_doctor::collect_env(),
                config_path,
                config_ok: false,
                displays: Vec::new(),
                probes: results.clone(),
                secrets: dormant_doctor::SecretSet::default(),
            };
            (ctx, results)
        }
    };

    let (requested_path, body, kind) = if let Some(p) = &args.report_issue {
        (p, dormant_doctor::render_bug_draft(&ctx), DraftKind::Issue)
    } else if let Some(p) = &args.draft_feature {
        (
            p,
            dormant_doctor::render_feature_draft(&ctx),
            DraftKind::Feature,
        )
    } else {
        unreachable!("run_draft is only called when report_issue or draft_feature is set")
    };

    let today = dormant_doctor::format_date_ymd(std::time::SystemTime::now());
    let base_path = if requested_path.is_empty() {
        PathBuf::from(kind.default_filename(&today))
    } else {
        PathBuf::from(requested_path)
    };
    let write_path = write_draft_atomically(&base_path, &body)
        .await
        .context("write draft")?;
    println!("draft written to {}", write_path.display());

    Ok(outcome(&results))
}

/// True when `name` matches a doctor subcommand's clap-registered name
/// (`ddcci`, `mqtt`, `macos-idle`, …). Built from
/// [`clap::Subcommand::has_subcommand`] against the real
/// [`DoctorSubcommand`] enum — never a hand-maintained parallel list that
/// could silently drift when a subcommand is renamed or added.
fn is_known_subcommand_name(name: &str) -> bool {
    <DoctorSubcommand as clap::Subcommand>::has_subcommand(name)
}

/// Write `body` to a file at `base`, atomically avoiding overwrites.
/// If `base` already exists, suffixes are tried (`base-2`, `base-3`, …)
/// using `create_new(true)` — no check-then-write TOCTOU.
async fn write_draft_atomically(base: &Path, body: &str) -> Result<PathBuf> {
    // Try the base path first.
    match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(base)
        .await
    {
        Ok(mut file) => {
            tokio::io::AsyncWriteExt::write_all(&mut file, body.as_bytes()).await?;
            tokio::io::AsyncWriteExt::flush(&mut file).await?;
            return Ok(base.to_path_buf());
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => { /* fall through to suffix loop */ }
        Err(e) => return Err(e.into()),
    }

    let mut n = 2;
    loop {
        let candidate = suffixed_path(base, n);
        match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
            .await
        {
            Ok(mut file) => {
                tokio::io::AsyncWriteExt::write_all(&mut file, body.as_bytes()).await?;
                tokio::io::AsyncWriteExt::flush(&mut file).await?;
                return Ok(candidate);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                n += 1;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Return the first available path among `base`, `base-2`, `base-3`, … —
/// never silently overwrite an existing draft.
///
/// Suffix is inserted before the file's extension (`dormant-issue-2026-07-18.md`
/// → `dormant-issue-2026-07-18-2.md`) when the path has one, otherwise
/// appended directly.
#[allow(dead_code)]
fn next_available_path(base: &Path) -> PathBuf {
    if !base.exists() {
        return base.to_path_buf();
    }
    let mut n = 2;
    loop {
        let candidate = suffixed_path(base, n);
        if !candidate.exists() {
            return candidate;
        }
        n += 1;
    }
}

/// Build `<stem>-<n>.<ext>` (or `<name>-<n>` when there is no extension)
/// from `base`. Pure so [`next_available_path`]'s suffix logic is testable
/// without touching the filesystem.
fn suffixed_path(base: &Path, n: u32) -> PathBuf {
    let parent = base.parent().unwrap_or_else(|| Path::new(""));
    let stem = base
        .file_stem()
        .map_or_else(String::new, |s| s.to_string_lossy().to_string());
    let ext = base.extension().map(|e| e.to_string_lossy().to_string());
    let file_name = match ext {
        Some(ext) => format!("{stem}-{n}.{ext}"),
        None => format!("{stem}-{n}"),
    };
    parent.join(file_name)
}

// ── macOS read-only doctor arms (Task 11) ─────────────────────────────────────────
//
// Extracted out of `run_async` (each one inlined there would push it over
// `clippy::too_many_lines`) — mirrors the `Ddcci`/`Kwin` NotSupported-off-
// platform pattern already used above, just as its own named function per
// arm since there are three of them.

/// `doctor macos-idle` — two bounded raw readings of the idle clock.
///
/// `async` only actually awaits anything on macOS (`#[cfg(not(target_os =
/// "macos"))]`'s body is a bare `Ok(..)`) — the `unused_async` lint fires on
/// every non-macOS build, so it is suppressed there specifically rather
/// than dropping `async` (which would require a matching, more invasive
/// signature change at the `Some(DoctorSubcommand::MacosIdle) => ...await`
/// call site above, needed on macOS).
#[cfg_attr(not(target_os = "macos"), allow(clippy::unused_async))]
async fn run_macos_idle() -> Result<DoctorOutcome> {
    #[cfg(target_os = "macos")]
    {
        let results = vec![dormant_doctor::probe_macos_idle().await];
        print_table(&results);
        Ok(outcome(&results))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(DoctorOutcome::NotSupported("macos-idle".into()))
    }
}

/// `doctor windows-idle` — two bounded raw readings of the idle clock.
///
/// `async` only actually awaits anything on Windows (`#[cfg(not(target_os =
/// "windows"))]`'s body is a bare `Ok(..)`) — the `unused_async` lint fires
/// on every non-Windows build, so it is suppressed there specifically rather
/// than dropping `async` (which would require a matching, more invasive
/// signature change at the `Some(DoctorSubcommand::WindowsIdle) => ...await`
/// call site above, needed on Windows).
#[cfg_attr(not(target_os = "windows"), allow(clippy::unused_async))]
async fn run_windows_idle() -> Result<DoctorOutcome> {
    #[cfg(target_os = "windows")]
    {
        let results = vec![dormant_doctor::probe_windows_idle().await];
        print_table(&results);
        Ok(outcome(&results))
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(DoctorOutcome::NotSupported("windows-idle".into()))
    }
}

/// `doctor macos-display-sleep` — API availability + current per-display
/// asleep/awake state. Read-only.
#[cfg_attr(not(target_os = "macos"), allow(clippy::unused_async))]
async fn run_macos_display_sleep() -> Result<DoctorOutcome> {
    #[cfg(target_os = "macos")]
    {
        let results = vec![dormant_doctor::probe_macos_display_sleep().await];
        print_table(&results);
        Ok(outcome(&results))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(DoctorOutcome::NotSupported("macos-display-sleep".into()))
    }
}

/// `doctor macos-display-catalog` — stable CoreGraphics display selectors.
// The catalog probe is synchronous, but this shared dispatcher awaits every
// macOS doctor arm so their platform-specific implementations remain uniform.
#[allow(clippy::unused_async)]
async fn run_macos_display_catalog() -> Result<DoctorOutcome> {
    #[cfg(target_os = "macos")]
    {
        let results = vec![dormant_doctor::probe_macos_display_catalog()];
        print_table(&results);
        Ok(outcome(&results))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(DoctorOutcome::NotSupported("macos-display-catalog".into()))
    }
}

/// `doctor macos-power` — active display-sleep-preventing power assertions.
#[cfg_attr(not(target_os = "macos"), allow(clippy::unused_async))]
async fn run_macos_power() -> Result<DoctorOutcome> {
    #[cfg(target_os = "macos")]
    {
        let results = vec![dormant_doctor::probe_macos_power().await];
        print_table(&results);
        Ok(outcome(&results))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(DoctorOutcome::NotSupported("macos-power".into()))
    }
}

// ── Config loading ──────────────────────────────────────────────────────────────

/// Load config and credentials using the same default-path logic as `validate`.
///
/// Credential errors are degraded gracefully: missing, unreadable, or
/// invalid credential files produce an empty `Credentials` plus a note
/// so every other probe still executes.  The note is printed by the
/// caller before the probe table.
fn load_config_and_creds(
    args: &DoctorArgs,
) -> Result<(dormant_core::config::Config, Credentials, Option<String>)> {
    let config_path =
        paths::resolve_config_path(args.config.as_deref()).map_err(|e| anyhow::anyhow!("{e}"))?;
    let creds_path = args
        .credentials
        .clone()
        .unwrap_or_else(|| paths::sibling_credentials(&config_path));

    let (cfg, _warnings) = load_config(&config_path, Strictness::Warn)?;
    let (creds, note) = load_credentials_resilient(&creds_path);
    Ok((cfg, creds, note))
}

/// Load credentials with diagnosis-preserving degradation.
///
/// - **Missing file** → proceed anonymous; note says "no file at `<path>`".
/// - **Unreadable / invalid TOML / wrong perms** → proceed anonymous; note
///   carries the actual error text so the operator can fix it.
/// - **Readable file** → normal credentials load.
///
/// This keeps the doctor usable even when the credentials file has a
/// problem — the probe can still detect `NotAuthorized` and surface the
/// correct root cause.
fn load_credentials_resilient(path: &std::path::Path) -> (Credentials, Option<String>) {
    if !path.exists() {
        return (
            Credentials::default(),
            Some(format!(
                "credentials: no file at {} — auth-dependent probes run anonymous",
                path.display()
            )),
        );
    }

    match load_credentials(path) {
        Ok(creds) => (creds, None),
        Err(e) => (
            Credentials::default(),
            Some(format!(
                "credentials: {e} — auth-dependent probes run anonymous"
            )),
        ),
    }
}

// ── Probe: config (CLI wrapper) ─────────────────────────────────────────────────

/// CLI-level config probe: loads config + credentials, then delegates to the
/// doctor crate.
///
/// Returns the probe results and any credential-loading note that should be
/// printed before the table.
fn probe_config(args: &DoctorArgs) -> (Vec<ProbeResult>, Option<String>) {
    match load_config_and_creds(args) {
        Ok((cfg, creds, note)) => (vec![dormant_doctor::probe_config_inner(&cfg, &creds)], note),
        Err(e) => (vec![ProbeResult::fail("config", format!("{e:#}"))], None),
    }
}

// ── Table printing ──────────────────────────────────────────────────────────────

/// Render probe results as a table, returning the rendered text.
///
/// Extracted from `print_table` so it can be exercised directly in tests
/// without capturing stdout.
fn format_table(results: &[ProbeResult]) -> String {
    let mut table = Table::new();
    table
        .set_content_arrangement(ContentArrangement::Dynamic)
        .set_header(vec!["Probe", "Status", "Detail"]);

    for r in results {
        let (glyph, color) = match r.status {
            ProbeStatus::Pass => ("✓", Color::Green),
            ProbeStatus::Fail => ("✗", Color::Red),
            ProbeStatus::Skip => ("-", Color::Yellow),
            ProbeStatus::NotSupported => ("N/A", Color::Yellow),
        };
        let probe_name = r.subject.as_ref().map_or_else(
            || r.name.clone(),
            |subject| format!("{} ({subject})", r.name),
        );
        table.add_row(Row::from(vec![
            Cell::new(&probe_name),
            Cell::new(glyph).fg(color),
            Cell::new(&r.detail),
        ]));
    }

    table.to_string()
}

/// Print a table of probe results.
fn print_table(results: &[ProbeResult]) {
    println!("{}", format_table(results));
}

/// Determine the overall outcome from probe results.
fn outcome(results: &[ProbeResult]) -> DoctorOutcome {
    if results.iter().any(|r| r.status == ProbeStatus::Fail) {
        DoctorOutcome::SomeFailed
    } else {
        DoctorOutcome::AllOk
    }
}

// ── Exercise subcommand (control-path verification) ───────────────────────────

/// Run `dormantctl doctor --exercise <display>` — IPC-only in v1 (per the
/// design doc's Option B).  Sends `IpcRequest::Exercise` to the daemon and
/// prints the per-step report.
///
/// Exit semantics:
/// - `SomeFailed` (CLI exits 1) when ANY step's verdict is `Failed` —
///   a confirmable panel that did not move despite the command returning
///   `Ok`.  This is the systemic guard against the samsung stale-socket /
///   port-1516 400s failure shape.
/// - `AllOk` (CLI exits 0) for any combination of `Confirmed` and
///   `Unconfirmable` — a `Confirmed` panel moved as expected, an
///   `Unconfirmable` panel has no readback (command / kwin-dpms /
///   ha-passthrough controllers) so the test honestly says "issued, can't
///   observe" rather than fabricating a pass.
pub fn run_exercise_with_socket(
    socket_path: &std::path::Path,
    display: &str,
    force_unobserved: bool,
) -> Result<DoctorOutcome> {
    let resp = client::send_request(
        socket_path,
        &IpcRequest::Exercise {
            display: display.to_string(),
            force_unobserved,
        },
    )?;
    if !resp.ok {
        eprintln!(
            "error: exercise failed: {}",
            resp.error.as_deref().unwrap_or("unknown")
        );
        return Ok(DoctorOutcome::SomeFailed);
    }
    match resp.exercise_report {
        Some(report) => Ok(present_exercise_report(&report)),
        None => Ok(report_no_exercise()),
    }
}

/// Print the per-step exercise report and return the doctor outcome.
///
/// Glyph mapping (consistent with the rest of the CLI; mirrors the
/// `print_table` glyphs so an operator reading `doctor` output sees the
/// same vocabulary):
/// - ✓ Confirmed (green)
/// - ~ Unconfirmable (yellow)
/// - ✗ Failed (red)
fn present_exercise_report(report: &ExerciseReport) -> DoctorOutcome {
    println!(
        "exercise: display={} pre_phase={} paused_rules={}",
        report.display,
        report.pre_phase,
        if report.paused_rules.is_empty() {
            "none".to_string()
        } else {
            report
                .paused_rules
                .iter()
                .map(|r| r.0.as_str())
                .collect::<Vec<_>>()
                .join(",")
        },
    );
    let mut table = Table::new();
    table
        .set_content_arrangement(ContentArrangement::Dynamic)
        .set_header(vec!["Step", "Verdict", "Detail"]);
    let mut any_failed = false;
    for step in &report.steps {
        let (glyph, color) = match step.verdict {
            ExerciseVerdict::Confirmed => ("✓", Color::Green),
            ExerciseVerdict::Unconfirmable => ("~", Color::Yellow),
            ExerciseVerdict::Failed => {
                any_failed = true;
                ("✗", Color::Red)
            }
        };
        let detail = step_detail(step);
        table.add_row(Row::from(vec![
            Cell::new(&step.command).fg(color),
            Cell::new(glyph).fg(color),
            Cell::new(detail),
        ]));
    }
    println!("{table}");
    if any_failed {
        DoctorOutcome::SomeFailed
    } else {
        DoctorOutcome::AllOk
    }
}

/// Emit the operator-facing diagnostic when the daemon returned
/// `ok: true` with no `exercise_report` — the wire shape implies a daemon
/// regression (the response field is `serde(default)` + `skip_serializing_if`,
/// so a missing field means the daemon's `IpcResponse` serialisation broke).
fn report_no_exercise() -> DoctorOutcome {
    eprintln!("error: daemon returned ok but no exercise_report");
    DoctorOutcome::SomeFailed
}

/// Compose a one-line description of a step for the report table.
fn step_detail(step: &ExerciseStep) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(mode) = step.blank_mode {
        parts.push(format!("mode={mode:?}"));
    }
    parts.push(format!("cmd_ok={}", step.returned_ok));
    if let Some(before) = &step.state_before {
        parts.push(format!("before={before:?}"));
    }
    if let Some(after) = &step.state_after {
        parts.push(format!("after={after:?}"));
    }
    if let Some(err) = &step.error {
        parts.push(format!("err={err}"));
    }
    parts.join(" ")
}

// ── Tests ───────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ── Table formatting ────────────────────────────────────────────────────

    #[test]
    fn format_table_contains_glyphs_and_names() {
        let results = vec![
            ProbeResult::pass("test-pass", "all good"),
            ProbeResult::fail("test-fail", "something broke"),
            ProbeResult::skip("test-skip", "not applicable"),
            ProbeResult::not_supported("test-na", "not on this platform"),
            ProbeResult::fail("test-multiline", "line one\nline two"),
        ];

        let output = format_table(&results);

        assert!(output.contains('✓'), "table should contain checkmark");
        assert!(output.contains('✗'), "table should contain X mark");
        assert!(output.contains('-'), "table should contain skip dash");
        assert!(
            output.contains("N/A"),
            "table should contain NotSupported glyph"
        );
        assert!(
            output.contains("test-pass"),
            "table should contain probe name"
        );
        assert!(
            output.contains("test-fail"),
            "table should contain probe name"
        );
        assert!(
            output.contains("test-skip"),
            "table should contain probe name"
        );
        assert!(
            output.contains("test-na"),
            "table should contain probe name"
        );
        assert!(
            output.contains("all good"),
            "table should contain probe detail"
        );
        assert!(
            output.contains("line one"),
            "table should contain first line of multiline detail"
        );
        assert!(
            output.contains("line two"),
            "table should contain second line of multiline detail"
        );
    }

    #[test]
    fn format_table_names_each_display_for_subject_scoped_checks() {
        let results = vec![
            ProbeResult::pass("wear_sampling", "fresh").with_subject("tv"),
            ProbeResult::fail("wear_sampling", "stale").with_subject("monitor"),
        ];

        let rendered = super::format_table(&results);

        assert!(rendered.contains("wear_sampling (tv)"), "{rendered}");
        assert!(rendered.contains("wear_sampling (monitor)"), "{rendered}");
    }

    // ── DoctorOutcome ───────────────────────────────────────────────────────

    #[test]
    fn outcome_all_pass_returns_all_ok() {
        let results = [
            ProbeResult::pass("a", ""),
            ProbeResult::skip("b", ""),
            ProbeResult::not_supported("c", ""),
        ];
        assert_eq!(outcome(&results), DoctorOutcome::AllOk);
    }

    #[test]
    fn outcome_any_fail_returns_some_failed() {
        let results = [ProbeResult::pass("a", ""), ProbeResult::fail("b", "broken")];
        assert_eq!(outcome(&results), DoctorOutcome::SomeFailed);
    }

    #[test]
    fn outcome_all_skip_returns_all_ok() {
        let results = [ProbeResult::skip("a", "no config")];
        assert_eq!(outcome(&results), DoctorOutcome::AllOk);
    }

    // ── load_credentials_resilient ────────────────────────────────────────────

    fn make_temp_path(prefix: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir();
        let name = format!("dormantctl-test-{prefix}-{}", std::process::id());
        dir.join(name)
    }

    #[test]
    fn load_credentials_resilient_missing_file() {
        let path = make_temp_path("missing");
        // Ensure it does not exist.
        let _ = std::fs::remove_file(&path);

        let (creds, note) = load_credentials_resilient(&path);

        assert_eq!(creds, Credentials::default());
        assert!(note.is_some(), "missing file should produce a note");
        let n = note.unwrap();
        assert!(
            n.contains("credentials: no file at"),
            "note should mention missing file; got: {n}"
        );
        assert!(
            n.contains("auth-dependent probes run anonymous"),
            "note should say probes run anonymous; got: {n}"
        );
    }

    // Unix-only: asserts unix permission-mode handling.
    #[cfg(unix)]
    #[test]
    fn load_credentials_resilient_perms_error() {
        let path = make_temp_path("perms");
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, b"ha_token = \"fake\"\n").unwrap();

        // Set permissions to 0o644 (world-readable) — should trigger
        // CredsPerms on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o644);
            std::fs::set_permissions(&path, perms).unwrap();
            // Sanity: mode is not 0o600.
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_ne!(
                mode & 0o777,
                0o600,
                "test setup failed: expected non-600 mode"
            );
        }

        let (creds, note) = load_credentials_resilient(&path);

        assert_eq!(creds, Credentials::default());
        assert!(note.is_some(), "perms error should produce a note");
        let n = note.unwrap();
        assert!(
            n.contains("E_CREDS_PERMS"),
            "note should contain E_CREDS_PERMS; got: {n}"
        );
        assert!(
            n.contains("auth-dependent probes run anonymous"),
            "note should say probes run anonymous; got: {n}"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_credentials_resilient_invalid_toml() {
        let path = make_temp_path("invalid");
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, b"this is not toml\n").unwrap();

        // Set permissions to 0o600 (passes the perms gate).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o600);
            std::fs::set_permissions(&path, perms).unwrap();
        }

        let (creds, note) = load_credentials_resilient(&path);

        assert_eq!(creds, Credentials::default());
        assert!(note.is_some(), "invalid TOML should produce a note");
        let n = note.unwrap();
        assert!(
            n.contains("E_CONFIG_INVALID"),
            "note should contain E_CONFIG_INVALID; got: {n}"
        );
        assert!(
            n.contains("auth-dependent probes run anonymous"),
            "note should say probes run anonymous; got: {n}"
        );

        let _ = std::fs::remove_file(&path);
    }

    // ── Exercise report rendering ──────────────────────────────────────────

    /// Decisive test: a report with one `Failed` step must produce
    /// `SomeFailed` (CLI exits 1) — the operator-facing signal that the
    /// panel did not move despite the controller reporting `Ok`.  The
    /// other two steps are `Confirmed` and `Unconfirmable` to confirm
    /// mixed reports still surface the failure.
    #[test]
    fn present_exercise_report_with_failed_step_returns_some_failed() {
        use dormant_core::types::{BlankMode, DisplayId, RuleId};

        let report = ExerciseReport {
            operation_id: None,
            generation: None,
            display: DisplayId("mon".into()),
            pre_phase: "active".into(),
            paused_rules: vec![RuleId("office".into())],
            steps: vec![
                ExerciseStep {
                    command: "read".into(),
                    blank_mode: None,
                    returned_ok: true,
                    state_before: None,
                    state_after: None,
                    verdict: ExerciseVerdict::Unconfirmable,
                    error: None,
                },
                ExerciseStep {
                    command: "blank".into(),
                    blank_mode: Some(BlankMode::PowerOff),
                    returned_ok: true, // controller lied
                    state_before: None,
                    state_after: None,
                    verdict: ExerciseVerdict::Failed, // panel didn't move
                    error: None,
                },
                ExerciseStep {
                    command: "wake".into(),
                    blank_mode: None,
                    returned_ok: true,
                    state_before: None,
                    state_after: None,
                    verdict: ExerciseVerdict::Confirmed,
                    error: None,
                },
            ],
        };
        let outcome = present_exercise_report(&report);
        assert_eq!(
            outcome,
            DoctorOutcome::SomeFailed,
            "a Failed step must produce SomeFailed (CLI exit 1)"
        );
    }

    /// Counterpart: a report with no `Failed` steps returns `AllOk`
    /// regardless of how many `Unconfirmable` rows appear.  This is the
    /// honest "issued, can't observe" path the design doc calls out.
    #[test]
    fn present_exercise_report_without_failed_returns_all_ok() {
        use dormant_core::types::{BlankMode, DisplayId};

        let report = ExerciseReport {
            operation_id: None,
            generation: None,
            display: DisplayId("manual".into()),
            pre_phase: "active".into(),
            paused_rules: vec![],
            steps: vec![
                ExerciseStep {
                    command: "blank".into(),
                    blank_mode: Some(BlankMode::PowerOff),
                    returned_ok: true,
                    state_before: None,
                    state_after: None,
                    verdict: ExerciseVerdict::Unconfirmable,
                    error: None,
                },
                ExerciseStep {
                    command: "wake".into(),
                    blank_mode: None,
                    returned_ok: true,
                    state_before: None,
                    state_after: None,
                    verdict: ExerciseVerdict::Unconfirmable,
                    error: None,
                },
            ],
        };
        let outcome = present_exercise_report(&report);
        assert_eq!(
            outcome,
            DoctorOutcome::AllOk,
            "no Failed step → AllOk (CLI exit 0) even with Unconfirmable rows"
        );
    }

    /// Parse the `--exercise <display>` subcommand from the CLI argv
    /// surface — confirms the parser wiring is correct (the handler is
    /// dispatched by `main.rs`, but the parse must still classify the
    /// subcommand into `DoctorSubcommand::Exercise`).
    #[test]
    fn parse_doctor_exercise_subcommand() {
        // The DoctorArgs struct itself can't be parsed in isolation
        // without the parent `dormantctl` argv surface; test the inner
        // enum's `FromArgMatches`-style classification via a direct
        // `clap::Parser::try_parse_from` invocation that omits the
        // outer wrapper.  This proves the subcommand is recognised.
        use clap::Parser;
        #[derive(Parser)]
        struct Wrapper {
            #[command(subcommand)]
            sub: DoctorSubcommand,
        }
        for force in [false, true] {
            let mut args = vec!["dormantctl", "exercise", "mon"];
            if force {
                args.push("--force-unobserved");
            }
            let cli = Wrapper::try_parse_from(args).expect("parse");
            assert!(
                matches!(cli.sub, DoctorSubcommand::Exercise { display, force_unobserved }
                if display == "mon" && force_unobserved == force)
            );
        }
    }

    /// Task 11: the three new macOS read-only doctor arms must parse as
    /// their own subcommand variants under the EXACT kebab-case names the
    /// plan pins (`macos-idle`, `macos-display-sleep`, `macos-power`) — on
    /// every platform (parsing is unconditional; only the handler behind
    /// each variant is macOS-gated, mirroring the pre-existing `Ddcci`/
    /// `Kwin` pattern above).
    #[test]
    fn doctor_parses_all_macos_read_only_arms() {
        use clap::Parser;
        #[derive(Parser)]
        struct Wrapper {
            #[command(subcommand)]
            sub: DoctorSubcommand,
        }

        let idle = Wrapper::try_parse_from(["dormantctl", "macos-idle"])
            .expect("macos-idle should parse")
            .sub;
        assert!(
            matches!(idle, DoctorSubcommand::MacosIdle),
            "expected MacosIdle, got {idle:?}"
        );

        let display_sleep = Wrapper::try_parse_from(["dormantctl", "macos-display-sleep"])
            .expect("macos-display-sleep should parse")
            .sub;
        assert!(
            matches!(display_sleep, DoctorSubcommand::MacosDisplaySleep),
            "expected MacosDisplaySleep, got {display_sleep:?}"
        );

        let power = Wrapper::try_parse_from(["dormantctl", "macos-power"])
            .expect("macos-power should parse")
            .sub;
        assert!(
            matches!(power, DoctorSubcommand::MacosPower),
            "expected MacosPower, got {power:?}"
        );
    }

    /// The Windows read-only doctor arm must parse as its own subcommand
    /// variant under the exact kebab-case name `windows-idle` — on every
    /// platform (parsing is unconditional; only the handler behind the
    /// variant is Windows-gated, mirroring the macOS arms above).
    #[test]
    fn doctor_parses_windows_idle_arm() {
        use clap::Parser;
        #[derive(Parser)]
        struct Wrapper {
            #[command(subcommand)]
            sub: DoctorSubcommand,
        }

        let idle = Wrapper::try_parse_from(["dormantctl", "windows-idle"])
            .expect("windows-idle should parse")
            .sub;
        assert!(
            matches!(idle, DoctorSubcommand::WindowsIdle),
            "expected WindowsIdle, got {idle:?}"
        );
    }

    // ── Issue drafting: collision-suffix ────────────────────────────────────

    #[test]
    fn suffixed_path_inserts_before_extension() {
        let base = Path::new("dormant-issue-2026-07-18.md");
        assert_eq!(
            suffixed_path(base, 2),
            PathBuf::from("dormant-issue-2026-07-18-2.md")
        );
        assert_eq!(
            suffixed_path(base, 3),
            PathBuf::from("dormant-issue-2026-07-18-3.md")
        );
    }

    #[test]
    fn suffixed_path_no_extension_appends_directly() {
        let base = Path::new("draft-no-ext");
        assert_eq!(suffixed_path(base, 2), PathBuf::from("draft-no-ext-2"));
    }

    #[test]
    fn suffixed_path_preserves_parent_directory() {
        let base = Path::new("/tmp/some/dir/draft.md");
        assert_eq!(
            suffixed_path(base, 2),
            PathBuf::from("/tmp/some/dir/draft-2.md")
        );
    }

    #[test]
    fn next_available_path_returns_base_when_free() {
        let dir =
            std::env::temp_dir().join(format!("dormantctl-draft-test-free-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("draft.md");

        assert_eq!(next_available_path(&base), base);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn next_available_path_skips_existing_files() {
        let dir = std::env::temp_dir().join(format!(
            "dormantctl-draft-test-collision-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("draft.md");
        std::fs::write(&base, b"existing").unwrap();
        std::fs::write(dir.join("draft-2.md"), b"existing").unwrap();

        let next = next_available_path(&base);
        assert_eq!(next, dir.join("draft-3.md"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #119: when the base path already exists (concurrent write),
    /// `write_draft_atomically` falls back to the suffixed path
    /// using atomic create-new — no TOCTOU gap.
    #[tokio::test]
    async fn write_draft_atomically_falls_back_to_suffix_when_base_exists() {
        let dir = std::env::temp_dir().join(format!(
            "dormantctl-draft-test-atomic-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("draft.md");

        // Simulate a concurrent writer that claimed the base path first.
        std::fs::write(&base, b"concurrent-draft").unwrap();

        let written = write_draft_atomically(&base, "our-draft").await.unwrap();

        // Should have fallen back to draft-2.md.
        assert_eq!(written, dir.join("draft-2.md"));

        // Base still has the concurrent writer's content.
        assert_eq!(
            std::fs::read_to_string(&base).unwrap(),
            "concurrent-draft",
            "base path must not be overwritten"
        );

        // Suffixed file has our content.
        assert_eq!(
            std::fs::read_to_string(&written).unwrap(),
            "our-draft",
            "suffixed path must have our content"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #117: `run_draft` must still write a draft when the configuration
    /// is broken — the user needs a draft to file an issue about it.
    #[tokio::test]
    async fn draft_written_even_when_config_is_invalid() {
        let dir = std::env::temp_dir().join(format!(
            "dormantctl-draft-test-invalid-config-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Write an invalid config: config_version = "not-a-number".
        let config_path = dir.join("dormant.toml");
        std::fs::write(&config_path, b"config_version = \"not-a-number\"\n").unwrap();

        // Write a minimal credentials file.
        let creds_path = dir.join("credentials.toml");
        std::fs::write(&creds_path, b"").unwrap();

        let output_path = dir.join("draft.md");

        let args = DoctorArgs::try_parse_from([
            "doctor",
            "--report-issue",
            output_path.to_str().unwrap(),
            "--config",
            config_path.to_str().unwrap(),
            "--credentials",
            creds_path.to_str().unwrap(),
        ])
        .unwrap();

        // The old code would propagate the config-load error via `?`.
        // With the fix, the draft is still written.
        let outcome = run_draft(&args).await.unwrap();
        assert_eq!(
            outcome,
            DoctorOutcome::SomeFailed,
            "config failure should produce SomeFailed"
        );

        // Verify the draft file was written.
        assert!(
            output_path.exists(),
            "draft file must exist even when config is invalid"
        );
        let draft = std::fs::read_to_string(&output_path).unwrap();
        assert!(
            draft.contains("FAILED to load or validate"),
            "draft must indicate config failure: {draft}"
        );
        assert!(
            draft.contains("config"),
            "draft must include config probe row: {draft}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── Issue drafting: flag conflicts ──────────────────────────────────────

    #[test]
    fn report_issue_and_draft_feature_are_mutually_exclusive() {
        // `=` binds the (empty, "use default filename") value explicitly so
        // clap doesn't try to consume `--draft-feature` itself as
        // `--report-issue`'s optional value.
        let err = DoctorArgs::try_parse_from(["doctor", "--report-issue=", "--draft-feature"])
            .expect_err("--report-issue and --draft-feature must conflict");
        let msg = err.to_string();
        assert!(
            msg.contains("report-issue") && msg.contains("draft-feature"),
            "error should name both conflicting flags; got: {msg}"
        );
    }

    #[test]
    fn report_issue_combined_with_subcommand_is_rejected_at_runtime() {
        // clap can't express "flag conflicts with any subcommand" via
        // `conflicts_with` (subcommands aren't arg ids), so this is
        // enforced in `run_async` — parsing itself succeeds. `=` binds the
        // value explicitly so `ddcci` is left for the subcommand slot
        // instead of being greedily consumed as `--report-issue`'s PATH.
        let args = DoctorArgs::try_parse_from(["doctor", "--report-issue=/tmp/x.md", "ddcci"])
            .expect("parses: the runtime check, not clap, rejects this combination");
        assert!(args.report_issue.is_some());
        assert!(matches!(args.subcommand, Some(DoctorSubcommand::Ddcci)));
    }

    #[test]
    fn report_issue_default_missing_value_is_none_path_marker() {
        let args = DoctorArgs::try_parse_from(["doctor", "--report-issue="]).unwrap();
        assert_eq!(args.report_issue, Some(String::new()));
    }

    #[test]
    fn report_issue_explicit_path_is_captured() {
        let args = DoctorArgs::try_parse_from(["doctor", "--report-issue", "/tmp/x.md"]).unwrap();
        assert_eq!(args.report_issue, Some("/tmp/x.md".to_string()));
    }

    // ── Issue drafting: subcommand-name-as-path guard ───────────────────────

    #[test]
    fn is_known_subcommand_name_matches_real_variants() {
        for name in ["ddcci", "mqtt", "ha", "config", "kwin", "samsung"] {
            assert!(
                is_known_subcommand_name(name),
                "{name} should be recognised as a doctor subcommand"
            );
        }
        assert!(
            !is_known_subcommand_name("not-a-subcommand"),
            "an arbitrary string must not be misclassified as a subcommand"
        );
        assert!(
            !is_known_subcommand_name("ddcci.md"),
            "a genuine filename that merely starts with a subcommand name \
             must not be misclassified"
        );
    }

    /// The space form (`--report-issue ddcci`) parses successfully — clap's
    /// optional-value flag greedily consumes `ddcci` as PATH, leaving
    /// `args.subcommand` at `None` — so the subcommand-conflict check in
    /// `run_async` can't catch it. This drives the actual runtime rejection
    /// path end to end (not just `is_known_subcommand_name` in isolation).
    #[tokio::test]
    async fn report_issue_space_form_with_subcommand_name_is_rejected() {
        let args = DoctorArgs::try_parse_from(["doctor", "--report-issue", "ddcci"]).unwrap();
        assert_eq!(
            args.report_issue,
            Some("ddcci".to_string()),
            "sanity: clap must have captured 'ddcci' as the flag's value, \
             not classified it as a subcommand — this is the ambiguity \
             the runtime guard exists for"
        );
        assert!(args.subcommand.is_none());

        let result = run_async(&args).await;
        let err = result.expect_err("space-form subcommand-name PATH must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("ddcci") && msg.contains("--report-issue="),
            "error should name the ambiguous value and the `=` escape hatch; got: {msg}"
        );
    }

    /// Counterpart: the `=` form binds the value explicitly, so a file
    /// genuinely named after a subcommand is accepted — the escape hatch
    /// the error message points to actually works. Uses a config path that
    /// doesn't exist: with the #117 fix, a draft is still written even
    /// when config loading fails. Either way, we confirm the
    /// subcommand-name guard itself did NOT fire.
    #[tokio::test]
    async fn report_issue_explicit_form_with_subcommand_name_is_accepted_by_the_guard() {
        let args = DoctorArgs::try_parse_from([
            "doctor",
            "--report-issue=./ddcci",
            "--config",
            "/nonexistent-config-for-test.toml",
        ])
        .unwrap();
        assert_eq!(args.report_issue, Some("./ddcci".to_string()));

        let result = run_async(&args).await;
        match result {
            Ok(outcome) => {
                // #117: draft written with config failure — not an error.
                assert_eq!(
                    outcome,
                    DoctorOutcome::SomeFailed,
                    "nonexistent config must produce SomeFailed"
                );
                // Clean up the draft the test just wrote.
                let _ = std::fs::remove_file("./ddcci");
            }
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    !msg.contains("looks like a doctor subcommand name"),
                    "the `=` form must not trip the subcommand-name guard; got: {msg}"
                );
            }
        }
    }

    // ── #116: config_ok must only reflect the config probe ──────────

    #[test]
    fn config_ok_only_checks_config_probe() {
        let results = [
            ProbeResult::pass("config", "configuration OK"),
            ProbeResult::fail("mqtt office", "connection refused"),
            ProbeResult::fail("ddcci", "no DDC/CI displays detected"),
        ];

        // OLD bug: checks ALL results → a failing MQTT probe makes config_ok false.
        let old_way = results.iter().all(|r| r.status != ProbeStatus::Fail);
        assert!(
            !old_way,
            "old way: any non-config failure should make this false — this IS the bug"
        );

        // NEW fix: only the config probe matters for config_ok.
        let new_way = results
            .iter()
            .filter(|r| r.name == "config")
            .all(|r| r.status != ProbeStatus::Fail);
        assert!(
            new_way,
            "new way: config passed, so config_ok must be true regardless of other probe failures"
        );
    }

    // ── #202: bare doctor routes through the live daemon when reachable ───

    /// Captures the wire request seen by the fake daemon and replies
    /// with a canned `Doctor` response. The daemon runs on a dedicated
    /// `std::thread` whose wait loop is event-driven: each iteration
    /// blocks on `recv_timeout` for the stop channel (kernel parks
    /// the thread until the timeout elapses or a stop signal
    /// arrives), then probes `accept` once on a non-blocking listener.
    /// No sleep, no busy-wait.
    ///
    /// The test synchronises by calling `run_bare_with_socket` and
    /// then reading the captured `Vec`: by the time the client has
    /// read the daemon's reply, the request is already appended
    /// (single-threaded push happens-before the daemon writes the
    /// reply), so no separate "done" signal is needed.
    ///
    /// Returns `(captured, stop_tx, join)`. Send `stop_tx` to ask the
    /// daemon to exit, then `join` to confirm clean shutdown.
    #[cfg(unix)]
    fn spawn_one_shot_doctor_daemon(
        socket_path: &Path,
        response: dormant_core::ipc_proto::IpcResponse,
    ) -> (
        std::sync::Arc<std::sync::Mutex<Vec<IpcRequest>>>,
        std::sync::mpsc::Sender<()>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{BufRead, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let _ = std::fs::remove_file(socket_path);
        let listener = UnixListener::bind(socket_path).expect("bind fake socket");
        // Non-blocking so `accept` returns WouldBlock when no client
        // is waiting — combined with `recv_timeout` on the stop
        // channel, this gives us an event-driven wait on both the
        // listener fd and the stop signal with no sleep, no busy-wait.
        listener
            .set_nonblocking(true)
            .expect("set listener non-blocking");
        let captured: Arc<Mutex<Vec<IpcRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured);
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            // Event-driven wait: each iteration blocks on the stop
            // channel (kernel parks the thread until a stop signal
            // arrives or the 100ms tick elapses), then probes the
            // listener once.  No sleep, no busy-wait.  Two distinct
            // exit paths — a stop signal, or a client connection —
            // are mapped to the `while let` predicate.
            while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                stop_rx.recv_timeout(Duration::from_millis(100))
            {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // The accepted stream is blocking by default;
                        // bound the read so a slow client can't wedge
                        // the test (clean shutdown).
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                        let mut buf = String::new();
                        if reader.read_line(&mut buf).is_ok() {
                            if let Ok(req) = serde_json::from_str::<IpcRequest>(buf.trim()) {
                                captured_clone.lock().unwrap().push(req);
                            }
                            if let Ok(line) = serde_json::to_string(&response) {
                                let mut s = stream;
                                let _ = s
                                    .write_all(line.as_bytes())
                                    .and_then(|()| s.write_all(b"\n"));
                            }
                        }
                        // One-shot: reply and exit.  The push to
                        // `captured` happened-before the write, so
                        // when the client returns from its `read_line`
                        // the test can safely read the captured Vec.
                        return;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        // No client yet; loop and re-check the stop
                        // channel (the next `recv_timeout` will park
                        // the thread until the next 100ms tick or a
                        // stop signal — no busy-wait).
                    }
                    Err(_) => return,
                }
            }
        });
        (captured, stop_tx, handle)
    }

    /// Build a `DoctorReport` containing a Skip check for the configured
    /// USB port (mirrors the live `DoctorService` output: owned sensors
    /// are reported from the snapshot, never re-probed).
    #[cfg(unix)]
    fn fake_owned_usb_report() -> dormant_core::doctor::DoctorReport {
        use dormant_core::doctor::{Check, CheckStatus, DoctorReport};
        DoctorReport {
            checks: vec![Check {
                name: "usb /dev/ttyUSB0".into(),
                status: CheckStatus::Skip,
                detail: Some(
                    "owned by daemon \u{2014} see live status (state: present, last seen: 3s ago)"
                        .into(),
                ),
                category: Some("sensor".into()),
                subject: Some("front_desk".into()),
            }],
        }
    }

    /// RED: a reachable fake daemon + bare `dormantctl doctor` → the
    /// wire request is `IpcRequest::Doctor` and the cold offline path
    /// (`probe_all_offline`, which calls `probe_usb`) is NOT entered.
    /// The seam counter is the red-green evidence: with the old code it
    /// would be `>= 1` because the bare path always ran offline.
    #[cfg(unix)]
    #[test]
    fn doctor_uses_live_daemon() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("dormant.sock");
        let (captured, stop_tx, daemon_handle) = spawn_one_shot_doctor_daemon(
            &socket,
            dormant_core::ipc_proto::IpcResponse::doctor(fake_owned_usb_report()),
        );

        // Each test passes its own per-test counter; the previous
        // design used a process-wide atomic that raced when cargo
        // test ran multiple tests in one process (a sibling test
        // bumped the counter between this test's snapshot and
        // assertion). nextest hides the race by giving every test
        // its own process.
        let offline_counter = std::sync::atomic::AtomicUsize::new(0);

        let args = super::DoctorArgs {
            config: None,
            credentials: None,
            report_issue: None,
            draft_feature: None,
            subcommand: None,
        };
        let outcome = super::run_bare_with_socket_inner(&args, &socket, Some(&offline_counter))
            .expect("run_bare_with_socket ok");

        // By the time the client has read the daemon's reply, the
        // request is already appended to `captured` (the daemon
        // pushes before it writes the reply — happens-before is
        // guaranteed by the single-threaded sequence). No sleep, no
        // busy-wait, no extra signal needed.
        let requests = captured.lock().unwrap().clone();
        assert_eq!(
            requests.len(),
            1,
            "expected exactly one IPC request, got {requests:?}"
        );
        assert!(
            matches!(requests[0], IpcRequest::Doctor),
            "bare doctor must send IpcRequest::Doctor, got {:?}",
            requests[0]
        );

        // Live path was taken: no fallback, so the per-test counter
        // is zero.
        let after = offline_counter.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            after, 0,
            "offline path was invoked {after} times despite a reachable daemon",
        );

        // The owned-USB report is rendered as a table; the live path
        // produced AllOk (no Fail checks) — the operator sees the same
        // shape regardless of which path the data came from.
        assert_eq!(outcome, super::DoctorOutcome::AllOk);

        // Ask the daemon thread to exit; join it to confirm clean
        // shutdown before the test process reaps it.
        let _ = stop_tx.send(());
        let _ = daemon_handle.join();
    }

    /// RED: a bare doctor with NO daemon on the socket must run the
    /// cold offline fallback. The seam counter is bumped exactly once
    /// (one full bare-doctor invocation → one offline run).
    ///
    /// The offline path will attempt to load a real config; we point
    /// `config` at a path that doesn't exist so the offline probe
    /// emits a `Fail` row for `config` (matching what an operator sees
    /// in the wild when they run `dormantctl doctor` on a host with no
    /// config at all). The test only cares that the fallback was
    /// ENTERED — not what the offline probes themselves return.
    // Unix-only: drives the unix-socket IPC client.
    #[cfg(unix)]
    #[test]
    fn doctor_falls_back_to_offline_when_daemon_unreachable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("does-not-exist.sock");
        let missing_config = dir.path().join("definitely-missing.toml");

        let offline_counter = std::sync::atomic::AtomicUsize::new(0);

        let args = super::DoctorArgs {
            config: Some(missing_config),
            credentials: None,
            report_issue: None,
            draft_feature: None,
            subcommand: None,
        };
        // A missing config will cause the offline `load_config_and_creds`
        // to error; that's the expected operator-facing outcome of
        // running bare doctor on a host with no config. The point of
        // this test is that the FALLBACK RAN — not the offline probe
        // result.
        let _ = super::run_bare_with_socket_inner(&args, &socket, Some(&offline_counter));

        let after = offline_counter.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            after, 1,
            "offline fallback must run exactly once when the daemon is unreachable"
        );
    }

    /// RED: a bare doctor whose daemon ACCEPTS the connection then
    /// drops the stream mid-response must NOT fall back to the cold
    /// offline probe set. The daemon is reachable (and likely owns
    /// the serial port); reopening the port for `probe_all_offline`
    /// re-introduces the #202 frame-steal the fix targets. The
    /// post-connect error is surfaced, the call returns
    /// `SomeFailed`, and the seam counter is unchanged.
    ///
    /// The fake daemon accepts the connection, drains the request
    /// line, then drops the stream (closes the `UnixStream`). The
    /// client's `read_line` returns `Ok(0)` (EOF); the subsequent
    /// `from_str("")` fails the parse — a textbook
    /// `PostConnectError` on the client side.
    #[cfg(unix)]
    fn spawn_doctor_daemon_that_drops(
        socket_path: &Path,
    ) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        use std::io::BufRead;
        use std::os::unix::net::UnixListener;
        use std::time::Duration;

        let _ = std::fs::remove_file(socket_path);
        let listener = UnixListener::bind(socket_path).expect("bind fake socket");
        listener
            .set_nonblocking(true)
            .expect("set listener non-blocking");
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                stop_rx.recv_timeout(Duration::from_millis(100))
            {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        // Read the request line (so the client's write
                        // is consumed and the client gets a real
                        // post-connect EOF, not a write-side broken
                        // pipe), then drop the stream without
                        // replying.
                        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                        let mut buf = String::new();
                        let _ = reader.read_line(&mut buf);
                        // Close the stream without sending a reply —
                        // the client sees EOF on its read, which fails
                        // the response parse and surfaces as a
                        // post-connect error.
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                        return;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => return,
                }
            }
        });
        (stop_tx, handle)
    }

    #[cfg(unix)]
    #[test]
    fn doctor_does_not_fall_back_on_post_connect_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("dormant.sock");
        let (stop_tx, daemon_handle) = spawn_doctor_daemon_that_drops(&socket);

        let offline_counter = std::sync::atomic::AtomicUsize::new(0);

        let args = super::DoctorArgs {
            config: None,
            credentials: None,
            report_issue: None,
            draft_feature: None,
            subcommand: None,
        };
        let outcome = super::run_bare_with_socket_inner(&args, &socket, Some(&offline_counter))
            .expect("run_bare_with_socket returns Ok even on a daemon-side error");

        // The offline fallback MUST NOT have been entered. A
        // post-connect error means the daemon is reachable and
        // likely owns the sensor; running the cold probe set
        // would re-introduce the #202 frame-steal.
        let after = offline_counter.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            after, 0,
            "post-connect error must not trigger the offline fallback (would reopen the daemon-owned port; issue #202)"
        );

        // The post-connect error is surfaced as SomeFailed — the
        // operator gets a non-zero exit and the error on stderr
        // (eprintln! at the call site), NOT a misleading "offline
        // ran and reported fail" or worse a successful-looking
        // probe table.
        assert_eq!(outcome, super::DoctorOutcome::SomeFailed);

        let _ = stop_tx.send(());
        let _ = daemon_handle.join();
    }

    #[cfg(unix)]
    #[test]
    fn doctor_does_not_fall_back_when_daemon_returns_ok_without_report() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("dormant.sock");
        let (captured, stop_tx, daemon_handle) =
            spawn_one_shot_doctor_daemon(&socket, dormant_core::ipc_proto::IpcResponse::ok(None));
        let offline_counter = std::sync::atomic::AtomicUsize::new(0);
        let args = super::DoctorArgs {
            config: None,
            credentials: None,
            report_issue: None,
            draft_feature: None,
            subcommand: None,
        };

        let outcome = super::run_bare_with_socket_inner(&args, &socket, Some(&offline_counter))
            .expect("doctor should return");
        assert_eq!(outcome, super::DoctorOutcome::SomeFailed);
        let after = offline_counter.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(after, 0, "ok-without-report must not reopen offline probes");
        assert_eq!(captured.lock().unwrap().len(), 1);
        let _ = stop_tx.send(());
        let _ = daemon_handle.join();
    }
}
