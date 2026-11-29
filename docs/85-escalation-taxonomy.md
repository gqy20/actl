# 85 · 升级判定分类学与校准

关联：[设计蓝图 §7.11](06-design-blueprint.md) · [决策卡协议](42-exploration-mode.md) · [Jev 集成提案](08-agent-cli-jev-design-proposal.md) · [执行恢复](47-execution-recovery.md)

> 本文记录「何时该人工介入」的**分类学契约**（现行）与**离线校准方法**（待实施）。
> 协议面的权威位置在 [06 §7.11](06-design-blueprint.md)；本文只展开分类学全表、
> 归类规则、语料口径与校准流程。

## 1. 问题：判断被埋在三个不同的层里

「何时该人工介入」在协议上曾混作三件事，各自的判断面与可调性完全不同：

| 层 | 问题 | 性质 | 可调性 |
|---|---|---|---|
| 授权层 | 要不要真人点一次同意 | 二值、确定性 | 可调（出卡档位、信任集、预授权） |
| 护栏层 | 机械上能不能动 | 客观事实检测（前台/遮挡/输入锁/元素身份） | 不可调——信任不修复物理世界 |
| 升级层 | 这次失败值不值得惊动人 | 判断 + 资源分配 | 可调，但需要语料才可调 |

本仓只做第三层。护栏层的拒绝不因任何判断而放宽；授权层的授予权始终在显示端 UI。

升级层此前没有形态：流程引擎把升级写成 20 余个自由字符串 `reason`
（`verification_failed` / `popup_pending:<step>` / `ambiguous_target:<step>` /
`result_unconfirmed` / `budget_exhausted:<x>` / `decision_pending` …），
没有类型、没有处置集、没有数据。于是两种截然不同的失败得到同等待遇：
读侧瞬态（`STALE_REF`/`TIMEOUT`/`NOT_FOUND`/`INTERNAL`，有界恢复已认定的观察通道瞬态）
与真正死路都停在人面前。

## 2. 分类学（14 类）

`actl-core::escalation::EscalationKind`。归类**按 reason 前缀**匹配，
允许 `;` 修饰后缀（`route_defect_suspected`）与 `:step` 段（`popup_pending:<step>`）。

| 组 | kind | 归并的 reason | 读侧/写侧 |
|---|---|---|---|
| 观察 | `observation_transient` | `observation_failed`；错误码 `STALE_REF`/`TIMEOUT`/`NOT_FOUND`/`INTERNAL` | 读侧为主 |
| | `observation_incomplete` | `observation_incomplete`/`virtualized_probe_rejected`/`pattern_unsupported`/`condition_observation_failed` | 读侧 |
| | `target_identity` | `target_identity_changed`/`target_disabled` | 读侧 |
| | `target_ambiguous` | `ambiguous_target:<step>`；错误码 `AMBIGUOUS` | 读侧 |
| 写侧 | `uncertain_write` | `result_unconfirmed`/`action_failed`（写步） | 写侧 |
| | `verification_failed` | `verification_failed`/`result_observation_failed`/`goal_check_failed`/`section_failure:<step>` | 两侧 |
| | `precondition_failed` | `precondition_failed`/`output_freshness_failed` | 读侧 |
| 人机边界 | `human_checkpoint` | `checkpoint` | 计划内 |
| | `consent_required` | `handoff_pending` | — |
| | `consent_denied` | `user_deferred`/`user_paused`/`human_takeover_or_grant_expired`/`input_monitor_unavailable`/`handoff_panel_unavailable`/`companion_missing` | — |
| | `unknown_popup` | `popup_pending:<step>` | — |
| | `permission_required` | 错误码 `PERM_DENIED` | — |
| 预算僵局 | `budget_exhausted` | `budget_exhausted:actions\|wall\|decisions` | 读侧 |
| | `semantic_stalemate` | `decision_pending`/`spec_rejected`/`no_candidates` | 读侧 |

**不入分类学**：`stop_requested`（生命周期终点）、`pause_requested`（让行）、
错误码 `PROTOCOL`/`ABORTED`/`PROVIDER_UNAVAILABLE`（协议错由调用方改参数、
中止是终点、provider 故障由裁决层自己降级）。把非升级面混进语料，
会让校准出来的「该不该惊动人」被生命周期终点稀释。

## 3. 处置集：判定只提议，执行器才准许

`Disposition` 四项，对所有 kind 恒可见：

