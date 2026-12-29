# P2 M0–M3 手动战斗实现记录（2026-12-29，Asia/Shanghai）

关联规划：[p2-manual-battle-plan.md](p2-manual-battle-plan.md)。本轮把 M0 的语义收紧、M1 的离线观察、M2 的会话/显式推进纵切和 M3 的单个部署动作闭环接入了真实设备，并用 133 测试账号在 1-7 实测。账号/理智约束：全程只使用 133 账号（UID 594216210），未使用理智药/源石；1-7 失败时系统返还 6 理智，测试前后主界面理智仍为 407/163（多次失败未扣净理智）。原始证据在 gitignore 的 `maa-home-live/`。

## 1. M0：真实画面、暂停与输入实测

### 1.1 场景与结论

| 问题 | 实测结论 |
| --- | --- |
| 暂停界面是否仍显示费用/击杀/时间 | 费用（右下 DP）、击杀/敌人计数（顶部 `6/41`）、剩余可放置角色、干员卡片与速度 `2X/1X` 在 PAUSE 遮罩下仍可见；**战斗界面没有游戏内时钟**，无法读取 `game_time`，快照返回 unresolved(`not_displayed_in_battle_ui`)。 |
| 暂停时能否选中干员 | 可以：暂停下点击干员卡片会弹出左侧信息面板（攻击/防御/阻挡/技能/特性）并高亮可部署格。 |
| 暂停时能否点击地图/部署 | **不能**：暂停下选中卡片后点击地图格不会打开方向界面（验证了 (1010,235)、(652,242)、(902,245) 等多个绿色可部署格）；因此首版把所有语义动作排队到 `advance` 窗口内执行，暂停下只排队并返回 `ADVANCE_REQUIRED`。 |
| 部署手势 | 真实客户端（2.8.0，1X/2X 均验证）中“先点卡片再点地图”会取消选择；正确手势是**从底部干员卡片拖到目标格**，出现方向菱形（红色 X 标注“点击取消”）后，**从格子中心拖到方向箭头并松手**即完成部署。见夹具 `crates/battle-vision/tests/fixtures/deploy_direction_ui.png` / `deploy_after.png`。 |
| 接管确认弹窗 | 代理指挥接管时出现“接管后…确认要接管作战吗？”弹窗，OCR 不包含 PAUSE/敌人数/DP，分类为 `unknown`（反例夹具 `1-7_takeover_prompt.png`）。 |
| 结算画面 | “行动结束 / MISSION RESULTS”分类为 `result`（夹具 `1-7_result.png`）；推进预算耗尽前若战斗结算，暂停确认必然失败并进入 `pause_unconfirmed`，不会把结算当暂停。 |

### 1.2 输入路线与时延

- 采用 `core-host` 内部的低层能力：
  - **点击**：优先 `AsstAsyncClick`（实测约 100–103 ms 返回，暂停/继续按钮与卡片点击有效；无需 Core 运行任务）；失败时回退 `adb shell input tap`。
  - **滑动/拖拽**：MaaCore C ABI 无通用滑动入口，使用 `adb -s <address> shell input swipe x1 y1 x2 y2 duration`（`core-host` 的 `swipe` 命令，实测 320–650 ms 手势、约 0.4 s 进程开销）。
  - 这些能力只在 agentd/core-host 内部使用，HTTP/CLI/MCP 不暴露像素坐标。
- **截图**：`AsstAsyncScreencap` + `AsstGetImage`，实测单帧约 0.4–0.8 s。
- **OCR 时延（关键发现）**：原 PowerShell 一次性脚本每次冷启动约 **7.5–9.1 s**（哪怕只裁一个小区域也约 7.4–8.3 s），无法在 1–3 s 的推进预算内做逐步验证。已新增常驻 OCR 助手 `scripts/ocr_server.ps1`（PowerShell 进程 + Windows.Media.Ocr 引擎只初始化一次，按行 JSON 请求/响应）；首帧约 1.4 s（含引擎就绪），之后每帧 6 个裁剪约 **0.4–0.7 s**（示例：0.413 s）。`agentd` 的 `reader::run_ocr_persistent` 复用它；原有 `run_ocr` 保留给主界面 observe。
- 实测推进：`advance(budget_ms=1500)` 返回 `wall_ms=2828`、`pause_verified=true`；`advance(budget_ms=7000)` 含一次部署动作返回 `wall_ms=9204`、`pause_verified=true`。超出的 wall 时间主要是暂停确认帧的截图+OCR 与动作步骤。

