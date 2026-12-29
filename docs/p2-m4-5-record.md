# P2 M4-5 连续自动模式实现记录（2026-12-29 晚，Asia/Shanghai）

关联规划：[p2-manual-battle-plan.md](p2-manual-battle-plan.md)。本轮补完 M4-5：**显式、单独策略开关、默认关闭的连续自动模式**。手动模式与显式 `advance` 路径保持不变；任何计划修改、人工动作、暂停、失败都先停止 auto 并请求/确认暂停，不提供隐式恢复。此前记录见 [p2-m4-record.md](p2-m4-record.md)、[p2-m5-m6-record.md](p2-m5-m6-record.md)。

## 1. 策略开关与默认值

- 新增独立策略 `policy.allow_battle_auto`，默认 `false`。`auto/start` 要求 `policy.allow_battle_manual=true` **且** `policy.allow_battle_auto=true`；任一关闭返回 `POLICY_DENIED`。
- 连续自动模式参数（`battle.*`，均在启动时校验并写入事件/审计摘要）：
  - `auto_window_ms` 默认 12000，clamp 到 1000..60000：一个 auto 窗口的时间预算；
  - `auto_max_actions_per_window` 默认 1，clamp 到 1..8：每窗口最多派发的动作数；达到上限后窗口提前结束，先暂停并用新帧确认暂停，再从暂停开始下一个窗口（不延长预算、不连续堆动作）；
  - `auto_max_windows` 默认 20，clamp 到 1..200：一次显式 `auto/start` 最多运行的窗口数；到达后停止 auto 并保持 paused（`stop_reason=max_windows`），不会自动再次启动。
- 连续模式沿用 M4 的能力白名单：条件仅 `dp_gte`、`kills_gte`、`elapsed_ms_gte`、`action_completed`（同一计划内规则引用），动作仅标定 profile 内的 `deploy`；三值逻辑、未知不触发、非 Running 帧不派发、一次最多一个动作在途、`active_ms` 仍只累计未暂停活动时间（暂停时间不计入）。

## 2. 启动、窗口与停止语义

- **启动** `POST /v1/battles/{id}/auto/start`，正文 `{ "command_id": "..." }`（CLI `battle auto start --command-id ID`；MCP `maa_battle_auto {action:start}`）。要求会话 `paused` + `pause_verified=true`，且存在可执行工作：绑定计划有 open 规则或有人工排队动作；若绑定计划仍存在，会按当前标定/能力重新预检，失败返回 `CAPABILITY_UNAVAILABLE`。通过后状态机 `Paused + AutoStart -> AutoRunning`（`auto_active=true`，保持 pause_verified 直到窗口真正点击继续）。`/auto/start` 在显式启动被接受后**立即返回** `{auto_started:true, auto_id, state:auto_running, auto:{...}, session}`，actor 随后同步运行 auto 循环并在窗口内轮询请求通道；同一 `command_id` 重放只返回原启动结果，不会重新启动。
- **窗口**：每个窗口就是一次内部 `advance`（复用 `run_advance_window`）：解除暂停 → 最新帧求值/执行排队动作或计划规则 → 达到预算或动作上限或被打断/失败 → 请求暂停并用新帧确认。窗口正常结束（`BudgetExhausted`，包括动作上限触发的提前结束）时状态机 `Pausing + PauseVerified` 在 `auto_active=true` 下回到 `AutoRunning`（`pause_verified=true`）；窗口结束前已记录 `auto_window_started/auto_window_finished` 事件。
- **停止条件**：没有 open 规则且无排队动作（`no_open_rules_or_pending_actions`）、达到 `max_windows`、显式 stop/pause/计划修改/人工动作打断、任何动作失败或 required 规则超时、暂停确认失败（`pause_unconfirmed`）或状态机拒绝。停止时若会话仍在 `AutoRunning` 且有已确认暂停，则 `AutoStop -> Paused`；`auto.running=false`、`stop_reason/stopped_at` 写入会话视图并记录 `auto_stopped` 事件。
- **计划修改 / 人工动作 / 人工接管**：auto 窗口运行期间收到 `SetPlan`（含 clear）、`Action` 或 `Pause`/`auto/stop` 时，`poll_during_advance` 立即标记中断并**先执行正常暂停点击 + 新帧确认**，窗口结束后不再继续下一个窗口。`Pause`/`auto/stop` 的请求方在暂停确认后得到 paused 会话视图；`SetPlan`/`Action` 请求方得到 `CONTROL_BUSY`（retryable=true，details 含 `auto_stopped_reason`、`state=paused`、`session`），必须在会话确认 paused 后**显式重试**原操作；被打断的 auto 不会读取失败请求后自动重新开始。`/auto/start` 在运行期间重复请求返回 `CONTROL_BUSY`。
- **失败**：任何计划部署验证失败（`ACTION_NOT_VERIFIED`）或 required 规则超时（`TRIGGER_TIMEOUT`）与 M4 相同：停止后续规则/动作，请求并确认暂停，进入 `needs_attention`，`auto_active` 清零；`auto_stopped` 记录 `failure:<CODE>`。**没有连续失败重试**：一次失败即升级为 `needs_attention` 并停止 auto；`acknowledge` 只允许 `resume_auto=false`，返回 `Paused` 且不会自动恢复 auto（`resume_auto=true` 被状态机拒绝）；再次运行必须显式 `auto/start` 新的 command_id。
- **审计**：事件 `auto_started`（含策略开关、窗口/动作/窗口上限、plan_version、排队数）、`auto_window_started`、`auto_window_finished`（actions、state、pause_verified、interrupted/interrupt_reason、error、observability）、`auto_stopped`（reason、windows、总动作数、pause_verified、error）；会话视图新增 `auto` 摘要（running/auto_id/windows/actions_executed_total/stop_reason/started_at/stopped_at/window_ms/max_actions_per_window/max_windows/last_window），`/v1/capabilities` 的 `battle.auto` 列出开关、端点、阈值与中断/失败语义。
- CLI：`battle auto start --command-id ID`、`battle auto stop`；MCP：`maa_battle_auto {action:start, command_id}` / `{action:stop}`（仍只转发 HTTP，无坐标/原始输入）。

