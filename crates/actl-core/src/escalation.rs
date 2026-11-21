//! 升级判定契约(何时该人工介入):typed 分类学 + 判定卡 + 默认处置。
//!
//! 背景:「何时该人工介入」在本仓原先散落成 20+ 个自由字符串 `reason`
//! (flow 引擎的升级点 + handoff 证据白名单 + explore 预算/僵局),没有枚举、
//! 没有处置集、没有语料。本模块把三者收敛成:
//!
//! - [`EscalationKind`]:升级点的**类型学**(14 类 + 计划内人工检查点);
//! - [`Disposition`]:一次升级的**处置**(交回人 / 机器自愈 / 再观察 / 终止);
//! - [`EscalationCard`]:交给判定层或人看的**判定卡**(≤4 KiB,自包含);
//! - [`EscalationEvent`]:落盘的**升级事件流水**(内容最小化,可 join 校准语料)。
//!
//! 三条边界(红线,不可由判定层越权):
//!
//! 1. **判定永不构成授权**:卡内 [`ConsentAdvice`] 只有"建议档位",类型层面
//!    不存在"授予"字段或方法;实际授予仍只能由显示端 UI 写信任集/预授权。
//! 2. **护栏层不入分类学**:前台门/遮挡/输入锁/元素身份复核是客观事实检测,
//!    不是"要不要人"的判断面,故不进 kind 空间。
//! 3. **判定只提议,执行器才准许**:处置项携带 `preconditions` 与
//!    `duplicate_risk`,由执行器按其既有不变量裁决(只读步才自动重试、
//!    uncertain 写步须显式 `--retry-step`)。判定层不新开任何执行路径。
//!
//! 纯逻辑 crate:无 Windows 依赖、无网络。

use serde::{Deserialize, Serialize};

use crate::{ErrorCode, handoff::Approval};

/// 判定卡序列化硬上限(与决策卡同档,docs/42 §9.2)。
pub const CARD_MAX_BYTES: usize = 4096;

/// 升级点类型学:「这次失败属于哪一类」。
///
/// 归并自 flow 引擎升级点(`engine.rs`/`explore.rs`/`branch.rs`/`freshness.rs`)、
/// handoff 证据 reason 白名单(`flow/src/lib.rs`)、以及 UIA 证据 reason。
/// **终止与让行不入分类学**:`stop_requested`/`pause_requested` 是生命周期
/// 终点而非"需要人判断",混入会污染校准语料。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationKind {
    /// 观察通道瞬态(STALE_REF/TIMEOUT/NOT_FOUND/INTERNAL/observation_failed)
    ObservationTransient,
    /// 观察不完整:虚拟化拒绝/条件观察失败/模式不支持
    ObservationIncomplete,
    /// 目标身份漂移或被禁用
    TargetIdentity,
    /// 多命中歧义(候选待人纠正)
    TargetAmbiguous,
    /// 写步结果不确定:动作**可能已生效**,不得盲目重放
    UncertainWrite,
    /// 后置条件不成立(断言未兑现)
    VerificationFailed,
    /// 前置条件不成立/输出过期/前置检查未过
    PreconditionFailed,
    /// 计划内人工检查点(流程显式 `pause_before`)
    HumanCheckpoint,
    /// 需要真人授权(同意层出卡)
    ConsentRequired,
    /// 授权被拒/用户让行/输入监听不可用
    ConsentDenied,
    /// 未知弹层(unknown 永远上抛,处置归白名单纪律)
    UnknownPopup,
    /// 权限不足:目标以更高完整性级别运行
    PermissionRequired,
    /// 预算耗尽(动作/决策/墙钟)
    BudgetExhausted,
    /// 语义僵局(无可执行候选,需外部裁决)
    SemanticStalemate,
}

