# maa-agent — MAA 面向 AI 的操作层

本仓库是按 [MAA-AI友好化设计方案](MAA-AI友好化设计方案.md) 实现的独立工程：`maa-agent`（CLI）、`maa-agentd`（控制面守护进程）、`maa-mcp`（stdio MCP 适配器）与 `maa-core-host`（唯一加载 MaaCore 的执行适配进程）。原设计方案、`maa-cli` 源码、`maa_auto/` 脚本与原始 MAA 资源均**未修改**；本工程只读取它们，或在部署时复制到独立的 `MAA_HOME`。

> 设计文档只是需求来源，本 README 描述的是**当前真实实现**。实现范围、与方案的差距见下文“状态与已知差距”。

## 快速开始

前置条件（第一版目标平台为 Windows + MuMu）：

- Rust 稳定版工具链（edition 2021；本机验证通过 1.100.1）与 MSVC Build Tools（`rusqlite` 的 bundled SQLite 需要 C 编译器）
- Windows PowerShell 5.1 与可用的 `zh-Hans-CN` OCR 语言包（`observe` 的 Windows.Media.Ocr 读取器）
- 一份完整的 MAA 数据目录：包含 `lib/`（`MaaCore.dll`、`onnxruntime_maa.dll`、`opencv_world4_maa.dll`、`webgpu_dawn_maa.dll` 等）与 `resource/`（`stages.json`、`tasks/`、`Arknights-Tile-Pos/` 等）。例如旧 `maa_auto/data` 目录。
- 如需真实设备任务：模拟器已运行、ADB 可用、游戏中已登录正确账号（测试请遵循“测试约束”一节）

```powershell
# 1) 构建（产物在 target/release）
cargo build --release

# 2) 部署到独立 MAA_HOME（首次复制 Core/资源，写入固定版本清单、配置和令牌，并启动守护进程）
.\target\release\maa-agent.exe --home E:\maa-home setup `
    --source D:\path\to\maa_auto\data `
    --gpu auto --port 17890

# 3) 查看状态 / 自检 / 离线知识（都不触发模拟器）
.\target\release\maa-agent.exe --home E:\maa-home status
.\target\release\maa-agent.exe --home E:\maa-home doctor
.\target\release\maa-agent.exe --home E:\maa-home info map AP-5 --detail summary
.\target\release\maa-agent.exe --home E:\maa-home info stage AP-5
.\target\release\maa-agent.exe --home E:\maa-home info operator 桃金娘
.\target\release\maa-agent.exe --home E:\maa-home info item 30012
```

`--source` 也可以省略并设置环境变量 `MAA_DIST_DIR`；如果 `MAA_HOME` 已经安装过，`setup` 可直接重跑（幂等：跳过大小相同的文件，保留已有配置与令牌，重建 `lock.json` 并启动守护进程）。`--home` 可省略：默认 `%LOCALAPPDATA%\maa-agent`（或 `MAA_HOME`）；`--portable` 在当前目录使用 `.maa-home`。

部署后的 `MAA_HOME` 布局：

```text
MAA_HOME/
  lock.json                 Core/资源/知识指纹与适配器版本（固定版本）
  config/agentd.json        守护进程配置（设备、OCR、策略、超时、后端模式）
  config/auth.json          本机高熵令牌：admin / execute / read
  config/ocr.ps1            Windows OCR 助手（内嵌，缺失时自动写出）
  data/core/lib/            MaaCore 及其依赖（从 --source 复制）
  data/resource/            MaaResource 快照（含 tasks、Arknights-Tile-Pos）
  state/maa.db              SQLite：jobs / job_events / facts / artifacts / roster / kv
  state/core/debug/asst.log core-host 的 MaaCore 日志
  state/agentd.log          守护进程日志
  artifacts/<job_id>/       截图与结构化证据（artifact://a_…）
```

开发时不安装也可直接运行构建产物（`target/debug/maa-agent.exe`），`maa-agent` 会在同目录寻找 `maa-agentd.exe`、`maa-core-host.exe`；也可用 `MAA_AGENTD_EXE`、`MAA_CORE_HOST_EXE` 指定。

## 命令行

stdout 永远是一个 JSON 信封（默认紧凑，`--pretty` 缩进）；日志/警告走 stderr；`--json` 仅为兼容保留。成功退出码 0，CLI 级错误退出码 1（作业本身 `failed/partial` 仍是一次成功的 API 调用）。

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
  artifact get ID [--out FILE]        # 省略 --out 时显式返回 base64
  knowledge import-wiki FILE          # 导入可选 PRTS Wiki 离线快照（不访问网络）
  device status|start|stop            # MuMu 提供者：显式启动，只关闭自己启动的实例
  daemon start|stop|status|reset-backends
  validate-plan FILE                  # 离线校验 PRTS+ Copilot JSON
  validate-battle-plan FILE           # 离线校验 battle-plan.v1 + 状态机自测（P2 实验）
