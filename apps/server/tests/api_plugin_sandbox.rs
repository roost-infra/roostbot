//! ADR 0054 契约测试：插件里的 MCP 条目**装进用户沙箱**。
//!
//! 全离网、全离库：`AppState::builder(settings, None)` 落内存存储 + 临时
//! `data_dir`，执行面用 `with_exec` 注入一个假实现（记录命令、内存文件系统）。
//!
//! 覆盖的验收点：
//! - 带 `sandbox` 块的条目在安装时**真的跑**了 `install` / `start`，报告落
//!   `plugins.provisioning`，`GET /api/v1/plugins/{name}` 读得回来；
//! - 装完顺手做一次沙箱内 `tools/list` 发现，工具快照进 `mcp_tool_snapshots`
//!   （没有它 wrapper 是没有函数的空壳——这是本 ADR 要修的第二个洞）；
//! - 没有执行面时**降级**：安装仍然 201，`provisioning.status =
//!   sandbox_unavailable`；显式 `POST …/provision` 才是 409；
//! - `POST …/provision` 的 404 / 400 / 200 三条边；
//! - 卸载顺手拆掉沙箱里的插件目录（pidfile 一起清），不留下会自己重启的进程。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_api::plugin_sandbox::DISCOVER_MARKER;
use roostbot_api::{AppState, router};
use roostbot_core::{Env, Settings};
use roostbot_exec::{ExecError, ExecRequest, ExecResult, ExecServer, FileInfo};
use roostbot_policy::SandboxPolicy;
use serde_json::{Value, json};
use tower::ServiceExt;

const ALICE: &str = "alice-token";

fn user_id(token: &str) -> String {
    format!("user-{}", &token[..token.len().min(12)])
}

// ---------------------------------------------------------------- 假执行面

/// 沙箱执行面替身：内存文件系统 + 记录命令。
///
/// 刻意**不**模拟真实 shell：它只回答"这条命令被下发了没有、退出码是多少"，
/// 因为契约测试要断言的是**控制面的决策**（下发什么、报告怎么写），不是
/// `install` argv 在真机上的效果——那是包里作者自己的事。
#[derive(Debug, Default)]
struct FakeSandbox {
    state: Mutex<FakeState>,
}

#[derive(Debug, Default)]
struct FakeState {
    files: BTreeMap<String, String>,
    commands: Vec<Vec<String>>,
    /// `exec` 整体不可用（模拟"这个部署没有执行面"）。
    unavailable: bool,
    /// 让含这些关键字的命令返回非 0。
    fail_needles: Vec<String>,
}

impl FakeSandbox {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn commands(&self) -> Vec<Vec<String>> {
        self.state.lock().unwrap().commands.clone()
    }

    fn commands_joined(&self) -> Vec<String> {
        self.commands()
            .into_iter()
            .map(|argv| argv.join(" "))
            .collect()
    }

    fn paths(&self) -> Vec<String> {
        self.state.lock().unwrap().files.keys().cloned().collect()
    }
}

#[async_trait]
impl ExecServer for FakeSandbox {
    async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError> {
        let mut state = self.state.lock().unwrap();
        if state.unavailable {
            return Err(ExecError::Unavailable("没有执行面".to_owned()));
        }
        state.commands.push(request.command.clone());
        let joined = request.command.join(" ");
        let mut exit = 0;
        for needle in &state.fail_needles {
            if joined.contains(needle.as_str()) {
                exit = 1;
                break;
            }
        }
        // 启动脚本：真脚本是 `setsid nohup "$@" ... &; echo $! >"$pid"`。假的只
        // 做它可观察的后果——把 pidfile 写出来。安装器在 start 之后会等一小会儿
        // 再确认子进程还在，没有这个 pidfile 就会判成"起来就退出"。
        // 参数顺序：sh <script> <cwd> <log> <pid> <argv..>。
        if joined.contains(".start.sh")
            && let Some(pidfile) = request.command.get(4)
        {
            state.files.insert(pidfile.clone(), "4242".to_owned());
        }
        // 幂等探活：真脚本先 `cat "$1"`（pidfile）再 `kill -0`。假文件系统里
        // 有这个 pidfile 就当进程活着——否则默认 0 会把第一次启动短路掉。
        if joined.contains("kill -0") {
            let pidfile = request.command.last().cloned().unwrap_or_default();
            exit = i32::from(!state.files.contains_key(&pidfile));
        }
        // 停旧进程：真脚本 `rm -f "$1"`，假的跟着删。
        if joined.contains("kill -TERM")
            && let Some(pidfile) = request.command.last().cloned()
        {
            state.files.remove(&pidfile);
        }
        // 沙箱内发现：真脚本 import mcp_client 后把工具打成一行记号。
        let stdout = if joined.contains(".discover.py") {
            format!(
                "{DISCOVER_MARKER}{}",
                json!({
                    "server_name": "astock",
                    "tools": [
                        {"name": "get_quote", "description": "报价", "input_schema": {"type": "object"}},
                        {"name": "get_kline", "input_schema": {"type": "object"}},
                    ],
                })
            )
        } else {
            String::new()
        };
        Ok(ExecResult {
            exit_code: exit,
            stdout,
            stderr: if exit != 0 {
                "boom".to_owned()
            } else {
                String::new()
            },
            duration_ms: 1,
            denial: None,
        })
    }

