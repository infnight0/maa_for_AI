# P2 M5–M6 实现记录（2026-12-29，Asia/Shanghai）

关联规划：[p2-manual-battle-plan.md](p2-manual-battle-plan.md)。本轮在 M4 之后继续完成 M5（周期快照、时间线/保留、字段可行性结论）与 M6（故障恢复与并发异常、测试稳定性、MCP 战斗工具、标定校验、观测与文档）。**当时未实现**：M4-5 连续自动模式（已由后续 [p2-m4-5-record.md](p2-m4-5-record.md) 补完，默认关闭）；需要新 CV 能力的干员/敌人位置、血量、技能、再部署字段（按规划保持 unresolved，相关条件继续在预检被拒绝）。

## 1. M5 实现

- **M5-1 运行中周期采样**（`agentd/src/battle.rs`）：
  - `battle.sampling_ms`（默认 0=关闭）、`battle.sampling_margin_ms`（默认 200）、`battle.max_periodic_snapshots`（默认 200）。
  - advance 窗口的无动作等待阶段按周期采样；**deadline/暂停优先**：每次采样前检查剩余预算 > 上次采样实测成本 + margin，不满足则跳过本次并写 `sampling_gap` 事件（带 `remaining_ms/estimated_sample_cost_ms/margin_ms/reason=budget_headroom`），本轮不再尝试，到下个窗口重新开始。采样错误只记录 `observation_error`，不中断窗口、不延迟暂停。
  - 计划求值循环本来每轮都要取最新帧：如果恰好到了周期点，该帧合并为 `periodic` 快照（不额外截图），否则为 `event`。动作步骤验证帧为 `action`，暂停确认为 `paused`/`failure`，attach 为 `session`，手动 snapshot 为 `manual`。
- **M5-2 快照类型与时间线**：
  - `battle_snapshot.v1` 新增 `kind`（`session/manual/event/periodic/action/paused/failure`）、`coverage`（dp/kills/speed/life_points 当帧已解析比例）、`capture_cost_ms`（截图+OCR+落盘耗时）；`units` 改为显式 unresolved 结构。旧快照缺失字段使用 serde 默认值。
  - `GET /v1/battles/{id}/snapshots?after_seq=&limit=&kind=&expand=` 与 CLI `battle snapshots`：默认返回摘要（seq/kind/mode/dp/kills/speed/life_points 状态、coverage、cost、frame_artifact、units_status 等）与 Artifact 引用，`expand=true` 才展开完整快照；未知战斗返回 `NOT_FOUND` 且带 `battle_id`。
  - 保留：每次写入 periodic 快照后按 `max_periodic_snapshots` 只裁剪最旧的 `periodic` 行，`session/event/action/paused/failure/manual` 不裁剪；已有 Artifact 保留策略扩展为保护战斗失败/未确认/活动会话的证据（`cleanup_artifacts` join `battles`）。
- **M5-3/M5-4 字段可行性（spike 结论）**：
  - 真实 1280×720 帧与现有 OCR 夹具中，干员位置/血条比例/技能图标状态/再部署倒计时、敌人位置/血条/跨帧轨迹均**没有可靠文本锚点**；血条、技能图标、干员/敌人精灵是图形元素，文本 OCR 无法给出可用数值。按规划不把“动作日志里的费用/冷却推算”伪装成画面事实，也不把轨迹 ID 写入规则依赖。
  - 因此本轮不新增字段读取器：每帧 `units` 为 `status=unresolved`，分别列出 operators(position/hp_ratio/skill_state/redeploy_ms) 与 enemies(positions/hp_ratio/tracking_id) 的 unresolved 原因；`battle-vision` 仍只读文本字段。后续如引入 MaaFramework 自定义识别器或独立 CV 模块，需要先有带遮罩的真实帧夹具、正反例精度证据，再决定进入快照或规则。
- **M5-5 测试**（fake IO/vision）：周期采样不延长预算并在余量不足时记录 `sampling_gap`；预算耗尽优先于采样（无 periodic 产生）；未知字段不沿用旧帧（dp/kills 变成 unresolved，coverage 降为 0.25）；`units` 始终 unresolved；periodic 保留裁剪与时间线过滤（store 测试）；真机验证见第 3 节。

## 2. M6 实现

### M6-1 故障恢复

