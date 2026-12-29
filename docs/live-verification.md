# 真实环境验证记录（2026-12-29，Asia/Shanghai）

本次实现以离线测试为主（见 README 的“测试”）。在确认满足约束后，额外做了一次最小真实设备验证；记录如下，供复现和审阅。

## 约束确认

- 模拟器空闲：开始前检查无 `maa`、无自动化脚本/会话在操作模拟器；仅 MuMu 客户端/实例与 ADB server 在运行。
- 账号：测试期间把游戏账号切换到 **133** 开头的登录名 `133****0367`（UID 594216210，已用主界面截图确认 ID 与玩家名 infnight）；未在 182 账号上做任何消耗资源的操作（182 仅作为最终恢复目标）。
- 未修改原始内容：`D:\Software\maacli_webgpu` 下的 `maa-cli` 源码、`maa_auto` 脚本/配置/日志均只读；测试产生的数据全部在本工作区的 `maa-home/`（已 gitignore）。
- 结束时：切回原账号 `182****2811`（UID 097315218，截图确认等级 85、理智 203/205），停止本项目的守护进程与 core-host（无残留 `maa*` 进程），模拟器保持运行；`maa-home` 配置恢复为中性的 `account_name=null`。

## 被测配置

```text
MAA_HOME = E:\project\maa_for_AI\maa-home
source   = D:\Software\maacli_webgpu\maa_auto\data  (运行 setup 时复制，未改动源)
core     = MaaCore v6.23.1-alpha.1.d012.g38058279cc
resource = last_updated 2026-11-22 11:43:00.000, 内容指纹 36d6dba3ecb5（533 关卡 / 1439 干员 / 491 物品 / 4369 地图文件）
OCR      = Windows.Media.Ocr（zh-Hans-CN，CPU 后端；gpu_mode=cpu；min_confidence=0.75）
设备     = MuMu (D:\Software\MuMu\MuMuPlayer\nx_device\15.0\shell\adb.exe), 127.0.0.1:16384, touch_mode=minitouch, AdbLite=true
```

## Setup / doctor

- `setup --source ... --gpu cpu --port 17890` 复制 308 个 lib 文件（291,242,624 字节）与 9616 个 resource 文件（273,822,118 字节），生成 `lock.json`、`config/agentd.json`、`config/auth.json`、`config/ocr.ps1`；守护进程启动并 `ready=true`。
- 真实环境首次发现并修复的问题（均已包含在最终代码与单元/集成测试中）：
  1. `libloading::Library::new` 默认以 flags=0 调用 `LoadLibraryExW`，在 `MAA_HOME/data/core/lib` 下报 126（找不到依赖）。改为 `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS` 后 `maa-core-host probe` 正常返回版本。
  2. `AsstSetInstanceOption` 的触摸模式需要 MaaCore 的小写枚举值：`MiniTouch` 被拒绝；已在 core-host 归一化为 `minitouch`（并兼容用户习惯写法），默认配置改为 `minitouch`。
  3. 实例/静态选项的布尔值需要 `"1"/"0"`（maa-cli 的 `ToCString for bool` 也是），传 `"true"/"false"` 会被 MaaCore 拒绝；已改为 `"1"/"0"`。
  4. 真实 133 账号主界面理智为 **455/163**（当前值可超过显示上限，属于新手/溢出场景），Windows OCR 把大数字读成 `0455`（“+”图标粘成前导 0）。读取器现在允许 4 位数字（按数值解析，忽略前导 0），并接受 `cur > max` 的溢出理智（最多 `max*10` 或 `max+1000` 以内），同时把置信度从 0.82 乘 0.95 降为 0.779；`fight` 预检在置信度低于 `ocr.min_confidence`（默认 0.75）时拒绝花费资源。
  5. 真实 PRTS+ 作业 `prtsplus_93048.json` 的关卡 `camp_r_04` 不在 `stages.json`（仅活动/剿灭/新手关），但存在于 `Arknights-Tile-Pos`。知识层新增 `find_stage`：先查 `stages.json`，否则按 Tile-Pos 文件名前缀解析（`code=汐斯塔`、`name=潮没海滨`、12×9、`ap_cost=null`）；`info stage/map`、`fight` 与 `copilot` 预检都使用它，`stage_unknown` 不再误报。

