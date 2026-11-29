//! 升级判定离线校准(何时该人工介入):语料构建 + 确定性标注 + 指标。
//!
//! 语料来源三处,全部本地:
//! - 升级事件流水(`flows/<id>/escalations.jsonl`)——typed 升级点;
//! - run 存档(`flows/<id>/state.json`)——事后状态与最后更新时刻;
//! - 控制记录(`history/*.jsonl` 里的 `control_request`,task 槽 = run id)——
//!   续跑的时刻、来源(`signal_control`/`cli`)与阶段(requested/accepted/failed)。
//!
//! **零网络**:模型打标走既有 decide 通道(审计行 `responder=escalation`),
//! 本工具只做确定性的语料构建与评估——ground truth 全部由落盘事实推导,
//! 不用模型。
//!
//! 标注口径(docs/85 §7)——**标签只陈述落盘事实,不替事实做解释**:
//! - `resolved_by_human`:升级点之后有**被接受的**续跑,且来源为显示端
//!   (`signal_control`——人在面板点「继续」);
//! - `resolved_by_caller`:有被接受的续跑但来源为 CLI——终端里的人与 agent
//!   不可区分,**不计入**「是否需要人」的判定矩阵(真值未知不硬猜);
//! - `machine_recovered`:无续跑而 run 自己走完——这次升级本可以不惊动人;
//! - `abandoned`:无续跑且 run 失败/停止,或停在暂停/待核对超过陈旧阈值;
//! - `still_open`:停在暂停/待核对且尚未超时——未决,不计语料。
//!
//! 已知局限:误触赦免(pardon)触发的自动续跑由显示端派发,来源同为
//! `signal_control`——会被记成 `resolved_by_human`。来源是调用方自报字段
//! (`source_verified=false`),按诚实调用方假设。

use crate::{Args, Result, io};
use actl_core::escalation::EscalationEvent;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

/// 停在暂停/待核对的 run 多久没动即视为弃置(分钟;`--stale-minutes` 可调)。
const DEFAULT_STALE_MINUTES: u64 = 24 * 60;
/// 控制记录里代表"显示端面板"的来源值——人点「继续」的唯一诚实信号。
const HUMAN_SOURCE: &str = "signal_control";

/// 语料条目的确定性标签。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Label {
    /// 升级点之后有被接受的续跑,来源为显示端面板。
    ResolvedByHuman,
    /// 有被接受的续跑,来源为 CLI(人或 agent 不可区分)。
    ResolvedByCaller,
    /// 无续跑而 run 自己走完——升级本可以不惊动人。
    MachineRecovered,
    /// 无续跑且 run 失败/停止,或停太久没人管——升级未被消费。
    Abandoned,
    /// 停在暂停/待核对且尚未超时——未决,不计语料。
    StillOpen,
}

impl Label {
    fn as_str(self) -> &'static str {
        match self {
            Self::ResolvedByHuman => "resolved_by_human",
            Self::ResolvedByCaller => "resolved_by_caller",
            Self::MachineRecovered => "machine_recovered",
            Self::Abandoned => "abandoned",
            Self::StillOpen => "still_open",
        }
    }

    /// 是否有确定结局(未决条目是覆盖缺口,不是标签)。
    fn labeled(self) -> bool {
        !matches!(self, Self::StillOpen)
    }

    /// 「是否需要人」的真值是否确定——CLI 续跑分不清人与 agent,不进矩阵。
    fn human_need_known(self) -> bool {
        !matches!(self, Self::StillOpen | Self::ResolvedByCaller)
    }
}

/// 一次续跑请求的控制记录:时刻、来源、是否被接受。
struct ResumeRecord {
    ts_ms: u64,
    source: String,
    accepted: bool,
    /// 自动续跑标注(control_request data.auto,docs/85 §7):显示端修复
    /// 探测驱动的派发是真·机器处置,校准归 machine_recovered,不冒充
    /// 真人接管。旧记录缺字段 = false(人与 agent 不可区分的 caller 面)。
    auto: bool,
}

/// 语料条目:一次升级事件 + 确定性标签 + 接管延迟。
struct Entry {
    run_id: String,
    run_status: Option<String>,
    event: EscalationEvent,
    label: Label,
    latency_ms: Option<u64>,
}

