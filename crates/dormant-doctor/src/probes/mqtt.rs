//! MQTT sensor probe — connects to the broker and subscribes to topic.

use crate::types::ProbeResult;
use dormant_core::config::schema::{Credentials, MqttCredential, MqttSensorCfg};
use dormant_core::mqtt::parse_broker_url;
use dormant_core::types::SensorState;
use dormant_sensors::mqtt::{macos_local_network_hint, parse_payload};
use rumqttc::mqttbytes::v4::SubscribeReasonCode;
use rumqttc::{AsyncClient, MqttOptions, QoS};
use std::time::Duration;

// ── Public API ───────────────────────────────────────────────────────────────────

/// Probe all MQTT-configured sensors.
pub async fn probe_mqtt_all(
    cfg: &dormant_core::config::Config,
    creds: &Credentials,
) -> Vec<ProbeResult> {
    let mut results = Vec::new();
    for (id, sensor_cfg) in &cfg.sensors {
        if let dormant_core::config::schema::SensorConfig::Mqtt(mqtt_cfg) = sensor_cfg {
            results.push(probe_mqtt_one(id, mqtt_cfg, creds).await);
        }
    }
    if results.is_empty() {
        results.push(ProbeResult::skip("mqtt", "no MQTT sensors configured"));
    }
    results
}

/// Probe a single MQTT sensor by subscribing to its topic.
pub(crate) async fn probe_mqtt_one(
    id: &str,
    cfg: &MqttSensorCfg,
    creds: &Credentials,
) -> ProbeResult {
    let name = format!("mqtt {id}");

    let (mqttopts, _username) = match probe_options(id, cfg, creds) {
        Ok(pair) => pair,
        Err(detail) => {
            return ProbeResult::fail(name, detail);
        }
    };
    let (client, mut eventloop) = AsyncClient::new(mqttopts, 100);

    // Subscribe to the sensor topic.
    if let Err(e) = client.subscribe(&cfg.topic, QoS::AtLeastOnce).await {
        return ProbeResult::fail(name, format!("subscribe failed: {e}"));
    }

    // Wait up to 10s for a live message, retaining any parseable broker value
    // so a retained-only topic is reported distinctly after the window.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut found: Option<(SensorState, bool)> = None;
    let mut broker_connected = false;
    // Track the credential lookup result for auth-failure detail.
    let credential_lookup = creds.mqtt.get(&cfg.broker_url);

    while super::before_deadline(tokio::time::Instant::now(), deadline) {
        let timeout = deadline - tokio::time::Instant::now();
        let result = tokio::time::timeout(timeout, eventloop.poll()).await;

        match result {
            Ok(Ok(rumqttc::Event::Incoming(rumqttc::Packet::Publish(publish)))) => {
                if let Some(observed) = observe_publish(cfg, &publish) {
                    let live = !observed.1;
                    found = Some(observed);
                    // A retained value arrives immediately on subscribe and
                    // says nothing about whether the topic is still
                    // publishing, so keep waiting for a live one; a live
                    // message is conclusive and ends the window early.
                    if live {
                        break;
                    }
                }
            }
            Ok(Ok(rumqttc::Event::Incoming(rumqttc::Packet::ConnAck(_)))) => {
                broker_connected = true;
            }
            Ok(Ok(rumqttc::Event::Incoming(rumqttc::Packet::SubAck(suback))))
                if !suback
                    .return_codes
                    .iter()
                    .all(|code| matches!(code, SubscribeReasonCode::Success(_))) =>
            {
                let _ = client.disconnect().await;
                return ProbeResult::fail(
                    name,
                    format!("broker refused subscription to '{}'", cfg.topic),
                );
            }
            Ok(Ok(_)) => {} // Ignore other packets.
            Ok(Err(e)) => {
                // rumqttc does not re-export ConnectReturnCode, so we
                // check the Display output for the NotAuthorized reason
                // code to produce a more actionable diagnostic.
                let err_msg = e.to_string();
                if err_msg.contains("NotAuthorized") {
                    let _ = client.disconnect().await;
                    return ProbeResult::fail(
                        name,
                        not_authorized_detail(&cfg.broker_url, credential_lookup),
                    );
                }
                return broker_connection_failure(name, &e, cfg!(target_os = "macos"));
            }
            Err(_elapsed) => break, // timeout
        }
    }

    let _ = client.disconnect().await;

    classify(name, &cfg.topic, found, broker_connected)
}

