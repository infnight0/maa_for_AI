# P2 M4 规则计划实现记录（2026-12-29，Asia/Shanghai）

关联规划：[p2-manual-battle-plan.md](p2-manual-battle-plan.md)。本轮完成 M4-1/M4-2/M4-3/M4-4/M4-6：计划生命周期、真实能力预检、显式 `advance` 窗口内的规则求值/执行/失败处理、fake BattleIo/vision 测试，以及 1-7 真机一次“规则触发单个已标定部署”。**M4-5 连续自动模式未实现且未启用**；M5/M6 仍未开始。

## 1. 实现范围

### 1.1 `battle-runtime`（无 I/O）

- 新增 `plan` 模块：
  - `precheck_plan(plan, caps)`：先调用原有 `validate_plan`，再按**当前会话能力/标定**逐条规则输出 `supported` 与 `reasons`（`code/kind/name/path/rule_id/reason`）。运行时可求值条件仅 `dp_gte`、`kills_gte`、`elapsed_ms_gte`、`action_completed`；可执行动作仅 `deploy` 且 operator/tile/direction 必须匹配 `battle.deploy_profile`。`wave_gte`、`unit_ready`、`unit_hp_ratio_lt/gt`、`unit_skill_ready`、`unit_redeploy_ms_lte` 和 `skill`/`retreat`/`set_speed` 一律 `CAPABILITY_UNAVAILABLE`；schema 错误、`action_completed` 引用本计划外/自身的规则为 `PLAN_REJECTED`。
  - `PlanRuntime`：确定性三值求值（True/False/Unknown），组合器 `all/any/not` 保持 Kleene 逻辑（`not(unknown)=unknown`）；未知读数不计为 true 也不计为 false，单独累计 `unknown_count`。
  - 时间基准：`active_ms` = **本次计划生效后累计未暂停运行活动时间**（不是游戏时间，也不是墙钟时间）。`deadline_ms`、`cooldown_ms`、`next_eligible_ms` 都以此为单位；暂停时间不累加。
  - 语义约定：`max_fires` 缺省为 1；`once=true` 等价 `max_fires=1`（与 `max_fires>1` 冲突由 schema 校验拒绝）；触发（派发）即 `fires+1`，验证成功后 `complete_count+1`、记录 `completed` 规则 id、按 `cooldown_ms` 计算下一次可触发时间，达到 `max_fires` 进入 `exhausted`。`required` 只约束 `deadline_ms` 到期且从未触发的情况：该情况返回 `RequiredTimeout` 并 halted；可选规则到期进入 `not_triggered`；已触发过的规则到期只进入 `expired`、不报错。任何动作失败 `fail_rule` 立即 halted，后续规则不再触发，已失败规则不重试。
  - 非 Running 帧（暂停/未知/结算）仍可推进 deadline/超时判定，但 `allow_action=false` 只累计 `blocked_count`，不会派发动作。
- 单元测试从 11 增至 22（新增 11 个规则引擎/预检测试）。

### 1.2 `agentd`（BattleManager）

- **BattleIo 抽象**：`capture_png / read_ocr / click / swipe` 四个内部原语。生产实现 `RealBattleIo` 包装 core-host 截图/点击/滑动与常驻 OCR 助手，行为与 M3 一致；离线测试注入 `FakeIo`（脚本化帧、点击/滑动记录、可注入失败）。像素坐标仍然只存在于守护进程配置，HTTP/CLI/计划文档不暴露坐标。
- **计划生命周期** `POST /v1/battles/{id}/plan`：
  - 请求体 `{"plan": {battle-plan.v1...}, "command_id": 可选}` 设置/替换；`{"plan": null}` 或 `{"cancel": true}` 取消；两者同时提供或既没有 plan 也没有 cancel 返回 `INVALID_PARAMS`。
  - 仅 `paused` 且 `pause_verified=true` 可设置/替换/取消；推进中返回 `CONTROL_BUSY`（actor 还会在推进循环内对并发 `/plan` 请求直接拒绝）；`needs_attention`/`pause_unconfirmed` 等返回 `BATTLE_NOT_PAUSED`。
  - 预检失败不改变计划与 `plan_version`，返回 `PLAN_REJECTED`（schema/引用）或 `CAPABILITY_UNAVAILABLE`（当前会话能力/标定不支持），错误 `details.precheck.rules` 给出每条规则的原因；事件记录 `plan_rejected`。
  - 成功时通过 `Trigger::ModifyPlan` 使 `plan_version+1`，保存 `plan_hash`（规范化 JSON 的 SHA-256）、预检结果与事件 `plan_set`；取消保存 `plan_cleared` 并清空计划（同样递增版本）。计划不会启动推进。可选 `command_id` 使用 `battle_commands` 表做幂等（同 id 同计划重放、同 id 不同计划 `IDEMPOTENCY_CONFLICT`）。
  - 会话视图与持久化的 `battles.session` 增加 `plan` 摘要（版本、哈希、`active_ms`、halted、completed、各规则状态与 trigger/complete/unknown/expire/false/blocked 计数）。
