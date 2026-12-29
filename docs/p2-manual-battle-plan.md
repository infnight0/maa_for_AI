# P2 手动战斗实现规划

日期：2026-12-29（M0–M6 之后的修订版）  
状态：M0–M6 已实现并完成 1-7 实机验证/受控故障演练（M4-5 显式连续自动模式已实现但默认关闭、需单独策略开关；干员/敌人位置、血量、技能、再部署字段缺 CV 能力保持 unresolved）。实现基线为提交 `2e8ec6d` + M4/M4-5/M5/M6 改动，M0–M3 过程与证据见 [p2-spike.md](p2-spike.md)，M4 见 [p2-m4-record.md](p2-m4-record.md)，M4-5 见 [p2-m4-5-record.md](p2-m4-5-record.md)，M5/M6 见 [p2-m5-m6-record.md](p2-m5-m6-record.md)。本文只把已完成内容作为约束，并列出仍需后续迭代的项。

## 0. 当前状态

已经完成（M0–M6）：

- 状态机与安全边界：初始 `Paused` 必须来自真实暂停帧；手动动作只排队，必须由显式 `advance(budget_ms)` 执行；命令 ID 幂等；`Ended` 为终态。
- 输入与观察：core-host 提供截图、点击（`AsstAsyncClick`，失败回退 `adb input tap`）和滑动（`adb shell input swipe`）；常驻 OCR 助手把单帧识别从 7–9 秒降到约 0.4–0.7 秒；`battle-vision` 支持暂停/运行/结算/未知分类和费用、击杀、速度、生命值等字段的读取，读不到即未知。
- 会话：真正的 `DeviceLease`、单线程 BattleManager、SQLite 的 battles/battle_events/battle_commands/battle_snapshots 表、崩溃恢复标记、HTTP 和 CLI 的手动战斗入口。
- 一个动作闭环：在 1-7、第二编队、1280×720、1X 下，用“卡片拖到目标格，再从格子中心拖向方向箭头”的方式部署了干员“红”到 `[6,5]` 朝右；费用 32→28，新帧确认落位，推进后暂停确认成功。
- 基线测试：本轮完整重跑 **71 passed / 0 failed**（`cargo test --workspace -- --test-threads=1`）；release 构建通过，`live-bin/` 与 release 产物一致。
- **M4（规则计划与显式窗口内求值）**：`POST /v1/battles/{id}/plan`（CLI `battle plan / clear-plan`）仅在已确认暂停时可设置/替换/取消计划，保存 `plan_version`、规范化 JSON 的 SHA-256 与 `plan_set/plan_rejected/plan_cleared` 事件；预检逐规则输出 `supported/reasons`，不可观测条件（`wave_gte`、`unit_*`）与未标定动作（`skill/retreat/set_speed`）返回 `CAPABILITY_UNAVAILABLE`，schema/引用错误返回 `PLAN_REJECTED`，失败不改版本。规则在显式 `advance` 窗口内按最新帧求值（三值逻辑、未知不触发、非 Running 帧不派发），一次最多一个动作在途；`active_ms` 只累计窗口内未暂停活动时间并在暂停确认前冻结；`max_fires` 默认 1、`once=true` 等价 1，`deadline_ms/cooldown_ms/required` 均基于 `active_ms`。规则触发的 `deploy` 复用 M3 拖拽/确认链，并在发送输入前复核 `min_dp`；动作失败或 required 超时先停止后续规则并请求/确认暂停，再进入 `needs_attention`（`ACTION_NOT_VERIFIED`/`TRIGGER_TIMEOUT`），不自动重试。fake BattleIo/vision 覆盖 12 个场景；真机 1-7 验证一次 `dp_gte=40` 规则触发单个 `红/[6,5]/right` 部署并确认耗尽后不重复触发。
- **M4-5（显式连续自动模式，默认关闭）**：单独的 `policy.allow_battle_auto`（默认 false，需与 `allow_battle_manual` 同时开启）；`POST /v1/battles/{id}/auto/start {command_id}`（CLI `battle auto start`、MCP `maa_battle_auto`）仅在已确认暂停且存在 open 计划规则/排队动作时接受并立即返回，actor 循环执行离散窗口（每窗口恢复→求值/执行→到达预算或 `auto_max_actions_per_window`→暂停并新帧确认）。阈值：`auto_window_ms` 默认 12000、`auto_max_actions_per_window` 默认 1、`auto_max_windows` 默认 20。窗口内 `pause/auto stop/SetPlan/人工 Action` 或失败都会先停止并请求/确认暂停：pause/stop 返回 paused 会话，计划修改/人工动作返回可重试的 `CONTROL_BUSY`（须显式重试），失败进入 `needs_attention`；`acknowledge` 只接受 `resume_auto=false`，不提供隐式恢复，再次运行必须新的显式 `auto/start`。事件 `auto_started/auto_window_started/auto_window_finished/auto_stopped`，会话视图 `auto` 摘要审计。fake 5 场景 + 状态机测试；真机 1-7 验证一次显式 auto 启动、单窗口单次 `dp_gte` 触发部署后 `auto_stopped(no_open_rules_or_pending_actions)` 回到 Paused、确认暂停且无重复动作（见 [p2-m4-5-record.md](p2-m4-5-record.md)）。
- M4 后测试基线：`cargo test --workspace -- --test-threads=1` 为 **95 passed / 0 failed**（新增 battle-runtime 11、agentd fake IO 12、HTTP 路由 1）；`cargo build --release` 通过，`live-bin/` 四个可执行文件已更新为本轮 release 产物。
- **M5（周期快照与时间线）**：`battle.sampling_ms` 默认 0=关闭，开启后在 `advance` 窗口内周期采样（实测 1-7/真实 OCR 稳定帧约 1.2–1.4s/帧，2s 周期可用；首帧含 OCR 冷启动约 8s，因此默认不开启）；预算安全边际 `sampling_margin_ms` 不足时跳过并记录 `sampling_gap`，deadline/暂停永远优先。快照新增 `kind`（session/manual/event/periodic/action/paused/failure）、`coverage`、`capture_cost_ms`，`GET /v1/battles/{id}/snapshots`（CLI `battle snapshots`）默认摘要+Artifact 引用、`expand=true` 展开；periodic 按 `max_periodic_snapshots` 只裁剪最旧行，非 periodic 与失败证据保留。M5-3/M5-4 spike 结论：文本 OCR 读不到干员/敌人的位置、血量、技能、再部署/轨迹字段，全部保持 `units.status=unresolved`，计划预检继续拒绝相关条件。真机单次推进保存 2 条 periodic 快照并按时间线取回。
- **M6（稳健性/MCP/上线收口）**：真机完成“推进中杀守护进程→重启→会话 interrupted、无自动恢复/补发、证据保留、租约释放后普通 Job 成功”和“推进中杀 core-host→advance 返回 PAUSE_UNCONFIRMED、end 可见报告最终暂停未确认并释放租约、下一 Job 重新拉起 core-host 成功”；并发提前暂停/并发拒绝、pause_unconfirmed 边界、命令幂等与令牌作用域由 fake/HTTP 集成测试覆盖；嵌套 mock-core-host 构建用文件锁跨进程串行化，`cargo test --workspace` 默认并行通过；`maa-mcp` 新增 8 个薄战斗工具（无像素/原始输入、显式 advance、默认关闭策略不变）并完成 live stdio 冒烟；部署 profile 版本化并逐项校验（`CALIBRATION_INVALID`）；会话 `stats` 与 advance `observability` 记录 OCR 未知率/采样缺口/动作失败/推进与暂停确认时延，战斗错误统一带会话/命令/最后快照引用。详见 [p2-m5-m6-record.md](p2-m5-m6-record.md)。
- 当前测试基线：`cargo test --workspace`（默认并行）**109 passed / 0 failed**；`cargo build --release` 通过；`live-bin/` 四个可执行文件已更新。手动模式与连续自动模式均默认关闭（`policy.allow_battle_manual=false`、`policy.allow_battle_auto=false`）。