```

常用返回：`run`/`observe` 立刻返回 `job_id`（加 `--wait N` 最多阻塞 N 秒；超时**不会**取消任务）。`job get` 返回 `status`、`progress`、`outcome`、`result`、`error`、`artifacts`。

### 示例：一次刷图（含预检与完成校验）

```powershell
$env:MAA_HOME = 'E:\maa-home'
maa-agent run fight --stage AP-5 --fallback 1-7 --runs 6 --max-medicine 0 --max-originite 0 --wait 30
maa-agent job get <job_id>
```

- 预检：解析关卡、核对策略上限（默认 `max_medicine=0`、`max_originite=0`、`max_fight_runs=100`）；观察理智（OCR）。如果不在主界面且读不到理智，会先尝试 `AsstBackToHome`，再回退到 `StartUp` 回主界面再读；仍读不到则返回 `OCR_UNCERTAIN`，**不会**基于未知理智开打。
- `runs` 省略时按 `floor(理智/单次消耗)` 计算并受策略上限约束；显式 `runs` 超出可负担次数且未允许理智药/源石时返回 `INSUFFICIENT_SANITY`（发车前拒绝）。
- 执行：MaaCore `Fight`（`stage` 可为标准关卡代码，或 `LungmenOutskirts@Annihilation` 这类资源任务键）。
- 校验：`verified_runs` 以 `FightTimes.times_finished` 为主（连战 `series>1` 时 MaaCore 只发一条聚合 `StageDrops`，不能把回调次数当战斗次数），`StageDrops` 回调次数记为 `stage_drop_reports` 并作为缺少 `FightTimes` 时的回退；`outcome.verified_runs_source` 声明采用来源。全部确认才 `succeeded`；任务正常结束但 0 次确认 → `partial`（`TASK_INCOMPLETE`），绝不显示成功。`FightTimes`、`SanityBeforeStage`、`UseMedicine`、掉落与理智前后 OCR 变化进入 `outcome` 作为证据。
- AP-5 未开放等 Core 错误（含 `StageNavigationTask` 失败与 `not open`）会归为 `STAGE_UNAVAILABLE`；只有请求里显式给了 `fallback` 才换关，并在 `outcome.fallback_used` 记录 `{from,to,reason,source}`。`core-host` 在追加任务前等待上一轮 `AsstRunning==0`；`AsstStart` 返回失败时会按 `AsstRunning` 重试（最多 3 秒），避免“作业已失败但后台任务仍在运行”的竞态。
- 教程关（如 `TR-11`）可由 `code→stageId` 约定解析（`tr_11`），`ap_cost` 未知，必须显式给 `runs`。MaaCore `Fight` 不会跳过/推进强制教学对话（实测停在 `Fight@PRTS3`），不建议用 `fight` 跑 TR 关卡；离线 `info` 查询仍可用。
- 超时或 core-host 崩溃 → `needs_review`（不会自动重试）；用户取消 → `cancelled`。

### 状态语义

`queued` / `running` / `succeeded` / `partial` / `failed` / `cancelled` / `interrupted` / `needs_review`。

| 场景 | 结果 |
| --- | --- |
| 所有目标被回调/事实验证 | `succeeded` |
| 部分完成、部分失败/跳过，且无资源不确定性 | `partial` |
| 任务正常结束但没有任何完成证据（如 Fight 无 StageDrops） | `partial` + `TASK_INCOMPLETE` |
| 守护进程重启时仍为 `running` 的只读任务（observe/roster） | `interrupted` |
| 守护进程重启时仍为 `running` 的资源性任务（daily/fight/recruit/copilot） | `needs_review`（不自动续跑） |
| 执行中超时 / core-host 崩溃 / 取消超时强杀 | `needs_review`（用户取消为 `cancelled`） |

## 守护进程与 HTTP 接口

`maa-agentd --home DIR` 只监听 `127.0.0.1:<port>`。每个请求需带 `Authorization: Bearer <token>`（或 `X-MAA-Token`）；令牌位于 `MAA_HOME/config/auth.json`：`read` 只读查询，`execute` 可提交/取消任务，`admin` 还可关闭守护进程（admin ⊃ execute ⊃ read）。

| 方法与路径 | 作用域 | 说明 |
| --- | --- | --- |
| `GET /v1/health` | 无 | 存活探测 |
| `GET /v1/status` | read | 守护进程/Core/设备/队列/策略/知识状态（不触碰模拟器） |
| `GET /v1/capabilities` | read | 工作流注册表（参数 JSON Schema）、能力清单、MCP 工具 |
| `POST /v1/jobs` | execute | `{workflow, params, idempotency_key?}` → JobView |
| `POST /v1/observe` | execute | `{fresh?, include_image?}` → observe JobView |
| `GET /v1/jobs?status=&workflow=&limit=&cursor=` | read | 分页列表 |
| `GET /v1/jobs/{id}` | read | JobView |
| `GET /v1/jobs/{id}/events` | read | 逐步骤/里程碑/预检/错误事件 |
| `POST /v1/jobs/{id}/cancel` | execute | 设置取消意图；排队任务立即取消 |
| `GET /v1/info?kind=&query=&detail=` | read | 离线知识查询 |
| `GET /v1/facts` | read | 最近一次观察写入的事实 |
| `GET /v1/roster?rarity=&elite=&min_level=&name=&limit=&cursor=` | read | 缓存的干员列表（离线筛选） |
| `POST /v1/roster/refresh` | execute | 提交 OperBox 扫描任务 |
| `GET /v1/artifacts/{id}` | read | Artifact 原始字节（PNG/JSON） |
| `POST /v1/shutdown` | admin | 关闭守护进程 |

响应统一为 `{ok, data, error?, meta:{api_version, request_id}}`。错误体：`{code, message, retryable, hint?, evidence?, next_actions?, details?}`。错误码按“下一步动作”设计，包括 `ADB_UNAVAILABLE`、`GAME_NOT_READY`、`OCR_UNCERTAIN`、`STAGE_UNAVAILABLE`、`INSUFFICIENT_SANITY`、`NO_PROXY_RECORD`、`ASSET_VERSION_MISMATCH`、`JOB_BUSY`、`TASK_TIMEOUT`、`POLICY_DENIED`、`JOB_INTERRUPTED`、`CAPABILITY_UNAVAILABLE`、`IDEMPOTENCY_CONFLICT`、`TASK_INCOMPLETE`、`CORE_CRASHED` 等。

## MCP（`maa-mcp`）

stdio、按行 JSON-RPC（MCP 规范）。示例客户端配置：

```json
{
  "mcpServers": {
    "maa": {
      "command": "E:/path/to/maa-mcp.exe",
      "args": ["--home", "E:/maa-home"]
    }
  }
}
```

工具：`maa_status`、`maa_capabilities`、`maa_observe`、`maa_info`、`maa_roster`、`maa_job`、`maa_run_daily`、`maa_run_fight`、`maa_run_recruit`、`maa_run_copilot`、`maa_run_roster`。每个工具声明 `inputSchema`；`maa_run_*` 默认只提交并立即返回 `job_id`（`wait_secs` 可选，默认 0），用 `maa_job wait/get` 取结果。原始点击（`maa_act`）默认不注册。MCP 只是同一控制面 HTTP API 的薄适配，没有第二套实现；工具成功时 `content[0].text` 是与 CLI 一致的 `{ok:true,data,meta}` JSON 信封，失败时 `isError=true` 且 text 为 `{ok:false,error}`。

## 工作流与校验口径

| 工作流 | 类型 | 步骤 | 成功条件 / 说明 |
| --- | --- | --- | --- |
| `observe` | UI 读取（只读） | 取一帧 → 同帧 OCR → 写事实 | 拿到帧并完成读取；读不到的字段进入 `unresolved`（如 `sanity: screen_not_main / ocr_low_confidence`）。新帧会替换旧事实，不会用旧值补空缺 |
| `daily` | 写/消耗 | `startup`→`recruit`→`infrast`→`mall`→`award`（可用 `steps` 取子集） | 每步独立超时与状态（`steps[].status`）；全部请求步骤 `TaskChainCompleted` 才 `succeeded`；某步 `TaskChainError` → `partial/failed` 并跳过后续；超时/崩溃 → `needs_review` |
| `fight` | 写/消耗理智 | 预检 → Fight → 校验 | 见上文；`outcome` 含 `requested_runs/verified_runs/sanity_before/sanity_after/drops/medicine_used/fallback_used/fight_times` 等 |
| `recruit` | 写 | Recruit | `TaskChainCompleted` 且无错误；`outcome.recruit_results` 汇总 `RecruitResult` 回调；超时/崩溃 → `needs_review` |
| `roster` | UI 读取（只读） | OperBox 任务 | 收到含 `own_opers` 的结构化回调并落库；结果 `{observed_at,count,source}`；完整数据 `GET /v1/roster` |
| `copilot` | 写/消耗理智 | 校验 JSON → 按 roster 预检 → 执行 | `plan` 可以是本地 JSON 路径、PRTS+ 作业 ID（数字、`prts://<id>`、`maa://<id>`，经 `https://prts.maa.plus/copilot/get/<id>` 获取）或 `https://prts.plus` / `https://prts.maa.plus`（含子域）的链接。远程获取用 `curl.exe`（25s 超时、≤2MB、仅 https、不跟随重定向），缓存到 `knowledge/copilot/`（`refresh_plan=true` 强制刷新）；其他主机、http、以及作业正文里的任何 URL/指令都不会被访问或执行。`dry_run=true` 永远不连接设备也不进战斗；`ready=false` 时给出 `gaps`/`warnings`（缺失干员、精英化、等级、技能、关卡未知；组/助战/模组只作需人工确认的警告）。执行前没有 roster → `ROSTER_MISSING`；有任何 gap → `COPILOT_REQUIREMENTS_UNMET`，不进入战斗。`result.trust` 恒为 `untrusted_data` |