- **advance 窗口内的求值闭环**（`run_advance_window`）：
  - 先执行暂停中人工排队的语义动作（FIFO，保持 M3 行为）；之后若计划存在且未 halted 且仍有 open 规则，按“新截图 → OCR → vision → 三值求值”循环，一次只派发一个动作，动作验证完成前不会再次求值。
  - 仅在最新帧 `mode=running` 时允许派发；条件为 Unknown（如费用读不出导致 mode=unknown）时不触发并等待下一次采样。
  - 规则触发的 `deploy` 再次核对当前 `battle.deploy_profile`（operator/tile/direction）并重新构造动作；`execute_deploy` 在发送任何输入前对最新帧做费用复核（读不到或低于 `min_dp` 直接按 `ACTION_NOT_VERIFIED` 失败，未发输入）。随后复用 M3 已验证的“卡片→目标格”拖拽、方向界面确认、格子→方向拖拽、落地/费用变化确认链。
  - 动作失败（含方向界面未确认、落地费用未变化）或 required 超时：停止后续规则，计划 halted，先点击暂停并用新帧确认暂停，再返回 `ACTION_NOT_VERIFIED`/`TRIGGER_TIMEOUT`、会话进入 `needs_attention`（`pause_verified=true`）；不自动重试已发出的拖拽，ack 后 halted 计划也不会继续触发。
  - `active_ms` 只在本窗口结束时（暂停点击之后、等待暂停确认之前）累加窗口内实际活动时长；等待暂停确认的墙钟时间不计入。
  - `advance` 报告新增 `advance.plan` 摘要；事件新增 `plan_rule_fired`、`plan_rule_completed`、`plan_rule_timeout`、`plan_action_failed`、`plan_rules_summary`（每窗口汇总各规则的触发/过期/未知计数）。
- HTTP/能力清单/CLI：`/v1/capabilities` 的 battle 部分新增 `plan` 说明、`PLAN_REJECTED` 错误码与 `/plan` 端点；CLI 新增 `battle plan --file FILE [--command-id]`、`battle clear-plan [--command-id]`；`validate-battle-plan` 增加离线 M4 预检输出（无会话标定时会标注 deploy 需会话 profile）。

### 1.3 明确未做 / 偏离规划的可选项

- M4-5 连续自动模式未实现：没有开启 `AutoRunning` 的策略开关或入口，所有规则只在显式 `advance` 窗口内求值。
- `max_fires` 缺省为 1（规划只要求定义时间基准/语义，本文采用更保守的默认值）。
- `action_completed` 仅接受同一计划内的规则 id（人工动作 id 是运行时随机生成的 `ba_*`，计划作者无法预先引用）；人工排队动作验证完成后，其 `action_id` 也会记入 completed（供调试但不作为预检可引用目标）。
- 人工排队动作失败不会永久 halt 计划（计划本身未失败）；会话仍按既有语义先暂停确认再 `needs_attention`，ack 后人工动作失败不影响计划规则此后按条件触发。
- 规则触发计数以派发时刻为准；`active_ms` 在采样周期开始时取值（低精度活动时钟），不伪称游戏时间。

## 2. 测试