impl EscalationKind {
    /// 稳定短名(流水与工具的连接键)。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ObservationTransient => "observation_transient",
            Self::ObservationIncomplete => "observation_incomplete",
            Self::TargetIdentity => "target_identity",
            Self::TargetAmbiguous => "target_ambiguous",
            Self::UncertainWrite => "uncertain_write",
            Self::VerificationFailed => "verification_failed",
            Self::PreconditionFailed => "precondition_failed",
            Self::HumanCheckpoint => "human_checkpoint",
            Self::ConsentRequired => "consent_required",
            Self::ConsentDenied => "consent_denied",
            Self::UnknownPopup => "unknown_popup",
            Self::PermissionRequired => "permission_required",
            Self::BudgetExhausted => "budget_exhausted",
            Self::SemanticStalemate => "semantic_stalemate",
        }
    }

    /// 分类学全集(工具与测试的遍历面)。
    pub fn all() -> &'static [EscalationKind] {
        &[
            Self::ObservationTransient,
            Self::ObservationIncomplete,
            Self::TargetIdentity,
            Self::TargetAmbiguous,
            Self::UncertainWrite,
            Self::VerificationFailed,
            Self::PreconditionFailed,
            Self::HumanCheckpoint,
            Self::ConsentRequired,
            Self::ConsentDenied,
            Self::UnknownPopup,
            Self::PermissionRequired,
            Self::BudgetExhausted,
            Self::SemanticStalemate,
        ]
    }

    /// 人类可读判据(判定卡与流水共用,不改写语义)。
    pub fn rationale(self) -> &'static str {
        match self {
            Self::ObservationTransient => "observation channel returned a transient failure",
            Self::ObservationIncomplete => "observation was incomplete or rejected",
            Self::TargetIdentity => "target identity changed or the target is disabled",
            Self::TargetAmbiguous => "the selector matched more than one element",
            Self::UncertainWrite => "the write may already have taken effect",
            Self::VerificationFailed => "the expected state did not materialize",
            Self::PreconditionFailed => "a precondition did not hold",
            Self::HumanCheckpoint => "the plan asked for a human checkpoint",
            Self::ConsentRequired => "desktop write needs an explicit human grant",
            Self::ConsentDenied => "the human grant was refused, deferred or revoked",
            Self::UnknownPopup => "an unknown popup is covering the target",
            Self::PermissionRequired => "the target runs at a higher integrity level",
            Self::BudgetExhausted => "the run budget is exhausted",
            Self::SemanticStalemate => "no executable candidate remains",
        }
    }

    /// 该类升级是否可能伴随**重复副作用**(重试一个可能已生效的写动作)。
    pub fn duplicate_risk(self) -> bool {
        matches!(self, Self::UncertainWrite)
    }

    /// 中文短名(横条状态词;P1 词表单一来源:显示端各面引用此表,
    /// 不得自造同义词)。与英文 rationale 一一对应。
    pub fn zh_name(self) -> &'static str {
        match self {
            Self::ObservationTransient => "观察瞬时不稳定",
            Self::ObservationIncomplete => "界面读取不完整",
            Self::TargetIdentity => "目标已变化",
            Self::TargetAmbiguous => "多个候选",
            Self::UncertainWrite => "操作未完成",
            Self::VerificationFailed => "待核对结果",
            Self::PreconditionFailed => "条件未满足",
            Self::HumanCheckpoint => "等待继续",
            Self::ConsentRequired => "等待授权",
            Self::ConsentDenied => "已暂停",
            Self::UnknownPopup => "前台有弹窗",
            Self::PermissionRequired => "权限不足",
            Self::BudgetExhausted => "预算已用完",
            Self::SemanticStalemate => "待决策",
        }
    }

    /// 中文一句话(发生了什么;hover 卡/详情/摘要面的 what 行)。
    /// 全角标点,陈述句不带动作指引——指引归 choices 与既有 reason 文案。
    pub fn zh_detail(self) -> &'static str {
        match self {
            Self::ObservationTransient => "暂时无法读取界面状态，通常稍后即可恢复。",
            Self::ObservationIncomplete => "界面信息读取不完整，结果可能不全面。",
            Self::TargetIdentity => "目标元素已变化或不可用，需要重新定位。",
            Self::TargetAmbiguous => "同一选择器命中了多个元素，需要指定其一。",
            Self::UncertainWrite => "写入可能已生效，但结果未确认。",
            Self::VerificationFailed => "预期的界面状态没有出现。",
            Self::PreconditionFailed => "执行前的检查未通过。",
            Self::HumanCheckpoint => "流程在此要求人工核对后再继续。",
            Self::ConsentRequired => "桌面写入需要你在面板上确认。",
            Self::ConsentDenied => "授权未获、被让行或输入监听暂不可用。",
            Self::UnknownPopup => "前台有未认领的弹窗挡住了目标。",
            Self::PermissionRequired => "目标以更高权限运行，无法直接操作。",
            Self::BudgetExhausted => "探索的动作或决策预算已用完。",
            Self::SemanticStalemate => "没有可自动执行的候选，需要外部应答。",
        }
    }
}

/// 归类入口:把散落的 reason 字符串 + 错误码 + 步属性收敛成一个 kind。
///
/// `reason` 允许带 `;` 修饰后缀(`route_defect_suspected`)与 `:step` 段
/// (`popup_pending:<step>`),按前缀匹配。`read_only` 参与判定:`action_failed`
/// 在只读步上是"读失败",在写步上是"可能已生效"。
///
/// 返回 `None` 表示该 reason 不属于升级面(终止/让行/未知),调用方应跳过。
pub fn classify(reason: &str, code: Option<ErrorCode>, read_only: bool) -> Option<EscalationKind> {
    for part in reason.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some(kind) = classify_reason(part, read_only) {
            return Some(kind);
        }
    }
    classify_code(code)
}