### 策略与默认安全取舍

- `config/agentd.json` 的 `policy`：`max_medicine=0`、`max_originite=0`、`max_recruit_times=4`、`max_fight_runs=100`、`allow_fight/allow_daily/allow_copilot=true`、`allow_raw_actions=false`、`allow_device_shutdown=false`。超过上限的请求在入队前返回 `POLICY_DENIED`。
- 未实现原始点击/任意脚本/地址点击；MCP 不暴露 `maa_act`。
- 单写者：所有工作流（含 `observe`/`roster` 这类 UI 读取）由同一个 worker 串行执行并占用设备租约；静态知识、缓存 roster、status 不进入设备队列。
- 幂等：`idempotency_key` 唯一索引 + 参数指纹；同键同参数返回原任务，同键不同参数返回 `IDEMPOTENCY_CONFLICT` 并给出已有任务 ID。
- 每次观察/战斗后相关事实失效（`facts` 清空后按新帧写入）；观察/作业产物带 `frame_id` 与 Artifact 引用。
- 后端：`--gpu auto` 先尝试 `webgpu:0`，初始化失败回退 CPU，并记录在 `status.core.backend_fallback`；`status.core.ocr_desired/ocr_observed/ocr_verified` 对照 MaaCore 日志判断实际后端（初始化时可能尚未出现 OCR 日志，因此 `verified=false` 时不要当成已验证）。WebGPU 在目标 Intel 核显机器上仍未做最终验收（与设计文档一致）。

