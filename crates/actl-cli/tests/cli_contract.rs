//! envelope 契约测试(06 §4):成功/失败形态与退出码三态。
//! 只测无需桌面交互的确定性路径(CI 安全)。

mod support;

#[test]
fn history_and_task_archive_contract() {
    let (code, text) = actl(&["history"]);
    assert_eq!(code, 0);
    let mut result: serde_json::Value = serde_json::from_str(&text).unwrap();
    result.as_object_mut().unwrap().remove("duration_ms");
    assert_eq!(
        result,
        serde_json::from_str::<serde_json::Value>(include_str!("golden/history.json")).unwrap()
    );
    let (code, text) = actl(&["history", "--timeline"]);
    assert_eq!(code, 0, "{text}");
    let mut timeline: serde_json::Value = serde_json::from_str(&text).unwrap();
    timeline.as_object_mut().unwrap().remove("duration_ms");
    assert_eq!(
        timeline,
        serde_json::json!({"version":"1","ok":true,"command":"history","data":
            {"events":[],"total":0,"truncated":false,"incomplete_files":0}})
    );
    assert_eq!(actl(&["history", "--timeline", "--limit", "0"]).0, 2);
    assert_eq!(actl(&["history", "--timeline", "--limit", "2001"]).0, 2);
    assert_eq!(actl(&["history", "--limit", "0"]).0, 2);
    assert_eq!(actl(&["history", "--task", "../bad"]).0, 2);
    let mut bad_env = support::IsolatedCommand::new();
    let out = bad_env
        .command
        .env("ACTL_TASK_ID", "../bad")
        .arg("status")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["error"]["code"],
        "PROTOCOL"
    );
    let report = std::env::temp_dir().join(format!("actl-report-{}.json", std::process::id()));
    std::fs::write(&report, r#"{"task_id":"task-1","outcome":"completed","summary":"done","verification":"read back","call_ids":[],"feedback":[]}"#).unwrap();
    let (code, text) = actl(&["task-archive", "--file", report.to_str().unwrap()]);
    assert_eq!(code, 0, "{text}");
    let mut result: serde_json::Value = serde_json::from_str(&text).unwrap();
    result.as_object_mut().unwrap().remove("duration_ms");
    result["data"]["path"] = serde_json::json!("<archive>");
    assert_eq!(
        result,
        serde_json::from_str::<serde_json::Value>(include_str!("golden/task_archive.json"))
            .unwrap()
    );
    std::fs::remove_file(report).unwrap();
}

#[test]
fn display_and_desktop_commands_contract() {
    let (code, text) = actl(&["display-status"]);
    let mut result: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(code, 0);
    result.as_object_mut().unwrap().remove("duration_ms");
    let golden: serde_json::Value =
        serde_json::from_str(include_str!("golden/display_status.json")).unwrap();
    // LOCALAPPDATA is isolated, native windows are shared with the real desktop.
    let present = !result["data"]["hwnd"].is_null();
    assert_eq!(
        result["data"]["reason"],
        if present {
            "lease_missing"
        } else {
            "companion_missing"
        }
    );
    assert!(result["data"]["responsive"].is_boolean());
    if present {
        assert!(result["data"]["hwnd"].is_i64());
    }
    result["data"]["hwnd"] = serde_json::Value::Null;
    result["data"]["responsive"] = false.into();
    result["data"]["reason"] = "companion_missing".into();
    assert_eq!(result, golden);
    for args in [
        vec!["minimize-window"],
        vec!["restore-window"],
        vec!["desktop-prepare"],
        vec!["desktop-restore", "--session", "../bad"],
    ] {
        let (code, text) = actl(&args);
        assert_eq!(code, 2, "{text}");
        let result: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(result["error"]["code"], "PROTOCOL");
    }
    let (code, text) = actl(&["desktop-restore", "--session", "missing"]);
    assert_eq!(code, 1);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&text).unwrap()["error"]["code"],
        "NOT_FOUND"
    );
}

#[test]
fn display_stop_contract() {
    // display-stop:关闭监督显示端的唯一 sanctioned 通道(docs/06 §7.5.1)。
    // help 四要素恒测;行为测试只在显示端**缺席**时执行幂等断言——在场时
    // 跳过(契约测试不得顺手关掉操作者的显示端)。
    let (code, text) = actl(&["display-stop", "--help"]);
    assert_eq!(code, 0);
    for element in ["Usage", "Example", "Errors", "--reason"] {
        assert!(text.contains(element), "help missing {element}");
    }
    let (_, text) = actl(&["display-stop", "--reason", "x".repeat(201).as_str()]);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&text).unwrap()["error"]["code"],
        "PROTOCOL"
    );
    let (_, status) = actl(&["display-status"]);
    let status: serde_json::Value = serde_json::from_str(&status).unwrap();
    let present = !status["data"]["hwnd"].is_null();
    if present {
        eprintln!("display present; skipping live display-stop behavior assertion");
        return;
    }
    let (code, text) = actl(&["display-stop", "--reason", "contract"]);
    assert_eq!(code, 0, "{text}");
    let result: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(result["data"]["already_stopped"], true);
    assert_eq!(result["data"]["stopped"], false);
    assert_eq!(result["data"]["reason"], "contract");
}

fn actl(args: &[&str]) -> (i32, String) {
    let out = support::IsolatedCommand::new()
        .command
        .args(args)
        .output()
        .expect("spawn actl");
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    (code, stdout)
}

#[test]
fn success_envelope_shape() {
    let (code, stdout) = actl(&["status"]);
    assert_eq!(code, 0, "status must exit 0");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("stdout is one JSON envelope");
    assert_eq!(v["version"], "1");
    assert_eq!(v["ok"], true);
    assert_eq!(v["command"], "status");
    assert!(v["duration_ms"].is_u64(), "duration_ms present");
    assert!(v["data"].is_object(), "success carries data");
    assert!(v.get("error").is_none(), "success has no error field");
}

#[test]
fn version_is_the_documented_stdout_exception() {
    // --version 与 --help 是 stdout 人类文本的唯一例外(ADR-002):不是 JSON
    let (code, stdout) = actl(&["--version"]);
    assert_eq!(code, 0);
    assert!(stdout.contains(env!("CARGO_PKG_VERSION")));
    assert!(
        serde_json::from_str::<serde_json::Value>(&stdout).is_err(),
        "--version must stay human text, not JSON"
    );
}

#[test]
fn protocol_error_exits_two() {
    // press 无 --app:fail-closed 门,PROTOCOL → exit 2
    let (code, stdout) = actl(&["press", "enter"]);
    assert_eq!(code, 2);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "PROTOCOL");
    assert!(v["error"]["hint"].is_string(), "hint present");
}

#[test]
fn bad_target_is_protocol() {
    let (code, stdout) = actl(&["click", "just-a-word"]);
    assert_eq!(code, 2);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "PROTOCOL");
    assert_eq!(v["command"], "click");
}

#[test]
fn unknown_command_exits_two() {
    let (code, _) = actl(&["definitely-not-a-command"]);
    assert_eq!(code, 2, "clap usage error path");
}