## 真实作业（133 账号）

| 项目 | 作业 ID | 结果 |
| --- | --- | --- |
| 日常 `startup` 步骤（切到 133） | `j_0187050d2fc24617b610ccda653237a8` | succeeded，77,168 ms，1/1 步完成；MaaCore 日志 `AccountSwitchTask account_name=133****0367`（00:31:13）后 `AllTasksCompleted` |
| `observe` | `j_c95bdf98aa6b45ba9478aa72a22cb0a0` | succeeded；`screen=main (0.95)`；`sanity=455/163`（置信度 0.779，enabled 4-digit/overflow 修正后）；`unresolved=[]` |
| `fight --stage 1-7 --runs 1 --max-medicine 0 --max-originite 0` | `j_f01d349fdef8437e890c1690f04625be` | **succeeded**；预检首帧 screen=unknown → 先跑 StartUp 回主界面（`navigated_home_first=true`）→ 读到理智 455/163（conf 0.779）→ Fight；`StageDrops` 回调 1 次 → `verified_runs=1/requested_runs=1`；`FightTimes`: `[{sanity_cost:6, series:1, times_finished:0}, {finished:true, times_finished:1}]`；`SanityBeforeStage`: 455→449（max 163），与单次消耗 6 一致；掉落 `{固源岩:1, 基础作战记录:2, 声望:72, 赤金:1, 龙门币:72}`；3 个 Artifact（预检/战后截图等）。`sanity_after` 为 null（战后界面非主界面，未强行导航读取，属设计允许的 unknown）。 |
| `run roster`（OperBox） | `j_13d2e8f4ca2846e7bb235cf6160de13b` | succeeded，`count=14`，`observed_at=2026-12-28T16:43:13.938Z`；`GET /v1/roster` 返回 14 名干员（含等级/精英化/技能等级）|
| `copilot --plan prtsplus_93048.json --dry-run` | （dry-run 作业） | succeeded；`stage=camp_r_04` → `stage_code=汐斯塔`；`roster_count=14`；`ready=false`；修复 Tile-Pos 后仅剩 11 个 `operator_missing` 缺口 + `GROUPS_NEED_UI` 警告；未连接设备、未进入战斗 |
| 切回 182 的 `startup` | `j_51b717228a0e4e399e1e811108118fe8` | succeeded；MaaCore 日志 `AccountSwitchTask account_name=182****2811`（00:47:35）；主界面截图确认 `ID: 097315218` |

另外做了 MCP 冒烟：`initialize` → `tools/list`（11 个工具）→ `maa_status`（daemon/ready/queue）→ `maa_info(map AP-5)`（width=10, height=8, starts=6）→ `maa_job(list)` 均成功；`maa-mcp` 工具输出为与 CLI 一致的 `{ok,data,meta}` 信封。

## 未在真实环境验证的部分

- 真实设备上的 `daily` 全步骤（recruit/infrast/mall/award）、`recruit`、`copilot` 非 dry-run 执行、取消/超时/崩溃恢复（这些路径由 mock-core-host 集成测试覆盖协议与状态机，但未在真实 MaaCore 上逐一触发）。
- 多账号同时使用、MuMu 自动启动/关闭（第一轮时未实现；后续已实现 Device Supervisor，并在离线集成测试中用 `fake-mumu-manager` 覆盖，真实设备启动/关闭见第四轮“未验证”清单）、WebGPU/DirectML 后端在真实设备上的选择与回退（第一轮只验证了 CPU OCR；`--gpu auto` 逻辑为初始化失败才回退，日志观察 `ocr_verified` 可能为 false）。

## 本地证据位置（均在 gitignore 的 maa-home 下）

- `maa-home/artifacts/_uid-check.png` / `_uid-check-182.png`：133 与 182 主界面截图（UID 可见）
- `maa-home/artifacts/j_f01d349fdef8437e890c1690f04625be/`：真实 fight 作业的 3 个 Artifact（PNG）
- `maa-home/artifacts/j_13d2e8f4ca2846e7bb235cf6160de13b/`：OperBox 原始回调 JSON
- `maa-home/state/core/debug/asst.log`：真实 MaaCore 日志
- `maa-home/verification/`：`live-fight-result.json`、`live-roster-result.json`、`live-copilot-dryrun-result.json`、`live-restore-result.json`
- `maa-home/state/maa.db`：全部作业/事件/事实/roster 记录

