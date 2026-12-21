# 86 · Realtime Agent Session

## 1. 定位

Realtime Agent Session 是本机的长连接桌面协作运行时。它把用户输入、屏幕观察、actl 结构化结果和模型 function call 放进同一条有序会话流，服务于连续的“感知 → 操作 → 核验 → 重新规划”循环。

`actl decide` 继续负责一次性候选消歧、危险升级和咨询卡判断。它不承担实时会话的主循环。

实时链路不使用 MCP。Qwen 通过本地 function call schema 请求受控动作，本机 runtime 直接派发 actl 能力；`actl-mcp` 仍是独立的远程访问适配，不参与该链路。

## 2. 模型输入

会话按需向模型发送以下数据：

- 用户语音流和文字输入，包括中途改向、停止和接管指令
- 目标窗口或区域的自适应屏幕帧
- `snapshot`/`find` 的 UIA 结构化观察与 `snapshot_id`
- 前台窗口、焦点状态和 `front-report` 引导层
- function call 的动作结果、错误码、证据和恢复提示
- `verify` 的后置断言结果
- 用户抢占、暂停、停止、断线和恢复等控制事件

默认不发送 API key、全量日志、无关窗口内容、原始键盘记录、密码、验证码或未经脱敏的敏感文本。截图优先限定到目标窗口或区域；空闲帧率低于动作执行期帧率，动作后发送核验帧。

## 3. 双向事件协议

每个事件包含 `schema_version`、`session_id`、单调递增的 `seq`、`source`、`kind`、可选 `stop_generation` 和 `payload`。`source` 取 `user`、`model`、`actl` 或 `runtime`。

事件类型最小集合如下：

```text
user_input
screen_update
observation
tool_call
action_started
action_result
verification_result
needs_review
user_interrupted
session_paused
session_stopped
error
```

同一会话只接受严格递增的 `seq`。用户停止或接管提高停止代次，旧代次的写操作不得继续执行或自动重放。写操作同一时刻串行，观察结果和未知状态如实回传。

## 4. function call 边界

第一阶段只提供：

```text
snapshot
find
screenshot
get
front-report
click
type
verify
```

模型不能调用 shell、任意文件系统操作、任意坐标注入或绕过 UIA/授权护栏的内部函数。每个写操作必须经过现有动作预告、前台与输入让行、停止代次检查和结果核验。

## 5. YAML 提示词

提示词使用版本化 YAML 管理，至少记录 `schema_version`、`name`、`model`、`system`、`rules`、`tools` 和 `safety`。运行时保存提示词内容摘要与模型版本，确保同一会话可追溯。提示词文件不保存密钥，密钥只从独立环境变量读取。

## 6. 第一阶段验收

第一阶段先不接真实写入业务和 MCP，使用 mock provider、计算器/记事本和本地 browser fixture 验证：

1. 建立与关闭 session
2. 只读屏幕问答
3. 记事本输入并 `verify`
4. 输入过程中用户停止并改写目标
5. 外部 actl 事件推动模型继续
6. 动态改向
7. 危险操作进入 `needs_review`
8. provider/actl 断线、非法 function call 和窗口关闭后的暂停

## 7. 第二阶段最小实现

`actl-realtime` 提供同步 WebSocket 边界适配，默认连接
`qwen3.8-omni-flash-realtime`，也可通过 `ACTL_OMNI_REALTIME_WS_URL` 和
`ACTL_OMNI_REALTIME_MODEL` 覆盖。握手后先等待 `session.created`，再发送
`session.update`，只有收到 `session.updated` 才视为会话建立成功。

本地 function call 默认开放四个只读工具：`actl_list_windows`、`actl_snapshot`、
`actl_front_report` 和 `actl_get`。`response.function_call_arguments.done`
由本机解析并派发到 `actl` 子进程，结果通过 `function_call_output` 回传，
随后发送 `response.create`。未知工具和参数错误在本机拒绝，不经过 shell，
也不进入 MCP。

### 记事本写入试验

开发验收可用 `ACTL_REALTIME_NOTEPAD_HWND` 显式绑定独立的 Windows 记事本空文档，
再从同一构建目录启动 `actl-realtime.exe --capture-media --mic-only`。绑定值来自
`actl list-windows --native` 的窗口句柄。启动后，把绑定的记事本切到前台再说出写入请求。
普通状态条启动不会启用记事本内容写入试验。

