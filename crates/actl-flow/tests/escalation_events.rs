//! 升级事件留痕接线:升级点 → typed 事件(docs/06 §7.9 增补面)。
//!
//! 断言三件事:升级点落的事件分类正确(读侧/写侧分家)、非升级面不产事件、
//! 流水 append-only 往返与上限如实报告。

use actl_core::escalation::{EscalationEvent, EscalationKind};
use actl_core::{CtlError, ErrorCode};
use actl_flow::{engine::*, store::Store, *};
use std::cell::RefCell;

/// 升级事件测试宿主:可编程失败 + 事件记录。
struct EscalationHost {
    calls: Vec<String>,
    events: RefCell<Vec<EscalationEvent>>,
    fail_with: Option<ErrorCode>,
    read_only: fn(&Invocation) -> bool,
}

impl Host for EscalationHost {
    fn execute(&mut self, call: &Invocation) -> Result<(), CtlError> {
        self.calls.push(call.command.clone());
        match self.fail_with {
            Some(code) => Err(CtlError::new(code, "injected failure")),
            None => Ok(()),
        }
    }
    fn read_only(&self, call: &Invocation) -> bool {
        (self.read_only)(call)
    }
    fn stopped(&self) -> bool {
        false
    }
    fn publish(&mut self, _: &Run) {}
    fn record_escalation(&mut self, event: &EscalationEvent) {
        self.events.borrow_mut().push(event.clone());
    }
}

fn plan_with(run_call: &str) -> Plan {
    parse(&format!(
        "version: 1\nname: EscalationProbe\nsteps:\n - id: w1\n   title: W\n   run: {run_call}\n"
    ))
    .expect("plan parses")
}

fn setup(plan: &Plan) -> (std::path::PathBuf, Store, Run) {
    let root = std::env::temp_dir().join(format!(
        "flow-escalation-{}",
        actl_core::snapshot::new_snapshot_id()
    ));
    let store = Store::at(&root, "test").expect("store");
    let run = store.create(plan, "test").expect("run registered");
    (root, store, run)
}

fn write_only(_call: &Invocation) -> bool {
    false
}

fn read_only_command(call: &Invocation) -> bool {
    call.command == "snapshot"
}

