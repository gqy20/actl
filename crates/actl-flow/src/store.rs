//! Immutable plan plus durable, atomic state snapshots. The host holds the execution lock.
use crate::{Plan, engine::Run};
use actl_core::{CtlError, ErrorCode};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub struct Store {
    pub dir: PathBuf,
}
impl Store {
    /// OS file locks are released on process death; stale lock files are harmless.
    pub fn lock(&self, global: bool) -> Result<std::fs::File, CtlError> {
        let parent = self
            .dir
            .parent()
            .ok_or_else(|| CtlError::internal("flow parent missing"))?;
        fs::create_dir_all(parent).map_err(io)?;
        let path = if global {
            parent.join("runner.lock")
        } else {
            self.dir.join("running.lock")
        };
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(io)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(CtlError::new(ErrorCode::NotActionable, "flow runner busy"));
            }
            Err(error) => return Err(io(error)),
        }
        Ok(file)
    }
    pub fn active(&self) -> Result<bool, CtlError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.dir.join("running.lock"))
            .map_err(io)?;
        match file.try_lock() {
            Ok(()) => Ok(false),
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(e) => Err(io(e)),
        }
    }
    pub fn at(root: &Path, id: &str) -> Result<Self, CtlError> {
        if !actl_core::history::valid_id(id) {
            return Err(CtlError::protocol("invalid flow run ID"));
        }
        Ok(Self {
            dir: root.join("flows").join(id),
        })
    }
    pub fn create(&self, plan: &Plan, id: &str) -> Result<Run, CtlError> {
        fs::create_dir_all(
            self.dir
                .parent()
                .ok_or_else(|| CtlError::internal("flow path missing parent"))?,
        )
        .map_err(io)?;
        fs::create_dir(&self.dir).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                CtlError::protocol("run ID already exists; use flow-resume or a new ID")
            } else {
                io(e)
            }
        })?;
        write(&self.dir.join("plan.json"), plan)?;
        let state = Run::new(id, plan);
        self.save(&state)?;
        Ok(state)
    }
    pub fn load(&self) -> Result<(Plan, Run), CtlError> {
        let plan: Plan = read(&self.dir.join("plan.json"))?;
        let state: Run = read(&self.dir.join("state.json"))?;
        if state.version != 1
            || state.steps.len() != plan.steps.len()
            || self.dir.file_name().and_then(|s| s.to_str()) != Some(&state.id)
            || state
                .steps
                .iter()
                .zip(&plan.steps)
                .any(|(r, s)| r.id != s.id)
        {
            return Err(CtlError::protocol("inconsistent flow state"));
        }
        crate::data::validate(&plan)?;
        crate::data::check_saved(&plan, &state)?;
        Ok((plan, state))
    }
    pub fn save(&self, state: &Run) -> Result<(), CtlError> {
        write(&self.dir.join("state.json"), state)
    }
    pub fn pause(&self) -> Result<(), CtlError> {
        self.pause_with_request("")
    }
    pub fn pause_with_request(&self, request: &str) -> Result<(), CtlError> {
        if !request.is_empty() && !actl_core::history::valid_id(request) {
            return Err(CtlError::protocol("invalid pause request ID"));
        }
        self.load()?;
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(self.dir.join("pause-requested"))
            .map_err(io)?;
        file.write_all(request.as_bytes()).map_err(io)?;
        file.sync_all().map_err(io)
    }
    pub fn pause_request_id(&self) -> Option<String> {
        read_text(&self.dir.join("pause-requested"))
            .ok()
            .filter(|s| actl_core::history::valid_id(s))
    }
    pub fn pause_requested(&self) -> bool {
        self.dir.join("pause-requested").exists()
    }
    pub fn clear_pause(&self) -> Result<(), CtlError> {
        match fs::remove_file(self.dir.join("pause-requested")) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io(e)),
        }
    }
    /// 追加一条升级事件(append-only,每行一条判定卡 JSON)。流水是离线
    /// 校准"何时该人工介入"的语料:卡 id 确定性,两侧可 join。
    ///
    /// 上限到达后**停止追加并如实返回 false**——不静默截断,语料缺口在
    /// 覆盖面统计上可见。写失败返回 IO 错;调用方是诊断旁路,自行吞错。
    pub fn append_escalation(
        &self,
        event: &actl_core::escalation::EscalationEvent,
    ) -> Result<bool, CtlError> {
        let path = self.dir.join("escalations.jsonl");
        if let Ok(text) = fs::read_to_string(&path) {
            let lines = text.lines().filter(|line| !line.trim().is_empty()).count();
            if lines >= ESCALATION_LOG_MAX {
                return Ok(false);
            }
        }
        let mut line = serde_json::to_vec(event).map_err(io)?;
        line.push(b'\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(io)?;
        file.write_all(&line).map_err(io)?;
        Ok(true)
    }
    /// 读回升级事件流水(时间序)。损坏行跳过——流水是旁路产物,一行
    /// 损坏不该让整份语料读不出来。
    pub fn read_escalations(
        &self,
    ) -> Result<Vec<actl_core::escalation::EscalationEvent>, CtlError> {
        let path = self.dir.join("escalations.jsonl");
        let Ok(text) = fs::read_to_string(&path) else {
            return Ok(Vec::new());
        };
        let mut events = Vec::new();
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(event) = serde_json::from_str(line) {
                events.push(event);
            }
        }
        Ok(events)
    }
}

/// 升级事件流水上限(行)。到达上限后停止追加(如实报告),不静默截断。
pub const ESCALATION_LOG_MAX: usize = 256;
pub fn read_text(path: &Path) -> Result<String, CtlError> {
    let mut text = String::new();
    fs::File::open(path)
        .map_err(io)?
        .take(262_145)
        .read_to_string(&mut text)
        .map_err(io)?;
    if text.len() > 262_144 {
        return Err(CtlError::protocol("flow file exceeds 256 KiB"));
    }
    Ok(text)
}
fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, CtlError> {
    serde_json::from_str(&read_text(path)?)
        .map_err(|e| CtlError::protocol(format!("invalid saved flow: {e}")))
}
fn write<T: serde::Serialize>(path: &Path, value: &T) -> Result<(), CtlError> {
    let bytes = serde_json::to_vec(value).map_err(io)?;
    if bytes.len() > 262_144 {
        return Err(CtlError::protocol("saved flow exceeds 256 KiB"));
    }
    let temp = path.with_extension("tmp");
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&temp)
        .map_err(io)?;
    f.write_all(&bytes).and_then(|_| f.sync_all()).map_err(io)?;
    drop(f);
    fs::rename(temp, path).map_err(io)
}
fn io(e: impl std::fmt::Display) -> CtlError {
    CtlError::new(ErrorCode::Internal, format!("flow storage: {e}"))
}