| 处置 | 含义 | 前置条件 | 重复副作用风险 |
|---|---|---|---|
| `escalate_to_human` | 交回人：run 进 `needs_review`，面板出卡等人裁决 | — | 否 |
| `machine_retry` | 在既有有界预算内重试/重查 | 只读步 / 恢复预算余量 / 后置条件谓词 | **写步时为真** |
| `observe_more` | 再观察一轮，不惊动人 | 墙钟预算余量 | 否 |
| `abort` | 终止，不惊动人 | — | 否 |

**安全不变量**：判定层的输出是**提议**，不是授权。执行器按既有不变量裁决——
只读步才自动重试（`bounded.rs` 的 recovery 通道限只读命令），
`uncertain` 写步必须显式 `--retry-step`（引擎不自动重放），
写步失败即置 `Uncertain`（结果可能已生效）。判定层**不新开任何执行路径**。

`machine_retry` 的 `duplicate_risk` 标记随项披露：重试一个可能已生效的写动作
存在重复副作用，这是人做裁决时必须看见的事实。

## 4. 判定卡

`EscalationCard`，≤4 KiB（与决策卡同档）。字段：

```
{version, card_id, kind, step_id, phase, reason, error_code, attempt,
 read_only, side_effect_possible, route_defect, declared_escalates,
 options[4], consent?}
```

- `card_id` = (run_id, step_id, kind, attempt) 的 FNV-1a 双通道 128 位指纹——
  **确定性**，同一升级点重算得同一 id，是语料 join 键。
- `declared_escalates` = 计划声明的处置是否惊动人（`on_failure: pause` 为真）。
  flow 的三种声明策略（pause / fail / skip_section）在处置面上没有一一对应关系，
  故只记「是否惊动人」这一个判定问题真正关心的量；具体策略见 run 存档的 `plan.json`。
- `consent` = 授权档位建议（见 §5），只读步为 `null`。
- 卡内**无屏幕文本、无窗口标题、无按键**——内容最小化。

## 5. 授权建议（同意层维度）

`ConsentAdvice` 只给三样东西：建议档位、理由、动作是否不可逆。

| 档位 | 对应同意层 | 语义 |
|---|---|---|
| `expiring` | `Approval::Expiring` | 单次授权（空闲 60s / 总长 10min 失效） |
| `once_per_run` | `Approval::OncePerRun` | 一次确认，同任务不因空闲或总长失效 |
| `standing` | `Approval::Standing` | 会话内常驻（需用户点一次） |
| `trust_fingerprint` | `Approval::Standing` + 指纹信任集 | 跨运行复用，模板变更即失效 |

**红线**：建议**不是授予**。类型层面不存在授予字段或授予方法；
实际授予仍只能由显示端 UI 写信任集与预授权，agent 不得代开开关、
不得绕过或伪造授予。破坏性判据属应用知识（pack），流程层不可知——
流程层记录的 `destructive` 恒为假，授权建议因此落在最短档。

## 6. 升级事件流水（语料地基）

`%LOCALAPPDATA%\actl\flows/<id>/escalations.jsonl`：append-only，每行一条判定卡
（附 `ts_ms`）。引擎在每个交回人的升级点落一条；计划声明 `auto_resume:
action_failed` 时的**只读瞬态落点也照常留痕**——升级点被机器自愈处理了，
但「这里曾需要决策」的事实进语料，正是 `machine_recovered` 正面类的来源：

| 升级点 | kind |
|---|---|
| 计划内人工检查点（`pause_before`） | `human_checkpoint` |
| 前置检查未过（`before` 相位） | `precondition_failed` |
| 步前弹层门禁上抛 | `unknown_popup` |
| 交接被拒/让行 | `consent_denied` / `consent_required` |
| 多命中歧义 | `target_ambiguous` |
| 写步失败（结果可能已生效） | `uncertain_write` |
| 后置条件未兑现 | `verification_failed` |
| 探索预算耗尽 / 语义僵局 | `budget_exhausted` / `semantic_stalemate` |
| 只读瞬态失败（`auto_resume` 声明下自动续跑前） | `observation_transient` |

纪律：上限 256 行，到达后**停止追加并如实报告**，不静默截断——
语料缺口在覆盖面统计上可见。写失败是诊断旁路，不影响流程走向。
损坏行跳过，不让一行坏数据藏起整份语料。

## 7. 离线校准

校准要回答的是：**哪些升级点其实人一看就秒解、哪些本来机器能自愈、
哪些根本不值得打扰**。ground truth 全部确定性推导，不用模型。
**标签只陈述落盘事实，不替事实做解释**：