/// 一个 run 的落盘事实:升级流水 + 事后状态 + 最后更新时刻。
struct RunFacts {
    id: String,
    events: Vec<EscalationEvent>,
    status: Option<String>,
    updated_ms: Option<u64>,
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
    let stale_minutes = args.number("stale-minutes", DEFAULT_STALE_MINUTES, 0, 525_600)?;
    let now_ms = actl_core::state::unix_ms();
    let mut runs: Vec<RunFacts> = Vec::new();
    let mut runs_scanned = 0usize;
    let mut runs_without_ledger = 0usize;
    if let Ok(dirs) = std::fs::read_dir(root.join("flows")) {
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
            let (status, updated_ms) = read_state(&dir.join("state.json"));
            runs.push(RunFacts {
                id: run_id.to_owned(),
                events,
                status,
                updated_ms,
            });
        }
    }
    let run_ids: BTreeSet<String> = runs.iter().map(|run| run.id.clone()).collect();
    let controls = read_control_records(&root, &run_ids);
    let stale_after_ms = stale_minutes * 60_000;
    let mut entries: Vec<Entry> = Vec::new();
    for run in runs {
        let empty: Vec<ResumeRecord> = Vec::new();
        let resumes = controls.get(&run.id).unwrap_or(&empty);
        let age_ms = run.updated_ms.map(|at| now_ms.saturating_sub(at));
        for event in run.events {
            let (label, latency_ms) = label_of(
                event.ts_ms,
                resumes,
                run.status.as_deref(),
                age_ms,
                stale_after_ms,
            );
            entries.push(Entry {
                run_id: run.id.clone(),
                run_status: run.status.clone(),
                event,
                label,
                latency_ms,
            });
        }
    }
    entries.sort_by(|a, b| {
        a.event
            .ts_ms
            .cmp(&b.event.ts_ms)
            .then(a.event.card.card_id.cmp(&b.event.card.card_id))
    });
    let audit = read_audit(&root.join("decision-audit.jsonl"));
    let report = build_report(
        &entries,
        &audit,
        runs_scanned,
        runs_without_ledger,
        &root,
        stale_minutes,
    );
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

/// 读 run 的事后状态(完成/失败/仍开着)与最后更新时刻。
fn read_state(path: &Path) -> (Option<String>, Option<u64>) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return (None, None);
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return (None, None);
    };
    (
        value["status"].as_str().map(str::to_owned),
        value["updated_ms"].as_u64(),
    )
}

/// 确定性标注(纯函数):先看升级点之后有没有**被接受的**续跑——自动续跑
/// (probe 驱动,auto=true)是机器处置,归 machine_recovered;其余按来源
/// 分人/调用方;没有续跑才看 run 的结局。仅请求过或失败的续跑不算接管。
fn label_of(
    event_ts: u64,
    resumes: &[ResumeRecord],
    status: Option<&str>,
    age_ms: Option<u64>,
    stale_after_ms: u64,
) -> (Label, Option<u64>) {
    if let Some(resume) = resumes
        .iter()
        .filter(|record| record.accepted && record.ts_ms >= event_ts)
        .min_by_key(|record| record.ts_ms)
    {
        if resume.auto {
            return (Label::MachineRecovered, None);
        }
        let label = if resume.source == HUMAN_SOURCE {
            Label::ResolvedByHuman
        } else {
            Label::ResolvedByCaller
        };
        return (label, Some(resume.ts_ms - event_ts));
    }
    let label = match status {
        Some("completed") => Label::MachineRecovered,
        Some("failed") | Some("stopped") => Label::Abandoned,
        _ if age_ms.is_some_and(|age| age >= stale_after_ms) => Label::Abandoned,
        _ => Label::StillOpen,
    };
    (label, None)
}

