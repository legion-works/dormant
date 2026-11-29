//! Home Assistant WebSocket probe — authenticates and reads entity state.

use crate::types::ProbeResult;
use dormant_core::config::schema::{Credentials, HaSensorCfg};
use dormant_core::error::E_HA_AUTH;
use dormant_core::types::{SensorId, SensorState};
use dormant_sensors::ha_ws::{Action, HaProtocol};
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

/// Probe all HA-configured sensors.
pub async fn probe_ha_all(
    cfg: &dormant_core::config::Config,
    creds: &Credentials,
) -> Vec<ProbeResult> {
    let mut results = Vec::new();
    for (id, sensor_cfg) in &cfg.sensors {
        if let dormant_core::config::schema::SensorConfig::Ha(ha_cfg) = sensor_cfg {
            results.push(probe_ha_one(id, ha_cfg, creds).await);
        }
    }
    if results.is_empty() {
        results.push(ProbeResult::skip("ha", "no HA sensors configured"));
    }
    results
}

/// Probe a single HA sensor by connecting WebSocket and subscribing.
pub(crate) async fn probe_ha_one(id: &str, cfg: &HaSensorCfg, creds: &Credentials) -> ProbeResult {
    let name = format!("ha {id}");

    let token = match &creds.ha_token {
        Some(t) => t.clone(),
        None => {
            return ProbeResult::fail(name, "no ha_token configured in credentials".to_string());
        }
    };

    // Connect WebSocket.
    let ws_result = tokio_tungstenite::connect_async(&cfg.url).await;
    let (ws_stream, _) = match ws_result {
        Ok(pair) => pair,
        Err(e) => {
            return ProbeResult::fail(name, format!("WebSocket connection failed: {e}"));
        }
    };

    let (mut write, read) = ws_stream.split();
    let mut protocol = HaProtocol::new(token, vec![(SensorId(id.into()), cfg.entity.clone())]);

    let mut read = read;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut found_state: Option<SensorState> = None;
    let mut auth_failure: Option<String> = None;

    while super::before_deadline(tokio::time::Instant::now(), deadline) {
        let timeout = deadline - tokio::time::Instant::now();
        let msg = tokio::time::timeout(timeout, read.next()).await;

        match msg {
            Ok(Some(Ok(Message::Text(text)))) => {
                let actions = protocol.handle_message(&text);
                for action in actions {
                    match action {
                        Action::SendText(out) => {
                            if write.send(Message::Text(out.into())).await.is_err() {
                                return ProbeResult::fail(
                                    name,
                                    "WebSocket write failed".to_string(),
                                );
                            }
                        }
                        Action::Emit(event) => {
                            found_state = Some(event.state);
                        }
                        Action::Fatal(reason) => {
                            auth_failure = Some(reason);
                        }
                        Action::Nothing => {}
                    }
                }
            }
            Ok(Some(Ok(Message::Close(_))) | None) => break,
            Ok(Some(Ok(_))) => {} // ping/pong/binary — ignore
            Ok(Some(Err(e))) => {
                return ProbeResult::fail(name, format!("WebSocket error: {e}"));
            }
            Err(_elapsed) => break, // timeout
        }

        if found_state.is_some() || auth_failure.is_some() {
            break;
        }
    }

    if let Some(state) = found_state {
        classify_state(name, &cfg.entity, state)
    } else if let Some(reason) = auth_failure {
        if reason.contains(E_HA_AUTH) {
            ProbeResult::fail(name, format!("{reason} (check ha_token)"))
        } else {
            ProbeResult::fail(name, reason)
        }
    } else {
        ProbeResult::fail(
            name,
            format!("no state received from entity '{}' within 10s", cfg.entity),
        )
    }
}

