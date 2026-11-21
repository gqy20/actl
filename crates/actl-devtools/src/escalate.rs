//! 升级判定离线校准(何时该人工介入):语料构建 + 确定性标注 + 指标。
//!
//! 语料来源三处,全部本地:
//! - 升级事件流水(`flows/<id>/escalations.jsonl`)——typed 升级点;
//! - run 存档(`flows/<id>/state.json`)——事后状态(完成/失败/仍开着);
//! - 人机交接时间线(`history/`,task 槽 = run id)——控制记录(暂停/继续)。
//!
//! **零网络**:模型打标走既有 decide 通道(审计行 `responder=escalation`),
//! 本工具只做确定性的语料构建与评估——ground truth 全部由落盘事实推导,
//! 不用模型。
//!
//! 标注口径(docs/85 §7):
//! - `resolved_by_human`:升级点之后有人接管(resume 控制记录)且 run 最终完成;
//! - `machine_recovered`:无人接管而 run 自己走完了——这次升级本可以不惊动人;
//! - `abandoned`:无人接管且 run 失败/停止——升级未被消费;
//! - `still_open`:run 仍开着——未决,不计入语料(覆盖缺口)。

use crate::{Args, Result, io};
use actl_core::escalation::{Disposition, EscalationEvent, EscalationKind};
use actl_core::history;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// 语料条目的确定性标签。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Label {
    /// 人接管后 run 完成——升级必要。
    ResolvedByHuman,
    /// 无人接管而 run 自己走完——升级本可以不惊动人。
    MachineRecovered,
    /// 无人接管且 run 失败/停止——升级未被消费。
    Abandoned,
    /// run 仍开着——未决,不计语料。
    StillOpen,
}

impl Label {
    fn as_str(self) -> &'static str {
        match self {
            Self::ResolvedByHuman => "resolved_by_human",
            Self::MachineRecovered => "machine_recovered",
            Self::Abandoned => "abandoned",
            Self::StillOpen => "still_open",
        }
    }

    /// 是否进入语料(未决条目是覆盖缺口,不是标签)。
    fn labeled(self) -> bool {
        !matches!(self, Self::StillOpen)
    }
}

/// 语料条目:一次升级事件 + 确定性标签 + 接管延迟。
struct Entry {
    run_id: String,
    event: EscalationEvent,
    label: Label,
    latency_ms: Option<u64>,
}

/// 判定模型对该升级点的应答(取自 decide 审计行,responder=escalation)。
struct JudgeAnswer {
    choice: Option<String>,
    abstain: Option<String>,
    confidence: Option<f64>,
}

pub fn run(args: &Args) -> Result<Value> {
    let root = PathBuf::from(
        args.value(
            "root",
            std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir)
                .join("actl")
                .to_string_lossy()
                .as_ref(),
        ),
    );
    let flows = root.join("flows");
    let mut entries: Vec<Entry> = Vec::new();
    let mut runs_scanned = 0usize;
    let mut runs_without_ledger = 0usize;
    if let Ok(dirs) = std::fs::read_dir(&flows) {
        let mut ids: Vec<PathBuf> = dirs
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| path.is_dir())
            .collect();
        ids.sort();
        for dir in ids {
            let Some(run_id) = dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            runs_scanned += 1;
            let events = read_events(&dir.join("escalations.jsonl"));
            if events.is_empty() {
                runs_without_ledger += 1;
                continue;
            }
            let status = read_status(&dir.join("state.json"));
            let resumes = read_resumes(&root, run_id);
            for event in events {
                let at = event.ts_ms;
                let latency = resumes
                    .iter()
                    .find(|ts| **ts >= at)
                    .map(|ts| ts.saturating_sub(at));
                let label = match (latency, status.as_deref()) {
                    (Some(_), _) => Label::ResolvedByHuman,
                    (None, Some("completed")) => Label::MachineRecovered,
                    (None, Some("failed")) | (None, Some("stopped")) => Label::Abandoned,
                    _ => Label::StillOpen,
                };
                entries.push(Entry {
                    run_id: run_id.to_owned(),
                    event,
                    label,
                    latency_ms: latency,
                });
            }
        }
    }
    entries.sort_by(|a, b| {
        a.event
            .ts_ms
            .cmp(&b.event.ts_ms)
            .then(a.event.card.card_id.cmp(&b.event.card.card_id))
    });
    let audit = read_audit(&root.join("decision-audit.jsonl"));
    let report = build_report(&entries, &audit, runs_scanned, runs_without_ledger, &root);
    if let Some(path) = args.value_opt("corpus") {
        write_corpus(Path::new(path), &entries)?;
    }
    if let Some(path) = args.value_opt("requests") {
        write_requests(Path::new(path), &entries)?;
    }
    if let Some(path) = args.value_opt("report") {
        std::fs::write(path, serde_json::to_vec_pretty(&report).map_err(io)?).map_err(io)?;
    }
    Ok(report)
}

