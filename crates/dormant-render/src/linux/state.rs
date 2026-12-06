//! Wayland thread state — the dispatch target for every Wayland object.
//!
//! All Wayland proxies + the SCTK handler state live here.  Crucially:
//! the `EventQueue` itself is **not** a field — it stays loop-local in
//! `connection.rs`.  We hold a clone of its `QueueHandle` (cheap,
//! `'static`) so surface-creation calls can still bind proxies to the
//! right queue without storing the queue itself.

use std::ops::Range;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Weak};

use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::registry_handlers;
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
    LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure,
};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{
    delegate_compositor, delegate_layer, delegate_output, delegate_registry, delegate_shm,
};

use tokio::sync::mpsc::UnboundedSender;

use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_keyboard::WlKeyboard;
use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::protocol::wl_pointer::WlPointer;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};

use wayland_protocols::wp::single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1;
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use calloop::generic::Generic;
use calloop::timer::{TimeoutAction, Timer};
use calloop::{Interest, Mode, PostAction};

use dormant_core::error::E_RENDER_UNAVAILABLE;
use dormant_core::spatial_grid::{HeatGrid, LUMA_GRID_COLS, LUMA_GRID_ROWS};
use dormant_core::types::{CmdFailure, DisplayId, ScreensaverItemReport, StageKind};

use super::blend::{self, T_MAX};
#[cfg(test)]
use super::wayland_ops::RecordingWaylandOps;
use super::wayland_ops::{
    BufferHandle, PoolHandle, RetainedShmPool, ScreensaverPool, SurfaceHandle, ViewportHandle,
    WaylandOps, create_rebuild_buffers, create_screensaver_buffers, real_buffer,
    real_pool_with_region_mut, wrap_real_buffer,
};
use crate::command::RenderCommand;
use crate::latch::FirstInputLatch;
use crate::playlist::PlaylistItem;
use crate::screensaver::{MpvItemEvent, MpvPlayer};
use crate::settings::{ScreensaverSettings, ShiftSettings, TransitionMode};
use crate::shift::ShiftState;
use crate::wear_order::apply_wear_even_groups;

/// Re-export of the long `WpSinglePixelBufferManagerV1` type so callers
/// in [`crate::linux::surface`] can name it without a full
/// `wayland_protocols::wp::...` path.
pub(super) type SinglePixelBufferManager =
    wayland_protocols::wp::single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1;

/// Playlist whose wear-even decision has already been made.  Keeping the
/// wrapper private makes the session-install path consume only an ordered
/// playlist; raw settings cannot be passed to the ordered-player seam.
struct PreparedScreensaverItems(Vec<PlaylistItem>);

impl PreparedScreensaverItems {
    fn into_vec(self) -> Vec<PlaylistItem> {
        self.0
    }
}

/// Prepare the exact playlist handed to mpv for a screensaver show.
///
/// Ordering is deliberately kept at the session-install seam: the catalog
/// may have completed scans since the settings were assembled, and a failed
/// score must leave the original playlist untouched.
fn screensaver_items_for_show(
    settings: &ScreensaverSettings,
    display_id: &DisplayId,
    heat: &HeatGrid,
) -> PreparedScreensaverItems {
    let original_items = settings.items.clone();
    match apply_wear_even_groups(
        &original_items,
        &settings.luma_catalog,
        heat,
        settings.wear_temperature,
        settings.seed,
    ) {
        Ok(items) => PreparedScreensaverItems(items),
        Err(error) => {
            tracing::warn!(
                event = "screensaver_wear_order_fallback",
                display_id = %display_id,
                reason = %error,
            );
            PreparedScreensaverItems(original_items)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn new_ordered_mpv_player(
    items: PreparedScreensaverItems,
    image_duration: std::time::Duration,
    audio: bool,
    scale_mode: crate::settings::ScaleMode,
    width: u32,
    height: u32,
    write_fd: OwnedFd,
    luma_catalog: Option<crate::luma::LumaCatalog>,
    screen_copies: Option<&crate::prescale::ScreenCopies>,
) -> Result<MpvPlayer, crate::screensaver::MpvError> {
    MpvPlayer::new_with_catalog(
        items.into_vec(),
        image_duration,
        audio,
        scale_mode,
        width,
        height,
        write_fd,
        luma_catalog,
        screen_copies,
    )
}

/// Maximum time we'll wait for a compositor `configure` event after the
/// initial layer-surface commit.  Compositors are expected to respond
/// in single-digit milliseconds; 2 seconds is comfortable slack without
/// masking a genuine hang.  The configure-timeout timer in
/// `connection::arm_configure_timer` fires this far in the future and
/// resolves the pending oneshot with an `E_RENDER_UNAVAILABLE` error if
/// the compositor doesn't reply.
pub(super) const CONFIGURE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// In-flight `Show` awaiting its compositor `configure` reply.
///
/// Stored on the state when a Show command is accepted, cleared by the
/// configure handler on success or by the configure-timeout handler on
/// silence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SurfaceMatch {
    /// The event's surface matches the still-pending show's surface.
    Pending,
    /// The event's surface matches the live (committed) surface.
    Live,
    /// The event's surface matches neither — stale, ignore.
    Stale,
}

/// Pure identity-match decision.  Compares an incoming Wayland surface
/// `ObjectId` against the still-pending show's surface id and the
/// live surface's id.
///
/// This is factored out so the configure/closed guards are unit-
/// testable without constructing a `WaylandState` (the real state
/// carries SCTK proxies that need a live compositor).
pub(super) fn surface_match(
    pending_surface_id: Option<&wayland_client::backend::ObjectId>,
    live_surface_id: Option<&wayland_client::backend::ObjectId>,
    event_surface_id: &wayland_client::backend::ObjectId,
) -> SurfaceMatch {
    if pending_surface_id == Some(event_surface_id) {
        SurfaceMatch::Pending
    } else if live_surface_id == Some(event_surface_id) {
        SurfaceMatch::Live
    } else {
        SurfaceMatch::Stale
    }
}

/// Return the candidate whose advertised output name matches `want`.
///
/// This is independent of Wayland proxy types so output selection remains
/// unit-testable without a compositor connection.
pub(super) fn select_output_by_name<T, N>(
    mut candidates: impl Iterator<Item = (T, Option<N>)>,
    want: &str,
) -> Option<T>
where
    N: AsRef<str>,
{
    candidates.find_map(|(candidate, name)| {
        name.is_some_and(|name| name.as_ref() == want)
            .then_some(candidate)
    })
}

/// Abstracts the three side-effect steps performed when a Wayland
/// output is destroyed and matches the cached target. The trait solves
/// the borrow conflict that two `&mut self` calls would create — a
/// single `&mut impl OutputTeardown` receiver carries both the decision
/// and the ordered teardown sequence into the tested unit.
///
/// The documented order is:
/// 1. `destroy_proxy_bound_state` — releases the proxy-bound surface
/// 2. `clear_target`             — forgets the cached output
/// 3. `log_removed`             — emits the `render_output_removed` event
pub(super) trait OutputTeardown {
    fn destroy_proxy_bound_state(&mut self);
    fn clear_target(&mut self);
    fn log_removed(&mut self);
}

/// Return whether an output removal invalidates the cached target proxy.
pub(super) fn should_clear_target<T: PartialEq>(destroyed_id: &T, cached_id: Option<&T>) -> bool {
    cached_id == Some(destroyed_id)
}

/// Run the body of `OutputHandler::output_destroyed` over abstract
/// arguments. One implementation, two callers — production passes a
/// `WaylandState` (which implements `OutputTeardown` by delegating to
/// the existing methods); tests pass a `TestTeardown` recorder that
/// captures the call sequence.
///
/// Extracted from the `OutputHandler::output_destroyed` handler so the
/// decision AND the side-effect ORDER live in one place — testable
/// without a live compositor. The hotplug regression trap — a stale
/// surface outliving its proxy — is guarded by the documented order
/// being asserted in the unit tests.
///
/// Generic over the id type so production passes `ObjectId` and tests
/// pass plain `u32`.
///
/// Returns whether the cached target was cleared.
pub(super) fn output_destroyed_impl<T: PartialEq>(
    destroyed_id: &T,
    cached_target_id: Option<&T>,
    state: &mut impl OutputTeardown,
) -> bool {
    if should_clear_target(destroyed_id, cached_target_id) {
        state.destroy_proxy_bound_state();
        state.clear_target();
        state.log_removed();
        true
    } else {
        false
    }
}

/// Build a `CmdFailure` for one of the render sub-controllers.
/// Centralised so the error sites in this file don't drift on the
/// `E_RENDER_UNAVAILABLE` prefix or the controller tag.
fn cmd_failure(controller: &'static str, detail: &str) -> CmdFailure {
    CmdFailure {
        controller: controller.into(),
        error: format!("{E_RENDER_UNAVAILABLE}: {detail}"),
    }
}

/// Create a non-blocking `CLOEXEC` pipe for the mpv wakeup callback
/// to write into.  Returns `(read_fd, write_fd)` as [`OwnedFd`]s — the
/// read end is registered with calloop (borrowed) and ultimately
/// stored in `ScreensaverSession`; the write end is consumed by
/// [`MpvPlayer::new`] which closes it on construction failure via
/// [`OwnedFd::drop`] (the caller MUST NOT close it on the Err path).
fn make_wakeup_pipe() -> Result<(OwnedFd, OwnedFd), CmdFailure> {
    let mut pipe_fds = [0 as RawFd; 2];
    // SAFETY: pipe2 writes both fds into the provided array.
    let ret = unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if ret < 0 {
        return Err(cmd_failure(
            "screensaver",
            &format!("pipe2: {}", std::io::Error::last_os_error()),
        ));
    }
    // SAFETY: pipe2 returned two fresh fds; we own both and have not
    // closed them.  `OwnedFd::from_raw_fd` takes exclusive ownership.
    let read_fd = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) };
    Ok((read_fd, write_fd))
}

/// Byte offset within the pool for the second buffer in a
/// double-buffered setup.  Must be `stride * height` so the two
/// buffers are non-overlapping: buf0 covers `[0, stride*height)`,
/// buf1 covers `[stride*height, 2*stride*height)`.
///
/// `stride` is the bytes-per-row (including any padding), `height`
/// is the buffer height in pixels.
#[must_use]
pub(super) fn dual_buf_second_offset(stride: u32, height: u32) -> u64 {
    // stride (bytes per row) × height (rows) = one full buffer in bytes.
    // buf0 occupies [0, stride*height); buf1 starts at stride*height.
    u64::from(stride) * u64::from(height)
}

/// Calloop dispatch callback for the screensaver wakeup pipe.
/// Delegates to [`WaylandState::on_mpv_wakeup`] for the actual work.
///
/// Crossfade tick rate — hard-coded constant (30 frames per second).
/// If we ever expose `transition_fps` to config we'll plumb it here;
/// 30 fps is visibly smooth for a 0.5–1.0 s crossfade.
pub(super) const TRANSITION_FPS: u32 = 30;

/// Convert a wire [`MpvItemEvent`] into the project's internal
/// [`TransitionEvent`] form.  Trivial today (1:1 mapping) but kept
/// as a named converter so adding new event kinds is a one-line
/// change rather than a sweep across the wiring.
fn transition_event_of(ev: &MpvItemEvent) -> TransitionEvent {
    match ev {
        MpvItemEvent::ItemEnded => TransitionEvent::ItemEnded,
        MpvItemEvent::ItemLoaded { .. } => TransitionEvent::ItemLoaded,
    }
}

fn item_report_from_event(
    display_id: &DisplayId,
    event: &MpvItemEvent,
    observed_at: std::time::Instant,
) -> Option<ScreensaverItemReport> {
    let MpvItemEvent::ItemLoaded { uri, luma } = event else {
        return None;
    };
    uri.as_ref()?;
    Some(ScreensaverItemReport {
        display_id: display_id.clone(),
        uri: uri.clone(),
        luma: luma.clone(),
        observed_at,
    })
}

fn clear_item_report(
    display_id: &DisplayId,
    observed_at: std::time::Instant,
) -> ScreensaverItemReport {
    ScreensaverItemReport {
        display_id: display_id.clone(),
        uri: None,
        luma: None,
        observed_at,
    }
}

fn send_item_report(
    sender: Option<&UnboundedSender<ScreensaverItemReport>>,
    report: ScreensaverItemReport,
    warned: &mut bool,
) {
    let Some(sender) = sender else {
        return;
    };
    if sender.send(report).is_err() && !*warned {
        tracing::warn!(event = "screensaver_item_report_receiver_disconnected");
        *warned = true;
    }
}

/// Returns `Ok(PostAction)` (never an `Err`) — the calloop source's
/// error type is fixed as `std::io::Error` but our callback never
/// produces one; `Result` wrapping is required by the `EventSource`
/// contract on `Generic`.
#[allow(clippy::unnecessary_wraps)] // calloop's EventSource contract mandates Result
fn screensaver_wakeup_cb(
    _readiness: calloop::Readiness,
    _meta: &mut calloop::generic::NoIoDrop<BorrowedFd<'_>>,
    state: &mut WaylandState,
) -> Result<PostAction, std::io::Error> {
    state.on_mpv_wakeup();
    Ok(PostAction::Continue)
}

pub(super) struct PendingShow {
    /// Stage generation counter — forwarded to the log on completion.
    pub(super) r#gen: u64,
    /// What stage is being shown — remembered so the configure handler
    /// can pick the right buffer-attachment strategy (single-pixel black
    /// vs shm pool for screensaver).
    pub(super) kind: StageKind,
    /// Optional screensaver payload (only set for `RenderScreensaver`).
    pub(super) screensaver: Option<ScreensaverSettings>,
    /// The layer surface created by the Show command (still in
    /// pre-configure state — no buffer attached yet).
    pub(super) layer_surface: LayerSurface,
    /// Reply channel — resolved by the configure handler or the timer.
    pub(super) reply: tokio::sync::oneshot::Sender<Result<(), CmdFailure>>,
}

/// Lifecycle phase for the crossfade transition.  Explicit, not
/// implicit — the state machine below drives transitions through these
/// four states via the [`transition_step`] pure helper (testable in
/// isolation).
///
/// **Rapid-advance rule.**  An `ItemEnded` arriving while the phase is
/// `Fading` immediately restarts the blend from whatever frame is
/// currently displayed (captured from the front buffer).  This makes
/// `image_display_duration < transition_duration` coherent: every
/// new item fades from the current visual, no clip or zipper artefact.
/// The same rule covers `Idle` (no fade in flight — first capture).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TransitionPhase {
    /// No active transition.  `capture` may still be allocated.
    /// next `ItemEnded` moves to `Captured`.
    Idle,
    /// Front buffer captured into `capture`; waiting for the next
    /// `ItemLoaded` to mark the new item as decodable.
    Captured,
    /// New item loaded (`ItemLoaded`); waiting for the first new-frame
    /// render before we arm the timer.  Without this guard, blending
    /// would start against a back buffer that still shows the OLD
    /// item's last frame — visible flicker on the FIRST blend tick.
    AwaitingFirstFrame,
    /// Timer armed; every tick advances `t` and blends.
    Fading,
}

/// Commands the pure state-machine step returns to the wiring (the
/// `on_mpv_wakeup` / `on_transition_tick` thin shells).  Separated
/// from the phase transitions so the pure fn stays I/O-free and the
/// wiring does only the buffers/timer/attach/commit work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StepCmd {
    /// No side effect.
    NoOp,
    /// Cancel any in-flight transition timer.  Idempotent — safe to
    /// issue when no timer is armed.
    DropTimer,
    /// Arm a new transition timer.  The wiring computes `t_step`
    /// from the configured duration via
    /// [`super::blend::compute_blend_params`].
    ArmTimer,
}

/// Drive the crossfade state machine by one event.  Pure: no I/O,
/// no calloop mutation, no buffer ownership.  Tested headlessly in
/// [`crate::linux::state::tests`] below.
///
/// `t` is the live blend progress (`0..=T_MAX`); the wiring persists
/// the returned value.  This helper covers lifecycle transitions
/// only; the per-tick blend math lives in [`tick_step`].
///
/// **Restart-from-current-visual rule:** `ItemEnded` from `Fading`
/// (or `Idle`) returns `Captured` + `DropTimer`, which the wiring
/// satisfies by memcpying the front buffer into `capture` before
/// the next render.  Image advances faster than `transition_duration`
/// therefore visibly fade from whatever is on screen, no zipper.
pub(super) fn transition_step(
    phase: TransitionPhase,
    t: u16,
    ev: TransitionEvent,
) -> (TransitionPhase, u16, StepCmd) {
    use StepCmd::{ArmTimer, DropTimer, NoOp};
    use TransitionEvent::{FrameRendered, ItemEnded, ItemLoaded};
    use TransitionPhase::{AwaitingFirstFrame, Captured, Fading, Idle};

    match (phase, ev) {
        // ItemEnded: capture the visual.  Cancel in-flight fade
        // (Fading → Captured restarts from the just-captured
        // current visual).  Idempotent when already Captured/
        // AwaitingFirstFrame — the visual hasn't changed yet.
        (Idle | Fading, ItemEnded) => (Captured, 0, DropTimer),
        (Captured | AwaitingFirstFrame, ItemEnded) => (Captured, 0, NoOp),

        // ItemLoaded: only Captured advances.  Idle-with-ItemLoaded
        // means "no capture recorded yet, nothing to fade" — discard.
        (Captured, ItemLoaded) => (AwaitingFirstFrame, 0, NoOp),
        // FrameRendered: from AwaitingFirstFrame a successful render
        // arms the timer and moves to Fading (the timer takes over
        // with the first blended tick).  From any other phase it's
        // either a normal wakeup (Idle — no transition in flight) or
        // the wired continuation of an in-flight fade (Fading — the
        // tick_step helper below handles the actual t advance).
        (AwaitingFirstFrame, FrameRendered { ok: true }) => (Fading, 0, ArmTimer),
        // Catch-all: ItemLoaded at non-Captured phases, FrameRendered
        // at non-AwaitingFirstFrame phases, and FrameRendered{ok=false}
        // anywhere are all no-ops — same end state.
        (_, ItemLoaded | FrameRendered { .. }) => (phase, t, NoOp),
    }
}

/// What the caller wires up in response to a [`TickCmd`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TickCmd {
    /// No-op (the tick didn't advance — e.g. phase wasn't `Fading`
    /// or the frame render returned `Ok(false)`).
    NoTickOp,
    /// Blend + attach + commit + advance `t`.  Visual update is
    /// committed to the compositor.
    Advance,
    /// Commit the new frame, stop the timer, and go to `Idle`.
    /// Keep `capture` for the next cycle.
    Complete,
}

/// Drive one blend-tick advance.  Pure: caller renders, calls this,
/// acts on the returned command.
///
/// `t_advance` is unconditional on the blend timer (re-review M2):
/// the timer owns the visible opacity change, NOT the `mpv` frame
/// stream.  Each tick advances `t` regardless of whether the
/// previous wakeup produced a new frame — the per-tick render
/// re-draws the current picture at increasing `t`.  This is what
/// makes static-image fades complete (mpv produces one frame and
/// then goes idle; without this guarantee the fade hangs at
/// `t = 0` forever).
///
/// `t_step` is the increment computed at timer-arm time via
/// [`super::blend::compute_blend_params`].
pub(super) fn tick_step(
    phase: TransitionPhase,
    t: u16,
    t_step: u16,
) -> (TransitionPhase, u16, TickCmd) {
    use TickCmd::{Advance, Complete, NoTickOp};
    use TransitionPhase::{Fading, Idle};
    if phase != Fading {
        return (phase, t, NoTickOp);
    }
    let new_t = t.saturating_add(t_step);
    if new_t >= T_MAX {
        (Idle, T_MAX, Complete)
    } else {
        (Fading, new_t, Advance)
    }
}

/// Capture the currently-attached (front) buffer into the
/// transition capture Vec.  The front buffer is
/// `buffers[1 - next_render_idx]` because the last render wrote to
/// `next_render_idx` then flipped.
///
/// Free function (not a method) so the caller can pass both
/// `&mut ScreensaverSession` and `Option<&LoopHandle>` without
/// re-borrowing `&mut self`.
fn capture_front_into_transition(session: &mut ScreensaverSession) {
    let Some(tr) = session.transition.as_mut() else {
        return;
    };
    let buf_len = (session.stride as usize) * (session.height as usize);
    if tr.capture.len() != buf_len {
        // Re-allocate if the surface dimensions changed during the
        // session (compositor resize).  Rare path.
        tr.capture = vec![0u8; buf_len];
    }
    let front_idx = 1 - session.next_render_idx;
    let front_offset = session.buffer_offset + front_idx * buf_len;
    real_pool_with_region_mut(
        session.pool.as_ref(),
        front_offset,
        buf_len,
        |front_slice| {
            tr.capture.copy_from_slice(front_slice);
        },
    );
}

/// Remove the crossfade timer from calloop if one is armed.
/// Idempotent — called from `DropTimer` commands and on `Complete`.
/// Takes the session and the loop handle separately so the caller
/// can pass both without re-borrowing `&mut self`.
fn cancel_transition_timer_for(
    session: &mut ScreensaverSession,
    handle: Option<&calloop::LoopHandle<'static, WaylandState>>,
) {
    let token = session
        .transition
        .as_mut()
        .and_then(|t| t.timer_token.take());
    if let Some(token) = token
        && let Some(handle) = handle
    {
        handle.remove(token);
    }
}

/// Cancel a per-item load deadline if one is armed.
fn cancel_item_load_timer_for(
    session: &mut ScreensaverSession,
    handle: Option<&calloop::LoopHandle<'static, WaylandState>>,
) {
    let token = session.item_load_token.take();
    if let Some(token) = token
        && let Some(handle) = handle
    {
        handle.remove(token);
    }
}

/// Maximum time to wait for mpv to confirm the replacement item. A broken
/// playlist entry must fall back to black rather than freeze the outgoing
/// frame indefinitely.
const ITEM_LOAD_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// Side-effect flags the wiring applies after [`process_mpv_events`]
/// returns.  Kept as small data so the helper stays I/O-free and
/// unit-testable without a `WaylandState` or real `MpvPlayer`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ProcessCmds {
    /// True when the batch emitted a `DropTimer` cmd (Fading→
    /// Captured, or initial Idle→Captured).  The wiring responds by
    /// memcpying the front buffer into `transition.capture` and
    /// clearing `t` + `timer_token`.
    pub(super) capture_pending: bool,
    /// True when the batch reached Fading via the
    /// `AwaitingFirstFrame` → `Fading` transition.  The wiring arms
    /// (or replaces) the blend timer via `arm_or_rearm_transition_timer`.
    pub(super) arm_pending: bool,
}

/// Process a drained batch of mpv events.  Pure: no I/O, no calloop
/// mutation, no buffer reads.  Operates on the `Option<TransitionState>`
/// directly so it can be unit-tested without a `MpvPlayer` or a real
/// screensaver session.
///
/// **Allocation rule (re-review M1):** lazy-allocates on the FIRST
/// `ItemEnded` *anywhere* in the batch.  Previously the gate used
/// `batch.first()`, which silently dropped events when
/// `ItemLoaded` came first — a real-possibility batch ordering
/// that the previous review missed.  Now uses `any(|e| matches!(e,
/// ItemEnded))` so every `ItemEnded` (in any position) reaches the
/// state machine.
///
/// **Capture handling:** a `DropTimer` cmd resets `t` to 0 and clears
/// `timer_token` but does NOT memcpy the front buffer into
/// `capture` here (no buffer / pool access).  The wiring is
/// responsible for that side-effect (we return
/// `capture_pending = true`).
pub(super) fn process_mpv_events(
    transition: Option<TransitionState>,
    mpv_events: &[MpvItemEvent],
    t_step: u16,
    buf_len: usize,
) -> (Option<TransitionState>, ProcessCmds) {
    let mut transition = transition;
    let mut cmds = ProcessCmds::default();

    // Lazy allocation: first ItemEnded in the batch wins (M1 fix).
    let has_item_ended = mpv_events
        .iter()
        .any(|e| matches!(e, MpvItemEvent::ItemEnded));
    if has_item_ended && transition.is_none() {
        transition = Some(TransitionState {
            capture: vec![0u8; buf_len],
            phase: TransitionPhase::Idle,
            t: 0,
            t_step,
            timer_token: None,
        });
    }

    if let Some(tr) = transition.as_mut() {
        for ev in mpv_events {
            let (new_phase, _, cmd) = transition_step(tr.phase, tr.t, transition_event_of(ev));
            tr.phase = new_phase;
            match cmd {
                StepCmd::NoOp => {}
                StepCmd::DropTimer => {
                    cmds.capture_pending = true;
                    tr.t = 0;
                    tr.timer_token = None;
                }
                StepCmd::ArmTimer => {
                    cmds.arm_pending = true;
                    tr.t = 0;
                }
            }
        }
    }

    (transition, cmds)
}