---

## 第二轮：真实设备复测（subagent live133tester，12:47–13:05）

这次用独立子智能体在隔离的 `maa-home-live` + `live-bin`（当时 00:47 版二进制）上执行；原始文件未改动。

### 过程与发现

1. 模拟器由旧 `mumu_ctl.ps1 -Action start` 拉起（从关闭状态冷启动），daemon/home 启动正常，`doctor` 通过。
2. 切到 133：`run daily --steps startup`（`j_cda7a6b40ebf40288966a4af52dbcfba`）。MaaCore 在 12:50:39 成功完成 `AccountSwitchTask account_name=133****0367`，12:53:00 截图确认主界面 `infnight / ID: 594216210 / 理智 449/163`；但同一 StartUp 任务随后点击了 `TodaysSupplies`（“今日配给”，(1093,105)）与两次 `CloseAnno`（右上角 (1216,88)/(1213,79)），落到“累计签到活动”页面（无右上角关闭按钮），之后等待主界面识别 50 次耗尽，于 12:58:14 以 `TASK_FAILED`（耗时 619s）结束。
   - 这是 **MaaCore StartUp 任务/资源在特定活动页上的行为**，不是我们控制面的错误：工作流如实返回了失败（`ProcessTask StartUp 重试 50 次耗尽`），没有把账号切换成功当成整体成功。
   - 用一次 `adb shell input keyevent 4`（返回键）即可从该活动页回到主界面（13:01 截图确认 133 主界面/理智 449/163）。
3. `observe`（`j_40b56670203f48d49ce1149d3eb38733`）返回 `screen=unknown (0.2)`、`facts={}`、`unresolved=[sanity:screen_not_main]`，但它自己抓到的帧（`a_263af18296ea423081efbf8f62a5f747`）**肉眼就是主界面**。
   - 根因：Windows OCR 对该复杂/半透明主界面做整帧识别只返回了一行乱码（`产 ） 氐 员 寻 市`）；对理智裁剪区 `(660,120,280,220)×4` 却能读出 `0449`（前导 0）与 `理智 / 163`。旧读取器只凭整帧关键词做屏幕分类，于是把主界面判成 unknown。
   - 修复（已进入代码与回归测试）：读取器同一次 OCR 助手调用增加右侧菜单/卡片区域 `(640,80,640,560)×2` 的裁剪，分类综合“整帧关键词 + 菜单区关键词 + 合法理智读数本身”；合法的 `当前/上限` 读数直接作为主界面强证据（无关键词时 confidence 0.9）。新增真实帧回归夹具 `crates/agentd/tests/fixtures/main_133_1301.png` 与测试 `crates/agentd/tests/ocr_real_frame.rs`（断言 `main`、`449/163`、`unresolved=[]`）。
   - 同时发现并修复：`ensure_ocr_script` 过去只在 `config/ocr.ps1` 缺失时写入，升级后的多 crop 解析等修复到不了已有部署；现在默认托管的 `config/ocr.ps1` 每次守护进程启动都会与内嵌脚本比对并在内容不同时刷新（自定义绝对路径仅缺失时创建）。
4. 按子智能体约定，observe 未解析时不进入战斗；子智能体用 `live2-133-startup/asst.log` 等保留证据，随后把账号切回 182（`live2-182-restore.json`，13:05 截图确认 UID 097315218），关闭 daemon、MuMu 进程并收尾。
5. 本轮之后新增/改进（13:00–13:06，离线测试通过）：`fight` 预检在理智不可读时**先调用 `AsstBackToHome`**、再回退 StartUp（避免直接触发 StartUp 的 TodaysSupplies/CloseAnno 卡死路径）；Device Supervisor（MuMu 客户端/实例启动与 owned 停止）；Device/Wiki/远程 PRTS+ 作业/后端失败记忆/Artifact 保留期/daemon breakaway 启动。真实设备复测见下一节（第三轮）。

