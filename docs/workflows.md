# Yeax 工作流

在 TUI 输入 `/workflows` 打开脚本目录，按名称、描述或路径模糊搜索。选中脚本后可编辑参数，选择 View runs 查看运行记录。工作流默认开启。如需关闭，在 `config.toml` 的 `[features]` 中设置 `workflows = false`。

在仓库根目录执行以下命令，一起构建 CLI 和子代理调用 `functions.exec` 所需的 Code Mode 宿主，再启动 Yeax。

```sh
(cd codex-rs && cargo build --locked --bin codex --bin codex-code-mode-host)
./codex-rs/target/debug/codex
```

如果提示 `host executable was not found`，请检查报错路径中的 `codex-code-mode-host`。只构建 `codex` 会漏掉这个独立程序，即使设置了 `capability_mode: "execute"`，命令也无法启动。

开启工作流时，Yeax 会检查自动连接的本地后台服务是否声明了 `workflows`。如果服务缺少该功能，本次启动改用内置服务，其他客户端不受影响。显式指定的远程服务不会自动切换。

如果已有会话提示 “unknown variant `workflow/list`”，可重新启动新版 Yeax，或使用 `./codex-rs/target/debug/codex --no-daemon` 直接运行内置服务。已注册脚本可用 `/脚本名` 直接启动。同名内置命令优先，此时使用 `/workflow 脚本名`。新建脚本后，重新打开目录即可刷新命令列表。

## 运行与控制

```text
/deep-research 比较项目中两种缓存策略的失效条件
/workflow deep-research --agent-budget 12 --effort medium {"query":"梳理项目中的错误恢复机制","breadth":3}
/workflow runs
/workflow pause <run_id>
/workflow resume <run_id> --agent-budget 24
/workflow stop <run_id>
/workflow save <run_id>
```

输入 `/workflow` 或 `/workflow runs` 打开 Agent Command Center 并选中顶部的 Workflows 标签。可用 Tab、Shift+Tab 或鼠标在标签间切换。Workflows 计数只包含当前会话的运行记录，脚本目录入口不计入。按 `/` 搜索工作流名称、运行 ID、阶段或目标，使用状态筛选查看需要处理、运行中、已完成或已停止的工作流。选中 Browse workflows 可进入脚本目录。

按 ↑、↓ 选择运行。宽屏右侧的 Workflow details 列出各阶段、状态和子代理数。按 → 聚焦详情，↑、↓ 选择阶段，Page Up、Page Down 切换该阶段的子代理，Enter 打开选中的会话，← 返回运行列表。选择 All phases 查看全部子代理，Home 恢复自动跟随。

在运行列表按 Enter 打开详情，窄屏也可使用。详情中用 ↑、↓ 筛选阶段，Page Up、Page Down 切换子代理。Enter 或 `o` 打开原生子代理会话，`v` 预览最近 100 条记录。按 `p` 暂停，`r` 恢复，`x` 停止，`s` 准备保存命令，Esc 关闭面板。工作流子代理与其他子代理共用 `/subagents` 列表和侧栏。

管理命令接受运行 ID、名称或能唯一匹配的前缀。也可以把名称写在操作前，例如 `/workflow review pause`。保存时使用脚本的原始名称，内置脚本和自动加后缀的重复运行不能直接保存。

工作流预算按逻辑代理调用计数。预算耗尽时，恢复需要提供更高的预算。普通暂停后也可以提高预算。暂停或停止会取消尚未完成的子任务，恢复从冻结的脚本和参数开始，按日志重放已完成的请求。进程意外退出时仍在执行的运行会标为 interrupted。

### 可选配置

```toml
[workflow]
max_active_runs = 4
default_agent_budget = 128
max_concurrent_agents = 32
```

每个会话最多同时运行 1 至 4 个工作流。暂停或停止后，正在清理的执行仍占用并发名额。预算与并发上限的取值范围均为 1 至 1024。实际并发还受宿主的资源限制。

### 可选的脚本包更新

默认使用本地资源。要从受信任的 Yeah 兼容服务更新脚本，在启动 Yeax 前设置 `YEAX_WORKFLOW_BUNDLE_URL` 为 HTTPS 归档地址，并把 `YEAX_WORKFLOW_BUNDLE_SHA256` 设为由发布方提供的 64 位十六进制 SHA-256。更换版本时同步更换校验值。Yeax 使用宿主网络策略，不向资源服务器发送模型凭据。初始化工作流管理器时验证下载并读取 tar.gz 中的 `bundle.json`（含非空字符串 version）和 `workflows/*.rhai`，不会安装归档中的其他文件。

单个条目最多 1 MiB，归档最多 1000 个条目，压缩和解压数据各限制在 50 MiB。更新保留用户改动，只清除新版本已移除且内容仍匹配上次校验值的托管脚本。下载或校验失败时继续使用缓存。

## 子代理工具权限