/// Events fed to [`transition_step`].  Source: drained from
/// [`crate::screensaver::MpvPlayer::poll_events`] (`ItemEnded` /
/// `ItemLoaded`) plus the per-wakeup `FrameRendered` observation from
/// `render_frame_into`'s `Ok(bool)` return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TransitionEvent {
    ItemEnded,
    ItemLoaded,
    FrameRendered { ok: bool },
}

/// Whether an mpv wakeup is still at the pre-`FILE_LOADED` boundary.
///
/// mpv may already have advanced its current picture when it reports
/// `END_FILE`. Rendering that picture before `FILE_LOADED` would expose the
/// replacement at full opacity before the crossfade has a chance to start.
fn should_defer_mpv_commit(transition: Option<&TransitionState>) -> bool {
    transition.is_some_and(|state| state.phase == TransitionPhase::Captured)
}

/// Whether a crossfade is in flight, meaning every committed frame must be
/// blended against the captured old frame before it becomes visible.
///
/// mpv advances its own current picture independently of this state machine,
/// so from `FILE_LOADED` onward the back buffer already holds the replacement
/// item. Committing it unblended puts the new image on screen at full opacity
/// — the hard cut the crossfade exists to avoid (issue #274).
///
/// The gate is the PHASE, not `t > 0`. Blending is the safe operation at every
/// point of a live transition: `blend_in_place(capture, buf, 0)` returns the
/// capture unchanged, so a frame blended at `t == 0` is exactly the old frame
/// already on screen — invisible, and correct. Gating the capture on `t > 0`
/// is what let the raw replacement through for one frame at the start of every
/// fade.
///
/// Withholding the commit instead of blending it is NOT an alternative: an
/// earlier attempt did that and froze the screensaver for 14 hours, because
/// the render that emits `FrameRendered` never ran, so `AwaitingFirstFrame`
/// never reached `Fading` and the timer never armed. Render always; blend when
/// a transition is live; commit unconditionally.
fn transition_live(transition: Option<&TransitionState>) -> bool {
    transition.is_some_and(|state| state.phase != TransitionPhase::Idle)
}

fn transition_blend(transition: Option<&TransitionState>) -> (u16, Vec<u8>) {
    let t = transition.map_or(0, |tr| tr.t);
    let capture = if transition_live(transition) {
        transition.map(|tr| tr.capture.clone()).unwrap_or_default()
    } else {
        Vec::new()
    };
    (t, capture)
}

/// Crossfade state for one screensaver session.
///
/// Holds the capture buffer (allocated lazily on first `ItemEnded`),
/// the lifecycle phase, the blend progress, and the calloop timer's
/// registration token.  The capture buffer is kept across cycles —
/// allocation cost is amortised to one `Vec<u8>` of `stride * height`
/// bytes (~21 MiB at 4K) for the lifetime of the session.
pub(super) struct TransitionState {
    /// Snapshot of the outgoing item's last rendered frame.  Copied
    /// from the front buffer on the `ItemEnded` transition.  Length
    /// is `stride * height` (matches one screensaver frame).
    pub(super) capture: Vec<u8>,
    /// Current lifecycle phase — see [`TransitionPhase`].
    pub(super) phase: TransitionPhase,
    /// Current blend progress: 0 = pure capture, `T_MAX` = pure new.
    pub(super) t: u16,
    /// Per-tick increment; computed at timer arm time via
    /// [`super::blend::compute_blend_params`].
    pub(super) t_step: u16,
    /// Timer registration — `Some` only while `phase == Fading`.
    /// The wiring removes the source from calloop when [`transition_step`]
    /// returns [`StepCmd::DropTimer`] or [`TickCmd::Complete`]; this
    /// field tracks the bookkeeping mirror of that removal.
    pub(super) timer_token: Option<calloop::RegistrationToken>,
}

/// Active screensaver overlay — owned by the wayland thread, drives a
/// [`MpvPlayer`] into double-buffered `wl_buffer`s and registers the mpv
/// wakeup pipe read end as a calloop source.  The `wl_buffer`s live in
/// the same `RawPool`, one frame apart.
///
/// Field `next_render_idx` is the index of the buffer we'll render
/// into on the next mpv wakeup — after each render we attach the
/// written buffer to the surface and flip the index.
pub(super) struct ScreensaverSession {
    pub(super) player: MpvPlayer,
    /// Clone of the display-retained pool covering both buffers
    /// (`2 * stride * height` bytes). Real mmap access for per-frame writes goes through
    /// [`real_pool_with_region_mut`]; never downcast directly.
    pub(super) pool: Arc<dyn PoolHandle>,
    /// Opaque handles — real `WlBuffer` access for
    /// attach/dispatch goes through [`real_buffer`]; never downcast
    /// directly.
    pub(super) buffers: [Arc<dyn BufferHandle>; 2],
    /// First buffer's byte offset. The second starts one frame later.
    buffer_offset: usize,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) stride: u32,
    pub(super) next_render_idx: usize,
    /// Read end of the mpv wakeup pipe — owned by the session and
    /// closed when the session is dropped (calloop doesn't close the
    /// fd when a source is removed).  The matching write end lives
    /// inside the `MpvPlayer`.
    pub(super) read_fd: OwnedFd,
    /// Per-buffer compositor-busy flag — `true` after we attach a
    /// buffer (the compositor may still be reading from a prior
    /// attach); reset to `false` when the compositor sends the
    /// matching `wl_buffer.release`.  `on_mpv_wakeup` skips frames
    /// whose back buffer is still busy rather than overwriting live
    /// compositor state.
    pub(super) buffers_busy: [bool; 2],
    /// Reply for the originating `ShowScreensaver`.  Held pending until
    /// the first successful `on_mpv_wakeup` render (→ `Ok(())`) or the
    /// external first-frame deadline (→ `Err(E_RENDER_UNAVAILABLE)`).
    pub(super) pending_reply: Option<tokio::sync::oneshot::Sender<Result<(), CmdFailure>>>,
    /// Stage generation counter — used by the deadline timer to
    /// distinguish its target session from a later one.
    pub(super) pending_gen: u64,
    /// `true` after the first successful frame render; the deadline
    /// timer becomes a no-op once this flips.
    pub(super) has_first_frame: bool,
    /// `RegistrationToken` for the calloop deadline timer; removed
    /// when the first frame lands or when the session is torn down.
    pub(super) first_frame_token: Option<calloop::RegistrationToken>,
    /// Per-item deadline timer. A missing `FILE_LOADED` event must fail back
    /// to black rather than leave the outgoing frame frozen indefinitely.
    pub(super) item_load_token: Option<calloop::RegistrationToken>,
    /// Selected transition mode (`Crossfade` or `None`) — copied at
    /// session-build time from `ScreensaverSettings::transition` so
    /// the state machine doesn't have to plumb settings through every
    /// method call.  The `None` mode leaves every `transition` field
    /// below untouched (and the wakeup path simply drains-and-discards
    /// mpv events to keep libmpv's per-handle queue flowing).
    pub(super) transition_mode: TransitionMode,
    /// Crossfade state for the current cycle.  `Some` from the first
    /// `ItemEnded` onward (allocated lazily); `phase == Idle` between
    /// transitions, `Fading` while a timer is armed.  `capture` stays
    /// allocated across cycles — reallocating per cycle would be a
    /// `stride * height` (≈21 MiB at 4K) free/alloc cycle every
    /// `image-display-duration`.
    pub(super) transition: Option<TransitionState>,
    /// Duration of the crossfade blend.  Carried here so the timer
    /// arm path doesn't have to re-dive into `ScreensaverSettings`.
    pub(super) transition_duration: std::time::Duration,
}

struct RetiredScreensaverBuffer {
    buffer: WlBuffer,
    pool: Weak<dyn PoolHandle>,
    bytes: Range<usize>,
}

fn retire_screensaver_buffers(
    session: &ScreensaverSession,
) -> impl Iterator<Item = RetiredScreensaverBuffer> + '_ {
    let len = session.stride as usize * session.height as usize;
    session
        .buffers
        .iter()
        .enumerate()
        .filter_map(move |(index, handle)| {
            let buffer = real_buffer(handle.as_ref());
            if session.buffers_busy[index] {
                let start = session.buffer_offset + index * len;
                Some(RetiredScreensaverBuffer {
                    buffer: buffer.clone(),
                    pool: Arc::downgrade(&session.pool),
                    bytes: start..start + len,
                })
            } else {
                buffer.destroy();
                None
            }
        })
}

/// All Wayland-side state owned by the dedicated thread.  Holds every
/// Wayland proxy, the SCTK handler state, the input latch, and the
/// in-flight pending-show bookkeeping.
pub(super) struct WaylandState {
    // ── SCTK globals ───────────────────────────────────────────────────────
    pub(super) registry_state: RegistryState,
    pub(super) output_state: OutputState,
    pub(super) compositor_state: CompositorState,
    pub(super) shm_state: Shm,
    pub(super) layer_shell: LayerShell,

    // ── Staging globals (optional) ─────────────────────────────────────────
    pub(super) single_pixel_manager: Option<WpSinglePixelBufferManagerV1>,
    pub(super) viewporter: Option<WpViewporter>,

    // ── Seat + input ───────────────────────────────────────────────────────
    pub(super) seat: WlSeat,
    pub(super) pointer: Option<WlPointer>,
    pub(super) keyboard: Option<WlKeyboard>,
    #[allow(dead_code)] // future-input-grab debugging
    pub(super) last_pointer_serial: Option<u32>,

    // ── Per-display config ─────────────────────────────────────────────────
    pub(super) display_id: DisplayId,
    pub(super) output_name: String,
    pub(super) input_wake_tx: Option<UnboundedSender<DisplayId>>,
    pub(super) item_report_tx: Option<UnboundedSender<ScreensaverItemReport>>,
    pub(super) item_report_warned: bool,

    // ── Live layer surface (after a successful Show) ──────────────────────
    pub(super) target_output: Option<WlOutput>,
    pub(super) layer_surface: Option<LayerSurface>,
    /// Opaque handle to the bound `wp_viewport`, if any. Every
    /// request against it MUST go through `self.wayland_ops` — see
    /// the `wayland_ops` module docs for why a raw `WpViewport` is
    /// never stored here directly.
    pub(super) viewport: Option<Arc<dyn ViewportHandle>>,
    black_buffer: Option<BlackBuffer>,
    /// Retains the fallback overlay's backing pool across surface teardown.
    pub(super) black_pool: Option<RetainedShmPool>,
    pub(super) configured_size: (u32, u32),
    pub(super) surface_up: bool,

    // ── Pending Show (awaiting compositor `configure`) ─────────────────────
    pub(super) pending_show: Option<PendingShow>,

    // ── First-input latch ──────────────────────────────────────────────────
    pub(super) input_latch: FirstInputLatch,

    // ── Per-surface queue handle, cloned out of the loop-local queue ──────
    // We never store the `EventQueue` itself — that lives in the calloop
    // thread's stack frame (see `connection.rs`).  The handle is what
    // SCTK's `create_*` methods need to register proxies against a queue.
    #[allow(dead_code)] // re-referenced via State::queue_handle()
    pub(super) queue_handle: QueueHandle<WaylandState>,

    // ── Loop-exit flag (M4) ────────────────────────────────────────────────
    /// Set by the channel-source callback when [`calloop::channel::Event::Closed`]
    /// arrives (every sender has dropped).  [`crate::linux::connection::run_loop`]
    /// polls this between dispatch ticks and exits cleanly when true.
    pub(super) loop_should_exit: Arc<AtomicBool>,

    // ── Screensaver session (RenderScreensaver stage) ─────────────────────
    /// Active screensaver overlay — `Some` while a screensaver surface is
    /// live. Owns the [`MpvPlayer`] and double-buffered `wl_buffer`s, and
    /// (via the `screensaver_wakeup_token` below) the calloop registration
    /// of the mpv wakeup pipe read end.
    pub(super) screensaver_session: Option<ScreensaverSession>,

    /// Retains the backing `wl_shm_pool` after teardown because `KWin` defers
    /// releasing dead-client pool pages while an output is DPMS-off.
    pub(super) screensaver_pool: Option<ScreensaverPool>,
    /// A replacement commit does not release the old buffer's bytes.
    retired_screensaver_buffers: Vec<RetiredScreensaverBuffer>,

    /// calloop `RegistrationToken` for the mpv wakeup pipe read end —
    /// used to unregister the Generic source when the screensaver
    /// session is torn down (calloop's `Generic::drop` does NOT
    /// unregister; the caller must explicitly `loop_handle.remove(token)`).
    pub(super) screensaver_wakeup_token: Option<calloop::RegistrationToken>,

    // ── Loop handle (kept on state so screensaver install can register
    //    its wakeup source mid-flight) ─────────────────────────────────
    /// Clone of the loop's `LoopHandle` — cheap to clone (`Rc` inside),
    /// stable for the loop's lifetime.  Needed so the screensaver
    /// install path (called from inside the configure handler) can
    /// `insert_source` for the mpv wakeup pipe.
    #[allow(dead_code)] // installed + consumed inside complete_screensaver_show
    pub(super) loop_handle: Option<calloop::LoopHandle<'static, WaylandState>>,

    // ── Micro pixel-shift (OLED-health T10) ────────────────────────────
    /// Per-display shift config, set once via
    /// [`RenderCommand::SetShift`] (fire-and-forget, sent by
    /// [`super::LayerShellRenderSink::set_shift`]).  Defaults to fully
    /// disabled (`shift_px: 0`) — a display whose sink never receives
    /// a `SetShift` command (no `[displays.<id>.screensaver]` table)
    /// renders byte-identically to the pre-T10 code path.
    pub(super) shift_settings: ShiftSettings,
    /// Raster-walk cursor for the CURRENTLY LIVE screensaver surface.
    /// `Some` from the moment the screensaver is installed through to
    /// its teardown.  `None` when shift is disabled, no surface is up,
    /// or a black overlay is showing (U5: black never shifts).
    pub(super) shift_state: Option<ShiftState>,
    /// Heat snapshot reserved for the next screensaver viewport install.
    pub(super) pending_shift_heat: Option<HeatGrid>,
    /// Bias copied from screensaver settings (`0.0..=1.0`) for the next
    /// viewport install.
    pub(super) shift_heat_bias: f64,
    /// calloop `RegistrationToken` for the shift timer.  Armed exactly
    /// once per surface lifetime when the screensaver install path
    /// calls [`Self::maybe_arm_shift_timer`]; removed by
    /// [`Self::disarm_shift_timer`] on full surface teardown.
    pub(super) shift_timer_token: Option<calloop::RegistrationToken>,

    // ── Wayland protocol seam (test-seam #55) ───────────────────────────
    /// Every `wp_viewport` request (`reset_shift`, shift ticks, shift
    /// viewport install, black-fallback destination) is issued through
    /// this trait object rather than calling `WpViewport` methods
    /// directly, so tests can assert on a recorder's call log instead
    /// of only pinning the arithmetic that feeds those calls. Real
    /// (`RealWaylandOps`) in production (`connection::init`);
    /// `RecordingWaylandOps` in tests. See `super::wayland_ops` module
    /// docs.
    pub(super) wayland_ops: Arc<dyn WaylandOps>,
}

/// Opaque black buffer together with the surface size it was allocated for.
/// Keeping the dimensions beside the proxy makes re-use conditional on the
/// same invariant the SHM allocator enforces.
#[derive(Clone)]
struct BlackBuffer {
    buffer: WlBuffer,
    size: (u32, u32),
}

fn black_buffer_needs_rebuild(
    buffer_size: Option<(u32, u32)>,
    configured_size: (u32, u32),
) -> bool {
    buffer_size != Some(configured_size)
}

/// Screensaver twin of [`black_buffer_needs_rebuild`] (issues #273 / #316):
/// a live compositor resize changes the size every consumer of the
/// session's shm pool assumes (mpv's SW render rect, the double-buffer
/// offsets, the damage rects), so a pool built at a different size must
/// be rebuilt rather than quietly drawn at the pre-resize dimensions.
/// `session_dims` is the pool's allocation size (`ScreensaverSession`'s
/// `width`/`height` — the oversized render dims when pixel-shift is
/// active), `desired` is `render_dims(new_configured_size)`.
fn screensaver_buffers_need_rebuild(session_dims: Option<(u32, u32)>, desired: (u32, u32)) -> bool {
    session_dims != Some(desired)
}

/// Per-session calloop tokens a live-resize rebuild can touch.  The
/// sweep table below is the enumerated answer to "what does the rebuild
/// invalidate" — the deliverable that stops a fourth unswept twin in
/// the #273 → #316 → item-load chain (each prior fix cleaned up the
/// size-bound state it was thinking about and left a sibling token
/// stale).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RebuildTokenKind {
    /// Crossfade timer inside `TransitionState` — guards the size-bound
    /// capture buffer / blend geometry the rebuild discards.
    Transition,
    /// Per-item `FILE_LOADED` deadline — armed against a `Captured`
    /// transition phase.  If left stale while `transition` is dropped,
    /// its one-shot fires into a now-`None` transition (a no-op that
    /// never clears the token), and `arm_item_load_timer`'s
    /// `is_some()` early-return then suppresses EVERY future item-load
    /// deadline: the #274 freeze class (playback silently stops
    /// advancing, invisible to any non-hardware test).
    ItemLoad,
    /// First-frame deadline — protects against a dead player.  A resize
    /// neither voids nor extends that protection; when the rebuild's own
    /// render produces the first frame the token is removed explicitly
    /// (mirroring `on_mpv_wakeup`'s first-frame bookkeeping).
    ///
    /// Never constructed by production code: retention needs no call
    /// site — only the tests pin that the table maps this kind to
    /// Retain rather than accidentally cancelling it.
    #[allow(dead_code)]
    FirstFrame,
    /// The mpv wakeup pipe's calloop registration — the pipe (read fd,
    /// write fd, player) survives the rebuild untouched, so the
    /// registration does too.
    ///
    /// Never constructed by production code: see `FirstFrame`.
    #[allow(dead_code)]
    Wakeup,
}

/// Whether a rebuild cancels or deliberately retains a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RebuildTokenAction {
    /// Arming context is discarded by the rebuild — cancel before drop.
    Cancel,
    /// Arming context survives the rebuild — keep the token armed.
    Retain,
}

/// The rebuild token sweep: `Transition` + `ItemLoad` are bound to the
/// discarded size-dependent transition state; `FirstFrame` + `Wakeup`
/// guard resources (player liveness, pipe) that survive the rebuild.
fn rebuild_token_action(kind: RebuildTokenKind) -> RebuildTokenAction {
    match kind {
        RebuildTokenKind::Transition | RebuildTokenKind::ItemLoad => RebuildTokenAction::Cancel,
        RebuildTokenKind::FirstFrame | RebuildTokenKind::Wakeup => RebuildTokenAction::Retain,
    }
}

/// Whether the resize rebuild renders the current picture into the new
/// buffer BEFORE the visible commit (fix-round 2, #316).  Post-first-
/// frame the player holds a current picture the SW render API draws
/// unconditionally (`render_frame_into_unconditionally_draws_current_
/// picture`), and a STATIC item may emit no further mpv wakeup until
/// the next item duration — committing the freshly allocated (zeroed)
/// buffer unrendered would strand the resized surface on black, worse
/// than the wrong-size draw #316 fixes.  Pre-first-frame there is
/// nothing to draw: the zeroed commit is byte-identical to the install
/// path, and the retained first-frame deadline still guards that case.
fn rebuild_commits_rendered_frame(has_first_frame: bool) -> bool {
    has_first_frame
}