| 标签 | 判定 |
|---|---|
| `resolved_by_human` | 升级点之后有**被接受的**续跑（控制记录 `stage=accepted`），且来源为显示端面板（`source=signal_control`——人点「继续」）且非自动派发（无 `auto` 标注）；按接管延迟分桶 |
| `resolved_by_caller` | 有被接受的续跑但来源为 CLI——终端里的人与 agent 不可区分；**不进**判定矩阵（真值未知不硬猜），延迟不计入真人接管延迟 |
| `machine_recovered` | 无续跑而 run 自己走完，或升级点之后有被接受的**自动续跑**（控制记录 `auto=true`：引擎侧只读瞬态自愈 / 显示端修复探测派发）——这次升级本可以不惊动人 |
| `abandoned` | 无续跑且 run 失败/停止；或停在暂停/待核对超过陈旧阈值（`--stale-minutes`，默认 1440）——没人管的升级在此显形 |
| `still_open` | 停在暂停/待核对且尚未超时——**不计入语料**，单列为覆盖率缺口 |

判定矩阵只收「是否需要人」真值确定的条目（`resolved_by_human` /
`machine_recovered` / `abandoned`）。provider 报错的审计行是故障留痕，不是应答。

**续跑记录的读法**：直接扫描 `history/*.jsonl`，按首行 `task_id`（= run id）
归集 `control_request`。不走时间线接口的最新 N 条窗口——流程步骤的日志同挂
run id，长流程里早期的人工接管记录会被窗口挤掉。状态文件读不出的 run 保持
未知（`still_open`），不猜成任何标签。

**自动续跑的两个生产者（2026-11-29 标注解歧）**：引擎侧（`auto_resume:
action_failed` 声明下，只读瞬态失败落点留痕后 5s 结算自动续跑，预算 2/run，
无控制记录→按 run 结局标 machine_recovered）与显示端（修复探测 Retriable
判据派发，控制记录带 `auto=true`→校准归 machine_recovered，不冒充真人接管；
延迟不计）。pardon（误触赦免）**有意保持** `resolved_by_human`：它是人点的
按钮，是人的决定。来源仍是调用方自报字段（`source_verified=false`），按
诚实调用方假设。

### 种子语料

`fixtures/flows/escalation-*.yml` 五条流程在真实引擎上确定性触发五类升级，
用于在有机语料到来之前验证校准管线：

| 种子 | kind | 依赖 |
|---|---|---|
| `escalation-checkpoint` | `human_checkpoint` | 无 |
| `escalation-precondition` | `precondition_failed`（run 步零派发） | 无 |
| `escalation-verify-failed` | `verification_failed` | 无 |
| `escalation-observation-transient` | `observation_transient`（续跑两次，第三次带 `route_defect`） | 无 |
| `escalation-ambiguous` | `target_ambiguous`（`flow-resume --pick @eN` 应答） | 一次性中文计算器 |

全部只读。**必须跑在隔离状态目录**（覆盖 `LOCALAPPDATA`）并给校准工具
传 `--root`——合成事件混进真实语料会带偏校准结论。种子模拟的是错误签名；
真实的瞬态与后置失败来自实际应用状态。引擎侧接线由
`actl-flow/tests/escalation_events.rs` 回归覆盖。

### 工具

`cargo xtask escalate-calibrate [--root DIR] [--stale-minutes N] [--corpus FILE] [--requests FILE] [--report FILE]`

扫描 `flows/*/escalations.jsonl` + `state.json` + `history/` 的续跑控制记录，
产出：按 kind 的标签分布（含 `route_defect` 计数——同码三连是路线坏了，
重试无用）、真人接管延迟分桶（<30s / <5min / >5min）、覆盖面，以及
**判定模型与默认策略的混淆矩阵**——正面类是「本可以不惊动人」
（`machine_recovered`），默认策略（一律交回人）在该类上的召回为 0，
这正是判定层的潜在增量。报告的 `basis` 段声明本次的人来源与陈旧阈值。

`--corpus` 导出语料（每行一条升级点 + 标签 + run 结局 + 判定卡），
`--requests` 导出 System One 请求体——**与 decide 咨询同题**
（提问构造在 `actl-core::systemone`），故语料标签可直接迁移到线上判定。

### 打标闭环

模型打标走既有 decide 通道：把升级事件流水的一行交给
`actl decide --card <文件>`，答录进 `decision-audit.jsonl`
（`responder=escalation`）；校准工具按 `card_id` join 审计行与语料，
算出混淆矩阵与 P/R/F1。工具本身零网络——只有 decide 是出站触点。
端点不可达时审计行带 `error`，校准不计为应答（`judge.judged` 保持 0）。

## 8. 本轮不做

- 不做在线接线：判定层不在线提议处置，流程行为逐位不变。
- 不让判定触及授权授予、护栏层、信任集与预授权写入。
- 不采用弱完成证据——判定卡表达「下一步做什么处置」，不表达「完成了」。