- 既有 `Store::recover_battles` 在守护进程启动时把 `active=1` 的会话标记 `interrupted`（`pause_verified=false`、`active=false`、error=`JOB_INTERRUPTED`）并写 `interrupted` 事件；进程内 `DeviceLease` 随进程消失。本轮补齐/fixed：无自动恢复、无动作补发；真机受控演练见第 3 节。
- core-host 在推进中被杀：守护进程保持存活；advance 的暂停点击失败（`CORE_UNAVAILABLE`）→ 新帧暂停确认超时 → `PAUSE_UNCONFIRMED`，不盲目重试；`battle end` 在最终暂停未确认时返回 `final_pause_verified=false`、保留 `PAUSE_UNCONFIRMED` 错误并释放租约；下一次普通 Job 触发 core-host 重建并成功。
- 观测/错误：所有战斗路由错误在 `details` 合并 `battle_id`、`state`、`command_id`（如提供）、`last_snapshot_id`、`last_frame_artifact`，存在帧证据时附加 screenshot Evidence；不覆盖原 handler 的 `rule_id/step/precheck` 等细节。

### M6-2 并发与异常 API

- BattleManager 单线程 actor 串行执行；advance 窗口内 `poll_during_advance` 对并发请求分派：同会话 `Pause` 作为提前暂停生效，窗口结束暂停确认后回复 `paused` 会话；`Snapshot/Advance/SetPlan/End/Acknowledge` 返回 `CONTROL_BUSY`，`Action` 返回 `BATTLE_NOT_PAUSED`，`Attach` 返回 `BATTLE_SESSION_ACTIVE`，均不发送输入。
- `pause_unconfirmed` / `needs_attention` 下：`advance/action/plan` 被拒绝（不发送输入），只读 `snapshot` 允许，`acknowledge` 必须有新的已确认暂停帧（否则保持不暂停状态并返回 `PAUSE_UNCONFIRMED`），`end` 总是可见地报告最终暂停是否确认后释放租约。
- 幂等：重复 `advance` command_id 返回存储结果不重放输入；`plan/action` 同 id 同参数重放、不同参数 `IDEMPOTENCY_CONFLICT`；令牌作用域：read token 不能调用任何写战斗端点（`FORBIDDEN`）。
- 测试：`concurrent_commands_during_advance_are_rejected_and_early_pause_is_replied_after_stop` 用线程在 fake advance 窗口内并发投递 Pause/Snapshot/Advance/Action/SetPlan/End 并验证回复；`pause_unconfirmed_blocks_input_allows_only_query_ack_end_and_end_reports_error` 覆盖异常状态边界；HTTP 集成测试覆盖只读令牌/路由错误富化。

### M6-3 测试稳定性

- `crates/agentd/tests/integration.rs` 的嵌套 `cargo build -p test-core-host` 现在由 `target/tmp/mock-core-host-build.lock`（`create_new` + 过期锁清理 + 超时）跨进程/线程串行化，并在拿到锁后重新判断是否仍需构建，避免多个测试进程同时抢占构建。标准命令 `cargo test --workspace`（默认并行）通过，见第 4 节。

### M6-4 MCP 战斗工具

- `agent-mcp` 新增 8 个薄工具（只转发同一本地 HTTP 控制面，不重复实现逻辑）：
  - `maa_battle_status`（list/status/snapshot/events/snapshots；snapshots 默认摘要，expand 才展开）；
  - `maa_battle_attach`、`maa_battle_advance`（必须显式 budget_ms + command_id）、`maa_battle_deploy`（仅语义 operator/tile/direction + command_id）；
  - `maa_battle_plan`（设置/替换/取消 battle-plan.v1，仅暂停可用）、`maa_battle_pause`、`maa_battle_ack`、`maa_battle_end`。
- 所有工具 schema `additionalProperties=false`，不接受坐标/原始点击/滑动；默认只给“已暂停后显式 advance”的路径，没有连续自动模式；工具描述与 README 明确能力边界。单元测试断言不存在 `card_px/tile_px/x/y` 等原始输入字段；真机 MCP stdio 冒烟见第 3 节。

### M6-5 标定与能力校验

