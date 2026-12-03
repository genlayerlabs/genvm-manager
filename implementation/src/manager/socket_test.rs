use super::*;
use std::sync::Arc;

fn test_frame(method: Methods, request_id: u64, text: &str) -> Frame {
    Frame {
        method,
        request_id,
        payload: text.as_bytes().to_vec(),
    }
}

fn decode_written_message(message: &Message) -> (u16, u64, Vec<u8>) {
    let Message::Binary(body) = message else {
        panic!("expected binary websocket message");
    };
    let method = u16::from_be_bytes(body[..2].try_into().unwrap());
    let request_id = u64::from_be_bytes(body[2..HEADER_LEN].try_into().unwrap());
    (method, request_id, body[HEADER_LEN..].to_vec())
}

fn test_writer(
    cap: usize,
) -> (
    Writer,
    tokio::sync::mpsc::Receiver<Frame>,
    tokio::sync::mpsc::Receiver<Frame>,
) {
    let (control, control_rx) = tokio::sync::mpsc::channel(cap);
    let (artifact, artifact_rx) = tokio::sync::mpsc::channel(cap);
    (Writer { control, artifact }, control_rx, artifact_rx)
}

fn started_event(id: u64) -> run::Event {
    run::Event::Started {
        genvm_id: run::GenVMId(id),
        host_genvm_id: None,
    }
}

fn terminal_event(id: u64) -> run::Event {
    run::Event::FailedToStart {
        genvm_id: run::GenVMId(id),
        host_genvm_id: None,
        error: "failed".to_owned(),
    }
}

#[test]
fn finished_event_encodes_consumed_result_as_bytes() {
    let expected = vec![0, 1, 2, 255];
    let payload = EventPayload::Finished(Box::new(FinishedPayload {
        genvm_id: run::GenVMId(1),
        host_genvm_id: None,
        cause: "exited".to_owned(),
        reason: Some("cgroup_oom_kill".to_owned()),
        memory_peak_bytes: Some(32 << 20),
        exit_code: Some(0),
        consumed_result: Some(expected.clone().into()),
        metrics: serde_json::Value::Null,
        finished_at: "2026-08-06T00:00:00Z".to_owned(),
        version_major: 0,
        version_minor: 3,
        artifact_sizes: ArtifactSizesPayload {
            stdout: 0,
            stderr: 0,
            genvm_log: 0,
        },
    }));

    let encoded = calldata::encode_obj(&payload);
    let calldata::Value::Map(event) = calldata::decode_obj(&encoded).unwrap() else {
        panic!("expected event map");
    };
    let Some(calldata::Value::Map(finished)) = event.get("finished") else {
        panic!("expected finished event");
    };
    assert_eq!(
        finished.get("consumed_result"),
        Some(&calldata::Value::Bytes(expected))
    );
    assert_eq!(
        finished.get("reason"),
        Some(&calldata::Value::Str("cgroup_oom_kill".to_owned()))
    );
    assert_eq!(
        finished.get("memory_peak_bytes"),
        Some(&calldata::to_value(&(32u64 << 20)))
    );
}

#[test]
fn finished_omits_cgroup_fields_without_a_leaf() {
    let payload = event_payload(run::Event::Finished {
        genvm_id: run::GenVMId(1),
        host_genvm_id: None,
        cause: run::FinishCause::Exited,
        reason: None,
        memory_peak_bytes: None,
        exit_code: Some(0),
        consumed_result: None,
        metrics: serde_json::Value::Null,
        finished_at: jiff::Timestamp::now(),
        version_major: 0,
        version_minor: 4,
        artifact_sizes: run::ArtifactSizes {
            stdout: 0,
            stderr: 0,
            genvm_log: 0,
        },
    });
    let calldata::Value::Map(event) = calldata::to_value(&payload) else {
        panic!("expected event map");
    };
    let Some(calldata::Value::Map(finished)) = event.get("finished") else {
        panic!("expected finished event");
    };
    assert_eq!(finished.get("reason"), None);
    assert_eq!(finished.get("memory_peak_bytes"), None);
}