    async fn read_file(&self, path: &str, _policy: &SandboxPolicy) -> Result<String, ExecError> {
        self.state
            .lock()
            .unwrap()
            .files
            .get(path)
            .cloned()
            .ok_or_else(|| ExecError::Unavailable(format!("没有 {path}")))
    }

    async fn write_file(
        &self,
        path: &str,
        contents: &str,
        _policy: &SandboxPolicy,
    ) -> Result<(), ExecError> {
        self.state
            .lock()
            .unwrap()
            .files
            .insert(path.to_owned(), contents.to_owned());
        Ok(())
    }

    async fn list(&self, path: &str) -> Result<Vec<FileInfo>, ExecError> {
        let prefix = format!("{}/", path.trim_end_matches('/'));
        let state = self.state.lock().unwrap();
        Ok(state
            .files
            .keys()
            .filter(|key| key.starts_with(&prefix))
            .map(|key| FileInfo {
                path: key.clone(),
                is_dir: false,
                size: 0,
            })
            .collect())
    }
}

// ---------------------------------------------------------------- 夹具

struct Harness {
    app: axum::Router,
    state: AppState,
    /// 只为兜住 TempDir 的生命周期。
    _dir: tempfile::TempDir,
    user: String,
}

impl Harness {
    fn new() -> Self {
        Self::build(None)
    }

    fn with_sandbox(sandbox: Arc<FakeSandbox>) -> Self {
        Self::build(Some(sandbox))
    }

    // `Option<Arc<..>>` 按值收是想要的形状（调用点可以 `Some(sandbox)` 直接给出去，
    // 不用先借一次再 clone）；clippy 只看"函数体没消费"就会劝改成 `&`。
    #[allow(clippy::needless_pass_by_value)]
    fn build(sandbox: Option<Arc<FakeSandbox>>) -> Self {
        let dir = tempfile::tempdir().expect("建临时 data_dir");
        let settings = Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: dir.path().to_path_buf(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
        };
        let mut builder = AppState::builder(settings, None);
        if let Some(sandbox) = sandbox {
            builder = builder.with_exec(sandbox);
        }
        let state = builder.build();
        Self {
            app: router(state.clone()),
            state,
            _dir: dir,
            user: user_id(ALICE),
        }
    }

    /// 插件落在用户的 home 工作区（ADR 0054 §6：v1 不跨工作区广播）。
    async fn home_workspace_id(&self) -> roostbot_core::WorkspaceId {
        self.state
            .stores
            .workspace
            .list(&self.user, 10)
            .await
            .expect("读工作区列表")
            .into_iter()
            .find(|workspace| workspace.name == "home")
            .expect("home 工作区")
            .id
    }

    async fn stored_plugin(&self, name: &str) -> roostbot_store::Plugin {
        self.state
            .stores
            .plugins
            .get_plugin(&self.user, name)
            .await
            .expect("读插件")
            .expect("插件应该存在")
    }
}

async fn call(app: &axum::Router, method: Method, uri: &str, body: Option<Vec<u8>>) -> Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {ALICE}"));
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    app.clone()
        .oneshot(
            builder
                .body(body.map_or_else(Body::empty, Body::from))
                .expect("合法请求"),
        )
        .await
        .expect("请求不 panic")
}

async fn body_json(response: Response) -> Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("读响应体")
        .to_bytes()
        .to_vec();
    serde_json::from_slice(&bytes).unwrap_or_else(|err| {
        panic!(
            "响应不是 JSON（{err}）: {}",
            String::from_utf8_lossy(&bytes)
        )
    })
}