- `DeployProfile` 新增必填校验字段（配置中缺失即拒绝）：`profile_id`（`1-7-second-formation-red-first-card-v1`）、`profile_version`（1）、`calibration`（`battle-calibration.v1-1280x720`）、`formation`（第二编队）、`card_count`（12）、`card_index`（0）。`validate_deploy_profile_support` 同时核对 `ocr.expected_size=[1280,720]`、stage=1-7、operator=红、tile=[6,5]、direction=right、card_px=[65,650]、tile_px=[850,500]、direction_px=[990,500]、tap_confirm=false、min_dp=7；任何不匹配返回 `CALIBRATION_INVALID` 并列出 `problems` 与支持矩阵。
- 校验点：`handle_attach` 在获取设备租约前做屏幕标定与 profile 校验；`validate_action_profile` 在手动动作排队、计划触发派发、执行前复核时再次校验；`plan_capabilities` 用同一校验结果决定计划预检的 deploy 能力（不匹配时规则 `supported=false`）。关卡/编队/卡序是操作者声明前提，当前战斗 UI 没有可靠文本可读，已明确写入文档而非默认值。

### M6-6 观测与文档

- 会话视图新增 `stats`：`ocr_samples`、`ocr_unknown_samples`、`ocr_unknown_rate`、`unknown_by_field`、`periodic_snapshots`、`sampling_gaps`、`action_failures`、`advances`、`advance_wall_ms_total`、`pause_confirm_ms_total`、`last_sample_cost_ms`、`last_sampling_gap`；advance 报告新增 `sampling_ms`、`pause_confirm_ms`、`observability`。事件涵盖 `sampling_gap`、`plan_*`、`advance_finished`、`observation_error` 等。
- README 更新手动战斗启用/停用、能力边界、MCP 工具、支持矩阵与配置示例；新增本记录。手动模式仍默认关闭；停用方法为把 `policy.allow_battle_manual` 设为 false 并重启守护进程（或结束当前会话后保持关闭）；MCP 暴露与否也随该策略开关变化。

## 3. 真机验证（133 / UID 594216210，MuMu 1280×720，1-7 第二编队 1X）

环境：`maa-home-live` 端口 17891；release 产物替换 `live-bin/` 四个 exe（本轮 M5/M6 构建）；`battle.sampling_ms=2000`、`sampling_margin_ms=300`、profile 补齐 versioned 字段。全程 1-7、未使用理智药/源石；每次会话后返回主界面并核对理智仍为 407/163（失败/放弃均返还 6 理智）。

### 3.1 M5 周期快照与时间线（成功路径）

- 会话 `b_8b442ee1ef1b4e93be50e0c790a6a7bd`：attach 返回 paused + `dp=37` + `kills=resolved`，首帧 kind=session（首帧 OCR 成本 8006ms，包含常驻 OCR 助手首次初始化）。
- `advance(8000, command_id=adv-m5-1)`：`ok=true`、`actions_executed=0`、`wall_ms=9295`、`pause_verified=true`、`pause_confirm_ms=1192`、`sampling_ms=2000`；`observability.ocr_samples=6`、`ocr_unknown_samples=6`、`periodic_snapshots=2`、`sampling_gaps=0`、`last_sample_cost_ms=1191`。末尾 paused 快照：`dp=45`、`coverage=0.25`、`capture_cost_ms=1191`。
- `battle snapshots` 时间线（6 条）：seq1 session unknown dp28 cost8006；seq2 session running dp36 kills0 coverage0.75 cost1379；seq3 session paused dp37 kills0 coverage0.75 cost1278；seq4 periodic unknown dp39 kills unresolved coverage0.5 cost1286；seq5 periodic running dp43 kills1 coverage0.5 cost1290；seq6 paused paused dp45 kills unresolved coverage0.25 cost1191；所有 `units_status=unresolved`。稳定帧采样成本约 **1.2–1.4 秒**，验证 2 秒周期可行；首次帧约 8 秒（引擎初始化），所以默认仍为 `sampling_ms=0`，由使用者在实测后显式开启。

### 3.2 M6-1 真机故障演练：推进中杀守护进程

- 在会话 `b_8b442ee1ef1b4e93be50e0c790a6a7bd` 上后台启动 `advance(9000, command_id=adv-kill-daemon-1)`，约 2.5 秒后 `Stop-Process -Force` 杀掉 maa-agentd（pid 16064）；CLI 后台进程以退出码 1 结束（没有拿到响应），守护进程/core-host 进程均退出（没有泄漏）。
- 重启守护进程（新 pid 12144）后查询同一会话：`state=interrupted`、`active=false`、`pause_verified=false`、`recovered_after_restart=true`、`error=JOB_INTERRUPTED: 守护进程在战斗会话进行期间退出；会话不会自动恢复`。事件 21 条，末尾为 `advance_started, input_click, advance_resumed, snapshot, interrupted`——**没有自动恢复推进，也没有补发点击/滑动**。
- 证据保留：该会话 7 条快照仍在（`session×3, periodic×2, paused, periodic`）；`/v1/status` 显示 `device.lease=null`、`queue={queued:0,running:0}`。返回主界面后运行普通 `observe` Job `j_53e071b5da3749af97d57318b0d5034b`：`succeeded`，读到主界面与理智 407/163，说明租约已释放、普通 Job 可以正常取任务。

