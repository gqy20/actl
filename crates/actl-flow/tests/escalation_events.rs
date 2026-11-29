//! 升级事件留痕接线:升级点 → typed 事件(docs/06 §7.11)。
//!
//! 覆盖 2026-11-23 种子实跑在真实引擎上验证过的接线:写步失败(结果不确定)、
//! 读步失败(观察瞬态)、同码三连(路线缺陷)、前置检查未过、后置条件未成立、
//! 歧义候选(零派发 + pick 应答)、交接被拒(动作未开始/可能已生效)、
//! 干净运行不产事件;以及流水 append-only 往返与上限如实报告。

use actl_core::escalation::{EscalationEvent, EscalationKind};
use actl_core::{CtlError, ErrorCode};
use actl_flow::{engine::*, store::Store, *};
use serde_json::json;
use std::cell::RefCell;

/// 升级事件测试宿主:按调用可编程的失败 + 调用/事件记录。
/// `fail_remaining`:`u32::MAX` = 恒按 `fail` 注入(既有语义);有限值 N =
/// 前 N 次注入后放行(auto_resume 自愈用)。`stop_after_calls` > 0 时在
/// 同次数的 execute 之后置 stopped(settle 后 boundary 让行测试)。
struct EscalationHost {
    calls: Vec<String>,
    events: RefCell<Vec<EscalationEvent>>,
    fail: fn(&Invocation) -> Option<CtlError>,
    read_only: fn(&Invocation) -> bool,
    fail_remaining: std::cell::Cell<u32>,
    stop_after_calls: std::cell::Cell<u32>,
    /// settle 睡眠时把 stopped 置真(auto_resume 让行测试)。
    stop_during_settle: bool,
}

const ALWAYS_FAIL: u32 = u32::MAX;

