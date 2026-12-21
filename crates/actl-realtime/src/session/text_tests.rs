use super::*;
use std::{
    net::{TcpListener, TcpStream},
    path::Path,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Suite {
    version: u8,
    scenarios: Vec<Scenario>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scenario {
    id: String,
    initial_state: String,
    turns: Vec<Turn>,
    expect: Expected,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Turn {
    text: String,
    #[serde(default)]
    tools: Vec<Call>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    name: String,
    result: Outcome,
    page: Option<String>,
    on_dispatched_text: Option<String>,
}

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    LaunchRequested,
    Observed,
    Delivered,
    Cancelled,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Expected {
    Page { page: String },
    CancelledWithoutDelivery,
    DistinctTextTurns,
}

fn provider(
    mut socket: WebSocket<TcpStream>,
    input: mpsc::Sender<Result<String, String>>,
    turns: Vec<Turn>,
    dispatched: mpsc::Receiver<String>,
) -> Result<Vec<Value>, String> {
    let mut responses = Vec::new();
    let mut index = 0;
    for turn in turns {
        input
            .send(Ok(turn.text.clone()))
            .map_err(|err| err.to_string())?;
        let message = read_json(&mut socket)?;
        if message["item"]["content"][0]["text"] != turn.text {
            return Err("submitted text did not reach the provider".into());
        }
        expect_event(&mut socket, "response.create")?;
        let cancelled = turn
            .tools
            .last()
            .is_some_and(|call| call.result == Outcome::Cancelled);
        for call in turn.tools {
            let id = format!("call-{index}");
            index += 1;
            send_event(
                &mut socket,
                json!({"type":"response.function_call_arguments.done",
                "name":call.name,"call_id":id,"arguments":"{}"}),
            )?;
            if let Some(text) = &call.on_dispatched_text {
                if dispatched
                    .recv_timeout(Duration::from_secs(4))
                    .map_err(|err| err.to_string())?
                    != id
                {
                    return Err(format!("unexpected dispatch before {id}"));
                }
                input
                    .send(Ok(text.clone()))
                    .map_err(|err| err.to_string())?;
                expect_event(&mut socket, "response.cancel")?;
            }
            send_event(
                &mut socket,
                json!({"type":"response.done","response":{
                    "status":if call.result == Outcome::Cancelled {"cancelled"} else {"completed"}
                }}),
            )?;
            let event = read_json(&mut socket)?;
            if event["item"]["call_id"] != id {
                return Err(format!("missing output for {id}"));
            }
            let output = event["item"]["output"]
                .as_str()
                .ok_or("missing tool result")?;
            let output: Value = serde_json::from_str(output).map_err(|err| err.to_string())?;
            let expected = match call.result {
                Outcome::LaunchRequested => output["status"] == "launch_requested",
                Outcome::Observed => {
                    output["verified"] == true && output["page"] == json!(call.page)
                }
                Outcome::Delivered => output["status"] == "delivered",
                Outcome::Cancelled => output["code"] == "ABORTED",
            };
            if !expected {
                return Err(format!("unexpected tool result for {id}: {output}"));
            }
            responses.push(json!({"tool_call_id":id,"tool":call.name,"result":output}));
            if call.result != Outcome::Cancelled {
                expect_event(&mut socket, "response.create")?;
            }
        }
        // Cancellation already ended the current response.
        if !cancelled {
            send_event(
                &mut socket,
                json!({"type":"response.done","response":{"status":"completed"}}),
            )?;
        }
    }
    drop(input);
    let _ = read_json(&mut socket);
    Ok(responses)
}

fn expect_event(socket: &mut WebSocket<TcpStream>, expected: &str) -> Result<(), String> {
    let event = read_json(socket)?;
    if event["type"] != expected {
        return Err(format!("expected {expected}, got {}", event["type"]));
    }
    Ok(())
}

#[test]
fn audit_requires_postcondition_evidence_after_delivery() {
    let events = [
        json!({"kind":"tool_result","status":"verified","seq":1,"links":{"tool_call_id":"inspect"}}),
        json!({"kind":"tool_result","status":"delivered","seq":2,"data":{
            "tool":"actl_interact","status":"delivered","dispatch_to_settled_ms":4
        }}),
        json!({"kind":"response","status":"done","seq":3}),
    ];
    let results =
        [json!({"tool_call_id":"inspect","result":{"verified":true,"page":"settings-apps"}})];
    assert_eq!(
        assert_audit(
            &Expected::Page {
                page: "settings-apps".into()
            },
            &events,
            &results
        ),
        Err("target page verification did not follow delivery")
    );
}

fn dispatch(calls: Vec<Call>, dispatched: mpsc::Sender<String>) -> FixtureDispatch {
    Box::new(move |event| {
        let id = event["call_id"]
            .as_str()
            .expect("fixture call_id must be text");
        let index: usize = id.strip_prefix("call-").unwrap().parse().unwrap();
        let call = calls[index].clone();
        assert_eq!(event["name"], call.name);
        let tool = window_actions::action(&call.name).expect("unsupported fixture tool");
        let dispatched = dispatched.clone();
        let call_id = id.to_owned();
        Some(notepad::PendingWrite::spawn(
            id,
            tool,
            None,
            move |cancel| match call.result {
                Outcome::LaunchRequested => json!({"ok":true,"status":"launch_requested"}),
                Outcome::Observed => json!({"ok":true,"verified":true,"page":call.page}),
                Outcome::Delivered => json!({"ok":true,"status":"delivered"}),
                Outcome::Cancelled => {
                    dispatched.send(call_id).unwrap();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !cancel.load(Ordering::Acquire) && Instant::now() < deadline {
                        std::thread::park_timeout(Duration::from_millis(5));
                    }
                    if cancel.load(Ordering::Acquire) {
                        notepad::rejected("ABORTED")
                    } else {
                        json!({"ok":true,"status":"delivered"})
                    }
                }
            },
        ))
    })
}

fn run_scenario(root: &Path, source: &str, version: u8, scenario: Scenario) -> Result<(), String> {
    let id = &scenario.id;
    let run_id = actl_core::new_snapshot_id();
    let output_dir = root
        .join("target/realtime-scenarios")
        .join(id)
        .join(&run_id);
    fs::create_dir_all(&output_dir).unwrap();
    fs::write(output_dir.join("scenario.yml"), source).unwrap();
    let mut display = RealtimeDisplayPublisher::new("fixture");
    display.paths = actl_core::state::SignalPaths::at(&output_dir);
    let session_id = display.session_id().to_owned();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (sender, receiver) = mpsc::channel();
    let (notify, dispatched) = mpsc::channel();
    let calls: Vec<_> = scenario
        .turns
        .iter()
        .flat_map(|turn| &turn.tools)
        .cloned()
        .collect();
    let private_text: Vec<_> = scenario
        .turns
        .iter()
        .map(|turn| turn.text.clone())
        .chain(
            calls
                .iter()
                .filter_map(|call| call.on_dispatched_text.clone()),
        )
        .collect();
    let call_count = calls.len() as u64;
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(6)))
            .unwrap();
        provider(
            tungstenite::accept(stream).unwrap(),
            sender,
            scenario.turns,
            dispatched,
        )
    });
    let (mut socket, _) = tungstenite::connect(format!("ws://{address}")).unwrap();
    set_read_timeout(&mut socket, Duration::from_millis(20)).unwrap();
    let session = SessionResources {
        text_input: Some(receiver),
        fixture_dispatch: Some(dispatch(calls, notify)),
        ..SessionResources::default()
    };
    let handled = serve(&mut socket, None, Some(&mut display), session, None, None);
    drop(socket);
    let responses = server
        .join()
        .map_err(|_| "fixture provider panicked".to_owned())
        .and_then(|result| result);
    drop(display);
    let audit = fs::read_to_string(output_dir.join("realtime-events.jsonl")).unwrap_or_default();
    let events: Vec<Value> = audit
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let asserted = (|| {
        let responses = responses.as_ref().map_err(String::as_str)?;
        if handled.as_ref().map_err(String::as_str)? != &call_count {
            return Err("tool call count did not match the scenario");
        }
        assert_audit(&scenario.expect, &events, responses)?;
        if private_text.iter().any(|text| audit.contains(text)) {
            return Err("user input was written to the audit");
        }
        Ok(())
    })();
    let metrics = measurements(&events);
    let report = json!({
        "scenario_version":version,"scenario_id":id,"run_id":run_id,"session_id":session_id,
        "mode":"simulated","model":"fixture","initial_state":scenario.initial_state,
        "passed":asserted.is_ok(),"error":asserted.as_ref().err(),
        "tool_calls_handled":handled.as_ref().ok(),"tool_results":responses.as_ref().ok(),
        "metrics":metrics
    });
    let path = output_dir.join("report.json");
    fs::write(&path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    eprintln!("{id}: {}", path.display());
    asserted.map_err(|err| format!("{id}: {err} ({})", path.display()))
}