### 本轮证据（`maa-home-live/verification/`）

- `live2-133-startup.json`、`live2-133-startup-asst.log`、`live2-133-startup-fail-screen.png`、`live2-133-startup-poll2.png`（12:53 主界面 133 截图）
- `live2-observe-1.json`、`live2-observe-1-screen.png`（13:01 真实问题帧，已复制为回归夹具）
- `live2-nav-0-current.png`、`live2-nav-1-after-back.png`（返回键前后）
- `live2-182-restore.json`、`live2-182-restore-final.png`（恢复 182 截图）

另外在 13:00 左右用主 `maa-home`（CPU OCR，不接触设备）验证了新特性：

- `maa-agent knowledge import-wiki docs/wiki-snapshot-example.json` 后 `info guide AP-5` 成功返回 `trust=untrusted_data` 的摘录与来源；
- `run copilot --plan 93048 --dry-run --wait 40`：首次发现 PRTS+ API 返回 `{status_code:200,data:{content:"<plan json 字符串>",uploader,…}}` 信封，修复为解包 `content` 后重测成功：`plan_url=https://prts.maa.plus/copilot/get/93048`、`stage=camp_r_04 → 汐斯塔`、`plan_meta.author=魔道孑然`、`roster_count=14`、`gaps` 仅 `operator_missing`（11 个）、`ready=false`；缓存写入 `maa-home/knowledge/copilot/cache_id_93048.json`。
- `daemon reset-backends`、`device status`（未配置时 configured=false）可用。

---

## 第三轮：真实打关（subagent live133tester2，13:07–13:43）

本轮 live-bin 为 13:06 构建（已含 observe 分类修复、menu/UID 裁剪、`back_to_home` 先行的 fight 预检、Device Supervisor 等；**尚未**包含后续的登录账号守卫、连战统计修复、StageNavigationTask 分类、TR 关卡索引修复）。按要求先用旧 `mumu_ctl.ps1 -Action start` 冷启动 MuMu（13:07，原状态为模拟器关闭），daemon 以 managed background 运行于 `maa-home-live`（端口 17891），`doctor --quiet` 通过。

### 账号与 StartUp

- 切换前截图（13:11）：标题界面显示 `182****2811 / ID 097315218`，确认原账号为 182。
- `daily --steps startup` 作业 `j_db32b597d9da4e14b46bb3b068e22999`：**succeeded，172.0s**，未再卡在活动页；但作业结束后的两张截图仍是 182 主界面（`infnight / ID 097315218 / LV85 / 理智 79/205`）。asst.log：13:12:18 `AccountSwitchTask` 进入并识别出 182 与 133，13:12:28 点击 `133****0367` 并点登录；随后 `StartToWakeUpOCR` 在 13:12:42 再识别 133 并点登录、13:12:51 又识别到 `182****2811` 并再次点登录，最终登录回 182。
- 结论：这是 **MaaCore StartUp 的账号切换误登录**（作业回调成功 ≠ 目标账号就绪）。为此新增可选 `expected_account_uid` 账号守卫（见 README）：`observe` 读取主界面左下角 UID（裁剪 `(30,415,160,28)×10`，真实帧读出 `ID: 594216210`），`daily` 在 startup 之后与所有写工作流在花费前核对，不一致/读不到返回 `LOGIN_REQUIRED` 并停止。该守卫在第四轮用真实设备验证。
- 子智能体用 adb 手动完成切换：设置 → 账号登出 → 标题界面账号管理 → 选 133 → 登录（第一次登录 30s 后回退 182 的弹窗，第二次成功）；13:20 主界面截图确认 `infnight / ID: 594216210 / LV4 / 理智 449/163`。

### 作业结果