明确未做/遗留：

- M5-3/M5-4：干员位置/血量比例/技能状态/再部署倒计时、敌人位置/血量/跨帧轨迹均未识别（文本 OCR 无文本锚点，需要新 CV 组件与真实帧夹具精度验证），继续为 unresolved；敌方精确血量不承诺。
- 支持矩阵仍只有 1280×720、1-7、第二编队 12 卡、红为卡序 0、1X；其他关卡/分辨率/编队明确返回 `CALIBRATION_INVALID`，不是通用解。

当前范围仍严格限制为：Windows + MuMu、1280×720、1-7、第二编队（12 张卡片时“红”在首位）、1X、固定标定 `card_px=[65,650]`、`tile_px=[850,500]`、`direction_px=[990,500]`。任何不匹配都应拒绝，不能回退为猜测或通用点击。

## 1. 实测结论：后续设计必须遵守的约束

1. **暂停界面仍有费用、击杀（如 `6/41`）、速度、卡片和左侧选中信息，但没有游戏内时钟。** `game_time` 目前始终为 `unresolved(reason=not_displayed_in_battle_ui)`。M4 的 `elapsed_ms_gte` 只能使用运行时自己的单调计时，明确标为活动时间/低精度推断，不能伪称游戏时间。
2. **暂停时不能部署。** 暂停下可以选中卡片并看到可部署格，但点地图不会出现方向界面。因此所有地图动作都必须入队，在下一次 `advance` 窗口里执行；暂停下调用动作返回 `ADVANCE_REQUIRED`。
3. **部署是两段拖拽。** 正确顺序是卡片拖到目标格，出现方向菱形后，从格子中心拖向方向箭头并松手；不是“点卡片再点地图”。动作验证以新帧中的费用变化、方向界面消失、信息面板/卡片状态为准。
4. **动作延迟是秒级。** 截图约 0.4–0.8 秒，常驻 OCR 约 0.4–0.7 秒/帧（首帧约 1.4 秒），拖动约 0.3–0.7 秒/次，另有进程和 UI 动画开销。`advance(1500)` 实测墙钟约 2828ms，`advance(7000)` 含一次部署约 9204ms。M5 不能在不测量节拍的情况下承诺“每 2 秒稳定采样”。
5. **识别只覆盖当前标定和文本型信息。** 运行中的中文 OCR 会出现乱码，击杀、速度、生命值等字段可能未知；`battle-vision` 目前没有敌人/干员位置、血条和再部署识别。没有该能力时，对应条件必须在预检时被拒绝。
6. **当前只有手动模式，没有连续自动运行。** 真实会话只验证到“接管 → 排队一个部署 → 显式推进/自动暂停 → 结束”。技能、撤退、调速、自动计划和多干员都还没有标定。

