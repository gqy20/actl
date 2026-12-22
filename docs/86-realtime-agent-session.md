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

Windows 设置及显示、声音、蓝牙子页使用固定的 `ms-settings:` 入口，通过受监督的
`actl launch` 交给系统 Explorer。运行时按已知名称映射入口，跳过应用搜索和菜单遍历。
模型仍只能提交应用名称。启动返回已请求，后续操作继续核对活跃窗口和目标页面。

已打开设置时，「点应用」先读取设置窗口并使用当次观察的控件引用。「打开已安装的应用」
可用 `ms-settings:appsfeatures` 直达。实时 `actl_front_report` 接收当前窗口的 HWND，
`actl_snapshot` 可绑定同一窗口。遇到参数错误、观察失败或结果不确定时，会话显示
「等待新指令」，等下一段用户输入再生成，避免继续重试旧动作。工具审计保留显式指定的 HWND。

`actl_inspect_window` 读取一个前台窗口的精简控件树、物理矩形和显示器列表。
`actl_interact` 消耗一次观察，串行执行最多四个步骤，逐步复核前台窗口、进程和几何，
遇到错误或人工输入让行时停止余下步骤。控件点击、语义滚动和导航键均绑定快照 ref。
跨屏移动保留窗口尺寸，并重新读取窗口位置确认目标显示器。指定左、中、右时额外核验横向位置，并返回实际矩形。

`scroll_until` 必须独立执行。先检查绑定容器内的精确控件名称和离屏状态。目标已可见时零滚动，目标明确不在可视区时才滚一格并重查。达到上限、观察失败、窗口变化或用户停止时结束。目标是像素特征或容器缺少稳定的可访问标识时，模型可用单格滚动和动作后的新画面继续判断。审计记录每次观察耗时和送达格数。

拖动使用相对所观察窗口的坐标，要求最近已经共享屏幕帧，实际路径执行前校验窗口和遮挡。
会话暂停、接管或新语音开始时关闭动作进程的控制管道，执行端在动作检查点取消并释放已按下的鼠标。
执行器收尾且当前模型响应结束后即记录并回传工具结果。共享开启时，交互结束立即唤醒采集器，未核验的交互在发起下一轮模型生成前最多等新帧 1.2 秒，并单独记录等帧耗时。用户正在说话时，动作后的画面随该段语音提交。已核验的动作继续使用结构化结果。回包区分输入送达与核验结果，
画布对象变更仍需借助后续画面确认。观察控件文本只回传模型，不写入实时审计。

`actl_open_settings_apps_category` 在已前台就绪的简体中文 Windows 设置中完成「应用」分类导航。ACTL 从原生枚举绑定窗口身份，检查引导层，再用[设置页导航工作流](../skills/actl/workflows/settings-apps-navigation.yml)维护的局部导航和页面选择器执行并核验。一次模型工具调用覆盖定位、点击和页面确认。有未知前台提示或窗口身份变化时停止。

启用屏幕共享并配置 `QIANWEN_API_KEY` 时，窗口会话可用 `actl_visual_decide`。模型在用户指向画面或结构化观察仍有歧义时提交当前观察 ID、简短意图和最多八个候选 ref。ACTL 核对前台窗口和边界，采集该窗口的 PNG，通过 `actl decide` 咨询千问 Token Plan 的 `decision-model`。每份观察最多咨询一次，接管、暂停、关闭共享或观察过期后丢弃结果。

视觉工具返回候选 ref 或弃权。后续点击须另走 `actl_interact`，核对同一观察、目标窗口和动作护栏，并验证页面变化。没有可用 ref 时仍需补充观察。临时图片和请求文件在工具收尾时移除，实时审计记录图片字节数、模型请求耗时、置信度与弃权原因。

`actl_list_windows` 使用 `list-windows --native` 快路径，只读取 Win32 顶层窗口和
显示器拓扑，不触发 UIA 全量树遍历。需要控件内容时才进入 `snapshot` 或
`front-report`，避免把重观察放在每次实时对话的首个工具调用上。

运行时从 `ACTL_OMNI_API_KEY` 读取密钥，开发环境可从仓库根目录 `.env` 读取，
密钥不进入提示词、日志、stdout 或版本库。当前阶段的连通测试只建立会话并
输出 `session.updated`，不自动执行桌面写操作。