| 阶段 | job_id | 终态 | 关键数据 |
| --- | --- | --- | --- |
| observe | `j_78c45b080bb24393b00c79a473067d5b` | succeeded 12.7s | `screen=main (0.95)`、`sanity=449/163`（conf 0.779）、`unresolved=[]` —— 确认第二轮的分类修复在真实 133 主界面有效 |
| 1-7 ×2 | `j_a8f422261e5f4dd787fa561ace2ca232` | **partial**（TASK_INCOMPLETE 1/2），208.9s | 实际打完了 2 次：`FightTimes=[{sanity_cost:12,series:2,times_finished:0},{finished:true,times_finished:2}]`；`SanityBeforeStage` 449→437（−12=2×6）；drops `{代糖:1, 固源岩:2, 基础作战记录:2, 声望:144, 龙门币:144}`（一次 `StageDrops`，整批聚合）。根因：我们曾把 StageDrops 次数当战斗次数。**已修复**：`verified_runs` 以 `FightTimes.times_finished` 为主、StageDrops 回调次数只作为 `stage_drop_reports`/无 times_finished 时的回退；outcome 增加 `verified_runs_source`。mock 改为发送连战聚合形态并有测试断言 `verified_runs=2, verified_runs_source=fight_times.times_finished, stage_drop_reports=1`（已离线通过）。 |
| AP-5 (fallback 1-7) ×1 | `j_d44fd349983244d1a165815e933abf6b` | **failed**（TASK_FAILED / StageNavigationTask），119.4s | 当日 AP-5 未开放（游戏停在“物资筹备”，仅见 AP-1），MaaCore 在 `StageNavigationTask` 重试耗尽、`SubTaskError subtask=StageNavigationTask`，没有 `not open/CheckStageValid` 文本；旧分类未映射为 `STAGE_UNAVAILABLE`，所以显式 fallback 未触发；`sanity_before=437`、`sanity_before_stage=[]`、未扣理智。**已修复**：`StageNavigationTask` 失败归为 `STAGE_UNAVAILABLE`，显式 fallback 会触发；mock 改成同样形态并离线测试通过。 |
| 1-6 ×1 | `j_6ff3ca69afd64371b4963324e1eb9aa4` | succeeded 297.0s | requested=1 verified=1；`FightTimes=[{sanity_cost:6,series:1,times_finished:0},{finished:true,times_finished:1}]`；`SanityBeforeStage` 437→431（−6）；drops `{双酮:1, 基础作战记录:1, 声望:72, 龙门币:72}`；无理智药/源石 |
| TR-11 ×1 | `j_25683a8d5065498fa6f2ffcdf8b5f9dd` | failed（预检） | 旧构建的 `STAGE_UNAVAILABLE：关卡 TR-11 不在本机索引中`，1ms、无设备动作、未扣理智。根因：`stages.json` 无 TR 教程关（但 Tile-Pos 有 `tr_11-…json`、`code=TR-11`），旧 `find_stage` 只支持按 stageId 查询。**已修复**：`find_stage` 在 stages.json 未命中时按 `code→stageId` 约定（`TR-11 → tr_11`，`-`→`_` 小写）查 Tile-Pos，并校验文件内 `code` 确实匹配；新增夹具 `tr_11-…json` 与知识测试（`info stage/map TR-11` 与 `find_stage("TR-11")` 通过）。显式 `--runs N` 仍是必需的（ap_cost 未知）。 |
| copilot dry-run | `j_0a9f0e2e38954fbc8b75cd5ae0698745` | succeeded | `executed=false, ready=false, roster_count=0`、`gaps=[roster_missing]`、`warnings=[ROSTER_MISSING, GROUPS_NEED_UI]`，未触设备 |
| roster --refresh | `j_e317c00655fe478c81bc1f8382bb9dcb` | succeeded 79.7s | OperBox `count=14`，source=OperBox；停在干员列表后已回主界面 |

理智汇总：449 → 431（1-7×2 消耗 12；AP-5 失败 0；1-6×1 消耗 6）；无理智药/源石。

### 本轮观察到的其它问题（记录，不阻塞）

- 三场 fight 的 `outcome.sanity_after`/`sanity_change` 仍为 null：战后停在关卡结算/关卡页，最佳努力的 observe 只读不导航，读不到主界面理智；变化由 `sanity_before_stage`（MaaCore 回调）与战后下一次 preflight observe 反映。这是“读不到就是未知”的设计取舍。
- `TR-11` 是带剧情/教学的战斗：第四轮用新构建已能在预检通过并进入战斗，但 MAA 的 Fight 流程不会跳过教学对话/完成教学引导，约 4 分钟停留在 `Fight@PRTS3` 循环；用 `job cancel` 取消成功（状态 cancelled，`sanity_cost_series=0`、无扣理智）。教学关建议手动操作或不要交给 Fight 工作流。
- 结束时（13:39–13:40）daemon 已停、无 maa* 进程；按用户最新指示保留 133 登录与模拟器/adb 运行（未恢复 182）。Lead 随后在同一 live-home 启动第四轮（新构建）验证修复。