## 2. 当前结构

```text
maa-agent（CLI） / HTTP 客户端
        │
        ▼
agentd: BattleManager（单线程 actor）
  ├─ battle-runtime：状态机、命令门控、battle-plan.v1 校验（无 I/O）
  ├─ battle-vision：1280×720 文本/关键词识别（当前标定：1-7）
  ├─ battle store：SQLite 会话/命令/事件/快照 + Artifact
  └─ BattleIo：core-host capture/click + adb swipe
                   └─ 常驻 OCR 助手 scripts/ocr_server.ps1

DeviceLease ←──── 普通 Job worker（Job 与战斗会话互斥）
```

`maa-mcp` 还没有注册任何战斗工具。AI 目前通过 CLI/HTTP 使用既有入口，底层像素坐标不出现在这些入口中。

核心不变量继续有效：暂停只能由画面确认；`advance` 只能从已确认暂停发起；输入只能在已确认暂停后排队或在推进窗口内发生；失败先停止输入、请求暂停，再报告并进入 `needs_attention`/`pause_unconfirmed`。

## 3. 剩余任务

### M4：规则计划与显式窗口内求值

目标：允许会话在暂停时绑定一个受限计划，让费用、击杀、活动时间等已证实可读的条件触发已标定的部署动作。第一版规则只在显式 `advance` 窗口内运行；连续自动模式最后考虑，默认关闭。

**M4-1 计划生命周期。** 实现 `POST /v1/battles/{id}/plan`（暂定）：仅 `paused` 状态可设置/替换计划；复用 `battle-plan.v1` 校验后，再按当前会话的能力和标定做一次预检。保存计划版本/哈希与事件，返回 `plan_version`；推进中不允许改计划。空计划或取消计划的行为要明确。计划本身不启动推进。

**M4-2 条件与动作能力门控。** 计划校验器能表达条件不等于运行时已经观测得到。M4 第一版只接受：