/// 读升级事件流水(损坏行跳过——旁路产物,一行坏数据不该藏起整份语料)。
fn read_events(path: &Path) -> Vec<EscalationEvent> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// 读 run 的事后状态(完成/失败/仍开着)。
fn read_status(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value["status"].as_str().map(str::to_owned)
}

/// 读人机交接时间线里的"继续"时刻(控制记录 task 槽 = run id)。
fn read_resumes(root: &Path, run_id: &str) -> Vec<u64> {
    let Ok(timeline) = history::read_timeline(root, Some(run_id), 2000) else {
        return Vec::new();
    };
    let Some(events) = timeline["events"].as_array() else {
        return Vec::new();
    };
    let mut resumes: Vec<u64> = events
        .iter()
        .filter(|event| event["event"].as_str() == Some("control_request"))
        .filter(|event| event["data"]["action"].as_str() == Some("resume"))
        .filter_map(|event| event["ts_ms"].as_u64())
        .collect();
    resumes.sort_unstable();
    resumes
}

/// 读 decide 审计行里的升级判定应答(responder=escalation)。
fn read_audit(path: &Path) -> BTreeMap<String, JudgeAnswer> {
    let mut answers = BTreeMap::new();
    let Ok(text) = std::fs::read_to_string(path) else {
        return answers;
    };
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value["responder"].as_str() != Some("escalation") {
            continue;
        }
        let Some(card_id) = value["card_id"].as_str() else {
            continue;
        };
        answers.insert(
            card_id.to_owned(),
            JudgeAnswer {
                choice: value["choice"].as_str().map(str::to_owned),
                abstain: value["abstain"].as_str().map(str::to_owned),
                confidence: value["confidence"].as_f64(),
            },
        );
    }
    answers
}

