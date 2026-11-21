//! 升级判定契约(docs/06 §7.9 增补面):分类学全集与 reason→kind 映射表、
//! 判定卡形态、处置项的风险披露面——三者皆 golden 固定,变更即红。

use actl_core::ErrorCode;
use actl_core::escalation::{
    CardInput, ConsentTier, Disposition, EscalationKind, Precondition, StepContext, build_card,
    classify, dispositions,
};

fn policy_golden() -> serde_json::Value {
    serde_json::from_str(include_str!("golden/escalation_policy.json"))
        .expect("escalation_policy.json parses")
}

fn card_golden() -> serde_json::Value {
    serde_json::from_str(include_str!("golden/escalation_card.json"))
        .expect("escalation_card.json parses")
}

/// 分类映射样例表:reason(可带 `;` 后缀与 `:step` 段)、只读标记、错误码。
fn classify_cases() -> Vec<(&'static str, bool, Option<ErrorCode>)> {
    vec![
        ("result_unconfirmed", false, None),
        ("result_observation_failed", false, None),
        ("verification_failed", false, None),
        ("action_failed", false, None),
        ("action_failed", true, None),
        ("section_failure:step-2", false, None),
        ("checkpoint", false, None),
        ("handoff_pending", false, None),
        ("human_takeover_or_grant_expired", false, None),
        ("user_deferred", false, None),
        ("user_paused", false, None),
        ("input_monitor_unavailable", false, None),
        ("handoff_panel_unavailable", false, None),
        ("companion_missing", false, None),
        ("popup_pending:step-3", false, None),
        ("ambiguous_target:step-1", false, None),
        ("target_identity_changed", false, None),
        ("target_disabled", false, None),
        ("observation_failed", true, None),
        ("observation_incomplete", true, None),
        ("virtualized_probe_rejected", true, None),
        ("pattern_unsupported", true, None),
        ("condition_observation_failed", true, None),
        ("output_freshness_failed", true, None),
        ("precondition_failed", true, None),
        ("budget_exhausted:wall", true, None),
        ("budget_exhausted:actions", true, None),
        ("budget_exhausted:decisions", true, None),
        ("decision_pending", true, None),
        ("spec_rejected", true, None),
        ("no_candidates", true, None),
        ("goal_check_failed", true, None),
        ("verification_failed;route_defect_suspected", false, None),
        ("result_unconfirmed;route_defect_suspected", false, None),
        ("", true, Some(ErrorCode::Timeout)),
        ("", true, Some(ErrorCode::Ambiguous)),
        ("", true, Some(ErrorCode::AssertionFailed)),
        ("", false, Some(ErrorCode::PermDenied)),
        ("", true, Some(ErrorCode::NotActionable)),
        ("", true, Some(ErrorCode::Protocol)),
        ("", false, Some(ErrorCode::Aborted)),
        ("", false, Some(ErrorCode::ProviderUnavailable)),
        ("stop_requested", false, None),
        ("pause_requested", false, None),
    ]
}

#[test]
fn taxonomy_is_a_closed_set_with_stable_names() {
    let expected = policy_golden();
    let kinds = expected["kinds"].as_array().expect("kinds array");
    assert_eq!(
        kinds.len(),
        EscalationKind::all().len(),
        "the golden taxonomy and the code taxonomy must agree on size"
    );
    for (index, kind) in EscalationKind::all().iter().enumerate() {
        let row = &kinds[index];
        assert_eq!(
            row["kind"],
            kind.as_str(),
            "kind order is part of the contract"
        );
        assert_eq!(row["rationale"], kind.rationale());
        assert_eq!(row["duplicate_risk"], kind.duplicate_risk());
    }
}

#[test]
fn reason_mapping_matches_the_contract() {
    let expected = policy_golden();
    let rows = expected["classify"].as_array().expect("classify array");
    let cases = classify_cases();
    assert_eq!(
        rows.len(),
        cases.len(),
        "every mapping case must be pinned by the contract"
    );
    for (index, (reason, read_only, code)) in cases.iter().enumerate() {
        let actual = classify(reason, *code, *read_only);
        let row = &rows[index];
        assert_eq!(row["reason"], *reason, "case order is part of the contract");
        assert_eq!(row["read_only"], *read_only);
        let kind = actual.map(|k| k.as_str().to_owned());
        assert_eq!(
            row["kind"],
            serde_json::json!(kind),
            "reason {reason:?} maps elsewhere than the contract pins"
        );
    }
}