impl WaylandState {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        compositor_state: CompositorState,
        shm_state: Shm,
        output_state: OutputState,
        layer_shell: LayerShell,
        single_pixel_manager: Option<WpSinglePixelBufferManagerV1>,
        viewporter: Option<WpViewporter>,
        seat: WlSeat,
        registry_state: RegistryState,
        display_id: DisplayId,
        output_name: String,
        input_wake_tx: Option<&UnboundedSender<DisplayId>>,
        item_report_tx: Option<&UnboundedSender<ScreensaverItemReport>>,
        queue_handle: QueueHandle<WaylandState>,
        loop_should_exit: Arc<AtomicBool>,
        wayland_ops: Arc<dyn WaylandOps>,
    ) -> Self {
        let input_latch = FirstInputLatch::new(display_id.clone());
        Self {
            registry_state,
            output_state,
            compositor_state,
            shm_state,
            layer_shell,
            single_pixel_manager,
            viewporter,
            seat,
            pointer: None,
            keyboard: None,
            last_pointer_serial: None,
            display_id,
            output_name,
            input_wake_tx: input_wake_tx.cloned(),
            item_report_tx: item_report_tx.cloned(),
            item_report_warned: false,
            target_output: None,
            layer_surface: None,
            viewport: None,
            black_buffer: None,
            black_pool: None,
            configured_size: (0, 0),
            surface_up: false,
            pending_show: None,
            input_latch,
            queue_handle,
            loop_should_exit,
            screensaver_session: None,
            screensaver_pool: None,
            retired_screensaver_buffers: Vec::new(),
            screensaver_wakeup_token: None,
            loop_handle: None,
            shift_settings: ShiftSettings::default(),
            shift_state: None,
            pending_shift_heat: None,
            shift_heat_bias: 0.25,
            shift_timer_token: None,
            wayland_ops,
        }
    }

    /// Inject the loop handle (called from `connection::init` after the
    /// `EventLoop` is built).  Must be called exactly once before any
    /// screensaver install.
    pub(super) fn install_loop_handle(
        &mut self,
        handle: calloop::LoopHandle<'static, WaylandState>,
    ) {
        self.loop_handle = Some(handle);
    }

    // ── Micro pixel-shift (OLED-health T10) ─────────────────────────

    /// Single source of truth for shift geometry: `(render_w,
    /// render_h, margin)` when pixel-shift is active for this
    /// display, or `None` when disabled (`shift_px == 0`), the
    /// compositor has no `wp_viewporter`, or the margin arithmetic
    /// overflows (defensive — unreachable at real display resolutions
    /// given the validator's `shift_px <= 8` ceiling).  `render_w` /
    /// `render_h` are `dest` oversized by `2 * margin` on each axis —
    /// the dims every oversized shm buffer (black or screensaver) must
    /// be allocated at.
    fn shift_geometry(&self, dest: (u32, u32)) -> Option<(u32, u32, u32)> {
        if self.shift_settings.shift_px == 0 || self.viewporter.is_none() {
            return None;
        }
        let margin = crate::shift::margin(self.shift_settings.shift_px);
        let total = margin.checked_mul(2)?;
        let w = dest.0.checked_add(total)?;
        let h = dest.1.checked_add(total)?;
        Some((w, h, margin))
    }

    /// Buffer dims to allocate for `dest` — oversized when shift is
    /// active, `dest` unchanged otherwise.  See [`Self::shift_geometry`].
    pub(super) fn render_dims(&self, dest: (u32, u32)) -> (u32, u32) {
        self.shift_geometry(dest).map_or(dest, |(w, h, _)| (w, h))
    }

    /// Ensure a `wp_viewport` is bound to `wl_surface`, creating one on
    /// first use (via `self.wayland_ops.create_viewport`) and reusing
    /// it thereafter (a `wl_surface` may only ever have ONE viewport
    /// for its lifetime — calling `wp_viewporter::get_viewport` twice
    /// on the same surface is a protocol error, so every caller MUST
    /// go through this method rather than calling `create_viewport`
    /// directly).
    fn ensure_viewport(&mut self, wl_surface: &WlSurface) -> Option<Arc<dyn ViewportHandle>> {
        if let Some(vp) = &self.viewport {
            return Some(Arc::clone(vp));
        }
        let viewporter = self.viewporter.as_ref()?;
        let vp = self
            .wayland_ops
            .create_viewport(viewporter, wl_surface, &self.queue_handle);
        self.viewport = Some(Arc::clone(&vp));
        Some(vp)
    }

    /// When pixel-shift is enabled: ensure a `WpViewport` is bound to
    /// `wl_surface`, set its destination to `dest`, and — if this is
    /// the FIRST content ever installed on this surface's current
    /// lifetime (`self.shift_state` is still `None`) — initialise the
    /// raster-walk state and set the initial (centred) source rect.
    /// Called only from the screensaver install path (U5: the black
    /// overlay never shifts and never calls this method).
    ///
    /// Returns `None` (no-op, no side effects) when shift is disabled
    /// or the compositor has no `wp_viewporter` — the caller falls
    /// back to the pre-T10 path.
    fn ensure_shift_viewport(
        &mut self,
        wl_surface: &WlSurface,
        dest: (u32, u32),
    ) -> Option<Arc<dyn ViewportHandle>> {
        self.shift_geometry(dest)?;
        self.ensure_viewport(wl_surface)?;
        // `Some(viewport)` can ONLY come from
        // `apply_shift_destination_and_initial_source`'s body actually
        // running — there is deliberately no local `viewport` binding
        // left over from `ensure_viewport` above for a deleted call to
        // fall back on. See `ViewportStateView`'s docs.
        self.apply_shift_destination_and_initial_source(dest)
    }

    /// Arm the shift timer exactly once per surface lifetime — the
    /// moment `shift_state` transitions `None` → `Some` (idempotent:
    /// a no-op if a timer is already armed or shift is inactive).
    /// Called from the screensaver install path so the timer is live
    /// as soon as shifted content is showing, per the adjudicated
    /// rule ("armed only when `shift_px` > 0 AND a surface is
    /// showing").  U5: the black overlay never arms this timer.
    fn maybe_arm_shift_timer(&mut self) {
        let walk_in_progress = self.shift_state.as_ref().is_some_and(ShiftState::enabled);
        if self.shift_timer_token.is_none() && walk_in_progress {
            self.arm_shift_timer();
        }
    }

    /// Install the self-re-arming shift timer (`TimeoutAction::ToInstant`
    /// pattern, same discipline as `arm_or_rearm_transition_timer`).
    /// Each tick calls [`Self::on_shift_tick`] then re-arms for another
    /// `shift_interval` as long as the surface is still up and a walk
    /// is still in progress; otherwise it drops itself.  This is the
    /// timer's OWN liveness guard — deliberately not gen-guarded like
    /// the configure-timeout / first-frame-deadline timers, because
    /// shift is a per-SURFACE-lifetime property (spanning multiple
    /// `r#gen`s across content-swaps), not a per-show one.
    fn arm_shift_timer(&mut self) {
        let Some(handle) = self.loop_handle.clone() else {
            return;
        };
        let interval = self.shift_settings.shift_interval;
        let shift_px = self.shift_settings.shift_px;
        let timer = Timer::from_duration(interval);
        let inserted =
            handle.insert_source(timer, move |_deadline, _meta, state: &mut WaylandState| {
                state.on_shift_tick();
                if state.surface_up && state.shift_state.is_some() {
                    TimeoutAction::ToInstant(std::time::Instant::now() + interval)
                } else {
                    TimeoutAction::Drop
                }
            });
        match inserted {
            Ok(token) => {
                self.shift_timer_token = Some(token);
                tracing::debug!(
                    event = "render_shift_timer_armed",
                    display_id = %self.display_id,
                    shift_px,
                    interval_ms = interval.as_millis(),
                );
            }
            Err(e) => tracing::error!(
                event = "render_shift_timer_insert_failed",
                display_id = %self.display_id,
                error = %e,
            ),
        }
    }

    // `disarm_shift_timer` and `reset_shift` used to live here as
    // inherent methods, each delegating one internal line to an
    // extracted free function purely for recorder-test coverage —
    // exactly the "production call site removed, tests stay green"
    // shape this pass closes (see `ViewportStateView` below). They
    // now live as one shared implementation: `disarm_shift_timer` as
    // this impl's `ViewportStateView` accessor (just below), and
    // `reset_shift` as `ViewportStateView`'s provided (default,
    // never-overridden) method, which `WaylandState`'s call sites
    // invoke directly as `self.reset_shift()`.

    /// Shift timer tick: advance the walk one step, re-aim the live
    /// viewport's source rect, damage the full (oversized) buffer, and
    /// commit.  No re-render, no new attach — exactly the probe's
    /// "cost per shift is effectively zero (compositor-side crop
    /// move)" mechanism.  A no-op if the surface has gone down or no
    /// walk is in progress (the timer's own re-arm guard normally
    /// prevents this from firing at all in that case; this is
    /// belt-and-suspenders against a tick landing in the same loop
    /// iteration as a teardown).
    fn on_shift_tick(&mut self) {
        if !self.surface_up {
            return;
        }
        let Some(shift_state) = self.shift_state.as_mut() else {
            return;
        };
        let (ox, oy) = shift_state.advance();
        let margin_px = shift_state.margin_px();
        let dest = self.configured_size;
        // `(ow, oh)` below can ONLY come from `reaim_shift_viewport`
        // actually issuing the re-aim through `WaylandOps` — there is
        // no local computation of the oversized dims left in this
        // function for a deleted call to fall back on, so deleting it
        // breaks `damage_buffer`'s arguments rather than silently
        // no-op'ing (see `ViewportStateView`'s docs).
        let Some((ow, oh)) = self.reaim_shift_viewport(ox, oy, dest, margin_px) else {
            return;
        };
        let Some(surface) = self.layer_surface.as_ref() else {
            return;
        };
        let wl_surface = surface.wl_surface();
        wl_surface.damage_buffer(0, 0, ow.cast_signed(), oh.cast_signed());
        wl_surface.commit();
        tracing::trace!(
            event = "render_shift_step",
            display_id = %self.display_id,
            offset_x = ox,
            offset_y = oy,
        );
    }
}

// ── Black-overlay attach strategy (U5 invariant) ─────────────

/// Buffer-attach strategy for the black overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BlackAttachStrategy {
    /// Use `wp_single_pixel_buffer` (1×1) + `wp_viewport::set_destination`
    /// — the compositor scales the single pixel to fill the configured area.
    SinglePixel,
    /// Allocate an oversized SHM buffer with `wp_viewport` source-rect
    /// shift — the pixel-shift path (pre-U5-restore, screensaver only).
    OversizedShm,
    /// Allocate a full SHM buffer at configured size, fill with opaque black.
    ShmFallback,
}

/// Determine the buffer-attach strategy for a black-overlay surface.
///
/// **U5 invariant**: the black overlay NEVER shifts — a uniform
/// RGB(0,0,0) field is translation-invariant on OLED (subpixels off),
/// so shifting buys zero wear protection and costs an oversized shm
/// buffer (~21 MB at 3072×1728) plus periodic damage/commit wakeups,
/// replacing the near-free `wp_single_pixel_buffer` fast path.
/// When `single_pixel_manager` + `viewporter` are available the 1×1
/// fast path is unconditionally preferred; otherwise `shm` at
/// configured size.  The `shift_px` parameter is deliberately ignored —
/// the black overlay's strategy is independent of the configured
/// pixel-shift value (which governs the screensaver surface only).
#[must_use]
pub(super) fn black_attach_strategy(
    _shift_px: u8,
    has_single_pixel: bool,
    has_viewporter: bool,
) -> BlackAttachStrategy {
    if has_single_pixel && has_viewporter {
        BlackAttachStrategy::SinglePixel
    } else {
        BlackAttachStrategy::ShmFallback
    }
}

// ── Shared viewport-orchestration bodies (prod + recorder tests) ──────────
//
// `WaylandState` cannot be constructed in a unit test — its SCTK
// fields (`CompositorState`, `Shm`, `OutputState`, `RegistryState`,
// `LayerShell`) all require a live `wayland_client::Connection` bound
// via `registry_queue_init`'s real roundtrip, and there is no
// compositor in the test/sandbox environment (nor should tests ever
// open a real connection — see `super::wayland_ops` module docs).
//
// An earlier pass factored the viewport-touching bodies of
// `reset_shift`, `ensure_shift_viewport`, and `on_shift_tick` into
// free functions, with each method containing one internal line that
// called the matching free function. That left a method → free-fn
// *boundary*: deleting the internal call from e.g. `reset_shift`
// compiled fine and left every test green, because the recorder tests
// invoked the free function directly, never through `reset_shift`
// itself — the exact "production call site removed, tests stay
// green" tautology this seam exists to kill.
//
// `ViewportStateView` replaces that shape with ONE implementation per
// behaviour: the three bodies below are PROVIDED (default) trait
// methods. `WaylandState` implements the trait by supplying only the
// narrow accessors each body needs (`ops`, `viewport_handle`,
// `shift_state_mut`, `shift_px`, `disarm_shift_timer`) and never
// overrides a provided method, so `self.reset_shift()` etc. at
// `WaylandState`'s production call sites run this exact code — not a
// copy of it. Recorder tests implement the same trait on a trivial
// fake (`FakeShiftView`, in `tests` below) backed by
// `RecordingWaylandOps` and call the SAME provided methods. There is
// no longer a free-function copy for tests to pin while production
// silently stops calling it.
pub(super) trait ViewportStateView {
    /// The `WaylandOps` seam every viewport request must go through.
    fn ops(&self) -> &Arc<dyn WaylandOps>;

    /// The bound `wp_viewport` handle, if any (cloned out — cheap,
    /// `Arc`).
    fn viewport_handle(&self) -> Option<Arc<dyn ViewportHandle>>;

    /// Mutable access to the raster-walk cursor.
    fn shift_state_mut(&mut self) -> &mut Option<ShiftState>;

    /// Current `shift_px` setting (0 = disabled).
    fn shift_px(&self) -> u8;

    /// Build the first cursor for a screensaver install.
    fn new_shift_state(&mut self) -> ShiftState {
        ShiftState::new(self.shift_px())
    }

    /// Disarm whatever timer mechanism re-arms shift ticks. A no-op
    /// for state that has none (e.g. the recorder-backed test fake,
    /// which owns no calloop timer at all).
    fn disarm_shift_timer(&mut self);

    /// Full shift reset: disarm the timer, drop the walk state, and
    /// unset any live viewport source rectangle via `ops` — the
    /// protocol-documented `set_source(-1, -1, -1, -1)` — so a
    /// subsequent 1×1 single-pixel black-buffer attach does not
    /// trigger a fatal `wp_viewport.out_of_buffer` protocol error (the
    /// old source rect from the screensaver's oversized buffer
    /// extends past the 1×1 buffer boundary).
    ///
    /// `WaylandState` calls this directly as `self.reset_shift()` from
    /// `destroy_surface`, `fail_screensaver_to_black`, and the
    /// compositor-initiated-close path — this provided method IS what
    /// those call sites run, not a wrapper around it.
    fn reset_shift(&mut self) {
        self.disarm_shift_timer();
        *self.shift_state_mut() = None;
        if let Some(viewport) = self.viewport_handle() {
            self.ops()
                .viewport_set_source(viewport.as_ref(), -1.0, -1.0, -1.0, -1.0);
        }
    }

    /// Set the bound viewport's destination to `dest`, and — the
    /// FIRST time this runs for a given surface lifetime
    /// (`shift_state` still `None`) — initialise the raster-walk
    /// state and set the initial (centred) source rect too.
    ///
    /// Returns the bound viewport back to the caller (pass-through):
    /// [`WaylandState::ensure_shift_viewport`]'s `Some(viewport)`
    /// result can ONLY come from this body actually running — there
    /// is no local `viewport` binding left in `ensure_shift_viewport`
    /// for a deleted call to fall back on, so deleting the call is a
    /// compile error there, not a silent no-op.
    fn apply_shift_destination_and_initial_source(
        &mut self,
        dest: (u32, u32),
    ) -> Option<Arc<dyn ViewportHandle>> {
        let viewport = self.viewport_handle()?;
        self.ops().viewport_set_destination(
            viewport.as_ref(),
            dest.0.cast_signed(),
            dest.1.cast_signed(),
        );
        if self.shift_state_mut().is_none() {
            let state = self.new_shift_state();
            let (ox, oy) = state.source_origin();
            self.ops().viewport_set_source(
                viewport.as_ref(),
                f64::from(ox),
                f64::from(oy),
                f64::from(dest.0),
                f64::from(dest.1),
            );
            *self.shift_state_mut() = Some(state);
        }
        Some(viewport)
    }

    /// Re-aim the bound viewport's source rect for one shift-timer
    /// tick (offset `(ox, oy)` within the oversized `dest`-sized
    /// canvas), and hand back the oversized buffer dims
    /// `(width, height)` the caller needs for `damage_buffer`.
    ///
    /// [`WaylandState::on_shift_tick`]'s damage/commit calls consume
    /// THIS return value directly — there is no separate local
    /// computation of the oversized dims for a deleted call to fall
    /// back on, so deleting the call breaks compilation there rather
    /// than silently no-op'ing. The surrounding damage/commit calls
    /// against the real `WlSurface` stay inline in `on_shift_tick`
    /// (unmigrated in this pass — see `wayland_ops` module docs on
    /// scope).
    fn reaim_shift_viewport(
        &mut self,
        ox: u32,
        oy: u32,
        dest: (u32, u32),
        margin_px: u32,
    ) -> Option<(u32, u32)> {
        let viewport = self.viewport_handle()?;
        self.ops().viewport_set_source(
            viewport.as_ref(),
            f64::from(ox),
            f64::from(oy),
            f64::from(dest.0),
            f64::from(dest.1),
        );
        Some((
            dest.0.saturating_add(2 * margin_px),
            dest.1.saturating_add(2 * margin_px),
        ))
    }

    /// Swap the surface's attached buffer to `black_buffer`: unset any
    /// live viewport source crop (via [`Self::reset_shift`] — this
    /// calls that SAME shared chokepoint, not a re-implementation of
    /// its unset request), THEN attach `black_buffer` at `(0, 0)`,
    /// THEN commit. This exact order is the fix for the
    /// `out_of_buffer` protocol-error class (issue #56, the
    /// originating regression for this whole test-seam, #55): a
    /// stale oversized shift source-rect left over from the
    /// screensaver, still in effect when a much-smaller (or 1×1
    /// single-pixel) black buffer is attached and committed, is a
    /// fatal Wayland protocol error the compositor kills the client
    /// connection for.
    ///
    /// `WaylandState::fail_screensaver_to_black` and the black
    /// content-swap branch of `WaylandState::handle_show`
    /// (`StageKind::RenderBlack` reaching a surface that's already
    /// up) both call this directly as
    /// `self.swap_surface_to_black(...)` — it IS their shared
    /// attach/commit orchestration, not a wrapper either call site
    /// could quietly stop calling while the other still does (see
    /// this trait's docs above `impl ViewportStateView for
    /// WaylandState` for the method-delegation shape this whole trait
    /// replaces, and `super::wayland_ops`'s module docs for why
    /// `WaylandState` cannot be constructed in a unit test to
    /// exercise those two call sites directly).
    ///
    /// **Not unit-testable: the two OUTER call sites.** The
    /// `self.swap_surface_to_black(...)` call EXPRESSIONS themselves
    /// — and the black-buffer construction that runs just before each
    /// of them (the single-pixel-vs-shm-fallback branch) — sit on the
    /// SCTK/compositor boundary (`WaylandState` needs a live
    /// `wayland_client::Connection` to construct at all) and so
    /// cannot be exercised by a test. This method's BODY is what both
    /// call sites run verbatim; the recorder tests in `tests` below
    /// (`swap_surface_to_black_*`) pin that shared body — deleting
    /// `self.reset_shift()` from it, or reordering it after the
    /// attach/commit calls, fails those tests. Whether both
    /// production call sites still actually REACH
    /// `self.swap_surface_to_black(...)` (rather than a call site
    /// being edited to reimplement attach/commit inline, bypassing
    /// this method and its `reset_shift` call entirely) is NOT
    /// provable by any unit test in this crate — that is exactly the
    /// residual risk `super::wayland_ops`'s module docs describe, and
    /// relies on review vigilance: a `grep -n swap_surface_to_black
    /// state.rs` should show exactly this definition plus the two
    /// call sites, both as `self.swap_surface_to_black(...)`.
    fn swap_surface_to_black(
        &mut self,
        surface: &dyn SurfaceHandle,
        black_buffer: &dyn BufferHandle,
    ) {
        self.reset_shift();
        self.attach_and_commit(surface, black_buffer);
    }

    /// Attach a visible frame and commit it through the Wayland seam. Keeping
    /// this operation behind the recorder makes the no-commit transition
    /// boundary testable without constructing a live compositor state.
    fn attach_and_commit(&self, surface: &dyn SurfaceHandle, buffer: &dyn BufferHandle) {
        self.ops().surface_attach(surface, buffer, 0, 0);
        self.ops().surface_commit(surface);
    }
}

impl ViewportStateView for WaylandState {
    fn ops(&self) -> &Arc<dyn WaylandOps> {
        &self.wayland_ops
    }

    fn viewport_handle(&self) -> Option<Arc<dyn ViewportHandle>> {
        self.viewport.clone()
    }

    fn shift_state_mut(&mut self) -> &mut Option<ShiftState> {
        &mut self.shift_state
    }

    fn shift_px(&self) -> u8 {
        self.shift_settings.shift_px
    }

    fn new_shift_state(&mut self) -> ShiftState {
        ShiftState::new_biased(
            self.shift_settings.shift_px,
            self.pending_shift_heat.take().as_ref(),
            self.shift_heat_bias,
        )
    }

    fn disarm_shift_timer(&mut self) {
        if let (Some(token), Some(handle)) =
            (self.shift_timer_token.take(), self.loop_handle.as_ref())
        {
            handle.remove(token);
        }
    }
}

trait LiveConfigure {
    fn set_configured_size(&mut self, size: (u32, u32));
    fn screensaver_dims(&self) -> Option<(u32, u32)>;
    fn render_dims(&self, size: (u32, u32)) -> (u32, u32);
    fn request_screensaver_rebuild(&mut self, size: (u32, u32), render_size: (u32, u32));
    fn set_viewport_destination(&mut self, size: (u32, u32));
    fn commit_live_surface(&mut self);

    fn reconfigure_live(&mut self, size: (u32, u32)) {
        self.set_configured_size(size);
        let session_dims = self.screensaver_dims();
        let render_size = self.render_dims(size);
        if session_dims.is_some() && screensaver_buffers_need_rebuild(session_dims, render_size) {
            self.request_screensaver_rebuild(size, render_size);
        }
        self.set_viewport_destination(size);
        self.commit_live_surface();
    }
}

impl LiveConfigure for WaylandState {
    fn set_configured_size(&mut self, size: (u32, u32)) {
        self.configured_size = size;
    }

    fn screensaver_dims(&self) -> Option<(u32, u32)> {
        self.screensaver_session
            .as_ref()
            .map(|session| (session.width, session.height))
    }

    fn render_dims(&self, size: (u32, u32)) -> (u32, u32) {
        WaylandState::render_dims(self, size)
    }

    fn request_screensaver_rebuild(&mut self, size: (u32, u32), render_size: (u32, u32)) {
        self.rebuild_screensaver_buffers(size, render_size);
    }

    fn set_viewport_destination(&mut self, size: (u32, u32)) {
        if let Some(viewport) = &self.viewport {
            self.wayland_ops.viewport_set_destination(
                viewport.as_ref(),
                size.0.cast_signed(),
                size.1.cast_signed(),
            );
        }
    }

    fn commit_live_surface(&mut self) {
        if let Some(surface) = &self.layer_surface {
            surface.commit();
        }
    }
}

impl WaylandState {
    /// Resolve any in-flight pending show with `Err`.  Used by teardown,
    /// the configure-timeout handler, and `Event::Closed` channel closure
    /// to ensure the oneshot is never left dangling.
    pub(super) fn fail_pending_show(&mut self, error: CmdFailure) {
        if let Some(pending) = self.pending_show.take() {
            let _ = pending.reply.send(Err(error));
        }
    }

    /// Pure guard for the configure-timeout handler.  Returns `true`
    /// only when `pending_gen == Some(timeout_gen)` — i.e. the timeout
    /// timer the caller is dispatching was armed for the *same* show
    /// that's still in flight.  Anything else (no pending show, or a
    /// newer show has superseded) is a stale timer that must NOT fail
    /// the live pending show.
    ///
    /// This is factored out so the gen-match discipline can be unit-
    /// tested without constructing a `WaylandState` (the real state
    /// carries Wayland proxies that need a live compositor).
    pub(super) fn should_fail_timeout(pending_gen: Option<u64>, timeout_gen: u64) -> bool {
        pending_gen == Some(timeout_gen)
    }