#[test]
fn self_describing_commands_schema() {
    let (code, stdout) = actl(&["commands"]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    let cmds = v["data"]["commands"].as_array().expect("commands array");
    // M2 第二批后的命令面抽查:每命令必有 name/about,自发现保持同步
    let names: Vec<&str> = cmds
        .iter()
        .map(|c| c["name"].as_str().expect("name"))
        .collect();
    for must in [
        "status",
        "snapshot",
        "click",
        "type",
        "press",
        "set-value",
        "focus-window",
        "close-window",
        "list-windows",
        "find",
        "get-clipboard",
        "set-clipboard",
        "wait",
        "batch",
        "right-click",
        "double-click",
        "hover",
        "drag",
        "scroll",
        "key-down",
        "key-up",
        "resize-window",
        "verify",
        "extract",
        "select",
        "toggle",
        "focus-report",
        "record-start",
        "record-worker",
        "record-stop",
        "record-status",
    ] {
        assert!(names.contains(&must), "commands schema must list {must}");
    }
    for c in cmds {
        assert!(c["about"].is_string(), "every command has about");
        // 2026-10-14 P1:family 字段——97 命令的分族让机器消费方一读即知
        // (verify 族里 verify-owner 是治理动作、clipboard 族是快照对)
        assert!(c["family"].is_string(), "every command has family");
    }
    let fam = |n: &str| -> String {
        cmds.iter().find(|c| c["name"] == n).unwrap()["family"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(fam("verify-owner"), "verify");
    assert_eq!(fam("get-clipboard"), "clipboard");
    assert_eq!(fam("front-report"), "diagnostic");
    assert_eq!(fam("challenge-solve"), "browser");
    assert_eq!(fam("explore-writeback"), "flow");
}

#[test]
fn focus_report_help_documents_three_views() {
    // spec:三视图(UIA 焦点元素/物理焦点根窗/前台窗)并列、只读、物理层权威
    // (docs/31 组件选择判定树)。help 四要素齐备进 after_help 表。
    let (code, stdout) = actl(&["focus-report", "--help"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("Read-only diagnostic"), "help: {stdout}");
    assert!(stdout.contains("physical focus root"), "help: {stdout}");
    assert!(stdout.contains("Errors:"), "help: {stdout}");
}

#[test]
fn front_report_help_documents_guidance_layer_discipline() {
    // spec:前台弹层优先(docs/31)——应用用最前方弹窗引导用户,动手前先读;
    // 只读、不点击、分类提示不裁决、front_clear 语义进 help 四要素。
    let (code, stdout) = actl(&["front-report", "--help"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("front guidance layer"), "help: {stdout}");
    assert!(stdout.contains("Never clicks anything"), "help: {stdout}");
    assert!(stdout.contains("front_clear"), "help: {stdout}");
    assert!(stdout.contains("Errors:"), "help: {stdout}");
}

#[test]
fn get_selection_help_documents_honest_absence() {
    // spec:选区读取(Quicker 差距登记项)——Text/Selection 双通道、
    // available=false 如实缺勤不猜测、零注入进 help 四要素。
    let (code, stdout) = actl(&["get-selection", "--help"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("Read-only"), "help: {stdout}");
    assert!(stdout.contains("no_selection_support"), "help: {stdout}");
    assert!(stdout.contains("focused:"), "help: {stdout}");
    assert!(stdout.contains("Errors:"), "help: {stdout}");
}

#[test]
fn get_selection_bad_target_is_protocol() {
    // 参数语义错误先于 UIA 触碰
    let (code, stdout) = actl(&["get-selection", "just-a-word"]);
    assert_eq!(code, 2);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "PROTOCOL", "{v}");
}

#[test]
fn get_property_whitelist_includes_text_channel() {
    // value/text 分工(spec):text = TextPattern 文档正文专用通道,
    // 白名单外属性 → PROTOCOL exit 2,错误信息须列出 text(离线可测)
    let (code, stdout) = actl(&["get", "name:whatever", "--property", "bogus"]);
    assert_eq!(code, 2);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "PROTOCOL");
    let msg = v["error"]["message"].as_str().expect("message");
    assert!(msg.contains("\"text\""), "whitelist mentions text: {msg}");
}

#[test]
fn batch_reports_per_step_results_and_durations() {
    let (code, stdout) = actl(&["batch", "--json", r#"["status","commands"]"#]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["data"]["executed"], 2);
    let steps = v["data"]["steps"].as_array().expect("steps array");
    assert_eq!(steps.len(), 2);
    for (i, s) in steps.iter().enumerate() {
        assert_eq!(s["i"], i, "step index");
        assert_eq!(s["ok"], true, "step ok");
        assert!(s["duration_ms"].is_u64(), "step duration");
        assert!(s["cmd"].is_string(), "step cmd echo");
        // 2026-10-13 契约修复:读类命令的值不再在 batch 中丢失(9 字段
        // 读取误判全空曾引发连锁盲写)——steps[] 回传 data
        assert!(s["data"].is_object(), "step carries envelope data");
    }
}

#[test]
fn batch_quoted_values_parse_as_single_tokens() {
    // 引号包裹的含空格值按单 token 解析("350 5th Avenue" 形态曾不可表达,
    // 与"3+ 顺序调用必须走 batch"纪律冲突):窗口不存在 → NOT_FOUND;
    // 若按空白撕裂,clap 会答 PROTOCOL(参数错乱),据此区分。
    // JSON 里 \" 是内容引号,字符串闭引号在其后——注意双引号层次。
    let (code, stdout) = actl(&[
        "batch",
        "--json",
        r#"["focus-window \"No Such Window 42\""]"#,
    ]);
    assert_eq!(code, 1);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "NOT_FOUND");
}

#[test]
fn batch_unterminated_quote_is_protocol() {
    let (code, stdout) = actl(&["batch", "--json", r#"["status \"open"]"#]);
    assert_eq!(code, 2);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "PROTOCOL");
}

#[test]
fn batch_failure_carries_partial_steps_in_evidence() {
    // PID 上界不是 Windows 进程，可由原生清单确认不存在；不要为离线契约遍历 UIA 桌面。
    // 第 2 步必败，部分结果须随 evidence 带出且 stdout 仍是单 envelope。
    let (code, stdout) = actl(&[
        "batch",
        "--json",
        r#"["status","close-window --pid 4294967295"]"#,
    ]);
    assert_eq!(code, 1);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "NOT_FOUND");
    let ev = &v["error"]["evidence"];
    assert_eq!(ev["executed"], 1, "first step succeeded before failure");
    let steps = ev["steps"].as_array().expect("partial steps in evidence");
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0]["ok"], true);
    assert_eq!(steps[1]["ok"], false);
    assert_eq!(steps[1]["error"]["code"], "NOT_FOUND");
    // 2026-10-13 契约修复:步级 error 与顶层信封同形(hint 恒在)——
    // 失败处置协议(先读 evidence/hint)在 batch 中不再失效;evidence
    // 保留语义("有则同形")由 query.rs batch_step_tests 单测钉死
    let step_hint = steps[1]["error"]["hint"].as_str().expect("step hint");
    assert_eq!(
        v["error"]["hint"].as_str().expect("top hint"),
        step_hint,
        "top-level hint inherits the first error's exact recovery path"
    );
}

#[test]
fn verify_visual_contract() {
    // verify-visual(2026-10-14,verify 链视觉末端):help 四要素+自描述+参数门控。
    let (code, text) = actl(&["verify-visual", "--help"]);
    assert_eq!(code, 0);
    for element in ["Usage", "Example", "Errors", "--changed", "--baseline"] {
        assert!(text.contains(element), "help missing {element}");
    }
    let (_code, stdout) = actl(&["commands"]);
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let names: Vec<&str> = v["data"]["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"verify-visual"), "self-description");
    // 方向互斥:双选 → clap 层 PROTOCOL 信封(exit 2)
    for args in [
        vec!["--a", "x.png", "--b", "y.png", "--changed", "--unchanged"],
        vec!["--a", "x.png", "--b", "y.png"],
    ] {
        let mut argv = vec!["verify-visual"];
        argv.extend_from_slice(&args);
        let (code, stdout) = actl(&argv);
        assert_eq!(code, 2, "gate args {:?} -> exit 2", args);
        let v: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
        assert_eq!(v["error"]["code"], "PROTOCOL");
    }
    // 无判定通道 → PROTOCOL(运行路径校验)
    let (code, stdout) = actl(&["verify-visual", "--a", "x.png", "--b", "y.png", "--changed"]);
    assert_eq!(code, 2);
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(v["error"]["code"], "PROTOCOL");
    // 双文件真实对比:两张不存在文件 → INTERNAL(参数面过了走到读取)
    let (code, stdout) = actl(&[
        "verify-visual",
        "--a",
        "no-such-a.png",
        "--b",
        "no-such-b.png",
        "--changed",
        "--diff-threshold",
        "1",
    ]);
    assert_eq!(code, 1);
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(v["error"]["code"], "INTERNAL");
}

#[test]
fn panic_produces_internal_envelope_on_stdout() {
    // panic 兜底信封(2026-10-14 日志盘点轮):硬规则 3 的最后防线——
    // panic 不得让 stdout 空手而归。测试缝 ACTL_TEST_PANIC 触发真 panic。
    let out = support::IsolatedCommand::new()
        .command
        .args(["status"])
        .env("ACTL_TEST_PANIC", "1")
        .output()
        .expect("spawn actl");
    // 退出码 1(INTERNAL 族;三值契约不变,panic 判别靠 evidence)
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let v: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("panic still yields a JSON envelope");
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "INTERNAL");
    assert!(v["error"]["message"].as_str().unwrap().contains("panic"));
    let loc = v["error"]["evidence"]["panic_location"].as_str().unwrap();
    assert!(!loc.is_empty(), "panic location recorded");
    assert_eq!(v["command"], "status", "command name refined post-parse");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        stderr.contains("[actl-panic] status"),
        "stderr keeps the human-first panic line"
    );
}

#[test]
fn trace_carries_self_resource_snapshot() {
    // 第一层资源打点:ACTL_TRACE=1 时 stderr 带 self.rss(WorkingSet/CPU
    // 累计);stdout 仍是纯信封(旁路纪律)。
    let out = support::IsolatedCommand::new()
        .command
        .args(["status"])
        .env("ACTL_TRACE", "1")
        .output()
        .expect("spawn actl");
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).expect("stdout is pure JSON");
    assert_eq!(v["ok"], true);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(stderr.contains("self.rss"), "resource snapshot in trace");
    assert!(
        stderr.contains("working_set_kb"),
        "working set carried in snapshot"
    );
}

#[test]
fn actl_trace_goes_to_stderr_and_stdout_stays_pure() {
    // ACTL_TRACE=1:诊断进 stderr;stdout 仍是一个合法 envelope(ADR-002 不变量)
    let out = support::IsolatedCommand::new()
        .command
        .args(["status"])
        .env("ACTL_TRACE", "1")
        .output()
        .expect("spawn actl");
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).expect("stdout is pure JSON");
    assert_eq!(v["ok"], true);
}

