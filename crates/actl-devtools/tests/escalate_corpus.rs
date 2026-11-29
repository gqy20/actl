//! 离线校准的语料构建与确定性标注(无网络、无真机):
//! 升级事件流水 + run 存档 + 续跑控制记录 → 标签、延迟分桶、覆盖面、
//! 判定模型与默认策略的混淆矩阵。

use actl_core::escalation::{EscalationEvent, EscalationKind, StepContext, build_card};
use actl_devtools::{Args, escalate};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn temp_root(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "devtools-escalate-{label}-{}",
        actl_core::snapshot::new_snapshot_id()
    ))
}

fn event(kind: EscalationKind, reason: &str, attempt: u32, ts_ms: u64) -> EscalationEvent {
    event_with(kind, reason, attempt, ts_ms, false)
}

fn event_with(
    kind: EscalationKind,
    reason: &str,
    attempt: u32,
    ts_ms: u64,
    route_defect: bool,
) -> EscalationEvent {
    let card = build_card(&actl_core::escalation::CardInput {
        run_id: "run-1",
        step_id: "step-1",
        phase: "run",
        kind,
        reason,
        error_code: None,
        attempt,
        ctx: StepContext {
            read_only: true,
            ..StepContext::default()
        },
        declared_escalates: true,
        route_defect,
    })
    .expect("card builds");
    EscalationEvent::from_card(&card, ts_ms)
}

fn now_ms() -> u64 {
    actl_core::state::unix_ms()
}

/// 写一个 run 目录:升级流水 + 事后状态(updated_ms 决定新鲜/陈旧)。
fn write_run(root: &Path, run_id: &str, events: &[EscalationEvent], status: &str, updated_ms: u64) {
    let dir = root.join("flows").join(run_id);
    std::fs::create_dir_all(&dir).unwrap();
    let mut text = String::new();
    for event in events {
        text.push_str(&serde_json::to_string(event).unwrap());
        text.push('\n');
    }
    std::fs::write(dir.join("escalations.jsonl"), text).unwrap();
    std::fs::write(
        dir.join("state.json"),
        json!({"version":1,"id":run_id,"status":status,"updated_ms":updated_ms,"steps":[]})
            .to_string(),
    )
    .unwrap();
}

/// 写一份续跑控制记录日志(真实形态:首行 call_started 头 +
/// control_request + call_finished;task 槽 = run id)。
fn write_control(root: &Path, tag: &str, run_id: &str, source: &str, stage: &str, ts_ms: u64) {
    write_control_data(root, tag, run_id, source, stage, ts_ms, json!({}));
}

/// 同上,control_request data 追加键(auto=true = 自动续跑标注)。
fn write_control_data(
    root: &Path,
    tag: &str,
    run_id: &str,
    source: &str,
    stage: &str,
    ts_ms: u64,
    extra: Value,
) {
    let dir = root.join("history");
    std::fs::create_dir_all(&dir).unwrap();
    let call = format!("control-{tag}");
    let mut data = json!({"run_id":run_id,"request_id":tag,"action":"resume","source":source,"source_verified":false,"stage":stage});
    if let Some(map) = extra.as_object() {
        for (k, v) in map {
            data[k] = v.clone();
        }
    }
    let text = format!(
        "{}\n{}\n{}\n",
        json!({"version":1,"call_id":call,"task_id":run_id,"seq":1,"ts_ms":ts_ms,"event":"call_started","data":{"command":"flow-control"}}),
        json!({"version":1,"call_id":call,"task_id":run_id,"seq":2,"ts_ms":ts_ms,"event":"control_request","data":data}),
        json!({"version":1,"call_id":call,"task_id":run_id,"seq":3,"ts_ms":ts_ms + 5,"event":"call_finished","data":{"phase":"done"}}),
    );
    std::fs::write(dir.join(format!("{call}.jsonl")), text).unwrap();
}

/// 写一条 decide 审计行(responder=escalation)。
fn write_audit(root: &Path, line: Value) {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("decision-audit.jsonl"))
        .unwrap();
    writeln!(file, "{line}").unwrap();
}