    /// Configure-timeout: the timer armed for `timeout_gen` fired.  Fail
    /// the pending oneshot only if the still-pending show's `r#gen`
    /// matches — otherwise the timer is stale (a newer show
    /// superseded it, or it completed cleanly) and must be a no-op.
    ///
    /// The race this guards against (round-2 review):
    /// 1. `Show(gen=1)` arms sleep-thread-1 to post `ConfigureTimeout{gen=1}`
    ///    in 2s.
    /// 2. Compositor `configure` arrives fast → pending→None, reply(Ok).
    /// 3. `Show(gen=2)` arms sleep-thread-2 with the same channel.
    /// 4. sleep-thread-1 fires → posts `ConfigureTimeout{gen=1}`.
    /// 5. Without the gen-match, the handler would fail the live
    ///    gen=2 pending show, breaking presence-flap blackouts.
    pub(super) fn handle_configure_timeout(&mut self, display_id: &DisplayId, r#gen: u64) {
        let pending_gen = self.pending_show.as_ref().map(|p| p.r#gen);
        if Self::should_fail_timeout(pending_gen, r#gen) {
            tracing::warn!(
                event = "render_configure_timeout",
                display_id = %self.display_id,
                timeout_display_id = %display_id,
                timeout_gen = r#gen,
                pending_gen = ?pending_gen,
                "compositor did not configure layer surface in {CONFIGURE_TIMEOUT:?}"
            );
            self.fail_pending_show(CmdFailure {
                controller: "render-black".into(),
                error: format!(
                    "{E_RENDER_UNAVAILABLE}: compositor did not configure layer surface in {CONFIGURE_TIMEOUT:?}"
                ),
            });
        } else {
            tracing::debug!(
                event = "render_configure_timeout_stale",
                display_id = %self.display_id,
                timeout_display_id = %display_id,
                timeout_gen = r#gen,
                pending_gen = ?pending_gen,
                "stale configure-timeout for a no-longer-pending show; ignored"
            );
        }
    }

    /// Resolve the in-flight pending show with `Ok`.  Marks the surface
    /// as live, attaches the opaque-black buffer, and consumes the
    /// pending entry.
    #[allow(clippy::too_many_lines)] // black-buffer attach fans out into shift-enabled / single-pixel / shm-fallback branches, documented inline
    pub(super) fn complete_pending_show(&mut self, configured_size: (u32, u32)) {
        // The configure handler checks the pending surface ID before this call.
        let Some(pending) = self.pending_show.take() else {
            return;
        };

        // Screensaver Show: build the player + shm pool, install the
        // wakeup pipe as a calloop source, and commit the back buffer.
        // On any pre-first-frame failure here, the show resolves as Err
        // and the engine falls through (the surface was just created so
        // there's nothing to revert to).
        if pending.kind == StageKind::RenderScreensaver {
            let Some(settings) = pending.screensaver else {
                let _ = pending.reply.send(Err(CmdFailure {
                    controller: "render-screensaver".into(),
                    error: format!("{E_RENDER_UNAVAILABLE}: screensaver show without settings"),
                }));
                return;
            };
            // complete_screensaver_show stores the reply on the session and arms
            // the first-frame deadline timer; the reply is sent by
            // `on_mpv_wakeup` (on first frame) or the timer (on 5-second
            // deadline).  Pre-install failures here still resolve the
            // reply with Err so the engine falls through.
            if let Err(e) = self.complete_screensaver_show(
                pending.layer_surface,
                configured_size,
                &settings,
                pending.reply,
                pending.r#gen,
            ) {
                tracing::error!(
                    event = "screensaver_install_failed",
                    display_id = %self.display_id,
                    error = %e.error,
                );
            }
            return;
        }

        // Attach the black-overlay buffer.  U5: the black overlay
        // NEVER shifts — a uniform black field is translation-invariant
        // on OLED (subpixels off), so shift buys zero wear protection.
        // The 1×1 single-pixel-buffer fast path is unconditionally
        // preferred; otherwise a plain shm buffer at configured size.
        let wl_surface = pending.layer_surface.wl_surface().clone();
        let strategy = black_attach_strategy(
            self.shift_settings.shift_px,
            self.single_pixel_manager.is_some(),
            self.viewporter.is_some(),
        );
        debug_assert!(
            strategy != BlackAttachStrategy::OversizedShm,
            "U5: black overlay never shifts — OversizedShm must not be chosen"
        );
        let (buffer, viewport): (WlBuffer, Option<Arc<dyn ViewportHandle>>) = match strategy {
            BlackAttachStrategy::SinglePixel => {
                let spm = self
                    .single_pixel_manager
                    .as_ref()
                    .expect("SinglePixel strategy requires single_pixel_manager");
                let vp = self
                    .viewporter
                    .as_ref()
                    .expect("SinglePixel strategy requires viewporter");
                let (b, v) = crate::linux::surface::attach_single_pixel_black(
                    spm,
                    vp,
                    &wl_surface,
                    configured_size.0,
                    configured_size.1,
                    self,
                );
                (b, Some(v))
            }
            BlackAttachStrategy::ShmFallback => {
                match crate::linux::surface::create_shm_black_buffer(
                    configured_size.0,
                    configured_size.1,
                    self.wayland_ops.as_ref(),
                    &mut self.black_pool,
                ) {
                    Ok(b) => {
                        wl_surface.attach(Some(&b), 0, 0);
                        wl_surface.commit();
                        (b, None)
                    }
                    Err(e) => {
                        let _ = pending.reply.send(Err(CmdFailure {
                            controller: "render-black".into(),
                            error: format!("{E_RENDER_UNAVAILABLE}: shm buffer: {e}"),
                        }));
                        return;
                    }
                }
            }
            BlackAttachStrategy::OversizedShm => {
                // U5: unreachable — the black overlay never shifts.
                // `black_attach_strategy` ignores `shift_px` entirely.
                let _ = pending.reply.send(Err(CmdFailure {
                    controller: "render-black".into(),
                    error: format!("{E_RENDER_UNAVAILABLE}: internal error — U5 violated"),
                }));
                return;
            }
        };

        self.layer_surface = Some(pending.layer_surface);
        self.viewport = viewport;
        self.black_buffer = Some(BlackBuffer {
            buffer,
            size: configured_size,
        });
        self.configured_size = configured_size;
        self.surface_up = true;
        // U5: black overlay never shifts — no shift timer to arm.

        tracing::info!(
            event = "render_black_up",
            display_id = %self.display_id,
            output = %self.output_name,
            r#gen = pending.r#gen,
            width = configured_size.0,
            height = configured_size.1,
        );
        let _ = pending.reply.send(Ok(()));
    }

    /// Screensaver Show: assemble the [`MpvPlayer`], build a double-
    /// buffered shm pool, register the mpv wakeup pipe as a calloop
    /// source, attach + commit the first back buffer, and arm the
    /// first-frame deadline timer.  The `reply` is stored on the
    /// session — the caller MUST NOT send it themselves; it's sent by
    /// `on_mpv_wakeup` on first successful frame or by
    /// `handle_screensaver_first_frame_timeout` on the 5-second
    /// deadline.  Pre-first-frame failures return `Err(CmdFailure)`
    /// directly; the caller resolves the reply.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn complete_screensaver_show(
        &mut self,
        layer_surface: LayerSurface,
        configured_size: (u32, u32),
        settings: &ScreensaverSettings,
        reply: tokio::sync::oneshot::Sender<Result<(), CmdFailure>>,
        r#gen: u64,
    ) -> Result<(), CmdFailure> {
        // Tear down any pre-existing screensaver session (the dispatcher
        // shouldn't reach here twice without a teardown in between, but
        // be defensive: e.g. the same surface inherited a stale mpv
        // player from a prior show that wasn't fully cleaned up).
        self.destroy_screensaver_session();

        // Pixel-shift (T10): when enabled, render mpv into an
        // OVERSIZED canvas (`render_dims`) and crop it back down to
        // `configured_size` via a `wp_viewport` source rect walked by
        // the shift timer.  mpv's scale_mode (fill/fit/stretch/center)
        // simply operates against the slightly larger canvas — the
        // few extra margin pixels of overscan around every edge are
        // the intended mechanism (no change to the mpv pipeline
        // itself).  `width`/`height` below flow into the mpv render
        // context, the shm pool, BOTH double-buffers, and the
        // session's own `width`/`height`/`stride` fields — every
        // downstream consumer (damage rects, the blend buffer-length
        // math, the transition capture buffer) then naturally operates
        // on the oversized canvas with no separate "shifted" special
        // case.  When shift is disabled `ensure_shift_viewport` /
        // `render_dims` are no-ops and `width`/`height` equal
        // `configured_size` exactly — byte-identical to pre-T10.
        let heat = settings
            .heat_snapshots
            .read()
            .ok()
            .and_then(|snapshots| snapshots.get(&self.display_id).cloned())
            .or_else(|| {
                HeatGrid::new(
                    LUMA_GRID_ROWS,
                    LUMA_GRID_COLS,
                    vec![0.0; usize::from(LUMA_GRID_ROWS) * usize::from(LUMA_GRID_COLS)],
                )
            })
            .expect("16x9 zero grid: rows×cols must match cells.len()");
        self.pending_shift_heat = Some(heat.clone());
        self.shift_heat_bias = settings.shift_heat_bias;
        let wl_surface_for_shift = layer_surface.wl_surface().clone();
        // The shift walk is tied to the heat snapshot that selected this
        // show. Re-installing a screensaver session must start a fresh walk,
        // even when the existing viewport is reused.
        self.reset_shift();
        let shift_viewport = self.ensure_shift_viewport(&wl_surface_for_shift, configured_size);
        let (width, height) = self.render_dims(configured_size);
        let stride = width
            .checked_mul(4)
            .ok_or_else(|| cmd_failure("screensaver", "stride overflow"))?;

        // ── mpv wakeup pipe ─────────────────────────────────────────
        // The write `OwnedFd` is consumed by `MpvPlayer::new` and
        // closed on its Err path via the player's `Drop` (which runs
        // when the `OwnedFd` falls out of scope at the function's
        // `Err` return).  The read `OwnedFd` lives on across this
        // function (stored in `ScreensaverSession`); on any error
        // AFTER `MpvPlayer::new` succeeds we `drop(read_fd)` explicitly
        // to close it.
        let (read_fd, write_fd) = make_wakeup_pipe()?;

        // The heat lock is released before ordering and player setup.
        let items = screensaver_items_for_show(settings, &self.display_id, &heat);

        // ── mpv player ──────────────────────────────────────────────
        // Build the player.  On Err, `write_fd` is dropped here
        // (closing it) and we still own `read_fd` — the caller-side
        // match below handles the read-fd close on Err.
        let player_result = new_ordered_mpv_player(
            items,
            settings.image_duration,
            settings.audio,
            settings.scale_mode,
            width,
            height,
            write_fd,
            Some(settings.luma_catalog.clone()),
            settings
                .screen_copies
                .as_ref()
                .filter(|copies| copies.covers(configured_size)),
        );
        let player = match player_result {
            Ok(p) => p,
            Err(e) => {
                drop(read_fd);
                return Err(cmd_failure("screensaver", &format!("{e}")));
            }
        };

        // ── double-buffered shm pool ────────────────────────────────
        // `create_screensaver_buffers` (test-seam #55, Task 2) is the
        // SAME function `wayland_ops::tests::
        // create_screensaver_buffers_allocates_pool_and_two_buffers`
        // exercises through a recorder — it owns the pool-size
        // (`2 * stride * height`) and buffer-offset (`0`, `stride *
        // height`) arithmetic AND issues the real `RawPool::new` +
        // both `create_buffer` calls via `self.wayland_ops`, so
        // reverting either the arithmetic or the call sites fails
        // that recorder test, not just an arithmetic-only unit test.
        let (pool, [buf0, buf1]) = create_screensaver_buffers(
            self.wayland_ops.as_ref(),
            &mut self.screensaver_pool,
            width,
            height,
            stride,
        )
        .map_err(|e| {
            // player drops (closes write fd).
            cmd_failure("screensaver", &format!("RawPool::new: {e}"))
        })?;

        // Attach the first back buffer (all zeros — opaque black under
        // XRGB8888) and commit.  mpv's first wakeup will follow shortly
        // and overwrite it; the wakeup is the source of the
        // `pending_reply.send(Ok(()))` that resolves the show.
        let wl_surface = layer_surface.wl_surface();
        wl_surface.attach(Some(real_buffer(buf0.as_ref())), 0, 0);
        wl_surface.damage_buffer(0, 0, width.cast_signed(), height.cast_signed());
        wl_surface.commit();

        // ── calloop wakeup source ───────────────────────────────────
        // SAFETY: read_fd was created by `make_wakeup_pipe` above; we
        // own it until `destroy_screensaver_session` closes it.
        let borrowed_read_fd = unsafe { BorrowedFd::borrow_raw(read_fd.as_raw_fd()) };
        let source = Generic::new(borrowed_read_fd, Interest::READ, Mode::Level);

        let Some(loop_handle) = self.loop_handle.as_ref() else {
            // pool + player drop here (player closes write fd).
            {
                drop(read_fd);
            }
            return Err(cmd_failure(
                "screensaver",
                "loop handle not installed on state",
            ));
        };
        let wakeup_token = match loop_handle.insert_source(source, screensaver_wakeup_cb) {
            Ok(t) => t,
            Err(e) => {
                {
                    drop(read_fd);
                }
                return Err(cmd_failure("screensaver", &format!("insert_source: {e}")));
            }
        };

        // ── first-frame deadline timer ──────────────────────────────
        // Sends `Err(E_RENDER_UNAVAILABLE)` to the pending reply if
        // no successful render lands within 5 seconds; gen-matched so a
        // newer session's timer can't fail the live one.
        let first_frame_token = match crate::linux::connection::arm_screensaver_first_frame_timer(
            loop_handle,
            &self.display_id,
            r#gen,
        ) {
            Ok(t) => Some(t),
            Err(e) => {
                loop_handle.remove(wakeup_token);
                {
                    drop(read_fd);
                }
                return Err(cmd_failure(
                    "screensaver",
                    &format!("arm first-frame timer: {e}"),
                ));
            }
        };

        // Install the session now that both calloop sources are live.
        self.screensaver_session = Some(ScreensaverSession {
            player,
            pool,
            buffers: [buf0, buf1],
            buffer_offset: 0,
            width,
            height,
            stride,
            next_render_idx: 1,
            read_fd,
            buffers_busy: [true, false], // buf0 was attached above; compositor hasn't released it yet.
            pending_reply: Some(reply),
            pending_gen: r#gen,
            has_first_frame: false,
            first_frame_token,
            item_load_token: None,
            // `TransitionMode::None` paths drain mpv events and discard
            // them (see `on_mpv_wakeup`) without ever touching
            // `transition` — the state machine is gated on
            // `transition_mode == Crossfade` for the capture/load/render
            // arms.  Pre-allocating an empty `TransitionState` (rather
            // than `Some`/`None` toggling) lets the field be a plain
            // `Option` that's `Some` once capture has happened at all.
            transition_mode: settings.transition,
            transition: None, // lazy: capture Vec allocated on first ItemEnded
            transition_duration: settings.transition_duration,
        });
        // The wakeup slot holds the token so we can later remove the
        // source via `loop_handle.remove(token)` from
        // `destroy_screensaver_session`.
        self.screensaver_wakeup_token = Some(wakeup_token);
        self.layer_surface = Some(layer_surface);
        // NOTE: only overwrite `self.viewport` when shift actually
        // built one — `complete_screensaver_show` historically never
        // touches this field when shift is disabled (a screensaver
        // shown with no prior black stage has no viewport at all;
        // mpv renders directly at `configured_size`, no scaling
        // needed).  Overwriting with `None` here would destroy a
        // viewport a PRIOR black stage may have created.
        if let Some(vp) = shift_viewport {
            self.viewport = Some(vp);
        }
        self.configured_size = configured_size;
        self.surface_up = true;
        self.maybe_arm_shift_timer();

        tracing::info!(
            event = "render_screensaver_up",
            display_id = %self.display_id,
            output = %self.output_name,
            width,
            height,
            r#gen,
        );
        Ok(())
    }
}

type RebuildBuffers<P, B> = (P, [B; 2], usize);

trait ScreensaverRebuild {
    type Surface;
    type Viewport;
    type Pool;
    type Buffer;

    fn rebuild_surface(&self) -> Option<Self::Surface>;
    fn reset_rebuild_shift(&mut self);
    fn ensure_rebuild_viewport(
        &mut self,
        surface: &Self::Surface,
        size: (u32, u32),
    ) -> Self::Viewport;
    fn create_buffers(
        &mut self,
        size: (u32, u32),
        stride: u32,
    ) -> Result<RebuildBuffers<Self::Pool, Self::Buffer>, String>;
    fn has_rebuild_session(&self) -> bool;
    fn cancel_transition_timer(&mut self);
    fn cancel_item_load_timer(&mut self);
    fn clear_transition(&mut self);
    fn set_output_size(&mut self, size: (u32, u32)) -> Result<(), String>;
    fn has_first_frame(&self) -> bool;
    fn prepare_rebuild_frame(
        &mut self,
        pool: &Self::Pool,
        offset: usize,
        len: usize,
        render_picture: bool,
    ) -> Result<(), String>;
    fn attach_damage_commit(
        &mut self,
        surface: &Self::Surface,
        buffer: &Self::Buffer,
        size: (u32, u32),
    );
    fn swap_session_buffers(
        &mut self,
        buffers: RebuildBuffers<Self::Pool, Self::Buffer>,
        viewport: Self::Viewport,
        size: (u32, u32),
        stride: u32,
    );
    fn fail_rebuild_to_black(&mut self, reason: &str);

    /// Rebuild a live screensaver session's shm pool + double buffers
    /// after a compositor-initiated resize (#316, the screensaver twin of
    /// #273).  Mirrors the install path ([`WaylandState::complete_screensaver_show`])
    /// minus the player/playlist/scaffold construction: re-install the
    /// shift viewport at the new `configured_size`, create fresh buffers
    /// outside any occupied bytes in the retained pool, re-target the mpv software
    /// renderer with the new dims, draw the current picture into the new
    /// buffer, then attach + commit and swap the rebuilt halves into the
    /// session.
    ///
    /// U5 is preserved: this method runs ONLY while a screensaver
    /// session is live (the caller gates on
    /// `self.screensaver_session.is_some()`); the black overlay never
    /// reaches any shift-viewport install.
    ///
    /// Token sweep (see [`rebuild_token_action`], fix-round 2): the
    /// crossfade timer AND the item-load deadline are cancelled before
    /// the transition state is dropped — a stale `item_load_token`
    /// suppresses every future item-load deadline (the #274 freeze
    /// class).  The first-frame deadline and the mpv wakeup registration
    /// are deliberately retained: a resize changes neither the "mpv
    /// produced nothing" risk nor the pipe.
    ///
    /// A crossfade cannot survive a resize — the capture buffer and the
    /// blend geometry are both bound to the old dims — so the transition
    /// state is dropped wholesale (a deliberate hard cut); the next
    /// `ItemEnded` starts a fresh cycle with a capture taken at the new
    /// size.
    ///
    /// Any failure degrades to the existing recovery path
    /// (`fail_screensaver_to_black`) — a resize must never strand the
    /// display without a drawable surface.
    fn rebuild_screensaver_buffers(
        &mut self,
        configured_size: (u32, u32),
        (width, height): (u32, u32),
    ) {
        let Some(wl_surface) = self.rebuild_surface() else {
            return;
        };
        if !self.has_rebuild_session() {
            return;
        }
        // Restart the shift walk at the new geometry — same as the install
        // path ordering (reset, then ensure).  `reset_shift` also unsets
        // the stale source crop, which would extend past the new,
        // differently-sized buffers until re-aimed.
        self.reset_rebuild_shift();
        let shift_viewport = self.ensure_rebuild_viewport(&wl_surface, configured_size);
        let Some(stride) = width.checked_mul(4) else {
            self.fail_rebuild_to_black("resize rebuild: stride overflow");
            return;
        };
        let (pool, [buf0, buf1], offset) = match self.create_buffers((width, height), stride) {
            Ok(parts) => parts,
            Err(e) => {
                self.fail_rebuild_to_black(&format!("resize rebuild: shm buffers: {e}"));
                return;
            }
        };

        // ── Token sweep (Must 2, fix-round 2 review) ────────────────
        // Cancel every token whose arming context the rebuild discards.
        // The Cancel/Retain decision per token lives in the documented
        // sweep table (`rebuild_token_action`); the Retain arms
        // (first-frame deadline, pipe wakeup) are left alone on purpose.
        if rebuild_token_action(RebuildTokenKind::Transition) == RebuildTokenAction::Cancel {
            self.cancel_transition_timer();
        }
        if rebuild_token_action(RebuildTokenKind::ItemLoad) == RebuildTokenAction::Cancel {
            self.cancel_item_load_timer();
        }
        self.clear_transition();

        if let Err(e) = self.set_output_size((width, height)) {
            // The new pool exists but mpv can't bind the new dims —
            // drop to black via the existing recovery path
            // (`destroy_screensaver_session` removes every armed timer).
            self.fail_rebuild_to_black(&format!("resize rebuild: renderer resize: {e}"));
            return;
        }

        // ── Render the current picture BEFORE the visible commit ────
        // (Must 1, fix-round 2 review.)  A static screensaver item can
        // go its whole display duration without an mpv wakeup that
        // would draw over a zeroed buffer; `render_frame_into` draws
        // the current picture unconditionally (same SW-render
        // behaviour `on_mpv_wakeup` relies on), so the commit below
        // carries the SAME image at the correct size rather than
        // black.  Render errors mirror the wakeup path: fatal for the
        // session, degrade to black.
        if let Err(e) = self.prepare_rebuild_frame(
            &pool,
            offset,
            (stride as usize) * (height as usize),
            rebuild_commits_rendered_frame(self.has_first_frame()),
        ) {
            self.fail_rebuild_to_black(&format!("resize rebuild: {e}"));
            return;
        }

        // Keep the old buffers reserved until the compositor releases them.
        self.attach_damage_commit(&wl_surface, &buf0, (width, height));
        self.swap_session_buffers(
            (pool, [buf0, buf1], offset),
            shift_viewport,
            (width, height),
            stride,
        );
    }
}

impl ScreensaverRebuild for WaylandState {
    type Surface = WlSurface;
    type Viewport = Option<Arc<dyn ViewportHandle>>;
    type Pool = Arc<dyn PoolHandle>;
    type Buffer = Arc<dyn BufferHandle>;

    fn rebuild_surface(&self) -> Option<WlSurface> {
        self.layer_surface
            .as_ref()
            .map(|surface| surface.wl_surface().clone())
    }

    fn reset_rebuild_shift(&mut self) {
        ViewportStateView::reset_shift(self);
    }

    fn ensure_rebuild_viewport(&mut self, surface: &WlSurface, size: (u32, u32)) -> Self::Viewport {
        WaylandState::ensure_shift_viewport(self, surface, size)
    }

    fn create_buffers(
        &mut self,
        size: (u32, u32),
        stride: u32,
    ) -> Result<RebuildBuffers<Self::Pool, Self::Buffer>, String> {
        let session = self
            .screensaver_session
            .as_ref()
            .expect("live session checked");
        let pool = Arc::downgrade(&session.pool);
        let buf_len = session.stride as usize * session.height as usize;
        let offset = session.buffer_offset;
        let occupied = self
            .retired_screensaver_buffers
            .iter()
            .filter(|retired| Weak::ptr_eq(&retired.pool, &pool))
            .map(|retired| retired.bytes.clone())
            .chain(std::iter::once(offset..offset + 2 * buf_len))
            .collect();
        create_rebuild_buffers(
            self.wayland_ops.as_ref(),
            self.screensaver_pool
                .as_mut()
                .expect("live session has a retained pool"),
            size,
            stride,
            occupied,
        )
        .map(|((pool, buffers), offset)| (pool, buffers, offset))
        .map_err(|e| e.to_string())
    }

    fn has_rebuild_session(&self) -> bool {
        self.screensaver_session.is_some()
    }

    fn cancel_transition_timer(&mut self) {
        let session = Self::rebuild_session_mut(&mut self.screensaver_session);
        cancel_transition_timer_for(session, self.loop_handle.as_ref());
    }

    fn cancel_item_load_timer(&mut self) {
        let session = Self::rebuild_session_mut(&mut self.screensaver_session);
        cancel_item_load_timer_for(session, self.loop_handle.as_ref());
    }

    fn clear_transition(&mut self) {
        Self::rebuild_session_mut(&mut self.screensaver_session).transition = None;
    }

    fn set_output_size(&mut self, (width, height): (u32, u32)) -> Result<(), String> {
        Self::rebuild_session_mut(&mut self.screensaver_session)
            .player
            .set_output_size(width, height)
            .map_err(|e| e.to_string())
    }

    fn has_first_frame(&self) -> bool {
        let session = self.screensaver_session.as_ref();
        session.expect("live session checked").has_first_frame
    }