#[test]
fn wait_property_predicate_validated_at_protocol_level() {
    // 谓词语法错误 = 参数错误 → PROTOCOL exit 2(离线可测,不触桌面)
    let (code, stdout) = actl(&[
        "wait",
        "--element",
        "name:whatever",
        "--property",
        "bogus=1",
    ]);
    assert_eq!(code, 2);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "PROTOCOL");
    // checked 谓词只接受 on|off
    let (code, _) = actl(&[
        "wait",
        "--element",
        "name:whatever",
        "--property",
        "checked=maybe",
    ]);
    assert_eq!(code, 2);
}

#[test]
fn wait_idle_contract() {
    // 阈值 1ms:任意会话(含零输入的 CI)立即判定空闲;idle_ms/waited_ms
    // 是易变值,mask 后与 golden 比对形态。真人连续键入贯穿整个超时窗才会
    // 令其抖动(fixture 干扰面,记录于此)。
    let (code, stdout) = actl(&["wait", "--idle", "1", "--timeout", "5000"]);
    assert_eq!(code, 0, "{stdout}");
    let mut v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    v.as_object_mut().unwrap().remove("duration_ms");
    v["data"]["waited"]["idle_ms"] = serde_json::json!("<idle>");
    v["data"]["waited_ms"] = serde_json::json!("<waited>");
    assert_eq!(
        v,
        serde_json::from_str::<serde_json::Value>(include_str!("golden/wait_idle.json")).unwrap()
    );
    // 模式互斥与取值域:纯参数错误,无桌面依赖
    for args in [
        vec!["wait", "--idle", "1", "--element", "name:x"],
        vec!["wait", "--idle", "1", "--window", "x"],
        vec!["wait", "--idle", "1", "--gone", "name:x"],
        vec!["wait", "--idle", "0"],
    ] {
        let (code, _) = actl(&args);
        assert_eq!(code, 2, "protocol-level rejection: {args:?}");
    }
    // 裸 wait 的模式缺失提示须列出新谓词
    let (code, stdout) = actl(&["wait"]);
    assert_eq!(code, 2);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "PROTOCOL");
    assert!(v["error"]["message"].as_str().unwrap().contains("--idle"));
}

#[test]
fn expect_predicate_v2_validated_at_protocol_level() {
    // --expect v2 语法:window:<substr> | element:<target>(复用 target 文法)。
    // 全部解析级拒绝,离线可测,不触桌面。
    for bad in [
        "window:",      // 空窗口子串 → 列出两种文法
        "element:",     // 空元素目标 → 列出两种文法
        "plain-substr", // 无前缀(v1 起即拒绝,非静默升级)
        "value=1",      // 形近 wait 谓词,非 --expect 文法
    ] {
        let (code, stdout) = actl(&["click", "name:whatever", "--expect", bad]);
        assert_eq!(code, 2, "bad --expect {bad:?}");
        let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
        assert_eq!(v["error"]["code"], "PROTOCOL");
        let msg = v["error"]["message"].as_str().expect("message");
        assert!(
            msg.contains("window:<substr>") && msg.contains("element:<target>"),
            "error lists both forms: {msg}"
        );
        let (code, _) = actl(&["press", "enter", "--app", "x", "--expect", bad]);
        assert_eq!(code, 2, "press rejects bad --expect {bad:?}");
    }
    // element:<坏目标> 走 parse_target 自己的报错(更精确的文法提示)
    for bad in ["element:role:", "element:@e0"] {
        let (code, _) = actl(&["click", "name:whatever", "--expect", bad]);
        assert_eq!(code, 2, "bad element target {bad:?}");
    }
}

