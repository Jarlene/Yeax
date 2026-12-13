# Yeah 与 Yeax 工作流对照

2026-12-13 · [Yeah 36c26160](https://github.com/Jarlene/Yeah/tree/36c26160/crates/codegen) 对比 Yeax 4424673019 加本地未提交改动。结果不代表远程 PR 或主分支。编号沿用用户提供的 37 项顺序。

✅ 表示所列能力有实现及源码或测试证据。🟡 表示有明确行为差异。待验表示尚缺完整实测。❌ 表示未找到实现。此次复核共 28 项 ✅、8 项 🟡、1 项待验、0 项 ❌。这些数字不代表代码覆盖率。

| # | 功能模块 | Yeah | Yeax 原表 | Yeax 复核 | 证据或差异 |
|---|---|---|---|---|---|
| 1 | Rhai 脚本执行 | ✅ | 🟡 | ✅ | 当前 CLI 已执行真实 Rhai 脚本，包含暂停、恢复和嵌套计算 |
| 2 | Workflow 元数据解析 | ✅ | ✅ | ✅ | 元数据、名称匹配、阶段数量均有校验 |
| 3 | agent() | ✅ | ✅ | ✅ | 原生子线程配合模拟模型完成终态、用量和结果回传 |
| 4 | parallel() | ✅ | ✅ | ✅ | 有序收集、取消、预算释放和失败重放有测试 |
| 5 | pipeline() | ✅ | 🟡 | ✅ | 顺序传递上一步结果、原始项与索引，实测得到 [2, 4] |
| 6 | workflow() 嵌套调用 | ✅ | 🟡 | ✅ | 子脚本共享预算和日志，删除子脚本后可重放已记录调用 |
| 7 | JSON 数字参数传递 | ✅ | ❌ | ✅ | CLI 实测整数 2 加 1 得 3，小数 0.125 乘 2 得 0.25 |
| 8 | 全局操作次数限制 | ✅ | ❌ | ✅ | pipeline_stages_share_the_run_operation_limit 覆盖跨闭包累计 |
| 9 | phase() 阶段管理 | ✅ | ✅ | ✅ | 阶段事件、重放标记、面板筛选 |
| 10 | await_user() | ✅ | ✅ | ✅ | 实测 active → blocked → active → complete |
| 11 | pause() | ✅ | ✅ | ✅ | 引擎暂停、同一运行恢复及日志重放 |
| 12 | Agent Budget | ✅ | 🟡 | ✅ | 预留失败回滚、取消释放、暂停后提额，CLI 实测 5 提至 24 |
| 13 | Agent 并发限制 | ✅ | ✅ | ✅ | 子代理并发受限，工作流退出清理期间仍占运行名额 |
| 14 | 结构化输出 | ✅ | 🟡 | 🟡 | 支持 2 MiB、裸标量、最后一个 JSON 块。正则引擎与资源限制仍不同 |
| 15 | 输出失败纠正重试 | ✅ | ✅ | ✅ | 对不符合结构的结果执行一次纠正 |
| 16 | Scratch 文件 | ✅ | 🟡 | 🟡 | 路径已返回 scratch/report.txt。文件名限制及满额覆盖空文件存在差异 |
| 17 | Git Diff | ✅ | 🟡 | ✅ | 20 秒超时、256 KiB UTF-8 边界截断及提示 |
| 18 | 内置 Deep Research | ✅ | 🟡 | 待验 | 脚本一致，四阶段测试和 breadth=5 分支通过，未跑真实在线模型全流程 |
| 19 | Workflow 动态命令 | ✅ | ❌ | ✅ | 实际终端输入 /local-echo，得到 test-run |
| 20 | Workflow 目录浏览和搜索 | ✅ | 🟡 | ✅ | /workflows 可按名称、描述和路径检索，展示来源和适用条件 |
| 21 | Workflow 运行面板 | ✅ | 🟡 | ✅ | 按运行 ID 保持选择，支持阶段筛选、双击、控制和返回 |
| 22 | Subagent 列表 | ✅ | 🟡 | ✅ | 按阶段查看，合并独立子代理时去重 |
| 23 | Subagent 实时活动 | ✅ | ❌ | ✅ | 事件更新活动，运行中的全屏记录每 2 秒刷新最近 100 条 |
| 24 | Subagent 上下文占用 | ✅ | ❌ | ✅ | 传递用量和上下文窗口，依赖模型提供数据 |
| 25 | Subagent 会话跳转 | ✅ | ✅ | ✅ | Enter 查看，返回保留选择，o 切换到完整会话 |
| 26 | Subagent 恢复 | ✅ | 🟡 | ✅ | 双轮模拟模型验证历史与模型继承，展示记录裁剪后仍可校验身份 |
| 27 | Worktree 隔离 | ✅ | 🟡 | ✅ | 本地 Git 子目录、未提交变更和续接有测试，要求读权限和可写 Git 元数据 |
| 28 | 后台任务面板集成 | ✅ | ❌ | 🟡 | 工作流和独立子代理已合并去重，缺后台命令、定时任务和统一计数 |
| 29 | 历史卡片原地更新 | ✅ | ❌ | 🟡 | 保留记录和查看器按 ID 更新，原生终端仅能重绘可见尾部 |
| 30 | Journal 日志重放 | ✅ | 🟡 | ✅ | 跳过已提交的宿主调用，历史去重。未提交的外部副作用仍可能重复 |
| 31 | 不可变脚本版本保存 | ✅ | ❌ | ✅ | 启动快照与摘要独立保存，改写 script.rhai 后恢复使用原版本 |
| 32 | 会话退出清理 | ✅ | 🟡 | 🟡 | 已取消并等待子代理，内部等待超时未上报给外层，可能保留原结果 |
| 33 | 未读完成通知补发 | ✅ | ❌ | ✅ | 三次进程启动验证收据与补发。入队和写收据之间崩溃仍可能重复 |
| 34 | Workflow 保存 | ✅ | ✅ | ✅ | 保存到项目目录，拒绝覆盖同名脚本 |
| 35 | Workflow 编辑后自动校验 | ✅ | ✅ | 🟡 | apply_patch 仅校验 .codex/workflows 直接子文件，漏掉更深子目录 |
| 36 | Workflow 编写技能引导 | ✅ | ❌ | 🟡 | create-workflow 已装载，目录入口和预算提额说明仍有旧用法 |
| 37 | 远程 Bundled 资源更新 | ✅ | ❌ | 🟡 | 自定义 HTTPS 和 SHA-256 校验通过，默认不接 Yeah 托管更新，更新脚本也不自动获得内置权限 |

## 优先复现和验收

1. **退出清理**。在 [runtime.rs](../codex-rs/core/src/workflow/runtime.rs) 模拟子代理 5 秒内不退出，检查 [run_manager.rs](../codex-rs/core/src/workflow/run_manager.rs) 的外层 7 秒超时之前能否收到清理失败并持久化 interrupted。当前内部超时未返回失败。对照 [Yeah manager.rs](https://github.com/Jarlene/Yeah/blob/36c26160/crates/codegen/xai-grok-shell/src/session/workflow/manager.rs#L388-L408)。
2. **Scratch**。实际 CLI 写 129 个 ASCII 字符的文件名得到 invalid file name。另一个脚本写入 64 个不同空文件，再覆盖 f0，得到 too many scratch files。[persist.rs](../codex-rs/core/src/workflow/persist.rs) 限 128 字节，[store.rs](../codex-rs/core/src/workflow/store.rs) 将长度零视作不存在。[Yeah host_service.rs](https://github.com/Jarlene/Yeah/blob/36c26160/crates/codegen/xai-grok-shell/src/session/workflow/host_service.rs) 上限是 255 字节，按覆盖后的实际文件数计算。
3. **结构化输出**。对照 [Yeah schema_contract.rs](https://github.com/Jarlene/Yeah/blob/36c26160/crates/codegen/xai-grok-shell/src/session/workflow/schema_contract.rs#L40-L49) 与 [Yeax schema_contract.rs](../codex-rs/core/src/workflow/schema_contract.rs)。前者显式选用线性正则和资源上限，后者使用默认 validator_for。需用复杂 pattern 和超限 schema 验证行为。
4. **任务展示**。在后台命令、定时任务、独立子代理、工作流同时存在时，对照 [Yeah tasks_pane.rs](https://github.com/Jarlene/Yeah/blob/36c26160/crates/codegen/xai-grok-pager/src/views/tasks_pane.rs) 和 [Yeax workflows.rs](../codex-rs/tui/src/app/workflows.rs) 的分组、计数和去重。[history_ui.rs](../codex-rs/tui/src/app/history_ui.rs) 另需分别检查尾部、非尾部与滚出屏幕的记录。
5. **编写和分发**。用嵌套目录的错误脚本验证 [authoring.rs](../codex-rs/core/src/workflow/authoring.rs)。核对 [技能说明](../codex-rs/skills/src/assets/samples/create-workflow/SKILL.md) 中 /workflows、/workflow runs 及 /workflow resume 的 --agent-budget 用法。[远程更新](../codex-rs/core/src/workflow/assets.rs) 依赖 YEAX_WORKFLOW_BUNDLE_URL 和 YEAX_WORKFLOW_BUNDLE_SHA256，内容有变的远程脚本不能直接等同于可信内置脚本。
6. **Deep Research**。对 [内置脚本](../codex-rs/core/src/workflow/assets/builtin/deep-research.rhai) 还需用真实模型运行完整研究，检查并行检索、来源、报告文件与最终通知。当前仅验证脚本一致性、模拟执行和部分真实 CLI 分支。

## 验证范围

本次用已编译的本地 CLI 重跑嵌套计算、数字、预算、Scratch、重启恢复和终端动态命令。复查上一轮同一工作树的测试日志，包含引擎及资源 84 项、Core 211 项、App Server 9 项、Core Plugins 1 项、TUI 33 项。共 338 项通过。新增的两个 Scratch 边界探针不属于这 338 项。本次没有重新编译、连接线上模型或验证跨平台行为。