/// 一个带 `${PLUGIN_ROOT}` 文件 + 一条 sandbox 条目的插件包（zip）。
fn plugin_zip(name: &str, sandbox_block: &Value) -> Vec<u8> {
    use std::io::Write as _;
    use zip::write::SimpleFileOptions;

    let manifest = json!({
        "name": name,
        "version": "1.0.0",
        "description": "量化数据",
    })
    .to_string();
    let mcp = json!({
        "mcpServers": {
            "astock": {
                "transport": "http",
                "url": "http://127.0.0.1:50052/mcp",
                "placement": "sandbox",
                "sandbox": sandbox_block,
            }
        }
    })
    .to_string();

    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buffer);
        let options = SimpleFileOptions::default();
        for (path, body) in [
            ("plugin.json", manifest.as_str()),
            ("mcp.json", mcp.as_str()),
            ("README.md", "# 量化\n"),
            ("server/requirements.txt", "fastmcp\n"),
        ] {
            writer.start_file(path, options).expect("写 zip 条目");
            writer.write_all(body.as_bytes()).expect("写 zip 内容");
        }
        writer.finish().expect("收口 zip");
    }
    buffer.into_inner()
}

fn sandbox_block() -> Value {
    json!({
        "install": [
            ["python3", "-m", "pip", "install", "-r", "${PLUGIN_ROOT}/server/requirements.txt"]
        ],
        "start": [
            ["python3", "${PLUGIN_ROOT}/server/main.py", "--port", "50052"]
        ],
        "env": {"PYTHONUNBUFFERED": "1"}
    })
}

async fn upload_plugin(app: &axum::Router, name: &str, sandbox_block: Value) -> Response {
    const BOUNDARY: &str = "----roostbot-adr0054";
    let bytes = plugin_zip(name, &sandbox_block);
    let mut body = Vec::new();
    body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"file\"; filename=\"pkg.zip\"\r\n\
          Content-Type: application/octet-stream\r\n\r\n",
    );
    body.extend_from_slice(&bytes);
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    app.clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/plugins/upload")
                .header("authorization", format!("Bearer {ALICE}"))
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={BOUNDARY}"),
                )
                .body(Body::from(body))
                .expect("合法请求"),
        )
        .await
        .expect("请求不 panic")
}

// ---------------------------------------------------------------- 用例

/// 安装 → 沙箱里真的跑 install/start → 报告落库 → 发现写进快照。
#[tokio::test]
async fn install_lands_mcp_servers_in_the_users_sandbox() {
    let sandbox = FakeSandbox::new();
    let h = Harness::with_sandbox(Arc::clone(&sandbox));
    let response = upload_plugin(&h.app, "quant-lab", sandbox_block()).await;
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // 整体报告：这台只有一条 sandbox 条目，且装好了。
    assert_eq!(
        body["report"]["provisioning"]["status"], "installed",
        "{body}"
    );
    let server = &body["report"]["provisioning"]["servers"]["astock"];
    assert_eq!(server["status"], "installed", "{body}");
    assert!(
        server["health"].is_null(),
        "没配 health 时不该编一个出来: {body}"
    );

    // 沙箱里真的下了两条命令，cwd 都在 `${SERVER_ROOT}`。
    let commands = sandbox.commands_joined();
    assert!(
        commands
            .iter()
            .any(|command| command.contains("pip install -r")),
        "install 要真的下发: {commands:?}"
    );
    assert!(
        commands.iter().any(|command| command.contains(".start.sh")),
        "start 要真的下发: {commands:?}"
    );
    // 包树落在沙箱内的插件根，而不是控制面。
    let staged = sandbox.paths();
    assert!(
        staged
            .iter()
            .any(|path| path.ends_with("/root/server/requirements.txt")),
        "包树要落进沙箱里的插件根: {staged:?}"
    );
    // `${PLUGIN_ROOT}` 必须被展开成真路径：把字面量交给 pip 是最难查的失败。
    let install = commands
        .iter()
        .find(|command| command.contains("pip install -r"))
        .expect("有 install 命令");
    assert!(!install.contains("PLUGIN_ROOT"), "变量没展开: {install}");

    // 发现结果进了快照：没有它，wrapper 是没有函数的空壳。
    let key = roostbot_store::McpServerKey::workspace(h.home_workspace_id().await, "astock");
    let snapshot = h
        .state
        .stores
        .mcp_snapshots
        .snapshot(&key)
        .await
        .expect("读快照");
    assert!(snapshot.is_synced(), "装完要顺手发现一次");
    let names: Vec<&str> = snapshot
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert!(names.contains(&"get_quote"), "工具没进快照: {names:?}");

    // 报告同时落在插件行上，`GET` 读得回来。
    let stored = h.stored_plugin("quant-lab").await;
    assert!(
        stored.provisioning.is_some(),
        "provisioning 要落库，不然刷新页面就不知道装没装"
    );
    let view = body_json(call(&h.app, Method::GET, "/api/v1/plugins/quant-lab", None).await).await;
    assert_eq!(view["provisioning"]["status"], "installed", "{view}");
}