#[test]
fn a_failed_write_is_recorded_as_an_uncertain_write() {
    let plan = plan_with("{command: write, args: [--app, myapp]}");
    let (root, store, mut run) = setup(&plan);
    let mut host = EscalationHost {
        calls: Vec::new(),
        events: RefCell::new(Vec::new()),
        fail_with: Some(ErrorCode::AssertionFailed),
        read_only: write_only,
    };
    execute(&plan, &mut run, &store, &mut host, None, None).expect("run ends");
    assert_eq!(run.status, Status::Paused);
    let events = host.events.borrow();
    assert_eq!(events.len(), 1, "one upgrade point, one event");
    let card = &events[0].card;
    assert_eq!(card.kind, EscalationKind::UncertainWrite);
    assert!(!card.read_only);
    assert!(card.side_effect_possible);
    assert!(card.declared_escalates, "the plan pauses for a human");
    assert!(!card.route_defect, "a first failure is not a route defect");
    assert!(
        card.options.iter().any(|option| option.duplicate_risk),
        "retrying a possibly-applied write must disclose the duplicate risk"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_failed_read_is_recorded_as_an_observation_transient() {
    let plan = plan_with("{command: snapshot}");
    let (root, store, mut run) = setup(&plan);
    let mut host = EscalationHost {
        calls: Vec::new(),
        events: RefCell::new(Vec::new()),
        fail_with: Some(ErrorCode::StaleRef),
        read_only: read_only_command,
    };
    execute(&plan, &mut run, &store, &mut host, None, None).expect("run ends");
    assert_eq!(run.status, Status::Paused);
    let events = host.events.borrow();
    assert_eq!(events.len(), 1);
    let card = &events[0].card;
    assert_eq!(card.kind, EscalationKind::ObservationTransient);
    assert!(card.read_only);
    assert!(!card.side_effect_possible);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_completed_run_records_no_escalation() {
    let plan = plan_with("{command: snapshot}");
    let (root, store, mut run) = setup(&plan);
    let mut host = EscalationHost {
        calls: Vec::new(),
        events: RefCell::new(Vec::new()),
        fail_with: None,
        read_only: read_only_command,
    };
    execute(&plan, &mut run, &store, &mut host, None, None).expect("run ends");
    assert_eq!(run.status, Status::Completed);
    assert!(
        host.events.borrow().is_empty(),
        "a clean run must not pollute the escalation corpus"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn the_ledger_round_trips_and_reports_the_cap_instead_of_truncating() {
    let plan = plan_with("{command: snapshot}");
    let (root, store, mut run) = setup(&plan);
    let mut host = EscalationHost {
        calls: Vec::new(),
        events: RefCell::new(Vec::new()),
        fail_with: None,
        read_only: read_only_command,
    };
    execute(&plan, &mut run, &store, &mut host, None, None).expect("run ends");

    let event = EscalationEvent::from_card(
        &actl_core::escalation::build_card(&actl_core::escalation::CardInput {
            run_id: "run-1",
            step_id: "w1",
            phase: "run",
            kind: EscalationKind::ObservationTransient,
            reason: "observation_failed",
            error_code: Some(ErrorCode::Timeout),
            attempt: 1,
            ctx: actl_core::escalation::StepContext {
                read_only: true,
                ..actl_core::escalation::StepContext::default()
            },
            declared_escalates: true,
            route_defect: false,
        })
        .expect("card builds"),
        1_700_000_000_000,
    );
    assert!(store.append_escalation(&event).expect("append"));
    let events = store.read_escalations().expect("read");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].card.card_id, event.card.card_id);
    assert_eq!(events[0].ts_ms, 1_700_000_000_000);

    // 上限:到达后如实报告"未记录",不静默截断既有行。
    for _ in 1..actl_flow::store::ESCALATION_LOG_MAX {
        assert!(store.append_escalation(&event).expect("append"));
    }
    assert!(
        !store.append_escalation(&event).expect("append"),
        "the cap must be reported, not silently applied"
    );
    let events = store.read_escalations().expect("read");
    assert_eq!(events.len(), actl_flow::store::ESCALATION_LOG_MAX);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_corrupt_ledger_line_does_not_hide_the_rest_of_the_corpus() {
    let plan = plan_with("{command: snapshot}");
    let (root, store, mut run) = setup(&plan);
    let mut host = EscalationHost {
        calls: Vec::new(),
        events: RefCell::new(Vec::new()),
        fail_with: None,
        read_only: read_only_command,
    };
    execute(&plan, &mut run, &store, &mut host, None, None).expect("run ends");
    let path = store.dir.join("escalations.jsonl");
    let event = EscalationEvent::from_card(
        &actl_core::escalation::build_card(&actl_core::escalation::CardInput {
            run_id: "run-1",
            step_id: "w1",
            phase: "run",
            kind: EscalationKind::ObservationTransient,
            reason: "observation_failed",
            error_code: None,
            attempt: 1,
            ctx: actl_core::escalation::StepContext {
                read_only: true,
                ..actl_core::escalation::StepContext::default()
            },
            declared_escalates: true,
            route_defect: false,
        })
        .expect("card builds"),
        42,
    );
    let mut content = serde_json::to_string(&event).expect("serialize");
    content.push('\n');
    content.push_str("{not json\n");
    std::fs::write(&path, content).expect("write");
    let events = store.read_escalations().expect("read");
    assert_eq!(events.len(), 1, "a broken line is skipped, not fatal");
    assert_eq!(events[0].ts_ms, 42);
    let _ = std::fs::remove_dir_all(root);
}