证据：`maa-home-live/verification/live3-*.json` / `live3-*.png` / `live3-133-startup-asst.log`、`live3-29-final-133-main.png`。

---

## 第四轮：修复验证与账号守卫（Lead，13:40–14:12）

本轮在同一 `maa-home-live`（端口 17891）用修复后的 `live-bin` 实机验证；`account_name=133****0367`、`expected_account_uid=594216210`。133 全程保持登录，未恢复 182；只停止/重启本工程的 `maa*` 进程，MuMu 与 adb 保持运行。13:37 构建验证账号守卫、连战统计、关卡降级与 TR 索引；期间发现并修复 `AsstStart` 竞态，13:58 重新构建后复测。

### 账号守卫与最终只读状态

- 正向：`observe` `j_e9c383048dd24b87858bb0faeaf5026d` succeeded，`screen=main (0.95)`、`sanity=431/163`、`account_uid=594216210`、`outcome.account_matches=true`。
- 负向：临时将 `expected_account_uid` 改为 `097315218` 并重启 daemon；`fight 1-7 ×1` `j_a484d408df424b249508eea7a4e9c34e` 在预检被拒绝：`LOGIN_REQUIRED`，`details={expected_uid:097315218, observed_uid:594216210}`，`outcome={}`，无理智消耗。截图 `live5-05-after-guard-reject.png` 仍为 133 主界面、理智 407/163。
- 恢复 `expected_account_uid=594216210` 后：`observe` `j_f60363931fce4526ace511b0dcf49205` succeeded，`screen=main (0.95)`、`sanity=407/163`（confidence 0.779，method=windows_ocr）、`account_uid=594216210`、`resolved=[account_uid,sanity]`、`unresolved=[]`。
- 记录：MaaCore `AccountSwitchTask/StartUp` 的成功回调不等于目标账号就绪（第三轮实测），因此需要固定账号的部署建议配置 `expected_account_uid`；该守卫只读核对、不自动换号。

### 连战完成校验修复（1-7 ×2）

- `j_87fde960ab4841a099e3c6d4f014eac2`：succeeded；`requested_runs=2`、`verified_runs=2`、`verified_runs_source=fight_times.times_finished`、`stage_drop_reports=1`；`fight_times=[{sanity_cost:12,series:2,times_finished:0},{finished:true,times_finished:2}]`；`sanity_before=431`、`SanityBeforeStage` 431→419（−12）；`drops={固源岩:3, 基础作战记录:4, 声望:144, 赤金:1, 龙门币:144}`；无理智药/源石。
- 修复内容：连战只发一条聚合 `StageDrops`，`verified_runs` 改为优先取 `FightTimes.times_finished`，`StageDrops` 次数记为 `stage_drop_reports` 并作为无 `FightTimes` 时的回退；`outcome.verified_runs_source` 申明来源。第三轮 1-7 ×2 的误报 partial 由此消除。

### TR-11 教程关

- `j_14046f5cade54b38b6a990a2374bf373`（`fight --stage TR-11 --runs 1`）：新索引修复后预检通过（`fight_times` 开始回传 `sanity_cost=0, series=1`，无理智消耗），但 MaaCore `Fight` 不会推进/跳过 TR-11 的强制教学对话，约 4 分钟停留在 `Fight@PRTS3` 循环，无完成回调。`job cancel` 成功：`status=cancelled`、`verified_runs=0`、`sanity_before=431`、`stage_used=TR-11`；取消后队列 0/0、core 仍存活。
- 手动 adb 跳过教学（“跳过”→确认）、进入战斗后返回退出，逐页点完结算/加载，用主界面图标→首页回到 133 主界面（截图确认 UID 594216210、理智 431/163）。
- 结论：TR 教程关可通过 `info stage/map` 离线查询，但 `fight` 工作流不适合教学关（需要显式 `runs`，且不会处理教学脚本/对话）；当前作为已知限制记录。普通关卡（1-7、1-6 等）不受影响。