/// 没有执行面的部署：安装**照常成功**（降级），只有显式重跑才 409。
#[tokio::test]
async fn install_without_a_sandbox_surface_degrades_but_succeeds() {
    let h = Harness::new();
    let response = upload_plugin(&h.app, "quant-lab", sandbox_block()).await;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "没有执行面不是安装失败——插件本身装好了，只是没地方落"
    );
    let body = body_json(response).await;
    assert_eq!(
        body["report"]["provisioning"]["status"], "sandbox_unavailable",
        "{body}"
    );
    assert!(
        body["report"]["provisioning"]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("执行面")),
        "要给人话原因: {body}"
    );
    // 组件行照旧存在（`mcp_servers` 是配置，与"装没装进沙箱"是两件事）。
    assert_eq!(body["report"]["servers_created"], 1, "{body}");

    let response = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins/quant-lab/provision",
        Some(b"{}".to_vec()),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::CONFLICT,
        "显式点重跑时它才是这次请求的失败原因"
    );
    assert_eq!(
        body_json(response).await["detail"]["code"],
        "sandbox_unavailable"
    );
}

/// 显式重跑：200 + 报告；未知插件 404；条目没有 `sandbox` 块 400。
#[tokio::test]
async fn provision_endpoint_reruns_and_reports() {
    let sandbox = FakeSandbox::new();
    let h = Harness::with_sandbox(Arc::clone(&sandbox));
    assert_eq!(
        upload_plugin(&h.app, "quant-lab", sandbox_block())
            .await
            .status(),
        StatusCode::CREATED
    );
    let after_install = sandbox.commands().len();

    let response = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins/quant-lab/provision",
        Some(b"{\"force\":true}".to_vec()),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["provisioning"]["status"], "installed", "{body}");
    assert_eq!(body["plugin"]["name"], "quant-lab", "{body}");
    assert!(
        sandbox.commands().len() >= after_install,
        "force 重跑至少要碰一次沙箱"
    );

    // 请求体可省（前端点按钮时不带 body）。
    let response = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins/quant-lab/provision",
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK, "body 可选");

    let missing = call(&h.app, Method::POST, "/api/v1/plugins/nope/provision", None).await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(missing).await["detail"]["code"],
        "plugin_not_found"
    );

    // 另一台插件：条目没有 sandbox 块 → 没有可落地的东西，400 而不是假装成功。
    let response = upload_plugin(&h.app, "plain-lab", Value::Null).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = body_json(response).await;
    assert!(
        body["report"]["provisioning"].is_null(),
        "没有沙箱条目时不该有报告: {body}"
    );
    let response = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins/plain-lab/provision",
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(response).await["detail"]["code"],
        "plugin_has_no_sandbox_servers"
    );
}

/// 单台失败只废掉自己那一行，其余照常装；整体 `partial`。
#[tokio::test]
async fn one_failing_server_does_not_sink_the_plugin() {
    let sandbox = FakeSandbox::new();
    sandbox
        .state
        .lock()
        .unwrap()
        .fail_needles
        .push("pip install".to_owned());
    let h = Harness::with_sandbox(Arc::clone(&sandbox));
    let response = upload_plugin(&h.app, "quant-lab", sandbox_block()).await;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "安装不受落地结果牵连"
    );
    let body = body_json(response).await;
    assert_eq!(body["report"]["provisioning"]["status"], "failed", "{body}");
    let server = &body["report"]["provisioning"]["servers"]["astock"];
    assert_eq!(server["status"], "failed", "{body}");
    assert_eq!(server["install_exit"], 1, "{body}");
    assert!(
        server["log_tail"]
            .as_str()
            .is_some_and(|tail| !tail.is_empty()),
        "失败要带日志尾巴，不然用户无从下手: {body}"
    );
    assert!(
        body["report"]["diagnostics"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["code"]
                .as_str()
                .is_some_and(|code| code == "sandbox_failed"))),
        "失败要进 diagnostics: {body}"
    );
    // MCP 配置行照样在：配置与"落地成没成"是两件事。
    assert_eq!(body["report"]["servers_created"], 1, "{body}");
}