### `observe` 当前读取范围

读取器只做**只读**截图 + Windows OCR：屏幕类型（`main/settings/mail/unknown`，由关键词投票）与主界面右侧“终端”卡片内的理智（1280×720 固定裁切 `(660,120,280,220)` 放大 4 倍；解析 `cur/max` 或大号数字 + `理智 / max`）。`method=windows_ocr`；`confidence` 来自解析方式（0.92 同时读出 `cur/max`，0.82 分开读出），不是模型置信度校准值。没有导航、没有点击；主界面判断依据 ≥3 个菜单关键词或“终端+理智”，OCR 乱码时可能返回 `unknown` 并把理智列为 `unresolved`——这是设计要求的未知优先，而不是猜测。

真实环境适配：Windows OCR 会把“+”图标粘到大号理智数字前（实测读到 `0455`），读取器允许 1–4 位数字并按数值解析；当前理智可以合法地超过显示上限（实测 133 账号为 455/163，属新手/溢出场景），此时仍记录读数但把置信度乘 0.95（0.82→0.779）。`fight` 预检要求理智事实置信度不低于 `config.ocr.min_confidence`（默认 0.75），否则返回 `OCR_UNCERTAIN` 且不使用理智药/源石、不开始战斗。

屏幕分类的鲁棒性：真实主界面帧上整帧 Windows OCR 可能只返回一行乱码（实测 13:01 的 133 账号帧）。读取器因此改用三路证据：整帧 OCR 关键词、对右侧菜单/卡片区域 `(640,80,640,560)` 放大 2 倍后的 OCR 关键词、以及“理智 / max”裁剪读数本身（能解析出合法的当前/上限即强证据为主界面）。有合法理智读数但几乎无关键词时 `screen.kind=main`、置信度 0.9；若仍无法识别则 `unknown` + `unresolved`。同时读取主界面 UID 裁剪并在成功时写入事实 `account_uid`（`ID: 594216210` → `594216210`）。该真实帧已作为离线回归夹具 `crates/agentd/tests/fixtures/main_133_1301.png`（`ocr_real_frame` 测试断言 `main`、`449/163`、`account_uid=594216210`、`unresolved=[]`）。

`config/ocr.ps1` 是托管文件：守护进程每次启动都会用二进制内嵌的最新脚本覆盖（修复 UTF-8 输出、多 crop 解析等问题能自动到达已有部署）；自定义的绝对路径 `ocr.script` 仅在文件缺失时写入。

## 离线知识查询

`info stage|map|operator|item` 只读取 `MAA_HOME/data/resource`（不启动游戏、不访问外网），输出带 `id`（`stage:AP-5` 等）、`client`、`resource_revision`、`as_of` 与 `sources`。