#[test]
fn no_activate_flag_gated_at_protocol_level() {
    // --no-activate 是指针族专用:click 必须显式 --physical(clap requires,
    // 错误走 stderr 不走 envelope——只断言退出码);键盘命令(press/type)
    // 没有该旗标 → 未知参数同拒。全部离线可测。
    let (code, _) = actl(&["click", "name:whatever", "--no-activate"]);
    assert_eq!(code, 2, "--no-activate requires --physical");
    let (code, _) = actl(&["press", "enter", "--app", "x", "--no-activate"]);
    assert_eq!(
        code, 2,
        "keyboard commands refuse --no-activate (no focus = wrong window)"
    );
    let (code, _) = actl(&["type", "name:whatever", "hi", "--app", "x", "--no-activate"]);
    assert_eq!(code, 2, "type refuses --no-activate");
    // 指针族(命名即物理授权)拥有该旗标:--help 是元命令例外(人类文本),
    // 列出 --no-activate 即解析层存在的证据,免真实桌面查找拖慢套件
    for cmd in ["right-click", "double-click", "hover"] {
        let (code, stdout) = actl(&[cmd, "--help"]);
        assert_eq!(code, 0, "{cmd} --help");
        assert!(
            stdout.contains("--no-activate"),
            "{cmd} help lists --no-activate"
        );
    }
}

#[test]
fn id_ordinal_and_hwnd_anchor_validated_at_protocol_level() {
    // id:#N 与 role:#N 同纪律(#0/非数字 → PROTOCOL);hwnd: 锚的非法句柄同拒
    let (code, _) = actl(&["get", "id:Foo#0", "--property", "name"]);
    assert_eq!(code, 2);
    let (code, _) = actl(&["get", "id:Foo#x", "--property", "name"]);
    assert_eq!(code, 2);
    let (code, _) = actl(&["snapshot", "--app", "hwnd:bogus"]);
    assert_eq!(code, 2, "malformed hwnd anchor is PROTOCOL");
    let (code, stdout) = actl(&["snapshot", "--app", "hwnd:9999999"]);
    assert_eq!(code, 1, "well-formed but absent hwnd is NOT_FOUND");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "NOT_FOUND");
}

#[test]
fn coordinate_targets_gated_at_protocol_level() {
    // xy: 是物理专用寻址(spec):无 --physical / 无 --app / 非法形态 / 元素类
    // 命令误用 —— 全部 PROTOCOL exit 2(离线可测,不触桌面)
    let (code, stdout) = actl(&["click", "xy:100,200"]);
    assert_eq!(code, 2, "xy without --physical is PROTOCOL");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "PROTOCOL");
    let (code, _) = actl(&["click", "xy:100,200", "--physical"]);
    assert_eq!(
        code, 2,
        "xy without --app is PROTOCOL (bounds-guard anchor)"
    );
    for bad in ["xy:100", "xy:a,b", "xy:1,2,3"] {
        let (code, _) = actl(&["click", bad, "--app", "x", "--physical"]);
        assert_eq!(code, 2, "malformed {bad}");
    }
    // 元素类命令对坐标目标统一拒绝(get 走 locate 的 fail-closed)
    let (code, stdout) = actl(&["get", "xy:100,200"]);
    assert_eq!(code, 2);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "PROTOCOL");
    // right-click 家族:命名即物理授权,只查 --app 门
    let (code, _) = actl(&["right-click", "xy:1,2"]);
    assert_eq!(code, 2);
    // 负坐标合法(多显示器左侧屏):卡在 --app 门而非解析
    let (code, _) = actl(&["click", "xy:-100,200", "--physical"]);
    assert_eq!(code, 2);
    // xyw:(Fix B 窗口相对寻址):同族门控——无 --physical/无 --app/负值
    // (客户区相对坐标恒非负)/非法形态/元素类命令误用 全部 PROTOCOL;
    // 负值是调用方算错的信号,PROTOCOL 而非静默取 abs
    let (code, _) = actl(&["click", "xyw:100,200"]);
    assert_eq!(code, 2, "xyw without --physical is PROTOCOL");
    let (code, _) = actl(&["click", "xyw:100,200", "--physical"]);
    assert_eq!(code, 2, "xyw without --app is PROTOCOL");
    for bad in ["xyw:-5,10", "xyw:100", "xyw:a,b"] {
        let (code, _) = actl(&["click", bad, "--app", "x", "--physical"]);
        assert_eq!(code, 2, "malformed/negative {bad}");
    }
    let (code, stdout) = actl(&["get", "xyw:100,200"]);
    assert_eq!(code, 2, "element-family rejects xyw");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "PROTOCOL");
    let (code, _) = actl(&["drag", "--from", "xyw:1,2", "--to", "xyw:3,4", "--app", "x"]);
    assert_eq!(code, 2, "drag endpoints reject xyw for now");
    // screenshot --wrect(Fix B 窗口相对截取):无窗口锚 PROTOCOL;
    // 负偏移 PROTOCOL(窗口相对语义恒在窗内,= 号传参防 clap 吞负号)
    let (code, stdout) = actl(&["screenshot", "--wrect", "0,0,10,10"]);
    assert_eq!(code, 2, "--wrect without window anchor");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "PROTOCOL");
    let (code, stdout) = actl(&[
        "screenshot",
        "--wrect=-5,0,10,10",
        "--app",
        "no-such-window",
    ]);
    assert_eq!(
        code, 2,
        "--wrect negative offset is PROTOCOL before NOT_FOUND"
    );
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "PROTOCOL");
}

#[test]
fn snapshot_view_values_and_stable_flag_validated_at_protocol_level() {
    // --view 值域(content):未知值 clap 层 exit 2(spec:投影值域扩展走 spec)
    let (code, _) = actl(&["snapshot", "--view", "bogus", "--app", "x"]);
    assert_eq!(code, 2);
    // --stable 依赖 --element、与 --property 互斥
    let (code, _) = actl(&["wait", "--stable"]);
    assert_eq!(code, 2);
    let (code, _) = actl(&[
        "wait",
        "--element",
        "name:x",
        "--stable",
        "--property",
        "value=y",
    ]);
    assert_eq!(code, 2);
}

#[test]
fn snapshot_view_content_missing_window_is_not_found() {
    // 离线可测:窗口不存在 → NOT_FOUND exit 1(内容域裁定之前先挡在窗口解析)
    let (code, stdout) = actl(&[
        "snapshot",
        "--view",
        "content",
        "--app",
        "definitely-no-such-window-xyz",
    ]);
    assert_eq!(code, 1);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "NOT_FOUND");
    assert!(v["error"]["hint"].is_string(), "failure carries a hint");
    assert!(
        v.get("snapshot_id").is_none(),
        "failure envelope carries no snapshot_id"
    );
}