fn classify_state(name: impl Into<String>, entity: &str, state: SensorState) -> ProbeResult {
    let name = name.into();
    match state {
        SensorState::Present | SensorState::Absent => {
            let state_str = match state {
                SensorState::Present => "present",
                SensorState::Absent => "absent",
                SensorState::Unavailable => unreachable!(),
            };
            ProbeResult::pass(name, format!("entity '{entity}' reports {state_str}"))
        }
        SensorState::Unavailable => ProbeResult::fail(
            name,
            format!("entity '{entity}' reports unavailable/unknown to HA"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ProbeStatus;
    use serde_json::json;
    use tokio::net::TcpListener;

    async fn probe_loopback_ha(auth_reply: &str, initial_state: Option<&str>) -> ProbeResult {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = HaSensorCfg {
            url: format!("ws://{}/api/websocket", listener.local_addr().unwrap()),
            entity: "binary_sensor.motion".into(),
            kind: dormant_core::config::schema::SensorKind::Presence,
            hold_time: None,
            stale_timeout: None,
        };
        let creds = Credentials {
            ha_token: Some("test-token".into()),
            ..Credentials::default()
        };
        let server = async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(Message::Text(r#"{"type":"auth_required"}"#.into()))
                .await
                .unwrap();
            let auth = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let auth: serde_json::Value = serde_json::from_str(&auth).unwrap();
            assert_eq!(auth, json!({"type": "auth", "access_token": "test-token"}));
            ws.send(Message::Text(auth_reply.into())).await.unwrap();
            if let Some(state) = initial_state {
                let subscribe = ws.next().await.unwrap().unwrap().into_text().unwrap();
                let subscribe: serde_json::Value = serde_json::from_str(&subscribe).unwrap();
                assert_eq!(subscribe["type"], "subscribe_entities");
                assert_eq!(subscribe["entity_ids"], json!([cfg.entity]));
                ws.send(Message::Text(
                    json!({
                        "id": subscribe["id"],
                        "type": "event",
                        "event": {"a": {(&cfg.entity): {"s": state}}},
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            }
            std::future::pending::<()>().await;
        };
        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(5), probe_ha_one("motion", &cfg, &creds)) => {
                result.expect("HA probe must return after a conclusive WebSocket reply")
            }
            () = server => unreachable!(),
        }
    }

    #[tokio::test]
    async fn ha_probe_fails_for_unavailable_entity_from_websocket() {
        let result = probe_loopback_ha(r#"{"type":"auth_ok"}"#, Some("unavailable")).await;

        assert_eq!(result.status, ProbeStatus::Fail, "HA entity is unavailable");
        assert_eq!(
            result.detail,
            "entity 'binary_sensor.motion' reports unavailable/unknown to HA"
        );
    }

    #[tokio::test]
    async fn ha_probe_auth_rejection_tells_operator_to_check_token() {
        let result = probe_loopback_ha(
            r#"{"type":"auth_invalid","message":"Invalid password"}"#,
            None,
        )
        .await;

        assert_eq!(result.status, ProbeStatus::Fail);
        assert!(
            result.detail.ends_with("(check ha_token)"),
            "expected HA token hint, got {}",
            result.detail
        );
    }

    #[tokio::test]
    async fn ha_probe_all_skips_empty_config_and_reports_missing_token() {
        let mut cfg = serde_json::from_str(r#"{"config_version":1}"#).unwrap();
        let creds = Credentials::default();
        let results = probe_ha_all(&cfg, &creds).await;
        assert_eq!(
            results,
            [ProbeResult::skip("ha", "no HA sensors configured")],
            "an empty sensor list must produce one HA skip"
        );

        cfg.sensors.insert(
            "motion".into(),
            serde_json::from_value(json!({
                "type": "ha",
                "url": "ws://127.0.0.1:0/api/websocket",
                "entity": "binary_sensor.motion",
            }))
            .unwrap(),
        );
        let results = probe_ha_all(&cfg, &creds).await;
        assert_eq!(
            results,
            [ProbeResult::fail(
                "ha motion",
                "no ha_token configured in credentials"
            )]
        );
    }

    /// Test that the HA probe's message-handling path works with canned
    /// messages (same pattern as `HaProtocol` tests).
    #[test]
    fn ha_probe_protocol_auth_flow() {
        let mut proto = HaProtocol::new(
            "test_token".into(),
            vec![(
                SensorId("motion".into()),
                "binary_sensor.test_motion".into(),
            )],
        );

        // auth_required → SendText
        let actions = proto.handle_message(r#"{"type":"auth_required"}"#);
        assert_eq!(actions.len(), 1);
        assert!(matches!(&actions[0], Action::SendText(_)));

        // auth_ok → SendText (subscribe)
        let actions = proto.handle_message(r#"{"type":"auth_ok"}"#);
        assert_eq!(actions.len(), 1);
        assert!(matches!(&actions[0], Action::SendText(_)));

        // result success → Nothing
        let actions = proto.handle_message(r#"{"id":1,"type":"result","success":true}"#);
        assert_eq!(actions, vec![Action::Nothing]);

        // event with "on" state → Emit Present
        let actions = proto.handle_message(
            r#"{"id":2,"type":"event","event":{"a":{"binary_sensor.test_motion":{"s":"on"}}}}"#,
        );
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::Emit(event) => {
                assert_eq!(event.sensor_id, SensorId("motion".into()));
                assert_eq!(event.state, SensorState::Present);
            }
            other => panic!("expected Emit, got {other:?}"),
        }
    }

    #[test]
    fn ha_probe_protocol_auth_failure() {
        let mut proto = HaProtocol::new(
            "bad_token".into(),
            vec![(
                SensorId("motion".into()),
                "binary_sensor.test_motion".into(),
            )],
        );

        let _ = proto.handle_message(r#"{"type":"auth_required"}"#);

        let actions =
            proto.handle_message(r#"{"type":"auth_invalid","message":"Invalid password"}"#);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::Fatal(msg) => {
                assert!(
                    msg.contains(E_HA_AUTH),
                    "fatal message should contain E_HA_AUTH: {msg}"
                );
                assert!(msg.contains("Invalid password"));
            }
            other => panic!("expected Fatal, got {other:?}"),
        }
    }

    #[test]
    fn ha_probe_classifies_all_states() {
        let unavailable = classify_state(
            "ha motion",
            "binary_sensor.motion",
            SensorState::Unavailable,
        );
        assert_eq!(unavailable.status, crate::types::ProbeStatus::Fail);
        assert!(unavailable.detail.contains("binary_sensor.motion"));
        assert!(unavailable.detail.contains("unavailable"));

        let present = classify_state("ha motion", "binary_sensor.motion", SensorState::Present);
        assert_eq!(present.status, crate::types::ProbeStatus::Pass);

        let absent = classify_state("ha motion", "binary_sensor.motion", SensorState::Absent);
        assert_eq!(absent.status, crate::types::ProbeStatus::Pass);
    }
}