- 条件：`dp_gte`、`kills_gte`、`elapsed_ms_gte`（运行时活动时钟）、`action_completed`；
- 动作：`deploy`，且参数必须匹配 `battle.deploy_profile`（当前只有 1-7 的“红/`[6,5]`/right”）。

`wave_gte`、`unit_ready`、`unit_hp_ratio_*`、`unit_skill_ready`、`unit_redeploy_ms_lte` 以及 `skill`、`retreat`、`set_speed` 在 M5 对应识别器和标定落地前一律返回 `CAPABILITY_UNAVAILABLE`/`PLAN_REJECTED`，不能“接受规则但永远等不到条件”。预检输出要列出每条规则不支持的具体原因。

**M4-3 规则求值与节拍。** 在 `advance` 窗口内复用“截图 → 识别 → 决策 → 动作”的循环；一次最多一个动作在途。条件只在最新帧上求值，未知不能当假；识别失败时等待下一次采样，到截止仍未决则按规则的超时处理。必须定义 `deadline_ms`、`cooldown_ms`、`max_fires`、`once`、`required` 的时间基准，建议以“本次计划生效后的累计未暂停时间”计算，并在事件中记录每个规则的触发/过期/未知次数。

**M4-4 执行与失败。** 触发的 `deploy` 必须再次核对费用、暂停/运行状态、动作是否在途和标定是否有效，然后走 M3 已验证的拖拽与确认链。成功记录 `action_completed`；动作失败、方向界面未确认、落地后费用未变化等继续走 `ACTION_NOT_VERIFIED`，停止后续规则，请求暂停，确认后进入 `needs_attention`。已发出的拖拽不能自动重试。可选项从未触发才记 `not_triggered`。

**M4-5 自动模式（可选，最后做）。** 若策略允许，可在手动闭环和计划求值稳定后增加显式连续模式；它必须单独开关、单独审计，默认关闭。开启后仍保持“任何计划修改、人工接管、失败都先暂停”；不提供隐式恢复。若时间不足，M4 先交付“只在显式推进窗口内求值”，不阻塞手动模式。

> **M4/M4-5 实现状态（2026-12-29 晚）**：M4-1/M4-2/M4-3/M4-4/M4-6 已实现并在 1-7 完成一次真实规则触发部署；M4-5 显式连续自动模式随后补完并在 1-7 验证（默认关闭、单独策略开关、无隐式恢复），详见 [p2-m4-5-record.md](p2-m4-5-record.md)。实现细节与偏离约定（例如 `max_fires` 默认 1、`action_completed` 仅引用同一计划内规则 id、取消计划同样使版本号递增）见 [p2-m4-record.md](p2-m4-record.md)。

**M4-6 测试与出口。** 在 fake BattleIo/vision 上验证：费用达到阈值只部署一次、费用回落再升高不重复；击杀阈值触发；`elapsed_ms_gte` 不受暂停时间累加；未知读数不触发；条件超时/动作失败先暂停再报告；计划替换仅在暂停可用；命令幂等不重复部署；超出标定能力在预检失败。真实 1-7 上至少验证一次“规则触发单个已标定部署”，整个过程由显式推进驱动。M4 的文件范围主要是 `battle-runtime` 的规则求值模型、`agentd/battle.rs`、store/http、protocol/config；不向 AI 暴露坐标。

### M5：周期快照与局面深度

目标：在推进窗口内按可控节拍保存轻量快照，并在字段确有识别能力时逐步加入干员和敌人的位置、血量、技能/再部署信息。M5 不改变 M4 的规则安全边界，也不阻塞 M4。

**M5-1 运行中周期采样。** 在 `advance` 循环中加入带预算的采样调度：截止时间到来时暂停优先于采样；如果一次截图+OCR+落盘赶不上余量，就跳过本次并记录 `sampling_gap`，不能延长预算或延迟必须执行的动作。暂停/动作前/动作后/失败时仍用高质量快照。默认周期必须由实测决定，建议先验证 2–5 秒，不能把设计值当指标。

**M5-2 快照类型与时间线。** 明确区分 periodic/event/action/failure/paused 快照，保存 seq、来源帧、标定版本、采集成本、字段未知列表和覆盖率。增加时间线查询（如 `GET /v1/battles/{id}/snapshots` 或复用 events 游标）和保留策略；默认只返回摘要和 Artifact 引用，按需展开，避免整场战斗塞入模型上下文。

