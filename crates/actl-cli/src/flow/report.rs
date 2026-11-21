//! flow 状态读出面:flow-status / flow-resume / flow-evidence 的输出构造。
//!
//! 与执行面(预检、派发、Host 适配器)分离——读出面纯派生自 run 存档,
//! 不产生副作用;升级判定摘要(typed 分类 + 合法处置集 + 授权建议)在此
//! 由升级事件流水读出(协议见 docs/06 §7.11)。

use actl_core::{CtlError, ErrorCode};
use actl_flow::{
    engine::{self, Run, Status},
    store::Store,
};
use serde_json::{Value, json};

/// 模板文件字节指纹(FNV-1a 双通道,与 handoff::plan_fingerprint 同算法族):
/// flow-status 陈旧计划提示用——重读模板重算,与冻结时记录不一致即提示
/// "模板已改,重试仍跑旧路线"。防对冻结计划验证新修复(ROADMAP 实录废过两次)。
fn bytes_fingerprint(bytes: &[u8]) -> String {
    let (mut h1, mut h2) = (0xcbf2_9ce4_8422_2325u64, 0x9e37_79b9_7f4a_7c15u64);
    for &b in bytes {
        h1 = (h1 ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        h2 = (h2 ^ u64::from(b).rotate_left(7)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h1:016x}{h2:016x}")
}
/// flow-run 时旁车记录源模板(路径+字节指纹);失败不阻断——提示性特征。
pub(super) fn record_source(store: &Store, file: &str) {
    let Ok(template) = std::path::Path::new(file).canonicalize() else {
        return;
    };
    let Ok(bytes) = std::fs::read(&template) else {
        return;
    };
    let record = json!({
        "path": template.to_string_lossy(),
        "fingerprint": bytes_fingerprint(&bytes),
        "recorded_ms": actl_core::state::unix_ms(),
    });
    if let Ok(text) = serde_json::to_vec(&record) {
        let _ = std::fs::write(store.dir.join("source.json"), text);
    }
}
/// 陈旧计划提示:模板字节指纹与冻结记录比对。旧流程无 source.json 时返回
/// null(零噪音);模板不可读时 changed=null 并说明原因,不臆断。
fn template_hint(store: &Store) -> Value {
    let Some(record) = std::fs::read(store.dir.join("source.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    else {
        return Value::Null;
    };
    let path = record["path"].as_str().unwrap_or_default().to_owned();
    let frozen = record["fingerprint"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    match std::fs::read(&path) {
        Ok(bytes) => {
            let changed = frozen != bytes_fingerprint(&bytes);
            json!({
                "source_path": path,
                "changed": changed,
                "hint": if changed { "模板已改，重试仍跑冻结的旧路线；验证新修复需新任务" } else { "" },
            })
        }
        Err(_) => json!({"source_path": path, "changed": null, "hint": "模板不可读，无法比对"}),
    }
}
/// 升级判定摘要(供 flow-status 读):**人读三行 + detail 折叠**(docs/06
/// §7.11 摘要面)——顶层 what/choices/grant 一行答一个问题,机器字段
/// (卡本体)整体收进 detail 供 agent 与校准语料 join,一个不少。
///
/// 优先用流水里的最新一条判定卡(引擎在升级点落的);流水缺失(旧运行或
/// 落盘失败)→ 按 run.reason 归类出三行,choices 落通用兜底——不臆造
/// 没有的选项。
fn escalation_summary(store: &Store, run: &Run) -> Option<Value> {
    let summary_from = |card: &actl_core::escalation::EscalationCard| -> Value {
        let zh = actl_core::escalation::zh_summary(card);
        json!({
            "what": zh.what,
            "choices": zh.choices,
            "grant": zh.grant,
            "detail": detail(card),
        })
    };
    if let Ok(events) = store.read_escalations()
        && let Some(last) = events.last()
    {
        return Some(summary_from(&last.card));
    }
    let reason = run.reason.as_deref()?;
    let kind = actl_core::escalation::classify(reason, None, false)?;
    let card = actl_core::escalation::build_card(&actl_core::escalation::CardInput {
        run_id: &run.id,
        step_id: run
            .steps
            .iter()
            .find(|s| s.error_code.is_some())
            .map(|s| s.id.as_str())
            .unwrap_or("unknown"),
        phase: "unknown",
        kind,
        reason,
        error_code: None,
        attempt: 0,
        ctx: actl_core::escalation::StepContext::default(),
        declared_escalates: true,
        route_defect: false,
    })
    .ok()?;
    Some(summary_from(&card))
}

/// 判定卡的机器面(detail 折叠层):字段与卡协议一致,agent 与校准语料
/// 按 card_id join 用;人读面不看这一层。
fn detail(card: &actl_core::escalation::EscalationCard) -> Value {
    json!({
        "kind": card.kind.as_str(),
        "step": card.step_id,
        "phase": card.phase,
        "card_id": card.card_id,
        "reason": card.reason,
        "error_code": card.error_code,
        "attempt": card.attempt,
        "read_only": card.read_only,
        "side_effect_possible": card.side_effect_possible,
        "route_defect": card.route_defect,
        "declared_escalates": card.declared_escalates,
        "options": card.options.iter().map(|option| json!({
            "disposition": option.disposition.as_str(),
            "description": option.description,
            "preconditions": option.preconditions.iter()
                .map(|p| serde_json::to_value(p).unwrap_or(Value::Null))
                .collect::<Vec<_>>(),
            "duplicate_risk": option.duplicate_risk,
        })).collect::<Vec<_>>(),
        "consent": card.consent.as_ref().map(|advice| json!({
            "suggested_tier": advice.suggested_tier,
            "rationale": advice.rationale,
            "destructive": advice.destructive,
        })),
    })
}
pub(super) fn state(store: &Store) -> Result<Value, CtlError> {
    let (plan, run) = store.load()?;
    let active = store.active()?;
    let interrupted = run.status == Status::Running && !active;
    let mut value = json!({"run":run,"runner_active":active,"interrupted":interrupted,"pause_requested":store.pause_requested(),"template":template_hint(store)});
    // 静态 needs_review:uncertain 写步在裸 resume 下不会重跑(引擎只允许
    // --retry-step 显式授权)——裸 resume 两度被误读成"执行了没生效"
    // (docs/80 改写重放轮 007),按 DX 结构化为可复制的重试命令。
    if let Some(hint) = retry_hint(&run) {
        value["retry_hint"] = hint;
    }
    // 弹层门禁上抛(运行时治理第一轮):popup_pending 不是步骤失败,是
    // "前台有未知弹窗,按纪律先判读"——给出判读入口与续跑命令。
    if run
        .reason
        .as_deref()
        .is_some_and(|reason| reason.starts_with("popup_pending:"))
    {
        value["popup_hint"] = json!({
            "note": "unknown front-layer popup blocked the step; inspect before resuming",
            "inspect": "actl front-report <step --app>",
            "evidence": "actl flow-evidence --id <id>",
            "resume": format!("actl flow-resume --id {}", run.id),
        });
    }
    // AMBIGUOUS 目标串联(docs/63):候选即应答面——暂停记录里直接给
    // 候选清单与可复制的 --pick 命令,不强迫调用方再去读 state 文件。
    if let Some(ambiguous) = run
        .steps
        .iter()
        .find(|s| {
            s.status == actl_flow::engine::StepStatus::Pending
                && s.ambiguous.as_ref().is_some_and(|a| a.picked.is_none())
        })
        .and_then(|s| s.ambiguous.as_ref())
    {
        value["ambiguous_hint"] = json!({
            "step_target": ambiguous.target,
            "snapshot_id": ambiguous.snapshot_id,
            "candidates": ambiguous.candidates,
            "answer": format!(
                "actl flow-resume --id {} --pick <@eN>",
                run.id
            ),
        });
    }
    // 升级判定(何时该人工介入):typed 分类 + 合法处置集 + 授权档位建议。
    // 原始 reason 字符串保持不变——这里只做只读派生,既有消费者不受影响。
    if let Some(summary) = escalation_summary(store, &run) {
        value["escalation"] = summary;
    }
    // 版本谱系(flow-revise,运行时治理第二轮):有修订史的 run 展示
    // 只追加的版本事件链(版本/指纹/理由/diff)——修订是显式操作,不是
    // "模板漂移告警"要防的作弊路径。
    let lineage = actl_flow::revise::lineage(&store.dir);
    if !lineage.is_empty() {
        value["revisions"] =
            serde_json::to_value(&lineage).map_err(|e| CtlError::internal(e.to_string()))?;
    }
    // 探索运行:附探索状态(动作/决策计数、token 审计)与悬挂决策卡。
    // 卡即应答入口(flow-resume --decision <id>);其余证据按省略纪律不进协议面。
    if plan.explore.is_some()
        && let Some(state) = actl_flow::explore::load(store)?
    {
        value["explore"] = json!({
            "task": state.spec.task,
            "app": state.spec.app,
            "actions": state.actions,
            "decisions": state.decisions,
            "observations": state.observations,
            "errors": state.errors,
            "budgets": {
                "actions": state.spec.budgets.actions,
                "decisions": state.spec.budgets.decisions,
                "wall_ms": state.spec.budgets.wall_ms,
            },
            "widened": state.widened,
            "frames_truncated": state.frames_truncated,
            "goal_retries": state.goal_retries,
            "goal_window": state.goal_window,
            "snapshot_id": state.snapshot_id,
            "anchor_transfers": state.anchor_transfers,
            "priors": state.spec.priors,
            "texts": state.spec.texts,
            "tried": state.tried,
            "visited_states": state.visited.len(),
            "goal_met": state.goal_met,
            "audit": {
                "observation_bytes": state.audit.observation_bytes,
                "card_bytes": state.audit.card_bytes,
            },
        });
        if let Some(pending) = &state.pending {
            value["decision_card"] = serde_json::to_value(&pending.card)
                .map_err(|e| CtlError::internal(e.to_string()))?;
        }
        if !state.queue.is_empty() {
            value["explore"]["queue"] = json!(state.queue);
        }
    }
    Ok(value)
}
pub(super) fn outcome(store: &Store, run: &Run) -> Result<Value, CtlError> {
    let value = state(store)?;
    if matches!(run.status, Status::Failed | Status::Stopped) {
        let code = if run.status == Status::Stopped {
            ErrorCode::Aborted
        } else {
            run.steps
                .iter()
                .find_map(|s| s.error_code)
                .unwrap_or(ErrorCode::Internal)
        };
        Err(CtlError::with_evidence(code, "workflow halted", value))
    } else {
        Ok(value)
    }
}

/// needs_review 运行的 uncertain 步重试提示:裸 resume 不重跑写步,
/// 命令必须显式给到(误诊教训见 docs/80 改写重放轮 007)。
pub(super) fn retry_hint(run: &Run) -> Option<Value> {
    if run.status != Status::NeedsReview {
        return None;
    }
    let step = run
        .steps
        .iter()
        .find(|s| s.status == engine::StepStatus::Uncertain)?;
    Some(json!({
        "step": step.id,
        "command": format!("actl flow-resume --id {} --retry-step {}", run.id, step.id),
        "note": "plain resume does not re-execute the uncertain write step",
    }))
}