## 8. 第三阶段媒体输入与闭环测试

普通会话以执行为主，模型使用纯文字输出。状态条旁的浮窗不抢焦点，显示麦克风转写、
模型短文本和 ACTL 动作进度。实时转写只写入显示快照，不进入会话审计。
麦克风、屏幕共享和操作暂停分别控制。暂停和接管停止待执行动作，但采集按各自开关继续。
只有静音关闭麦克风，结束会话关闭全部采集。

客户端在短静音或连续约 2.5 秒后提交音频片段，下一片段继续采集。
普通语音补充不会自动取消动作；明确的语音停止指令暂停执行，已送达动作保留原有核验语义。
只读工具也在后台执行，语音提交与下一次模型响应通过同一会话串行调度。
窗口清单只回传有限数量可用窗口，模型返回的 token 用量按会话累计。

`actl-realtime` 提供同步媒体事件发送接口。`input_audio_buffer.append` 接收
16 kHz、16-bit PCM 字节并进行 Base64 编码。`input_image_buffer.append` 接收
JPEG 屏幕帧，限制原始帧不超过 190 KiB。`input_audio_buffer.commit` 在手动
模式下提交当前音频和图像缓冲。

`session.update` 声明 PCM 输入、纯文字输出和紧凑视频表示。屏幕帧必须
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
暂停和接管会停止执行，麦克风与屏幕共享各自维持当前开关。停止后释放采集资源，可直接启动新会话。
界面通过带会话 ID 的 `realtime-control.json` 发送控制请求，后台只处理当前会话的请求。
`realtime.json` 保留显示用字幕和近期审计摘要，结束会话时清除字幕。

## 10. 真实媒体采集与会话审计

`actl-realtime --capture-media` 通过 FFmpeg 的 DirectShow 和 GDI 输入采集音频与桌面。
麦克风以 20 ms 为一块持续读入 16 kHz 单声道 PCM。队列满时丢弃新块并记录其序号区间。
屏幕帧下采样到 1280 像素宽，通过变化与间隔门控后暂存。可用
`ACTL_REALTIME_AUDIO_DEVICE` 指定麦克风，用 `ACTL_REALTIME_SCREEN_MIN_INTERVAL_MS` 调整帧门控间隔。
文本请求为共享画面预热一小段静音 PCM，再提交视觉缓冲。语音路径在静音或 2.5 秒分段边界刷新屏幕帧。

共享开启时，屏幕采集线程在有效 JPEG 后通过 `actl list-windows --native` 读取前台窗口，没有 UIA 深扫描。发给模型的摘要只有前台 HWND/PID、物理矩形、已知应用提示、疑似弹层状态和重叠最大的显示器，不包含任意窗口标题或后台窗口清单。原生查询预算为 450 毫秒，画面开始采集到观察完成超过 1.4 秒、或在生成时画面已超过 2.3 秒，保留媒体提交并省略摘要。原生采样与图像读取不是原子操作，执行前仍按原有机制核对窗口实例和前台状态。

Qwen3.8-Omni-Flash-Realtime 在最新 JPEG 与音频提交后，通过本轮 `response.create` 获得该 JPEG 的事件 ID、采集和观察时间及桌面摘要。摘要使用响应级指令，与基础提示词一起提交，不更新常驻会话指令。未发送新画面的轮次不继承上轮摘要。前台身份或几何变化时，即使 JPEG 指纹相同，也接受一次新帧；未提交的相同画面可刷新为较新的采集样本。审计仅记录画面和请求 ID、采样间隔和摘要字节数。

GDI 单帧抓取使用较高的 FFmpeg 输入帧率缩短启动探测，采集循环仍按约一秒一张调度，上传继续走画面变化和上下文门控。

本机同轮对比中，旧抓取参数耗时 2,584 毫秒，改用 30 fps 输入探测后为 819 毫秒。新版三次本地采样的抓取加原生枚举耗时为 1,224、1,324 和 1,594 毫秒。最后一条超过配对预算。独立的真实 Qwen 测试使用合成画面，附摘要时返回测试句柄，下一轮未附摘要时返回空值标记。

