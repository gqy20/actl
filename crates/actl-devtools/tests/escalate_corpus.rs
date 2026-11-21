//! 离线校准的语料构建与确定性标注(无网络、无真机):
//! 升级事件流水 + run 存档 + 人机交接时间线 → 标签、延迟分桶、覆盖面、
//! 判定模型与默认策略的混淆矩阵。

use actl_core::escalation::{EscalationEvent, EscalationKind, StepContext, build_card};
use actl_devtools::{Args, escalate};
use serde_json::json;
use std::path::{Path, PathBuf};

fn temp_root(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "devtools-escalate-{label}-{}",
        actl_core::snapshot::new_snapshot_id()
    ))
}

fn event(kind: EscalationKind, reason: &str, attempt: u32, ts_ms: u64) -> EscalationEvent {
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
        route_defect: false,
    })
    .expect("card builds");
    EscalationEvent::from_card(&card, ts_ms)
}

/// 写一个 run 目录:升级流水 + 事后状态。
fn write_run(root: &Path, run_id: &str, events: &[EscalationEvent], status: &str) {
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
        json!({"version":1,"id":run_id,"status":status,"updated_ms":0,"steps":[]}).to_string(),
    )
    .unwrap();
}

/// 写一条人机交接控制记录(task 槽 = run id)。
fn write_control(root: &Path, run_id: &str, action: &str, ts_ms: u64) {
    let dir = root.join("history");
    std::fs::create_dir_all(&dir).unwrap();
    let call = format!("call-{ts_ms}");
    let line = json!({
        "version": 1,
        "call_id": call,
        "task_id": run_id,
        "seq": 2,
        "ts_ms": ts_ms,
        "event": "control_request",
        "data": {"run_id": run_id, "action": action, "source": "signal_control", "stage": "requested"},
    });
    std::fs::write(
        dir.join(format!("{call}.jsonl")),
        format!("{}\n", serde_json::to_string(&line).unwrap()),
    )
    .unwrap();
}

fn report(root: &Path) -> serde_json::Value {
    let args = Args::parse(&["--root".to_owned(), root.to_string_lossy().into_owned()])
        .expect("args parse");
    escalate::run(&args).expect("calibration runs")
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
    write_run(&root, "run-1", &[event], "completed");
    write_control(&root, "run-1", "resume", 20_000);
    let report = report(&root);
    assert_eq!(report["events"], 1);
    assert_eq!(report["kinds"][0]["kind"], "observation_transient");
    assert_eq!(report["kinds"][0]["resolved_by_human"], 1);
    assert_eq!(report["latency"]["under_30s"], 1);
    assert_eq!(report["coverage"]["labeled"], 1);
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
    write_run(&root, "run-1", &[event], "completed");
    let report = report(&root);
    assert_eq!(report["kinds"][0]["machine_recovered"], 1);
    assert_eq!(report["kinds"][0]["resolved_by_human"], 0);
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
    write_run(&root, "run-failed", &[failed], "failed");
    let open = event(
        EscalationKind::UnknownPopup,
        "popup_pending:step-1",
        1,
        2_000,
    );
    write_run(&root, "run-open", &[open], "needs_review");
    let report = report(&root);
    let kinds = report["kinds"].as_array().unwrap();
    let transient = kinds
        .iter()
        .find(|k| k["kind"] == "observation_transient")
        .unwrap();
    assert_eq!(transient["abandoned"], 1);
    let popup = kinds.iter().find(|k| k["kind"] == "unknown_popup").unwrap();
    assert_eq!(popup["still_open"], 1);
    assert_eq!(report["coverage"]["labeled"], 1);
    assert_eq!(report["coverage"]["unlabeled"], 1);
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
    write_run(&root, "run-1", &[event], "completed");
    // 判定模型说"机器自愈"——与确定性事实一致(真阳性)。
    std::fs::write(
        root.join("decision-audit.jsonl"),
        format!(
            "{}\n",
            json!({
                "ts_ms": 5_000,
                "card_id": card_id,
                "choice": "machine_retry",
                "confidence": 0.82,
                "responder": "escalation",
            })
        ),
    )
    .unwrap();
    let report = report(&root);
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
    write_run(&root, "run-1", &[event], "completed");
    std::fs::write(
        root.join("decision-audit.jsonl"),
        format!(
            "{}\n",
            json!({
                "ts_ms": 5_000,
                "card_id": card_id,
                "abstain": "low_confidence",
                "confidence": 0.2,
                "responder": "escalation",
            })
        ),
    )
    .unwrap();
    let report = report(&root);
    assert_eq!(report["judge"]["judged"], 1);
    assert_eq!(report["judge"]["abstained"], 1);
    assert_eq!(
        report["judge"]["confusion"]["tp"], 0,
        "an abstention is not a disposition: {report}"
    );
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
    write_run(&root, "run-1", &[event], "completed");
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
    let corpus_row: serde_json::Value =
        serde_json::from_str(corpus_text.lines().next().unwrap()).unwrap();
    assert_eq!(corpus_row["card_id"], card_id);
    assert_eq!(corpus_row["label"], "machine_recovered");
    let request_text = std::fs::read_to_string(&requests).unwrap();
    let request_row: serde_json::Value =
        serde_json::from_str(request_text.lines().next().unwrap()).unwrap();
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