- `cargo test --workspace -- --test-threads=1`：**95 passed / 0 failed**。分布：battle-runtime 22（新增 11）、battle-vision 10、agentd lib 32（新增 12 个 fake BattleIo/vision 测试；原 20）、agentd integration 11（新增 `/plan` 路由与能力清单测试 1；原 10）、agentd `ocr_real_frame` 1、core-adapter 2、agent-cli 5、agent-knowledge 8、agent-protocol 4；其余 0。
- fake BattleIo/vision 覆盖（`agentd/src/battle.rs` 的 `m4_fake_io_tests`，12 个）：
  1. `dp_gte` 达标只部署一次，费用回落后再升高（规则已 exhausted）不重复；
  2. `kills_gte` 未达阈值不触发、达标后触发一次；
  3. `elapsed_ms_gte` 只累计未暂停活动时间（暂停期间 sleep 700ms×2 不计入，跨 3 个窗口累计后触发）；
  4. 费用未知不触发且累计 `unknown_count`，后续可读并达标后触发；
  5. required 规则 `deadline_ms` 到期先停止规则并请求/确认暂停，再返回 `TRIGGER_TIMEOUT` 进入 `needs_attention`，ack 后 halted 计划不再触发；
  6. 可选规则到期记录 `not_triggered`、不失败；
  7. 动作验证失败（落地费用未变化）停止后续规则、请求并确认暂停、`ACTION_NOT_VERIFIED`，不重试；
  8. 方向界面未确认只发送第一次拖拽、之后不再输入；
  9. `/plan` 仅暂停可用；`wave_gte`/`skill`/非标定 deploy 预检 `CAPABILITY_UNAVAILABLE`，raw click `PLAN_REJECTED`；同 command_id 幂等/冲突；替换/取消/重复取消的版本行为；
  10. Advancing/PauseUnconfirmed 状态下拒绝改计划（`CONTROL_BUSY`/`BATTLE_NOT_PAUSED`）；
  11. `advance` command_id 幂等重放不重复部署；人工 deploy 排队 + 推进执行回归；
  12. 暂停状态下墙钟时间不改变 `active_ms`。

## 3. 1-7 真机验证（133 / UID 594216210，MuMu 1280×720）

环境：`maa-home-live`（端口 17891），`policy.allow_battle_manual=true`、`max_advance_ms=15000`，`battle.deploy_profile` 为 1-7 / 红 / `[6,5]` / right / `card_px=[65,650]` / `tile_px=[850,500]` / `direction_px=[990,500]` / `min_dp=7`（沿用 M3 标定）；守护进程与 `live-bin/` 四个可执行文件替换为本轮 release 构建（2026-12-29 22:14 前后）。

步骤：人工进入 1-7（第二编队 12 张卡、1X，人工确认第一张卡片为“红”，费用 7），在第 1 波后人工暂停（画面 DP 42、击杀 1/41、生命 9），然后：

1. `POST /v1/battles`（`battle attach`）：得到会话 `b_7822e7c36727439e8fdb9a365e2b79a6`，`paused` + `pause_verified=true`；首个暂停快照 `dp=42` 已读，`kills`/`speed`/`life_points` 当时为 unresolved（OCR 失败，不沿用旧值）。
2. `POST /v1/battles/{id}/plan`（`battle plan --file ... --command-id plan-live-1`）：计划版本 2，hash `9632906267083b77f153411565268d004416a30196dc1dfc2cfdff6c41833fb3`，预检 `valid=true`、规则 `deploy_red_once` supported；规则为 `when: {dp_gte: 40}`、`once: true`、`required: true`、`deadline_ms: 12000`、动作 `deploy(红,[6,5],right)`。设置计划未发送任何输入、未推进。
3. `POST /v1/battles/{id}/advance {budget_ms:9000, command_id:"adv-live-1"}`：
   - 结果 `ok=true`，`wall_ms=11333`，`requested_ms=9000`，`pause_verified=true`，`actions_executed=1`；
   - 规则在第 9 号事件 `plan_rule_fired` 触发（`dp=42`、`kills=1`、`active_ms=102`，`fires=1/max_fires=1`），`advanced_resumed` 后由第 1 个 running 帧满足 `dp_gte=40`；
   - 部署动作 `ba_5309d8c7a090432bac9015a80d47fc78`（`command_id=plan:2:deploy_red_once:1`）验证成功：`dp_before=44`、`dp_after=39`，步骤 `card_to_tile_drag (65,650→850,500)`、`direction_ui_verified`、`direction_drag (850,500→990,500)`、`deploy_verified`；验证帧 artifact `artifact://a_9661fb6a626b4fed8fda7e9c87dd998b`（snapshot `bs_156434eb14da4839b55e0996d91faf68`，seq 6，running，dp 39、kills 2）；方向界面帧 artifact `artifact://a_dadd8451b5c24e92803f7bd317b7b46e`；
   - 规则完成于 `active_ms=9615`，状态 `exhausted`、`fires=1`、`complete_count=1`、`completed=[deploy_red_once]`、`unknown_count=0`；窗口结束时 `active_ms=9724`；
   - 结束时暂停快照 artifact `artifact://a_e24a75f4513b4df2b619e9ad1a7d9d8e`（seq 7，paused，dp 41、kills 3）；
   - 事件序列：4 `plan_set`、5 `advance_started`、7 `advance_resumed`、9 `plan_rule_fired`、10 `action_started`、12/17 `input_swipe`、13–18 `deploy_step`、20 `action_completed`、21 `plan_rule_completed`、23 `plan_rules_summary`、24 `pause_requested`、26 `advance_finished`。