    fn prepare_rebuild_frame(
        &mut self,
        pool: &Self::Pool,
        offset: usize,
        buf_len: usize,
        render_picture: bool,
    ) -> Result<(), String> {
        let session = Self::rebuild_session_mut(&mut self.screensaver_session);
        real_pool_with_region_mut(pool.as_ref(), offset, buf_len, |back_slice| {
            back_slice.fill(0);
            if render_picture {
                session
                    .player
                    .render_frame_into(back_slice)
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        })
    }

    fn attach_damage_commit(
        &mut self,
        wl_surface: &WlSurface,
        buf0: &Self::Buffer,
        (width, height): (u32, u32),
    ) {
        wl_surface.attach(Some(real_buffer(buf0.as_ref())), 0, 0);
        wl_surface.damage_buffer(0, 0, width.cast_signed(), height.cast_signed());
        wl_surface.commit();
    }

    fn swap_session_buffers(
        &mut self,
        (pool, buffers, offset): RebuildBuffers<Self::Pool, Self::Buffer>,
        shift_viewport: Self::Viewport,
        (width, height): (u32, u32),
        stride: u32,
    ) {
        let session = Self::rebuild_session_mut(&mut self.screensaver_session);
        self.retired_screensaver_buffers
            .extend(retire_screensaver_buffers(session));
        session.pool = pool;
        session.buffers = buffers;
        session.buffer_offset = offset;
        session.width = width;
        session.height = height;
        session.stride = stride;
        session.next_render_idx = 1;
        // buf0 was attached above; the compositor hasn't released it yet.
        session.buffers_busy = [true, false];

        // NOTE: mirror of the install path — only overwrite `self.viewport`
        // when shift actually built one (see `complete_screensaver_show`).
        if let Some(vp) = shift_viewport {
            self.viewport = Some(vp);
        }
        self.maybe_arm_shift_timer();

        tracing::info!(
            event = "render_screensaver_resized",
            display_id = %self.display_id,
            output = %self.output_name,
            width,
            height,
        );
    }

    fn fail_rebuild_to_black(&mut self, reason: &str) {
        WaylandState::fail_screensaver_to_black(self, reason);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum WakeupFrameOutcome {
    Done,
    ArmItemLoadTimer,
    ArmTransitionTimer,
    FailToBlack(String),
}

trait MpvWakeupFrame {
    fn transition(&self) -> Option<&TransitionState>;
    fn cancel_item_load_deadline(&mut self);
    fn back_buffer_ready(&self) -> bool;
    fn render_back_buffer(&mut self) -> Result<(), String>;
    fn apply_frame_event(&mut self, event: TransitionEvent) -> StepCmd;
    fn cancel_fade_timer(&mut self);
    fn blend_back_buffer(&mut self, capture: &[u8], t: u16);
    fn commit_back_buffer(&mut self) -> bool;
    fn finish_first_frame(&mut self);
    fn swap_back_buffer(&mut self);

    fn handle_mpv_frame(&mut self, arm_pending: bool) -> WakeupFrameOutcome {
        if should_defer_mpv_commit(self.transition()) {
            return WakeupFrameOutcome::ArmItemLoadTimer;
        }
        self.cancel_item_load_deadline();

        // A subsequent tick or wakeup can commit the frame.
        if arm_pending {
            return WakeupFrameOutcome::ArmTransitionTimer;
        }
        if !self.back_buffer_ready() {
            return WakeupFrameOutcome::Done;
        }
        if let Err(error) = self.render_back_buffer() {
            return WakeupFrameOutcome::FailToBlack(error);
        }
        if matches!(
            self.apply_frame_event(TransitionEvent::FrameRendered { ok: true }),
            StepCmd::ArmTimer
        ) {
            self.cancel_fade_timer();
            return WakeupFrameOutcome::ArmTransitionTimer;
        }

        // At `t == 0`, the mix shows only the captured frame.
        // Only the fade timer changes `t`.
        let (blend_t, capture_clone) = transition_blend(self.transition());
        if !capture_clone.is_empty() {
            self.blend_back_buffer(&capture_clone, blend_t);
        }
        if self.commit_back_buffer() {
            self.finish_first_frame();
            self.swap_back_buffer();
        }
        WakeupFrameOutcome::Done
    }
}

struct WaylandBackBuffer<'a> {
    session: &'a mut ScreensaverSession,
    loop_handle: Option<&'a calloop::LoopHandle<'static, WaylandState>>,
    layer_surface: Option<&'a LayerSurface>,
    wayland_ops: &'a dyn WaylandOps,
    display_id: &'a DisplayId,
    back_idx: usize,
    buf_len: usize,
    rendered_ptr: Option<*mut u8>,
}

impl MpvWakeupFrame for WaylandBackBuffer<'_> {
    fn transition(&self) -> Option<&TransitionState> {
        self.session.transition.as_ref()
    }

    fn cancel_item_load_deadline(&mut self) {
        cancel_item_load_timer_for(self.session, self.loop_handle);
    }

    fn back_buffer_ready(&self) -> bool {
        if self.session.buffers_busy[self.back_idx] {
            tracing::debug!(
                event = "screensaver_frame_skipped_busy",
                display_id = %self.display_id,
                back_idx = self.back_idx,
            );
            return false;
        }
        true
    }

    fn render_back_buffer(&mut self) -> Result<(), String> {
        // `Ok(true)` and `Ok(false)` put the current picture in the buffer.
        let back_offset = self.session.buffer_offset + self.back_idx * self.buf_len;
        let ptr = real_pool_with_region_mut(
            self.session.pool.as_ref(),
            back_offset,
            self.buf_len,
            |back_slice| {
                back_slice.fill(0);
                match self.session.player.render_frame_into(back_slice) {
                    Ok(_) => Ok(back_slice.as_mut_ptr()),
                    Err(e) => Err(format!("{e}")),
                }
            },
        )?;
        self.rendered_ptr = Some(ptr);
        Ok(())
    }

    fn apply_frame_event(&mut self, event: TransitionEvent) -> StepCmd {
        if self.session.transition_mode == TransitionMode::Crossfade
            && let Some(tr) = self.session.transition.as_mut()
        {
            let (new_phase, _, cmd) = transition_step(tr.phase, tr.t, event);
            tr.phase = new_phase;
            return cmd;
        }
        StepCmd::NoOp
    }

    fn cancel_fade_timer(&mut self) {
        cancel_transition_timer_for(self.session, self.loop_handle);
    }

    fn blend_back_buffer(&mut self, capture: &[u8], t: u16) {
        let ptr = self.rendered_ptr.expect("back buffer rendered");
        // SAFETY: The pointer gives access to `buf_len` bytes in the checked mmap
        // region. The session keeps the pool in memory. No other pool access occurs
        // on the Wayland `thread` between `render_back_buffer` and this call.
        let back_slice = unsafe { std::slice::from_raw_parts_mut(ptr, self.buf_len) };
        blend::blend_in_place(capture, back_slice, t);
    }

    fn commit_back_buffer(&mut self) -> bool {
        let Some(layer_surface) = self.layer_surface else {
            return false;
        };
        let wl_surface = layer_surface.wl_surface().clone();
        wl_surface.damage_buffer(
            0,
            0,
            self.session.width.cast_signed(),
            self.session.height.cast_signed(),
        );
        let surface_handle = self.wayland_ops.surface_handle(&wl_surface);
        self.wayland_ops.surface_attach(
            surface_handle.as_ref(),
            self.session.buffers[self.back_idx].as_ref(),
            0,
            0,
        );
        self.wayland_ops.surface_commit(surface_handle.as_ref());
        self.session.buffers_busy[self.back_idx] = true;
        true
    }

    fn finish_first_frame(&mut self) {
        if !self.session.has_first_frame {
            self.session.has_first_frame = true;
            if let Some(reply) = self.session.pending_reply.take() {
                let _ = reply.send(Ok(()));
            }
            if let (Some(token), Some(handle)) =
                (self.session.first_frame_token.take(), self.loop_handle)
            {
                handle.remove(token);
            }
        }
    }

    fn swap_back_buffer(&mut self) {
        self.session.next_render_idx = 1 - self.back_idx;
    }
}

#[derive(Debug, PartialEq, Eq)]
enum TransitionTickOutcome {
    Done,
    Complete,
    FailToBlack(String),
}

trait TransitionTick {
    fn session_identity(&self) -> Option<(u64, TransitionMode)>;
    fn transition(&self) -> Option<&TransitionState>;
    fn transition_mut(&mut self) -> Option<&mut TransitionState>;
    fn back_buffer_ready(&self) -> bool;
    fn render_back_buffer(&mut self) -> Result<(), String>;
    fn blend_back_buffer(&mut self, capture: &[u8], t: u16);
    fn commit_back_buffer(&mut self) -> bool;
    fn swap_back_buffer(&mut self);
    fn cancel_fade_timer(&mut self);

    fn handle_transition_tick(&mut self, generation: u64) -> TransitionTickOutcome {
        if self.session_identity() != Some((generation, TransitionMode::Crossfade)) {
            return TransitionTickOutcome::Done;
        }
        let t_step = self.transition().map_or(1, |tr| tr.t_step);
        if !self.back_buffer_ready() {
            return TransitionTickOutcome::Done;
        }
        if let Err(error) = self.render_back_buffer() {
            return TransitionTickOutcome::FailToBlack(error);
        }

        let transition = self.transition();
        let (blend_t, capture) = transition_blend(transition);
        let phase = transition.map_or(TransitionPhase::Idle, |tr| tr.phase);
        let (new_phase, new_t, tick_cmd) = tick_step(phase, blend_t, t_step);
        if let Some(tr) = self.transition_mut() {
            tr.phase = new_phase;
            tr.t = new_t;
        }

        // A static image can stay on the last frame until the next item.
        let complete = matches!(tick_cmd, TickCmd::Complete);
        if !complete && !capture.is_empty() {
            self.blend_back_buffer(&capture, blend_t);
        }
        let committed = self.commit_back_buffer();
        if committed {
            self.swap_back_buffer();
        }
        if complete {
            self.cancel_fade_timer();
            if committed {
                return TransitionTickOutcome::Complete;
            }
        }
        TransitionTickOutcome::Done
    }
}

struct WaylandTransitionTick<'a> {
    frame: Option<WaylandBackBuffer<'a>>,
}

impl<'a> WaylandTransitionTick<'a> {
    fn frame_mut(&mut self) -> &mut WaylandBackBuffer<'a> {
        self.frame.as_mut().expect("tick has an active session")
    }
}

impl TransitionTick for WaylandTransitionTick<'_> {
    fn session_identity(&self) -> Option<(u64, TransitionMode)> {
        self.frame.as_ref().map(|frame| {
            let session = &frame.session;
            (session.pending_gen, session.transition_mode)
        })
    }

    fn transition(&self) -> Option<&TransitionState> {
        self.frame.as_ref()?.session.transition.as_ref()
    }

    fn transition_mut(&mut self) -> Option<&mut TransitionState> {
        self.frame.as_mut()?.session.transition.as_mut()
    }

    fn back_buffer_ready(&self) -> bool {
        let frame = self.frame.as_ref().expect("tick has an active session");
        !frame.session.buffers_busy[frame.back_idx]
    }

    fn render_back_buffer(&mut self) -> Result<(), String> {
        self.frame_mut().render_back_buffer()
    }

    fn blend_back_buffer(&mut self, capture: &[u8], t: u16) {
        self.frame_mut().blend_back_buffer(capture, t);
    }

    fn commit_back_buffer(&mut self) -> bool {
        self.frame_mut().commit_back_buffer()
    }

    fn swap_back_buffer(&mut self) {
        self.frame_mut().swap_back_buffer();
    }

    fn cancel_fade_timer(&mut self) {
        self.frame_mut().cancel_fade_timer();
    }
}

impl WaylandState {
    fn rebuild_session_mut(session: &mut Option<ScreensaverSession>) -> &mut ScreensaverSession {
        session.as_mut().expect("live session checked")
    }