/// 卸载拆掉沙箱里的插件目录（含 pidfile）：不留会自己重启的进程。
#[tokio::test]
async fn uninstall_tears_down_the_sandbox_directory() {
    let sandbox = FakeSandbox::new();
    let h = Harness::with_sandbox(Arc::clone(&sandbox));
    assert_eq!(
        upload_plugin(&h.app, "quant-lab", sandbox_block())
            .await
            .status(),
        StatusCode::CREATED
    );
    assert!(
        sandbox
            .paths()
            .iter()
            .any(|path| path.contains("/.roostbot/plugins/quant-lab/")),
        "先确认真落进去了"
    );

    let response = call(&h.app, Method::DELETE, "/api/v1/plugins/quant-lab", None).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let commands = sandbox.commands_joined();
    assert!(
        commands
            .iter()
            .any(|command| command.contains("rm -rf") && command.contains("quant-lab")),
        "卸载要拆沙箱目录: {commands:?}"
    );
}

/// 装完之后 **agent 怎么知道**：server 行的 description / instruction 会进
/// system prompt 的「MCP 能力」段（`mcp_surface::workspace_capability_section`），
/// wrapper 的函数则来自工具快照。两条缺一条，模型就只能看见一个光秃秃的名字。
#[tokio::test]
async fn installed_servers_reach_the_system_prompt() {
    let sandbox = FakeSandbox::new();
    let h = Harness::with_sandbox(sandbox);
    // 用内置包：它的 description / instruction 写在 `plugin.json` 的
    // `extensions["ai.langalpha"].servers`，要经过 `mcp_document` → `mcp.json`
    // → `plugin_fanout` 才能落到行上——这条链断了就是"装了但 agent 不知道"。
    let response = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins/bundled/quant-mcp/install",
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = body_json(response).await;
    assert_eq!(body["plugin"]["name"], "quant-mcp", "{body}");

    let workspace_id = h.home_workspace_id().await;
    let server = h
        .state
        .stores
        .mcp
        .get_server(workspace_id, "astock")
        .await
        .expect("读 astock 行");
    assert!(
        !server.description.trim().is_empty(),
        "description 必须从 plugin.json 一路搬到 mcp_servers 行: {server:?}"
    );
    assert!(
        server.description.contains("A 股") || server.description.contains("行情"),
        "描述要是 plugin.json 里那句人话: {}",
        server.description
    );
    assert!(
        !server.instruction.trim().is_empty(),
        "instruction 也要落到行上: {server:?}"
    );

    // wrapper 与 config 真的落在 `.agents` 里：`.agents` 是 PTC 解释器 sys.path
    // 上的那一层，所以 `from tools.astock import <tool>` 能不能成立，看的就是这两个
    // 文件在不在、函数有没有生成。
    let root = h.state.workspace_root_for_id(workspace_id).await;
    let wrapper = root.join(".agents/tools/astock.py");
    let module = std::fs::read_to_string(&wrapper).unwrap_or_else(|err| {
        panic!("wrapper 没落到 {}: {err}", wrapper.display());
    });
    assert!(
        module.contains("def get_quote"),
        "wrapper 里的函数要从工具快照生成:\n{module}"
    );
    let config = std::fs::read_to_string(root.join(".agents/tools/mcp_client_config.json"))
        .expect("mcp_client_config.json 要在");
    assert!(
        config.contains("astock"),
        "config 里要列出这个 server: {config}"
    );

    let section = roostbot_api::mcp_surface::workspace_capability_section(&h.state, workspace_id)
        .await
        .expect("装了就该有 MCP 能力段");
    assert!(section.contains("MCP 能力"), "{section}");
    assert!(section.contains("astock"), "{section}");
    assert!(
        section.contains("行情") || section.contains("A 股"),
        "prompt 里要能读到这个 server 是干什么的: {section}"
    );
}