fn classify_reason(reason: &str, read_only: bool) -> Option<EscalationKind> {
    let prefix = reason.split(':').next().unwrap_or(reason);
    Some(match prefix {
        // 写侧:动作可能已生效,恢复必须先核验
        "result_unconfirmed" => EscalationKind::UncertainWrite,
        "result_observation_failed" => EscalationKind::VerificationFailed,
        "verification_failed" => EscalationKind::VerificationFailed,
        "goal_check_failed" => EscalationKind::VerificationFailed,
        "action_failed" => {
            if read_only {
                EscalationKind::ObservationTransient
            } else {
                EscalationKind::UncertainWrite
            }
        }
        "section_failure" => EscalationKind::VerificationFailed,
        // 人机边界
        "checkpoint" => EscalationKind::HumanCheckpoint,
        "handoff_pending" => EscalationKind::ConsentRequired,
        "human_takeover_or_grant_expired"
        | "user_deferred"
        | "user_paused"
        | "input_monitor_unavailable"
        | "handoff_panel_unavailable"
        | "companion_missing"
        | "companion_unresponsive" => EscalationKind::ConsentDenied,
        // 界面
        "popup_pending" => EscalationKind::UnknownPopup,
        "ambiguous_target" => EscalationKind::TargetAmbiguous,
        "target_identity_changed" | "target_disabled" => EscalationKind::TargetIdentity,
        // 观察
        "observation_failed" => EscalationKind::ObservationTransient,
        "observation_incomplete"
        | "virtualized_probe_rejected"
        | "pattern_unsupported"
        | "condition_observation_failed" => EscalationKind::ObservationIncomplete,
        // 编排
        "output_freshness_failed" | "precondition_failed" => EscalationKind::PreconditionFailed,
        "budget_exhausted" => EscalationKind::BudgetExhausted,
        "decision_pending" | "spec_rejected" => EscalationKind::SemanticStalemate,
        "no_candidates" => EscalationKind::SemanticStalemate,
        _ => return None,
    })
}

/// 错误码兜底归类(reason 未知或为空时)。
fn classify_code(code: Option<ErrorCode>) -> Option<EscalationKind> {
    Some(match code? {
        ErrorCode::PermDenied => EscalationKind::PermissionRequired,
        ErrorCode::Ambiguous => EscalationKind::TargetAmbiguous,
        ErrorCode::StaleRef | ErrorCode::Timeout | ErrorCode::NotFound | ErrorCode::Internal => {
            EscalationKind::ObservationTransient
        }
        ErrorCode::AssertionFailed => EscalationKind::VerificationFailed,
        ErrorCode::NotActionable => EscalationKind::TargetIdentity,
        // PROTOCOL/ABORTED/PROVIDER_UNAVAILABLE 不是"需要人判断"的升级面:
        // 协议错由调用方改参数,中止是生命周期终点,provider 故障由裁决层自己降级。
        ErrorCode::Protocol | ErrorCode::Aborted | ErrorCode::ProviderUnavailable => return None,
    })
}

/// 一次升级的处置。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    /// 交回人:run 进 needs_review,面板出卡等人裁决。
    EscalateToHuman,
    /// 机器自愈:在既有有界预算内重试/重查。
    MachineRetry,
    /// 再观察一轮:受墙钟预算约束,不惊动人。
    ObserveMore,
    /// 终止:不惊动人,run 以失败收口。
    Abort,
}

impl Disposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EscalateToHuman => "escalate_to_human",
            Self::MachineRetry => "machine_retry",
            Self::ObserveMore => "observe_more",
            Self::Abort => "abort",
        }
    }

    /// 人类可读标签(判定卡选项描述)。
    pub fn label(self) -> &'static str {
        match self {
            Self::EscalateToHuman => "hand back to a human now",
            Self::MachineRetry => "let the machine recover within the existing budget",
            Self::ObserveMore => "observe once more before bothering the human",
            Self::Abort => "stop here without asking the human",
        }
    }
}

/// 处置的前置条件:执行器"准许"该处置所需的判据。
/// 判定层只读不改——它不创造授权,只暴露条件。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Precondition {
    /// 步骤只读(写步重试存在重复副作用,须显式 `--retry-step`)
    ReadOnlyStep,
    /// 有界恢复预算未耗尽
    RecoveryBudget,
    /// 步骤带后置条件谓词(可核验结果再决定)
    VerifyPredicate,
    /// 墙钟预算未耗尽
    WallClockBudget,
}

/// 一个可选项(处置 + 条件 + 风险)。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DispositionSpec {
    pub disposition: Disposition,
    /// 选项描述(进判定卡的 criteria,≤120 字符)。
    pub description: String,
    /// 执行器准许该处置所需的前置条件。
    pub preconditions: Vec<Precondition>,
    /// 该处置可能引发重复副作用(重试一个可能已生效的写动作)。
    pub duplicate_risk: bool,
}

/// 步骤属性:决定处置条件与授权建议。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StepContext {
    /// 步骤只读(只读步才可自动重试,`bounded.rs` 强制)。
    pub read_only: bool,
    /// 步骤有外部副作用(写步)。
    pub side_effect_possible: bool,
    /// 动作不可逆(删除/发送/格式化一类)。
    pub destructive: bool,
    /// 有界恢复预算未耗尽。
    pub recovery_budget_remaining: bool,
    /// 步骤带后置条件谓词。
    pub verify_predicate: bool,
    /// 墙钟预算未耗尽。
    pub wall_clock_budget_remaining: bool,
}