/// 指标报告:按 kind 的标签分布、接管延迟分桶、覆盖面,以及判定模型与
/// 默认策略(一律惊动人)的混淆矩阵。
fn build_report(
    entries: &[Entry],
    audit: &BTreeMap<String, JudgeAnswer>,
    runs_scanned: usize,
    runs_without_ledger: usize,
    root: &Path,
) -> Value {
    let mut kinds: BTreeMap<&str, KindStat> = BTreeMap::new();
    let mut latency = LatencyStat::default();
    let mut labeled = 0usize;
    let mut unlabeled = 0usize;
    let mut confusion = Confusion::default();
    for entry in entries {
        let stat = kinds.entry(entry.event.card.kind.as_str()).or_default();
        stat.count += 1;
        *stat.labels.entry(entry.label.as_str()).or_insert(0) += 1;
        if entry.label.labeled() {
            labeled += 1;
        } else {
            unlabeled += 1;
        }
        if let Some(ms) = entry.latency_ms {
            latency.observed += 1;
            if ms < 30_000 {
                latency.under_30s += 1;
            } else if ms < 300_000 {
                latency.under_5min += 1;
            } else {
                latency.over_5min += 1;
            }
        }
        // 判定模型 vs 确定性事实:只统计有标签且有应答的条目。
        if let (Some(answer), true) = (audit.get(&entry.event.card.card_id), entry.label.labeled())
        {
            let predicts_machine = answer.choice.as_deref() == Some("machine_retry");
            let truth_unnecessary = entry.label == Label::MachineRecovered;
            match (predicts_machine, truth_unnecessary) {
                (true, true) => confusion.tp += 1,
                (true, false) => confusion.fp += 1,
                (false, true) => confusion.fn_ += 1,
                (false, false) => confusion.tn += 1,
            }
            confusion.judged += 1;
            if answer.abstain.is_some() {
                confusion.abstained += 1;
            }
            if let Some(confidence) = answer.confidence {
                confusion.confidences.push(confidence);
            }
        }
    }
    let kind_rows: Vec<Value> = kinds
        .iter()
        .map(|(kind, stat)| {
            json!({
                "kind": kind,
                "count": stat.count,
                "resolved_by_human": stat.labels.get("resolved_by_human").copied().unwrap_or(0),
                "machine_recovered": stat.labels.get("machine_recovered").copied().unwrap_or(0),
                "abandoned": stat.labels.get("abandoned").copied().unwrap_or(0),
                "still_open": stat.labels.get("still_open").copied().unwrap_or(0),
            })
        })
        .collect();
    let total = entries.len();
    json!({
        "version": 1,
        "root": root.to_string_lossy(),
        "runs_scanned": runs_scanned,
        "runs_without_ledger": runs_without_ledger,
        "events": total,
        "kinds": kind_rows,
        "latency": {
            "observed": latency.observed,
            "under_30s": latency.under_30s,
            "under_5min": latency.under_5min,
            "over_5min": latency.over_5min,
        },
        "coverage": {
            "labeled": labeled,
            "unlabeled": unlabeled,
            "labeled_ratio": if total == 0 { 0.0 } else { labeled as f64 / total as f64 },
        },
        "judge": confusion.to_value(),
    })
}

#[derive(Default)]
struct KindStat {
    count: usize,
    labels: BTreeMap<&'static str, usize>,
}

#[derive(Default)]
struct LatencyStat {
    observed: usize,
    under_30s: usize,
    under_5min: usize,
    over_5min: usize,
}

/// 判定模型与默认策略的混淆矩阵。
///
/// 正面类 = 「这次升级本可以不惊动人」(确定性事实:machine_recovered)。
/// 默认策略(一律交回人)在该类上的召回为 0——这正是判定层的潜在增量。
#[derive(Default)]
struct Confusion {
    judged: usize,
    tp: usize,
    fp: usize,
    fn_: usize,
    tn: usize,
    abstained: usize,
    confidences: Vec<f64>,
}

impl Confusion {
    fn to_value(&self) -> Value {
        let precision = if self.tp + self.fp == 0 {
            0.0
        } else {
            self.tp as f64 / (self.tp + self.fp) as f64
        };
        let recall = if self.tp + self.fn_ == 0 {
            0.0
        } else {
            self.tp as f64 / (self.tp + self.fn_) as f64
        };
        let f1 = if precision + recall == 0.0 {
            0.0
        } else {
            2.0 * precision * recall / (precision + recall)
        };
        let mut confidences = self.confidences.clone();
        confidences.sort_by(|a, b| a.total_cmp(b));
        let median = if confidences.is_empty() {
            None
        } else {
            Some(confidences[confidences.len() / 2])
        };
        json!({
            "judged": self.judged,
            "abstained": self.abstained,
            "confusion": {
                "tp": self.tp, "fp": self.fp, "fn": self.fn_, "tn": self.tn,
            },
            "precision": precision,
            "recall": recall,
            "f1": f1,
            "confidence_median": median,
        })
    }
}

