//! `cargo xtask gc` —— target 构建与验收产物的按龄回收。
//!
//! 背景(2026-11-20 实测):`target/` 曾积到 148.4GiB / 48 万文件,其中
//! `debug/incremental` 76.8G、`debug/deps` 54.2G、上千个跑测暂存目录 8.5G。
//! 暂存目录是"跑一次多一批",只清不清会慢慢涨回来,所以回收放在任务入口(xtask)而不是各写入点。
//!
//! 口径(与 2026-11-20 手工清理一致):
//! - 永不删:`target/debug`、`target/release`、`target/evidence`(验收留痕)、`target` 根文件;
//! - 近 N 天(默认 30)内动过的目录:保留(可追溯);
//! - `acceptance-record`/`acceptance-s2`:验收留痕,按名字保留;
//! - `validation` 是 regress/timing 的 release 构建目录(`build_pair` 用 `--target-dir`),按在用 profile 处理,
//!   仅 `--purge-profiles` 才动;
//! - `debug/incremental` 影响增量速度,仅 `--purge-incremental` 才动;
//! - `debug/deps` 超龄产物可删(cargo 会重建),近期产物保留以维持增量。
//!
//! 默认只盘点不删(`--apply` 才删);删除失败或被占用的如实记录,不硬删;报告落 `target/gc-report.json`。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 常规 profile 与验收留痕:任何情况下都不删。`tmp` 是 cargo 自己的暂存目录,同样不碰。
const KEEP_ALWAYS: [&str; 4] = ["debug", "release", "evidence", "tmp"];
/// 按名字保留的验收留痕目录(步骤 JSON,体积极小)。
const KEEP_NAMES: [&str; 2] = ["acceptance-record", "acceptance-s2"];
/// 在用 profile:regress/timing 的 release 构建目录,默认按在用处理。
const IN_USE_PROFILE: &str = "validation";
const DEFAULT_KEEP_DAYS: u64 = 30;

#[derive(Debug)]
struct Options {
    apply: bool,
    keep_days: u64,
    purge_incremental: bool,
    purge_profiles: bool,
    json: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            apply: false,
            keep_days: DEFAULT_KEEP_DAYS,
            purge_incremental: false,
            purge_profiles: false,
            json: false,
        }
    }
}

/// 顶层目录的处置判定(纯函数,可单测)。
#[derive(Debug, PartialEq)]
enum Decision {
    /// 永不删
    Always(&'static str),
    /// 近 N 天动过,保留
    Recent,
    /// 验收留痕,按名字保留
    Record,
    /// 可删,附原因
    Delete(&'static str),
}

fn decide(
    name: &str,
    newest: Option<SystemTime>,
    now: SystemTime,
    keep_days: u64,
    purge_profiles: bool,
) -> Decision {
    if KEEP_ALWAYS.contains(&name) {
        let reason = match name {
            "debug" => "诊断循环依赖(增量秒级)",
            "release" => "证据轮产物(release 构建)",
            "tmp" => "cargo 暂存目录",
            _ => "验收留痕(binary-log.txt)",
        };
        return Decision::Always(reason);
    }
    if KEEP_NAMES.contains(&name) {
        return Decision::Record;
    }
    if name == IN_USE_PROFILE && !purge_profiles {
        return Decision::Always(
            "在用 profile(regress/timing 的 release 构建;--purge-profiles 才动)",
        );
    }
    let cutoff = now.checked_sub(Duration::from_secs(keep_days * 86400));
    match (newest, cutoff) {
        (Some(t), Some(cutoff)) if t >= cutoff => Decision::Recent,
        _ => Decision::Delete("超龄且非在用 profile"),
    }
}

struct Stat {
    files: u64,
    bytes: u64,
    newest: Option<SystemTime>,
}

fn is_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

/// 递归统计(不跟随链接/重解析点;出错跳过并如实计数)。
fn scan(root: &Path) -> Stat {
    let mut stat = Stat {
        files: 0,
        bytes: 0,
        newest: None,
    };
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(_) => continue,
            };
            if is_reparse(&meta) {
                continue;
            }
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                stat.files += 1;
                stat.bytes += meta.len();
                let modified = meta.modified().ok();
                if let Some(modified) = modified {
                    stat.newest = Some(match stat.newest {
                        Some(previous) if previous > modified => previous,
                        _ => modified,
                    });
                }
            }
        }
    }
    stat
}