/// 生成该步骤在本次升级下的合法选项集。
///
/// **完全双向**:四个处置对所有 kind 恒可见(用户裁定:判定层可提议降级)。
/// 安全不靠"藏选项"而靠**条件与风险随项披露**——`preconditions` 与
/// `duplicate_risk` 随项同行,执行器按其既有不变量裁决,判定层无从越权。
pub fn dispositions(kind: EscalationKind, ctx: &StepContext) -> Vec<DispositionSpec> {
    let mut machine_retry_preconditions = Vec::new();
    if ctx.read_only {
        machine_retry_preconditions.push(Precondition::ReadOnlyStep);
    }
    if ctx.recovery_budget_remaining {
        machine_retry_preconditions.push(Precondition::RecoveryBudget);
    }
    if ctx.verify_predicate {
        machine_retry_preconditions.push(Precondition::VerifyPredicate);
    }
    let mut observe_more_preconditions = Vec::new();
    if ctx.wall_clock_budget_remaining {
        observe_more_preconditions.push(Precondition::WallClockBudget);
    }
    vec![
        DispositionSpec {
            disposition: Disposition::EscalateToHuman,
            description: format!("{}: {}", kind.as_str(), kind.rationale()),
            preconditions: Vec::new(),
            duplicate_risk: false,
        },
        DispositionSpec {
            disposition: Disposition::MachineRetry,
            description: "retry or re-observe within the existing bounded budget".into(),
            preconditions: machine_retry_preconditions,
            duplicate_risk: kind.duplicate_risk() || (ctx.side_effect_possible && !ctx.read_only),
        },
        DispositionSpec {
            disposition: Disposition::ObserveMore,
            description: "wait and observe once more before spending human attention".into(),
            preconditions: observe_more_preconditions,
            duplicate_risk: false,
        },
        DispositionSpec {
            disposition: Disposition::Abort,
            description: "stop the run without asking the human".into(),
            preconditions: Vec::new(),
            duplicate_risk: false,
        },
    ]
}

/// 授权档位建议。**仅为建议**——类型层面不存在授予能力。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsentTier {
    /// 单次授权(最短命:空闲 60s / 总长 10min 失效)。
    Expiring,
    /// 一次确认,同任务不因空闲或总长失效。
    OncePerRun,
    /// 会话内常驻(需用户点一次;用户输入只让行不撤销)。
    Standing,
    /// 常驻 + 指纹信任集(跨运行复用,模板变更即失效)。
    TrustFingerprint,
}

impl ConsentTier {
    /// 映射到同意层的授权档位。`TrustFingerprint` 的"指纹"部分由显示端
    /// 写入信任集,声明本身不构成授权(同 `Approval::Standing` 语义)。
    pub fn approval(self) -> Approval {
        match self {
            Self::Expiring => Approval::Expiring,
            Self::OncePerRun => Approval::OncePerRun,
            Self::Standing | Self::TrustFingerprint => Approval::Standing,
        }
    }
}

/// 授权档位建议(不含任何授予语义)。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConsentAdvice {
    pub suggested_tier: ConsentTier,
    /// 建议理由(≤160 字符)。
    pub rationale: String,
    /// 动作不可逆。
    pub destructive: bool,
}

/// 升级判定卡:自包含、硬上限 4 KiB。
///
/// 卡是**判定层与人共同的输入**:判定层在 `options` 里选一个,人看
/// `kind`/`reason`/`options`/`consent` 做裁决。卡不含屏幕文本、窗口标题、
/// 按键——内容最小化。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EscalationCard {
    pub version: u32,
    /// 确定性卡 id:对 (run_id, step_id, kind, attempt) 取指纹,
    /// 语料 join 键(同一升级点重算得到同一 id)。
    pub card_id: String,
    pub kind: EscalationKind,
    pub step_id: String,
    /// 升级发生的相位(run / verify / resume_check / before / explore)。
    pub phase: String,
    /// 原始 reason(≤200 字符,便于人对照既有文档)。
    pub reason: String,
    pub error_code: Option<ErrorCode>,
    pub attempt: u32,
    pub read_only: bool,
    pub side_effect_possible: bool,
    /// 同码连续 ≥3 次:路线坏了,不是瞬态。
    pub route_defect: bool,
    /// 计划声明的处置是否"惊动人"(判定基线:人本来要不要被打扰)。
    pub declared_escalates: DeclaredEscalates,
    /// 合法选项集(判定层只在此集合内选)。
    pub options: Vec<DispositionSpec>,
    /// 授权档位建议(只读步为 None)。
    pub consent: Option<ConsentAdvice>,
}