#[test]
fn commands_schema_carries_view_and_stable_args() {
    // 自发现同步:snapshot 带 view 参数、wait 带 stable 参数(schema 与 help 同源)
    let (code, stdout) = actl(&["commands"]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    let cmds = v["data"]["commands"].as_array().expect("commands array");
    let find_args = |name: &str| -> Vec<String> {
        cmds.iter()
            .find(|c| c["name"] == name)
            .and_then(|c| c["args"].as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x["name"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    assert!(
        find_args("snapshot").contains(&"view".to_string()),
        "snapshot schema lists view"
    );
    assert!(
        find_args("wait").contains(&"stable".to_string()),
        "wait schema lists stable"
    );
    assert!(
        find_args("find").contains(&"capable".to_string()),
        "find schema lists capable"
    );
    assert!(
        find_args("collect").contains(&"max_items".to_string())
            && find_args("collect").contains(&"role".to_string()),
        "collect schema lists max_items/role"
    );
}

#[test]
fn find_help_documents_capable_filter() {
    // spec:--capable click|type 建议性动作兼容过滤(角色表派生,零额外属性
    // 读;实际能力动作时 pattern 判定)。help 四要素齐备进 after_help 表。
    let (code, stdout) = actl(&["find", "--help"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("--capable"), "help: {stdout}");
    assert!(stdout.contains("click | type"), "help: {stdout}");
    assert!(stdout.contains("role-derived advisory"), "help: {stdout}");
    assert!(stdout.contains("Errors:"), "help: {stdout}");
}

#[test]
fn find_unknown_capable_value_is_protocol() {
    // --capable 取值白名单:未知值 PROTOCOL,且在触碰 UIA 之前拒绝
    let (code, stdout) = actl(&["find", "--name", "anything", "--capable", "bogus"]);
    assert_eq!(code, 2);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "PROTOCOL", "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("capable"));
}

#[test]
fn find_property_batch_harvest_contract() {
    // 2026-10-14 读批轮(spec):--property 与 get 白名单同源(clap
    // value_parser 层拒绝,先于任何 UIA 触碰);--property 与 --target 互斥
    // (target 语义=唯一定位诊断,批量读无集合意义——单目标读走 get)。
    // 降级语义(单元素 read_error 不毁全批)属真机面,契约只钉参数门控
    // 与 help 四要素;--target 互斥是 clap 层(不产 envelope)。
    let (code, _) = actl(&["find", "--name", "anything", "--property", "bogus"]);
    assert_eq!(code, 2, "unknown --property rejected at clap layer");
    let (code, stdout) = actl(&["find", "--target", "focused:", "--property", "value"]);
    assert_eq!(code, 2, "--property conflicts with --target");
    // 2026-10-14 spec(clap 错误信封化):clap 层错误也吐 PROTOCOL 信封——
    // stdout 不变量全路径成立(旧断言钉的是裸 stderr 形态)
    let v: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("clap conflict yields envelope");
    assert_eq!(v["error"]["code"], "PROTOCOL");
    let (code, stdout) = actl(&["find", "--help"]);
    assert_eq!(code, 0);
    assert!(
        stdout.contains("--property"),
        "help documents the batch-harvest flag: {stdout}"
    );
    assert!(
        stdout.contains("read_error"),
        "help documents the per-element degradation: {stdout}"
    );
}

#[test]
fn collect_help_documents_bounded_semantics() {
    // spec:有界收集(枚举主通道+滚动收敛兜底,零注入)、截断如实、items
    // 无 ref 重定向走 find——help 四要素齐备进 after_help 表。
    let (code, stdout) = actl(&["collect", "--help"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("zero input injection"), "help: {stdout}");
    assert!(stdout.contains("truncation_reason"), "help: {stdout}");
    assert!(stdout.contains("re-target via find"), "help: {stdout}");
    assert!(stdout.contains("Errors:"), "help: {stdout}");
}

#[test]
fn collect_budget_and_target_errors_are_protocol() {
    // 参数语义错误先于 UIA 触碰:预算越界/坏目标 → PROTOCOL,不碰窗口
    for args in [
        vec!["collect", "role:List", "--rounds", "0"],
        vec!["collect", "role:List", "--max-items", "5001"],
        vec!["collect", "just-a-word"],
    ] {
        let (code, stdout) = actl(&args);
        assert_eq!(code, 2, "args: {args:?}");
        let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
        assert_eq!(v["error"]["code"], "PROTOCOL", "{v}");
    }
}

#[test]
fn close_window_by_missing_pid_is_not_found() {
    // FR3:--pid 定位;无此进程的窗口 → NOT_FOUND exit 1(离线可测,不碰真实窗口)
    let (code, stdout) = actl(&["close-window", "--pid", "3999999"]);
    assert_eq!(code, 1);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "NOT_FOUND", "{v}");
}

#[test]
fn launch_unknown_program_is_not_found_exit_1() {
    // launch 的失败语义是业务失败(NOT_FOUND exit 1),不是参数错误
    let (code, stdout) = actl(&["launch", "definitely-not-a-program-xyz"]);
    assert_eq!(code, 1);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "NOT_FOUND");
}

#[test]
fn launch_options_after_program_are_rejected_with_guidance() {
    // trailing_var_arg 语义:程序名后的 token 原样转发子进程——--wait-window
    // 写在程序名后曾静默失效且子进程收到垃圾参数(2026-10-05 真机实证:
    // 记事本把选项当文件名打开)。现 fail-fast 指引选项前置,业务失败
    // PROTOCOL exit 1。
    let (code, stdout) = actl(&["launch", "some-program-name", "--wait-window", "Notepad"]);
    assert_eq!(code, 2, "guard fires before resolution, no spawn attempted");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "PROTOCOL", "{v}");
    assert!(
        v["error"]["message"].as_str().unwrap().contains("precede"),
        "guidance must say options precede the program: {v}"
    );
}

#[test]
fn window_commands_without_selector_is_protocol() {
    let (code, stdout) = actl(&["close-window"]);
    assert_eq!(
        code, 2,
        "PROTOCOL (no selector) exits 2 per the exit-code contract"
    );
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "PROTOCOL");
    // maximize-window 同族门控:无锚 PROTOCOL(离线,不触桌面)
    let (code, stdout) = actl(&["maximize-window"]);
    assert_eq!(code, 2, "maximize without anchor");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "PROTOCOL");
    // resize-window:无锚 PROTOCOL;双锚互斥 PROTOCOL(部分字段语义——
    // --x/--y 可选,仅尺寸也合法,窗口几何读写闭环,docs/83 §8 后续)
    let (code, _) = actl(&["resize-window", "--width", "800", "--height", "600"]);
    assert_eq!(code, 2, "resize without anchor");
    let (code, stdout) = actl(&[
        "resize-window",
        "记事本",
        "--hwnd",
        "12345",
        "--width",
        "800",
        "--height",
        "600",
    ]);
    // clap 参数层拒绝(conflicts_with):exit 2 + 人类可读错误(stderr),
    // 不产 envelope(ADR-002 例外面与未知子命令同款)——与语义层
    // PROTOCOL envelope 区分,两者都 exit 2 但 stdout 形态不同
    assert_eq!(code, 2, "resize with both anchors is clap-rejected");
    // 2026-10-14 spec(clap 错误信封化):exit 2 不变,stdout 从空变 PROTOCOL
    // 信封——与语义层 PROTOCOL 同形态,按信封统一消费
    let v: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("clap arg errors yield envelope");
    assert_eq!(v["error"]["code"], "PROTOCOL");
}

#[test]
fn batch_headless_status_has_no_created_windows_and_no_blocked_by() {
    // 同一条 CI 安全调用(status 不开窗)上的两个离线不变量:
    // ① windows_created 空差集时省略(token);
    // ② 前台(终端)在批前基线内 → 步条目不带 blocked_by。
    // 锁屏会话下前台=锁屏界面(非基线非 --app),blocked_by 如实上报是正确行为;
    // 仅当告警指向普通窗口时才视为虚假告警
    let (code, stdout) = actl(&["batch", "--json", r#"["status"]"#]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    let data = &v["data"];
    assert!(
        data.get("windows_created").is_none()
            || data["windows_created"]
                .as_array()
                .is_some_and(|a| a.is_empty())
    );
    let step = &data["steps"][0];
    assert_eq!(step["ok"], true);
    match step.get("blocked_by") {
        None => {}
        Some(b) => assert!(
            b["title"].as_str().unwrap_or_default().contains("锁屏"),
            "no spurious popup warning (got {:?})",
            b["title"]
        ),
    }
}

#[test]
fn paste_requires_app_fail_closed() {
    // paste 是注入类命令:--app 必填,缺失在 clap 层即拒(usage error,
    // 与未知子命令同款:exit 2,stdout 空)
    let (code, stdout) = actl(&["paste"]);
    assert_eq!(code, 2);
    // 2026-10-14 spec(clap 错误信封化):注入类 fail-closed 不变,stdout 带
    // PROTOCOL 信封(消费方可程序化判读拒绝原因)
    let v: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("clap usage error yields envelope");
    assert_eq!(v["error"]["code"], "PROTOCOL");
}

#[test]
fn clipboard_bank_contract() {
    // 2026-10-13 剪贴板轮(RPA 经典坑:粘贴通道毁掉用户剪贴板):
    // save/restore 双动词的离线契约面。真机闭环(文本+CF_HDROP 文件列表
    // 全格式恢复)已另测,这里钉语义层不变量——
    // ①坏 id(路径穿越/空白/超长)PROTOCOL,id 是文件名安全语法;
    // ②restore 不存在的 id 诚实 NOT_FOUND(不静默空过);
    // ③formats 只读诊断,空剪贴板 total:0 也是合法成功(如实)。
    for bad in ["../etc", "a b", "", "x".repeat(65).as_str()] {
        let (code, stdout) = actl(&["clipboard-save", bad]);
        assert_eq!(code, 2, "bad id {bad:?}");
        let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
        assert_eq!(
            v["error"]["code"], "PROTOCOL",
            "id syntax is protocol-level"
        );
    }
    let (code, stdout) = actl(&["clipboard-restore", "no-such-bank"]);
    assert_eq!(code, 1, "missing backup is a recoverable business error");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "NOT_FOUND");
    assert!(
        v["error"]["hint"]
            .as_str()
            .unwrap()
            .contains("clipboard-save"),
        "hint names the creation verb"
    );
}

#[test]
fn screenshot_region_roundtrip() {
    // 最小区域(4x4):CI 安全(任何桌面都有像素),验证 envelope 形态 + 文件真实落盘
    let out = std::env::temp_dir().join("actl_contract_shot.png");
    let out_str = out.to_string_lossy().into_owned();
    let (code, stdout) = actl(&["screenshot", "--rect", "1,1,4,4", "--out", &out_str]);
    assert_eq!(code, 0, "region capture must succeed on any desktop");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["data"]["width"], 4);
    assert_eq!(v["data"]["height"], 4);
    assert!(
        v["data"]["bytes"].as_u64().unwrap_or(0) > 0,
        "non-trivial PNG"
    );
    assert!(out.exists(), "PNG lands at the requested path");
    let _ = std::fs::remove_file(&out);
}

#[test]
fn screenshot_requires_exactly_one_domain() {
    // 全空 = PROTOCOL;--rect 与 --app 互斥 = clap 层 exit 2
    let (code, _) = actl(&["screenshot"]);
    assert_eq!(code, 2);
    let (code, _) = actl(&["screenshot", "--app", "x", "--rect", "1,1,2,2"]);
    assert_eq!(code, 2);
}

#[test]
fn display_screenshot_requires_an_explicit_display_handle() {
    let (_, result) = actl(&["screenshot", "--include-display", "--app", "ACTL"]);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&result).unwrap()["error"]["code"],
        "PROTOCOL"
    );
    let (_, result) = actl(&["screenshot", "--include-display", "--hwnd", "1"]);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&result).unwrap()["error"]["code"],
        "NOT_FOUND"
    );
}