## 3. 测试

- `battle-runtime` 新增状态机测试（23 passed）：默认 `auto_allowed=false` 拒绝 `AutoStart`；已验证暂停后 `AutoStart -> AutoRunning -> Advance -> BudgetExhausted -> PauseVerified -> AutoRunning -> AutoStop -> Paused`；人工暂停/接管清 `auto_active` 后确认暂停回到 `Paused` 而非 `AutoRunning`；失败后 `NeedsAttention` 且 `acknowledge{resume_auto:true}` 被拒绝；`PauseFailed` 清 `auto_active` 且 `PauseUnconfirmed + PauseVerified` 不再进入 AutoRunning；Attaching 不会进入 auto。
- `agentd` fake IO/vision 新增 5 个测试（lib 共 43 passed）：
  1. auto 显式启动一次 `dp_gte` 规则部署成功，动作上限使窗口提前结束→暂停确认→无 open 规则后 `auto_stopped(no_open_rules_or_pending_actions)`，状态 Paused、每窗口一次部署、无重复；同 command_id 重放不重启 auto、无 open 工作新启动被 `PRECONDITION_FAILED` 拒绝；
  2. 默认 `allow_battle_auto=false` 返回 `POLICY_DENIED` 且无输入；策略开启但无计划/无排队动作返回 `PRECONDITION_FAILED`；
  3. auto 窗口内并发 `SetPlan`：在预算到点前提前停止、先暂停点击并确认，窗口结束回复 `CONTROL_BUSY`（`auto_stopped_reason=plan_modify`、`state=paused`），计划版本未变、无部署；
  4. 动作验证失败：auto 停止、确认暂停后 `needs_attention`、只尝试一次拖拽不重试、无第二窗口；ack 后仍 Paused、auto 不恢复、已失败计划无 open 工作拒绝新 `auto/start`；
  5. `max_windows=2` 时正常窗口以 `AutoRunning+pause_verified=true` 结束并在到达上限后 `auto_stopped(max_windows)` 回到 Paused；每个窗口各一次恢复+暂停点击。