/// 判定卡构建输入。
pub struct CardInput<'a> {
    pub run_id: &'a str,
    pub step_id: &'a str,
    pub phase: &'a str,
    pub kind: EscalationKind,
    pub reason: &'a str,
    pub error_code: Option<ErrorCode>,
    pub attempt: u32,
    pub ctx: StepContext,
    /// 计划声明的处置是否"惊动人"(见 [`DeclaredEscalates`] 语义说明)。
    pub declared_escalates: DeclaredEscalates,
    /// 同码连续 ≥3 次(路线坏了)。
    pub route_defect: bool,
}

/// 计划声明的处置是否"惊动人"。flow 的三种声明策略(pause / fail /
/// skip_section)在处置面上没有一一对应关系,故只记"是否惊动人"这一个
/// 判定问题真正关心的量;具体策略见 run 存档里的 plan.json。
pub type DeclaredEscalates = bool;

fn clip(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

/// 确定性卡 id:对 (run_id, step_id, kind, attempt) 取 FNV-1a 双通道 128 位
/// 指纹(复用 `handoff::fingerprint_bytes`,同一哈希实现不重复)。
pub fn card_id(run_id: &str, step_id: &str, kind: EscalationKind, attempt: u32) -> String {
    let value = serde_json::json!({
        "run": run_id,
        "step": step_id,
        "kind": kind.as_str(),
        "attempt": attempt,
    });
    crate::handoff::fingerprint_bytes(&serde_json::to_vec(&value).unwrap_or_default())
}

/// 授权建议:只读步不涉授权;不可逆动作建议"一次确认";其余按最短档位。
fn advise_consent(ctx: &StepContext) -> Option<ConsentAdvice> {
    if !ctx.side_effect_possible {
        return None;
    }
    if ctx.destructive {
        Some(ConsentAdvice {
            suggested_tier: ConsentTier::OncePerRun,
            rationale: "irreversible action: one explicit confirmation covers this run".into(),
            destructive: true,
        })
    } else {
        Some(ConsentAdvice {
            suggested_tier: ConsentTier::Expiring,
            rationale: "routine desktop write: a single short-lived grant is enough".into(),
            destructive: false,
        })
    }
}

/// 构建判定卡。确定性压缩:reason 与 rationale 按字符上限截断;
/// 全部字段上限之和理论最大 ~2 KiB,超限返回 PROTOCOL(防御路径)。
pub fn build_card(input: &CardInput<'_>) -> Result<EscalationCard, crate::CtlError> {
    let card = EscalationCard {
        version: 1,
        card_id: card_id(input.run_id, input.step_id, input.kind, input.attempt),
        kind: input.kind,
        step_id: clip(input.step_id, 80),
        phase: clip(input.phase, 40),
        reason: clip(input.reason, 200),
        error_code: input.error_code,
        attempt: input.attempt,
        read_only: input.ctx.read_only,
        side_effect_possible: input.ctx.side_effect_possible,
        route_defect: input.route_defect,
        declared_escalates: input.declared_escalates,
        options: dispositions(input.kind, &input.ctx),
        consent: advise_consent(&input.ctx),
    };
    if card_bytes(&card) > CARD_MAX_BYTES {
        return Err(crate::CtlError::protocol(
            "escalation card exceeds the 4 KiB protocol limit",
        ));
    }
    Ok(card)
}

/// 卡的序列化字节数(协议上限校验面)。
pub fn card_bytes(card: &EscalationCard) -> usize {
    serde_json::to_vec(card).unwrap_or_default().len()
}

// ─── 中文摘要面(P2:"人读三行"的唯一来源;显示端横条/hover 与 CLI
// flow-status 摘要共用,不得各造一套) ─────────────────────────────

/// 人读摘要:一行答一个问题——发生了什么 / 能做什么 / 要不要授权。
/// 机器细节(卡本体)不在此层,由调用方折叠进 detail。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ZhSummary {
    /// 发生了什么(一句陈述,全角标点)。
    pub what: String,
    /// 能做什么(除"交回人"之外的处置选项串,`·` 分隔;含风险标注)。
    pub choices: String,
    /// 要不要授权(None = 无需新增授权,调用方决定省略还是显式说"无需")。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<String>,
}

/// 处置项的中文短标签(从卡的 options 派生,不改写语义)。
/// 前提条件不进人读摘要——执行器按既有不变量裁决,摘要只标**风险**
/// (重复生效);给模型看的完整前提走 systemone 提问构造,两条各司其职。
fn zh_choice_label(spec: &DispositionSpec) -> Option<String> {
    let label = match spec.disposition {
        // escalate_to_human 是"已停在等人"的现状,不进 choices;
        Disposition::EscalateToHuman => return None,
        Disposition::MachineRetry => {
            if spec.duplicate_risk {
                "再试一次（有重复生效风险）"
            } else {
                "让机器再试一次"
            }
        }
        Disposition::ObserveMore => "再观察一轮",
        Disposition::Abort => "就此停止",
    };
    Some(label.to_owned())
}