`realtime-events.jsonl` 按 `session_id` 筛选、按 `seq` 排序即可还原一轮会话。`timestamp_ms` 用于跨日志对齐，
`elapsed_ms` 为单调会话时钟。新版记录使用 `schema_version=2`，读旧日志时允许新字段缺省。

| 事件 | 查什么 |
| --- | --- |
| `audio_buffer`、`audio_capture`、`audio_coverage` | 提交原因 `silence` 或 `max_duration`、片段首尾块号、采集与发送量、队列峰值、最长等待、丢弃块区间。块号从 1 递增，每个区间首尾均包含。丢块区间携带采集时钟上的首尾时间。静音和会话收尾单独记下丢弃的排队块及未提交的发送量。 |
| `transcription`、`response_request`、`first_response`、`response` | 用 `segment_id`、服务端 `item_id`、本地 `request_id` 和 `response_id` 核对分段、首个转写、首个模型输出和响应结束。已发提交按服务端确认顺序关联。未确认的段没有服务端关联，无法对齐时保留缺口。 |
| `tool_call`、`tool_result` | 用 `tool_call_id` 核对入队、派发、取消请求、观察、送达、已验证、不确定或失败。记录提交到工具请求、派发到收尾、取消到收尾、回包字节和集合条目数。续跑响应保留来源工具 ID。 |
| `response_usage` | 按响应保留输入、输出和总 token，记录服务端实际返回的文本、音频、图片、缓存等数字分项。耗时字段与 token 分开读取。 |
| `screen_coverage`、`session` | 记录画面采集、门控接受和实际提交次数，以及整场模型事件汇总和审计写入失败数。 |

需要核对“刚才点下去了没有”时，在 `history/<call_id>.jsonl` 用 `realtime_tool` 事件的会话 ID、工具 ID
和子进程 PID 对应原生调用。原生日志中的 `action` 记录 `executing`、`delivered` 或部分送达等阶段。
用同一原生调用的 `call_elapsed_ms` 比较派发与送达。输入回读还会记录 `verification`，
跨屏移动的核验耗时记在工具步骤中。只有存在核验证据时才记为已验证。应用未提供可核验结果时，
工具结果可以停在送达或结果不确定。

默认日志保留关键事件，文字增量和成功采集的单帧明细按需用 `ACTL_REALTIME_AUDIT_VERBOSE=1` 打开。
详细模式仍只记录脱敏元数据。原始音频、截图、转写、工具参数、工具回包内容和密钥仅按各自运行路径使用，
会话审计不保存它们。日志写入失败时，诊断页显示未保存记录数和近期时间线。写入恢复后继续记录，序号可定位缺口。

## 11. 无麦克风回归

- `cargo test -p actl-realtime --lib session::text_tests -- --nocapture` 读取 [Realtime 场景 YAML](../fixtures/realtime/settings-navigation.yml)，用模拟 WebSocket 和工具执行器回归设置已打开、冷启动、连续输入和派发后取消。新增相同类型的场景可直接加 YAML。场景声明起始状态、输入轮次、模拟工具结果和通过条件；`on_dispatched_text` 在执行器收到对应调用后才注入本地停止指令。
- 每轮保留在 `target/realtime-scenarios/<场景 ID>/<运行 ID>/`，内含执行时的 YAML 快照、原始审计事件和 `report.json`。报告标明模拟模式，记录会话 ID、通过状态、逐工具结果、文本到首个工具、派发到收尾及送达到核验的耗时。页面场景要求先有动作送达证据，再有同轮的目标页观察；取消场景要求有派发和取消记录且没有送达。
- 独立程序 `actl-realtime.exe --text-stdin` 从标准输入读 UTF-8 文本，每行一条，沿同一个会话提交给真实 Qwen。停止短句走本地取消。发送端可在观察到响应完成或工具事件后再发下一行。EOF 后等待在途响应和工具收尾，整轮最多 90 秒。这个入口关闭媒体并仅注册只读桌面工具，适合测文本到模型再到 ACTL 观察。
- 真实 Windows 点击用 [设置应用导航工作流](../skills/actl/workflows/settings-apps-navigation.yml) 验证。用实际 HWND 和起始页、目标页的独有控件绑定，用现有 ACTL 授权运行。冷启动先独立记录启动到窗口就绪，再执行同一个导航步骤，避免把窗口加载耗时计入点击。