#[test]
fn pointer_commands_with_validated_args() {
    // middle-click / triple-click 与 right-click 同族:目标必填
    let (code, _) = actl(&["middle-click"]);
    assert_eq!(code, 2);
    let (code, _) = actl(&["triple-click"]);
    assert_eq!(code, 2);
    // --with 需要 --physical(组合修饰只在物理点击时有意义);clap 只做
    // requires 校验。修饰键取值域没有离线断言点:窗口解析先于事件编译,
    // 真实桌面上结果随窗口匹配数变化;白名单缺口登记在 ROADMAP
    let (code, _) = actl(&["click", "name:x", "--app", "y", "--with", "ctrl"]);
    assert_eq!(code, 2);
}

#[test]
fn snapshot_keywords_help_surface() {
    let out = support::IsolatedCommand::new()
        .command
        .args(["snapshot", "--help"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("--keywords"), "help must document --keywords");
    assert!(
        text.contains("EMPTY"),
        "zero-hit semantics must be documented"
    );
}

#[test]
fn app_registry_contract() {
    // 共享同一隔离 LOCALAPPDATA(手动管理,不走 IsolatedCommand 的单次语义)
    let dir = std::env::temp_dir().join(format!("actl-appreg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let run = |args: &[&str]| -> (i32, String) {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_actl"))
            .env("LOCALAPPDATA", &dir)
            .env_remove("ACTL_TASK_ID")
            .args(args)
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    };

    let (code, stdout) = run(&["app-register", "test-app", "C:/Windows/System32/cmd.exe"]);
    assert_eq!(code, 0, "{stdout}");
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["data"]["registered"], "test-app");

    let (code, stdout) = run(&["app-list"]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let names: Vec<&str> = v["data"]["apps"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["name"].as_str())
        .collect();
    assert!(
        names.contains(&"test-app"),
        "app-list must show registered app"
    );

    let (code, stdout) = run(&["app-remove", "test-app"]);
    assert_eq!(code, 0, "{stdout}");

    let (code, stdout) = run(&["app-remove", "test-app"]);
    assert_eq!(code, 1);
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["error"]["code"], "NOT_FOUND");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn app_registry_validation_contract() {
    assert_eq!(actl(&["app-register", "", "C:/x.exe"]).0, 2);
    assert_eq!(actl(&["app-register", "has space", "C:/x.exe"]).0, 2);
    assert_eq!(actl(&["app-register", "../evil", "C:/x.exe"]).0, 2);
    assert_eq!(actl(&["app-register", "ok", "relative/path.exe"]).0, 2);
    // pattern without * is rejected
    assert_eq!(
        actl(&["app-register", "ok", "C:/no-wildcard.exe", "--pattern"]).0,
        2
    );
}