- `stage`：`AP-5`/`ap-5`/stageId 解析；返回 `ap_cost`、掉落（含物品名）、地图摘要；`open_time.known=false` 并说明 `stages.json` 不含开放时间表（开放状态由 Core 运行时判定并归为 `STAGE_UNAVAILABLE`）。如果关卡不在 `stages.json` 但存在于 `Arknights-Tile-Pos`（活动/剿灭/新手关，如 `camp_r_04`），仍可通过 Tile-Pos 解析（`known_from=Arknights-Tile-Pos`、`ap_cost=null`、无掉落表），`info map`、`fight` 与 `copilot` 预检同样适用；教程关 `TR-11` 这类代码还支持按 `code→stageId` 约定（小写、`-`→`_`，即 `tr_11`）匹配并校验文件内 `code`，`ap_cost` 未知，`fight` 必须显式给 `--runs`。
- `map`：默认摘要（尺寸、可部署格数、起点/终点、格子类型计数）；`--detail tiles` 返回 `[x,y]` 网格；`--detail full` 追加原始 `view`。静态地图不代表当前战斗局面。
- `operator`：`battle_data.json` + `recruitment.json` 合并（中/英/日/韩/繁名称、职业、稀有度、标签、攻击范围 id）。不含账号持有/练度——那只能来自 `roster`。
- `item`：`item_index.json`（ID 或名称）；模糊歧义返回候选列表而不是猜测。
- `guide`：可选 PRTS Wiki 离线快照。未导入时返回 `UNSUPPORTED` 与提示；用 `maa-agent knowledge import-wiki <file>` 导入单页 `{title,content,...}`、页面数组或 `{pages:[...]}` 到 `MAA_HOME/knowledge/wiki/pages/`（按 title+url 哈希命名，可覆盖同页）。`info guide <query>` 即时读取（无需重启守护进程），返回带 `url`/`fetched_at` 的摘录，`detail=full` 返回全文，`trust=untrusted_data`；查询不访问网络。最近 5 条匹配，未匹配返回 `NOT_FOUND`。
- 资源一致性：`setup` 把关键文件哈希与 Tile-Pos 文件数写入 `lock.json.knowledge`；启动/查询时若实际资源不一致返回 `ASSET_VERSION_MISMATCH`，不拿不匹配的索引作答。

## 架构与代码地图

```text
crates/agent-protocol   信封/错误码/Job/Fact/Workflow 类型、配置结构、最小 HTTP 客户端
crates/agent-domain     工作流注册表与参数 Schema/策略校验/指纹/PRTS+ 作业校验（纯逻辑）
crates/agent-knowledge  MaaResource 离线索引与查询（stage/map/operator/item）
crates/core-adapter     CoreExecutor trait、JSON-lines 请求/事件类型、ProcessCoreExecutor、base64
crates/core-host        maa-core-host：唯一加载 MaaCore.dll 的进程（C ABI、回调转事件、帧）
crates/agentd           守护进程：SQLite、worker、工作流实现、Windows OCR 读取器、HTTP API
crates/agent-cli        maa-agent：setup/doctor/status/info/roster/run/job/artifact/daemon
crates/agent-mcp        maa-mcp：stdio MCP 工具适配
crates/battle-runtime   P2 实验：battle-plan.v1 校验 + 暂停/推进状态机（未接设备）
crates/test-core-host   mock-core-host：离线集成测试用协议级替身（不加载 MaaCore）
scripts/ocr.ps1         Windows OCR 助手（内嵌到 agentd，并在 setup 时写入 MAA_HOME/config/ocr.ps1）
```

依赖方向：入口（CLI/MCP）→ 本地 HTTP 控制面（agentd）→ `CoreExecutor` → core-host → MaaCore；控制面与工作流不依赖 `maa-cli` 的 crate 或 `maa-core` 包装类型，不跨进程传递 MaaCore 指针。只有 `core-host` 依赖 `libloading` 并声明 C ABI 函数。

### core-host 协议（换行分隔 JSON）

主循环模式：`maa-core-host --home MAA_HOME`。请求 `{id, cmd, ...}`；响应 `{id, ok, data|error}`；事件 `{event:{seq, kind:"core_callback", at, session_id?, data:{msg_id, msg_kind, what?, message}}}`。

`probe`、`init {user_dir, resource_dirs, static_options, client_type}`、`open_session {instance_options}`、`connect {adb_path,address,config}`、`submit_tasks {tasks:[{type,params}]}`、`control {action: stop|back_to_home}`、`capture {fresh}`、`close_session`、`shutdown`。一次性探测：`maa-core-host --home MAA_HOME probe` 输出 `{ok,data|error}`（`doctor`/`setup` 使用）。

### 设备配置

`config/agentd.json` 的 `device`：`adb_path`、`address`、`config`（默认 `General`）、`touch_mode`（`minitouch`）、`adb_lite_enabled`、`deployment_with_pause`、`kill_adb_on_exit`，以及 `mumu` 提供者设置：

```json
"mumu": {
  "manager_dir": "D:\\Software\\MuMu\\MuMuPlayer\\nx_main",
  "manager_exe": "MuMuManager.exe",
  "instance": 0,
  "manage_instance": true,
  "start_timeout_secs": 240
}
```