#[tokio::test]
async fn writer_drains_control_before_artifacts() {
    let written = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let sink = Box::pin(futures_util::sink::unfold(
        written.clone(),
        |written, message| async move {
            written.lock().await.push(message);
            Ok::<_, std::convert::Infallible>(written)
        },
    ));
    let (control_tx, control_rx) = tokio::sync::mpsc::channel(8);
    let (artifact_tx, artifact_rx) = tokio::sync::mpsc::channel(8);

    artifact_tx
        .send(test_frame(Methods::GetArtifact, 1, "artifact-1"))
        .await
        .unwrap();
    artifact_tx
        .send(test_frame(Methods::GetArtifact, 2, "artifact-2"))
        .await
        .unwrap();
    control_tx
        .send(test_frame(Methods::Event, 0, "event"))
        .await
        .unwrap();
    let writer = tokio::spawn(writer_loop(sink, control_rx, artifact_rx));

    let first = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            if let Some(message) = written.lock().await.first().cloned() {
                return message;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let (_, request_id, payload) = decode_written_message(&first);
    assert_eq!(request_id, 0);
    assert_eq!(payload, b"event");

    drop(control_tx);
    drop(artifact_tx);
    writer.await.unwrap().unwrap();
}

#[tokio::test]
async fn full_control_queue_does_not_kill_the_subscription() {
    let (writer, mut control_rx, _artifact_rx) = test_writer(1);
    let (events, events_rx) = tokio::sync::watch::channel(run::Snapshot::Queued {
        genvm_id: run::GenVMId(1),
        host_genvm_id: None,
    });

    // Occupy the capacity-1 control queue, so the forwarder's send cannot land
    // until the peer reads. A stalled client's connection looks exactly like
    // this from the manager's side.
    writer
        .control
        .try_send(test_frame(Methods::Event, 99, "occupier"))
        .unwrap();
    let forwarder = tokio::spawn(forward_events(writer.clone(), events_rx));

    events.send_replace(run::Snapshot::Event(started_event(1)));
    // Let the forwarder reach its send and find the queue full.
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }

    let occupier = control_rx.recv().await.expect("occupier frame");
    assert_eq!(occupier.request_id, 99);

    // The queue has room again, so the event must still reach the writer. A
    // subscription that silently died while the connection lives on is the bug.
    let event = tokio::time::timeout(std::time::Duration::from_secs(1), control_rx.recv())
        .await
        .expect("event never delivered: subscription died silently")
        .expect("control channel closed instead of delivering the event");
    assert_eq!(event.method, Methods::Event);

    // And the subscription must still be live afterwards, not merely have
    // survived long enough to flush one frame.
    events.send_replace(run::Snapshot::Event(started_event(2)));
    let next = tokio::time::timeout(std::time::Duration::from_secs(1), control_rx.recv())
        .await
        .expect("subscription stopped forwarding after the queue drained")
        .expect("control channel closed instead of delivering the event");
    assert_eq!(next.method, Methods::Event);
    forwarder.abort();
}

#[tokio::test]
async fn closed_connection_ends_the_forwarder() {
    let (writer, control_rx, _artifact_rx) = test_writer(1);
    let (events, events_rx) = tokio::sync::watch::channel(run::Snapshot::Queued {
        genvm_id: run::GenVMId(1),
        host_genvm_id: None,
    });
    let forwarder = tokio::spawn(forward_events(writer, events_rx));

    drop(control_rx);
    events.send_replace(run::Snapshot::Event(started_event(1)));

    tokio::time::timeout(std::time::Duration::from_secs(1), forwarder)
        .await
        .expect("forwarder must exit once the connection is gone")
        .unwrap();
}

#[tokio::test]
async fn terminal_event_ends_the_forwarder() {
    let (writer, mut control_rx, _artifact_rx) = test_writer(1);
    let (events, events_rx) = tokio::sync::watch::channel(run::Snapshot::Queued {
        genvm_id: run::GenVMId(1),
        host_genvm_id: None,
    });
    let forwarder = tokio::spawn(forward_events(writer, events_rx));
    let terminal = terminal_event(1);
    let expected = event_frame(terminal.clone());

    events.send_replace(run::Snapshot::Event(terminal));

    let event = tokio::time::timeout(std::time::Duration::from_secs(1), control_rx.recv())
        .await
        .expect("terminal event was not delivered")
        .expect("control channel closed instead of delivering the terminal event");
    assert_eq!(event.method, expected.method);
    assert_eq!(event.payload, expected.payload);
    tokio::time::timeout(std::time::Duration::from_secs(1), forwarder)
        .await
        .expect("forwarder must exit after a terminal event")
        .unwrap();
}

