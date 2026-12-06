//! User-activity inhibitor.
//!
//! Selects an idle source (Wayland `ext_idle_notifier_v1` or `DBus`
//! `GetSessionIdleTime` poll) and publishes per-rule inhibition into the rules
//! engine via [`ControlMsg::SetInhibited`]. The source is chosen from
//! `daemon.idle_source` — `"auto"` (default) prefers Wayland when available,
//! `"wayland"` or `"dbus"` force one path.
//!
//! ## Fail-toward-normal-blanking
//!
//! If the idle source is unreachable or errors, the inhibitor treats the user
//! as **inactive** — a broken idle probe must never wedge displays awake; the
//! sensor/zone layer still guards actual presence.

use std::time::Duration;

use dormant_core::config::IdleTimeUnit;
use dormant_core::rules::ControlMsg;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

// Re-export ActivityRule from idle_source (single source of truth).
pub use crate::idle_source::ActivityRule;

/// Spawn the activity-inhibitor poller.
///
/// Returns `None` (spawning nothing) when no rule declares `user-activity`.
#[must_use]
#[allow(clippy::too_many_arguments)]
// `filtered_tx` is consumed only by the Linux/macOS filtered-source arm; on
// other targets that arm is cfg'd out, so the parameter looks unconsumed.
// Taking it by reference instead would change the signature for the
// platforms that DO move it.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    allow(
        clippy::needless_pass_by_value,
        reason = "consumed by the filtered-source arm, which is cfg'd out here"
    )
)]
pub fn spawn(
    rules: Vec<ActivityRule>,
    poll_interval: Duration,
    idlesrc: dormant_core::config::IdleSource,
    unit: IdleTimeUnit,
    macos_guard_cfg: crate::macos_idle::MacosIdleGuardConfig,
    idle_tx: Option<crate::idle_observation::IdleObservationTx>,
    input_filter: &dormant_core::config::InputFilterConfig,
    filtered_tx: crate::filtered_activity::FilteredActivityTx,
    ctl: mpsc::Sender<ControlMsg>,
    cancel: CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if !rules.is_empty()
        && let Some(filtered) =
            crate::idle_source::create_filtered_source(input_filter, poll_interval)
    {
        let stock_rules = rules.clone();
        let stock_idle_tx = idle_tx.clone();
        let stock_factory: crate::filtered_activity::StockIdleFactory =
            std::sync::Arc::new(move || {
                crate::idle_source::create_source(
                    idlesrc,
                    stock_rules.clone(),
                    poll_interval,
                    unit,
                    macos_guard_cfg,
                    stock_idle_tx.clone(),
                )
            });
        let supervisor = crate::filtered_activity::InputAuthoritySupervisor::new(
            filtered,
            stock_factory,
            rules,
            poll_interval,
            idle_tx,
            filtered_tx,
            ctl,
        );
        return Some(tokio::spawn(supervisor.run(cancel)));
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    if !input_filter.ignore_devices.is_empty() {
        tracing::warn!(
            event = "input_filter_unavailable",
            reason = "input device filtering is not available on this platform",
        );
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = filtered_tx;

    let source = crate::idle_source::create_source(
        idlesrc,
        rules,
        poll_interval,
        unit,
        macos_guard_cfg,
        idle_tx,
    )?;
    Some(tokio::spawn(async move { source.run(ctl, cancel).await }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dormant_core::config::{IdleSource, InputFilterConfig};

    #[tokio::test]
    async fn activity_inhibitor_with_no_rules_does_not_spawn_even_with_filter() {
        let (ctl, _messages) = mpsc::channel(1);
        let (filtered_tx, _filtered_rx) = crate::filtered_activity::filtered_activity_channel();
        let task = spawn(
            Vec::new(),
            Duration::from_millis(100),
            IdleSource::Dbus,
            IdleTimeUnit::Ms,
            crate::macos_idle::MacosIdleGuardConfig::default(),
            None,
            &InputFilterConfig {
                ignore_devices: vec!["jiggler".into()],
            },
            filtered_tx,
            ctl,
            CancellationToken::new(),
        );
        assert!(
            task.is_none(),
            "input filtering alone must not spawn the activity inhibitor"
        );
    }

    #[tokio::test]
    async fn activity_inhibitor_spawns_a_task_for_a_declared_rule() {
        let (ctl, _messages) = mpsc::channel(1);
        let (filtered_tx, _filtered_rx) = crate::filtered_activity::filtered_activity_channel();
        let task = spawn(
            vec![ActivityRule {
                blank_when_idle: false,
                rule: dormant_core::types::RuleId("panel".into()),
                idle_threshold: Duration::from_secs(1),
            }],
            Duration::from_millis(100),
            IdleSource::Dbus,
            IdleTimeUnit::Ms,
            crate::macos_idle::MacosIdleGuardConfig::default(),
            None,
            &InputFilterConfig::default(),
            filtered_tx,
            ctl,
            CancellationToken::new(),
        )
        .expect("an activity rule must spawn its idle source");
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }
}