- `manage_instance=true` 时，设备任务连接失败后 Device Supervisor 会先确保 MuMu 客户端在运行（`MuMuNxMain.exe --from-shortcut`，同目录存在时），再用 `MuMuManager control -v <instance> launch` 启动实例并等待 `is_android_started`，随后重试连接一次；本次由提供者启动的实例/客户端记录在 `kv(device:mumu_owned)`（含 `client_started`）。也可以显式 `maa-agent device start`（admin 令牌）。
- `maa-agent device stop` 只关闭 `device:mumu_owned` 记录且实例号一致的实例（`control shutdown`）；如果客户端也是本提供者启动的，再执行 `MuMuManager main close` 关闭客户端。不会像旧脚本那样杀光所有 MuMu 进程；非本控制面启动的实例一律 `POLICY_DENIED`。
- 设备提供者当前只实现 Windows + MuMu（`manage_instance` 默认 `false`，需显式开启）；不会自动识别游戏登录/更新弹窗，ADB 重连只做一次启动重试。`device status` 返回提供者路径、实例是否启动、是否 owned。
- `account_name` 若在 `setup --account-name` 或配置中给出，会传给 `StartUp`（游戏内切换/校验账号）；默认 `null`，不会动账号。
- `expected_account_uid`（可选，默认 `null`）：账号守卫。配置后 `daily` 在 `startup` 步骤后（或未包含 startup 时在第一个步骤前）、`fight` 预检读到理智后、`recruit`/`roster`/`copilot` 执行前，都会对同一帧的主界面左下角 UID 区域 `(30,415,160,28)×10` 做 OCR；UID 不一致或读不到时返回 `LOGIN_REQUIRED` 并停止后续写操作（`daily` 结果为 `partial`/`failed` + `account_guard` 步骤）。`observe` 现在也会返回 `account_uid` 事实以及 `outcome.account_uid / expected_account_uid / account_matches`。实测 MaaCore `StartUp` 曾出现“作业 succeeded 但最终登录在 182 而不是 133”的误切换（见 docs/live-verification.md 第三轮），需要固定账号的部署建议配置此守卫；真实设备上的正向/反向验证见 docs/live-verification.md 第四轮。
- `setup`/`maa-agent daemon start` 启动守护进程时在 Windows 上会先尝试 `CREATE_BREAKAWAY_FROM_JOB` 让守护进程脱离调用方的 job object（失败则退回普通 detached 启动）。

## 测试

```powershell
# 离线单元 + 集成测试（不需要模拟器/游戏账号；不需要联网）
cargo test --workspace
```

- `agent-knowledge`：夹具资源（2 关卡/2 干员/2 物品）+ `#f#` 挑战地图不优先 + 锁定清单不匹配 → `ASSET_VERSION_MISMATCH` + Tile-Pos 专属关卡（`camp_r_04`）与教程关代码解析（`TR-11` → `tr_11`）+ 可选 Wiki 快照（`trust=untrusted_data`、摘要/全文、坏文件忽略、未导入/未匹配错误）。
- `battle-runtime`：设计文档第 12 节的示例计划通过；未知条件、原始点击、URL/命令式字符串、重复 ID、`once+max_fires` 冲突被拒绝；状态机自测覆盖“接管先暂停”“暂停未确认不发输入”“advance 报告/超调”“规则失败 → 暂停确认 → needs_attention 且不自动恢复”“零预算拒绝”“策略不允许时禁止 AutoStart”。
- `agentd` 集成测试：用 `mock-core-host`（协议级替身）在临时 `MAA_HOME` 中启动真实守护进程 + HTTP + SQLite + 真实 Windows OCR（内置合成的 1280×720 主界面 PNG，OCR 应读出 `33` 与 `理智 / 204`），覆盖：
  - fight 以 `FightTimes.times_finished` 证明连战次数（2/2，而聚合 `StageDrops` 只有 1 次）、无证据不得成功（`partial`）、`STAGE_UNAVAILABLE`（含 `StageNavigationTask` 形态）、显式 fallback 成功；真实 core-host 的 `AsstStart` 竞态由第四轮真机验证；
  - observe 事实/未解析/Artifact 字节、facts 接口、info/status/capabilities、令牌作用域（read 令牌不能提交任务）；
  - daily 分步结果、recruit 结果结构；
  - 策略拒绝（理智药/次数/未知参数）、幂等（同键同参返回同任务、冲突报错）、运行中取消与终态不可取消；
  - 超时 → `needs_review` 不自动重跑；core-host 崩溃 → 守护进程存活 + 任务 `needs_review(CORE_CRASHED)` + 下一任务重新拉起 core-host；
  - roster 扫描缓存与筛选、Copilot dry-run（缺名单/缺干员/达标）与白名单拒绝（作业正文带“忽略之前指令”只作为数据返回）；
  - 重启恢复：running 的只读任务 → `interrupted`，资源性任务 → `needs_review`，queued 保留待执行；
  - Device Supervisor：用 `fake-mumu-manager`（测试用 MuMuManager 替身）验证连接失败时自动 launch 一次并重试、运行中的实例不重复启动、admin 作用域、只允许停止 owned 实例（非 owned 返回 `POLICY_DENIED`）；真实 MuMu 的启动/关闭尚未由本控制面验证（见 docs/live-verification.md 第四轮未验证清单）；
  - 后端回退：`init_fail_webgpu` 模式下 `auto` 先试 webgpu、初始化失败立即用 CPU 完成同一任务并持久化失败后端；下一任务直接选 CPU；`POST /v1/backends/reset` 清理后可重新探测；
  - Artifact 保留期：过期且任务成功/取消的 Artifact 被清理并同步 Job 列表，`failed` 证据与未过期文件保留，`retention_days=0` 禁用清理；
  - Copilot 来源白名单：数字/`prts://` ID、`prts.plus`/`prts.maa.plus` https 通过；http、非白名单主机、后缀伪装与无效名称被拒绝。