启用试验后才声明 `actl_notepad_write`。模型只能提交一段最长 2,000 字符的文本。
每个会话最多发起一次写入，沿用本机动作授权、执行代次和快照身份绑定。
授权后在同一控件检查空值，使用剪贴板粘贴并核验完整读回，不打开或保存文件。
暂停、接管和停止取消未完成的试验，已经发出的输入可能已生效，结果不确定时禁止重放。
会话日志关联 `notepad_write` 和本地任务 ID，记录结果与耗时，试验的工具结果与事件日志不包含输入原文。

### 会话内应用操作

从原生状态条的麦克风通过硬件输入启动会话时，`actl-signal` 为该会话授予打开应用、
切换窗口和正常关闭窗口的权限。已通过显示端打开全局「自动」时，经显示端的其他启动入口也可授予该范围。
直接运行后台程序不会建立这项授权。显示端在内存中保存会话和停止代次，并在桌面执行前核对
请求属于它启动的 Realtime 进程的活跃子进程。操作照常预告和审计，正在使用键鼠时让行。

模型通过 `actl_open_app` 请求已安装的桌面应用名，通过 `actl_switch_window` 和
`actl_close_window` 使用当前窗口列表中的句柄和进程 ID。只有能唯一解析到已注册或系统
应用目录的名称才可启动，模型不能传递程序路径或参数。应用已经收到了启动请求时先返回送达状态。
关闭复用 `WM_CLOSE` 和窗口消失核验。遇到已存在的前台弹窗或关窗后的保存提示，
工具返回 `NEEDS_REVIEW`，会话说明应用正在等待用户决定，保留原生弹窗供用户处理。

`actl_inspect_window` 读取一个前台窗口的精简控件树、物理矩形和显示器列表。
`actl_interact` 消耗一次观察，串行执行最多四个步骤，逐步复核前台窗口、进程和几何，
遇到错误或人工输入让行时停止余下步骤。控件点击、语义滚动和导航键均绑定快照 ref。
跨屏移动保留窗口尺寸，并重新读取窗口位置确认目标显示器。

拖动使用相对所观察窗口的坐标，要求最近已经共享屏幕帧，实际路径执行前校验窗口和遮挡。
会话暂停、接管或新语音开始时关闭动作进程的控制管道，执行端在动作检查点取消并释放已按下的鼠标。
启用共享时，动作结束后有界等待新一帧再请求模型继续。回包区分输入送达与核验结果，
画布对象变更仍需借助后续画面确认。观察控件文本只回传模型，不写入实时审计。

`actl_list_windows` 使用 `list-windows --native` 快路径，只读取 Win32 顶层窗口和
显示器拓扑，不触发 UIA 全量树遍历。需要控件内容时才进入 `snapshot` 或
`front-report`，避免把重观察放在每次实时对话的首个工具调用上。

运行时从 `ACTL_OMNI_API_KEY` 读取密钥，开发环境可从仓库根目录 `.env` 读取，
密钥不进入提示词、日志、stdout 或版本库。当前阶段的连通测试只建立会话并
输出 `session.updated`，不自动执行桌面写操作。

## 8. 第三阶段媒体输入与闭环测试

`actl-realtime` 提供同步媒体事件发送接口。`input_audio_buffer.append` 接收
16 kHz、16-bit PCM 字节并进行 Base64 编码。`input_image_buffer.append` 接收
JPEG 屏幕帧，限制原始帧不超过 190 KiB。`input_audio_buffer.commit` 在手动
模式下提交当前音频和图像缓冲。

`session.update` 声明 PCM 输入、24 kHz PCM 输出和紧凑视频表示。屏幕帧必须
先有一段音频输入，随后与音频一起提交。运行时对屏幕帧执行内容指纹门控和最小
间隔门控，并用有界滚动窗口暂存帧。一个语音 turn 最多提交
`ACTL_REALTIME_CONTEXT_FRAMES` 帧，默认只提交最新帧，避免采集线程的帧 backlog
一次性进入 Qwen image buffer。

测试夹具启动本地 WebSocket 服务，发送模拟的
`response.function_call_arguments.done`，由运行时调用只读 actl 脚本，再验证
`function_call_output` 和 `response.create` 回到服务端。测试不连接真实 Qwen，
也不操作用户桌面。