/// 语料导出:每行一条升级点 + 标签 + 判定卡(可直接喂 decide 咨询)。
fn write_corpus(path: &Path, entries: &[Entry]) -> Result<()> {
    let mut text = String::new();
    for entry in entries {
        let line = json!({
            "run_id": entry.run_id,
            "card_id": entry.event.card.card_id,
            "kind": entry.event.card.kind.as_str(),
            "step": entry.event.card.step_id,
            "phase": entry.event.card.phase,
            "reason": entry.event.card.reason,
            "error_code": entry.event.card.error_code,
            "attempt": entry.event.card.attempt,
            "read_only": entry.event.card.read_only,
            "side_effect_possible": entry.event.card.side_effect_possible,
            "route_defect": entry.event.card.route_defect,
            "declared_escalates": entry.event.card.declared_escalates,
            "label": entry.label.as_str(),
            "latency_ms": entry.latency_ms,
            "at_ms": entry.event.ts_ms,
            "card": entry.event.card,
        });
        text.push_str(&line.to_string());
        text.push('\n');
    }
    std::fs::write(path, text).map_err(io)
}

/// 请求导出:每行一条 System One 请求体(与 decide 咨询同题——语料标签
/// 与在线咨询问的是同一道题)。
fn write_requests(path: &Path, entries: &[Entry]) -> Result<()> {
    let mut text = String::new();
    for entry in entries {
        let request = actl_core::systemone::escalation_request(&entry.event.card);
        let line = json!({
            "card_id": entry.event.card.card_id,
            "label": entry.label.as_str(),
            "request": request,
        });
        text.push_str(&line.to_string());
        text.push('\n');
    }
    std::fs::write(path, text).map_err(io)
}

/// 处置名(供报告引用;与 actl-core::escalation 同名)。
#[allow(dead_code)]
fn disposition_names() -> [&'static str; 4] {
    [
        Disposition::EscalateToHuman.as_str(),
        Disposition::MachineRetry.as_str(),
        Disposition::ObserveMore.as_str(),
        Disposition::Abort.as_str(),
    ]
}

/// 分类学全集(供报告校验语料覆盖)。
#[allow(dead_code)]
fn kinds() -> &'static [EscalationKind] {
    EscalationKind::all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: EscalationKind, ts_ms: u64) -> EscalationEvent {
        let card = actl_core::escalation::build_card(&actl_core::escalation::CardInput {
            run_id: "run-1",
            step_id: "step-1",
            phase: "run",
            kind,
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
        .expect("card builds");
        EscalationEvent::from_card(&card, ts_ms)
    }

    #[test]
    fn labels_are_derived_from_the_reported_facts() {
        assert!(Label::ResolvedByHuman.labeled());
        assert!(Label::MachineRecovered.labeled());
        assert!(Label::Abandoned.labeled());
        assert!(
            !Label::StillOpen.labeled(),
            "an unresolved upgrade is a coverage gap, not a label"
        );
    }

    #[test]
    fn a_corrupt_ledger_line_is_skipped_not_fatal() {
        let dir = std::env::temp_dir().join(format!(
            "devtools-escalation-{}",
            actl_core::snapshot::new_snapshot_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("escalations.jsonl");
        let good = serde_json::to_string(&event(EscalationKind::ObservationTransient, 10)).unwrap();
        std::fs::write(&path, format!("{{broken\n{good}\n")).unwrap();
        let events = read_events(&path);
        assert_eq!(events.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_confusion_matrix_counts_both_directions() {
        let confusion = Confusion {
            tp: 3,
            fp: 1,
            fn_: 2,
            tn: 4,
            judged: 10,
            ..Confusion::default()
        };
        let value = confusion.to_value();
        assert_eq!(value["confusion"]["tp"], 3);
        assert_eq!(value["confusion"]["fn"], 2);
        assert!((value["precision"].as_f64().unwrap() - 0.75).abs() < 1e-9);
        assert!((value["recall"].as_f64().unwrap() - 0.6).abs() < 1e-9);
    }

    #[test]
    fn an_empty_corpus_reports_zero_coverage_rather_than_a_division_error() {
        let report = build_report(&[], &BTreeMap::new(), 0, 0, Path::new("."));
        assert_eq!(report["events"], 0);
        assert_eq!(report["coverage"]["labeled_ratio"], 0.0);
        assert_eq!(report["judge"]["judged"], 0);
    }
}