/// 删除整棵目录树(文件先删、目录自底向上);返回 (删掉的文件数, 字节, 错误列表)。
fn remove_tree(root: &Path) -> (u64, u64, Vec<String>) {
    let mut files = 0;
    let mut bytes = 0;
    let mut errors = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let mut all_files = Vec::new();
    let mut all_dirs = Vec::new();
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) => {
                errors.push(format!("{}: {error}", dir.display()));
                continue;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(error) => {
                    errors.push(format!("{}: {error}", path.display()));
                    continue;
                }
            };
            if is_reparse(&meta) {
                continue;
            }
            if meta.is_dir() {
                stack.push(path.clone());
                all_dirs.push(path);
            } else {
                all_files.push((path, meta.len()));
            }
        }
    }
    for (path, size) in all_files {
        match fs::remove_file(&path) {
            Ok(()) => {
                files += 1;
                bytes += size;
            }
            Err(error) => errors.push(format!("{}: {error}", path.display())),
        }
    }
    let mut dirs = all_dirs;
    dirs.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for dir in dirs {
        let _ = fs::remove_dir(&dir);
    }
    let _ = fs::remove_dir(root);
    (files, bytes, errors)
}

/// 删除一批超过龄期的文件(deps 用)。
fn remove_old_files(dir: &Path, cutoff: SystemTime) -> (u64, u64, Vec<String>) {
    let mut files = 0;
    let mut bytes = 0;
    let mut errors = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            errors.push(format!("{}: {error}", dir.display()));
            return (files, bytes, errors);
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(error) => {
                errors.push(format!("{}: {error}", path.display()));
                continue;
            }
        };
        if meta.is_dir() || is_reparse(&meta) {
            continue;
        }
        let old = meta.modified().ok().map(|m| m < cutoff).unwrap_or(false);
        if !old {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => {
                files += 1;
                bytes += meta.len();
            }
            Err(error) => errors.push(format!("{}: {error}", path.display())),
        }
    }
    (files, bytes, errors)
}

fn unix_seconds(time: Option<SystemTime>) -> u64 {
    time.and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Unix 秒 → 本地日期(Howard Hinnant 的 civil_from_days,免依赖 chrono)。
fn fmt_date(time: Option<SystemTime>) -> String {
    let Some(time) = time else { return "-".into() };
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86400) as i64;
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

fn json_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn parse_options(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--apply" => options.apply = true,
            "--purge-incremental" => options.purge_incremental = true,
            "--purge-profiles" => options.purge_profiles = true,
            "--json" => options.json = true,
            "--keep-days" => {
                let value = iter.next().ok_or("--keep-days 需要天数")?;
                options.keep_days = value
                    .parse()
                    .map_err(|_| format!("--keep-days 不是整数: {value}"))?;
            }
            other => return Err(format!("未知参数 {other}")),
        }
    }
    Ok(options)
}

/// 一条盘点/清理记录。
struct Entry {
    kind: &'static str,
    name: String,
    files: u64,
    bytes: u64,
    newest: Option<SystemTime>,
    action: &'static str,
    reason: String,
    errors: Vec<String>,
}