/// 授权建议的中文(一行)。None = 只读步无需授权。
pub fn zh_grant(advice: Option<&ConsentAdvice>) -> Option<String> {
    let advice = advice?;
    Some(if advice.destructive {
        "包含不可逆操作（删除/发送类），建议逐次确认".to_owned()
    } else {
        match advice.suggested_tier {
            ConsentTier::Expiring => "单次授权即可",
            ConsentTier::OncePerRun => "一次确认即可，无需常驻",
            ConsentTier::Standing | ConsentTier::TrustFingerprint => {
                "常用流程可考虑预授权（仅你可开启）"
            }
        }
        .to_owned()
    })
}

/// 从判定卡生成人读摘要。确定性:同一张卡摘要逐字相同(单测钉住)。
pub fn zh_summary(card: &EscalationCard) -> ZhSummary {
    let choices = card
        .options
        .iter()
        .filter_map(zh_choice_label)
        .collect::<Vec<_>>()
        .join(" · ");
    ZhSummary {
        what: card.kind.zh_detail().to_owned(),
        choices: if choices.is_empty() {
            "核对后继续，或就此停止".to_owned()
        } else {
            choices
        },
        grant: zh_grant(card.consent.as_ref()),
    }
}

/// 升级事件流水条目:判定卡 + 发生时刻。卡内容最小化(无屏幕文本/标题/
/// 按键),流水行即卡的一行 JSON,便于按 `card_id` join 校准语料。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EscalationEvent {
    /// 事件时刻(unix 毫秒)。
    pub ts_ms: u64,
    #[serde(flatten)]
    pub card: EscalationCard,
}