- HTTP 集成测试（agentd integration 12 项内）：`/auto/start` 缺 command_id 返回 `INVALID_PARAMS`；未知会话+有效 command_id 返回 `NOT_FOUND` 且 details 带 `battle_id/command_id`；read 令牌访问 `/auto/start`、`/auto/stop` 返回 `FORBIDDEN`；capabilities 的 `auto.enabled/default/explicit_start_only/no_implicit_resume` 字段断言。
- MCP 单元测试（1 passed）断言工具列表包含 `maa_battle_auto` 且仍不存在坐标/原始输入字段。
- `cargo test --workspace`（默认并行，M6-3 文件锁生效）：**109 passed / 0 failed**（见 `target/tmp/fulltest-auto.log`；本次结果写入提交前测试记录）。

## 4. 1-7 真机验证（133 / UID 594216210，MuMu 1280×720，1-7 第二编队 1X）

- 配置：`policy.allow_battle_manual=true`、`policy.allow_battle_auto=true`，`battle.auto_window_ms=12000`、`auto_max_actions_per_window=1`、`auto_max_windows=3`、`sampling_ms=2000`；release 重新构建并替换 `live-bin/` 四个 exe，守护进程重启（pid 5036）。`/v1/capabilities` 显示 `auto.enabled=true/default=false/explicit_start_only=true/no_implicit_resume=true/window_ms=12000/max_actions_per_window=1/max_windows=3`。
- 人工进入 1-7 第二编队 1X 后 `battle attach`：会话 `b_9e479bb86d674376a4dbf862b0031de3`，`paused + pause_verified=true`，`dp=38`、`kills=resolved`；会话 `auto` 初始 `running=false/windows=0/actions_executed_total=0`。
- `battle plan --file ... --command-id plan-auto-1`：计划版本 2，hash `a12994ef6647514e8904e5e43c074121893a0d7e0da12f5dd6860a70c8088a78`，规则 `deploy_red_auto`（`dp_gte:30`、`once:true`、`required:true`、`deadline_ms:30000`、deploy 红 `[6,5]` right）通过预检。
- `battle auto start b_9e47... --command-id auto-live-1` 返回：`auto_started=true`、`state=auto_running`、`auto_id=au_59acc736b34944609c4813a0ba09f75c`、`running=true`。守护进程随后自动运行窗口；轮询约 9 秒后状态：`state=paused`、`pause_verified=true`、`auto.running=false`、`windows=1`、`actions_executed_total=1`、`stop_reason=no_open_rules_or_pending_actions`、`error=null`；`last_window={window:1, budget_ms:12000, ok:true, actions_executed:1, state:auto_running, pause_verified:true, interrupted:false, failure_code:null}`。
- 事件（31 条）关键序列：8 `auto_started`（策略/阈值/plan_version）；9 `auto_window_started`（`budget_ms=12000,max_actions_per_window=1,max_windows=3,window=1`）；13 `plan_rule_fired`（`active_ms=108, dp=38, kills=0, fires=1`）；23 `action_completed`（`action_id=ba_52d19d4ea1c14750a290528e126ef8fa`，`dp_before=40, dp_after=34`）；24 `plan_rule_completed`（`active_ms=6680`）；29 `advance_finished`；30 `auto_window_finished`（`ok=true, actions_executed=1, pause_verified=true`）；31 `auto_stopped`（`reason=no_open_rules_or_pending_actions, pause_verified=true, actions_executed_total=1`）。
- 画面核对：红位于 `[6,5]` 朝右、DP 36、暂停中；随后 `battle end` 返回 `final_pause_verified=true, previous_state=paused`。用“放弃行动”退出，结算显示“理智返还 6”；回到 133 主界面（UID 594216210、理智 407/163），未使用理智药/源石；`/v1/status` 无活动会话、`device.lease=null`、队列为空。
- 本轮未在真机故意制造 auto 失败/计划修改中断（由 fake 测试覆盖）；真机覆盖默认策略关闭的拒绝由 fake/集成测试覆盖。

## 5. 遗留

- 干员/敌人位置、血量、技能、再部署字段仍为 unresolved（需 CV）；支持矩阵仍为 1280×720/1-7/第二编队 12 卡/红卡序 0/1X；其他关卡/编队/分辨率拒绝。
- 自动窗口是“恢复→采样/求值→动作→暂停确认”的离散窗口，不是无暂停连续画面操作；每窗口之间都会完成一次暂停确认，因此动作节拍受完整快照/确认时延约束。