#[test]
fn watchdog_terminates_a_stuck_process_with_stderr_marker() {
    // 运行时治理第三轮:UIA 挂起族的进程级防护——ACTL_TEST_HANG_MS 缝
    // 制造确定性无进展,看门狗(800ms)必须在远早于挂起时长内自我终止,
    // 退出码 1 + stderr 标记。2026-10-14 收口:击杀前看门狗线程吐兜底
    // 信封(挂死也可解析),硬退出走注入的 TerminateProcess。
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_actl"));
    command
        .args(["status"])
        .env("ACTL_WATCHDOG_MS", "800")
        .env("ACTL_TEST_HANG_MS", "30000");
    let start = std::time::Instant::now();
    let out = command.output().unwrap();
    let elapsed = start.elapsed();
    assert_eq!(out.status.code(), Some(1), "watchdog exit must be 1");
    assert!(
        elapsed.as_secs() < 10,
        "watchdog must fire well before the 30s hang"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("[watchdog]"),
        "stderr marker missing: {stderr}"
    );
    // 兜底信封:stdout 不再空手而归——挂死路径同样可解析
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let v: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("watchdog kill still yields a JSON envelope");
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "INTERNAL");
    assert_eq!(v["command"], "status", "command refined pre-hang");
    assert!(
        v["error"]["evidence"]["no_progress_ms"].as_u64().is_some(),
        "no_progress_ms carried in evidence"
    );
}

#[test]
fn clap_parse_error_yields_protocol_envelope() {
    // 逃逸路径③(2026-10-14):clap 解析错误此前=裸 stderr+stdout 空,
    // 现转 PROTOCOL 信封+exit 2——与运行路径校验层行为一致,stdout
    // 不变量全路径成立。--help/--version 例外保留人类文本。
    let out = support::IsolatedCommand::new()
        .command
        .args(["--no-such-flag"])
        .output()
        .expect("spawn actl");
    assert_eq!(out.status.code(), Some(2));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let v: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("parse error yields a JSON envelope");
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "PROTOCOL");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--no-such-flag"),
        "clap diagnostic preserved in message"
    );
    // 元命令例外不受影响:--version 人类文本 exit 0
    let out = support::IsolatedCommand::new()
        .command
        .args(["--version"])
        .output()
        .expect("spawn actl");
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(!stdout.contains("\"ok\""), "version stays human text");
}

#[test]
fn focus_help_documents_establish_semantics() {
    // focus 原语(2026-10-11 spec):建立焦点(补 press --target 只断言
    // 的空档)、读回核验、零键注入、失配带 expected/actual 证据——进
    // help 四要素。
    let (code, stdout) = actl(&["focus", "--help"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("SetFocus"), "help: {stdout}");
    assert!(stdout.contains("readback"), "help: {stdout}");
    assert!(stdout.contains("No keys injected"), "help: {stdout}");
    assert!(stdout.contains("Errors:"), "help: {stdout}");
}

#[test]
fn focus_bad_target_is_protocol() {
    // 参数语义错误先于 UIA 触碰
    let (code, stdout) = actl(&["focus", "just-a-word"]);
    assert_eq!(code, 2);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    assert_eq!(v["error"]["code"], "PROTOCOL", "{v}");
}

#[test]
fn pack_popup_ignores_inject_into_plans() {
    // pack 级声明注入(降噪第二轮 pack 来源,2026-10-11):word.yml 的
    // popup_ignores(Word/.docx × 导航/搜索)在 load_plan 时并入——模板
    // 手写声明已撤(pack 单一来源),注入是导航窗格不挡写步的唯一通道
    // (release-review-08 回归的根治)。仓库根 cwd:注入读 skills/actl/apps
    // 相对路径,共享 actl() 继承的 crate 根 cwd 不满足。
    let out = support::IsolatedCommand::new()
        .command
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../"))
        .args([
            "flow-validate",
            "--file",
            "skills/actl/workflows/word-note-typography.yml",
            "--emit-plan",
        ])
        .output()
        .expect("spawn actl");
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(code, 0, "{stdout}");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("envelope json");
    let plan = &v["data"]["plan"];
    let ignores = plan["popup_ignores"].as_array().expect("injected ignores");
    let has = |app: &str, name: &str| {
        ignores
            .iter()
            .any(|i| i["app"] == app && i["name_contains"] == name)
    };
    assert!(
        has(".docx", "导航"),
        "pack word ignores missing: {ignores:?}"
    );
    assert!(
        has("Word", "搜索"),
        "pack word ignores missing: {ignores:?}"
    );
}

#[test]
fn find_image_arg_surface_contract() {
    // find-image(确定性模板匹配,2026-10-12 spec):help 四要素 + 离线参数面。
    let (code, text) = actl(&["find-image", "--help"]);
    assert_eq!(code, 0);
    for element in [
        "Usage",
        "Example",
        "Errors",
        "--threshold",
        "--scales",
        "template",
    ] {
        assert!(text.contains(element), "help missing {element}");
    }
    // 阈值越界 PROTOCOL(exit 2)
    let (code, text) = actl(&["find-image", "--template", "x.png", "--threshold", "1.5"]);
    assert_eq!(code, 2, "{text}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&text).unwrap()["error"]["code"],
        "PROTOCOL"
    );
    // --limit 从属 --all(clap 拒绝)
    let (code, _) = actl(&["find-image", "--template", "x.png", "--limit", "5"]);
    assert_eq!(code, 2, "limit requires --all");
    // 模板文件不存在 → INTERNAL(带 evidence),exit 1
    let (code, text) = actl(&["find-image", "--template", "definitely-missing-xyz.png"]);
    assert_eq!(code, 1, "{text}");
    let v = serde_json::from_str::<serde_json::Value>(&text).unwrap();
    assert_eq!(v["error"]["code"], "INTERNAL");
    assert!(
        v["error"]["message"]
            .to_string()
            .contains("template unreadable")
    );
}

/// app-locate 契约:垃圾名跨通道零候选=NOT_FOUND(五通道 evidence);
/// --register 不改变无候选语义;help 四要素宣告通道面。
#[test]
fn app_locate_contract() {
    use serde_json::Value;
    let out = support::IsolatedCommand::new()
        .command
        .args(["app-locate", "actl-no-such-app-xyz"])
        .output()
        .expect("spawn actl");
    assert_eq!(out.status.code(), Some(1));
    let v: Value = serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap();
    assert_eq!(v["error"]["code"], "NOT_FOUND");
    let channels: Vec<&str> = v["error"]["evidence"]["channels"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c.as_str())
        .collect();
    assert_eq!(
        channels,
        vec![
            "app-registry",
            "app-paths",
            "program-dirs",
            "start-menu",
            "path"
        ]
    );
    // Command 复用会累积 args——每次独立构造
    let out = support::IsolatedCommand::new()
        .command
        .args(["app-locate", "actl-no-such-app-xyz", "--register"])
        .output()
        .expect("spawn actl");
    assert_eq!(out.status.code(), Some(1), "register cannot fabricate hits");
    let out = support::IsolatedCommand::new()
        .command
        .args(["app-locate", "--help"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("Usage:"), "help lacks Usage");
    assert!(text.contains("Example:"), "help lacks Example");
    assert!(text.contains("Errors:"), "help lacks Errors");
    assert!(text.contains("Start Menu"), "help lacks channel surface");
}

/// 存储目录不可写故障注入(2026-10-12 维护区收口):LOCALAPPDATA 指向
/// 不存在/不可写路径时,命令族必须走 INTERNAL 错误契约(如实报因),
/// 不得 panic/死循环/静默。set-dir 只读命令覆盖(status/list-windows);
/// 写命令(status 心跳落盘失败路径)核心面在 SignalPaths——CLI 层验证
/// envelope 仍完整。磁盘耗尽(E(handle))与不可写(EACCES)同族,
/// 注入手法同款。
#[test]
fn unwritable_storage_fails_gracefully() {
    for command in ["status", "list-windows", "app-list", "browser-list"] {
        let dir = std::env::temp_dir().join("actl-unwritable-probe");
        let _ = std::fs::remove_dir_all(&dir);
        // 目录占位一个同名【文件】→ create_dir_all 失败 → 全部落盘路径不可写
        std::fs::write(&dir, b"occupied").expect("occupy");
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_actl"))
            .env("LOCALAPPDATA", &dir)
            .args([command])
            .output()
            .expect("spawn actl");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let _ = std::fs::remove_file(&dir);
        // 两种可接受终态:0 退 + 合法 envelope(纯读命令可能无需存储),
        // 或 1 退 + INTERNAL envelope。禁止:panic(非 0/1 退出码)或无 envelope。
        let code = out.status.code().unwrap_or(-1);
        assert!(
            code == 0 || code == 1,
            "{command} must exit 0/1 under unwritable storage, got {code}"
        );
        if code == 1 {
            let v: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|_| {
                panic!("{command} error output must be a JSON envelope: {stdout}")
            });
            assert_eq!(v["error"]["code"], "INTERNAL", "{command}: {stdout}");
        }
    }
}

/// desktop residue-report 契约(2026-10-12 两起 WMExternal 崩溃框滞留后工具化):
/// help 四要素+清态诚实零样本(全桌面扫描,离线机器上干净环境=空)。
#[test]
fn residue_report_contract() {
    use serde_json::Value;
    let out = support::IsolatedCommand::new()
        .command
        .args(["residue-report"])
        .output()
        .expect("spawn actl");
    assert_eq!(out.status.code(), Some(0));
    let v: Value = serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap();
    assert_eq!(
        v["data"]["total"], 0,
        "clean test env must have no residue: {v}"
    );
    assert!(v["data"]["residues"].is_array());
    let out = support::IsolatedCommand::new()
        .command
        .args(["residue-report", "--help"])
        .output()
        .expect("spawn actl");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("Usage:"), "help lacks Usage");
    assert!(text.contains("Example:"), "help lacks Example");
    assert!(text.contains("Errors:"), "help lacks Errors");
    assert!(text.contains("WER"), "help lacks WER signature surface");
}