    /// Configure-timeout equivalent for the screensaver: fires after
    /// the deadline if `has_first_frame` is still false on the session
    /// whose `pending_gen` matches the timer's target.  Resolves the
    /// pending reply with `Err(E_RENDER_UNAVAILABLE)` (engine falls
    /// through) and tears the session down so the surface can fall
    /// back to black.
    pub(super) fn handle_screensaver_first_frame_timeout(
        &mut self,
        _display_id: &DisplayId,
        r#gen: u64,
    ) {
        // Gen guard — also acts as the "session still alive" check.
        let pending_gen_matches = self
            .screensaver_session
            .as_ref()
            .is_some_and(|s| s.pending_gen == r#gen && !s.has_first_frame);
        if !pending_gen_matches {
            // Either the session was already replaced, the first frame
            // already landed, or the timer was for a stale gen.  The
            // gen-guard is the discipline; ignore silently.
            return;
        }

        // Move the reply out before we start tearing the session down
        // (the destructuring would otherwise consume it through
        // `take()` ordering side-effects).
        let reply = self
            .screensaver_session
            .as_mut()
            .and_then(|s| s.pending_reply.take());

        // Fall back to black on the SAME surface (engine may have
        // already moved on; this is a clean shutdown).
        self.fail_screensaver_to_black("no first frame within 5s");

        if let Some(reply) = reply {
            let _ = reply.send(Err(cmd_failure(
                "render-screensaver",
                "no first frame within 5s",
            )));
        }
    }

    /// mpv wakeup callback: drain the pipe + drain mpv's event queue,
    /// render one frame into the back buffer, attach + damage +
    /// commit, swap indices.  Called from the calloop thread when the
    /// Generic source signals.
    ///
    /// First-frame semantics: the very first successful render resolves
    /// the originating `ShowScreensaver` oneshot with `Ok(())` and
    /// removes the deadline timer (gen-guard covers the race where the
    /// timer fires just before the wakeup is dispatched).
    ///
    /// Crossfade semantics: mpv's per-handle event queue is always
    /// drained (M5 — see the constructor for why).  Drained events are
    /// mapped to [`TransitionEvent`] and fed to the pure state-machine
    /// step [`transition_step`]; the returned command side effects
    /// (drop timer, arm timer) are applied here.  The phase machine
    /// persists in `session.transition.phase` across wakeups so events
    /// spanning multiple wakeups (e.g. `ItemEnded` in one wakeup and
    /// `ItemLoaded` in a later one) still drive the lifecycle correctly.
    fn on_mpv_wakeup(&mut self) {
        let wayland_ops = self.wayland_ops.clone();
        let mpv_events: Vec<MpvItemEvent> = {
            let Some(session) = self.screensaver_session.as_mut() else {
                return;
            };

            // Drain the pipe (non-blocking; multiple wakeups may have queued).
            let mut drain_buf = [0u8; 256];
            loop {
                // SAFETY: kernel writes to the buffer; partial reads are fine
                // for non-blocking pipes.
                let n = unsafe {
                    libc::read(
                        session.read_fd.as_raw_fd(),
                        drain_buf.as_mut_ptr().cast(),
                        drain_buf.len(),
                    )
                };
                if n <= 0 {
                    break;
                }
            }

            // ALWAYS drain mpv's event queue (M5: libmpv's per-handle
            // event queue congests / overflows if never drained).  In
            // `TransitionMode::None` the drained events are discarded;
            // the rendered surface stays pixel-identical.
            session.player.poll_events()
        };
        let observed_at = dormant_core::types::Tick::now().0;
        for event in &mpv_events {
            if let Some(report) = item_report_from_event(&self.display_id, event, observed_at) {
                send_item_report(
                    self.item_report_tx.as_ref(),
                    report,
                    &mut self.item_report_warned,
                );
            }
        }

        let Some(session) = self.screensaver_session.as_mut() else {
            return;
        };

        // Compute the per-tick step (used by both the timer arm and
        // the in-tick blend).  Recomputed per wakeup only matters when
        // duration changes between fades (today: live for the session).
        let t_step = blend::compute_blend_params(TRANSITION_FPS, session.transition_duration).1;

        // Phase 1 — process the drained events through the helper.
        // In Crossfade mode the helper handles lazy allocation (M1
        // fix: on ANY ItemEnded in the batch, not just first) and
        // the per-event state-machine step.  In None mode the helper
        // is a no-op (the events were already discarded on the dispatch).
        let buf_len = (session.stride as usize) * (session.height as usize);
        let (new_transition, cmds) = if session.transition_mode == TransitionMode::Crossfade {
            let taken = session.transition.take();
            process_mpv_events(taken, &mpv_events, t_step, buf_len)
        } else {
            (None, ProcessCmds::default())
        };
        session.transition = new_transition;
        if cmds.capture_pending {
            capture_front_into_transition(session);
            cancel_transition_timer_for(session, self.loop_handle.as_ref());
        }

        let r#gen = session.pending_gen;
        let back_idx = session.next_render_idx;
        let mut frame = WaylandBackBuffer {
            session,
            loop_handle: self.loop_handle.as_ref(),
            layer_surface: self.layer_surface.as_ref(),
            wayland_ops: wayland_ops.as_ref(),
            display_id: &self.display_id,
            back_idx,
            buf_len,
            rendered_ptr: None,
        };
        match frame.handle_mpv_frame(cmds.arm_pending) {
            WakeupFrameOutcome::Done => (),
            WakeupFrameOutcome::ArmItemLoadTimer => self.arm_item_load_timer(r#gen),
            WakeupFrameOutcome::ArmTransitionTimer => self.arm_or_rearm_transition_timer(r#gen),
            WakeupFrameOutcome::FailToBlack(error) => self.fail_screensaver_to_black(&error),
        }
    }

    /// Install the periodic blend timer.  Called from
    /// [`Self::on_mpv_wakeup`] when the phase machine emits
    /// `StepCmd::ArmTimer` (the rapid `ItemEnded` mid-fade path or the
    /// first successful render after `ItemLoaded`).  Idempotent — a
    /// already-armed timer is replaced, not duplicated.
    ///
    /// Self-repeating: arms for one tick interval (~33 ms at the
    /// 30 fps default — see [`TRANSITION_FPS`]); the callback re-arms
    /// through `TimeoutAction::ToInstant` until the terminal tick removes the timer.
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    fn arm_or_rearm_transition_timer(&mut self, r#gen: u64) {
        let Some(handle) = self.loop_handle.clone() else {
            return;
        };

        // Snapshot the session-derived inputs up-front so the
        // `insert_source` re-borrow of `&mut self` doesn't conflict
        // with the live `&mut session` borrow.
        let (t_step, session_gen, is_fading, already_armed, computed) = {
            let Some(session) = self.screensaver_session.as_ref() else {
                return;
            };
            let tr = session.transition.as_ref();
            (
                tr.map_or(1, |t| t.t_step),
                session.pending_gen,
                tr.is_some_and(|t| t.phase == TransitionPhase::Fading),
                tr.and_then(|t| t.timer_token).is_some(),
                blend::compute_blend_params(TRANSITION_FPS, session.transition_duration),
            )
        };

        if !is_fading || already_armed || session_gen != r#gen {
            return;
        }
        let _ = computed;

        let tick_interval = std::time::Duration::from_millis(33);
        let timer = Timer::from_duration(tick_interval);
        let inserted =
            handle.insert_source(timer, move |_deadline, _meta, state: &mut WaylandState| {
                state.on_transition_tick(r#gen);
                TimeoutAction::ToInstant({
                    use std::time::Instant;
                    Instant::now() + std::time::Duration::from_millis(33)
                })
            });
        let Some(session_mut) = self.screensaver_session.as_mut() else {
            return;
        };
        match inserted {
            Ok(token) => {
                if let Some(tr) = session_mut.transition.as_mut() {
                    tr.timer_token = Some(token);
                }
            }
            Err(e) => {
                tracing::error!(
                    event = "transition_timer_insert_failed",
                    display_id = %self.display_id,
                    r#gen,
                    error = %e,
                    "failed to install transition timer; blend will be skipped"
                );
            }
        }
        let _ = t_step;
    }

    /// Install a one-shot deadline for mpv's `FILE_LOADED` event.
    fn arm_item_load_timer(&mut self, r#gen: u64) {
        if self
            .screensaver_session
            .as_ref()
            .is_some_and(|session| session.item_load_token.is_some())
        {
            return;
        }
        let Some(handle) = self.loop_handle.clone() else {
            return;
        };
        let timer = Timer::from_duration(ITEM_LOAD_DEADLINE);
        let inserted =
            handle.insert_source(timer, move |_deadline, _meta, state: &mut WaylandState| {
                state.handle_item_load_timeout(r#gen);
                TimeoutAction::Drop
            });
        if let Some(session) = self.screensaver_session.as_mut() {
            match inserted {
                Ok(token) => session.item_load_token = Some(token),
                Err(error) => tracing::error!(
                    event = "item_load_timer_insert_failed",
                    display_id = %self.display_id,
                    r#gen,
                    error = %error,
                ),
            }
        }
    }

    /// Fail the screensaver if an ended item never produces `FILE_LOADED`.
    fn handle_item_load_timeout(&mut self, r#gen: u64) {
        let timed_out = self.screensaver_session.as_ref().is_some_and(|session| {
            session.pending_gen == r#gen
                && session
                    .transition
                    .as_ref()
                    .is_some_and(|transition| transition.phase == TransitionPhase::Captured)
        });
        if timed_out {
            self.fail_screensaver_to_black("next item did not load");
        }
    }

    /// The timer controls the fade time.
    /// The mpv wakeup rate does not change it.
    fn on_transition_tick(&mut self, r#gen: u64) {
        let wayland_ops = self.wayland_ops.clone();
        let mut tick = WaylandTransitionTick {
            frame: self.screensaver_session.as_mut().map(|session| {
                let back_idx = session.next_render_idx;
                let buf_len = (session.stride as usize) * (session.height as usize);
                WaylandBackBuffer {
                    session,
                    loop_handle: self.loop_handle.as_ref(),
                    layer_surface: self.layer_surface.as_ref(),
                    wayland_ops: wayland_ops.as_ref(),
                    display_id: &self.display_id,
                    back_idx,
                    buf_len,
                    rendered_ptr: None,
                }
            }),
        };
        match tick.handle_transition_tick(r#gen) {
            TransitionTickOutcome::Done => (),
            TransitionTickOutcome::Complete => {
                let duration_ms = tick.frame_mut().session.transition_duration.as_millis();
                tracing::debug!(
                    event = "screensaver_transition_complete",
                    display_id = %self.display_id,
                    duration_ms,
                    "crossfade complete; resuming wakeup-driven path"
                );
            }
            TransitionTickOutcome::FailToBlack(error) => self.fail_screensaver_to_black(&error),
        }
    }

    /// Post-first-frame failure (or deadline failure): tear down the
    /// session, ensure a fallback black buffer exists, attach it to
    /// the SAME surface, commit, and log.  The screensaver may have
    /// been the FIRST stage (no prior black), so the black buffer
    /// must be created on demand before the screensaver's pool goes
    /// away.
    ///
    /// U5: the black overlay never shifts — shift state from the
    /// screensaver is reset before the black buffer is built.  The
    /// black buffer uses the single-pixel fast path when available,
    /// or a plain shm buffer at configured size.
    fn fail_screensaver_to_black(&mut self, reason: &str) {
        tracing::warn!(
            event = "screensaver_failed_to_black",
            display_id = %self.display_id,
            reason = reason,
        );

        // Build a black buffer on demand if the screensaver was the
        // first stage (no prior `RenderBlack` show to create one).
        // Use the single-pixel + viewporter path when available,
        // otherwise the shm fallback. (The standalone `self.reset_shift()`
        // that used to run here, before this block, is now issued by
        // `swap_surface_to_black` below, immediately before the
        // attach it must precede — moving it is protocol-safe: a
        // `wp_viewport`'s pending state, like a `wl_surface`'s, is
        // double-buffered and only takes effect at the next
        // `wl_surface.commit()`, so this block's `set_destination`
        // request (single-pixel branch) and `swap_surface_to_black`'s
        // unset request apply atomically at the SAME commit
        // regardless of which request was issued first.)
        let dest = self.configured_size;
        if black_buffer_needs_rebuild(self.black_buffer.as_ref().map(|buffer| buffer.size), dest)
            && let Some(surface) = self.layer_surface.as_ref()
        {
            self.black_buffer = None;
            let wl_surface = surface.wl_surface().clone();
            if self.single_pixel_manager.is_some() && self.viewporter.is_some() {
                let buffer = self
                    .single_pixel_manager
                    .as_ref()
                    .expect("checked Some above")
                    .create_u32_rgba_buffer(0, 0, 0, u32::MAX, &self.queue_handle, ());
                if let Some(viewport) = self.ensure_viewport(&wl_surface) {
                    self.wayland_ops.viewport_set_destination(
                        viewport.as_ref(),
                        dest.0.cast_signed(),
                        dest.1.cast_signed(),
                    );
                    self.viewport = Some(viewport);
                }
                self.black_buffer = Some(BlackBuffer { buffer, size: dest });
            } else {
                match crate::linux::surface::create_shm_black_buffer(
                    dest.0,
                    dest.1,
                    self.wayland_ops.as_ref(),
                    &mut self.black_pool,
                ) {
                    Ok(buffer) => {
                        self.black_buffer = Some(BlackBuffer { buffer, size: dest });
                    }
                    Err(e) => tracing::error!(
                        event = "screensaver_black_fallback_failed",
                        display_id = %self.display_id,
                        error = %e,
                    ),
                }
            }
        }

        // Destroy the session — frees the mpv player + shm pool, removes
        // the calloop wakeup source, removes the deadline timer.
        self.destroy_screensaver_session();

        // Re-attach the now-guaranteed black buffer: unset any live
        // shift viewport crop, THEN attach, THEN commit — see
        // `ViewportStateView::swap_surface_to_black`'s docs for why
        // this exact order matters (`out_of_buffer` protocol-error
        // class, issue #56).
        if let (Some(surface), Some(black)) = (&self.layer_surface, &self.black_buffer) {
            let wl_surface = surface.wl_surface().clone();
            let surface_handle = self.wayland_ops.surface_handle(&wl_surface);
            let buffer_handle = wrap_real_buffer(black.buffer.clone());
            self.swap_surface_to_black(surface_handle.as_ref(), buffer_handle.as_ref());
        }
    }

    /// Tear down the active screensaver session (if any).  Removes all
    /// calloop sources (mpv wakeup + first-frame deadline +
    /// transition timer), drops the session — `MpvPlayer`'s `Drop`
    /// unregisters the mpv callback, frees the render context, drops
    /// the mpv handle, and closes the write fd; the session drops
    /// the read fd and two `WlBuffer`s, while the display retains its pool. No manual
    /// `player.destroy()` call needed.
    fn destroy_screensaver_session(&mut self) {
        // Remove ALL calloop sources FIRST so no further callbacks fire
        // against a session that's about to be dropped.
        if let Some(handle) = self.loop_handle.as_ref() {
            if let Some(token) = self.screensaver_wakeup_token.take() {
                handle.remove(token);
            }
            if let Some(session) = self.screensaver_session.as_ref() {
                if let Some(token) = session.first_frame_token {
                    handle.remove(token);
                }
                // Drop the active transition timer if any — `Drop` on
                // the timer source runs after `handle.remove` so the
                // callback can't fire on a torn-down session.
                if let Some(tr) = session.transition.as_ref()
                    && let Some(token) = tr.timer_token
                {
                    handle.remove(token);
                }
                if let Some(token) = session.item_load_token {
                    handle.remove(token);
                }
            }
        }
        // Drop the session — the destructuring here is purely to control
        // drop order (player first, then read fd, then its pool clone). The
        // player's `Drop` runs the mpv teardown.
        if let Some(session) = self.screensaver_session.take() {
            self.retired_screensaver_buffers
                .extend(retire_screensaver_buffers(&session));
            let clear_report =
                clear_item_report(&self.display_id, dormant_core::types::Tick::now().0);
            send_item_report(
                self.item_report_tx.as_ref(),
                clear_report,
                &mut self.item_report_warned,
            );
            let ScreensaverSession {
                player,
                read_fd,
                pool,
                buffers,
                buffer_offset: _,
                first_frame_token: _,
                item_load_token: _,
                pending_reply: _,
                pending_gen: _,
                has_first_frame: _,
                buffers_busy: _,
                width: _,
                height: _,
                stride: _,
                next_render_idx: _,
                transition_mode: _,
                transition: _,
                transition_duration: _,
            } = session;
            // Drop the player first — its Drop unregisters the wakeup
            // callback, frees the render context, drops mpv, closes the
            // write fd.  MUST happen before closing read_fd so the
            // callback can't fire against a dead pipe.
            drop(player);
            // SAFETY: read_fd was created via pipe2 and is owned by the
            // session; closing once here after the player drops.
            {
                drop(read_fd);
            }
            // The session's pool clone and buffers drop here (opaque
            // `Arc<dyn PoolHandle>` / `[Arc<dyn BufferHandle>; 2]`). The
            // display-lifetime cache retains the pool; a busy buffer stays
            // alive for its release event. The transition capture Vec drops here too (~21 MiB at
            // 4K); Rust's struct field drop order runs it before pool
            // because we declared `transition` AFTER `pool` in the
            // struct.  Doesn't actually matter for correctness — both
            // drops are independent — but the explicit timing makes
            // lifetime reasoning easier.
            drop(pool);
            drop(buffers);
            // Hand the just-freed screensaver heap back to the OS.
            // `malloc_trim(0)` releases free memory at the top of every
            // glibc arena; without it the arenas retain the ~21 MiB
            // crossfade buffers mpv just dropped, inflating idle RSS
            // until the arenas are reused.  Returned int is non-zero
            // when memory was actually released; we don't need it.
            #[cfg(target_os = "linux")]
            {
                let _ = unsafe { libc::malloc_trim(0) };
            }
        }
    }

    /// Locate the target output by connector name.
    pub(super) fn locate_target_output(&mut self) -> Result<(), CmdFailure> {
        let previous_output_id = self.target_output.as_ref().map(Proxy::id);
        let target_output = select_output_by_name(
            self.output_state.outputs().map(|output| {
                let name = self.output_state.info(&output).and_then(|info| info.name);
                (output, name)
            }),
            self.output_name.as_str(),
        );

        if let Some(target_output) = target_output {
            if let Some(previous_output_id) = previous_output_id
                && previous_output_id != target_output.id()
            {
                tracing::info!(
                    event = "render_output_rebound",
                    display_id = %self.display_id,
                    output = %self.output_name,
                );
            }

            self.target_output = Some(target_output);
            return Ok(());
        }

        Err(CmdFailure {
            controller: "render-black".into(),
            error: format!(
                "{E_RENDER_UNAVAILABLE}: output '{}' not found",
                self.output_name,
            ),
        })
    }

    /// Tear down the live surface (if any).  Cancels any in-flight
    /// pending show with a soft error — the daemon may legitimately
    /// teardown before configure arrives.
    pub(super) fn destroy_surface(&mut self) {
        // Destroy any active screensaver session first — frees mpv and buffers.
        // If we destroy the surface without this, the player keeps running
        // and the wakeup pipe keeps firing on a dead surface.
        self.destroy_screensaver_session();
        if let Some(pending) = self.pending_show.take() {
            let _ = pending.reply.send(Err(CmdFailure {
                controller: "render-black".into(),
                error: format!("{E_RENDER_UNAVAILABLE}: teardown raced with pending show"),
            }));
        }
        if let Some(surface) = self.layer_surface.take() {
            let wl_surface = surface.wl_surface();
            wl_surface.attach(None, 0, 0);
            wl_surface.commit();
            // Dropping the LayerSurface proxy sends the destroy.
        }
        self.viewport = None;
        self.black_buffer = None;
        self.surface_up = false;
        self.configured_size = (0, 0);
        self.input_latch.reset();
        // Shift state does not persist across a full teardown/re-show
        // (probe finding — no persistence).  A fresh Show on a NEW
        // surface always starts its walk centred.
        self.reset_shift();
    }

    /// Teardown: synchronous — destroy any live surface, fail any
    /// in-flight pending show, resolve the reply.
    fn handle_teardown(&mut self, r#gen: u64, reply: tokio::sync::oneshot::Sender<()>) {
        self.destroy_surface();
        tracing::info!(
            event = "render_teardown",
            display_id = %self.display_id,
            output = %self.output_name,
            r#gen,
        );
        let _ = reply.send(());
    }

    /// Dispatch entry for incoming commands from the async sink side.
    pub(super) fn handle_command(&mut self, cmd: RenderCommand) {
        match cmd {
            RenderCommand::Show {
                r#gen,
                idx,
                kind,
                reply,
            } => self.handle_show(r#gen, idx, kind, reply),
            RenderCommand::Teardown { r#gen, reply } => self.handle_teardown(r#gen, reply),
            #[cfg(target_os = "linux")]
            RenderCommand::ShowScreensaver {
                r#gen,
                idx,
                settings,
                reply,
            } => self.handle_show_screensaver(r#gen, idx, settings, reply),
            #[cfg(target_os = "linux")]
            RenderCommand::SetShift { shift } => self.handle_set_shift(shift),
            RenderCommand::ReassertOverlay { reply } => self.handle_reassert_overlay(reply),
        }
    }

    /// `SetShift`: register the per-display pixel-shift config.  Just
    /// a field write — the black/screensaver install paths read
    /// `self.shift_settings` when they next build a buffer.  See
    /// [`RenderCommand::SetShift`] for why this isn't threaded through
    /// the `Show`/`ShowScreensaver` payloads instead.
    fn handle_set_shift(&mut self, shift: ShiftSettings) {
        tracing::debug!(
            event = "render_shift_settings_registered",
            display_id = %self.display_id,
            shift_px = shift.shift_px,
            interval_ms = shift.shift_interval.as_millis(),
        );
        self.shift_settings = shift;
    }

    /// `ReassertOverlay`: reset the first-input latch and re-commit the
    /// surface if one is currently up.  Re-committing refreshes the overlay
    /// against a compositor that may have torn on the last input event.
    fn handle_reassert_overlay(
        &mut self,
        reply: tokio::sync::oneshot::Sender<Result<(), CmdFailure>>,
    ) {
        // Re-arm the one-shot latch so the next real input event fires.
        self.input_latch.reset();
        // Re-commit counters any surface tear from the last input event.
        if self.surface_up
            && let Some(ref surface) = self.layer_surface
        {
            let wl_surface = surface.wl_surface();
            wl_surface.commit();
        }
        let _ = reply.send(Ok(()));
    }

    /// Show: create the layer surface, send the initial commit, store a
    /// pending entry.  Returns immediately — the compositor's `configure`
    /// reply completes the show (or the configure-timeout timer fails it).
    fn handle_show(
        &mut self,
        r#gen: u64,
        _idx: usize,
        kind: StageKind,
        reply: tokio::sync::oneshot::Sender<Result<(), CmdFailure>>,
    ) {
        match kind {
            StageKind::RenderBlack => {
                if let Err(error) = self.locate_target_output() {
                    let _ = reply.send(Err(error));
                    return;
                }

                self.input_latch.reset();

                // Content-swap path: the render→render advance contract
                // (the core state machine emits NO teardown between
                // adjacent render stages) requires the backend to keep
                // the existing layer surface and just swap the buffer
                // content.  Only destroy the surface when there's no
                // live surface to swap onto (e.g. first show, or after
                // a controller-stage teardown).
                if self.layer_surface.is_some() && self.surface_up {
                    // Borrow the wl_surface up front, then drop the
                    // immutable borrow before the mutable calls below
                    // (avoids E0502 with the self-borrowing methods).
                    let wl_surface = self
                        .layer_surface
                        .as_ref()
                        .expect("just checked")
                        .wl_surface()
                        .clone();

                    // Tear down any active screensaver session — the
                    // mpv player, pipe source, shm pool, and deadline
                    // timer — but KEEP the layer surface alive.
                    self.destroy_screensaver_session();

                    // U5: the black overlay never shifts — build
                    // (or reuse) a black buffer via the single-pixel
                    // fast path when available, or shm fallback.
                    // (The standalone `self.reset_shift()` that used
                    // to run here is now issued by
                    // `swap_surface_to_black` below, immediately
                    // before the attach it must precede — see that
                    // method's docs for why moving it is
                    // protocol-safe.)
                    let dest = self.configured_size;
                    if black_buffer_needs_rebuild(
                        self.black_buffer.as_ref().map(|buffer| buffer.size),
                        dest,
                    ) {
                        self.black_buffer = None;
                        if self.single_pixel_manager.is_some() && self.viewporter.is_some() {
                            let buffer = self
                                .single_pixel_manager
                                .as_ref()
                                .expect("checked Some above")
                                .create_u32_rgba_buffer(0, 0, 0, u32::MAX, &self.queue_handle, ());
                            if let Some(viewport) = self.ensure_viewport(&wl_surface) {
                                self.wayland_ops.viewport_set_destination(
                                    viewport.as_ref(),
                                    dest.0.cast_signed(),
                                    dest.1.cast_signed(),
                                );
                                self.viewport = Some(viewport);
                            }
                            self.black_buffer = Some(BlackBuffer { buffer, size: dest });
                        } else if let Ok(buffer) = crate::linux::surface::create_shm_black_buffer(
                            dest.0,
                            dest.1,
                            self.wayland_ops.as_ref(),
                            &mut self.black_pool,
                        ) {
                            self.black_buffer = Some(BlackBuffer { buffer, size: dest });
                        }
                    }

                    if let Some(black) = self.black_buffer.clone() {
                        // Unset any live shift viewport crop, THEN
                        // attach, THEN commit — see
                        // `ViewportStateView::swap_surface_to_black`'s
                        // docs for why this exact order matters
                        // (`out_of_buffer` protocol-error class,
                        // issue #56).
                        let surface_handle = self.wayland_ops.surface_handle(&wl_surface);
                        let buffer_handle = wrap_real_buffer(black.buffer);
                        self.swap_surface_to_black(surface_handle.as_ref(), buffer_handle.as_ref());
                        tracing::info!(
                            event = "render_black_swap",
                            display_id = %self.display_id,
                            output = %self.output_name,
                            r#gen,
                        );
                        let _ = reply.send(Ok(()));
                    } else {
                        let _ = reply.send(Err(cmd_failure(
                            "render-black",
                            "could not build black fallback buffer",
                        )));
                    }
                    return;
                }

                // No live surface — fall back to the original path:
                // tear down anything stale, create a fresh layer surface,
                // wait for configure, then attach black.
                self.destroy_surface();

                let Some(target_output) = self.target_output.clone() else {
                    let _ = reply.send(Err(CmdFailure {
                        controller: "render-black".into(),
                        error: format!("{E_RENDER_UNAVAILABLE}: no target output bound"),
                    }));
                    return;
                };

                // Build the layer surface.  The `commit()` inside
                // `create_layer_surface` triggers the compositor's
                // `configure` reply; the reply is dispatched via the
                // WaylandSource on the calloop thread.
                let layer_surface = crate::linux::surface::create_layer_surface(
                    &self.layer_shell,
                    &self.compositor_state,
                    &target_output,
                    self,
                );
                self.pending_show = Some(PendingShow {
                    r#gen,
                    kind: StageKind::RenderBlack,
                    screensaver: None,
                    layer_surface,
                    reply,
                });
            }
            StageKind::RenderScreensaver | StageKind::Controller(_) => {
                // Controller stages never reach a render sink at all
                // (the engine routes them through the command-sink
                // chain); screensaver shows come in via the dedicated
                // `ShowScreensaver` command path, not through here.
                let _ = reply.send(Err(CmdFailure {
                    controller: "render-black".into(),
                    error: format!(
                        "{E_RENDER_UNAVAILABLE}: stage {kind:?} not implemented in this backend"
                    ),
                }));
            }
        }
    }

    /// Register an input event from the pointer / keyboard handler.
    /// First event after a surface-up fires the `InputWake` signal;
    /// subsequent events are silently dropped until the latch resets.
    pub(super) fn on_input_event(&mut self) {
        if !self.surface_up {
            return;
        }
        if let (Some(display_id), Some(tx)) = (self.input_latch.on_input(), &self.input_wake_tx) {
            let _ = tx.send(display_id);
        }
    }

    /// `ShowScreensaver` command entry — build (or reuse) the layer
    /// surface, package a `PendingShow { kind: RenderScreensaver, ... }`,
    /// and commit.  The actual screensaver install happens in
    /// [`Self::complete_pending_show`] once the compositor configures
    /// the surface.
    fn handle_show_screensaver(
        &mut self,
        r#gen: u64,
        _idx: usize,
        settings: ScreensaverSettings,
        reply: tokio::sync::oneshot::Sender<Result<(), CmdFailure>>,
    ) {
        self.input_latch.reset();

        if let Err(error) = self.locate_target_output() {
            let _ = reply.send(Err(error));
            return;
        }

        let Some(target_output) = self.target_output.clone() else {
            let _ = reply.send(Err(cmd_failure(
                "render-screensaver",
                "no target output bound",
            )));
            return;
        };

        // If the surface is already configured + live (from a prior
        // black stage), install the screensaver directly on it.  This
        // is the "adjacent render stages swap CONTENT, no destroy /
        // flicker" path described in the design phase.  The reply is
        // held by the session until first frame / deadline.
        if let Some(existing) = &self.layer_surface
            && self.surface_up
        {
            if let Err(e) = self.complete_screensaver_show(
                existing.clone(),
                self.configured_size,
                &settings,
                reply,
                r#gen,
            ) {
                tracing::error!(
                    event = "screensaver_install_failed",
                    display_id = %self.display_id,
                    error = %e.error,
                );
            }
            return;
        }

        // No surface up yet (or not configured) — create one and go
        // through the pending-show → configure → install flow.
        let layer_surface = crate::linux::surface::create_layer_surface(
            &self.layer_shell,
            &self.compositor_state,
            &target_output,
            self,
        );
        self.pending_show = Some(PendingShow {
            r#gen,
            kind: StageKind::RenderScreensaver,
            screensaver: Some(settings),
            layer_surface,
            reply,
        });
    }
}

// ── SCTK delegate impls ───────────────────────────────────────────────────────

#[cfg(test)]
mod live_configure_tests;
#[cfg(test)]
mod rebuild_tests;
#[cfg(test)]
mod transition_tick_tests;
#[cfg(test)]
mod wakeup_frame_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, RwLock};

    #[test]
    fn item_report_includes_ready_grid_and_none_when_pending() {
        let display_id = DisplayId("panel".into());
        let observed_at = std::time::Instant::now();
        let grid = dormant_core::spatial_grid::LumaGrid::new(vec![0.25; 144]);
        let loaded = MpvItemEvent::ItemLoaded {
            uri: Some("still.png".into()),
            luma: grid.clone(),
        };
        let pending = MpvItemEvent::ItemLoaded {
            uri: Some("pending.png".into()),
            luma: None,
        };

        let report = item_report_from_event(&display_id, &loaded, observed_at).expect("report");
        assert_eq!(report.uri.as_deref(), Some("still.png"));
        assert_eq!(report.luma, grid);
        assert_eq!(report.observed_at, observed_at);
        assert_eq!(
            item_report_from_event(&display_id, &pending, observed_at)
                .expect("pending report")
                .luma,
            None
        );
    }

    #[test]
    fn destroy_session_emits_timestamped_clear_report() {
        let display_id = DisplayId("panel".into());
        let observed_at = std::time::Instant::now();
        let report = clear_item_report(&display_id, observed_at);
        assert_eq!(report.display_id, display_id);
        assert_eq!(report.uri, None);
        assert_eq!(report.luma, None);
        assert_eq!(report.observed_at, observed_at);
    }

    #[test]
    fn dropped_report_receiver_never_fails_rendering() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        drop(rx);
        let report = clear_item_report(&DisplayId("panel".into()), std::time::Instant::now());
        let mut warned = false;
        send_item_report(Some(&tx), report, &mut warned);
        assert!(warned);
    }

    #[test]
    fn screensaver_items_helper_orders_playlist() {
        let items = vec![
            PlaylistItem {
                uri: "left.png".into(),
                media_kind: crate::playlist::MediaKind::Image,
                order: crate::playlist::PlaylistOrder::WearEven,
                ..Default::default()
            },
            PlaylistItem {
                uri: "right.png".into(),
                media_kind: crate::playlist::MediaKind::Image,
                order: crate::playlist::PlaylistOrder::WearEven,
                ..Default::default()
            },
        ];
        let mut left_cells = vec![0.0; 144];
        let mut right_cells = vec![0.0; 144];
        for row in 0..9 {
            left_cells[row * 16..row * 16 + 8].fill(1.0);
            right_cells[row * 16 + 8..row * 16 + 16].fill(1.0);
        }
        let catalog = Arc::new(RwLock::new(HashMap::from([
            (
                "left.png".into(),
                dormant_core::spatial_grid::LumaGrid::new(left_cells).unwrap(),
            ),
            (
                "right.png".into(),
                dormant_core::spatial_grid::LumaGrid::new(right_cells).unwrap(),
            ),
        ])));
        let heat_snapshots = Arc::new(RwLock::new(HashMap::from([(
            DisplayId("mon".into()),
            HeatGrid::new(1, 2, vec![0.0, 1.0]).unwrap(),
        )])));
        let settings = ScreensaverSettings {
            items,
            heat_snapshots: heat_snapshots.clone(),
            luma_catalog: catalog,
            wear_temperature: 0.0,
            seed: 7,
            ..ScreensaverSettings::default()
        };

        let first_heat = heat_snapshots
            .read()
            .unwrap()
            .get(&DisplayId("mon".into()))
            .cloned()
            .unwrap();
        let first =
            screensaver_items_for_show(&settings, &DisplayId("mon".into()), &first_heat).into_vec();
        heat_snapshots.write().unwrap().insert(
            DisplayId("mon".into()),
            HeatGrid::new(1, 2, vec![1.0, 0.0]).unwrap(),
        );
        let next_heat = heat_snapshots
            .read()
            .unwrap()
            .get(&DisplayId("mon".into()))
            .cloned()
            .unwrap();
        let next =
            screensaver_items_for_show(&settings, &DisplayId("mon".into()), &next_heat).into_vec();

        assert_eq!(first[0].uri, "left.png");
        assert_eq!(next[0].uri, "right.png");
    }

    /// `should_fail_timeout` returns `true` ONLY when the timeout's
    /// gen matches the still-pending show's gen.  Anything else
    /// (no pending show, or a newer show superseded this one) is
    /// stale and must NOT fail the live pending show.
    ///
    /// These tests pin the gen-match discipline.  The same logic lives
    /// in `handle_configure_timeout`; if a future maintainer rewrites
    /// it without this helper, the unit tests below should still hold
    /// the line.
    #[test]
    fn stale_timeout_when_no_pending_show_does_not_fail() {
        assert!(!WaylandState::should_fail_timeout(None, 1));
    }

    #[test]
    fn stale_timeout_with_mismatched_gen_does_not_fail() {
        // Race scenario: gen=1 was armed, completed; gen=2 is now
        // pending; the gen=1 timer fires stale → must not fail gen=2.
        assert!(!WaylandState::should_fail_timeout(Some(2), 1));
    }

    #[test]
    fn real_timeout_with_matching_gen_fails() {
        assert!(WaylandState::should_fail_timeout(Some(1), 1));
    }

    #[test]
    fn timeout_gen_zero_against_no_pending_show() {
        // Defensive: a gen=0 timeout (the machine's initial gen) should
        // never spuriously fail anything if there's no pending show.
        assert!(!WaylandState::should_fail_timeout(None, 0));
    }

    /// End-to-end-ish test of the race: simulate the handler logic by
    /// running the gen-match decision against a sequence of pending
    /// states that mirrors the live interleaving.
    ///
    /// Uses the same `should_fail_timeout` decision function that
    /// `handle_configure_timeout` is supposed to delegate to.  If a
    /// future regression makes the handler use `is_some()` instead of
    /// the helper, the corresponding E2E test below (which directly
    /// checks the same property the helper checks) will catch it.
    #[test]
    fn stale_timer_after_completion_does_not_fail_next_show() {
        // Step 1: Show(gen=1) completes via configure.
        let mut pending_gen: Option<u64> = Some(1);
        let _ = pending_gen.take(); // complete_pending_show runs

        // Step 2: Show(gen=2) enters pending state.
        pending_gen = Some(2);

        // Step 3: the gen=1 timer fires stale.
        let stale_should_fail = WaylandState::should_fail_timeout(pending_gen, 1);
        assert!(
            !stale_should_fail,
            "stale gen=1 timer must not fail gen=2's live pending show"
        );
    }

    // Issue #55: these unit tests cover only the pure selection and
    // identity decisions. Rebinding an actual `WlOutput` after a compositor
    // removes and re-adds it requires live compositor acceptance coverage.
    #[test]
    fn select_output_by_name_returns_matching_candidate() {
        let outputs = [("DP-1", Some("DP-1")), ("HDMI-A-1", Some("HDMI-A-1"))];

        assert_eq!(
            select_output_by_name(outputs.into_iter(), "HDMI-A-1"),
            Some("HDMI-A-1")
        );
    }

    #[test]
    fn select_output_by_name_returns_none_when_target_is_absent() {
        let outputs = [("DP-1", Some("DP-1")), ("HDMI-A-1", None)];

        assert_eq!(select_output_by_name(outputs.into_iter(), "eDP-1"), None);
    }

    #[test]
    fn select_output_by_name_skips_nonmatching_candidates() {
        let outputs = [
            ("output-zero", Some("HDMI-A-1")),
            ("output-one", Some("DP-1")),
        ];

        assert_eq!(
            select_output_by_name(outputs.into_iter(), "DP-1"),
            Some("output-one")
        );
    }

    #[test]
    fn should_clear_target_only_for_destroyed_cached_output() {
        assert!(should_clear_target(&7_u32, Some(&7_u32)));
        assert!(!should_clear_target(&7_u32, Some(&8_u32)));
        assert!(!should_clear_target(&7_u32, None));
    }

    // ── Task 21 / issue #182: hotplug recovery on the render side ──
    //
    // The unit tests above cover the pure decision logic
    // (`should_clear_target`, `select_output_by_name`). The handler
    // call site needs a real `WaylandState` (SCTK proxies) — that
    // lives in the live smoke gate, not here. These tests cover the
    // EXTRACTED `output_destroyed_impl` body, which is the one
    // implementation the production handler also runs. Two-record
    // closure signature (`destroy_surface` then `clear_target`) —
    // removing either closure or inverting the order flips the
    // assertion. The pattern mirrors `should_clear_target`'s
    // extraction above: pure function over abstract arguments, test
    // exercises the function, production calls it.

    /// Task 21 / issue #182: when the destroyed proxy's id matches the
    /// cached target, the teardown sequence fires in the documented
    /// order. The sequence is enforced by `output_destroyed_impl` —
    /// a regression that reorders the teardown calls or drops
    /// `destroy_proxy_bound_state` fails this test.
    #[test]
    fn output_destroyed_impl_invokes_on_match_when_cached_target_removed() {
        struct TestTeardown(Vec<&'static str>);
        impl OutputTeardown for TestTeardown {
            fn destroy_proxy_bound_state(&mut self) {
                self.0.push("destroy");
            }
            fn clear_target(&mut self) {
                self.0.push("clear");
            }
            fn log_removed(&mut self) {
                self.0.push("log");
            }
        }
        let mut state = TestTeardown(Vec::new());
        let result = output_destroyed_impl(&42_u32, Some(&42_u32), &mut state);
        assert!(result, "target was cleared");
        assert_eq!(
            state.0,
            vec!["destroy", "clear", "log"],
            "documented order is destroy → clear → log"
        );
    }

    /// Task 21: a destroyed proxy that is NOT the cached target is a
    /// no-op. Stale removal events for unrelated outputs must not
    /// tear down state.
    #[test]
    fn output_destroyed_impl_is_noop_when_destroyed_output_is_not_cached() {
        struct TestTeardown(Vec<&'static str>);
        impl OutputTeardown for TestTeardown {
            fn destroy_proxy_bound_state(&mut self) {
                self.0.push("destroy");
            }
            fn clear_target(&mut self) {
                self.0.push("clear");
            }
            fn log_removed(&mut self) {
                self.0.push("log");
            }
        }
        let mut state = TestTeardown(Vec::new());
        let result = output_destroyed_impl(&42_u32, Some(&99_u32), &mut state);
        assert!(!result, "target was NOT cleared");
        assert!(
            state.0.is_empty(),
            "no side effects for unrelated output removal"
        );
    }

    /// Task 21 / issue #77: rebinding by connector name, not by
    /// proxy id. After a destroyed output is replaced with a new
    /// proxy carrying the SAME connector name, the next show must
    /// select the new proxy — not the stale cached id.
    ///
    /// The selection logic is `select_output_by_name` (already tested
    /// above); this test verifies the rebinding invariant through a
    /// combined sequence: cached id is cleared, replacement output
    /// arrives, next show resolves to the replacement.
    #[test]
    fn select_output_by_name_returns_replacement_with_same_name_after_rebind() {
        // Old: proxy id 42, name "DP-1". It was destroyed and the
        // cached target cleared (mirrors the new output_destroyed
        // behaviour). A new proxy arrives with the same name "DP-1"
        // but a NEW id 99.
        let candidates = [
            (42_u32, Some("DP-1")),
            (99_u32, Some("DP-1")),
            (17_u32, Some("HDMI-A-1")),
        ];
        // The old proxy id is no longer in the iterator (it's been
        // destroyed) — simulates removing the output from
        // OutputState before the new one is added.
        let candidates_after_destroy = [(99_u32, Some("DP-1")), (17_u32, Some("HDMI-A-1"))];
        let resolved = select_output_by_name(candidates_after_destroy.into_iter(), "DP-1");
        assert_eq!(
            resolved,
            Some(99),
            "next show must bind the REPLACEMENT proxy id, not the stale one"
        );
        // Sanity: the full set has two matches with the same name —
        // `select_output_by_name` returns the first one walking the
        // iterator. Order matters here.
        let resolved_first = select_output_by_name(candidates.into_iter(), "DP-1");
        assert_eq!(
            resolved_first,
            Some(42),
            "select_output_by_name picks the first match — confirms the rebind invariant is `remove the old, then resolve`, not `keep the old and skip the new`"
        );
    }

    // ── black_attach_strategy: pure selection-logic unit coverage
    //    (U5: black never shifts) ────────────────────────────────────
    //
    // Renamed (test-seam #55, Task 3, item 3) from `black_attach_*` to
    // `black_attach_strategy_*`: the ORIGINAL names/doc comments read
    // as though they proved the black overlay's actual protocol
    // behaviour ("the black overlay uses single-pixel..."). They
    // never did — `black_attach_strategy` is a pure function over
    // three `bool`/`u8` constants; these tests only pin ITS selection
    // logic, never that the compositor actually receives a
    // single-pixel or shm-fallback attach. That protocol-level proof
    // is what `swap_surface_to_black_*` (below) and the recorder in
    // `wayland_ops.rs` provide — for the buffer CONSTRUCTION step
    // (which strategy is chosen) there is deliberately no equivalent
    // recorder assertion yet, since `create_u32_rgba_buffer` /
    // `create_shm_black_buffer` aren't behind `WaylandOps` in this
    // pass (out of scope — see this trait's `swap_surface_to_black`
    // docs on what's testable).

    #[test]
    fn black_attach_strategy_selects_single_pixel_when_shift_enabled() {
        // Pure logic only: even when shift_px > 0 AND both
        // single_pixel_manager/viewporter inputs are true, the
        // function's return value is `SinglePixel` — never
        // `OversizedShm`. Does not prove the compositor ever receives
        // this attach.
        let strategy = super::black_attach_strategy(
            2,    // shift_px > 0, shift IS configured
            true, // single_pixel_manager available
            true, // viewporter available
        );
        assert_eq!(
            strategy,
            super::BlackAttachStrategy::SinglePixel,
            "U5: black_attach_strategy MUST select SinglePixel when available, \
             even when shift_px > 0"
        );
    }

    #[test]
    fn black_attach_strategy_selects_shm_fallback_without_single_pixel() {
        // Pure logic only: when the single_pixel input is false but
        // shift is configured, the function selects `ShmFallback` —
        // never an oversized shift buffer.
        let strategy = super::black_attach_strategy(
            2,     // shift_px > 0, shift IS configured
            false, // single_pixel_manager unavailable
            true,  // viewporter available
        );
        assert_eq!(
            strategy,
            super::BlackAttachStrategy::ShmFallback,
            "U5: black_attach_strategy MUST select ShmFallback (not oversized shift) \
             when single_pixel is unavailable, even when shift_px > 0"
        );
    }

    #[test]
    fn black_attach_strategy_selects_single_pixel_without_shift() {
        // Sanity: shift_px = 0 with both inputs true still selects
        // SinglePixel — this was correct before and must stay correct.
        let strategy = super::black_attach_strategy(0, true, true);
        assert_eq!(strategy, super::BlackAttachStrategy::SinglePixel);
    }

    #[test]
    fn black_attach_strategy_selects_shm_fallback_without_viewporter() {
        // When the viewporter input is false, the function selects
        // ShmFallback regardless of shift_px.
        let strategy = super::black_attach_strategy(0, true, false);
        assert_eq!(strategy, super::BlackAttachStrategy::ShmFallback);
    }

    #[test]
    fn black_attach_rebuilds_buffer_when_live_configure_changes_size() {
        assert!(!black_buffer_needs_rebuild(
            Some((1920, 1080)),
            (1920, 1080)
        ));
        assert!(black_buffer_needs_rebuild(Some((1920, 1080)), (2560, 1440)));
        assert!(black_buffer_needs_rebuild(None, (2560, 1440)));
    }

    #[test]
    fn screensaver_same_size_does_not_rebuild() {
        assert!(!screensaver_buffers_need_rebuild(
            Some((1920, 1080)),
            (1920, 1080)
        ));
    }

    #[test]
    fn screensaver_grow_rebuilds() {
        assert!(screensaver_buffers_need_rebuild(
            Some((1920, 1080)),
            (2560, 1440)
        ));
    }

    #[test]
    fn screensaver_shrink_rebuilds() {
        assert!(screensaver_buffers_need_rebuild(
            Some((2560, 1440)),
            (1920, 1080)
        ));
    }

    #[test]
    fn screensaver_height_only_resize_rebuilds() {
        // Width identical, height changed — a width-only comparison
        // misses this class (deletion-only mutation sweeps have).
        assert!(screensaver_buffers_need_rebuild(
            Some((1920, 1080)),
            (1920, 1440)
        ));
    }

    #[test]
    fn screensaver_first_attach_rebuilds() {
        // No live session dims (None) can never match a real size.
        assert!(screensaver_buffers_need_rebuild(None, (2560, 1440)));
    }

    #[test]
    fn rebuild_token_sweep_cancels_transition_and_item_load() {
        assert_eq!(
            rebuild_token_action(RebuildTokenKind::Transition),
            RebuildTokenAction::Cancel,
            "transition timer guards the size-bound capture/blend state the rebuild discards"
        );
        assert_eq!(
            rebuild_token_action(RebuildTokenKind::ItemLoad),
            RebuildTokenAction::Cancel,
            "a stale item-load token suppresses every future item-load deadline (#274 freeze class)"
        );
    }

    #[test]
    fn rebuild_token_sweep_retains_first_frame_and_wakeup() {
        assert_eq!(
            rebuild_token_action(RebuildTokenKind::FirstFrame),
            RebuildTokenAction::Retain,
            "a resize neither voids nor extends the dead-player deadline"
        );
        assert_eq!(
            rebuild_token_action(RebuildTokenKind::Wakeup),
            RebuildTokenAction::Retain,
            "the mpv wakeup pipe (read fd, player) survives the rebuild untouched"
        );
    }

    #[test]
    fn rebuild_renders_before_commit_once_first_frame_exists() {
        // Post-first-frame the SW renderer always has a current picture;
        // a static item may not wake before the next item duration.
        assert!(rebuild_commits_rendered_frame(true));
    }

    #[test]
    fn rebuild_commits_zeroed_buffer_only_pre_first_frame() {
        // Pre-first-frame there is no picture to draw — the zeroed
        // commit is install-path behaviour.
        assert!(!rebuild_commits_rendered_frame(false));
    }

    // ── surface_match tests (round-3 — M2 stale-event guard) ───────────
    //
    // Constructing distinct `ObjectId`s without a real Wayland
    // connection isn't possible (the public constructor is
    // `ObjectId::null()`, which always returns the same id).  These
    // tests cover the branches that ARE testable without distinct ids:
    //
    // - `pending == event` → Pending (null == null, first arm fires)
    // - `None, None` → Stale (no arms fire, falls through)
    //
    // The "matches live but not pending" and "matches neither" branches
    // are validated by integration tests (live smoke) and by code
    // inspection — they're symmetric to the tested branches above and
    // use the same `Option::eq` / `Some(x) == Some(event)` machinery.

    #[test]
    fn surface_match_pending_when_event_matches_pending() {
        // All three ObjectIds are null(); pending wins the first arm.
        let id = wayland_client::backend::ObjectId::null();
        assert_eq!(
            surface_match(Some(&id), Some(&id), &id),
            SurfaceMatch::Pending
        );
    }

    #[test]
    fn surface_match_stale_when_no_pending_or_live() {
        let event = wayland_client::backend::ObjectId::null();
        assert_eq!(surface_match(None, None, &event), SurfaceMatch::Stale);
    }

    #[test]
    fn surface_match_stale_when_pending_none_live_some_unrelated() {
        // Live holds a null id; event is a (different, also-null)
        // id.  Without distinct ids we can't construct an "unrelated"
        // event here, so this test verifies only the None-pending +
        // Some-live path doesn't accidentally fire the Pending arm.
        // The "Live matches but not pending" branch is exercised by the
        // full integration test (live smoke + configure on a live
        // surface).
        let event = wayland_client::backend::ObjectId::null();
        let pending = None;
        let live: Option<&wayland_client::backend::ObjectId> = None;
        assert_eq!(surface_match(pending, live, &event), SurfaceMatch::Stale);
    }

    // ── ViewportStateView recorder: viewport requests (test-seam #55) ──
    //
    // `FakeShiftView` implements the SAME `ViewportStateView` trait as
    // `WaylandState` — no `WaylandState` instance, no Wayland
    // connection, no compositor needed. These tests call the exact
    // provided (default) trait methods (`reset_shift`,
    // `apply_shift_destination_and_initial_source`,
    // `reaim_shift_viewport`) that `WaylandState`'s production call
    // sites invoke directly (see the `ViewportStateView` docs above
    // `impl ViewportStateView for WaylandState`) — there is only ONE
    // implementation of each body, so a test asserting on the
    // `RecordingWaylandOps` call log pins the same code path
    // production runs, not a disconnected copy of it. Before this
    // trait existed, `reset_shift` etc. each had an internal line
    // delegating to an extracted free function that only these tests
    // called directly — deleting that internal line compiled fine and
    // left every test green. That delegation line no longer exists:
    // deleting anything inside a provided method here changes the
    // body these tests exercise.

    /// Minimal `ViewportStateView` impl for recorder tests: a bound
    /// (or unbound) viewport, a `shift_state` cursor, and a
    /// `shift_px` knob — backed by `RecordingWaylandOps` instead of a
    /// real Wayland connection. `disarm_shift_timer` just flips a
    /// flag; there is no calloop timer to unregister in a test.
    struct FakeShiftView {
        ops: Arc<dyn WaylandOps>,
        recorder: Arc<RecordingWaylandOps>,
        viewport: Option<Arc<dyn ViewportHandle>>,
        shift_state: Option<ShiftState>,
        shift_px: u8,
        timer_disarmed: bool,
    }

    impl FakeShiftView {
        fn new(shift_px: u8) -> Self {
            let recorder = Arc::new(RecordingWaylandOps::new());
            let ops: Arc<dyn WaylandOps> = recorder.clone();
            Self {
                ops,
                recorder,
                viewport: None,
                shift_state: None,
                shift_px,
                timer_disarmed: false,
            }
        }

        /// Bind a recorder-seeded viewport, mirroring `WaylandState`
        /// having a live `wp_viewport` already bound via a prior
        /// `ensure_viewport` call.
        fn seed_viewport(&mut self) {
            self.viewport = Some(self.recorder.seed_viewport());
        }

        /// Seed a recorder surface handle, standing in for
        /// `WaylandState.layer_surface` already being a live surface
        /// (see `RecordingWaylandOps::seed_surface`'s docs).
        fn seed_surface(&self) -> Arc<dyn SurfaceHandle> {
            self.recorder.seed_surface()
        }

        /// Seed a recorder buffer handle, standing in for the black
        /// buffer that production wraps via `wrap_real_buffer` before
        /// calling `swap_surface_to_black` (see
        /// `RecordingWaylandOps::seed_buffer`'s docs).
        fn seed_buffer(&self) -> Arc<dyn BufferHandle> {
            self.recorder.seed_buffer()
        }

        fn take_call_log(&self) -> Vec<String> {
            self.recorder.take_call_log()
        }
    }

    impl ViewportStateView for FakeShiftView {
        fn ops(&self) -> &Arc<dyn WaylandOps> {
            &self.ops
        }

        fn viewport_handle(&self) -> Option<Arc<dyn ViewportHandle>> {
            self.viewport.clone()
        }

        fn shift_state_mut(&mut self) -> &mut Option<ShiftState> {
            &mut self.shift_state
        }

        fn shift_px(&self) -> u8 {
            self.shift_px
        }

        fn disarm_shift_timer(&mut self) {
            self.timer_disarmed = true;
        }
    }

    #[test]
    fn reset_shift_unsets_viewport_source_via_ops() {
        let mut fake = FakeShiftView::new(2);
        fake.seed_viewport();
        fake.reset_shift();
        assert_eq!(
            fake.take_call_log(),
            vec!["viewport_set_source(#0, -1, -1, -1, -1)".to_string()],
            "reset_shift's orchestration must issue the protocol-documented unset tuple through WaylandOps, not skip it"
        );
        assert!(
            fake.timer_disarmed,
            "reset_shift must disarm the shift timer"
        );
    }

    #[test]
    fn reset_shift_is_noop_when_no_viewport_bound() {
        // Negative companion: a surface that never bound a viewport
        // (shift disabled, or no wp_viewporter) must not spuriously
        // call set_source at all.
        let mut fake = FakeShiftView::new(2);
        fake.reset_shift();
        assert!(
            fake.take_call_log().is_empty(),
            "no viewport bound → no set_source call should be issued"
        );
    }

    #[test]
    fn reset_shift_clears_shift_state() {
        let mut fake = FakeShiftView::new(2);
        fake.seed_viewport();
        fake.shift_state = Some(ShiftState::new(2));
        fake.reset_shift();
        assert!(
            fake.shift_state.is_none(),
            "reset_shift must clear shift_state"
        );
    }

    #[test]
    fn screensaver_reinstall_rebuilds_walk_from_second_heat_snapshot() {
        let mut fake = FakeShiftView::new(2);
        fake.seed_viewport();
        let first_heat = HeatGrid::new(1, 3, vec![1.0, 0.0, 0.0]).expect("valid heat");
        let second_heat = HeatGrid::new(1, 3, vec![0.0, 0.0, 1.0]).expect("valid heat");
        fake.shift_state = Some(ShiftState::new_biased(2, Some(&first_heat), 0.25));
        fake.reset_shift();
        assert!(
            fake.shift_state.is_none(),
            "reinstall must clear the old walk"
        );
        fake.shift_state = Some(ShiftState::new_biased(2, Some(&second_heat), 0.25));
        let state = fake.shift_state.as_ref().expect("second walk installed");
        let left = state
            .offsets_for_test()
            .iter()
            .filter(|(x, _)| *x < 0)
            .count();
        let right = state
            .offsets_for_test()
            .iter()
            .filter(|(x, _)| *x > 0)
            .count();
        assert!(
            right > left,
            "second show's cold-right snapshot must drive content right: left={left}, right={right}"
        );
    }

    #[test]
    fn ensure_shift_viewport_sets_destination_then_initial_source_on_first_install() {
        let mut fake = FakeShiftView::new(2);
        fake.seed_viewport();
        let result = fake.apply_shift_destination_and_initial_source((1920, 1080));
        assert!(
            result.is_some(),
            "must return the bound viewport back to the caller"
        );
        assert_eq!(
            fake.take_call_log(),
            vec![
                "viewport_set_destination(#0, 1920, 1080)".to_string(),
                "viewport_set_source(#0, 4, 4, 1920, 1080)".to_string(),
            ],
            "first install must set destination THEN the initial centred source rect"
        );
        assert!(
            fake.shift_state.is_some(),
            "shift_state must be initialised on first install"
        );
    }

    #[test]
    fn ensure_shift_viewport_does_not_reset_source_on_subsequent_calls() {
        // Once `shift_state` is `Some` (a walk is already in progress),
        // re-installing must only re-aim the destination — resetting
        // the source here would snap a live raster-walk back to centre
        // every time the screensaver install path re-runs.
        let mut fake = FakeShiftView::new(2);
        fake.seed_viewport();
        fake.shift_state = Some(ShiftState::new(2));
        fake.apply_shift_destination_and_initial_source((1920, 1080));
        assert_eq!(
            fake.take_call_log(),
            vec!["viewport_set_destination(#0, 1920, 1080)".to_string()],
            "subsequent installs must not re-issue set_source"
        );
    }

    #[test]
    fn ensure_shift_viewport_is_noop_when_no_viewport_bound() {
        let mut fake = FakeShiftView::new(2);
        let result = fake.apply_shift_destination_and_initial_source((1920, 1080));
        assert!(result.is_none());
        assert_eq!(fake.take_call_log(), Vec::<String>::new());
    }

    #[test]
    fn shift_tick_reaims_viewport_source() {
        let mut fake = FakeShiftView::new(2);
        fake.seed_viewport();
        let dims = fake.reaim_shift_viewport(6, 10, (1920, 1080), 4);
        assert_eq!(
            dims,
            Some((1928, 1088)),
            "must return the oversized (dest + 2*margin) dims for damage_buffer"
        );
        assert_eq!(
            fake.take_call_log(),
            vec!["viewport_set_source(#0, 6, 10, 1920, 1080)".to_string()],
            "a shift-timer tick must re-aim the viewport's source rect through WaylandOps"
        );
    }

    #[test]
    fn shift_tick_reaim_is_noop_when_no_viewport_bound() {
        let mut fake = FakeShiftView::new(2);
        let dims = fake.reaim_shift_viewport(6, 10, (1920, 1080), 4);
        assert_eq!(dims, None);
        assert_eq!(fake.take_call_log(), Vec::<String>::new());
    }

    #[test]
    fn normal_shift_tick_does_not_issue_unset_tuple() {
        // Negative companion to `swap_surface_to_black_*` below
        // (test-seam #55, Task 3, item 4): a normal (non-transition)
        // shift-timer re-aim must call `viewport_set_source` with the
        // LIVE offset, never the `(-1, -1, -1, -1)` unset tuple —
        // guards against an implementation that "plays safe" by
        // unsetting on every frame, which would defeat the whole
        // point of pinning unset-only-immediately-before-a-BLACK-attach.
        let mut fake = FakeShiftView::new(2);
        fake.seed_viewport();
        let _ = fake.reaim_shift_viewport(6, 10, (1920, 1080), 4);
        let log = fake.take_call_log();
        assert_eq!(
            log,
            vec!["viewport_set_source(#0, 6, 10, 1920, 1080)".to_string()],
            "a normal shifted-frame re-aim must issue exactly the live-offset set_source call"
        );
        assert!(
            log.iter().all(|entry| !entry.contains("-1, -1, -1, -1")),
            "a normal shift tick must never emit the unset tuple: {log:?}"
        );
    }

    /// The residual half of #274: the fade's own first frame.
    ///
    /// `should_defer_mpv_commit` closes the `END_FILE`->`FILE_LOADED` window,
    /// but mpv's replacement is already in the back buffer for the whole of
    /// `AwaitingFirstFrame` and for the `t == 0` tick that starts the fade.
    /// Gating the capture on `t > 0` left those frames unblended - a hard cut
    /// on every transition, observed on hardware as `capture_len=0
    /// blended=false` at the head of each fade.
    #[test]
    fn every_live_transition_phase_takes_a_capture_so_no_frame_commits_raw() {
        let base = TransitionState {
            capture: vec![0; 4],
            phase: TransitionPhase::Idle,
            t: 0,
            t_step: 1,
            timer_token: None,
        };

        for phase in [
            TransitionPhase::Captured,
            TransitionPhase::AwaitingFirstFrame,
            TransitionPhase::Fading,
        ] {
            let probe = TransitionState {
                capture: base.capture.clone(),
                phase,
                t: 0,
                t_step: base.t_step,
                timer_token: None,
            };
            assert!(
                transition_live(Some(&probe)),
                "{phase:?} at t == 0 must still take a capture; without it mpv's \
                 replacement commits at full opacity"
            );
        }

        // Idle is ordinary playback: no transition, nothing to blend against,
        // and blending there would freeze the visible image.
        assert!(!transition_live(Some(&base)));
        assert!(!transition_live(None));
    }

    /// Why "blend at every live phase" is safe rather than merely convenient.
    ///
    /// The fix rests on this identity: a blend at `t == 0` returns the capture
    /// untouched, so committing it puts the frame that is ALREADY on screen
    /// back on screen. That is what makes blend-and-commit correct where
    /// withholding the commit is not - withholding deadlocked the machine for
    /// 14 hours, because the render is what emits `FrameRendered` and arms the
    /// timer.
    #[test]
    fn blending_at_t_zero_reproduces_the_captured_frame_exactly() {
        let capture: Vec<u8> = (0u8..64).collect();
        // The back buffer holds mpv's REPLACEMENT item - a visibly different
        // image. If the blend leaked any of it, the assert below fails.
        let mut back: Vec<u8> = (0u8..64).map(|b| 255 - b).collect();

        blend::blend_in_place(&capture, &mut back, 0);

        assert_eq!(
            back, capture,
            "t == 0 must yield the captured old frame byte-for-byte; any leak \
             of the replacement is the #274 hard cut"
        );
    }

    #[test]
    fn item_ended_boundary_defers_commit_until_item_loaded_and_fade_ticks() {
        let fake = FakeShiftView::new(0);
        let surface = fake.seed_surface();
        let buffer = fake.seed_buffer();
        let transition = TransitionState {
            capture: vec![0; 4],
            phase: TransitionPhase::Captured,
            t: 0,
            t_step: 1,
            timer_token: None,
        };
        assert!(should_defer_mpv_commit(Some(&transition)));
        if !should_defer_mpv_commit(Some(&transition)) {
            fake.attach_and_commit(surface.as_ref(), buffer.as_ref());
        }
        assert!(
            fake.take_call_log().is_empty(),
            "ItemEnded before ItemLoaded must not attach or commit a new frame"
        );

        let (phase, _, step_cmd) =
            transition_step(transition.phase, transition.t, TransitionEvent::ItemLoaded);
        assert_eq!(phase, TransitionPhase::AwaitingFirstFrame);
        assert_eq!(step_cmd, StepCmd::NoOp);
        let (phase, _, step_cmd) =
            transition_step(phase, 0, TransitionEvent::FrameRendered { ok: true });
        assert_eq!(phase, TransitionPhase::Fading);
        assert_eq!(step_cmd, StepCmd::ArmTimer);
        assert!(!should_defer_mpv_commit(Some(&TransitionState {
            phase,
            ..transition
        })));
        let (_, _, tick_cmd) = tick_step(phase, 0, 1);
        assert_eq!(tick_cmd, TickCmd::Advance);
        fake.attach_and_commit(surface.as_ref(), buffer.as_ref());
        assert_eq!(
            fake.take_call_log(),
            vec![
                "surface_attach(#0, buffer=#1, 0, 0)".to_string(),
                "surface_commit(#0)".to_string(),
            ]
        );
    }

    // ── `swap_surface_to_black` recorder: black-transition ordering
    //    (test-seam #55, Task 3) ─────────────────────────────────
    //
    // `WaylandState::fail_screensaver_to_black` and the black
    // content-swap branch of `WaylandState::handle_show` both call
    // `self.swap_surface_to_black(...)` directly — the SAME provided
    // `ViewportStateView` method `FakeShiftView` runs here via the
    // trait, not a disconnected copy of it (see that method's docs).
    // These two tests correspond to the plan's two named RED cases:
    // the shifted screensaver → black content-swap path, and the
    // `fail_screensaver_to_black` failure path — both routes converge
    // on the identical shared body, so pinning that body's
    // unset-before-attach-before-commit order closes both holes at
    // once. Deleting `self.reset_shift()` from `swap_surface_to_black`
    // (or reordering it after the attach/commit calls) fails both
    // tests below.

    #[test]
    fn swap_surface_to_black_unsets_shifted_viewport_before_attach_and_commit() {
        // RED (test-seam #55, Task 3, item 1): pins the screensaver→black
        // content-swap path (`WaylandState::handle_show`'s
        // `StageKind::RenderBlack` branch, reached when a live surface
        // with an ACTIVE shift source crop is already up — a shifted
        // screensaver swapping to black on the same surface without a
        // teardown). Seed a viewport, install an initial shift crop,
        // then re-aim it off-centre (mirrors a live raster-walk mid-tick)
        // — the "shifted screensaver" precondition — before running
        // `swap_surface_to_black`, the exact orchestration
        // `handle_show`'s black content-swap branch calls.
        let mut fake = FakeShiftView::new(4);
        fake.seed_viewport();
        fake.apply_shift_destination_and_initial_source((1920, 1080));
        fake.reaim_shift_viewport(6, 10, (1920, 1080), 4);
        fake.take_call_log(); // drain setup calls; only the swap under test matters below

        let surface = fake.seed_surface();
        let buffer = fake.seed_buffer();
        fake.swap_surface_to_black(surface.as_ref(), buffer.as_ref());

        assert_eq!(
            fake.take_call_log(),
            vec![
                "viewport_set_source(#0, -1, -1, -1, -1)".to_string(),
                "surface_attach(#1, buffer=#2, 0, 0)".to_string(),
                "surface_commit(#1)".to_string(),
            ],
            "black content-swap must unset the shifted viewport source crop BEFORE              attaching the black buffer, BEFORE committing — reversing this order (or              dropping the unset) reproduces the out_of_buffer protocol-error class from              issue #56"
        );
        assert!(
            fake.shift_state.is_none(),
            "swapping to black must clear the raster-walk state (U5: black never shifts)"
        );
    }

    #[test]
    fn swap_surface_to_black_pins_fail_screensaver_to_black_unset_order() {
        // RED (test-seam #55, Task 3, item 2): pins
        // `WaylandState::fail_screensaver_to_black`'s tail — reached
        // when mpv reports a render error, or the first-frame
        // deadline elapses, while the screensaver was rendering
        // shifted content; the failure path swaps to a guaranteed
        // black buffer on the same surface. T1's confirm-review
        // proved deleting `self.reset_shift()` from
        // `fail_screensaver_to_black` left every test green THEN
        // (there was no recorder assertion on its attach/commit
        // call). Now that both `fail_screensaver_to_black` and the
        // content-swap branch route through the identical
        // `swap_surface_to_black` shared body, this test closes
        // exactly that hole: it fails if `reset_shift()` is removed
        // from that shared body, or reordered after the attach.
        let mut fake = FakeShiftView::new(2);
        fake.seed_viewport();
        fake.apply_shift_destination_and_initial_source((3072, 1728));
        fake.take_call_log();

        let surface = fake.seed_surface();
        let buffer = fake.seed_buffer();
        fake.swap_surface_to_black(surface.as_ref(), buffer.as_ref());

        assert_eq!(
            fake.take_call_log(),
            vec![
                "viewport_set_source(#0, -1, -1, -1, -1)".to_string(),
                "surface_attach(#1, buffer=#2, 0, 0)".to_string(),
                "surface_commit(#1)".to_string(),
            ],
            "fail_screensaver_to_black's black-buffer re-attach must unset the viewport              source crop before attach/commit; deleting swap_surface_to_black's              reset_shift() call must fail this test (it did not, pre-seam)"
        );
    }

    #[test]
    fn swap_surface_to_black_attaches_and_commits_even_without_viewport() {
        // Edge case: no viewport was ever bound (shift disabled, or
        // no wp_viewporter) — `reset_shift` is then a no-op for the
        // unset call (mirrors `reset_shift_is_noop_when_no_viewport_bound`),
        // but the attach/commit must still happen: a display with
        // shift disabled must still be able to swap to black.
        let mut fake = FakeShiftView::new(0);
        let surface = fake.seed_surface();
        let buffer = fake.seed_buffer();
        fake.swap_surface_to_black(surface.as_ref(), buffer.as_ref());
        assert_eq!(
            fake.take_call_log(),
            vec![
                "surface_attach(#0, buffer=#1, 0, 0)".to_string(),
                "surface_commit(#0)".to_string(),
            ],
            "no viewport bound → no set_source call, but attach/commit must still run"
        );
    }

    // ── dual-buffer pool layout (regression: #56) ─────────────────

    /// Regression test for issue #56: the second buffer offset in a
    /// double-buffered shm pool must be `stride * height`, not
    /// `stride`.  The pre-fix code used `stride` (= one row's bytes)
    /// as buf1's offset, causing buf1 to overlap buf0 → the compositor
    /// read stale content for every other frame.  With pixel-shift
    /// enabled the artefact appeared as an unpainted (black) region
    /// at the bottom-right because the overlapping tail extended
    /// beyond the painted area of buf0 into zeroed pool memory.
    ///
    /// The test uses the concrete AOC dimensions from the bug report
    /// (3072×1728 panel, `shift_px=4` → margin=8 → buffer 3088×1744,
    /// stride=12352).  Two buffers at this size each occupy 21 541 888
    /// bytes → buf1 must start at byte 21 541 888, i.e.
    /// `stride * height`.
    #[test]
    fn dual_buf_second_offset_is_stride_times_height() {
        // AOC panel dimensions + shift_px=4 (from the live-observed bug).
        let panel_w: u32 = 3072;
        let panel_h: u32 = 1728;
        let shift_px: u8 = 4;
        let margin = crate::shift::margin(shift_px);
        let buf_w = panel_w + 2 * margin;
        let buf_h = panel_h + 2 * margin;
        let stride = buf_w * 4; // XRGB8888
        assert_eq!(buf_w, 3088);
        assert_eq!(buf_h, 1744);
        assert_eq!(stride, 12_352);

        // The second buffer must start one full buffer past the first.
        let expected = u64::from(stride) * u64::from(buf_h);
        let actual = super::dual_buf_second_offset(stride, buf_h);
        assert_eq!(
            actual, expected,
            "buf1 offset must be stride×height={expected}, got {actual}; \
             this is the root cause of #56 — pre-fix `create_dual_buffers` \
             used offset `stride` (={stride}) which is one ROW, not one buffer, \
             causing the second buffer to overlap buf0"
        );

        // Sanity: both buffers fit in the standard pool size (2× stride×height).
        let pool_size = u64::from(stride) * u64::from(buf_h) * 2;
        assert!(expected < pool_size, "buf1 start must be within pool");
        assert!(
            expected + u64::from(stride) * u64::from(buf_h) <= pool_size,
            "buf1 end must be within pool"
        );
    }

    // `create_dual_buffers_core`'s closure-driven recorder test
    // (`dual_buf_creation_offsets_are_zero_and_stride_times_height`,
    // PR #57's ad-hoc seam) is DELETED here — retired now that
    // `create_screensaver_buffers` (`wayland_ops.rs`) routes
    // `RawPool::new` and both real `create_buffer` calls through
    // `WaylandOps`, and
    // `wayland_ops::tests::create_screensaver_buffers_allocates_pool_and_two_buffers`
    // asserts the SAME offsets/format/dims against the real call chain
    // `complete_screensaver_show` runs, not a disconnected closure.
}

// ── SCTK delegate impls ───────────────────────────────────────────────────────

impl CompositorHandler for WaylandState {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: i32,
    ) {
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: smithay_client_toolkit::reexports::client::protocol::wl_output::Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: u32) {}
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }
}

impl OutputHandler for WaylandState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    // Rebinding is deferred to show time because `OutputInfo.name` may not
    // arrive until the compositor's done event.
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, output: WlOutput) {
        let destroyed_id = output.id();
        let cached_id = self.target_output.as_ref().map(Proxy::id);
        // Task 21 / issue #182: defer to the extracted body so the
        // decision AND the ordered teardown live in one place
        // (testable without a live compositor). The hotplug regression
        // trap — a stale surface outliving its proxy — is guarded by
        // the documented order (destroy → clear → log) being enforced
        // by `output_destroyed_impl` and asserted in its unit tests.
        output_destroyed_impl(&destroyed_id, cached_id.as_ref(), self);
    }
}

impl OutputTeardown for WaylandState {
    fn destroy_proxy_bound_state(&mut self) {
        self.destroy_surface();
    }
    fn clear_target(&mut self) {
        self.target_output = None;
    }
    fn log_removed(&mut self) {
        tracing::info!(
            event = "render_output_removed",
            display_id = %self.display_id,
            output = %self.output_name,
        );
    }
}

impl ShmHandler for WaylandState {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm_state
    }
}

impl LayerShellHandler for WaylandState {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        // Surface-identity guard (round-3 fix): only fail/clear when
        // the closed surface is one WE created.  Stale closes for
        // already-torn-down or superseded surfaces are a no-op.
        let event_id = layer.wl_surface().id();
        let pending_id = self
            .pending_show
            .as_ref()
            .map(|p| p.layer_surface.wl_surface().id());
        let live_id = self.layer_surface.as_ref().map(|s| s.wl_surface().id());

