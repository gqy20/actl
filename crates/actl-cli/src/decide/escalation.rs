//! decide 的升级判定咨询形态(何时该人工介入):判别式决策模型在四个处置里
//! 选一个,或弃权交回人。纯咨询——不执行、不授权、不改流程状态。
//!
//! 提问构造在 `actl-core::systemone`(协议层单一实现):离线校准语料与在线
//! 咨询问的是同一道题,故语料标签可直接迁移到线上判定。
//!
//! 判读纪律与决策卡同源:`none` 强制入选项(模型有真实弃权出口)、幻觉拒绝
//! (应答必须 ∈ offered)、置信 0.5 与领先裕度 0.3 双门槛。

use actl_core::CtlError;
use actl_core::escalation::EscalationCard;
use std::time::Instant;

use super::{Decision, Provider, judge_pick};

/// 升级判定咨询:问一次,答一个处置或弃权。
pub(super) fn escalation_consult(
    card: &EscalationCard,
    provider: &dyn Provider,
    min_confidence: f64,
) -> Result<Decision, CtlError> {
    let request = actl_core::systemone::escalation_request(card);
    let started = Instant::now();
    let (model, answers) = provider.ask(&request)?;
    let provider_ms = started.elapsed().as_millis() as u64;
    let verdict = judge_pick(&request, &answers, min_confidence)?;
    Ok(Decision {
        card_id: card.card_id.clone(),
        choice: verdict.choice,
        abstain: verdict.abstain,
        confidence: verdict.confidence,
        top_choice: verdict.top_choice,
        resolved: None,
        family: None,
        blocking: None,
        answers: None,
        candidates_sent: verdict.candidates_sent,
        dangerous_filtered: 0,
        provider_ms: Some(provider_ms),
        model,
    })
}