fn measurements(events: &[Value]) -> Value {
    let first_tool = events
        .iter()
        .find(|e| e["kind"] == "tool_call" && e["status"] == "queued");
    let results: Vec<_> = events
        .iter()
        .filter(|e| e["kind"] == "tool_result" && e["status"] != "sent")
        .collect();
    let delivered = results.iter().position(|e| {
        e["status"] == "delivered"
            && e["data"]["tool"] == interaction::INTERACT
            && e["data"]["status"] == "delivered"
    });
    let delivery_to_verified_ms = delivered.and_then(|index| {
        let elapsed = results[index]["elapsed_ms"].as_u64()?;
        let verified = results[(index + 1)..]
            .iter()
            .find(|e| e["status"] == "verified")?;
        verified["elapsed_ms"].as_u64()?.checked_sub(elapsed)
    });
    json!({
        "text_to_first_tool_ms":first_tool.and_then(|e| e["data"]["text_to_tool_call_ms"].as_u64()),
        "delivery_to_verified_ms":delivery_to_verified_ms,
        "tools":results.iter().map(|e| json!({
            "tool_call_id":e["links"]["tool_call_id"], "tool":e["data"]["tool"],
            "status":e["status"], "elapsed_ms":e["elapsed_ms"],
            "dispatch_to_settled_ms":e["data"]["dispatch_to_settled_ms"],
            "cancel_to_settled_ms":e["data"]["cancel_to_settled_ms"],
        })).collect::<Vec<_>>()
    })
}