#[tokio::test]
async fn coalescing_keeps_the_terminal_event() {
    let (writer, mut control_rx, _artifact_rx) = test_writer(1);
    let (events, events_rx) = tokio::sync::watch::channel(run::Snapshot::Queued {
        genvm_id: run::GenVMId(1),
        host_genvm_id: None,
    });
    let terminal = terminal_event(1);
    let expected = event_frame(terminal.clone());

    events.send_replace(run::Snapshot::Event(started_event(1)));
    events.send_replace(run::Snapshot::Event(terminal));
    let forwarder = tokio::spawn(forward_events(writer, events_rx));

    let event = tokio::time::timeout(std::time::Duration::from_secs(1), control_rx.recv())
        .await
        .expect("coalesced terminal event was not delivered")
        .expect("control channel closed instead of delivering the terminal event");
    assert_eq!(event.method, expected.method);
    assert_eq!(event.payload, expected.payload);
    tokio::time::timeout(std::time::Duration::from_secs(1), forwarder)
        .await
        .expect("forwarder must exit after the coalesced terminal event")
        .unwrap();
}

const FORKS_SCHEDULE: &str = r#"{
    "forks": { "line": {}, "line/fix": { "requires": ["line"] } },
    "networks": { "net": { "forks": { "line": "always", "line/fix": "2025-01-01T00:00:00Z" } } }
}"#;

fn get_forks_payload(network: &str, timestamp: &str, network_hash: &[u8]) -> Vec<u8> {
    calldata::encode_obj(&calldata::Value::Map(
        [(
            "get_forks".to_owned(),
            calldata::Value::Map(
                [
                    (
                        "network".to_owned(),
                        calldata::Value::Str(network.to_owned()),
                    ),
                    (
                        "timestamp".to_owned(),
                        calldata::Value::Str(timestamp.to_owned()),
                    ),
                    (
                        "network_hash".to_owned(),
                        calldata::Value::Bytes(network_hash.to_vec()),
                    ),
                ]
                .into(),
            ),
        )]
        .into(),
    ))
}

fn get_forks(schedule: &chainforks::Schedule, payload: &[u8]) -> (Methods, calldata::Value) {
    let frame = get_forks_frame(schedule, 7, payload);
    assert_eq!(frame.request_id, 7);
    (frame.method, calldata::decode_obj(&frame.payload).unwrap())
}

fn error_code(reply: &calldata::Value) -> (u8, String) {
    let calldata::Value::Map(reply) = reply else {
        panic!("expected error map, got {reply:?}");
    };
    let (Some(calldata::Value::Number(code)), Some(calldata::Value::Str(message))) =
        (reply.get("code"), reply.get("message"))
    else {
        panic!("malformed error {reply:?}");
    };
    (u8::try_from(code).unwrap(), message.clone())
}

#[test]
fn get_forks_answers_every_scheduled_fork_at_the_timestamp() {
    let schedule = chainforks::Schedule::parse(FORKS_SCHEDULE).unwrap();
    let hash = schedule.networks["net"].hash;

    for (timestamp, fix) in [
        ("2024-12-31T23:59:59Z", false),
        ("2025-01-01T00:00:00Z", true),
        ("2025-01-01T09:00:00+09:00", true),
    ] {
        let (method, reply) = get_forks(&schedule, &get_forks_payload("net", timestamp, &hash));
        assert_eq!(method, Methods::GetForks, "{reply:?}");
        let expected = calldata::Value::Map(
            [(
                "forks".to_owned(),
                calldata::Value::Map(
                    [
                        ("line".to_owned(), calldata::Value::Bool(true)),
                        ("line/fix".to_owned(), calldata::Value::Bool(fix)),
                    ]
                    .into(),
                ),
            )]
            .into(),
        );
        assert_eq!(reply, expected, "{timestamp}");
    }
}

#[test]
fn get_forks_rejects_an_unknown_or_empty_network() {
    let schedule = chainforks::Schedule::parse(FORKS_SCHEDULE).unwrap();
    let hash = schedule.networks["net"].hash;

    for network in ["other", ""] {
        let (method, reply) = get_forks(
            &schedule,
            &get_forks_payload(network, "2025-01-01T00:00:00Z", &hash),
        );
        assert_eq!(method, Methods::Error);
        let (code, message) = error_code(&reply);
        assert_eq!(code, Errors::UnknownNetwork.value());
        assert!(message.contains(&format!("`{network}`")), "{message}");
    }
}