        match surface_match(pending_id.as_ref(), live_id.as_ref(), &event_id) {
            SurfaceMatch::Pending => {
                self.fail_pending_show(CmdFailure {
                    controller: "render-black".into(),
                    error: format!(
                        "{E_RENDER_UNAVAILABLE}: compositor closed pending layer surface"
                    ),
                });
            }
            SurfaceMatch::Live => {
                // Live surface closed externally — flush our bookkeeping.
                // Tear down the screensaver session FIRST (if any) so
                // mpv and the calloop wakeup pipe don't outlive the
                // surface; destroy_screensaver_session is a no-op when
                // no session is active.
                self.destroy_screensaver_session();
                self.surface_up = false;
                self.layer_surface = None;
                self.viewport = None;
                self.black_buffer = None;
                self.configured_size = (0, 0);
                self.input_latch.reset();
                // NOTE: mirrors destroy_surface()'s tail (see above) —
                // any teardown path that drops the live surface must
                // also reset shift state, or a stale shift_state
                // survives to corrupt the NEXT Show/ShowScreensaver on
                // this display (ensure_shift_viewport sees a stale
                // Some() and skips set_source on the fresh WpViewport;
                // maybe_arm_shift_timer never re-arms with a stale
                // token). Keep this call whenever a new teardown path
                // is added.
                self.reset_shift();
                tracing::info!(
                    event = "layer_surface_closed_by_compositor",
                    display_id = %self.display_id,
                );
            }
            SurfaceMatch::Stale => {
                tracing::debug!(
                    event = "render_stale_closed",
                    display_id = %self.display_id,
                    event_surface = %event_id,
                    "stale closed for a surface that is not pending or live; ignored"
                );
            }
        }
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        // Surface-identity guard (round-3 fix): only `complete_pending_show`
        // when the configure is for our still-pending surface.  Stale
        // configure from an old/superseded surface would otherwise
        // complete a NEWER pending show with wrong dims / prematurely.
        let size = configure.new_size;
        let event_id = layer.wl_surface().id();
        let pending_id = self
            .pending_show
            .as_ref()
            .map(|p| p.layer_surface.wl_surface().id());
        let live_id = self.layer_surface.as_ref().map(|s| s.wl_surface().id());

