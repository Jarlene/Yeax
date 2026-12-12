# Yeax 工作流

在 TUI 输入 `/workflows` 查看工作流和运行记录。工作流默认开启。如需关闭，在 `config.toml` 的 `[features]` 中设置 `workflows = false`。

## 运行与控制

```text
/workflow hello-workflow {"name":"Yeax"}
/deep-research 比较项目中两种缓存策略的失效条件
/workflow deep-research --agent-budget 12 --effort medium {"query":"梳理项目中的错误恢复机制","breadth":3}
/workflow runs
/workflow pause <run_id>
/workflow resume <run_id> --agent-budget 24
/workflow stop <run_id>
/workflow save <run_id>
```

在运行列表中按 ↑、↓ 选择运行，按 Enter 查看阶段和子代理。在详情中用 Tab 切换运行，用 ↑、↓ 筛选阶段，Page Up、Page Down 切换子代理，Enter 打开子代理会话。按 p 暂停，r 恢复，x 停止，s 准备保存命令。← 返回列表，Esc 关闭面板。

管理命令接受运行 ID、名称或能唯一匹配的前缀。也可以把名称写在操作前，例如 `/workflow review pause`。保存时使用脚本的原始名称，内置脚本和自动加后缀的重复运行不能直接保存。

工作流预算按逻辑代理调用计数。预算耗尽时，恢复需要提供更高的预算。暂停或停止会取消尚未完成的子任务，恢复从冻结的脚本和参数开始，按日志重放已完成的请求。进程意外退出时仍在执行的运行会标为 interrupted。

### 可选配置

```toml
[workflow]
max_active_runs = 4
default_agent_budget = 128
max_concurrent_agents = 32
```

每个会话最多同时运行 1 至 4 个工作流。预算与并发上限的取值范围均为 1 至 1024。实际并发还受宿主的资源限制。

## 添加脚本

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

工作流将脚本副本、参数、状态、日志及结果保存在 `$CODEX_HOME/workflows/sessions/<thread_id>` 下。参数和结果可能包含敏感内容。隔离执行需要可写的本地 Git 仓库，创建的独立工作树会保留以便检查变更。

## 实现与验证

以 Yeah 的 b8381157 为对照。Yeax 复用本仓库 31f226c7e8 中的迁移代码，适配当前分支。

- TUI 通过 App Server 的 workflow/start、list、pause、resume、stop、save 请求调用 Core。模型通过 workflow 工具提交名称、脚本、路径、恢复或控制请求，支持 validate_only。
- Core 为每个会话持有一个 WorkflowManager，管理注册表、预算、状态、持久化和执行任务。codex-workflow 在阻塞线程中执行 Rhai，经通道请求宿主操作。
- 宿主使用 Yeax 子线程执行 agent，接收终态、用量和结构化结果。workflow/updated 将阶段、子代理 ID、状态和用量传回 TUI。工作流最终结果经父会话消息队列返回。
- 引擎接口见 [workflow/README.md](../codex-rs/workflow/README.md)。修改内置脚本或模板后，在 codex-rs 下运行 `cargo run -p codex-workflow-assets-gen -- --write`。

```sh
cd codex-rs
cargo test --locked -p codex-workflow -p codex-workflow-assets-gen
RUST_MIN_STACK=8388608 cargo test --locked -j1 -p codex-core -p codex-app-server -p codex-app-server-protocol -p codex-protocol -p codex-tui --lib workflow
```