fn assert_audit(
    expected: &Expected,
    events: &[Value],
    responses: &[Value],
) -> Result<(), &'static str> {
    let inputs: Vec<_> = events
        .iter()
        .filter(|e| e["kind"] == "text_input")
        .collect();
    let first_tool = events
        .iter()
        .find(|e| e["kind"] == "tool_call" && e["status"] == "queued");
    if let Some(first_tool) = first_tool
        && (inputs
            .first()
            .is_none_or(|input| input["links"]["text_id"] != first_tool["links"]["text_id"])
            || !first_tool["data"]["text_to_tool_call_ms"].is_u64())
    {
        return Err("first tool was not timed against the submitted text");
    }
    match expected {
        Expected::Page { page } => {
            let id = responses
                .last()
                .filter(|tool| {
                    tool["result"]["page"] == *page && tool["result"]["verified"] == true
                })
                .map(|response| &response["tool_call_id"])
                .ok_or("expected page was not observed")?;
            let delivery = events
                .iter()
                .find(|e| {
                    e["kind"] == "tool_result"
                        && e["data"]["tool"] == interaction::INTERACT
                        && e["data"]["status"] == "delivered"
                        && e["data"]["dispatch_to_settled_ms"].is_u64()
                })
                .ok_or("no timed click delivery")?;
            if !events.iter().any(|e| {
                e["kind"] == "tool_result"
                    && e["status"] == "verified"
                    && &e["links"]["tool_call_id"] == id
                    && e["seq"].as_u64() > delivery["seq"].as_u64()
            }) {
                return Err("target page verification did not follow delivery");
            }
        }
        Expected::CancelledWithoutDelivery => {
            let stop = events
                .iter()
                .find(|e| e["kind"] == "text_stop")
                .ok_or("no local text stop")?;
            let cancelled = events
                .iter()
                .find(|e| {
                    e["kind"] == "tool_result"
                        && e["status"] == "cancelled"
                        && e["data"]["cancel_to_settled_ms"].is_u64()
                })
                .ok_or("no timed cancellation")?;
            if !events.iter().any(|e| {
                e["kind"] == "tool_call"
                    && e["status"] == "dispatched"
                    && e["links"]["tool_call_id"] == cancelled["links"]["tool_call_id"]
                    && e["seq"].as_u64() < stop["seq"].as_u64()
            }) || events
                .iter()
                .any(|e| e["kind"] == "tool_result" && e["status"] == "delivered")
            {
                return Err("stop did not cancel a dispatched action before delivery");
            }
        }
        Expected::DistinctTextTurns => {
            let ids: std::collections::HashSet<_> = inputs
                .iter()
                .filter_map(|e| e["links"]["text_id"].as_str())
                .collect();
            if inputs.len() < 2 || ids.len() != inputs.len() {
                return Err("text turns did not have distinct audit identities");
            }
        }
    }
    Ok(())
}

#[test]
fn yaml_scenarios() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files: Vec<_> = fs::read_dir(root.join("fixtures/realtime"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("yml" | "yaml")
            )
        })
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no Realtime scenarios found");
    let mut ids = std::collections::HashSet::new();
    let mut failures = Vec::new();
    for path in files {
        let source = fs::read_to_string(&path).unwrap();
        let suite: Suite = serde_saphyr::from_str(&source)
            .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        assert_eq!(suite.version, 1, "{}", path.display());
        assert!(!suite.scenarios.is_empty(), "{}", path.display());
        for scenario in suite.scenarios {
            let id = &scenario.id;
            assert!(
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                    && ids.insert(id.clone()),
                "{}: invalid or duplicate scenario id {id}",
                path.display()
            );
            assert!(
                !scenario.initial_state.trim().is_empty() && !scenario.turns.is_empty(),
                "{id}"
            );
            for (turn_index, turn) in scenario.turns.iter().enumerate() {
                assert!(
                    !turn.text.trim().is_empty() && !intake::stop_requested(&turn.text),
                    "{id}"
                );
                for (call_index, call) in turn.tools.iter().enumerate() {
                    assert!(
                        window_actions::action(&call.name).is_some(),
                        "{id}: {}",
                        call.name
                    );
                    match (call.result, call.on_dispatched_text.as_deref()) {
                        (Outcome::Cancelled, Some(text)) => assert!(
                            intake::stop_requested(text)
                                && turn_index + 1 == scenario.turns.len()
                                && call_index + 1 == turn.tools.len(),
                            "{id}: a local stop must end the scenario"
                        ),
                        (Outcome::Cancelled, None) | (_, Some(_)) => {
                            panic!("{id}: on_dispatched_text is required only for cancelled calls")
                        }
                        (_, None) => {}
                    }
                }
            }
            if let Err(error) = run_scenario(&root, &source, suite.version, scenario) {
                failures.push(error);
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
