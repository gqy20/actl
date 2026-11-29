//! Independent control records never publish desktop feedback or grant permission.
use crate::{ErrorCode, history::Journal, state::SignalPaths};
use serde_json::json;
#[derive(Clone)]
pub struct Request {
    pub run_id: String,
    pub request_id: String,
    pub action: String,
    pub source: String,
    /// 自动续跑标注(校准解歧,docs/85 §7):显示端修复探测驱动的
    /// auto_resume 派发置真——它是机器处置,不是真人接管,校准按
    /// `machine_recovered` 标注;面板「继续」与 pardon 是人的决定,
    /// 保持假(归 resolved_by_human)。false 时落盘省略,旧记录兼容。
    pub auto: bool,
}
pub fn request_id() -> String {
    std::env::var("ACTL_FLOW_REQUEST_ID")
        .ok()
        .filter(|v| crate::history::valid_id(v))
        .unwrap_or_else(crate::snapshot::new_snapshot_id)
}
pub fn source() -> &'static str {
    match std::env::var("ACTL_FLOW_REQUEST_SOURCE").as_deref() {
        Ok("signal_control") => "signal_control",
        Err(std::env::VarError::NotPresent) => "cli",
        _ => "unknown",
    }
}
impl Request {
    pub fn new(run_id: &str, action: &str) -> Self {
        Self {
            run_id: run_id.into(),
            request_id: request_id(),
            action: action.into(),
            source: source().into(),
            auto: false,
        }
    }
    pub fn record(&self, stage: &str, error: Option<ErrorCode>) {
        let root = SignalPaths::default().dir;
        let call = format!("control-{}", crate::snapshot::new_snapshot_id());
        let Ok(mut journal) = Journal::open(&root, &call, Some(self.run_id.clone())) else {
            return;
        };
        journal.record(
            "call_started",
            json!({"command":"flow-control","version":env!("CARGO_PKG_VERSION")}),
        );
        let mut data = json!({"run_id":self.run_id,"request_id":self.request_id,
            "action":self.action,"source":self.source,"source_verified":false,"stage":stage,"error_code":error});
        if self.auto {
            data["auto"] = json!(true);
        }
        journal.record("control_request", data);
        journal.record(
            "call_finished",
            json!({"phase":if error.is_some(){"error"}else{"done"},"error_code":error}),
        );
    }
}