#[test]
fn get_forks_rejects_a_foreign_schedule_hash() {
    let schedule = chainforks::Schedule::parse(FORKS_SCHEDULE).unwrap();
    let hash = schedule.networks["net"].hash;
    let foreign = [0xab; 32];

    let (method, reply) = get_forks(
        &schedule,
        &get_forks_payload("net", "2025-01-01T00:00:00Z", &foreign),
    );
    assert_eq!(method, Methods::Error);
    let (code, message) = error_code(&reply);
    assert_eq!(code, Errors::ChainforksMismatch.value());
    assert!(message.contains("`net`"), "{message}");
    assert!(message.contains(&hex::encode(hash)), "{message}");
    assert!(message.contains(&hex::encode(foreign)), "{message}");
}

#[test]
fn get_forks_rejects_a_malformed_payload() {
    let schedule = chainforks::Schedule::parse(FORKS_SCHEDULE).unwrap();
    let hash = schedule.networks["net"].hash;

    for payload in [
        b"not calldata".to_vec(),
        get_forks_payload("net", "2025-01-01T00:00:00Z", &hash[..31]),
        get_forks_payload("net", "2025-01-01", &hash),
        calldata::encode_obj(&calldata::Value::Map(
            [(
                "get_forks".to_owned(),
                calldata::Value::Map(Default::default()),
            )]
            .into(),
        )),
    ] {
        let (method, reply) = get_forks(&schedule, &payload);
        assert_eq!(method, Methods::Error);
        assert_eq!(
            error_code(&reply).0,
            Errors::MalformedFrame.value(),
            "{reply:?}"
        );
    }
}

fn run_payload(edit: impl FnOnce(&mut calldata::Map<calldata::Value>)) -> Vec<u8> {
    let req: run::Request = serde_json::from_value(serde_json::json!({
        "selector": genvm_modules_interfaces::ExecutorSelector::MajorOverride { major: 0 },
        "message": genvm_modules_interfaces::MessageData {
            contract_address: calldata::Address::from([1; 20]),
            sender_address: calldata::Address::from([2; 20]),
            origin_address: calldata::Address::from([2; 20]),
            signer_address: calldata::Address::from([2; 20]),
            chain_id: 0.into(),
            value: 0.into(),
            transaction_timestamp: jiff::Timestamp::UNIX_EPOCH,
        },
        "create2": genvm_modules_interfaces::Create2Data {
            deployer: calldata::Address::from([0; 20]),
            code_hash: [0; 32],
        },
        "is_sync": false,
        "bucket_totals": {},
        "host_data": "",
        "host": "",
        "calldata": [],
        "initial_time_units_allocation": 0,
    }))
    .unwrap();
    let calldata::Value::Map(mut req) = calldata::to_value(&req) else {
        unreachable!("a request encodes as a map");
    };
    edit(&mut req);
    calldata::encode_obj(&calldata::Value::Map(
        [("run".to_owned(), calldata::Value::Map(req))].into(),
    ))
}

#[test]
fn run_ignores_the_keys_older_hosts_send() {
    let expected = calldata::to_value(&decode_run_payload(&run_payload(|_| {})).unwrap());
    let legacy = run_payload(|req| {
        req.insert(
            "timestamp".to_owned(),
            calldata::Value::Str("2024-11-26T06:42:42.424242Z".to_owned()),
        );
        let Some(calldata::Value::Map(message)) = req.get_mut("message") else {
            unreachable!("message encodes as a map");
        };
        message.insert("is_init".to_owned(), calldata::Value::Bool(true));
    });
    assert_eq!(
        calldata::to_value(&decode_run_payload(&legacy).unwrap()),
        expected
    );
}