#[test]
fn options_are_fully_bidirectional_and_disclose_risk() {
    let expected = policy_golden();
    let rows = expected["options"].as_array().expect("options array");
    let write = StepContext {
        read_only: false,
        side_effect_possible: true,
        wall_clock_budget_remaining: true,
        ..StepContext::default()
    };
    let read = StepContext {
        read_only: true,
        recovery_budget_remaining: true,
        wall_clock_budget_remaining: true,
        ..StepContext::default()
    };
    for (index, kind) in EscalationKind::all().iter().enumerate() {
        let row = &rows[index];
        assert_eq!(row["kind"], kind.as_str());
        for (ctx, ctx_name) in [(&write, "write"), (&read, "read")] {
            let options = dispositions(*kind, ctx);
            assert_eq!(
                options.len(),
                4,
                "kind {kind:?} ({ctx_name}) must offer all four dispositions"
            );
            let names: Vec<&str> = options.iter().map(|o| o.disposition.as_str()).collect();
            assert_eq!(
                names,
                vec![
                    "escalate_to_human",
                    "machine_retry",
                    "observe_more",
                    "abort"
                ],
                "the option order is part of the contract"
            );
            for option in &options {
                assert!(
                    option.description.len() <= 120,
                    "option descriptions stay bounded"
                );
            }
            if ctx_name == "write" {
                let pinned = row["write"].as_array().expect("write option rows");
                assert_eq!(pinned.len(), options.len());
                for (option, pin) in options.iter().zip(pinned) {
                    assert_eq!(pin["disposition"], option.disposition.as_str());
                    assert_eq!(pin["duplicate_risk"], option.duplicate_risk);
                    let preconditions: Vec<&str> = option
                        .preconditions
                        .iter()
                        .map(|p| match p {
                            Precondition::ReadOnlyStep => "read_only_step",
                            Precondition::RecoveryBudget => "recovery_budget",
                            Precondition::VerifyPredicate => "verify_predicate",
                            Precondition::WallClockBudget => "wall_clock_budget",
                        })
                        .collect();
                    assert_eq!(pin["preconditions"], serde_json::json!(preconditions));
                }
            }
        }
    }
}

#[test]
fn a_machine_retry_on_a_write_discloses_duplicate_risk() {
    let write = StepContext {
        read_only: false,
        side_effect_possible: true,
        wall_clock_budget_remaining: true,
        ..StepContext::default()
    };
    let options = dispositions(EscalationKind::UncertainWrite, &write);
    let retry = options
        .iter()
        .find(|o| o.disposition == Disposition::MachineRetry)
        .expect("machine retry option");
    assert!(
        retry.duplicate_risk,
        "retrying a possibly-applied write must disclose the duplicate risk"
    );
    assert!(
        !retry.preconditions.contains(&Precondition::ReadOnlyStep),
        "a write step never claims the read-only precondition"
    );
}

#[test]
fn card_shape_is_pinned() {
    let card = build_card(&CardInput {
        run_id: "run-2026",
        step_id: "submit",
        phase: "run",
        kind: EscalationKind::UncertainWrite,
        reason: "action_failed",
        error_code: Some(ErrorCode::AssertionFailed),
        attempt: 2,
        ctx: StepContext {
            read_only: false,
            side_effect_possible: true,
            destructive: true,
            wall_clock_budget_remaining: true,
            ..StepContext::default()
        },
        declared_escalates: true,
        route_defect: true,
    })
    .expect("card builds");
    let actual = serde_json::to_value(&card).expect("card serializes");
    assert_eq!(actual, card_golden());
    assert_eq!(
        card.consent.expect("consent advice").suggested_tier,
        ConsentTier::OncePerRun
    );
    assert!(
        card.options
            .iter()
            .any(|o| o.disposition == Disposition::MachineRetry && o.duplicate_risk)
    );
}