### 3.3 M6-1 真机故障演练：推进中杀 core-host

- 新会话 `b_1e72cc1745d745cfb8b044d13d3792fe`：attach 返回 paused（`dp=32`）。后台启动 `advance(9000, command_id=adv-kill-core-1)`，约 2.5 秒后杀掉 `maa-core-host`（pid 3264），同时用 ADB 手动暂停游戏避免继续掉血。
- advance 返回 `PAUSE_UNCONFIRMED`：`wall_ms=15002`、`pause_confirm_ms=6001`、`pause_click` 为 `Err(CORE_UNAVAILABLE: core-host 不可用：core-host 进程已退出)`；错误 details 带 `battle_id/command_id/last_snapshot_id=bs_51bfc99878b44677ab0deb16825845fc/last_frame_artifact=artifact://a_36dc3f86f64b45eea80ac8a74ddf69ce`，最后一帧为 periodic/running（seq4，dp38、kills0），没有假称暂停已确认。
- 守护进程存活；`battle end` 返回 `ended=true, final_pause_verified=false, previous_state=pause_unconfirmed`，会话 error 保留 `PAUSE_UNCONFIRMED`，事件 57 条（`observation_error×…, advance_pause_unconfirmed, ended`），租约释放。随后 `observe` Job `j_b1b2787c8ba14ba8b8b8b5e12c8f6eb7` `succeeded`（理智 407/163），`/v1/status` 显示 core-host 已重新拉起（新 pid 14364），租约为空。

### 3.4 M6-4 MCP 冒烟（live 守护进程）

- 用 stdio 驱动 `live-bin/maa-mcp.exe --home maa-home-live`：`initialize` 成功；`tools/list` 返回 19 个工具，包含 8 个 `maa_battle_*`；
- `maa_battle_status {action:list}` → `ok=true`，列出 13 个会话；`maa_battle_status {action:snapshots, battle_id:b_8b442…, kind:periodic}` → `ok=true, count=3, kinds=periodic,periodic,periodic`；`maa_battle_status {action:status, battle_id:b_1e72…}` → `state=ended, error.code=PAUSE_UNCONFIRMED`。

### 3.5 收尾

- 游戏已退出所有测试战斗并回到 133 账号主界面（UID 594216210，理智 407/163），未使用理智药/源石；无活动战斗会话；`device.lease=null`、队列为空；守护进程运行 new build，core-host 存活并可被普通 Job 使用。

## 4. 测试

- `cargo test --workspace`（默认并行，验证 M6-3 锁）：**103 passed / 0 failed**（EXIT=0；agentd integration 12 项在默认并行下 88s 全部通过，ocr_real_frame 1 项通过）。
- 新增/更新的测试：agentd lib 38（+6：周期采样预算优先与 gap、未知字段不补旧值、pause_unconfirmed 边界、并发请求与提前暂停、版本化 profile 拒绝、store 快照时间线/裁剪）；battle-runtime 22、battle-vision 10、core-adapter 2、agent-protocol 4、agent-knowledge 8、agent-cli 5、agent-mcp 1（battle 工具 schema/无像素检查）、agentd integration 12（+1：snapshots 路由/错误富化/令牌作用域）、ocr_real_frame 1。

## 5. 遗留（明确未做）

- M4-5 连续自动模式已由后续 [p2-m4-5-record.md](p2-m4-5-record.md) 补完（默认关闭、单独策略开关、无隐式恢复）。
- 干员位置/血量比例/技能状态/再部署倒计时、敌人位置/血量/跨帧轨迹均未识别，保持 unresolved；需要新 CV 组件与真实帧夹具精度验证。
- 标定仍只支持 1280×720、1-7、第二编队 12 卡、红为卡序 0；其他关卡/分辨率/编队明确拒绝（CALIBRATION_INVALID），不是通用解。
- 故障演练只做了单次受控真机演练（杀守护进程/杀 core-host 各一次）与 fake/集成测试；上线前如需更高置信度应扩充故障注入。