fn calibrate(root: &Path, extra: &[&str]) -> Value {
    let mut args: Vec<String> = vec!["--root".into(), root.to_string_lossy().into_owned()];
    args.extend(extra.iter().map(|s| (*s).to_owned()));
    let parsed = Args::parse(&args).expect("args parse");
    escalate::run(&parsed).expect("calibration runs")
}

fn kind_row<'a>(report: &'a Value, kind: &str) -> &'a Value {
    report["kinds"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["kind"] == kind)
        .unwrap()
}

#[test]
fn a_human_takeover_is_labeled_with_its_latency() {
    let root = temp_root("takeover");
    let event = event(
        EscalationKind::ObservationTransient,
        "observation_failed",
        1,
        1_000,
    );
    write_run(&root, "run-1", &[event], "completed", now_ms());
    write_control(&root, "c1", "run-1", "signal_control", "accepted", 20_000);
    let report = calibrate(&root, &[]);
    assert_eq!(report["events"], 1);
    assert_eq!(
        kind_row(&report, "observation_transient")["resolved_by_human"],
        1
    );
    assert_eq!(report["latency"]["under_30s"], 1);
    assert_eq!(report["coverage"]["labeled"], 1);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_cli_resume_is_a_caller_resolution_not_a_human_takeover() {
    // 2026-11-23 种子实跑抓到的误标:agent 在终端跑 flow-resume,此前被记成
    // "人 30 秒内接管"——没有任何人参与。
    let root = temp_root("caller");
    let event = event(
        EscalationKind::ObservationTransient,
        "observation_failed",
        1,
        1_000,
    );
    write_run(&root, "run-1", &[event], "completed", now_ms());
    write_control(&root, "c1", "run-1", "cli", "accepted", 20_000);
    let report = calibrate(&root, &[]);
    let row = kind_row(&report, "observation_transient");
    assert_eq!(row["resolved_by_caller"], 1);
    assert_eq!(row["resolved_by_human"], 0);
    assert_eq!(
        report["latency"]["observed"], 0,
        "a CLI resume has no human latency to bucket"
    );
    assert_eq!(report["coverage"]["resolved_by_caller"], 1);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_auto_resume_dispatch_is_machine_recovered_not_human() {
    // 标注解歧(docs/85 §7):显示端修复探测驱动的派发带 auto 标注——
    // 真·机器处置,归 machine_recovered,不冒充真人接管;延迟不计。
    // 面板「继续」(无 auto)仍归 resolved_by_human, pardon 同理。
    let root = temp_root("auto-dispatch");
    let event = event(
        EscalationKind::ObservationTransient,
        "action_failed",
        1,
        1_000,
    );
    write_run(&root, "run-1", &[event], "completed", now_ms());
    write_control_data(
        &root,
        "c1",
        "run-1",
        "signal_control",
        "accepted",
        20_000,
        json!({"auto": true}),
    );
    let report = calibrate(&root, &[]);
    let row = kind_row(&report, "observation_transient");
    assert_eq!(row["machine_recovered"], 1);
    assert_eq!(row["resolved_by_human"], 0);
    assert_eq!(report["latency"]["observed"], 0, "机器无接管延迟");
    assert_eq!(report["coverage"]["labeled"], 1, "machine_recovered 进矩阵");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_resume_that_only_requested_or_failed_does_not_resolve_anything() {
    let root = temp_root("notakeover");
    let event = event(
        EscalationKind::ObservationTransient,
        "observation_failed",
        1,
        1_000,
    );
    write_run(&root, "run-1", &[event], "paused", now_ms());
    write_control(&root, "c1", "run-1", "signal_control", "requested", 20_000);
    write_control(&root, "c2", "run-1", "signal_control", "failed", 21_000);
    let report = calibrate(&root, &[]);
    let row = kind_row(&report, "observation_transient");
    assert_eq!(row["still_open"], 1, "{report}");
    assert_eq!(row["resolved_by_human"], 0);
    assert_eq!(report["coverage"]["labeled"], 0);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_unattended_completed_run_is_labeled_machine_recovered() {
    let root = temp_root("machine");
    let event = event(
        EscalationKind::ObservationTransient,
        "observation_failed",
        1,
        1_000,
    );
    write_run(&root, "run-1", &[event], "completed", now_ms());
    let report = calibrate(&root, &[]);
    let row = kind_row(&report, "observation_transient");
    assert_eq!(row["machine_recovered"], 1);
    assert_eq!(row["resolved_by_human"], 0);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_unattended_failed_run_is_abandoned_and_an_open_run_is_a_coverage_gap() {
    let root = temp_root("gaps");
    let failed = event(
        EscalationKind::ObservationTransient,
        "observation_failed",
        1,
        1_000,
    );
    write_run(&root, "run-failed", &[failed], "failed", now_ms());
    let open = event(
        EscalationKind::UnknownPopup,
        "popup_pending:step-1",
        1,
        2_000,
    );
    write_run(&root, "run-open", &[open], "needs_review", now_ms());
    let report = calibrate(&root, &[]);
    let transient = kind_row(&report, "observation_transient");
    assert_eq!(transient["abandoned"], 1);
    let popup = kind_row(&report, "unknown_popup");
    assert_eq!(popup["still_open"], 1);
    assert_eq!(report["coverage"]["labeled"], 1);
    assert_eq!(report["coverage"]["unlabeled"], 1);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_untouched_pause_goes_abandoned_once_it_goes_stale() {
    // 停在暂停/待核对的 run 没人续跑时,此前永远是 still_open(覆盖缺口),
    // "没人管就烂在那"的信号根本出不来。
    let stale_at = now_ms() - 3 * 24 * 3600 * 1000;
    let root = temp_root("stale-default");
    let event = event(
        EscalationKind::PreconditionFailed,
        "precondition_failed",
        0,
        1_000,
    );
    write_run(
        &root,
        "run-stale",
        std::slice::from_ref(&event),
        "paused",
        stale_at,
    );
    write_run(
        &root,
        "run-fresh",
        std::slice::from_ref(&event),
        "paused",
        now_ms(),
    );
    let report = calibrate(&root, &[]);
    let row = kind_row(&report, "precondition_failed");
    assert_eq!(row["abandoned"], 1, "three days untouched: {report}");
    assert_eq!(row["still_open"], 1, "just paused: {report}");
    assert_eq!(report["basis"]["stale_minutes"], 1440);

    let root = temp_root("stale-zero");
    write_run(&root, "run-fresh", &[event], "needs_review", now_ms());
    let report = calibrate(&root, &["--stale-minutes", "0"]);
    assert_eq!(
        kind_row(&report, "precondition_failed")["abandoned"],
        1,
        "an explicit zero threshold treats every open run as abandoned: {report}"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn the_judge_matrix_compares_against_the_deterministic_facts() {
    let root = temp_root("judge");
    // 一次"本可以不惊动人"的升级(无人接管而 run 自己走完)。
    let event = event(
        EscalationKind::ObservationTransient,
        "observation_failed",
        1,
        1_000,
    );
    let card_id = event.card.card_id.clone();
    write_run(&root, "run-1", &[event], "completed", now_ms());
    // 判定模型说"机器自愈"——与确定性事实一致(真阳性)。
    write_audit(
        &root,
        json!({
            "ts": 5_000,
            "card_id": card_id,
            "choice": "machine_retry",
            "confidence": 0.82,
            "responder": "escalation",
        }),
    );
    let report = calibrate(&root, &[]);
    assert_eq!(report["judge"]["judged"], 1);
    assert_eq!(report["judge"]["confusion"]["tp"], 1);
    assert_eq!(report["judge"]["confusion"]["fp"], 0);
    assert_eq!(report["judge"]["precision"], 1.0);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_abstained_answer_is_reported_but_not_counted_as_a_disposition() {
    let root = temp_root("abstain");
    let event = event(
        EscalationKind::ObservationTransient,
        "observation_failed",
        1,
        1_000,
    );
    let card_id = event.card.card_id.clone();
    write_run(&root, "run-1", &[event], "completed", now_ms());
    write_audit(
        &root,
        json!({
            "ts": 5_000,
            "card_id": card_id,
            "abstain": "low_confidence",
            "confidence": 0.2,
            "responder": "escalation",
        }),
    );
    let report = calibrate(&root, &[]);
    assert_eq!(report["judge"]["judged"], 1);
    assert_eq!(report["judge"]["abstained"], 1);
    assert_eq!(
        report["judge"]["confusion"]["tp"], 0,
        "an abstention is not a disposition: {report}"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_errored_provider_answer_is_not_a_judgment() {
    // provider 不可达的审计行只是故障留痕——既不是"同意自愈"也不是"弃权"。
    let root = temp_root("provider-error");
    let event = event(
        EscalationKind::ObservationTransient,
        "observation_failed",
        1,
        1_000,
    );
    let card_id = event.card.card_id.clone();
    write_run(&root, "run-1", &[event], "completed", now_ms());
    write_audit(
        &root,
        json!({
            "ts": 5_000,
            "card_id": card_id,
            "candidates_sent": 0,
            "responder": "escalation",
            "error": {"code": "PROVIDER_UNAVAILABLE", "message": "provider unreachable"},
        }),
    );
    let report = calibrate(&root, &[]);
    assert_eq!(report["judge"]["judged"], 0, "{report}");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_caller_resolved_event_is_not_judged_even_with_an_answer() {
    // CLI 续跑分不清人与 agent——"是否需要人"的真值未知,不进矩阵。
    let root = temp_root("caller-unjudged");
    let event = event(
        EscalationKind::ObservationTransient,
        "observation_failed",
        1,
        1_000,
    );
    let card_id = event.card.card_id.clone();
    write_run(&root, "run-1", &[event], "completed", now_ms());
    write_control(&root, "c1", "run-1", "cli", "accepted", 20_000);
    write_audit(
        &root,
        json!({
            "ts": 5_000,
            "card_id": card_id,
            "choice": "machine_retry",
            "confidence": 0.9,
            "responder": "escalation",
        }),
    );
    let report = calibrate(&root, &[]);
    assert_eq!(report["judge"]["judged"], 0, "{report}");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn route_defects_are_counted_per_kind() {
    let root = temp_root("route");
    let stuck = event_with(
        EscalationKind::ObservationTransient,
        "action_failed;route_defect_suspected",
        3,
        1_000,
        true,
    );
    let once = event(
        EscalationKind::ObservationTransient,
        "action_failed",
        1,
        2_000,
    );
    write_run(&root, "run-1", &[stuck, once], "failed", now_ms());
    let report = calibrate(&root, &[]);
    let row = kind_row(&report, "observation_transient");
    assert_eq!(row["count"], 2);
    assert_eq!(row["route_defect"], 1);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn the_corpus_and_request_exports_are_written_for_the_labeling_loop() {
    let root = temp_root("export");
    let event = event(
        EscalationKind::ObservationTransient,
        "observation_failed",
        1,
        1_000,
    );
    let card_id = event.card.card_id.clone();
    write_run(&root, "run-1", &[event], "completed", now_ms());
    let corpus = root.join("corpus.jsonl");
    let requests = root.join("requests.jsonl");
    let report_path = root.join("report.json");
    let args = Args::parse(&[
        "--root".to_owned(),
        root.to_string_lossy().into_owned(),
        "--corpus".to_owned(),
        corpus.to_string_lossy().into_owned(),
        "--requests".to_owned(),
        requests.to_string_lossy().into_owned(),
        "--report".to_owned(),
        report_path.to_string_lossy().into_owned(),
    ])
    .expect("args parse");
    escalate::run(&args).expect("calibration runs");
    let corpus_text = std::fs::read_to_string(&corpus).unwrap();
    let corpus_row: Value = serde_json::from_str(corpus_text.lines().next().unwrap()).unwrap();
    assert_eq!(corpus_row["card_id"], card_id);
    assert_eq!(corpus_row["label"], "machine_recovered");
    assert_eq!(
        corpus_row["run_status"], "completed",
        "the outcome travels with the label"
    );
    let request_text = std::fs::read_to_string(&requests).unwrap();
    let request_row: Value = serde_json::from_str(request_text.lines().next().unwrap()).unwrap();
    assert_eq!(request_row["card_id"], card_id);
    let criteria = request_row["request"]["questions"]["pick"]["criteria"]
        .as_object()
        .unwrap();
    assert_eq!(criteria.len(), 5, "four dispositions plus none");
    assert!(
        std::fs::read_to_string(&report_path)
            .unwrap()
            .contains("\"events\"")
    );
    let _ = std::fs::remove_dir_all(root);
}