impl Host for EscalationHost {
    fn execute(&mut self, call: &Invocation) -> Result<(), CtlError> {
        self.calls
            .push(format!("{} {}", call.command, call.args.join(" ")));
        let injected = if self.fail_remaining.get() > 0 {
            if self.fail_remaining.get() != ALWAYS_FAIL {
                self.fail_remaining.set(self.fail_remaining.get() - 1);
            }
            (self.fail)(call)
        } else {
            None
        };
        match injected {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
    fn execute_snapshot(
        &mut self,
        args: Vec<String>,
    ) -> Result<(String, serde_json::Value), CtlError> {
        self.calls.push(format!("snapshot {}", args.join(" ")));
        Ok(("snap-ambiguous-1".into(), json!({})))
    }
    fn read_only(&self, call: &Invocation) -> bool {
        (self.read_only)(call)
    }
    fn stopped(&self) -> bool {
        self.stop_after_calls.get() > 0 && self.calls.len() as u32 >= self.stop_after_calls.get()
    }
    fn publish(&mut self, _: &Run) {}
    /// auto_resume 的 5s 结算等待在测试里为零耗时;不覆盖会让自愈用例
    /// 每次落点实睡 5 秒。`stop_during_settle` 时睡眠即置停——精确命中
    /// settle 后的 boundary 让行点。
    fn sleep_ms(&mut self, _ms: u64) {
        if self.stop_during_settle {
            self.stop_after_calls.set(self.calls.len().max(1) as u32);
        }
    }
    fn record_escalation(&mut self, event: &EscalationEvent) {
        self.events.borrow_mut().push(event.clone());
    }
}

fn never(_call: &Invocation) -> Option<CtlError> {
    None
}
fn fail_assertion(_call: &Invocation) -> Option<CtlError> {
    Some(CtlError::new(
        ErrorCode::AssertionFailed,
        "injected failure",
    ))
}
fn fail_timeout(_call: &Invocation) -> Option<CtlError> {
    Some(CtlError::new(ErrorCode::Timeout, "injected timeout"))
}
fn fail_not_found(_call: &Invocation) -> Option<CtlError> {
    Some(CtlError::new(ErrorCode::NotFound, "injected not found"))
}
fn fail_verify_only(call: &Invocation) -> Option<CtlError> {
    (call.command == "verify").then(|| CtlError::new(ErrorCode::Timeout, "verify timeout"))
}
fn ambiguous_get(call: &Invocation) -> Option<CtlError> {
    (call.command == "get").then(|| {
        CtlError::with_evidence(
            ErrorCode::Ambiguous,
            "multi-match",
            json!({"candidates": [
                {"ref": "@e1", "role": "Button", "name": "甲"},
                {"ref": "@e2", "role": "Button", "name": "乙"},
            ]}),
        )
    })
}
fn handoff_error(reason: &str, action_started: bool) -> CtlError {
    CtlError::with_evidence(
        ErrorCode::NotActionable,
        "handoff refused",
        json!({
            "stage": "handoff",
            "reason": reason,
            "action_started": action_started,
            "retry_input": false,
        }),
    )
}
fn handoff_refused_before_the_action(call: &Invocation) -> Option<CtlError> {
    (call.command == "write").then(|| handoff_error("user_deferred", false))
}
fn handoff_lost_after_the_action_started(call: &Invocation) -> Option<CtlError> {
    (call.command == "write").then(|| handoff_error("human_takeover_or_grant_expired", true))
}

fn write_only(_call: &Invocation) -> bool {
    false
}
fn reads(call: &Invocation) -> bool {
    matches!(call.command.as_str(), "status" | "get" | "verify" | "wait")
}
fn snapshot_only(call: &Invocation) -> bool {
    call.command == "snapshot"
}

fn host(
    fail: fn(&Invocation) -> Option<CtlError>,
    read_only: fn(&Invocation) -> bool,
) -> EscalationHost {
    EscalationHost {
        calls: Vec::new(),
        events: RefCell::new(Vec::new()),
        fail,
        read_only,
        fail_remaining: std::cell::Cell::new(ALWAYS_FAIL),
        stop_after_calls: std::cell::Cell::new(0),
        stop_during_settle: false,
    }
}

/// auto_resume 自愈用:前 `times` 次派发按 `fail` 注入失败,之后放行。
fn host_flaky(
    fail: fn(&Invocation) -> Option<CtlError>,
    read_only: fn(&Invocation) -> bool,
    times: u32,
) -> EscalationHost {
    let mut h = host(fail, read_only);
    h.fail_remaining = std::cell::Cell::new(times);
    h
}

/// 让行用:auto_resume 的 settle 睡眠期间置停——精确命中 settle 后的
/// boundary(落点前的 boundary 不拦,保证事件已留痕、预算已预留)。
fn host_stops_during_settle(
    fail: fn(&Invocation) -> Option<CtlError>,
    read_only: fn(&Invocation) -> bool,
) -> EscalationHost {
    let mut h = host(fail, read_only);
    h.stop_during_settle = true;
    h
}

fn plan_from(yaml: &str) -> Plan {
    parse(yaml).expect("plan parses")
}

fn plan_with(run_call: &str) -> Plan {
    plan_from(&format!(
        "version: 1\nname: EscalationProbe\nsteps:\n - id: w1\n   title: W\n   run: {run_call}\n"
    ))
}

fn plan_with_auto_resume(run_call: &str) -> Plan {
    plan_from(&format!(
        "version: 1\nname: EscalationProbe\nauto_resume: action_failed\nsteps:\n - id: w1\n   title: W\n   run: {run_call}\n"
    ))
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

#[test]
fn a_failed_write_is_recorded_as_an_uncertain_write() {
    let plan = plan_with("{command: write, args: [--app, myapp]}");
    let (root, store, mut run) = setup(&plan);
    let mut host = host(fail_assertion, write_only);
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
    let mut host = host(fail_timeout, snapshot_only);
    execute(&plan, &mut run, &store, &mut host, None, None).expect("run ends");
    assert_eq!(run.status, Status::Paused);
    let events = host.events.borrow();
    assert_eq!(events.len(), 1);
    let card = &events[0].card;
    assert_eq!(card.kind, EscalationKind::ObservationTransient);
    assert_eq!(card.error_code, Some(ErrorCode::Timeout));
    assert!(card.read_only);
    assert!(!card.side_effect_possible);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn the_third_same_code_failure_flags_a_route_defect() {
    // 同码连续三次 = 路线坏了,不是瞬态——第三次事件带 route_defect,
    // 前两次不带(种子 escalation-observation-transient 实跑形态)。
    let plan = plan_with("{command: wait, args: [--window, NOPE, --timeout, '600']}");
    let (root, store, mut run) = setup(&plan);
    let mut host = host(fail_timeout, reads);
    for attempt in 1..=3 {
        execute(&plan, &mut run, &store, &mut host, None, None).expect("run pauses");
        assert_eq!(run.status, Status::Paused);
        assert_eq!(run.steps[0].attempts, attempt);
    }
    assert_eq!(
        run.reason.as_deref(),
        Some("action_failed;route_defect_suspected")
    );
    let events = host.events.borrow();
    assert_eq!(events.len(), 3, "each pause is one upgrade point");
    assert!(!events[0].card.route_defect && !events[1].card.route_defect);
    assert!(events[2].card.route_defect);
    assert_ne!(
        events[0].card.card_id, events[1].card.card_id,
        "the attempt index keeps repeated pauses distinct"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_failed_precondition_is_recorded_and_the_step_is_never_dispatched() {
    let plan = plan_from(
        "version: 1\nname: EscalationProbe\nsteps:\n - id: w1\n   title: W\n   \
         before: {command: verify, args: [--exists, 'id:nope', --app, myapp]}\n   \
         run: {command: status}\n",
    );
    let (root, store, mut run) = setup(&plan);
    let mut host = host(fail_not_found, reads);
    execute(&plan, &mut run, &store, &mut host, None, None).expect("run pauses");
    assert_eq!(run.status, Status::Paused);
    assert_eq!(run.reason.as_deref(), Some("precondition_failed"));
    assert_eq!(run.steps[0].status, StepStatus::Pending);
    assert_eq!(run.steps[0].attempts, 0, "the run step is never dispatched");
    assert_eq!(
        host.calls,
        vec!["verify --exists id:nope --app myapp".to_owned()]
    );
    let events = host.events.borrow();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].card.kind, EscalationKind::PreconditionFailed);
    assert_eq!(events[0].card.phase, "before");
    assert_eq!(events[0].card.error_code, Some(ErrorCode::NotFound));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_failed_postcondition_is_recorded_as_verification_failed() {
    let plan = plan_from(
        "version: 1\nname: EscalationProbe\nsteps:\n - id: w1\n   title: W\n   \
         run: {command: status}\n   \
         verify: {command: verify, args: [--exists, 'id:nope', --app, myapp]}\n",
    );
    let (root, store, mut run) = setup(&plan);
    let mut host = host(fail_verify_only, reads);
    execute(&plan, &mut run, &store, &mut host, None, None).expect("run stops");
    assert_eq!(run.status, Status::NeedsReview);
    assert_eq!(run.reason.as_deref(), Some("verification_failed"));
    let events = host.events.borrow();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].card.kind, EscalationKind::VerificationFailed);
    assert_eq!(events[0].card.phase, "verify");
    assert_eq!(events[0].card.error_code, Some(ErrorCode::Timeout));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_ambiguous_target_is_recorded_without_dispatch_and_answers_to_pick() {
    let plan = plan_with("{command: get, args: ['name:项', --app, myapp, --property, name]}");
    let (root, store, mut run) = setup(&plan);
    let mut host = host(ambiguous_get, reads);
    execute(&plan, &mut run, &store, &mut host, None, None).expect("run stops");
    assert_eq!(run.status, Status::NeedsReview);
    assert_eq!(run.reason.as_deref(), Some("ambiguous_target:w1"));
    assert_eq!(run.steps[0].status, StepStatus::Pending);
    let record = run.steps[0]
        .ambiguous
        .as_ref()
        .expect("candidate pause record");
    assert_eq!(record.candidate_refs(), vec!["@e1", "@e2"]);
    assert!(record.picked.is_none());
    {
        let events = host.events.borrow();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].card.kind, EscalationKind::TargetAmbiguous);
        assert_eq!(events[0].card.error_code, Some(ErrorCode::Ambiguous));
        assert!(
            events[0].card.read_only,
            "a get is a read: no side effects to replay"
        );
    }
    // 候选纠正续跑:派发参数以 ref + snapshot 重写,不再走选择器。
    host.fail = never;
    execute(&plan, &mut run, &store, &mut host, None, Some("@e2")).expect("pick resumes");
    assert_eq!(run.status, Status::Completed);
    assert_eq!(
        run.steps[0]
            .ambiguous
            .as_ref()
            .and_then(|a| a.picked.as_deref()),
        Some("@e2")
    );
    assert!(
        host.calls.iter().any(
            |call| call.starts_with("get @e2 ") && call.contains("--snapshot snap-ambiguous-1")
        ),
        "the dispatch is rewritten to the picked ref: {:?}",
        host.calls
    );
    assert_eq!(
        host.events.borrow().len(),
        1,
        "answering the candidates is not a new upgrade point"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_refused_handoff_before_the_action_leaves_the_step_pending() {
    let plan = plan_with("{command: write, args: [--app, myapp]}");
    let (root, store, mut run) = setup(&plan);
    let mut host = host(handoff_refused_before_the_action, write_only);
    execute(&plan, &mut run, &store, &mut host, None, None).expect("run pauses");
    assert_eq!(run.status, Status::Paused);
    assert_eq!(run.reason.as_deref(), Some("user_deferred"));
    assert_eq!(
        run.steps[0].status,
        StepStatus::Pending,
        "nothing started, so nothing is uncertain"
    );
    let events = host.events.borrow();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].card.kind, EscalationKind::ConsentDenied);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_handoff_lost_after_the_action_started_leaves_the_step_uncertain() {
    let plan = plan_with("{command: write, args: [--app, myapp]}");
    let (root, store, mut run) = setup(&plan);
    let mut host = host(handoff_lost_after_the_action_started, write_only);
    execute(&plan, &mut run, &store, &mut host, None, None).expect("run pauses");
    assert_eq!(run.status, Status::Paused);
    assert_eq!(run.steps[0].status, StepStatus::Uncertain);
    let events = host.events.borrow();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].card.kind, EscalationKind::ConsentDenied);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_completed_run_records_no_escalation() {
    let plan = plan_with("{command: snapshot}");
    let (root, store, mut run) = setup(&plan);
    let mut host = host(never, snapshot_only);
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
    let mut host = host(never, snapshot_only);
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
    let mut host = host(never, snapshot_only);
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

#[test]
fn auto_resume_self_heals_a_transient_read_and_records_every_landing() {
    // 声明 + 只读瞬态:两次落点两次留痕,第三次自愈走完。落点事件无续跑
    // control_request(引擎内续跑不产),校准侧按「无续跑而 run 自走完」
    // 标 machine_recovered——升级校准正面类的生产者。
    let plan = plan_with_auto_resume("{command: wait, args: [--window, W, --timeout, '100']}");
    let (_root, store, mut run) = setup(&plan);
    let mut h = host_flaky(fail_timeout, reads, 2);
    execute(&plan, &mut run, &store, &mut h, None, None).unwrap();
    assert_eq!(run.status, Status::Completed);
    assert_eq!(run.auto_resumes, 2);
    assert_eq!(h.calls.len(), 3, "两次失败 + 一次自愈成功");
    let events = h.events.borrow();
    assert_eq!(events.len(), 2, "每个落点各留痕一条");
    assert!(
        events
            .iter()
            .all(|e| e.card.kind == EscalationKind::ObservationTransient)
    );
    assert_ne!(
        events[0].card.card_id, events[1].card.card_id,
        "attempt 区分卡 id"
    );
}

#[test]
fn auto_resume_budget_exhaustion_lands_paused() {
    // 预算 2 次用尽后第三次落点如实暂停:事件 3 条、卡 id 各异、预算封顶。
    let plan = plan_with_auto_resume("{command: wait, args: [--window, W, --timeout, '100']}");
    let (_root, store, mut run) = setup(&plan);
    let mut h = host(fail_timeout, reads);
    execute(&plan, &mut run, &store, &mut h, None, None).unwrap();
    assert_eq!(run.status, Status::Paused);
    // 同码三连按既有语义升级为路线缺陷信号(落点 reason 带后缀)。
    assert_eq!(
        run.reason.as_deref(),
        Some("action_failed;route_defect_suspected")
    );
    assert_eq!(run.auto_resumes, 2, "预算封顶,不再增长");
    assert_eq!(run.steps[0].attempts, 3);
    let events = h.events.borrow();
    assert_eq!(events.len(), 3);
    assert_ne!(events[0].card.card_id, events[1].card.card_id);
    assert_ne!(events[1].card.card_id, events[2].card.card_id);
    assert!(events[2].card.route_defect, "第三落点带路线缺陷标记");
}

#[test]
fn auto_resume_never_replays_an_uncertain_write() {
    // 写步失败即使声明 auto_resume 也不自动续:uncertain 语义须人核验。
    let plan = plan_with_auto_resume("{command: write, args: [x]}");
    let (_root, store, mut run) = setup(&plan);
    let mut h = host(fail_timeout, write_only);
    execute(&plan, &mut run, &store, &mut h, None, None).unwrap();
    assert_eq!(run.status, Status::Paused);
    assert_eq!(run.auto_resumes, 0);
    assert_eq!(run.steps[0].status, StepStatus::Uncertain);
    assert_eq!(h.events.borrow().len(), 1);
    assert_eq!(h.calls.len(), 1, "写步零自动重派");
}

#[test]
fn auto_resume_skips_non_transient_codes() {
    // 非观察通道瞬态码(ASSERTION_FAILED)不自动续:那不是「等就好」的失败。
    let plan = plan_with_auto_resume("{command: status}");
    let (_root, store, mut run) = setup(&plan);
    let mut h = host(fail_assertion, reads);
    execute(&plan, &mut run, &store, &mut h, None, None).unwrap();
    assert_eq!(run.status, Status::Paused);
    assert_eq!(run.auto_resumes, 0);
    assert_eq!(h.calls.len(), 1);
}

#[test]
fn auto_resume_yields_to_stop_during_settle() {
    // settle 后的 boundary 命中停止:不再重派发,已留痕事件如实保留;
    // 中断态由既有 interrupted 恢复语义接管。
    let plan = plan_with_auto_resume("{command: wait, args: [--window, W, --timeout, '100']}");
    let (_root, store, mut run) = setup(&plan);
    let mut h = host_stops_during_settle(fail_timeout, reads);
    execute(&plan, &mut run, &store, &mut h, None, None).unwrap();
    assert_eq!(h.calls.len(), 1);
    assert_eq!(h.events.borrow().len(), 1);
    assert_eq!(run.auto_resumes, 1, "预算已预留(崩溃不退款)");
    assert_eq!(run.status, Status::Stopped, "boundary 置停止态");
}

#[test]
fn old_run_state_without_auto_resumes_field_still_loads() {
    // 旧状态文件兼容:字段缺省 0(先例 plan_version)。
    let plan = plan_with("{command: status}");
    let run = Run::new("r", &plan);
    let mut value = serde_json::to_value(&run).unwrap();
    value.as_object_mut().unwrap().remove("auto_resumes");
    let parsed: Run = serde_json::from_value(value).unwrap();
    assert_eq!(parsed.auto_resumes, 0);
}