## 9. Realtime 前端呈现与控制

麦克风入口位于悬浮状态条和会话详情。点击后由 `actl-signal` 启动同目录的
`actl-realtime.exe --capture-media --mic-only`。麦克风采集就绪后显示“可以说话”，
屏幕共享默认关闭，可在详情页单独开启。

状态条显示会话阶段并提供暂停与继续。详情页同时提供停止、屏幕共享、字幕和诊断。
暂停关闭本地采集和播放，继续重新打开设备。停止释放采集和播放后关闭会话，终止快照不会阻止重新启动。
界面通过带会话 ID 的 `realtime-control.json` 发送这些命令，后台只接受属于当前会话的请求。
本地 `realtime.json` 保留最近一段用于显示的字幕，无原始音频或屏幕帧。字幕在停止时清除，事件审计仅保留事件类型与指标。
语音输出通过本地 `ffplay` 播放，播放器不可用时保留字幕。运行时检测到新的语音输入时可中断播放和正在生成的模型回答。

## 10. 真实媒体采集与会话审计

启用真实媒体采集时运行 `actl-realtime --capture-media`。运行时通过本机
`ffmpeg` 的 DirectShow 音频输入和 GDI 桌面输入采集 16 kHz 单声道 PCM 与
每秒一帧的 JPEG，屏幕帧最长边下采样到 1280。音频设备可用
`ACTL_REALTIME_AUDIO_DEVICE` 指定，未指定时
从 DirectShow 设备清单选择第一个音频设备。该开关需要用户显式启动，避免
后台进程意外打开麦克风或持续读取桌面。每次屏幕采集都会记录 stdout 字节数、JPEG
校验、退出码、stderr 和错误文本，采集失败会被标记为 rejected，不伪造成功状态。

麦克风以单个持续运行的 FFmpeg 进程输出 PCM，运行时以 20 ms 音频块读取。
输入队列有上限，接收端繁忙时丢弃超出队列的块。暂停或停止会终止采集进程。
界面在等待会话控制确认期间显示「正在暂停」等请求状态，已暂停等完成态由运行时发布。

每个会话还会写入 `realtime-events.jsonl`。记录包含会话 ID、递增序号、毫秒
时间戳、事件类别、状态、延迟和模型返回的 input/output/total token。服务端 error 事件会记录
错误码和脱敏消息。屏幕媒体还记录
帧大小、门控接受次数和实际提交次数。日志只保留
脱敏摘要，原始音频、截图、密钥、完整提示词和完整模型输出不落盘。
`ACTL_TRACE=1` 或 `ACTL_TRACE_FILE` 会额外输出 realtime 事件调试打点，仍只走
stderr 或指定文件，不污染 actl stdout JSON envelope。详情面板同时显示 token
用量和会话运行时长。`latency_ms` 表示单次 response 从请求发出到
`response.done` 的耗时，`elapsed_ms` 表示整个会话运行时长，两者不混用。
文本请求会先发送一小段静音 PCM 预热音频缓冲，随后刷新已接受的屏幕帧并 commit，最后发送
`response.create`。这是 Qwen 图像缓冲的协议要求。语音请求则在音频提交前刷新屏幕帧。
屏幕帧只作为视觉输入发送，文本路径的静音音频仅用于满足图像缓冲的协议 commit。
真实音频使用简单能量门，记录 `audio_vad started/stopped`，检测到连续语音后在静音边界
提交音频并发送 `response.create`，同时记录 `audio_buffer committed`，避免每秒屏幕帧触发一次新的模型响应。可以用
`ACTL_REALTIME_SCREEN_MIN_INTERVAL_MS` 调整帧门控间隔。

function call 分为快速执行和深度核验两条策略。默认的 `fast` 路径立即派发只读
actl 并回传结果，设置 `ACTL_REALTIME_EXECUTION_MODE=deep` 后会在回传前检查
actl 成功信封和工具类型，作为深度核验扩展点。两条路径共享同一 allowlist，
深度模式不会放宽工具权限。

延迟和 token 记录可用 `summarize_usage` 汇总 `response_usage` 审计行。仓库测试
用最近一次 1,335/35,466 input token 的基线与有界窗口样本做回归对比，断言有界
上下文同时降低总延迟和输入 token。