4. `advance {budget_ms:1500, command_id:"adv-live-2"}`：`actions_executed=0`、`wall_ms=3110`、`pause_verified=true`；`fires` 仍为 1、状态仍 `exhausted`，`active_ms` 仅从 9724 增至 11326（+1602，按窗口活动时间），证明规则耗尽后费用从 39 回升到 41/42 不再重复触发，且两窗口之间约数秒的暂停墙钟时间没有计入 `active_ms`。
5. 画面核对：`target/tmp/screen-after-live-plan.png`（未入库）显示红位于 `[6,5]` 朝右、DP 41、击杀 3/41、剩余可放置 7；之后 `battle end` 返回 `final_pause_verified=true`、`previous_state=paused`。
6. 清理：在暂停界面用“放弃行动”退出该局，结算界面显示“理智返还 6”；返回主界面核对 UID 594216210、理智 **407/163**（测试前也是 407/163，无净消耗），未使用理智药/源石；守护进程 `/v1/status` 显示 `device.lease=null`、`queue={queued:0,running:0}`，会话列表无活动会话。

说明：本轮真机只验证了“规则触发单个已标定部署”的成功路径与耗尽后不重复；超时/失败分支在 fake IO 上验证，未在真机故意制造失败。暂停时首个 attach 帧的 `kills` OCR 失败也印证了“读不到即未知、不需要的字段未知不影响 dp 条件”；触发时的运行帧 dp/kills 均可读。

## 4. 复现命令（真机）

```powershell
$maaHome='E:\project\maa_for_AI\maa-home-live'
# 人工进入 1-7（第二编队、1X、代理指挥关闭），暂停后：
.\live-bin\maa-agent.exe --home $maaHome battle attach
.\live-bin\maa-agent.exe --home $maaHome battle plan --file E:\project\maa_for_AI\target\tmp\live-plan.json --command-id plan-live-1
.\live-bin\maa-agent.exe --home $maaHome battle advance --budget-ms 9000 --command-id adv-live-1
.\live-bin\maa-agent.exe --home $maaHome battle advance --budget-ms 1500 --command-id adv-live-2
.\live-bin\maa-agent.exe --home $maaHome battle events b_7822e7c36727439e8fdb9a365e2b79a6
.\live-bin\maa-agent.exe --home $maaHome battle end
```

`live-plan.json`：

```json
{
  "schema": "battle-plan.v1",
  "description": "M4 live verification: deploy red [6,5] facing right once when DP >= 40 (explicit advance window only)",
  "meta": { "stage": "1-7", "formation": "第二编队", "note": "live M4 check 2026-12-29" },
  "rules": [
    {
      "id": "deploy_red_once", "required": true, "once": true,
      "when": { "dp_gte": 40 },
      "do": { "type": "deploy", "operator": "红", "tile": [6, 5], "direction": "right" },
      "deadline_ms": 12000, "on_fail": "pause"
    }
  ]
}
```

## 5. 后续（未做）

- M4-5 连续自动模式；M5-1 周期采样与 M5-2 快照类型/时间线；M5-3/M5-4 干员/敌人字段识别 spike；M6 故障演练、并发异常、测试稳定性、MCP 战斗工具、标定校验与文档收口。