### 1.3 状态机 M0 修复（`crates/battle-runtime`）

- 构造器不再默认 `Paused`：`ControlSession::attaching()` 从未确认的 `Attaching` 开始；只能通过外部已核验的 `PauseFact`（observation=Paused + 置信度阈值 + frame_id）调用 `from_verified_pause` 进入 `Paused`。
- `Paused + ManualAction` 只把动作计入 `queued_actions` 并保持 `Paused`，不再进入 `Advancing`；必须显式 `Advance{budget_ms>0}` 才能消费预算并安排已排队动作。
- 新增 `Ended` 状态（终态拒绝后续控制）、`PauseRequested` 触发器（运行/暂停漂移时先进入 `Pausing`）、`CommandGate`（command_id 幂等：重复命令 Replay、同 id 不同参数 Conflict、并发命令 Busy、序号递增）。
- 自测（`self_test_report`）与单元测试共 11 个全部通过，覆盖：无预算手动动作被拒、运行/未知/低置信度/无帧不能构造 Paused、提前暂停/预算耗尽/超调都必须经画面确认、PauseUnconfirmed 不接受输入、acknowledge 需要新的已确认暂停。

## 2. M1：离线观察层（`crates/battle-vision`）

- 新 crate，无设备 I/O；输入为 OCR 行/裁剪文本，输出 1280×720 标定 profile（`battle-calibration.v1-1280x720`）下的 `VisionMode`（paused/running/result/unknown）、`pause_verified` 与字段读数：`dp`、`kills`（敌人计数 a/b 的 a）、`kills_total`、`speed`、`life_points`、`game_time`。字段值带 status/confidence/method/reason；读不到即 unresolved，不用旧帧补齐。
- 暂停判定：中心区域同时/任一出现 `PAUSE` 与“暂停中”（真实帧 OCR 可能把 PAUSE 读成 AUSE，仅“暂停中”时置信度 0.88 也满足阈值 0.80）；运行判定：敌人计数 + DP + 速度或“剩余可放置角色”区域可见且无暂停覆盖；结算判定：`行动结束/MISSION RESULTS` 等关键词；其余 unknown。尺寸与标定不符（非 1280×720）直接 unknown。
- 部署步骤判定：左侧信息面板裁剪出现“攻击/防御/阻挡/技能”等 → 卡片已选中；方向菱形区域裁剪出现“点击取消” → 方向 UI 已打开。
- 夹具（`crates/battle-vision/tests/fixtures`）：真实 1-7 运行、暂停、暂停+选中卡片、代理接管确认弹窗（反例）、结算、方向菱形、部署完成帧，及对应 OCR JSON；单元测试 10 个全部通过。
- 快照 schema `battle_snapshot.v1`（`agent-protocol/src/battle.rs`）包含 battle_id/snapshot_id/seq/captured_at/frame_id/frame_artifact/calibration/mode/mode_confidence/pause_verified/dp/kills/game_time/speed/life_points/unresolved/source；`units` 预留为 null（M5 才细化）。

## 3. M2：设备租约、BattleManager、SQLite 与 HTTP

- **DeviceLease**（`agentd/src/engine.rs`）：普通 worker 取 Job 前在租约互斥锁内检查并占用（kind=job），BattleManager 会话创建时占用（kind=battle）；battle 持有时普通任务只排队、不取任务；job 持有时 attach 返回 `JOB_BUSY`。实测：
  - 会话活动时提交 observe：job 保持 queued，`/v1/status.device.lease={kind:battle,id:b_...}`；end 后 worker 取到并 succeeded。
  - observe 运行中 POST /v1/battles：返回 `JOB_BUSY 普通任务 j_... 正在使用设备，不能启动战斗会话`。