pub fn run(args: &[String]) -> ExitCode {
    let options = match parse_options(args) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("参数错误: {error}");
            eprintln!(
                "用法: cargo xtask gc [--apply] [--keep-days N] [--purge-incremental] [--purge-profiles] [--json]"
            );
            return ExitCode::FAILURE;
        }
    };
    let target = PathBuf::from("target");
    if !target.is_dir() {
        eprintln!("== target 回收盘点 ==\n  target 目录不存在,无需回收。");
        return ExitCode::SUCCESS;
    }
    let now = SystemTime::now();
    let cutoff = now
        .checked_sub(Duration::from_secs(options.keep_days * 86400))
        .unwrap_or(now);
    let mut entries: Vec<Entry> = Vec::new();
    let mut root_files = 0u64;

    let mut dirs: Vec<PathBuf> = Vec::new();
    match fs::read_dir(&target) {
        Ok(read) => {
            for entry in read.flatten() {
                let path = entry.path();
                let meta = match entry.metadata() {
                    Ok(meta) => meta,
                    Err(_) => continue,
                };
                if meta.is_dir() && !is_reparse(&meta) {
                    dirs.push(path);
                } else {
                    root_files += 1;
                }
            }
        }
        Err(error) => {
            eprintln!("读 target 失败: {error}");
            return ExitCode::FAILURE;
        }
    }

    for dir in dirs {
        let name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let stat = scan(&dir);
        let decision = decide(
            &name,
            stat.newest,
            now,
            options.keep_days,
            options.purge_profiles,
        );
        let (action, reason) = match decision {
            Decision::Always(reason) => ("保留", reason.to_string()),
            Decision::Recent => ("保留", format!("近 {} 天内动过", options.keep_days)),
            Decision::Record => ("保留", "验收留痕目录(按名字保留)".to_string()),
            Decision::Delete(reason) => ("待删", reason.to_string()),
        };
        let mut entry = Entry {
            kind: "dir",
            name,
            files: stat.files,
            bytes: stat.bytes,
            newest: stat.newest,
            action,
            reason,
            errors: Vec::new(),
        };
        if entry.action == "待删" && options.apply {
            let (files, bytes, errors) = remove_tree(&dir);
            entry.files = files;
            entry.bytes = bytes;
            entry.action = if errors.is_empty() {
                "已删"
            } else {
                "已删(有残留)"
            };
            entry.errors = errors;
        }
        entries.push(entry);
    }

    // debug/incremental:影响增量速度,需显式开关
    let incremental = target.join("debug").join("incremental");
    if options.purge_incremental && incremental.is_dir() {
        let stat = scan(&incremental);
        let (files, bytes, errors) = if options.apply {
            remove_tree(&incremental)
        } else {
            (stat.files, stat.bytes, Vec::new())
        };
        entries.push(Entry {
            kind: "dir",
            name: "debug/incremental".into(),
            files,
            bytes,
            newest: stat.newest,
            action: if options.apply { "已删" } else { "待删" },
            reason: "增量编译缓存(--purge-incremental)".into(),
            errors,
        });
    }

    // debug/deps:超龄产物可删(cargo 会重建),近期产物保留
    let deps = target.join("debug").join("deps");
    if deps.is_dir() {
        let stat = scan(&deps);
        let old_files = fs::read_dir(&deps)
            .map(|read| {
                read.flatten()
                    .filter(|entry| {
                        entry
                            .metadata()
                            .map(|meta| {
                                !meta.is_dir()
                                    && !is_reparse(&meta)
                                    && meta.modified().ok().map(|m| m < cutoff).unwrap_or(false)
                            })
                            .unwrap_or(false)
                    })
                    .count() as u64
            })
            .unwrap_or(0);
        if old_files > 0 {
            let (files, bytes, errors) = if options.apply {
                remove_old_files(&deps, cutoff)
            } else {
                (0, 0, Vec::new())
            };
            entries.push(Entry {
                kind: "files",
                name: "debug/deps 超龄产物".into(),
                files: if options.apply { files } else { old_files },
                bytes: if options.apply { bytes } else { 0 },
                newest: stat.newest,
                action: if options.apply { "已删" } else { "待删" },
                reason: format!("超过 {} 天未更新(cargo 会重建)", options.keep_days),
                errors,
            });
        }
    }

    let deleted: Vec<&Entry> = entries.iter().filter(|e| e.action == "已删").collect();
    let pending: Vec<&Entry> = entries.iter().filter(|e| e.action == "待删").collect();
    let freed: u64 = deleted.iter().map(|e| e.bytes).sum();
    let error_count: usize = entries.iter().map(|e| e.errors.len()).sum();

    eprintln!(
        "== target 回收盘点(保留 {} 天,apply={}) ==",
        options.keep_days, options.apply
    );
    for entry in &entries {
        eprintln!(
            "  [{}] {:<34} {:>10.1} MiB  {:>8} files  最后写入 {}  {}",
            entry.action,
            entry.name,
            entry.bytes as f64 / 1048576.0,
            entry.files,
            fmt_date(entry.newest),
            entry.reason
        );
        for error in &entry.errors {
            eprintln!("      ! {error}");
        }
    }
    eprintln!(
        "== 合计 ==\n  待删 {} 项;已删 {} 项 / {:.2} GiB;失败或被占用 {} 项;target 根文件 {} 个(不碰)",
        pending.len(),
        deleted.len(),
        freed as f64 / 1073741824.0,
        error_count,
        root_files
    );
    if !options.apply && !pending.is_empty() {
        eprintln!("提示: 加 --apply 才执行删除。");
    }

    let report = build_report(&options, &entries, freed, root_files, now);
    let report_path = target.join("gc-report.json");
    if let Err(error) = fs::write(&report_path, &report) {
        eprintln!("  报告写入失败 {}: {error}", report_path.display());
    } else {
        eprintln!("  报告: {}", report_path.display());
    }
    if options.json {
        println!("{report}");
    }
    ExitCode::SUCCESS
}