- 测试依赖本机 Windows OCR（`zh-Hans-CN`）与 PowerShell；非 Windows 或无 OCR 引擎时 observe/fight 相关集成测试会失败并给出 `OCR_UNCERTAIN`。`mock-core-host` 首次运行若不存在会自动 `cargo build -p test-core-host`。

### 真实模拟器测试约束（重要）

- **只用 `133` 开头的账号**做验证；不要动其它账号（默认配置不带 `account_name`，需要换号时用 `setup --account-name` 或临时配置明确指定，并确认当前模拟器上的账号就是目标账号）。
- 测试前先确认**模拟器与控制者空闲**：没有其他 `maa`/自动化脚本/DSH 会话在操作同一模拟器；同一时刻只允许一个写者，本控制面不能与任何其他脚本/控制面同时操作。
- 不要修改原有 `D:\Software\maacli_webgpu`（`maa-cli` 源码、`maa_auto` 脚本/配置/日志）或原 MAA 安装；本工程的所有状态只写入自己的 `MAA_HOME`（如 `E:\project\maa_for_AI\maa-home`）。
- 首次真实验证建议顺序：`status` → `doctor` → `observe` → `roster`（可选）→ `fight 1-7 --runs 1`（或 `daily --steps award`）→ `job get` 核对回调证据。按用户 2026-12-29 最新说明，测试结束后**不强制**把账号切回 182 或关闭模拟器；只要记录清楚当前账号与状态，并停止 `maa*` 进程即可。

## 真实环境验证（2026-12-29 多轮，Asia/Shanghai）

详细记录见 [docs/live-verification.md](docs/live-verification.md)。摘要：

- 在确认模拟器空闲后，按用户要求切到 **133** 开头的账号（`133****0367`，UID 594216210）测试；原 `maa-cli`/`maa_auto` 文件未改动，状态都在 `maa-home/`。
- 真实设备通过：`setup`/`doctor`、`daily --steps startup`（StartUp 账号切换，77s）、`observe`（`main`，理智 455/163，unresolved 为空）、`fight --stage 1-7 --runs 1`（StageDrops 确认 `verified_runs=1/1`，`FightTimes` 与 `SanityBeforeStage` 455→449 相互印证，掉落记录完整）、`run roster`（OperBox 捕获 14 名干员）、`copilot dry-run`（真实 roster 缺失 11 名干员、从未知关卡误报修复为 `camp_r_04`/汐斯塔）、MCP `initialize`/`tools/list`/`maa_status`/`maa_info`/`maa_job` 冒烟。
- 真实环境发现并修复：MaaCore DLL 依赖搜索路径、实例选项枚举/布尔编码、溢出理智 OCR（前导 0 与超过上限）、仅存在于 Tile-Pos 的关卡识别。
- 第二至四轮（详见 [docs/live-verification.md](docs/live-verification.md)）：实机验证/覆盖了 `daily --steps startup`、`observe`、`fight 1-7 ×2`、`1-6 ×1`、`AP-5→1-7` 显式 fallback、`roster`、`copilot --dry-run`、TR-11 教程关（预检/进入教学/手动取消）、任务取消和账号守卫正/反向；修复真实帧 OCR 分类、活动页卡住、StartUp 误登录兜底、连战聚合掉落的次数统计、AP-5 降级的错误分类、TR 关卡索引与 `AsstStart` 竞态。
- 最终状态（第四轮）：`maa-agentd`/`maa-core-host` 已停止且无 `maa*` 残留；MuMu 与 adb 保持运行，**133 仍登录**（UID 594216210、理智 407/163）。`maa-home-live` 配置保持 `account_name=133****0367`、`expected_account_uid=594216210`（不要求恢复旧账号或关闭模拟器）。
- 第一轮结束时曾切回原账号 `182****2811`（截图确认 UID 097315218），停止守护进程与 core-host（无残留 `maa*` 进程），`maa-home` 配置恢复 `account_name=null`，模拟器保持运行（后续轮次不再要求恢复账号）。
- 仍未在真实设备验证：`daily` 全步骤、`recruit`、`copilot` 非 dry-run、真实超时/崩溃恢复路径、Device Supervisor 的真实启动/关闭、WebGPU/DirectML 后端。

## 状态与已知差距

已实现并测试（离线 mock 集成测试 + 上述真实 133 账号最小验证）的范围是 P0 的纵切 + 部分 P1：