/// 单遍扫描 history/,按 task 槽(= run id)归集续跑控制记录。
///
/// 读首行的 `task_id` 即可判断归属,命中才读全文。不走时间线接口的最新
/// N 条窗口:流程步骤的日志同挂 run id,长流程里早期的人工接管记录会被
/// 窗口挤掉(2026-11-23 种子实跑实证)。
fn read_control_records(
    root: &Path,
    run_ids: &BTreeSet<String>,
) -> BTreeMap<String, Vec<ResumeRecord>> {
    let mut out: BTreeMap<String, Vec<ResumeRecord>> = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(root.join("history")) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.extension().is_some_and(|e| e == "jsonl")
            || !entry.file_type().is_ok_and(|t| t.is_file())
        {
            continue;
        }
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        let mut lines = BufReader::new(file).lines();
        let Some(Ok(first)) = lines.next() else {
            continue;
        };
        let Ok(header) = serde_json::from_str::<Value>(&first) else {
            continue;
        };
        let Some(run_id) = header["task_id"].as_str() else {
            continue;
        };
        if !run_ids.contains(run_id) {
            continue;
        }
        let records = out.entry(run_id.to_owned()).or_default();
        for line in std::iter::once(Ok(first)).chain(lines) {
            let Ok(line) = line else {
                break;
            };
            if let Some(record) = control_record(&line) {
                records.push(record);
            }
        }
        records.sort_by_key(|record| record.ts_ms);
    }
    out
}

/// 单行日志 → 续跑控制记录(非续跑请求返回 None)。
fn control_record(line: &str) -> Option<ResumeRecord> {
    let value: Value = serde_json::from_str(line).ok()?;
    if value["event"].as_str() != Some("control_request")
        || value["data"]["action"].as_str() != Some("resume")
    {
        return None;
    }
    Some(ResumeRecord {
        ts_ms: value["ts_ms"].as_u64()?,
        source: value["data"]["source"]
            .as_str()
            .unwrap_or("unknown")
            .to_owned(),
        accepted: value["data"]["stage"].as_str() == Some("accepted"),
        auto: value["data"]["auto"] == serde_json::Value::Bool(true),
    })
}

/// 读 decide 审计行里的升级判定应答(responder=escalation)。
/// provider 报错的行不是应答——不进矩阵。
fn read_audit(path: &Path) -> BTreeMap<String, JudgeAnswer> {
    let mut answers = BTreeMap::new();
    let Ok(text) = std::fs::read_to_string(path) else {
        return answers;
    };
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value["responder"].as_str() != Some("escalation") || value.get("error").is_some() {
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
    stale_minutes: u64,
) -> Value {
    let mut kinds: BTreeMap<&str, KindStat> = BTreeMap::new();
    let mut latency = LatencyStat::default();
    let mut labeled = 0usize;
    let mut unlabeled = 0usize;
    let mut caller_resolved = 0usize;
    let mut confusion = Confusion::default();
    for entry in entries {
        let stat = kinds.entry(entry.event.card.kind.as_str()).or_default();
        stat.count += 1;
        *stat.labels.entry(entry.label.as_str()).or_insert(0) += 1;
        if entry.event.card.route_defect {
            stat.route_defect += 1;
        }
        if entry.label.labeled() {
            labeled += 1;
        } else {
            unlabeled += 1;
        }
        if entry.label == Label::ResolvedByCaller {
            caller_resolved += 1;
        }
        // 接管延迟只对真人有意义——CLI 续跑的分不清人与 agent。
        if let (Label::ResolvedByHuman, Some(ms)) = (entry.label, entry.latency_ms) {
            latency.observed += 1;
            if ms < 30_000 {
                latency.under_30s += 1;
            } else if ms < 300_000 {
                latency.under_5min += 1;
            } else {
                latency.over_5min += 1;
            }
        }
        // 判定模型 vs 确定性事实:只统计真值确定且有应答的条目。
        if let (Some(answer), true) = (
            audit.get(&entry.event.card.card_id),
            entry.label.human_need_known(),
        ) {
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
            let count = |label: &str| stat.labels.get(label).copied().unwrap_or(0);
            json!({
                "kind": kind,
                "count": stat.count,
                "resolved_by_human": count("resolved_by_human"),
                "resolved_by_caller": count("resolved_by_caller"),
                "machine_recovered": count("machine_recovered"),
                "abandoned": count("abandoned"),
                "still_open": count("still_open"),
                "route_defect": stat.route_defect,
            })
        })
        .collect();
    let total = entries.len();
    json!({
        "version": 1,
        "root": root.to_string_lossy(),
        "basis": {
            "human_source": HUMAN_SOURCE,
            "stale_minutes": stale_minutes,
        },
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
            "resolved_by_caller": caller_resolved,
            "labeled_ratio": if total == 0 { 0.0 } else { labeled as f64 / total as f64 },
        },
        "judge": confusion.to_value(),
    })
}