#[test]
fn run_decodes_an_optional_cgroup() {
    use crate::manager::cgroup::{CgroupMode, CgroupRequest};

    let absent = run_payload(|req| {
        req.remove("cgroup");
    });
    assert_eq!(decode_run_payload(&absent).unwrap().cgroup, None);
    let null = run_payload(|req| {
        req.insert("cgroup".to_owned(), calldata::Value::Null);
    });
    assert_eq!(decode_run_payload(&null).unwrap().cgroup, None);

    let with_cgroup = |fields: &[(&str, calldata::Value)]| {
        run_payload(|req| {
            let mut cgroup = calldata::Map::new();
            for (key, value) in fields {
                cgroup.insert((*key).to_owned(), value.clone());
            }
            req.insert("cgroup".to_owned(), calldata::Value::Map(cgroup));
        })
    };
    let str = |s: &str| calldata::Value::Str(s.to_owned());

    let full = with_cgroup(&[
        ("path", str("/sys/fs/cgroup/genvm/misc")),
        ("mode", str("leaf")),
        ("margin", str("5/4")),
    ]);
    let expected = CgroupRequest {
        path: "/sys/fs/cgroup/genvm/misc".to_owned(),
        mode: CgroupMode::Leaf,
        margin: Some("5/4".parse().unwrap()),
        memory_max: None,
    };
    assert_eq!(
        decode_run_payload(&full).unwrap().cgroup.as_ref(),
        Some(&expected)
    );
    let exact = with_cgroup(&[
        ("path", str("/sys/fs/cgroup/genvm/misc")),
        ("mode", str("leaf")),
        ("memory_max", calldata::to_value(&(256u64 << 20))),
    ]);
    let exact = decode_run_payload(&exact).unwrap().cgroup.unwrap();
    assert_eq!((exact.margin, exact.memory_max), (None, Some(256 << 20)));
    for value in [expected, exact] {
        assert_eq!(
            calldata::from_value::<CgroupRequest>(calldata::to_value(&value)).unwrap(),
            value
        );
    }

    let minimal = with_cgroup(&[
        ("path", str("/sys/fs/cgroup/genvm/duty")),
        ("mode", str("as_is")),
    ]);
    let cgroup = decode_run_payload(&minimal).unwrap().cgroup.unwrap();
    assert_eq!(cgroup.mode, CgroupMode::AsIs);
    assert_eq!((cgroup.margin, cgroup.memory_max), (None, None));

    for invalid in [
        with_cgroup(&[("path", str("/sys/fs/cgroup/x")), ("mode", str("none"))]),
        with_cgroup(&[("mode", str("leaf"))]),
        with_cgroup(&[
            ("path", str("/sys/fs/cgroup/x")),
            ("mode", str("leaf")),
            ("margin", str("0")),
        ]),
        with_cgroup(&[
            ("path", str("/sys/fs/cgroup/x")),
            ("mode", str("leaf")),
            ("margin", str("1.5")),
        ]),
        with_cgroup(&[
            ("path", str("/sys/fs/cgroup/x")),
            ("mode", str("as_is")),
            ("priority", str("duty")),
        ]),
        // The score is a field of the run, not of its cgroup
        with_cgroup(&[
            ("path", str("/sys/fs/cgroup/x")),
            ("mode", str("as_is")),
            ("oom_score_adj", calldata::to_value(&-500i16)),
        ]),
    ] {
        assert!(decode_run_payload(&invalid).is_err());
    }
}

#[test]
fn run_decodes_an_optional_oom_score_adj() {
    let absent = run_payload(|req| {
        req.remove("oom_score_adj");
    });
    assert_eq!(decode_run_payload(&absent).unwrap().oom_score_adj, None);
    let null = run_payload(|req| {
        req.insert("oom_score_adj".to_owned(), calldata::Value::Null);
    });
    assert_eq!(decode_run_payload(&null).unwrap().oom_score_adj, None);
    let set = run_payload(|req| {
        req.insert("oom_score_adj".to_owned(), calldata::to_value(&-500i16));
    });
    assert_eq!(decode_run_payload(&set).unwrap().oom_score_adj, Some(-500));
    let too_wide = run_payload(|req| {
        req.insert("oom_score_adj".to_owned(), calldata::to_value(&40000i32));
    });
    assert!(decode_run_payload(&too_wide).is_err());
}

#[test]
fn run_rejects_other_unknown_keys() {
    let payload = run_payload(|req| {
        req.insert("is_init".to_owned(), calldata::Value::Bool(true));
    });
    let Err(err) = decode_run_payload(&payload) else {
        panic!("a top-level is_init decoded");
    };
    assert!(err.to_string().contains("unknown field `is_init`"), "{err}");
}