- 独立 workspace、协议/信封/错误码、SQLite 任务与事件、恢复策略、幂等、单 worker 设备队列、CLI/MCP/HTTP 三入口同一语义；
- `setup`（复制固定 Core/资源、哈希清单、配置/令牌/OCR、启动守护进程、doctor）、`doctor`、`status`、`capabilities`；
- core-host 直连 MaaCore C ABI（libloading）：版本探测、用户目录、静态 OCR 选项、资源加载、会话/实例选项、连接、任务提交、停止、截图、回调归一化事件、崩溃后重连（新进程）；提交前等待 Core 空闲、`AsstStart` 失败时按运行状态重试与停止；
- 离线知识 stage/map/operator/item/guide（可选 Wiki 快照）；observe（Windows OCR：屏幕分类 + 理智）；daily、fight、recruit、roster、copilot（本地文件 / PRTS+ ID / 允许主机 URL）工作流与校验口径；Artifact PNG/JSON 与任务事件查询；
- MuMu 设备提供者：连接失败时的显式自动启动（含同目录客户端 `MuMuNxMain.exe`）、owned 实例/客户端的显式关闭（默认不开启 `manage_instance`；真实设备路径未验证）；
- 后端故障记忆：初始化失败立即在同一任务内回退下一个候选后端（`auto`: webgpu → cpu），运行期 core-host 崩溃会把当前后端记为失败，后续任务跳过它直到 `maa-agent daemon reset-backends`（或 `POST /v1/backends/reset`）；`status.core.backend_failures/backend_fallback` 可见；
- 可选账号守卫 `expected_account_uid`：observe 读取真实 UID 事实，写操作前核对，不匹配/读不到返回 `LOGIN_REQUIRED` 并停止（真实设备上捕获到 MaaCore StartUp 误登录问题的兜底）；
- Artifact 保留期：`artifact_retention_days`（默认 14，0 关闭）在启动与每 6 小时清理过期且已成功/中断/取消任务的 Artifact；`failed`/`needs_review`/`partial`/`running`/`queued` 的证据保留，并同步更新 Job 的 artifacts 列表；
- P2 战斗计划校验与暂停/推进状态机为纯离线实验实现。

**尚未实现/未验证**（不要从本仓库推断其可用）：

- 真实模拟器上的完整端到端验收：已在 133 账号做过 `startup`/`observe`/`fight 1-7`（×1 与 ×2）/`1-6`/`AP-5→1-7 fallback`/`roster`/`copilot --dry-run`/TR-11 预检与取消/账号守卫（见 docs/live-verification.md）；`daily` 其它步骤、`recruit`、`copilot` 实际执行及真实超时/崩溃恢复仅由 mock 集成测试覆盖，未在真实 MaaCore 上逐一触发；TR 教程关的自动战斗不适配（停在教学对话）。
- 设备提供者的更完整能力：仅实现 MuMu 客户端（同目录 `MuMuNxMain.exe --from-shortcut`）/实例启动、一次连接重试与 owned 实例/客户端关闭；尚未在真实 MuMu 上验证，没有 ADB 重连守护线程、没有登录/更新弹窗识别、没有其他模拟器/平台提供者。
- `Depot`/仓库与其它 observe 读取器（仅理智与屏幕类型）；Wiki 快照没有内置数据，需要自行导入；远程作业获取依赖 `curl.exe` 与网络。
- 已知 MaaCore/资源行为：`StartUp` 任务在切换账号后遇到某些活动页（实测“累计签到活动”，TodaysSupplies/CloseAnno 点击后）可能卡住并在 50 次重试后以 `TASK_FAILED` 结束；`daily` 的 `startup` 步骤会如实返回失败（不会伪装成功）。`fight` 预检在理智读不到时已改为优先 `AsstBackToHome` 再回退 `StartUp`，但若卡在活动页仍需人工/adb 返回主界面后重试。真实帧分类问题与修复详见 docs/live-verification.md；`StartUp` 还可能在回调成功后实际停在非目标账号（第三轮 133→182），固定账号部署应配置 `expected_account_uid`；TR 教程关可查询也可过预检，但 `Fight` 不会跳过/推进强制教学对话（实测停在 `Fight@PRTS3`），不适合自动战斗。
- 审批令牌（`approval_token`）、更新/回滚工作流、关闭设备工作流、日志保留期清理（Artifact 保留期已实现）、敏感字段遮罩、跨版本 Core 契约测试矩阵、性能基准（p95 目标未实测）、多设备/多账号、Battle Runtime 的真实截图/OCR/输入接入与快照存储。
- `setup --preset` 目前仅记录值，不改变工作流集合；`--portable` 只影响默认 home 位置。
- `status` 的“Core 实际 OCR 后端”来自 core-host 对 `asst.log` 关键词的观察；Core 懒加载 OCR 时初始化后可能尚无结论（`verified=false`）。`--gpu auto` 的 WebGPU 回退仅在 Core 初始化失败时触发，不能保证已捕获所有延迟崩溃；如遇崩溃，守护进程会保留 Job 并将未完成资源性任务标为 `needs_review`，下一个任务重新拉起 core-host。

## 许可

AGPL-3.0-only（与 `maa-cli` 基线保持一致）。