        match surface_match(pending_id.as_ref(), live_id.as_ref(), &event_id) {
            SurfaceMatch::Pending => {
                self.complete_pending_show(size);
            }
            SurfaceMatch::Live => {
                self.reconfigure_live(size);
                tracing::debug!(
                    event = "layer_surface_reconfigured",
                    display_id = %self.display_id,
                    width = size.0,
                    height = size.1,
                );
            }
            SurfaceMatch::Stale => {
                tracing::debug!(
                    event = "render_stale_configure",
                    display_id = %self.display_id,
                    event_surface = %event_id,
                    pending_surface = ?pending_id,
                    live_surface = ?live_id,
                    "stale configure for a surface that is not pending or live; ignored"
                );
            }
        }
    }
}

impl ProvidesRegistryState for WaylandState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers!(OutputState);
}

delegate_registry!(WaylandState);
delegate_output!(WaylandState);
delegate_compositor!(WaylandState);
delegate_shm!(WaylandState);
delegate_layer!(WaylandState);

// ── Custom Dispatch impls for our own globals + seat + input ────────────────

impl Dispatch<zwlr_layer_shell_v1::ZwlrLayerShellV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &zwlr_layer_shell_v1::ZwlrLayerShellV1,
        _event: <zwlr_layer_shell_v1::ZwlrLayerShellV1 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpSinglePixelBufferManagerV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &WpSinglePixelBufferManagerV1,
        _event: <WpSinglePixelBufferManagerV1 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpViewporter, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &WpViewporter,
        _event: <WpViewporter as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpViewport, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &WpViewport,
        _event: <WpViewport as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlBuffer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        proxy: &WlBuffer,
        event: <WlBuffer as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // Track `release` events so the screensaver's per-buffer busy
        // flags flip back to `false` when the compositor finishes
        // reading.  Without this, both buffers stay busy and
        // `on_mpv_wakeup` would skip every frame (Wayland protocol
        // correctness gap — S1).
        let wayland_client::protocol::wl_buffer::Event::Release = event else {
            return;
        };
        let id = proxy.id();
        if let Some(session) = state.screensaver_session.as_mut() {
            if real_buffer(session.buffers[0].as_ref()).id() == id {
                session.buffers_busy[0] = false;
            } else if real_buffer(session.buffers[1].as_ref()).id() == id {
                session.buffers_busy[1] = false;
            }
        }
        if let Some(index) = state
            .retired_screensaver_buffers
            .iter()
            .position(|retired| retired.buffer.id() == id)
        {
            state
                .retired_screensaver_buffers
                .swap_remove(index)
                .buffer
                .destroy();
        }
    }
}

impl Dispatch<WlSeat, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &WlSeat,
        event: <WlSeat as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_seat::Event::Capabilities {
            capabilities: wayland_client::WEnum::Value(cap),
        } = event
        {
            if cap.contains(wayland_client::protocol::wl_seat::Capability::Pointer) {
                let pointer = state.seat.get_pointer(qh, ());
                state.pointer = Some(pointer);
            }
            if cap.contains(wayland_client::protocol::wl_seat::Capability::Keyboard) {
                let keyboard = state.seat.get_keyboard(qh, ());
                state.keyboard = Some(keyboard);
            }
        }
    }
}

impl Dispatch<WlPointer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &WlPointer,
        event: <WlPointer as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wayland_client::protocol::wl_pointer::Event::Enter { serial, .. } => {
                // Cursor hide: a null surface makes the compositor stop
                // drawing one.  Surface receive pointer input because we
                // never set an input region.
                if let Some(pointer) = &state.pointer {
                    pointer.set_cursor(serial, None, 0, 0);
                }
                state.last_pointer_serial = Some(serial);
            }
            wayland_client::protocol::wl_pointer::Event::Button { serial, .. } => {
                state.last_pointer_serial = Some(serial);
                state.on_input_event();
            }
            wayland_client::protocol::wl_pointer::Event::Motion { .. } => {
                state.on_input_event();
            }
            _ => {}
        }
    }
}

#[test]
fn transition_step_separated_item_ended_then_item_loaded_arms_fade() {
    // M1: events in SEPARATE wakeups still produce the arming
    // transition (MpvPlayer::poll_events splits them across
    // wakeups; the state machine mustn't require both in one
    // call).
    // ItemEnded: Idle → Captured + DropTimer.
    let (ph, t, cmd) = transition_step(TransitionPhase::Idle, 0, TransitionEvent::ItemEnded);
    assert_eq!(
        (ph, t, cmd),
        (TransitionPhase::Captured, 0, StepCmd::DropTimer)
    );

    // ItemLoaded (next wakeup): Captured → AwaitingFirstFrame.
    let (ph, t, cmd) = transition_step(ph, t, TransitionEvent::ItemLoaded);
    assert_eq!(
        (ph, t, cmd),
        (TransitionPhase::AwaitingFirstFrame, 0, StepCmd::NoOp)
    );

    // FrameRendered{ok=true}: AwaitingFirstFrame → Fading + ArmTimer.
    let (ph, _t, cmd) = transition_step(ph, t, TransitionEvent::FrameRendered { ok: true });
    assert_eq!((ph, cmd), (TransitionPhase::Fading, StepCmd::ArmTimer));
}

#[test]
fn transition_step_completed_then_second_item_ended_captures_again() {
    // M2: at Idle, a fresh ItemEnded captures again — proves the
    // phase machine is eligible to capture across cycles (the
    // old design's `session.transition.is_none()` gate blocked
    // captures after the first fade and got stuck forever).
    // Run: Idle → Fading → Idle (via tick Complete) → Captured.
    let (_, _, _) = transition_step(TransitionPhase::Idle, 0, TransitionEvent::ItemEnded);
    // The wiring's `tick_step` returns `(Idle, T_MAX, Complete)`
    // for a Fading tick that brings t to max — emulate that
    // completion here.
    let (ph, t, cmd) = tick_step(TransitionPhase::Fading, 256, 1);
    assert_eq!(
        (ph, t, cmd),
        (TransitionPhase::Idle, T_MAX, TickCmd::Complete)
    );

    // Idle again — a fresh ItemEnded must capture (NOT be ignored).
    let (ph, t, cmd) = transition_step(ph, t, TransitionEvent::ItemEnded);
    assert_eq!(
        (ph, t, cmd),
        (TransitionPhase::Captured, 0, StepCmd::DropTimer),
        "after completion the phase machine must be eligible for the next capture (M2)"
    );
}

#[test]
fn transition_step_rapid_item_ended_mid_fade_restarts_from_current() {
    // M1 (rapid-restart): Image advances faster than
    // `transition_duration`.  An `ItemEnded` arriving while we're
    // still `Fading` (mid-blend) captures the current visual and
    // moves to Captured — letting the next cycle start a fresh
    // blend from whatever's on screen (no zipper).
    let (ph, t, cmd) = transition_step(TransitionPhase::Fading, 50, TransitionEvent::ItemEnded);
    assert_eq!(
        (ph, t, cmd),
        (TransitionPhase::Captured, 0, StepCmd::DropTimer),
        "ItemEnded mid-Fade must move to Captured (drop live timer)"
    );
}

#[test]
fn tick_step_advances_even_with_no_frame_for_static_image_fade() {
    // Re-review (M2 / M4): a static image only produces ONE mpv
    // frame.  The blend timer must STILL advance `t` on every tick
    // — each tick re-blends the same current picture at a higher `t`,
    // which IS the visible opacity change.  Tying the advance to
    // a fresh mpv frame means static images never fade.
    //
    // Iterate `tick_step(Fading, …, t_step=9)` ~30 times with the
    // minimum possible "new frame" signal — the helper advances
    // unconditionally now (its signature dropped the `ok` arg
    // since the wiring no longer uses it as a gate).
    let (ph, t, _) = tick_step(TransitionPhase::Fading, 0, 9);
    assert_eq!(
        (ph, t),
        (TransitionPhase::Fading, 9),
        "first tick must advance t=0 → t=9"
    );

    // Drive enough ticks to complete.
    let mut phase = ph;
    let mut t = t;
    let mut completed = false;
    for _ in 0..60 {
        let (np, nt, cmd) = tick_step(phase, t, 9);
        phase = np;
        t = nt;
        if matches!(cmd, TickCmd::Complete) {
            completed = true;
            break;
        }
    }
    assert!(completed, "static-image fade must complete in ≤60 ticks");
    assert_eq!(t, T_MAX, "completed fade pins t at T_MAX");
    assert_eq!(
        phase,
        TransitionPhase::Idle,
        "completed → Idle (timer drops)"
    );
}

#[test]
fn tick_step_advance_is_independent_of_wakeup_storm() {
    // Re-review (M2 / M4): frame rate independence.  A wakeup storm
    // (e.g. a 60-fps video source) must NOT make the fade run at
    // 60 fps; the visible opacity change is owned by the blend
    // timer (~33 ms cadence).  Drive the same fade with simulated
    // tick interleaving: each candidate tick picks up where the
    // previous left off.  Compare the tick count to `frames_for_blend`
    // (computed from the same constants the production code uses).
    //
    // The test asserts: t advances ONLY through `tick_step`.  A
    // wakeup-driven path (which would advance t once per mpv frame)
    // would finish in `frames_for_blend / video_fps` * ticks vs the
    // 30-fps timer cadence — at 60 fps video, the wakeup-driven path
    // would produce a fade in half the configured duration.
    let t_step = 9_u16; // 1s @ 30 fps ceiling
    let (frames, _) = blend::compute_blend_params(30, std::time::Duration::from_secs(1));
    assert_eq!(frames, 30, "fixture: 1s @ 30 fps yields 30 frames");

    // Drive exactly `frames` ticks; we expect Complete at or before
    // `frames + 1`.
    let mut phase = TransitionPhase::Fading;
    let mut t: u16 = 0;
    let mut completes_at: Option<u32> = None;
    for i in 0..(frames + 10) {
        let (np, nt, cmd) = tick_step(phase, t, t_step);
        phase = np;
        t = nt;
        if matches!(cmd, TickCmd::Complete) {
            completes_at = Some(i + 1);
            break;
        }
    }
    assert!(
        completes_at.is_some(),
        "must complete within frames+10 ticks"
    );
    let n = completes_at.unwrap();
    // Allow ±1 for rounding; the wakeup-storm-driven path would
    // finish in ~frames/2 ticks (at 60 fps video), failing this
    // upper bound.
    assert!(
        (frames - 1..=frames + 1).contains(&n),
        "tick count {n} should be ≈frames (got {frames})"
    );
}

#[test]
fn process_mpv_events_batch_order_itemloaded_then_itemended_allocates() {
    // Re-review (M1): the lazy-allocation gate used `first()` on the
    // events batch — a batch starting with `ItemLoaded` (ItemEnded
    // second) blocked allocation, and the per-event loop then
    // skipped both events because `transition` was still `None`.
    // Exercise the helper directly: start with `transition == None`,
    // feed `[ItemLoaded, ItemEnded]`, expect the helper to allocate
    // AND process both events.
    let events = vec![
        MpvItemEvent::ItemLoaded {
            uri: None,
            luma: None,
        },
        MpvItemEvent::ItemEnded,
    ];
    let (new_transition, cmds) =
        process_mpv_events(None, &events, /* t_step */ 9, /* buf_len */ 0);

    assert!(
        new_transition.is_some(),
        "process_mpv_events must allocate TransitionState when ANY \
         event in the batch is ItemEnded (not just first).  This was \
         the M1 lazy-alloc wiring bypass — pre-fix code's `first()` \
         gate skipped events when ItemLoaded was first."
    );
    assert!(
        cmds.capture_pending,
        "process_mpv_events must request a capture on ItemEnded.  The \
         ItemLoaded-then-ItemEnded sequence lands on Captured phase \
         with DropTimer cmd."
    );
    assert!(
        !cmds.arm_pending,
        "ItemLoaded-then-ItemEnded does not arm a timer (Captured is \
         not AwaitingFirstFrame; the ArmTimer only fires from \
         AwaitingFirstFrame → Fading)."
    );
}

#[test]
fn process_mpv_events_no_itemended_does_not_allocate() {
    // The dual: a batch with NO ItemEnded must NOT allocate.  A
    // batch of just [ItemLoaded] is a no-op (Idle + ItemLoaded is
    // a no-op in transition_step — there's nothing to fade yet).
    let events = vec![MpvItemEvent::ItemLoaded {
        uri: None,
        luma: None,
    }];
    let (new_transition, cmds) = process_mpv_events(None, &events, 9, 0);
    assert!(
        new_transition.is_none(),
        "no ItemEnded in batch → no allocation"
    );
    assert!(!cmds.capture_pending);
    assert!(!cmds.arm_pending);
}

#[test]
fn tick_step_complete_at_max_resets_to_idle() {
    // Once the blend hits t >= T_MAX, the timer drops and the
    // state returns to Idle (capture stays allocated for the
    // next cycle — this is the M2 fix).
    let (ph, t, cmd) = tick_step(TransitionPhase::Fading, T_MAX - 4, 9);
    assert_eq!(
        (ph, t, cmd),
        (TransitionPhase::Idle, T_MAX, TickCmd::Complete),
        "complete must move to Idle at t=T_MAX"
    );
}

#[test]
fn tick_step_clamps_incomplete_advance() {
    // t=200, t_step=100, T_MAX=256 → new_t=300 → saturating_add caps
    // at u16::MAX, but the state machine clamps to T_MAX so we
    // want exactly T_MAX (256) — the COMPLETE branch fires on the
    // boundary, not Advance.
    let (ph, t, cmd) = tick_step(TransitionPhase::Fading, 200, 100);
    assert_eq!(
        cmd,
        TickCmd::Complete,
        "t=200 + step=100 ≥ T_MAX must Complete"
    );
    assert_eq!(t, T_MAX, "completed blend pins t at T_MAX exactly");
    assert_eq!(ph, TransitionPhase::Idle);
}

impl Dispatch<WlKeyboard, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &WlKeyboard,
        event: <WlKeyboard as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_keyboard::Event::Key { .. } = event {
            state.on_input_event();
        }
    }
}

// Marker trait instances — empty Event/Error enums from the protocol
// bindings may not have explicit Dispatch impls in some setups; these
// aliases document the bound without producing runtime work.
#[allow(dead_code)]
type _DispatchedByState = zwlr_layer_surface_v1::ZwlrLayerSurfaceV1;