### 浏览器画布输入对比

在独立浏览器的空白 Excalidraw 会话，使用 [审批流程图输入计划](../fixtures/realtime/excalidraw-approval.json) 验证 7 个节点、8 条箭头和 10 处文字。该计划使用中文工具栏及 1234×700 CSS 像素视口。画布批量命令复用同一连接，动作前检查 URL、视口、点位命中及编辑器焦点。截图用于最终核对图形；命令的送达报告单独保留。

```powershell
actl browser-canvas --session <session> --plan fixtures/realtime/excalidraw-approval.json --timeout 20000
```

本机运行中 61 步送达耗时 6.74 秒，截图确认图形和文字完整。菜单覆盖落笔点时，动作前拒发，送达数为零。模拟父进程在首个画布拖动按下时关闭控制管道，浏览器收到抬起事件，批次返回 `ABORTED`，随后步骤没有派发。语音触发、场景坐标重规划和逐条连线绑定核验仍需单独验证。

### WebRTC 传输对比

开发入口使用独立 Chromium profile，把同一段语音和同一张合成屏幕送入两条线路。WebSocket 以 16 kHz PCM 小块和每轮最后一张 JPEG 提交，WebRTC 以音频轨和每秒两帧的 640×480 视频轨发送。两路使用同一个模型、文字输出和 `representation_compact=normal`。测试通过返回的 `ACTL BLUE` 核对模型确实看到了画面。合成屏幕无需访问桌面，测试入口也无需启动显示端。

```powershell
node prototypes/realtime-webrtc/bench.mjs loopback path/to/speech.wav target/realtime-webrtc/loopback.json
node prototypes/realtime-webrtc/bench.mjs cloud path/to/speech.wav target/realtime-webrtc/cloud.json
```

使用 Node 24、FFmpeg 和 Chrome 或 Edge。自定义浏览器路径通过 `ACTL_BENCH_CHROMIUM` 指定。云端模式读取 `ACTL_OMNI_API_KEY` 和 `ACTL_OMNI_REALTIME_WEBRTC_HOST`，可选用 `ACTL_OMNI_REALTIME_WEBRTC_API_KEY` 覆盖 WebRTC 凭证。WebRTC Host 使用百炼业务空间域名，WebSocket 可用 `ACTL_OMNI_REALTIME_WS_URL` 指定同区域、同模型地址。长效密钥由 Node 进程处理，浏览器只交换 SDP 和实验数据。

报告记录连接就绪、音频结束、首段文字和响应完成时间。WebRTC 额外记录服务端 VAD 事件与每轮响应状态。可用 `ACTL_BENCH_RTC_SILENCE_MS` 比较不同的静音阈值，默认 800 毫秒。首段文字相对音频结束的耗时允许为负，代表服务端在回放结束前已结束语音分段。建议使用一段单句、首尾几乎无静音的语音来比较整轮延迟。

WebSocket 流量按计入文本帧头和客户端掩码的 UTF-8 字节计算。WebRTC 分别记录 RTP 媒体、浏览器传输统计和 SDP 字节。两边的计数口径均未覆盖完整的网卡开销。每语音分钟流量是本轮字节数除以语音时长的归一值，短会话中的固定开销也会被折算。费用以服务端返回的输入和输出 Token 与对应地区公开单价估算。回环模式只量本地媒体传输，模型用量留空。

