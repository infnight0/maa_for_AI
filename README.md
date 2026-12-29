# maa-agent — MAA 面向 AI 的操作层

`maa-agent` 是连接 [MAA](https://github.com/MaaAssistantArknights/MaaAssistantArknights)（MaaCore）与 AI / 自动化客户端的独立工程。它把常见游戏操作封装为可审计的工作流，并通过命令行、本地 HTTP API 与 MCP 提供一致的 JSON 接口。

> 本项目是非官方独立实现，不修改 MaaCore、MAA 资源或现有 MAA 脚本；MaaCore 与游戏资源需由使用者自行提供。

设计背景与需求来源见 [MAA-AI友好化设计方案.md](MAA-AI友好化设计方案.md)。设计文档描述目标，实际能力以本 README 和命令输出为准。

## 主要特性

- **三种入口，同一语义**：`maa-agent`（CLI）、`maa-agentd`（本地控制面 + HTTP API）、`maa-mcp`（stdio MCP 适配器）共用同一套工作流与任务模型。
- **可审计的工作流**：`observe`、`daily`、`fight`、`recruit`、`roster`、`copilot` 均返回任务 ID、事件、结构化结果与证据工件。
- **离线知识查询**：基于 MAA 资源查询关卡、地图、干员、物品；可选导入 PRTS Wiki 离线快照。
- **安全默认值**：单写者设备队列、策略上限、幂等键、令牌作用域、账号守卫、证据保留策略，以及异常后的 `needs_review` 人工复核状态。
- **单进程加载 MaaCore**：只有 `maa-core-host` 通过 C ABI 加载 MaaCore，控制面与工作流不直接持有 MaaCore 指针。

## 架构

```text
AI / 自动化客户端
   ├─ maa-agent (CLI)
   ├─ maa-mcp (stdio MCP)
   └─ HTTP (127.0.0.1:17890，Bearer 令牌)
            │
       maa-agentd   控制面：任务队列 / worker / SQLite / 策略 / OCR / HTTP
            │ 换行分隔 JSON
       maa-core-host   唯一加载 MaaCore 的执行进程
            │ C ABI
         MaaCore ── ADB ── MuMu 模拟器 / 游戏
```

## 环境要求

- **操作系统**：Windows 10/11（当前目标平台；界面 OCR 依赖 Windows.Media.Ocr，设备提供者仅实现 MuMu）。
- **Rust 工具链**：稳定版，edition 2021；需要 MSVC Build Tools 或其他 C 编译器（`rusqlite` 的 bundled SQLite 需要编译 C 代码）。
- **PowerShell 5.1** 与可用的 `zh-Hans-CN` OCR 语言包（`observe` 等读取流程需要）。
- **MAA 数据目录**：包含 `lib/MaaCore.dll` 及其依赖（如 `onnxruntime_maa.dll`、`opencv_world4_maa.dll` 等）与 `resource/`（`stages.json`、`tasks/`、`Arknights-Tile-Pos/` 等）。这些文件不包含在本仓库中。
- **可选：真实设备任务**：模拟器已启动、ADB 可用、游戏已登录到测试账号，且游戏界面为受支持的 1280×720 布局。
- **可选：远程 Copilot 作业**：系统自带的 `curl.exe` 与网络访问。

当前只支持单设备、单控制者。同一模拟器同一时间只能由一个写者操作，不要与其他 MAA 脚本或自动化工具并行控制。

## 构建

```powershell
cargo build --release
```

构建产物位于 `target\release`：

- `maa-agent.exe`：CLI
- `maa-agentd.exe`：控制面守护进程
- `maa-core-host.exe`：MaaCore 宿主进程
- `maa-mcp.exe`：MCP stdio 适配器
- `mock-core-host.exe`、`fake-mumu-manager.exe`：测试替身

## 快速开始

以下示例使用 PowerShell；路径仅作占位，请按实际位置替换。

```powershell
# 1. 准备两个目录：独立的 MAA_HOME 与已有的 MAA 数据目录
$MaaHome = "$env:USERPROFILE\maa-home"
$MaaData = 'C:\path\to\maa-data'   # 内含 lib\ 与 resource\

# 2. 安装 / 固定 Core 与资源、生成配置与令牌、启动守护进程并自检
.\target\release\maa-agent.exe --home $MaaHome setup --source $MaaData --gpu auto

# 3. 状态、自检与离线知识查询（不触发模拟器）
.\target\release\maa-agent.exe --home $MaaHome status
.\target\release\maa-agent.exe --home $MaaHome doctor
.\target\release\maa-agent.exe --home $MaaHome info stage AP-5
.\target\release\maa-agent.exe --home $MaaHome info operator 桃金娘
.\target\release\maa-agent.exe --home $MaaHome info item 30012
```

`setup` 细节：

- `--source` 可省略，此时读取环境变量 `MAA_DIST_DIR`；如果 `MAA_HOME` 已安装过，也可以不提供。
- 源目录支持 `lib/`，或 `core/`，或直接包含 `MaaCore.dll`；资源目录支持 `resource/` 或 `MaaResource/resource/`。
- 可安全重跑：默认跳过大小相同的文件，保留已有配置与令牌，重建 `lock.json` 并启动守护进程。`--force` 可覆盖复制已有 Core/资源文件。
- 可选参数：`--port`、`--adb-path`、`--address`、`--account-name`、`--no-start`、`--preset`、`--gpu`。
- `--home` 省略时使用 `MAA_HOME` 环境变量，否则使用 `%LOCALAPPDATA%\maa-agent`。
- `setup --portable` 在未指定 `--home` 时使用当前目录的 `.maa-home`；后续命令需同样设置 `MAA_HOME=.maa-home` 或传入 `--home .maa-home`。

部署完成后的 `MAA_HOME` 布局：

```text
MAA_HOME/
  lock.json                 Core / 资源 / 知识指纹与适配器版本
  config/agentd.json        守护进程配置（设备、OCR、策略、超时、后端等）
  config/auth.json          本机令牌：admin / execute / read
  config/ocr.ps1            Windows OCR 助手（内嵌，缺失时自动写出）
  data/core/lib/            MaaCore 及其依赖（从 --source 复制）
  data/resource/            MAA 资源快照（含 tasks、Arknights-Tile-Pos 等）
  state/maa.db              SQLite：jobs / job_events / facts / artifacts / roster / kv
  state/agentd.log          守护进程日志
  state/core/debug/asst.log MaaCore 日志
  artifacts/<job_id>/       截图与结构化证据
```

开发时可不安装直接运行构建产物：`maa-agent` 会在同目录寻找 `maa-agentd.exe` 与 `maa-core-host.exe`，也可用 `MAA_AGENTD_EXE`、`MAA_CORE_HOST_EXE` 指定。

## 命令行

stdout 始终是一个 JSON 信封（默认紧凑，`--pretty` 缩进）；日志与警告写入 stderr；`--json` 仅为兼容保留。成功退出码为 0，CLI 级错误退出码为 1。任务本身处于 `failed` 或 `partial` 仍属于一次成功的 API 调用。

```text
maa-agent [--home DIR] [--pretty] <command>
  setup [--portable] [--source DIR] [--preset daily] [--gpu auto|webgpu|directml|cpu]
        [--port N] [--adb-path P] [--address HOST:PORT] [--account-name NAME] [--no-start] [--force]
  doctor [--quiet]
  status
  capabilities
  observe [--reuse-frame] [--include-image] [--wait 90]
  info <stage|map|operator|item|guide> <query> [--detail summary|tiles|full]
  roster [--refresh] [--rarity N] [--elite N] [--min-level N] [--name Q] [--limit N] [--cursor C] [--wait S]
  run daily [--steps startup,recruit,infrast,mall,award] [--wait S] [--idempotency-key K]
  run fight --stage AP-5 [--fallback 1-7] [--runs N] [--max-medicine 0] [--max-originite 0]
            [--series 0] [--wait S] [--idempotency-key K]
  run recruit [--times N] [--expedite] [--refresh] [--wait S] [--idempotency-key K]
  run copilot --plan FILE|URL|ID [--dry-run] [--no-formation] [--loop-times N] [--refresh-plan] [--wait S] [--idempotency-key K]
  run roster [--wait S] [--idempotency-key K]
  job get ID [--events] | wait ID [--timeout S] | cancel ID | logs ID
  job list [--status S] [--workflow W] [--limit N] [--cursor C]
  facts
  artifact get ID [--out FILE]
  knowledge import-wiki FILE
  device status|start|stop
  daemon start|stop|status|reset-backends
  validate-plan FILE
  validate-battle-plan FILE
  battle attach|status [ID]|snapshot [ID] [--cached]|pause [ID]|ack [ID]|end [ID]|list
  battle advance [ID] --budget-ms N --command-id ID
  battle deploy [ID] --operator NAME --tile X,Y --direction D --command-id ID
```

`run` 与 `observe` 会立即返回 `job_id`；`--wait N` 最多阻塞 N 秒，超时**不会**取消任务。`job get` 返回 `status`、`progress`、`outcome`、`result`、`error` 与 `artifacts`。

## 工作流

| 工作流 | 作用 | 关键语义 |
| --- | --- | --- |
| `observe` | 只读截图 + OCR | 读取屏幕类型、主界面理智与 UID；读不到的字段进入 `unresolved`，不用旧值补空缺 |
| `daily` | 日常任务链 | 支持 `startup`、`recruit`、`infrast`、`mall`、`award` 子集，每步独立超时与状态 |
| `fight` | 指定关卡作战 | 先做策略与理智预检，再用 `FightTimes` / `StageDrops` 回调核验完成次数；支持显式 `--fallback` |
| `recruit` | 公开招募 | 汇总 `RecruitResult` 回调；超时或崩溃进入 `needs_review` |
| `roster` | 读取干员列表 | 执行 OperBox 任务并将结果落库，后续可离线筛选 |
| `copilot` | 执行 PRTS+ 作业 | 支持本地 JSON、PRTS+ 作业 ID 或白名单 HTTPS 链接；可 `--dry-run` 仅做校验 |

### fight 的预检与核验

- 解析关卡并核对策略上限（默认 `max_medicine=0`、`max_originite=0`、`max_fight_runs=100`）。
- 通过 OCR 读取理智；不要求或无法确认理智时返回 `OCR_UNCERTAIN`，不会冒险开战。
- `runs` 省略时按 `floor(理智 / 单次消耗)` 计算并受策略上限约束；可负担次数不足且未允许理智药/源石时返回 `INSUFFICIENT_SANITY`。
- 完成次数以 `FightTimes.times_finished` 为主，`StageDrops` 为回退；没有完成证据时结果为 `partial` + `TASK_INCOMPLETE`。
- 关卡未开放等错误归类为 `STAGE_UNAVAILABLE`；只有显式传入 `fallback` 才切换关卡，并记录在 `outcome.fallback_used`。
- 教程关（如 `TR-11`）可以离线查询，但 MaaCore 的 `Fight` 不会推进强制教学对话，不建议用于自动作战。

### copilot 的来源限制

`--plan` 接受本地 JSON 路径、PRTS+ 作业 ID（数字、`prts://<id>`、`maa://<id>`，经 `https://prts.maa.plus/copilot/get/<id>` 获取）或 `prts.plus` / `prts.maa.plus`（含子域）的 HTTPS 链接。远程获取使用 `curl.exe`，不跟随重定向，仅允许白名单主机；作业正文中的 URL 或指令只作为不可信数据，不会被执行。远程作业会缓存到 `MAA_HOME/knowledge/copilot/`，`--refresh-plan` 可强制刷新。

`--dry-run` 不会连接设备或进入战斗。执行前需要已有 roster；缺失干员、精英化、等级、技能等不满足时返回 `COPILOT_REQUIREMENTS_UNMET`。

## 任务状态与恢复

状态取值：`queued` / `running` / `succeeded` / `partial` / `failed` / `cancelled` / `interrupted` / `needs_review`。

## 手动战斗（P2，M0–M6）

交互式接管一场**已人工进入**的战斗；默认关闭（`policy.allow_battle_manual=false`），不会自动进场、编队或连续运行。

- `battle attach`：获取设备租约并接管当前战斗；运行中先点击暂停，只有新截图识别到暂停画面（`PAUSE`/“暂停中”，置信度≥阈值）后才返回 `paused` + `battle_snapshot.v1`；否则返回 `PAUSE_UNCONFIRMED`/`OBSERVATION_LOST` 并释放租约。
- `battle snapshot [--cached]`：只读取得新鲜快照（不改变推进状态）；承诺字段为 `mode`、`pause_verified`、`dp`、`kills`、可见时的 `speed`/`life_points`，读不到即 `unresolved`（战斗界面没有游戏内时钟，`game_time` 恒为 unresolved）。M5 起快照还带 `kind`（session/manual/event/periodic/action/paused/failure）、`coverage`（dp/kills/speed/life_points 四个跟踪字段的当帧覆盖率）与 `capture_cost_ms`；`units` 是显式 unresolved 结构（干员位置/血量/技能/再部署、敌人位置/血量/跟踪均未识别，见下文边界）。
- `battle deploy --operator ... --tile ... --direction ...`：语义动作，暂停中**只排队**并返回 `ADVANCE_REQUIRED`，不发送地面点击；随下一次 `advance` 窗口执行（首版只支持 `battle.deploy_profile` 里标定的一个 1-7 干员/格子/方向）。
- `battle advance --budget-ms N --command-id ID`：解除暂停、按预算运行（窗口内执行已排队动作并逐步验证）、预算到点或提前暂停时点击暂停并等新帧确认后再返回；调用方断开仍会在预算结束时自动暂停。报告含 `requested_ms/wall_ms/observed_game_ms/overshoot_ms/pause_verified/time_precision` 与动作步骤。任何动作验证失败都会停止后续步骤、请求暂停并进入 `needs_attention`/`ACTION_NOT_VERIFIED`，不自动重试已发出的点击。
- `battle plan --file plan.json [--command-id ID]`（HTTP `POST /v1/battles/{id}/plan`，请求体 `{"plan": {...}}`）：仅在已确认暂停（`paused` + `pause_verified`）时可设置/替换 `battle-plan.v1` 计划；推进中返回 `CONTROL_BUSY`，其他非暂停状态返回 `BATTLE_NOT_PAUSED`。设置计划**不会**启动推进；`{"plan": null}` 或 `{"cancel": true}`（CLI `battle clear-plan`）显式取消计划。响应含 `plan_version`、`plan_hash` 与预检结果 `precheck`（每条规则 `supported/reasons`）；`command_id` 可选用于幂等。schema 无效或引用不存在规则返回 `PLAN_REJECTED`，当前能力/标定不支持返回 `CAPABILITY_UNAVAILABLE`，预检失败不改变计划版本。
- M4 规则求值：在显式 `advance` 窗口内按“最新截图 → 识别 → 决策”循环求值，一次最多一个动作在途。M4-5 另提供**显式连续自动模式**（见下），默认关闭；未显式启动时不存在任何自动推进。
  - 条件白名单：`dp_gte`、`kills_gte`、`elapsed_ms_gte`、`action_completed`（只能引用同一计划内的规则 id），可用 `all`/`any`/`not` 组合；三值逻辑，未知读数不触发且 `not(unknown)` 仍为未知。`wave_gte`、`unit_*` 条件与 `skill`/`retreat`/`set_speed` 动作在预检返回 `CAPABILITY_UNAVAILABLE` 并逐条给出原因。
  - 动作白名单：`deploy`，参数必须与 `battle.deploy_profile`（当前 1-7 的“红/`[6,5]`/right”）一致；像素坐标仍只在守护进程内部，预检/计划/响应都不返回像素。
  - 时间基准：`deadline_ms`、`cooldown_ms`、`max_fires`、`once`、`required` 均基于“计划生效后累计未暂停运行活动时间 `active_ms`”（暂停时间不计入；是低精度运行时活动时钟，不是游戏内时间）。`max_fires` 默认 1，`once=true` 等价于 `max_fires=1`；触发时计数，验证成功后进入冷却/耗尽，耗尽规则不会因费用回落再升高而重复触发。`required` 规则在 `deadline_ms` 到期仍未触发时，先停止后续规则并请求/确认暂停，再返回 `TRIGGER_TIMEOUT` 进入 `needs_attention`；可选规则到期只记录 `not_triggered`。动作任何一步验证失败（方向界面未确认、落地后费用未变化、执行前费用复核不足等）都会先暂停确认再返回 `ACTION_NOT_VERIFIED`，计划 halted，不重试已发出的拖拽。
  - 每次 `advance` 报告含 `advance.plan`（`active_ms` 与各规则 `status/fires/trigger_count/unknown_count/expire_count/false_count/blocked_count` 等），事件中记录 `plan_set/plan_rejected/plan_cleared/plan_rule_fired/plan_rule_completed/plan_rule_timeout/plan_action_failed/plan_rules_summary`。
- `battle pause`（幂等，推进中可提前暂停）、`battle ack`（`needs_attention`/`pause_unconfirmed` 下在画面确认暂停后恢复）、`battle end`（记录最终暂停事实后释放租约）、`battle events`。
- **M4-5 连续自动模式**（默认关闭，单独策略开关）：
  - 需同时配置 `policy.allow_battle_manual=true` 与 `policy.allow_battle_auto=true`；任一关闭时 `POST /v1/battles/{id}/auto/start` 返回 `POLICY_DENIED`。启动还要求会话已确认暂停（`paused` + `pause_verified`）且存在可执行工作：计划有 open 规则或有排队动作（否则 `PRECONDITION_FAILED`）；会话处于自动运行/推进/异常状态时拒绝。CLI：`battle auto start --command-id ID` / `battle auto stop`；MCP：`maa_battle_auto`。
  - 启动被接受后**立即返回** `auto_started=true, auto_id, state=auto_running`，BattleManager 在 actor 内循环运行离散窗口：每窗口恢复→求值/执行→暂停并用新帧确认（正常窗口结束回到 `auto_running`），再在已确认暂停上开始下一窗口。阈值：`battle.auto_window_ms`（默认 12000，1000..60000）、`battle.auto_max_actions_per_window`（默认 1，1..8；达到后窗口提前结束并确认暂停）、`battle.auto_max_windows`（默认 20，1..200；到达后停止并保持 paused）。条件/动作白名单与 M4 相同，`active_ms` 仍只累计未暂停活动时间。
  - **中断与失败**：窗口运行中收到 `pause`、`auto/stop`、`SetPlan`（含取消）、人工 `Action`，或任何动作失败/required 超时，都会先停止后续动作并请求、确认暂停再报告：pause/auto stop 请求方得到 paused 会话；计划修改/人工动作请求方得到 `CONTROL_BUSY`（retryable，details 含 `auto_stopped_reason`、`state=paused`），必须在暂停后显式重试；失败进入 `needs_attention`（`ACTION_NOT_VERIFIED`/`TRIGGER_TIMEOUT`）。**不提供隐式恢复**：`acknowledge` 只支持 `resume_auto=false`，不会重启 auto，失败后不会自动重试；再次运行必须用新的 command_id 显式 `auto/start`。每次启动/窗口/停止记录 `auto_started/auto_window_started/auto_window_finished/auto_stopped` 事件，会话视图 `auto` 字段给出 running/windows/actions/stop_reason/last_window。
- 会话初始/修改型命令都受状态机约束，`command_id` 幂等（重复 advance 返回原报告，不重复推进/点击）；普通任务与战斗会话共享真正的 `DeviceLease`，互斥使用设备。
- **M5 周期快照与时间线**：`battle.sampling_ms` 默认 0（关闭）；开启后在 `advance` 窗口内按周期采样，`sampling_margin_ms` 是预算安全边际：只有剩余预算 > 上次采样成本 + 边际时才开始采样，否则跳过并记录 `sampling_gap` 事件（不延长预算、不延迟暂停）；计划求值帧若恰逢周期则合并为 `periodic`，不重复截图。动作/暂停/失败仍保存对应 kind 的高质量（完整帧+OCR）快照。`battle snapshots [--after-seq] [--limit] [--kind] [--expand]`（HTTP `GET /v1/battles/{id}/snapshots?...`）按时间线取回：默认只返回摘要和 `frame_artifact` 引用，`expand=true` 才返回完整快照；周期快照按 `max_periodic_snapshots`（默认 200）只裁剪最旧的 periodic 行，非周期快照保留。真机标定值（1-7、真实 OCR、守护进程同跑）：2 秒周期可用，完整快照成本约 1–2 秒/帧（见 [p2-m5-m6-record.md](docs/p2-m5-m6-record.md)）。
  - 干员/敌人深度字段（位置、血条、技能、再部署、敌人跟踪）经 M5-3/M5-4 spike 结论：当前 1280×720 文本 OCR 没有可用文本锚点，需新 CV 组件（如 MaaFramework 自定义识别器/模板匹配）并有精度证据后才能进入快照或规则；现在一律保持 `unresolved`，相关条件仍在计划预检被拒绝。
- **M6 上线收口**：
  - 部署标定是版本化的 `battle.deploy_profile`：必须显式提供 `profile_id`、`profile_version`、`calibration`、`formation`、`card_count`、`card_index`，并与支持矩阵（1280×720、`battle-calibration.v1-1280x720`、1-7、第二编队、12 卡、红为卡序 0、`[6,5]`/right、min_dp=7、固定像素）逐项匹配；缺失/不匹配在 attach 前与每次动作/计划预检返回 `CALIBRATION_INVALID`。关卡/编队/卡序是操作者声明的前提（战斗 UI 无可靠文本可读），按支持矩阵核对，不藏在默认值里。
  - 观测：会话 `stats` 记录 `ocr_samples/ocr_unknown_samples/ocr_unknown_rate/unknown_by_field/periodic_snapshots/sampling_gaps/action_failures/advances/advance_wall_ms_total/pause_confirm_ms_total/last_sample_cost_ms/last_sampling_gap`；`advance` 报告增加 `sampling_ms/pause_confirm_ms/observability`。所有战斗错误响应统一在 `details` 带 `battle_id`、`state`、`command_id`（如有）与最后快照/帧引用，并附 screenshot 证据（如有）。
  - MCP：`maa-mcp` 新增薄工具 `maa_battle_status`（list/status/snapshot/events/snapshots）、`maa_battle_attach`、`maa_battle_advance`、`maa_battle_deploy`、`maa_battle_plan`、`maa_battle_auto`、`maa_battle_pause`、`maa_battle_ack`、`maa_battle_end`，全部只转发同一 HTTP 控制面；不接受像素坐标/原始点击/滑动。连续自动模式需显式 `maa_battle_auto{action:start}` 且服务端策略开关开启，默认关闭、无隐式恢复。
  - 故障/并发：推进中杀死守护进程后重启，会话标记 `interrupted`（不会自动恢复或补发动作）、租约随进程释放；推进中并发请求由 BattleManager 串行处理（提前 pause 生效并等新帧确认，其余返回 `CONTROL_BUSY`/`BATTLE_NOT_PAUSED`）；`pause_unconfirmed` 下只允许查询/ack/end，end 会可见地报告最终暂停未确认并释放租约。
- 配置示例（`config/agentd.json`）：

```json
{
  "policy": { "allow_battle_manual": true, "allow_battle_auto": false, "max_advance_ms": 15000 },
  "battle": {
    "min_pause_confidence": 0.8,
    "pause_timeout_ms": 6000,
    "input_method": "auto",
    "action_timeout_ms": 8000,
    "sampling_ms": 2000,
    "sampling_margin_ms": 300,
    "max_periodic_snapshots": 200,
    "auto_window_ms": 12000,
    "auto_max_actions_per_window": 1,
    "auto_max_windows": 20,
    "deploy_profile": {
      "profile_id": "1-7-second-formation-red-first-card-v1",
      "profile_version": 1,
      "calibration": "battle-calibration.v1-1280x720",
      "stage": "1-7", "operator": "红", "tile": [6, 5], "direction": "right",
      "formation": "第二编队", "card_count": 12, "card_index": 0,
      "card_px": [65, 650], "tile_px": [850, 500], "direction_px": [990, 500],
      "tap_confirm": false, "min_dp": 7
    }
  }
}
```

标定是固定 1280×720、固定编队/卡片布局的**首版范围**（12 张卡片时红在首位 [65,650]），不是通用选人。底层截图/点击/滑动只在 core-host 与 agentd 内部使用，不向 AI 暴露像素坐标；M0–M3 战斗观察与推进实现记录见 [docs/p2-spike.md](docs/p2-spike.md)，M4 规则计划实现与 1-7 实机验证见 [docs/p2-m4-record.md](docs/p2-m4-record.md)，M4-5 连续自动模式实现与真机验证见 [docs/p2-m4-5-record.md](docs/p2-m4-5-record.md)，M5/M6 实现与验证记录见 [docs/p2-m5-m6-record.md](docs/p2-m5-m6-record.md)。

M4-5 连续自动模式已实现但仍默认关闭：需要 `policy.allow_battle_manual=true` 与单独的 `policy.allow_battle_auto=true`，并在已确认暂停的会话上显式 `auto/start`；不提供隐式恢复。其余 M4/M5/M6 能力按 [P2 手动战斗实现规划](docs/p2-manual-battle-plan.md) 落地，手动模式仍默认关闭（`policy.allow_battle_manual=false`），启用/停用见规划文档与上文配置。

| 场景 | 结果 |
| --- | --- |
| 所有目标均被回调或事实验证 | `succeeded` |
| 部分完成、部分失败或跳过，且没有资源不确定性 | `partial` |
| 任务正常结束但没有任何完成证据 | `partial` + `TASK_INCOMPLETE` |
| 守护进程重启时仍为 `running` 的只读任务 | `interrupted` |
| 守护进程重启时仍为 `running` 的资源性任务 | `needs_review`（不自动续跑） |
| 执行中超时、core-host 崩溃或取消超时强杀 | `needs_review`（用户主动取消为 `cancelled`） |

## 安全模型与关键配置

`config/agentd.json` 中的 `policy` 默认值：

- `max_medicine=0`、`max_originite=0`、`max_recruit_times=4`、`max_fight_runs=100`
- `allow_fight=true`、`allow_daily=true`、`allow_copilot=true`
- `allow_raw_actions=false`、`allow_device_shutdown=false`

超过上限的请求在入队前返回 `POLICY_DENIED`。本项目不提供原始点击、任意脚本或按坐标点击；MCP 也不暴露 `maa_act`。

其他机制：

- **单写者**：所有工作流（包括只读的 `observe` 与 `roster`）由同一个 worker 串行执行并占用设备租约；离线查询与状态接口不进入设备队列。
- **幂等**：`idempotency_key` 与参数指纹共同约束；同键同参返回原任务，同键不同参返回 `IDEMPOTENCY_CONFLICT`。
- **事实失效**：每次观察或战斗后相关事实失效，由新帧重新写入；不沿用旧读数。
- **账号守卫**：可选配置 `expected_account_uid`。配置后，写操作前会核对主界面 UID；不一致或读不到时返回 `LOGIN_REQUIRED` 并停止后续写操作。`account_name` 默认不设置，不会主动切换账号。
- **后端回退**：`--gpu auto` 先尝试 WebGPU，初始化失败时回退 CPU；失败的请求后端会被记录，后续任务跳过，直到 `daemon reset-backends`。
- **证据保留**：`artifact_retention_days` 默认 14 天，设为 0 可关闭清理；`failed`、`needs_review`、`partial`、`running`、`queued` 任务的证据不会被清理。

### 设备配置（MuMu）

`config/agentd.json` 的 `device` 段包含 `adb_path`、`address`、`config`、`touch_mode`、`adb_lite_enabled`、`kill_adb_on_exit` 以及 `mumu` 提供者设置：

```json
"mumu": {
  "manager_dir": "C:/path/to/MuMuPlayer/nx_main",
  "manager_exe": "MuMuManager.exe",
  "instance": 0,
  "manage_instance": false,
  "start_timeout_secs": 240
}
```

`manage_instance` 默认关闭。开启后，设备连接失败时提供者会尝试启动客户端/实例并重试一次；`maa-agent device stop` 只停止自己启动且实例号一致的实例，非本控制面启动的实例返回 `POLICY_DENIED`。设备提供者目前仅支持 MuMu，不会识别登录或更新弹窗。

## HTTP API

`maa-agentd --home DIR` 只监听本机地址（默认 `127.0.0.1:17890`）。除 `/v1/health` 外，所有请求都需要 `Authorization: Bearer <token>` 或 `X-MAA-Token`。令牌位于 `MAA_HOME/config/auth.json`，作用域为 `read` ⊂ `execute` ⊂ `admin`。

| 方法与路径 | 作用域 | 说明 |
| --- | --- | --- |
| `GET /v1/health` | 无 | 存活探测 |
| `GET /v1/status` | read | 守护进程 / Core / 设备 / 队列 / 策略 / 知识状态 |
| `GET /v1/capabilities` | read | 工作流注册表、参数 Schema、能力与 MCP 工具 |
| `POST /v1/jobs` | execute | `{workflow, params, idempotency_key?}` → JobView |
| `POST /v1/observe` | execute | 提交观察任务 |
| `GET /v1/jobs?status=&workflow=&limit=&cursor=` | read | 分页列表 |
| `GET /v1/jobs/{id}` / `/events` | read | 任务详情 / 事件 |
| `POST /v1/jobs/{id}/cancel` | execute | 请求取消任务 |
| `GET /v1/info?kind=&query=&detail=` | read | 离线知识查询 |
| `GET /v1/knowledge/status` | read | 知识索引状态 |
| `GET /v1/facts` | read | 最近一次观察写入的事实 |
| `GET /v1/roster` | read | 缓存的干员列表（支持筛选与分页） |
| `POST /v1/roster/refresh` | execute | 提交 OperBox 扫描任务 |
| `GET /v1/artifacts/{id}` | read | 证据工件原始字节（PNG / JSON） |
| `GET /v1/device` | read | 设备提供者状态 |
| `POST /v1/device/start` / `/stop` | admin | 启动 / 停止由本控制面接管的设备 |
| `POST /v1/backends/reset` | admin | 清除失败后端记录并重置 core-host 后端选择 |
| `POST /v1/shutdown` | admin | 关闭守护进程 |
| `POST /v1/battles` | execute | 接管当前战斗（运行中先暂停并确认） |
| `GET /v1/battles` / `GET /v1/battles/{id}` / `/{id}/events?after_seq=` | read | 会话列表 / 状态 / 事件 |
| `POST /v1/battles/{id}/snapshot` | execute | 取得新鲜快照（`{"fresh":false}` 只读缓存） |
| `POST /v1/battles/{id}/advance` | execute | `{budget_ms, command_id}`，自动暂停后返回报告 |
| `POST /v1/battles/{id}/pause` | execute | 幂等暂停；推进中可提前暂停 |
| `POST /v1/battles/{id}/actions` | execute | 语义动作（首版 deploy）；暂停中排队并返回 `ADVANCE_REQUIRED` |
| `POST /v1/battles/{id}/acknowledge` / `/end` | execute | 确认并恢复 / 结束并释放租约 |

响应统一为 `{ok, data, error?, meta:{api_version, request_id}}`。错误体包含 `{code, message, retryable, hint?, evidence?, next_actions?, details?}`。常见错误码：`ADB_UNAVAILABLE`、`GAME_NOT_READY`、`OCR_UNCERTAIN`、`STAGE_UNAVAILABLE`、`INSUFFICIENT_SANITY`、`ROSTER_MISSING`、`COPILOT_REQUIREMENTS_UNMET`、`ASSET_VERSION_MISMATCH`、`JOB_BUSY`、`TASK_TIMEOUT`、`POLICY_DENIED`、`JOB_INTERRUPTED`、`CAPABILITY_UNAVAILABLE`、`IDEMPOTENCY_CONFLICT`、`TASK_INCOMPLETE`、`CORE_CRASHED`、`LOGIN_REQUIRED`；战斗相关：`BATTLE_SESSION_ACTIVE`、`BATTLE_NOT_PAUSED`、`PAUSE_UNAVAILABLE`、`PAUSE_UNCONFIRMED`、`ADVANCE_REQUIRED`、`ADVANCE_TOO_LONG`、`CONTROL_BUSY`、`OBSERVATION_LOST`、`ACTION_NOT_VERIFIED`、`TRIGGER_TIMEOUT`、`BATTLE_ALREADY_ENDED`、`PRECONDITION_FAILED`。

## MCP（`maa-mcp`）

`maa-mcp` 通过 stdio 使用按行 JSON-RPC，与 MCP 规范兼容。客户端配置示例：

```json
{
  "mcpServers": {
    "maa": {
      "command": "C:/path/to/maa-mcp.exe",
      "args": ["--home", "C:/path/to/maa-home"]
    }
  }
}
```

已注册工具：`maa_status`、`maa_capabilities`、`maa_observe`、`maa_info`、`maa_roster`、`maa_job`、`maa_run_daily`、`maa_run_fight`、`maa_run_recruit`、`maa_run_copilot`、`maa_run_roster`。`maa_run_*` 默认只提交并返回 `job_id`，可传 `wait_secs`；随后用 `maa_job` 的 `wait` / `get` 获取结果。MCP 只是 HTTP 控制面的薄适配，工具成功时 `content[0].text` 是与 CLI 一致的 JSON 信封，失败时 `isError=true`。

## 离线知识查询

`info stage|map|operator|item` 只读取 `MAA_HOME/data/resource`，不启动游戏、不访问外网；结果带 `id`、`client`、`resource_revision`、`as_of` 与 `sources`。

- `stage`：支持关卡代码解析，返回 `ap_cost`、掉落与地图摘要。开放状态由 Core 运行时判定。
- `map`：默认返回尺寸、可部署格数、起点/终点与格子类型计数；`--detail tiles` 返回网格，`--detail full` 追加原始数据。
- `operator`：合并 `battle_data.json` 与 `recruitment.json`，返回名称、职业、稀有度、标签、攻击范围等；不包含账号持有与练度。
- `item`：按 ID 或名称查询；有歧义时返回候选列表。
- `guide`：读取已导入的 Wiki 离线快照；未导入时返回 `UNSUPPORTED`。

导入 Wiki 快照：`maa-agent knowledge import-wiki <file>`，支持单页对象、页面数组或 `{pages:[...]}`。`guide` 查询返回的 `trust` 为 `untrusted_data`，查询过程不访问网络。

`setup` 会把 Core、资源与知识指纹写入 `lock.json`；查询或启动时若实际资源与清单不一致，返回 `ASSET_VERSION_MISMATCH`。

## 测试

```powershell
# 离线单元测试与集成测试（不需要模拟器或游戏账号）
cargo test --workspace
```

测试使用 `mock-core-host` 与临时的 `MAA_HOME`，覆盖任务队列、幂等、策略拒绝、取消、崩溃恢复、后端回退、Copilot 来源白名单、账号守卫、证据保留等。部分集成测试需要 Windows OCR（`zh-Hans-CN`）与 PowerShell；当前不支持在非 Windows 环境运行这些测试。

### 接入真实设备时

- 先运行 `status`、`doctor` 与 `observe`，确认设备、Core、OCR 与账号均正常。
- 使用专门的测试账号与低风险关卡；固定账号的部署建议配置 `expected_account_uid`。
- 确认没有其他 MAA 客户端、脚本或自动化工具正在操作同一模拟器。
- 所有状态写入独立的 `MAA_HOME`，不要与生产环境或其他工具共用同一目录。
- 首次验证建议顺序：`observe` → `roster`（可选）→ `run fight 1-7 --runs 1`（或 `run daily --steps award`）→ `job get` 核对回调证据。

## 项目结构

```text
crates/agent-protocol    信封 / 错误码 / 任务与事实类型、配置结构、最小 HTTP 客户端
crates/agent-domain      工作流注册表、参数 Schema、策略校验、幂等指纹、Copilot 校验（纯逻辑）
crates/agent-knowledge   MAA 资源离线索引与查询（stage / map / operator / item）
crates/core-adapter      CoreExecutor trait、JSON-lines 协议类型、进程执行器
crates/core-host         maa-core-host：唯一加载 MaaCore 的进程（C ABI、回调转事件、截图）
crates/agentd            守护进程：SQLite、worker、工作流、Windows OCR、HTTP API
crates/agent-cli         maa-agent：setup / doctor / status / info / run / job / artifact / daemon 等
crates/agent-mcp         maa-mcp：stdio MCP 工具适配
crates/battle-runtime    手动战斗状态机、battle-plan.v1 校验与命令门控
crates/battle-vision     1280×720 战斗画面文本/关键词识别与夹具（当前 1-7 标定）
crates/test-core-host    离线集成测试用的协议级替身与 fake MuMuManager
scripts/ocr.ps1          主界面 Windows OCR 助手（内嵌到 agentd，并在 setup 时写出）
scripts/ocr_server.ps1   战斗用常驻 OCR 助手（按行 JSON 协议）
```

依赖方向：CLI / MCP → 本地 HTTP 控制面（agentd）→ `CoreExecutor` → core-host → MaaCore。控制面与工作流不依赖 `maa-cli` 的 crate 或 `maa-core` 包装类型。

P2 手动战斗的当前状态、遗留项（需 CV 的干员/敌人字段）与验收见 [P2 手动战斗实现规划](docs/p2-manual-battle-plan.md)。

## 已知限制

- **平台**：当前仅面向 Windows + MuMu；界面读取依赖 Windows OCR 与受支持的 1280×720 布局。没有多设备/多账号支持。
- **观察范围**：仅读取屏幕类型、主界面理智与 UID；未实现仓库（Depot）等其他读取器。
- **真机验收范围**：仓库内的离线 mock 集成测试覆盖较完整，但 `daily` 全步骤、`recruit`、非 dry-run 的 `copilot`、真实超时/崩溃恢复、设备提供者的实际启停，以及 WebGPU / DirectML 后端尚未在真实设备上完整验收。请从只读操作和低风险任务开始。
- **MaaCore 行为**：`StartUp` 在某些活动页面可能卡住并最终失败；部分版本中即使回调成功也可能停留在非目标账号。固定账号部署应配置 `expected_account_uid`。教程关不适合自动作战。
- **未实现**：对外原始点击与任意脚本、审批令牌工作流、更新/回滚工作流、日志保留期清理、敏感字段遮罩、跨版本 Core 契约测试矩阵、性能基准。
- **P2 手动战斗**：已完成 M0–M6（1-7 固定标定、单个部署动作、显式 advance 窗口内规则计划、M4-5 显式连续自动模式（默认关闭、单独策略开关）、周期快照/时间线、MCP 薄工具与标定校验）；干员/敌人位置、血量、技能与再部署字段因缺 CV 能力保持 unresolved；任务清单与验收见 [P2 手动战斗实现规划](docs/p2-manual-battle-plan.md)。
- `setup --preset` 目前只记录取值，不改变工作流集合；`--portable` 只影响 `MAA_HOME` 的选择。
- `status` 中的实际 OCR 后端信息来自 Core 日志观察；Core 懒加载 OCR 时可能出现 `verified=false`，此时不应视为已验证。
- Wiki 快照不内置数据，需要自行导入；远程 Copilot 作业依赖 `curl.exe` 与网络。

## 许可

AGPL-3.0-only