**M5-3 干员局内字段。** 以现有固定标定为起点，逐个增加已部署位置、血量比例、技能状态、再部署剩余时间等字段；每个字段先做识别 spike 和真实帧夹具，再决定是否进入快照或触发条件。不能把计划动作日志里的费用/冷却计时推算成画面事实；看不到就是未知。

**M5-4 敌人字段。** 敌人数量/位置、血条比例和跨帧跟踪需要新的 CV 能力，已超出文本 OCR。先做小范围可行性验证，再决定用哪种识别组件（可评估 MaaFramework 自定义识别器，或独立的图像识别模块）；轨迹 ID 只作会话内尽力标识，遮挡/新出现可断开，不进入规则依赖直到有精度证据。敌方精确血量不承诺。

**M5-5 测试与出口。** fake 时钟下验证周期采样不会推迟暂停、预算耗尽优先于采样、未知字段不补旧值；识别夹具覆盖目标字段的正例/反例；在真实 1-7 单次推进中至少保存一组周期快照并成功按时间线取回。M5 各字段可分批交付，未完成的字段保持未知。

> **M5 实现状态（2026-12-29 晚）**：M5-1/M5-2 已实现并用真机验证（会话 `b_8b442ee1ef1b4e93be50e0c790a6a7bd`，advance 8000 保存 2 条 periodic 快照，时间线摘要正常）；M5-3/M5-4 完成可行性结论：文本 OCR 无法读取目标字段，全部保持 unresolved；M5-5 的 fake 测试覆盖预算优先级、sampling_gap、未知不补旧值与时间线/裁剪。

### M6：稳健性、MCP 与上线收口

**M6-1 真实故障恢复。** 补做真机“推进中杀守护进程/杀 core-host → 重启 → 查询会话”演练：不自动恢复、不自动重发动作；租约释放后普通 Job 才可取任务，活动会话标记 `interrupted`/`needs_review`，证据保留。已有一个历史 interrupted 会话可作为数据点，但不能代替受控演练。

**M6-2 并发与异常 API。** 多客户端同时发 `advance`/`pause`/`action`/`end` 的串行与幂等；`pause_unconfirmed` 下只允许查询/`acknowledge`/`end`；end 在无法确认暂停时的可见结果；令牌作用域与关闭设备边界；错误响应统一携带会话/命令/最后快照引用。确认任何异常路径都没有后续输入或租约泄漏。

**M6-3 测试稳定性。** 当前基线在本轮单线程重跑为 71 passed，但测试易受 `mock-core-host` 并发构建影响（README 和 p2-spike 已提示）。把 mock-core-host 改为一次构建/共享产物或串行化相关集成测试，确保标准命令 `cargo test --workspace` 可重复通过；CI/本地都按同一命令验收。

**M6-4 MCP 战斗工具。** 在手动/推进语义稳定后，把现有控制面能力包装成少量薄工具：状态/快照、接管、显式 advance、语义部署、暂停、结束；默认只给 `paused` 后显式推进的路径，不暴露坐标和原始输入。`maa-mcp` 仍然只转发 HTTP 协议，维护工具 schema 与 policy 说明。

**M6-5 标定与能力校验。** 把部署标定做成有版本/可校验的 profile；开战前核对 1280×720、关卡、编队/卡片顺序和动作参数，任何不匹配就拒绝。不要把“1-7 红在首位”的前提藏进默认值；文档明确当前支持矩阵。

**M6-6 观测与文档。** 记录推进/暂停时延、OCR 未知率、采样缺口、动作各步骤超时与失败分类，便于判断规则节拍；更新 [README](../README.md) 和实机记录，明确手动模式的启用步骤、能力边界和停用方法。

**M6 出口**：在上述故障注入、并发、真机中断、MCP 冒烟和标定拒绝场景通过前，不把战斗能力标记为可用于日常；手动模式仍保持默认关闭。