fn build_report(
    options: &Options,
    entries: &[Entry],
    freed: u64,
    root_files: u64,
    now: SystemTime,
) -> String {
    let mut out = String::new();
    out.push_str("{\n");
    out.push_str("  \"tool\": \"cargo xtask gc\",\n");
    out.push_str(&format!(
        "  \"generated_unix\": {},\n",
        unix_seconds(Some(now))
    ));
    out.push_str(&format!("  \"keep_days\": {},\n", options.keep_days));
    out.push_str(&format!("  \"apply\": {},\n", options.apply));
    out.push_str(&format!(
        "  \"purge_incremental\": {},\n",
        options.purge_incremental
    ));
    out.push_str(&format!(
        "  \"purge_profiles\": {},\n",
        options.purge_profiles
    ));
    out.push_str(&format!("  \"root_files_untouched\": {},\n", root_files));
    out.push_str(&format!("  \"freed_bytes\": {},\n", freed));
    out.push_str("  \"entries\": [\n");
    for (index, entry) in entries.iter().enumerate() {
        out.push_str(&format!(
            "    {{\"kind\": \"{}\", \"name\": \"{}\", \"action\": \"{}\", \"files\": {}, \"bytes\": {}, \"newest_unix\": {}, \"reason\": \"{}\", \"errors\": {}}}{}\n",
            entry.kind,
            json_escape(&entry.name),
            entry.action,
            entry.files,
            entry.bytes,
            unix_seconds(entry.newest),
            json_escape(&entry.reason),
            entry.errors.len(),
            if index + 1 == entries.len() { "" } else { "," }
        ));
    }
    out.push_str("  ]\n}\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_800_000_000)
    }

    #[test]
    fn keep_always_dirs_are_never_deleted() {
        for name in ["debug", "release", "evidence", "tmp"] {
            let decision = decide(name, None, now(), 30, true);
            assert!(matches!(decision, Decision::Always(_)), "{name} 不该被删");
        }
    }

    #[test]
    fn record_dirs_are_kept_by_name() {
        assert_eq!(
            decide("acceptance-record", None, now(), 30, true),
            Decision::Record
        );
        assert_eq!(
            decide("acceptance-s2", None, now(), 30, true),
            Decision::Record
        );
    }

    #[test]
    fn in_use_profile_needs_explicit_purge() {
        assert!(matches!(
            decide("validation", None, now(), 30, false),
            Decision::Always(_)
        ));
        assert!(matches!(
            decide("validation", None, now(), 30, true),
            Decision::Delete(_)
        ));
    }

    #[test]
    fn recent_dir_is_kept_old_dir_is_deleted() {
        let now = now();
        let recent = now - Duration::from_secs(5 * 86400);
        let old = now - Duration::from_secs(90 * 86400);
        assert_eq!(
            decide("stream-test-x", Some(recent), now, 30, false),
            Decision::Recent
        );
        assert!(matches!(
            decide("stream-test-x", Some(old), now, 30, false),
            Decision::Delete(_)
        ));
    }

    #[test]
    fn unknown_mtime_is_treated_as_old() {
        assert!(matches!(
            decide("mystery", None, now(), 30, false),
            Decision::Delete(_)
        ));
    }

    #[test]
    fn json_escape_handles_backslash_and_quote() {
        assert_eq!(json_escape("C:\\a\"b"), "C:\\\\a\\\"b");
    }

    #[test]
    fn fmt_date_matches_known_day() {
        let time = UNIX_EPOCH + Duration::from_secs(1_762_000_000);
        assert_eq!(fmt_date(Some(time)), "2025-11-01");
    }
}