impl EscalationEvent {
    /// 由判定卡派生流水条目。
    pub fn from_card(card: &EscalationCard, ts_ms: u64) -> Self {
        Self {
            ts_ms,
            card: card.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx_read_only() -> StepContext {
        StepContext {
            read_only: true,
            wall_clock_budget_remaining: true,
            ..StepContext::default()
        }
    }

    fn ctx_write() -> StepContext {
        StepContext {
            read_only: false,
            side_effect_possible: true,
            wall_clock_budget_remaining: true,
            ..StepContext::default()
        }
    }

    #[test]
    fn every_kind_has_a_unique_stable_name() {
        let mut names: Vec<&str> = EscalationKind::all().iter().map(|k| k.as_str()).collect();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total, "kind names must be unique");
        assert_eq!(names.len(), 14, "the taxonomy is a closed set of 14");
    }

    #[test]
    fn lifecycle_reasons_are_not_escalations() {
        // 终止与让行不是"需要人判断",混入会污染校准语料。
        for reason in ["stop_requested", "pause_requested", ""] {
            assert!(
                classify(reason, None, false).is_none(),
                "{reason} must not classify as an escalation"
            );
        }
    }

    #[test]
    fn classifies_flow_reasons_to_kinds() {
        let cases: &[(&str, bool, EscalationKind)] = &[
            ("result_unconfirmed", false, EscalationKind::UncertainWrite),
            (
                "result_observation_failed",
                false,
                EscalationKind::VerificationFailed,
            ),
            (
                "verification_failed",
                false,
                EscalationKind::VerificationFailed,
            ),
            ("action_failed", false, EscalationKind::UncertainWrite),
            ("action_failed", true, EscalationKind::ObservationTransient),
            (
                "section_failure:step-2",
                false,
                EscalationKind::VerificationFailed,
            ),
            ("checkpoint", false, EscalationKind::HumanCheckpoint),
            ("handoff_pending", false, EscalationKind::ConsentRequired),
            (
                "human_takeover_or_grant_expired",
                false,
                EscalationKind::ConsentDenied,
            ),
            ("user_deferred", false, EscalationKind::ConsentDenied),
            ("user_paused", false, EscalationKind::ConsentDenied),
            (
                "input_monitor_unavailable",
                false,
                EscalationKind::ConsentDenied,
            ),
            ("popup_pending:step-3", false, EscalationKind::UnknownPopup),
            (
                "ambiguous_target:step-1",
                false,
                EscalationKind::TargetAmbiguous,
            ),
            (
                "target_identity_changed",
                false,
                EscalationKind::TargetIdentity,
            ),
            ("target_disabled", false, EscalationKind::TargetIdentity),
            (
                "observation_failed",
                true,
                EscalationKind::ObservationTransient,
            ),
            (
                "observation_incomplete",
                true,
                EscalationKind::ObservationIncomplete,
            ),
            (
                "virtualized_probe_rejected",
                true,
                EscalationKind::ObservationIncomplete,
            ),
            (
                "pattern_unsupported",
                true,
                EscalationKind::ObservationIncomplete,
            ),
            (
                "condition_observation_failed",
                true,
                EscalationKind::ObservationIncomplete,
            ),
            (
                "output_freshness_failed",
                true,
                EscalationKind::PreconditionFailed,
            ),
            (
                "precondition_failed",
                true,
                EscalationKind::PreconditionFailed,
            ),
            (
                "budget_exhausted:wall",
                true,
                EscalationKind::BudgetExhausted,
            ),
            (
                "budget_exhausted:actions",
                true,
                EscalationKind::BudgetExhausted,
            ),
            ("decision_pending", true, EscalationKind::SemanticStalemate),
            ("spec_rejected", true, EscalationKind::SemanticStalemate),
            ("no_candidates", true, EscalationKind::SemanticStalemate),
            (
                "goal_check_failed",
                true,
                EscalationKind::VerificationFailed,
            ),
        ];
        for (reason, read_only, expected) in cases {
            assert_eq!(
                classify(reason, None, *read_only),
                Some(*expected),
                "reason {reason}"
            );
        }
    }

    #[test]
    fn route_defect_suffix_does_not_hide_the_base_kind() {
        assert_eq!(
            classify("verification_failed;route_defect_suspected", None, false),
            Some(EscalationKind::VerificationFailed)
        );
        assert_eq!(
            classify("result_unconfirmed;route_defect_suspected", None, false),
            Some(EscalationKind::UncertainWrite)
        );
    }

    #[test]
    fn falls_back_to_error_code_when_reason_is_unknown() {
        assert_eq!(
            classify("some_future_reason", Some(ErrorCode::PermDenied), false),
            Some(EscalationKind::PermissionRequired)
        );
        assert_eq!(
            classify("", Some(ErrorCode::Timeout), true),
            Some(EscalationKind::ObservationTransient)
        );
        assert_eq!(
            classify("", Some(ErrorCode::Ambiguous), true),
            Some(EscalationKind::TargetAmbiguous)
        );
        assert_eq!(
            classify("", Some(ErrorCode::AssertionFailed), true),
            Some(EscalationKind::VerificationFailed)
        );
        // 协议错/中止/provider 故障不是"需要人判断"的升级面
        assert_eq!(classify("", Some(ErrorCode::Protocol), false), None);
        assert_eq!(classify("", Some(ErrorCode::Aborted), false), None);
        assert_eq!(
            classify("", Some(ErrorCode::ProviderUnavailable), false),
            None
        );
    }

    #[test]
    fn options_are_complete_and_carry_risk_metadata() {
        let options = dispositions(EscalationKind::UncertainWrite, &ctx_write());
        assert_eq!(
            options.len(),
            4,
            "fully bidirectional: every kind offers 4 options"
        );
        assert!(
            options
                .iter()
                .any(|o| o.disposition == Disposition::MachineRetry && o.duplicate_risk),
            "a write-side retry must disclose duplicate risk"
        );
        assert!(
            !options
                .iter()
                .any(|o| o.disposition == Disposition::MachineRetry
                    && o.preconditions.contains(&Precondition::ReadOnlyStep)),
            "a write step must not claim the read-only precondition"
        );
    }

    #[test]
    fn read_only_retry_declares_the_read_only_precondition() {
        let options = dispositions(EscalationKind::ObservationTransient, &ctx_read_only());
        let retry = options
            .iter()
            .find(|o| o.disposition == Disposition::MachineRetry)
            .expect("machine retry option");
        assert!(retry.preconditions.contains(&Precondition::ReadOnlyStep));
        assert!(!retry.duplicate_risk);
    }

    #[test]
    fn card_id_is_deterministic_and_jointable() {
        let a = card_id("run-1", "step-2", EscalationKind::UnknownPopup, 1);
        let b = card_id("run-1", "step-2", EscalationKind::UnknownPopup, 1);
        let c = card_id("run-1", "step-2", EscalationKind::UnknownPopup, 2);
        assert_eq!(a, b, "same upgrade point must produce the same card id");
        assert_ne!(a, c, "a different attempt is a different upgrade point");
        assert_eq!(a.len(), 32, "FNV-1a dual channel renders 128 bits as hex");
    }

    #[test]
    fn card_stays_within_the_protocol_limit() {
        let card = build_card(&CardInput {
            run_id: "run-1",
            step_id: "step-1",
            phase: "run",
            kind: EscalationKind::UncertainWrite,
            reason: &"x".repeat(400),
            error_code: Some(ErrorCode::AssertionFailed),
            attempt: 3,
            ctx: ctx_write(),
            declared_escalates: true,
            route_defect: true,
        })
        .expect("card builds");
        assert!(card_bytes(&card) <= CARD_MAX_BYTES);
        assert_eq!(card.reason.chars().count(), 200, "reason is clipped");
    }

    #[test]
    fn consent_advice_never_grants() {
        let read_only = build_card(&CardInput {
            run_id: "r",
            step_id: "s",
            phase: "run",
            kind: EscalationKind::ObservationTransient,
            reason: "observation_failed",
            error_code: None,
            attempt: 1,
            ctx: ctx_read_only(),
            declared_escalates: true,
            route_defect: false,
        })
        .expect("card builds");
        assert!(
            read_only.consent.is_none(),
            "read-only steps need no consent advice"
        );

        let write = build_card(&CardInput {
            run_id: "r",
            step_id: "s",
            phase: "run",
            kind: EscalationKind::ConsentRequired,
            reason: "handoff_pending",
            error_code: None,
            attempt: 1,
            ctx: ctx_write(),
            declared_escalates: true,
            route_defect: false,
        })
        .expect("card builds");
        let advice = write.consent.expect("write steps carry an advice");
        assert_eq!(advice.suggested_tier, ConsentTier::Expiring);
        assert!(!advice.destructive);
        assert_eq!(
            advice.suggested_tier.approval(),
            Approval::Expiring,
            "advice maps onto the existing consent tiers"
        );
    }

    #[test]
    fn destructive_writes_advise_one_confirmation_per_run() {
        let card = build_card(&CardInput {
            run_id: "r",
            step_id: "s",
            phase: "run",
            kind: EscalationKind::ConsentRequired,
            reason: "handoff_pending",
            error_code: None,
            attempt: 1,
            ctx: StepContext {
                read_only: false,
                side_effect_possible: true,
                destructive: true,
                wall_clock_budget_remaining: true,
                ..StepContext::default()
            },
            declared_escalates: true,
            route_defect: false,
        })
        .expect("card builds");
        let advice = card.consent.expect("advice");
        assert_eq!(advice.suggested_tier, ConsentTier::OncePerRun);
        assert!(advice.destructive);
    }

    #[test]
    fn zh_tables_cover_every_kind_with_distinct_words() {
        for kind in EscalationKind::all() {
            let (name, detail) = (kind.zh_name(), kind.zh_detail());
            assert!(!name.is_empty() && !detail.is_empty());
            assert!(
                name.chars().count() <= 10,
                "banner word stays short: {name}"
            );
            assert!(
                detail.ends_with('。'),
                "detail is a full sentence: {detail}"
            );
        }
        let names: Vec<&str> = EscalationKind::all().iter().map(|k| k.zh_name()).collect();
        let mut sorted = names.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(names.len(), sorted.len(), "banner words must be distinct");
    }

    #[test]
    fn zh_summary_answers_the_three_questions() {
        let card = build_card(&CardInput {
            run_id: "r",
            step_id: "s",
            phase: "run",
            kind: EscalationKind::UncertainWrite,
            reason: "action_failed",
            error_code: None,
            attempt: 2,
            ctx: ctx_write(),
            declared_escalates: true,
            route_defect: false,
        })
        .expect("card builds");
        let zh = zh_summary(&card);
        assert_eq!(zh.what, "写入可能已生效，但结果未确认。");
        assert!(
            zh.choices.contains("再试一次（有重复生效风险）"),
            "the duplicate risk travels with the choice: {}",
            zh.choices
        );
        assert!(zh.choices.contains("就此停止"));
        assert_eq!(zh.grant.as_deref(), Some("单次授权即可"));
    }

    #[test]
    fn zh_summary_of_a_read_only_pause_is_clean() {
        let card = build_card(&CardInput {
            run_id: "r",
            step_id: "s",
            phase: "run",
            kind: EscalationKind::HumanCheckpoint,
            reason: "checkpoint",
            error_code: None,
            attempt: 0,
            ctx: ctx_read_only(),
            declared_escalates: true,
            route_defect: false,
        })
        .expect("card builds");
        let zh = zh_summary(&card);
        assert_eq!(zh.what, "流程在此要求人工核对后再继续。");
        assert_eq!(
            zh.grant, None,
            "a read-only checkpoint needs no grant advice"
        );
        assert!(
            !zh.choices.contains("（有重复生效风险）"),
            "a read-only retry must not carry the duplicate-risk label: {}",
            zh.choices
        );
    }

    #[test]
    fn destructive_grant_is_explicit_about_irreversibility() {
        let card = build_card(&CardInput {
            run_id: "r",
            step_id: "s",
            phase: "run",
            kind: EscalationKind::ConsentRequired,
            reason: "handoff_pending",
            error_code: None,
            attempt: 1,
            ctx: StepContext {
                read_only: false,
                side_effect_possible: true,
                destructive: true,
                ..StepContext::default()
            },
            declared_escalates: true,
            route_defect: false,
        })
        .expect("card builds");
        let zh = zh_summary(&card);
        assert_eq!(
            zh.grant.as_deref(),
            Some("包含不可逆操作（删除/发送类），建议逐次确认")
        );
    }

    #[test]
    fn event_keeps_the_declared_disposition_separate() {
        let card = build_card(&CardInput {
            run_id: "r",
            step_id: "s",
            phase: "verify",
            kind: EscalationKind::VerificationFailed,
            reason: "verification_failed",
            error_code: Some(ErrorCode::AssertionFailed),
            attempt: 2,
            ctx: ctx_write(),
            declared_escalates: false,
            route_defect: false,
        })
        .expect("card builds");
        let event = EscalationEvent::from_card(&card, 1_700_000_000_000);
        assert!(
            !event.card.declared_escalates,
            "the declared policy decides whether the human is needed"
        );
        assert_eq!(event.card.card_id, card.card_id);
        assert_eq!(event.ts_ms, 1_700_000_000_000);
    }
}