// ── Pure helpers — testable without a broker ─────────────────────────────────────

fn broker_connection_failure(
    name: String,
    error: &rumqttc::ConnectionError,
    is_macos: bool,
) -> ProbeResult {
    let detail = format!("broker connection error: {error}");
    if let rumqttc::ConnectionError::Io(io_error) = error
        && let Some(hint) = macos_local_network_hint(is_macos, io_error)
    {
        return ProbeResult::fail(name, format!("{detail}. {hint}"));
    }
    ProbeResult::fail(name, detail)
}

/// Map one incoming publish to `(state, was_retained)`.
///
/// Split out from the poll loop so a test can prove the `retain` flag is
/// actually read off the wire. [`classify`] alone cannot: it is handed the
/// flag, so a caller that hardcoded it would leave every classification test
/// green while restoring the exact bug this probe was fixed for — a retained
/// ghost reported as a healthy sensor.
fn observe_publish(
    cfg: &MqttSensorCfg,
    publish: &rumqttc::mqttbytes::v4::Publish,
) -> Option<(SensorState, bool)> {
    parse_payload(cfg, &publish.payload).map(|state| (state, publish.retain))
}

fn classify(
    name: impl Into<String>,
    topic: &str,
    found: Option<(SensorState, bool)>,
    broker_connected: bool,
) -> ProbeResult {
    let name = name.into();
    match found {
        Some((state, false)) => ProbeResult::pass(
            name,
            format!(
                "topic '{topic}' reports {} (observed live)",
                state_label(state)
            ),
        ),
        Some((state, true)) => ProbeResult::skip(
            name,
            format!(
                "topic '{topic}' has retained value '{}' but nothing was published during the 10s probe window — if this on-change sensor has no heartbeat, the daemon will mark it stale after stale_timeout; state may be stable",
                state_label(state),
            ),
        ),
        None if broker_connected => ProbeResult::skip(
            name,
            format!(
                "no message in 10s on '{topic}' — on-change sensors are quiet when state is stable; not a failure"
            ),
        ),
        None => ProbeResult::fail(
            name,
            "broker connection failed (no CONNACK received)".to_string(),
        ),
    }
}

fn state_label(state: SensorState) -> &'static str {
    match state {
        SensorState::Present => "present",
        SensorState::Absent => "absent",
        SensorState::Unavailable => "unavailable",
    }
}

/// Build `MqttOptions` for a doctor probe, applying credentials when
/// `creds.mqtt` has an entry keyed by the exact `cfg.broker_url`.
///
/// Returns the options and the credential that was applied (if any), so
/// tests can assert credential application without inspecting opaque
/// `MqttOptions` internals.
fn probe_options(
    id: &str,
    cfg: &MqttSensorCfg,
    creds: &Credentials,
) -> Result<(MqttOptions, Option<MqttCredential>), String> {
    let (host, port) = parse_broker_url(&cfg.broker_url)
        .map_err(|e| format!("invalid broker_url {:?}: {e}", cfg.broker_url))?;
    let client_id = format!("dormant-doctor-{id}-{}", std::process::id());
    let mut mqttopts = MqttOptions::new(&client_id, host, port);
    mqttopts.set_clean_session(true);

    let applied = creds.mqtt.get(&cfg.broker_url).cloned();
    if let Some(ref cred) = applied {
        mqttopts.set_credentials(cred.username.clone(), cred.password.clone());
    }

    Ok((mqttopts, applied))
}