在 `agent()` 的选项或 `parallel()` 的每个任务中设置 `capability_mode`。子代理模型从可用工具中选择调用，工具还受模型能力、审批、沙箱和会话策略限制。

| 模式 | 可用工具范围 |
|---|---|
| `read-only` | `inspect_path` 读取文件、列目录、按字面值筛选，以及已启用的图片查看、计划和搜索能力 |
| `read-write` | 只读工具和 `apply_patch`，不提供 Shell |
| `execute` | 只读工具和可用的 Shell 命令，文件系统保持只读，不提供 `apply_patch` |
| `all` | 常规授权工具和 `inspect_path`，不会绕过宿主权限 |

前三种模式不开放 MCP、客户端动态工具或额外的子代理创建工具。新任务未指定模式时默认按 `all` 申请。角色文件（例如 `$CODEX_HOME/agents/reviewer.toml`）可设置顶层字段 `capability_mode = "read-only"`，作为该角色在工作流中的权限上限。普通会话不会因此启用工作流工具集。

实际权限取请求、角色上限和续接来源权限的交集。`read-write` 与 `execute` 交集为 `read-only`。旧版身份记录没有权限字段时只允许只读续接。无效模式会报错。

```rhai
let first = agent("用 inspect_path 读取 README.md", #{ capability_mode: "read-only" });
if !first.success { complete(first.output); }
let next = agent("继续总结安装步骤", #{ resume_from: first.agent_id });
complete(next.output);
```

## 添加脚本

内置 `create-workflow` 技能包含编写步骤、参数示例和试运行说明。

将下列内容放入受信任项目的 `.codex/workflows/review.rhai`，然后执行 `/workflow review 检查本次变更的测试覆盖`。

```rhai
let meta = #{
    name: "review",
    description: "检查项目测试覆盖",
    when_to_use: "检查项目中的变更",
    phases: [#{title: "Review", detail: "阅读代码和测试"}]
};

phase("Review");
let result = agent(args.query, #{label: "reviewer", capability_mode: "read-only"});
complete(result.output);
```

脚本文件名必须与 `meta.name` 一致。按优先级依次查找 `$CODEX_HOME/bundled/workflows`、内置脚本、受信任项目的 `.codex/workflows` 和 `$CODEX_HOME/workflows`。项目目录优先使用 Git 根目录，否则使用会话工作目录。保存命令只新建项目文件，拒绝覆盖同名脚本。使用 apply_patch 编辑项目脚本时会自动试运行校验，失败会向模型返回警告。迁移自定义 Yeah 脚本时可将原有 .rhai 文件复制到相应的 Yeax 目录。

工作流将脚本副本、参数、状态、日志及结果保存在 `$CODEX_HOME/workflows/sessions/<thread_id>` 下。参数和结果可能包含敏感内容。运行目录中的 script.rhai 是供查看的副本，恢复使用独立保存并校验的启动版本。脚本调用 write_scratch_file 返回相对运行目录的路径，例如 scratch/report.md。

隔离执行可从本地 Git 工作树根目录或子目录启动，保持相对工作目录，并有读取项目和写入工作树元数据的权限。隔离子代理继承未提交的变更和未被忽略的普通文件。工作树会保留以供检查和续接。resume_from 只能指定同一工作流中已结束的子代理，续接会检查其角色及模型。面板最多保留 256 条常规记录，活跃代理不会因裁剪丢失。

## 实现与验证

以 Yeah 的 36c26160 为对照。Yeax 复用本仓库 31f226c7e8 中的迁移代码，适配当前分支。

- TUI 通过 App Server 的 workflow/start、list、pause、resume、stop、save 请求调用 Core。模型通过 workflow 工具提交名称、脚本、路径、恢复或控制请求，支持 validate_only。
- Core 为每个会话持有一个 WorkflowManager，管理注册表、预算、状态、持久化和执行任务。codex-workflow 在阻塞线程中执行 Rhai，经通道请求宿主操作。
- 宿主使用 Yeax 子线程执行 agent，接收终态、用量和结构化结果。workflow/updated 将阶段、子代理 ID、状态和用量传回 TUI。父会话在新回合收到发生变化的工作流状态，包含命令行启动的任务、阶段、代理数、预算及暂停原因。每次最多展示 12 个运行，优先报告变化的任务。工作流最终结果和预算耗尽通知经父会话消息队列返回。
- 引擎接口见 [workflow/README.md](../codex-rs/workflow/README.md)。修改内置脚本或模板后，在 codex-rs 下运行 `cargo run -p codex-workflow-assets-gen -- --write`。

```sh
cd codex-rs
cargo test --locked -p codex-workflow -p codex-workflow-assets-gen
RUST_MIN_STACK=8388608 cargo test --locked -j1 -p codex-core -p codex-app-server -p codex-app-server-protocol -p codex-protocol -p codex-tui -p codex-core-plugins --lib workflow
```