### AP-5 不可用降级与 `AsstStart` 竞态（本轮发现的最严重问题）

- 13:37 构建的 `fight --stage AP-5 --fallback 1-7 --runs 1` `j_208b5b2d17b448ea83e17004d5449bb7`：预检先 `back_to_home`（`method=back_to_home`，因画面不可读）再 `StartUp` 回到主界面，读得理智 419；第一次 AP-5 触发 `StageNavigationTask` 失败，控制面正确归类 `STAGE_UNAVAILABLE`，记录 `fallback {from:AP-5,to:1-7,reason:STAGE_UNAVAILABLE}` 并提交第二次任务（`attempts=2`、`stage_used=1-7`）。
- **但作业最终 failed（STAGE_UNAVAILABLE，“AsstStart 失败”）**。asst.log：13:54:17.664 第一次任务 `TaskChainError` + `AllTasksCompleted`；降级提交发生在 13:54:17.667（3ms 后），MaaCore 仍处于上一轮收尾，`AsstStart` 返回 0；随后 core 的旧运行循环自动接起了已追加的任务（`append_task task_id: 5` 13:54:17.667，`TaskChainStart taskid:5` 13:54:18.164）。该任务变成无作业归属的“失控任务”，仍实际运行：13:56:46 产出 `StageDrops`，13:57:10 `FightTimes {finished:true, times_finished:1}`，13:57:11 `TaskChainCompleted/AllTasksCompleted`；理智 419→413。daemon 当时队列 0/0、无 lease，无法核对或取回该结果。
- 修复：`core-host` 提交任务前先等 `AsstRunning==0`（最多 3 秒，超时返回可重试的 `CORE_UNAVAILABLE`，不再往运行中的 core 追加）；追加后若 `AsstStart` 返回失败，最多 3 秒内轮询 `AsstRunning`（视为已启动）并重试 `AsstStart`；仍失败则调用 `AsstStop` 并报错。`fight` 在降级重提交前额外等待 300ms，避免与刚结束的任务同毫秒。13:58 release 重新构建并替换 `live-bin`。
- 复测 `j_0c7b62c0a00144e2829d90b0f0583523`：**succeeded**，`attempts=2`、`stage_used=1-7`、`fallback_used={from:AP-5,to:1-7,reason:STAGE_UNAVAILABLE,source:core_callback}`、`verified_runs=1/1`、`verified_runs_source=fight_times.times_finished`、`stage_drop_reports=1`、`fight_times=[{sanity_cost:6,series:1,times_finished:0},{finished:true,times_finished:1}]`、`sanity_before=413`、`SanityBeforeStage` 413→407（−6）、`drops={固源岩:1,基础作战记录:1,声望:72,龙门币:72}`、`account_uid=594216210`。asst.log 中降级任务的 `append_task` 为 14:02:19.049、`TaskChainStart` 14:02:19.052，完成后正常 `TaskChainCompleted`；无二次 `TaskChainError`、无失控任务。

### 本轮结论与最终状态

- 实机确认修复：连战聚合掉落下 `verified_runs` 口径、`StageNavigationTask→STAGE_UNAVAILABLE` 触发显式 fallback、TR 代码索引、账号守卫正向与负向、`AsstStart` 竞态与降级复测。
- 未在真实设备验证：`recruit`、`daily` 其它步骤、`copilot` 非 dry-run、真实超时/崩溃路径、Device Supervisor 真实启动/关闭（仍由 `fake-mumu-manager` 的离线集成测试覆盖）。
- 结束时（14:12）：本工程 `maa-agentd`/`maa-core-host` 已停止且无 `maa*` 残留；MuMu 与 adb 保持运行，**133 仍登录**（UID 594216210、理智 407/163）。`live-home` 配置保持 `account_name=133****0367`、`expected_account_uid=594216210`。
- 证据：`maa-home-live/verification/live4-*.json|png`、`live5-*.json|png`；核心日志 `maa-home-live/state/core/debug/asst.log`。