/// Build the detail string for a `NotAuthorized` connection failure.
///
/// When no credential entry matched the broker URL, the message tells the
/// operator exactly which key to add.  When credentials *were* supplied,
/// the message names the rejected user so the operator can check the password.
fn not_authorized_detail(broker_url: &str, credential: Option<&MqttCredential>) -> String {
    match credential {
        Some(cred) => format!("authentication rejected for user '{}'", cred.username),
        None => format!(
            "broker requires auth and no credentials entry matches '{broker_url}' \
             — add [mqtt.\"{broker_url}\"] to credentials.toml"
        ),
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ProbeStatus;
    use indexmap::IndexMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    #[test]
    fn broker_connection_failure_has_no_hint_off_macos() {
        let error = rumqttc::ConnectionError::Io(std::io::Error::from_raw_os_error(65));
        let result = broker_connection_failure("mqtt desk".into(), &error, false);
        assert_eq!(result.status, crate::types::ProbeStatus::Fail);
        assert_eq!(result.detail, format!("broker connection error: {error}"));
    }

    #[test]
    fn broker_connection_failure_includes_macos_local_network_hint() {
        let error = rumqttc::ConnectionError::Io(std::io::Error::from_raw_os_error(65));
        let result = broker_connection_failure("mqtt desk".into(), &error, true);
        assert_eq!(result.status, crate::types::ProbeStatus::Fail);
        assert!(
            result
                .detail
                .starts_with(&format!("broker connection error: {error}"))
        );
        assert!(
            result
                .detail
                .contains("System Settings → Privacy & Security → Local Network"),
            "missing Local Network instructions: {}",
            result.detail
        );
    }

    fn test_creds(mqtt_entries: IndexMap<String, MqttCredential>) -> Credentials {
        Credentials {
            ha_token: None,
            samsung: IndexMap::new(),
            mqtt: mqtt_entries,
        }
    }

    fn test_mqtt_cfg(broker_url: impl Into<String>) -> MqttSensorCfg {
        MqttSensorCfg {
            broker_url: broker_url.into(),
            topic: "sensors/test".into(),
            field: "/occupancy".into(),
            payload_on: None,
            payload_off: None,
            kind: dormant_core::config::schema::SensorKind::Presence,
            hold_time: None,
            stale_timeout: None,
            availability_topic: None,
            availability_payload_online: "online".into(),
            availability_payload_offline: "offline".into(),
        }
    }

    async fn read_mqtt_request(stream: &mut TcpStream, header: u8) -> std::io::Result<Vec<u8>> {
        let actual = stream.read_u8().await?;
        if actual != header {
            return Err(std::io::Error::other(format!(
                "expected MQTT header {header:#04x}, got {actual:#04x}"
            )));
        }
        let size = stream.read_u8().await?;
        let mut body = vec![0; usize::from(size)];
        stream.read_exact(&mut body).await?;
        Ok(body)
    }

    async fn probe_loopback_broker(suback_code: u8, publishes: &[(bool, &str)]) -> ProbeResult {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = test_mqtt_cfg(format!("mqtt://{}", listener.local_addr().unwrap()));
        let broker = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_mqtt_request(&mut stream, 0x10).await.unwrap();
            stream.write_all(&[0x20, 2, 0, 0]).await.unwrap();
            let subscribe = read_mqtt_request(&mut stream, 0x82).await.unwrap();
            let [id_high, id_low] = subscribe[..2].try_into().unwrap();
            let mut response = vec![0x90, 3, id_high, id_low, suback_code];
            for &(retained, payload) in publishes {
                let topic = cfg.topic.as_bytes();
                let topic_len = u16::try_from(topic.len()).unwrap().to_be_bytes();
                let body_len = u8::try_from(2 + topic.len() + payload.len()).unwrap();
                response.extend([0x30 | u8::from(retained), body_len]);
                response.extend(topic_len);
                response.extend(topic);
                response.extend(payload.as_bytes());
            }
            stream.write_all(&response).await.unwrap();
            std::future::pending::<()>().await;
        };

        let creds = Credentials::default();
        tokio::select! {
            result = probe_mqtt_one("desk", &cfg, &creds) => result,
            () = broker => unreachable!(),
        }
    }

    #[tokio::test]
    async fn mqtt_refused_subscription_fails_the_probe() {
        let result = probe_loopback_broker(0x80, &[]).await;

        assert_eq!(
            result.status,
            ProbeStatus::Fail,
            "a broker refusal must not look like a quiet sensor: {}",
            result.detail
        );
        assert_eq!(
            result.detail,
            "broker refused subscription to 'sensors/test'"
        );
    }

    #[tokio::test]
    async fn mqtt_retained_only_topic_is_not_a_pass() {
        let result = probe_loopback_broker(1, &[(true, r#"{"occupancy":"OFF"}"#)]).await;

        assert_eq!(
            result.status,
            ProbeStatus::Skip,
            "retained data is not live"
        );
        assert!(result.detail.contains("retained value 'absent'"));
    }

    #[tokio::test]
    async fn mqtt_live_publish_supersedes_retained_state() {
        let result = probe_loopback_broker(
            1,
            &[
                (true, r#"{"occupancy":"OFF"}"#),
                (false, r#"{"occupancy":"ON"}"#),
            ],
        )
        .await;

        assert_eq!(result.status, ProbeStatus::Pass, "live publish must pass");
        assert!(result.detail.contains("present (observed live)"));
    }

    #[tokio::test]
    async fn mqtt_probe_all_skips_empty_config_and_reports_bad_broker() {
        use dormant_core::config::schema::{Config, SensorConfig};

        let mut cfg: Config = serde_json::from_str(r#"{"config_version":1}"#).unwrap();
        let creds = Credentials::default();
        let results = probe_mqtt_all(&cfg, &creds).await;
        assert_eq!(
            results,
            [ProbeResult::skip("mqtt", "no MQTT sensors configured")],
            "an empty sensor list must produce one MQTT skip"
        );

        cfg.sensors
            .insert("desk".into(), SensorConfig::Mqtt(test_mqtt_cfg("mqtt://")));
        let results = probe_mqtt_all(&cfg, &creds).await;
        assert_eq!(
            results.len(),
            1,
            "only the configured sensor must be reported"
        );
        assert_eq!(results[0].name, "mqtt desk");
        assert_eq!(results[0].status, ProbeStatus::Fail);
        assert!(results[0].detail.contains("invalid broker_url"));
    }

    // ── classify ───────────────────────────────────────────────────────────────

    /// Build a `Publish` the way rumqttc hands one to the poll loop.
    fn publish_with(payload: &str, retain: bool) -> rumqttc::mqttbytes::v4::Publish {
        let mut publish = rumqttc::mqttbytes::v4::Publish::new(
            "sensors/test",
            rumqttc::QoS::AtLeastOnce,
            payload.as_bytes().to_vec(),
        );
        publish.retain = retain;
        publish
    }

    /// The wiring test `classify` cannot be: it proves the probe reads
    /// `publish.retain` off the wire rather than assuming a value. Hardcoding
    /// the flag at that call site leaves every `classify_*` test green while
    /// restoring the original defect, so this is the assertion that pins it.
    #[test]
    fn observe_publish_reports_the_wire_retain_flag() {
        let cfg = test_mqtt_cfg("mqtt://127.0.0.1:1883");

        // test_mqtt_cfg leaves payload_on/off unset, so the probe is in JSON
        // mode against the "/occupancy" pointer.
        let retained = observe_publish(&cfg, &publish_with(r#"{"occupancy":"ON"}"#, true))
            .expect("a parseable payload should be observed");
        assert!(retained.1, "a retained publish must be reported retained");

        let live = observe_publish(&cfg, &publish_with(r#"{"occupancy":"ON"}"#, false))
            .expect("a parseable payload should be observed");
        assert!(!live.1, "a live publish must be reported live");

        assert_eq!(
            retained.0, live.0,
            "the retain flag must not change the parsed state"
        );
    }

    #[test]
    fn observe_publish_ignores_an_unparsable_payload() {
        let cfg = test_mqtt_cfg("mqtt://127.0.0.1:1883");
        assert!(observe_publish(&cfg, &publish_with(r#"{"occupancy":"maybe"}"#, false)).is_none());
    }

    // ── classify ──────────────────────────────────────────────────────────

    #[test]
    fn classify_live_message_passes_as_observed_live() {
        let result = classify(
            "mqtt desk",
            "sensors/desk",
            Some((SensorState::Present, false)),
            true,
        );

        assert_eq!(result.status, crate::types::ProbeStatus::Pass);
        assert_eq!(
            result.detail,
            "topic 'sensors/desk' reports present (observed live)"
        );
    }

    #[test]
    fn classify_retained_only_message_skips_with_staleness_warning() {
        let result = classify(
            "mqtt desk",
            "sensors/desk",
            Some((SensorState::Absent, true)),
            true,
        );

        assert_eq!(result.status, crate::types::ProbeStatus::Skip);
        assert!(result.detail.contains("retained value 'absent'"));
        assert!(
            result
                .detail
                .contains("nothing was published during the 10s probe window")
        );
        assert!(
            result
                .detail
                .contains("daemon will mark it stale after stale_timeout")
        );
    }

    #[test]
    fn classify_no_message_with_connected_broker_skips() {
        let result = classify("mqtt desk", "sensors/desk", None, true);

        assert_eq!(result.status, crate::types::ProbeStatus::Skip);
        assert_eq!(
            result.detail,
            "no message in 10s on 'sensors/desk' — on-change sensors are quiet when state is stable; not a failure"
        );
    }

    #[test]
    fn classify_no_message_without_connected_broker_fails() {
        let result = classify("mqtt desk", "sensors/desk", None, false);

        assert_eq!(result.status, crate::types::ProbeStatus::Fail);
        assert_eq!(
            result.detail,
            "broker connection failed (no CONNACK received)"
        );
    }

    // ── parse_broker_url ──────────────────────────────────────────────────────

    #[test]
    fn parse_broker_url_tcp() {
        let (host, port) = parse_broker_url("tcp://mqtt.local:1883").expect("valid URL must parse");
        assert_eq!(host, "mqtt.local");
        assert_eq!(port, 1883);
    }

    #[test]
    fn parse_broker_url_plain() {
        let (host, port) = parse_broker_url("127.0.0.1:1883").expect("valid URL must parse");
        assert_eq!(host, "127.0.0.1");
        assert_eq!(port, 1883);
    }

    #[test]
    fn parse_broker_url_default_port() {
        let (host, port) = parse_broker_url("mqtt.local").expect("host-only URL must parse");
        assert_eq!(host, "mqtt.local");
        assert_eq!(port, 1883);
    }

    // ── probe_options ─────────────────────────────────────────────────────────

    #[test]
    fn probe_options_applies_credentials_when_present() {
        let broker = "tcp://192.0.2.5:1883";
        let cfg = test_mqtt_cfg(broker);
        let creds = test_creds(IndexMap::from([(
            broker.into(),
            MqttCredential {
                username: "icetea".into(),
                password: "secret".into(),
            },
        )]));

        let (opts, applied) = probe_options("desk", &cfg, &creds).expect("valid URL must parse");

        assert!(applied.is_some(), "credentials should be applied");
        assert_eq!(applied.unwrap().username, "icetea");
        // Verify via rumqttc's credentials getter that options carry the creds.
        assert!(
            opts.credentials().is_some(),
            "MqttOptions should carry credentials"
        );
        // rumqttc 0.25 returns a `Login` struct here; 0.24 returned a tuple.
        let login = opts.credentials().unwrap();
        assert_eq!(login.username, "icetea");
        assert_eq!(login.password, "secret");
    }

    #[test]
    fn probe_options_does_not_apply_credentials_when_absent() {
        let broker = "tcp://192.0.2.5:1883";
        let cfg = test_mqtt_cfg(broker);
        let creds = test_creds(IndexMap::new());

        let (opts, applied) = probe_options("desk", &cfg, &creds).expect("valid URL must parse");

        assert!(applied.is_none(), "no credentials should be applied");
        assert!(
            opts.credentials().is_none(),
            "MqttOptions should have no credentials"
        );
    }

    #[test]
    fn probe_options_ignores_non_matching_broker_url() {
        let cfg = test_mqtt_cfg("tcp://192.0.2.5:1883");
        let creds = test_creds(IndexMap::from([(
            "tcp://other-broker:1883".into(),
            MqttCredential {
                username: "someone".into(),
                password: "else".into(),
            },
        )]));

        let (opts, applied) = probe_options("desk", &cfg, &creds).expect("valid URL must parse");

        assert!(applied.is_none());
        assert!(opts.credentials().is_none());
    }

    // ── not_authorized_detail ─────────────────────────────────────────────────

    #[test]
    fn not_authorized_detail_no_matching_entry() {
        let detail = not_authorized_detail("tcp://192.0.2.5:1883", None);
        assert!(
            detail.contains("broker requires auth and no credentials entry matches"),
            "detail should contain the grep-stable prefix; got: {detail}"
        );
        assert!(
            detail.contains("tcp://192.0.2.5:1883"),
            "detail should name the broker URL; got: {detail}"
        );
        assert!(
            detail.contains("add [mqtt.\"tcp://192.0.2.5:1883\"]"),
            "detail should include actionable fix; got: {detail}"
        );
    }

    #[test]
    fn not_authorized_detail_rejected_credentials() {
        let cred = MqttCredential {
            username: "icetea".into(),
            password: "wrong".into(),
        };
        let detail = not_authorized_detail("tcp://192.0.2.5:1883", Some(&cred));
        assert_eq!(detail, "authentication rejected for user 'icetea'");
    }
}