- **BattleManager actor**（`agentd/src/battle.rs`）：单线程 mpsc；attach/snapshot/advance/pause/actions/acknowledge/end 全部经 actor 串行执行。`advance` 在 actor 线程里执行预算窗口，调用方断开不影响自动暂停：实测用原始 socket 发 advance(budget=2500) 后 150ms 断开，6 s 后查询会话 `state=paused, pause_verified=true, last_advance.requested_ms=2500, wall_ms=3996`。
- **attach**：运行中接管 = 先点击暂停 → 新帧确认 PAUSE 后才返回 paused + 快照；实测运行中 attach 返回 `paused/pause_verified=true`；确认不了则 `PAUSE_UNCONFIRMED` 并释放租约。已暂停时直接记录核验事实。
- **advance**：只能从 paused 发起；恢复 → （有待执行动作时先确认 Running）→ 执行动作 → 等到预算截止/提前暂停/失败 → 点击暂停 → 新帧确认 → 返回；超限 `ADVANCE_TOO_LONG`（实测 budget=20000 被拒，策略 max_advance_ms=15000）。
- **early pause**：推进中并发 POST pause，实测返回 `advance.early_pause=true, wall_ms=2056(请求5000), pause_verified=true`，pause 请求同样得到 paused 会话。
- **幂等**：同 command_id 同参数重复 advance 返回 `replayed=true` 的原结果（不重新推进）；重复 deploy(act-6) 返回原 `ADVANCE_REQUIRED`（不重复点击/部署）；同 id 不同参数 `IDEMPOTENCY_CONFLICT` 由 DB record 的 kind/fingerprint 检查。
- **pause**：幂等；暂停下用只读新帧确认，已暂停不发送输入；若画面显示实际在运行则先暂停再确认。
- **snapshot**：只读，不改变推进状态；fresh 帧在活动会话中采集并落 Artifact/OCR JSON；会话不活动时只返回缓存并注明。
- **end**：记录最终帧是否确认暂停（`final_pause_verified`），异常状态（pause_unconfirmed 等）也会把错误写入会话/事件后再释放租约，不静默忽略；释放后 `notify_worker`。
- **崩溃恢复**：`Store::recover_battles` 在 daemon 启动时把 active=1 的会话标记 `interrupted`（error=JOB_INTERRUPTED，不自动恢复），并写 interrupted 事件；进程内租约随进程释放。
- **SQLite 表**：`battles`、`battle_events`、`battle_commands`、`battle_snapshots`。事件包括 attaching/snapshot/attached_paused/pause_requested/advance_started/advance_resumed/advance_running_verified/action_queued/action_started/deploy_step/input_click/input_swipe/action_completed/action_failed/advance_finished/advance_pause_unconfirmed/ended 等。
- **HTTP 接口**：`POST /v1/battles`、`GET /v1/battles`、`GET /v1/battles/{id}`、`POST /{id}/snapshot|advance|pause|actions|acknowledge|end`、`GET /{id}/events?after_seq=`；`/v1/capabilities` 增加 battle 能力/错误码/标定范围说明。默认策略 `allow_battle_manual=false`、`max_advance_ms=3000`；需显式开启并在 `battle.deploy_profile` 配置固定标定。

## 4. M3：1-7 单干员部署闭包（真实设备）

- 标定（`maa-home-live/config/agentd.json`，1280×720、1-7、第二编队、1X）：
  - operator=红，语义格 `[6,5]`，direction=right；
  - card_px=[65,650]、tile_px=[850,500]、direction_px=[990,500]、tap_confirm=false、min_dp=7。
  （12 张卡片时红在最左侧卡片；卡片布局随编队/已部署干员变化，所以标定是固定编队+固定画面的首版约束，不是通用解。）
- 动作流程：
  1. 暂停下提交 `deploy`：校验暂停事实、固定 profile（operator/tile/direction 必须匹配）、当前快照 DP 可读且 ≥ min_dp；入队并返回 `ADVANCE_REQUIRED`（不发送任何输入）。
  2. `advance(7000, command_id=adv-6)`：解除暂停 → 新帧确认 Running → 拖卡片→目标格（650 ms）→ 新帧确认方向菱形（裁剪 OCR “点击取消”）→ 拖格子中心→右方向（500 ms）松开确认 → 新帧确认 DP 下降且信息面板/方向 UI 消失 → 等预算结束 → 暂停 → 新帧确认。
  3. 实测结果：`advance ok, requested_ms=7000, wall_ms=9204, pause_verified=true, actions_executed=1`；部署动作 `status=executed, verified=true, dp_before=32, dp_after=28`（红 cost 7，期间 DP 自然回复约 3），步骤记录包含 card_to_tile_drag / direction_ui_verified / direction_drag / deploy_verified，证据帧为 `artifact://a_a5957ede9df34c4bb58ae912903506c3` 等；该局随后 `advance(1500)` 自动再暂停（wall 2828，paused），画面可见红在 [6,5] 朝右、剩余可放置角色 7。
  4. 失败路径（实测）：在 1-7 血量耗尽进入“行动结束”结算后，advance 的暂停确认超时 → 返回 `PAUSE_UNCONFIRMED`、会话保持 `pause_unconfirmed`、不再发输入，只允许查询/end；end 后错误仍保留在会话与事件里。动作卡选择未确认/方向 UI 未确认/落地 DP 未下降都会返回 `ACTION_NOT_VERIFIED` 并停止后续步骤，不重试已发点击（离线与真实调试中均观察到）。