#[derive(Default)]
struct KindStat {
    count: usize,
    labels: BTreeMap<&'static str, usize>,
    route_defect: usize,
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

/// 语料导出:每行一条升级点 + 标签 + run 结局 + 判定卡(可直接喂 decide 咨询)。
fn write_corpus(path: &Path, entries: &[Entry]) -> Result<()> {
    let mut text = String::new();
    for entry in entries {
        let line = json!({
            "run_id": entry.run_id,
            "run_status": entry.run_status,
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

#[cfg(test)]
mod tests {
    use super::*;
    use actl_core::escalation::EscalationKind;

    fn event_of(kind: EscalationKind, ts_ms: u64, route_defect: bool) -> EscalationEvent {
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
            route_defect,
        })
        .expect("card builds");
        EscalationEvent::from_card(&card, ts_ms)
    }

    fn event(kind: EscalationKind, ts_ms: u64) -> EscalationEvent {
        event_of(kind, ts_ms, false)
    }

    fn resume(ts_ms: u64, source: &str, accepted: bool) -> ResumeRecord {
        ResumeRecord {
            ts_ms,
            source: source.into(),
            accepted,
            auto: false,
        }
    }

    #[test]
    fn labels_are_derived_from_the_reported_facts() {
        for label in [
            Label::ResolvedByHuman,
            Label::ResolvedByCaller,
            Label::MachineRecovered,
            Label::Abandoned,
        ] {
            assert!(label.labeled(), "{label:?} has a determined outcome");
        }
        assert!(
            !Label::StillOpen.labeled(),
            "an unresolved upgrade is a coverage gap, not a label"
        );
        assert!(
            !Label::ResolvedByCaller.human_need_known(),
            "a CLI resume cannot tell a human from an agent"
        );
        assert!(Label::ResolvedByHuman.human_need_known());
        assert!(Label::MachineRecovered.human_need_known());
        assert!(Label::Abandoned.human_need_known());
    }

    #[test]
    fn only_an_accepted_resume_is_a_takeover_and_the_source_decides_who() {
        let resumes = [
            resume(10_000, "cli", false),
            resume(20_000, HUMAN_SOURCE, true),
        ];
        assert_eq!(
            label_of(1_000, &resumes, Some("completed"), None, u64::MAX),
            (Label::ResolvedByHuman, Some(19_000)),
            "the accepted record decides; the bare request is skipped"
        );
        let resumes = [resume(20_000, "cli", true)];
        assert_eq!(
            label_of(1_000, &resumes, Some("completed"), None, u64::MAX),
            (Label::ResolvedByCaller, Some(19_000))
        );
    }

    #[test]
    fn a_resume_that_only_requested_or_failed_is_not_a_takeover() {
        let resumes = [
            resume(20_000, HUMAN_SOURCE, false),
            resume(30_000, "cli", false),
        ];
        assert_eq!(
            label_of(1_000, &resumes, Some("paused"), Some(60_000), 3_600_000),
            (Label::StillOpen, None)
        );
    }

    #[test]
    fn a_resume_before_the_event_does_not_resolve_it() {
        let resumes = [resume(500, HUMAN_SOURCE, true)];
        assert_eq!(
            label_of(1_000, &resumes, Some("paused"), Some(60_000), 3_600_000),
            (Label::StillOpen, None)
        );
    }

    #[test]
    fn an_untouched_pause_turns_abandoned_once_it_goes_stale() {
        for status in ["paused", "needs_review", "running"] {
            assert_eq!(
                label_of(1_000, &[], Some(status), Some(60_000), 3_600_000),
                (Label::StillOpen, None),
                "{status}: fresh runs are still open"
            );
            assert_eq!(
                label_of(1_000, &[], Some(status), Some(3_600_000), 3_600_000),
                (Label::Abandoned, None),
                "{status}: stale runs are abandoned"
            );
        }
        assert_eq!(
            label_of(1_000, &[], None, None, 0),
            (Label::StillOpen, None),
            "an unreadable state stays unknown — never guessed into a label"
        );
    }

    #[test]
    fn final_outcomes_label_runs_nobody_resumed() {
        assert_eq!(
            label_of(1_000, &[], Some("completed"), None, 0),
            (Label::MachineRecovered, None)
        );
        for status in ["failed", "stopped"] {
            assert_eq!(
                label_of(1_000, &[], Some(status), Some(0), u64::MAX),
                (Label::Abandoned, None)
            );
        }
    }

    #[test]
    fn control_records_are_bucketed_by_run_and_survive_a_corrupt_neighbour() {
        let root = std::env::temp_dir().join(format!(
            "devtools-escalation-controls-{}",
            actl_core::snapshot::new_snapshot_id()
        ));
        let history = root.join("history");
        std::fs::create_dir_all(&history).unwrap();
        let record = |task: &str, source: &str, stage: &str| {
            format!(
                "{{\"version\":1,\"task_id\":\"{task}\",\"seq\":1,\"ts_ms\":5000,\"event\":\"call_started\"}}\n\
                 {{\"version\":1,\"task_id\":\"{task}\",\"seq\":2,\"ts_ms\":6000,\"event\":\"control_request\",\"data\":{{\"action\":\"resume\",\"source\":\"{source}\",\"stage\":\"{stage}\"}}}}\n"
            )
        };
        std::fs::write(
            history.join("control-a.jsonl"),
            record("run-1", "cli", "requested"),
        )
        .unwrap();
        std::fs::write(
            history.join("control-b.jsonl"),
            record("run-1", HUMAN_SOURCE, "accepted"),
        )
        .unwrap();
        std::fs::write(
            history.join("control-c.jsonl"),
            record("run-2", HUMAN_SOURCE, "accepted"),
        )
        .unwrap();
        std::fs::write(history.join("broken.jsonl"), "{not json\n").unwrap();
        std::fs::write(
            history.join("control-d.txt"),
            record("run-1", "cli", "accepted"),
        )
        .unwrap();
        let scoped: BTreeSet<String> = ["run-1".to_owned()].into_iter().collect();
        let found = read_control_records(&root, &scoped);
        let run_1 = &found["run-1"];
        assert_eq!(run_1.len(), 2, "only run-1's journals are read");
        assert_eq!(run_1.iter().filter(|r| r.accepted).count(), 1);
        assert_eq!(run_1[1].source, HUMAN_SOURCE, "sorted by time");
        assert!(!found.contains_key("run-2"));
        let _ = std::fs::remove_dir_all(root);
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
        let report = build_report(
            &[],
            &BTreeMap::new(),
            0,
            0,
            Path::new("."),
            DEFAULT_STALE_MINUTES,
        );
        assert_eq!(report["events"], 0);
        assert_eq!(report["coverage"]["labeled_ratio"], 0.0);
        assert_eq!(report["judge"]["judged"], 0);
        assert_eq!(report["basis"]["stale_minutes"], 1440);
        assert_eq!(report["basis"]["human_source"], HUMAN_SOURCE);
    }

    #[test]
    fn caller_resolutions_stay_out_of_the_matrix_and_route_defects_are_counted() {
        let mut audit: BTreeMap<String, JudgeAnswer> = BTreeMap::new();
        let caller = event_of(EscalationKind::ObservationTransient, 1_000, true);
        let human = event_of(EscalationKind::UnknownPopup, 2_000, false);
        for card in [&caller.card, &human.card] {
            audit.insert(
                card.card_id.clone(),
                JudgeAnswer {
                    choice: Some("machine_retry".into()),
                    abstain: None,
                    confidence: Some(0.9),
                },
            );
        }
        let entries = [
            Entry {
                run_id: "run-1".into(),
                run_status: Some("paused".into()),
                event: caller,
                label: Label::ResolvedByCaller,
                latency_ms: Some(500),
            },
            Entry {
                run_id: "run-2".into(),
                run_status: Some("paused".into()),
                event: human,
                label: Label::Abandoned,
                latency_ms: None,
            },
        ];
        let report = build_report(&entries, &audit, 2, 0, Path::new("."), 0);
        assert_eq!(
            report["judge"]["judged"], 1,
            "only the caller-resolved one is excluded"
        );
        assert_eq!(report["judge"]["confusion"]["fp"], 1);
        assert_eq!(
            report["latency"]["observed"], 0,
            "CLI latency is not human latency"
        );
        assert_eq!(report["coverage"]["resolved_by_caller"], 1);
        let transient = report["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == "observation_transient")
            .unwrap();
        assert_eq!(transient["resolved_by_caller"], 1);
        assert_eq!(transient["route_defect"], 1);
    }
}