使用 [百炼 WebRTC 接入](https://help.aliyun.com/zh/model-studio/omni-realtime-webrtc-access) 和 [模型价格](https://help.aliyun.com/zh/model-studio/qwen3-8-omni-flash-realtime) 核对协议和估价。ACTL 状态条继续使用生产 WebSocket 会话。切换入口前还需验证服务端 VAD 下的连续输入、打断、静音和工具执行。

北京区真会话使用 2.04 秒单句语音，对默认 800 毫秒和 400 毫秒 VAD 分别跑三轮。两种协议均正确读出单标签画面，原始报告位于本地 `target/realtime-webrtc/vad-*.json`。

| 指标 | WebSocket | WebRTC |
| --- | ---: | ---: |
| 音频结束到首字中位数 | 344 ms | 1509 ms（800 ms VAD）／1074 ms（400 ms VAD） |
| 每轮上行／下行中位数 | 101.3／7.2 kB | 23.5／12.8 kB，另有约 9.2 kB SDP 正文 |
| 每语音分钟上行／下行 | 2.98／0.21 MB | 0.69／0.38 MB，未计 SDP |
| 视频输入 Token | 75 | 150 |
| 每轮模型估价 | ¥0.0003165 | ¥0.0004320 |

早期画面有两个文字区域，WebRTC 三轮中有两轮读了页眉。改用单标签画面后两路各六轮均通过。单标签结果用于验证画面可达，复杂桌面的目标识别准确率仍需实测。

`ACTL_BENCH_SCENARIO=scroll-transient` 让标签随滚动进入视区，最后一帧已看不到它。北京区真实会话三轮中，WebRTC 均读出标签，单张末帧的 WebSocket 均返回 `NONE`。音频结束后 WebRTC 首字中位数为 1,055 毫秒，末帧 WebSocket 为 367 毫秒。原始数据在本地 `target/realtime-webrtc/scroll-*.json`。这个场景验证短暂画面的识别，桌面滚停和跨屏落点通过各自的执行器核验。

`realtime-events.jsonl` 通过 `text_id` 关联输入和首个响应。该响应的工具入队记录 `text_to_tool_call_ms`，工具收尾记录 `dispatch_to_settled_ms` 和观察、送达、核验、取消等结果。跨响应沿 `continuation_of` 追溯，通过实际页面核验判断场景是否成功。文本正文不写入审计。
`ACTL_TRACE=1` 或 `ACTL_TRACE_FILE` 仍可输出事件调试打点。

`ACTL_REALTIME_EXECUTION_MODE=deep` 在回传前额外检查只读工具信封。两种模式共用同一工具权限。
`summarize_usage` 可聚合 `response_usage` 行，真实成本按服务端实际用量与计费项计算。

### Windows 设置真机耗时基线

同一台 Win11 26H2（build 26300.10251，zh-cn），ACTL 证据二进制指纹 `08def817cdd6f209db5c752aebba4415`。暖窗轮从导航流程启动起计时，窗口已在前台、首页已就绪。重回首页的准备时间单列。用原生活动的 `executing` 和 `delivered` 划分动作边界，页面核验使用稳定谓词。

| 暖窗导航（3/3 验证通过） | 中位数 | 范围 |
| --- | ---: | ---: |
| 流程开始到「应用」选择送达 | 4,627 ms | 3,942–5,189 ms |
| 动作准备到执行开始 | 2,523 ms | 1,801–2,982 ms |
| 动作执行到送达 | 55 ms | 48–136 ms |
| 送达到应用页面核验 | 908 ms | 575–968 ms |
| 流程开始到应用页面核验 | 5,202 ms | 4,910–6,097 ms |

冷窗从确认无系统设置进程和可见同名窗口开始。使用 [启动工作流](../skills/actl/workflows/settings-open-home.yml) 等待唯一可见窗口，之后按新 HWND 核验首页。两条有效样本启动请求送达分别为 2,555 和 3,055 ms，首页核验在 12,857 和 10,002 ms 完成，含窗口获取、焦点核验、重新绑定和稳定观察。另两条旧方案样本在启动请求送达后失去前台锚点，观察走入其他窗口并失败，保留为失败证据。

一条冷窗样本继续导航时，前台报告把设置自身的嵌套窗口列为未知提示，点击未派发。冷窗到应用页尚无成功样本。暖窗证据显示执行前等待占主要耗时，原生导航尚未达到 1 秒内送达的比较线。另一次真实 Qwen 只读探针用 672 ms 发出工具调用，181 ms 收尾并返回预期的 `NOT_FOUND`。这个样本独立于原生写入路径。实验记录留在 `target/settings-latency/`，与历史语音轮及模拟数据分开读取。

预告停留改为按实际时间计时后的调试对照中，旧版完成一次暖窗导航，新版样本在设置嵌套窗口触发未知提示时停止，缺少可比较的导航送达数据。新版关闭本轮设置测试窗口时，预告确认耗时 571 ms，预告停留 542 ms，期间两次交接检查分别耗时 247 ms 和 237 ms。对照产物和打点留在 `target/realtime-speed-check/`。