> **M6 实现状态（2026-12-29 晚）**：M6-1 真机完成杀守护进程与杀 core-host 两次受控演练；M6-2 并发/异常/幂等/令牌作用域 fake+HTTP 测试通过；M6-3 嵌套 mock 构建加文件锁，`cargo test --workspace` 默认并行通过；M6-4 8 个 MCP 薄工具上线并完成 live stdio 冒烟；M6-5 版本化 profile 校验与 `CALIBRATION_INVALID` 拒绝；M6-6 会话 stats/advance observability/错误引用富化与 README/记录更新。手动模式仍默认关闭，未标记为日常可用。

## 4. 测试与验收基线

当前已经通过的基线：`cargo test --workspace`（默认并行）为 109 passed；`cargo build --release` 通过；`live-bin/` 四个可执行文件与当前 release 一致。`p2-spike.md` 记录 M0–M3 的真实闭环与失败路径，`p2-m4-record.md` 记录 M4 的实现、fake IO 测试与 1-7 实机验证，`p2-m4-5-record.md` 记录 M4-5 连续自动模式实现与真机验证，`p2-m5-m6-record.md` 记录 M5/M6 实现、fake/HTTP 测试与真机周期采样/故障演练/MCP 冒烟证据。

后续每次改动至少补齐：

- **纯逻辑**：规则时间基准（暂停不计入）、once/max_fires/required、未知值、命令幂等、租约和恢复。
- **fake 设备**：条件触发、动作成功/失败、超时、暂停未确认、采样缺口和预算优先级。
- **识别夹具**：新增字段的正例、错误读数应返回未知的反例；真实帧中 UID 等敏感区域若进入仓库夹具需先遮罩。
- **真机**：只在已批准的 133 测试账号、无人占用模拟器时进行，不使用理智药/源石；先 1-7，失败即停并记录，不在无法确认状态下重试。

## 5. 建议的下一轮顺序

1. ~~M4-1/M4-2：计划生命周期与真实能力门控~~（已完成）。
2. ~~M4-3/M4-4：显式 `advance` 窗口内求值并执行 `deploy`，fake 失败分支 + 133/1-7 真实规则部署~~（已完成）。
3. ~~M4-5 显式连续自动模式（单独策略开关/审计/默认关闭）~~（已完成，见 [p2-m4-5-record.md](p2-m4-5-record.md)）。
4. ~~M5-1/M5-2：周期采样和时间线；M5-3/M5-4 独立识别 spike~~（已完成/结论为需 CV，字段保持未知）。
5. ~~M6-3 测试稳定性；M6-4 MCP 接入；M6-1 真机故障演练；M6-5 版本化标定校验；M6-6 观测与文档~~（已完成）。
6. 后续若继续：基于 MaaFramework 自定义识别器或独立 CV 模块的干员/敌人字段识别（先做真实帧夹具 spike 与精度证据）；连续自动模式阈值可按更多关卡/编队的实测调整。

## 6. 仍需用测量决定的点

- **规则节拍**：当前一轮截图+OCR+验证的耗时决定了 `dp_gte`/`kills_gte` 的触发精度和 `advance` 预算。M4 实测（1-7、1280×720、真实 OCR）：`advance(9000)` 含一次规则触发的部署 `wall_ms=11333`，其中 `active_ms` 从触发记录 102ms 到部署验证完成 9615ms（约 9.5s，含两次拖拽、方向界面确认与落点/费用验证），`pause_verified=true`；`advance(1500)` 空窗口 `wall_ms=3110`。因此依赖 `dp_gte/kills_gte` 的规则至少需要覆盖一次采样+一次动作的预算（当前建议 `advance` 7000–9000ms、`deadline_ms` 不小于 12000，按实测调整）。
- **默认周期**：M5 实测（1-7、真实 OCR、守护进程同跑）：稳定帧完整快照（截图+OCR+落盘）约 1191–1379ms，周期 2 秒可行；首帧含 OCR 冷启动约 8006ms，冷启动后 `last_sample_cost_ms` 会回落到 ~1.3s。代码默认 `sampling_ms=0`（关闭），由使用者按测量结果显式开启（示例配置 2000ms + margin 300ms）。
- **自动模式阈值**：允许哪些条件进入连续模式、单次推进的最大动作数、连续失败如何升级；M4 前只实现显式窗口求值。
- **M5 字段清单**：干员血量、技能状态、再部署、敌人位置/血量分别需要多少标定和识别投入；按 spike 结果决定，不把“全部可读”作为前置条件。