- 幂等实测：重复 act-6 返回原 ADVANCE_REQUIRED；重复 adv-7 返回 replayed 原报告；advance budget=20000 返回 ADVANCE_TOO_LONG；pause 幂等返回 already_paused。

## 5. 未完成 / 未在真实设备验证的部分（如实记录）

- M4 规则计划/自动模式、M5 周期采样与敌人/血量/技能字段、M6 全面故障注入与 MCP 工具暴露不在本次纵切范围；`/plan` 接口未实现（计划 M4），技能/撤退/调速也未标定。
- 快照字段 `life_points`/`speed`/`kills` 在个别运行帧 OCR 会失败并返回 unresolved（不会沿用旧值）；暂停帧的 `life_points` 也常读不到，属当前 OCR 限制。
- OCR 文本在部分运行帧会出现中文乱码（ASCII 的 PAUSE、数字、点击取消在关键帧可用；已在代码中用仅数字/关键词判断兜底）。
- 真机只验证了 1-7、第二编队（红在首位）、1X、1280×720、MuMu；其他编队/关卡/分辨率/代理接管模式不在首版范围。
- 暂停确认超时/预算超调依赖真实结算画面与断连测试观察；守护进程被杀后的 interrupted 恢复只有 SQLite 逻辑与离线路径，未在本轮真机演练下一次“杀进程后重启查询”。

## 6. 复现真机验证的最小命令序列

```powershell
$home = 'E:\project\maa_for_AI\maa-home-live'   # 使用绝对路径（相对路径会让 core-host 加载 DLL 失败）
# 配置：policy.allow_battle_manual=true, policy.max_advance_ms=15000, battle.deploy_profile={...红/[6,5]/right...}
# 人工进入 1-7（第二编队、代理指挥关闭）后：
.\live-bin\maa-agent.exe --home $home battle attach
.\live-bin\maa-agent.exe --home $home battle deploy --operator 红 --tile 6,5 --direction right --command-id act-1
.\live-bin\maa-agent.exe --home $home battle advance --budget-ms 7000 --command-id adv-1
.\live-bin\maa-agent.exe --home $home battle advance --budget-ms 1500 --command-id adv-2
.\live-bin\maa-agent.exe --home $home battle end
```

## 7. 收尾状态与测试汇总（2026-12-29 21:16 +08:00）

- 游戏已退出所有测试战斗并回到 133 账号主界面（UID 594216210，理智 407/163），无未结束的对局；测试局以失败/放弃返还 6 理智，没有净消耗理智，也未使用理智药/源石。
- `maa-home-live` 的 `policy.allow_battle_manual=true`、`policy.max_advance_ms=15000` 与 `battle.deploy_profile`（红/[6,5]/right，[65,650]→[850,500]→[990,500]）保留供复测；`live-bin` 已替换为最终 release 构建，守护进程以绝对路径 `E:\project\maa_for_AI\maa-home-live` 运行在 17891。
- 测试：`battle-runtime` 11 passed；`battle-vision` 10 passed；`agentd --lib` 20 passed（含 2 个新增 battle store 恢复/命令重放测试）；`agentd --test integration -- --test-threads=1` 10 passed（并行运行 workspace 测试时多个测试同时 cargo build mock-core-host 会互相抢占，属测试构建方式，不是功能失败）；其余 crate 的单元测试均通过。
- 部署动作的真实设备闭环证据：会话 `b_e6851d4d878d434cafebcafeacc01dde`，act-6 / adv-6，DP 32→28，落地验证帧 `artifact://a_a5957ede9df34c4bb58ae912903506c3`，证据位于 `maa-home-live/artifacts/b_e6851d4d878d434cafebcafeacc01dde/` 与 `maa-home-live/state/maa.db`。