/// list-windows 显示器拓扑(2026-10-14 几何事实外露):envelope 恒带
/// monitors[]——agent 跨调用 diff 该数组即可检测显示配置变更(分辨率/
/// DPI/主屏切换/拔插),提前重观察而非拿陈旧坐标撞守卫(用户现场实证)。
/// 语义钉三点:至少一块屏、主屏恰好一块、rect/dpi 形状稳定。
#[test]
fn list_windows_monitors_topology() {
    let out = support::IsolatedCommand::new()
        .command
        .args(["list-windows"])
        .output()
        .expect("spawn actl");
    assert_eq!(out.status.code(), Some(0));
    let v: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap();
    let mons = v["data"]["monitors"].as_array().expect("monitors array");
    assert!(!mons.is_empty(), "at least one monitor");
    assert_eq!(
        mons.iter()
            .filter(|m| m["primary"].as_bool().unwrap_or(false))
            .count(),
        1,
        "exactly one primary monitor"
    );
    for m in mons {
        let r = m["rect"].as_array().expect("rect array");
        assert_eq!(r.len(), 4, "rect is [l,t,r,b]");
        let dpi = m["dpi"].as_array().expect("dpi array");
        assert_eq!(dpi.len(), 2, "dpi is [x,y]");
    }
}

#[test]
fn preview_map_contract() {
    // preview-map(2026-10-14,先看见再设计视图):help 四要素+自描述+参数校验。
    let (code, text) = actl(&["preview-map", "--help"]);
    assert_eq!(code, 0);
    for element in ["Usage", "Example", "Errors", "--duration"] {
        assert!(text.contains(element), "help missing {element}");
    }
    let (_code, stdout) = actl(&["commands"]);
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let names: Vec<&str> = v["data"]["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"preview-map"),
        "preview-map in self-description"
    );
    // 空 --app 在 clap 层缺参即 PROTOCOL;坏 duration 钳制语义(500..30000)
    let (code, _) = actl(&["preview-map"]);
    assert_eq!(code, 2, "missing --app rejected");
}
#[test]
fn image_regions_contract() {
    // image-regions(2026-10-14,盲区几何提议器):help 四要素+自描述+参数校验。
    let (code, text) = actl(&["image-regions", "--help"]);
    assert_eq!(code, 0);
    for element in ["Usage", "Example", "Errors", "--motion", "--rect"] {
        assert!(text.contains(element), "help missing {element}");
    }
    let (_code, stdout) = actl(&["commands"]);
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let names: Vec<&str> = v["data"]["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"image-regions"),
        "image-regions in self-description"
    );
    // 坏 rect 格式/零宽/越界参数 → PROTOCOL(参数面错误退出码 2,语义面 1)
    for args in [
        ["--app", "NoSuchWindowXYZ", "--rect", "1,2"],
        ["--app", "NoSuchWindowXYZ", "--rect", "1,2,0,9"],
        ["--app", "NoSuchWindowXYZ", "--threshold", "10"],
    ] {
        let mut argv = vec!["image-regions"];
        argv.extend_from_slice(&args);
        let (code, stdout) = actl(&argv);
        assert_eq!(code, 2, "PROTOCOL args {:?} -> exit 2", args);
        let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(v["error"]["code"], "PROTOCOL");
    }
    // 未知窗 NOT_FOUND(只读,零授权;合法参数走到窗口解析才失败)
    let (code, stdout) = actl(&["image-regions", "--app", "NoSuchWindowXYZ"]);
    assert_eq!(code, 1);
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["error"]["code"], "NOT_FOUND");
}
