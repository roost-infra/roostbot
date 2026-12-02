//! 读触发加载（issue #92 / #63 S2）：`read_file` 读到 `.agents/skills/<name>/SKILL.md`
//! 时，把该技能记为线程级「已加载」。
//!
//! ## 为什么是中间件
//!
//! 技能不是工具，是"读完才加载"的东西（`docs/design/skills-alignment.md`）：
//! 清单只列 `name + description`，激活方式是去读那个 `SKILL.md`。判断"读到没有"
//! 需要**工具名 + 参数 + 成功结果**三样，正好是 `after_tool` 能看到的：
//! 引擎只在工具成功时调用它（失败的 read 不触发），调用参数从本步
//! [`TurnCtx::step_tool_calls`] 按 `call_id` 取回。
//!
//! ## 边界
//!
//! 这一层只做三件事：识别路径、按"本回合可用技能"过滤、去重后回调。
//! **持久化不在这个 crate**（agent 不知道 store）：[`SkillLoadedRecorder`] 由
//! 装配方实现——`roostbot-api` 把名字合并进 `ThreadSettings.skills_loaded`。
//! 读取失败 / 存储失败都不拦回合：加载状态是增强，不是工具正确性的一部分。
//!
//! 过滤集合（`known`）由装配方传入"本回合渲染进清单的技能名"：读到不在清单里的
//! 名字（拼错的目录、已停用技能残留的目录）不记录，避免线程设置里堆垃圾。

use std::collections::HashSet;
use std::path::{Component, Path};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::middleware::{Flow, Middleware, TurnCtx};
use crate::model::ModelRequest;
use crate::tool::{ToolOutput, ToolSurface};

/// 读触发只认这个工具名（文件工具的唯一读取入口）。
pub const READ_FILE_TOOL: &str = "read_file";

/// 技能目录的相对路径段（与 `roostbot-api::skills_sync::SKILLS_DIR` 同一约定）。
const SKILLS_DIR: [&str; 2] = [".agents", "skills"];
/// 技能正文的入口文件名。
const SKILL_ENTRY: &str = "SKILL.md";
/// 技能名长度上限（与 `skills_sync` 的目录校验同口径）。
const NAME_MAX: usize = 80;

/// "某个技能已加载"的落点。装配方实现（API 会合并进线程设置）。
///
/// 接口刻意只有名字：中间件不知道线程、不知道存储。回调里的失败由实现方
/// 记日志吞掉——加载状态记录失败不该改变回合的结果。
#[async_trait]
pub trait SkillLoadedRecorder: Send + Sync + std::fmt::Debug {
    async fn record_loaded(&self, name: &str);
}

/// 从一次 `read_file` 的路径参数里取出技能名（规范名 = 小写目录名）。
///
/// 只识别工作区根目录下的 `.agents/skills/<name>/SKILL.md` 相对路径，
/// 与文件工具的挂载点及入口文件拼写一致。
///
/// 返回 `None` = 这不是"读某个技能的 SKILL.md"（普通文件、技能里的其它文件、
/// 路径形状不对）。真正的路径安全由文件工具负责；这里只负责"像不像技能入口"，
/// 再用 `known` 集合过滤未知名字。
#[must_use]
pub fn skill_name_from_read_path(path: &str) -> Option<String> {
    let path = path.trim();
    if path.contains('\0') {
        return None;
    }
    // 与文件工具一样折叠 `.` 和重复分隔符，保留根、盘符与 `..` 以拒绝它们。
    let segments: Vec<_> = Path::new(path)
        .components()
        .filter(|segment| *segment != Component::CurDir)
        .collect();
    let [
        Component::Normal(agents),
        Component::Normal(skills),
        Component::Normal(name),
        Component::Normal(entry),
    ] = segments.as_slice()
    else {
        return None;
    };
    if *agents != SKILLS_DIR[0] || *skills != SKILLS_DIR[1] || *entry != SKILL_ENTRY {
        return None;
    }
    let name = name.to_str()?;
    if name.is_empty() || name.starts_with('.') || name.len() > NAME_MAX {
        return None;
    }
    Some(name.to_lowercase())
}

/// 同回合工具闸门：由装配方实现（知道平台技能的 gated_tools），
/// `roostbot-agent` 不依赖 `roostbot-api`。
pub trait SkillToolGate: Send + Sync + std::fmt::Debug {
    /// 这一模型步是否允许出现该工具。
    fn visible(&self, tool: &str) -> bool;
    /// 隐藏原因；`None` = 可见。
    fn hidden_reason(&self, tool: &str) -> Option<String>;
    /// 读到 SKILL.md 后标记加载。
    fn mark_loaded(&self, name: &str);
}

/// 把"读了某个技能"识别出来并回调 [`SkillLoadedRecorder`]。
///
/// 只记录**本回合清单里出现过的**技能（`known`），同一回合内同名的重复读只回调
/// 一次；跨回合去重由存储层的合并写负责。
#[derive(Debug)]
pub struct SkillsReadMiddleware {
    known: HashSet<String>,
    seen: Mutex<HashSet<String>>,
    recorder: Arc<dyn SkillLoadedRecorder>,
    /// 同回合工具闸门；`None` = 不门控（没有可信清单 / 旧调用方）。
    gate: Option<Arc<dyn SkillToolGate>>,
}

impl SkillsReadMiddleware {
    /// `known` = 本回合可用技能名（大小写不敏感）；空集合时等价于关闭。
    #[must_use]
    pub fn new(
        known: impl IntoIterator<Item = String>,
        recorder: Arc<dyn SkillLoadedRecorder>,
    ) -> Self {
        Self {
            known: known.into_iter().map(|name| name.to_lowercase()).collect(),
            seen: Mutex::new(HashSet::new()),
            recorder,
            gate: None,
        }
    }

    /// 接上同回合工具闸门。装配方传入的 gate 与工具面使用同一份可用技能集合。
    #[must_use]
    pub fn with_tool_gate(mut self, gate: Arc<dyn SkillToolGate>) -> Self {
        self.gate = Some(gate);
        self
    }
}

#[async_trait]
impl Middleware for SkillsReadMiddleware {
    fn name(&self) -> &'static str {
        "skills_read"
    }

    async fn before_model(&self, _ctx: &mut TurnCtx<'_>, request: &mut ModelRequest) -> Flow {
        if let Some(gate) = &self.gate {
            request.tools.retain(|tool| gate.visible(&tool.name));
        }
        Flow::Continue
    }

    async fn before_tool(
        &self,
        _ctx: &mut TurnCtx<'_>,
        call: &crate::message::ToolCall,
        _surface: &ToolSurface,
    ) -> Flow {
        if let Some(gate) = &self.gate
            && let Some(reason) = gate.hidden_reason(&call.name)
        {
            return Flow::Refuse { reason };
        }
        Flow::Continue
    }

    async fn after_tool(
        &self,
        ctx: &mut TurnCtx<'_>,
        call_id: &str,
        _output: &mut ToolOutput,
    ) -> Flow {
        // 引擎只在成功路径调用 `after_tool`；这里再确认一次"是哪次调用、读了哪个 path"。
        let Some(call) = ctx.step_tool_calls().iter().find(|call| call.id == call_id) else {
            return Flow::Continue;
        };
        if call.name != READ_FILE_TOOL {
            return Flow::Continue;
        }
        let Some(path) = call.args.get("path").and_then(serde_json::Value::as_str) else {
            return Flow::Continue;
        };
        let Some(name) = skill_name_from_read_path(path) else {
            return Flow::Continue;
        };
        if !self.known.contains(&name) {
            return Flow::Continue;
        }
        {
            let mut seen = self.seen.lock().expect("已读技能锁未被毒化");
            if !seen.insert(name.clone()) {
                // 同一回合内重复读同一个技能：不重复回调（跨回合去重在存储层）。
                return Flow::Continue;
            }
        }
        if let Some(gate) = &self.gate {
            gate.mark_loaded(&name);
        }
        self.recorder.record_loaded(&name).await;
        Flow::Continue
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;
    use crate::event::AgentScope;
    use crate::message::ToolCall;
    use crate::sink::NullSink;
    use roostbot_core::{RunId, ThreadId};

    #[derive(Debug, Default)]
    struct RecordingRecorder {
        names: Mutex<Vec<String>>,
    }

    impl RecordingRecorder {
        fn names(&self) -> Vec<String> {
            self.names.lock().expect("锁未被毒化").clone()
        }
    }

    #[async_trait]
    impl SkillLoadedRecorder for RecordingRecorder {
        async fn record_loaded(&self, name: &str) {
            self.names.lock().expect("锁未被毒化").push(name.to_owned());
        }
    }

    fn call(id: &str, name: &str, args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            args,
        }
    }

    async fn run_after_tool(
        middleware: &SkillsReadMiddleware,
        calls: Vec<ToolCall>,
        output: ToolOutput,
    ) {
        let call_id = calls
            .last()
            .map_or_else(String::new, |call| call.id.clone());
        let scope = AgentScope::root(ThreadId::now(), RunId::now());
        let sink = NullSink;
        let mut ctx = TurnCtx::new(scope, Vec::new(), &sink);
        ctx.set_step_tool_calls(calls);
        let mut output = output;
        let flow = middleware.after_tool(&mut ctx, &call_id, &mut output).await;
        assert!(flow.is_continue());
    }

    /// 根相对路径的 `.`、重复分隔符和技能名大小写不影响识别。
    #[test]
    fn skill_entry_paths_are_recognized_and_normalized() {
        for (path, expected) in [
            (".agents/skills/demo/SKILL.md", Some("demo")),
            ("./.agents/skills/demo/SKILL.md", Some("demo")),
            (".agents//skills//demo//SKILL.md", Some("demo")),
            (".agents/./skills/Demo/SKILL.md", Some("demo")),
        ] {
            assert_eq!(
                skill_name_from_read_path(path).as_deref(),
                expected,
                "{path}"
            );
        }
    }

    /// 不是"读技能入口"的路径一律不触发：普通文件、技能里的其它文件、
    /// 名字可疑（`..` / 隐藏目录 / 超长）的路径。
    #[test]
    fn non_skill_entry_paths_do_not_trigger() {
        for path in [
            "README.md",
            ".agents/skills/demo/notes.md",
            ".agents/skills/demo/SKILL.md/extra",
            ".agents/skills/SKILL.md",
            ".agents/skills/.hidden/SKILL.md",
            "skills/demo/SKILL.md",
            ".agents/skills/../demo/SKILL.md",
            "examples/.agents/skills/demo/SKILL.md",
            "/.agents/skills/demo/SKILL.md",
            "/tmp/ws/.agents/skills/demo/SKILL.md",
            "C:\\ws\\.agents\\skills\\demo\\SKILL.md",
            ".Agents/skills/demo/SKILL.md",
            ".agents/skills/demo/skill.md",
            "",
        ] {
            assert_eq!(skill_name_from_read_path(path), None, "{path:?}");
        }
        let too_long = "x".repeat(NAME_MAX + 1);
        assert_eq!(
            skill_name_from_read_path(&format!(".agents/skills/{too_long}/SKILL.md")),
            None
        );
    }

    #[derive(Debug, Default)]
    struct FakeGate {
        loaded: Mutex<bool>,
    }

    impl SkillToolGate for FakeGate {
        fn visible(&self, tool: &str) -> bool {
            tool != "draw_chart_annotation" || *self.loaded.lock().expect("gate 锁未毒化")
        }

        fn hidden_reason(&self, tool: &str) -> Option<String> {
            (!self.visible(tool)).then(|| format!("{tool} 未加载"))
        }

        fn mark_loaded(&self, _name: &str) {
            *self.loaded.lock().expect("gate 锁未毒化") = true;
        }
    }

    #[tokio::test]
    async fn tool_gate_filters_and_unlocks_after_skill_read() {
        let recorder = Arc::new(RecordingRecorder::default());
        let gate = Arc::new(FakeGate::default());
        let middleware = SkillsReadMiddleware::new(["demo".to_owned()], recorder.clone())
            .with_tool_gate(gate.clone());
        let scope = AgentScope::root(ThreadId::now(), RunId::now());
        let sink = NullSink;
        let mut ctx = TurnCtx::new(scope, Vec::new(), &sink);
        let mut request = crate::model::ModelRequest {
            system: None,
            messages: Vec::new(),
            tools: vec![crate::tool::ToolSpec {
                name: "draw_chart_annotation".to_owned(),
                description: String::new(),
                parameters: serde_json::json!({}),
            }],
            temperature: None,
            max_output_tokens: None,
        };

        let _ = middleware.before_model(&mut ctx, &mut request).await;
        assert!(request.tools.is_empty(), "未加载的工具不应出现在广告面");

        let surface = crate::tool::ToolRegistry::new().surface();
        let before = middleware
            .before_tool(
                &mut ctx,
                &call("c1", "draw_chart_annotation", serde_json::json!({})),
                &surface,
            )
            .await;
        assert!(
            matches!(before, Flow::Refuse { .. }),
            "硬调用未加载工具应被拒绝"
        );

        run_after_tool(
            &middleware,
            vec![call(
                "c2",
                READ_FILE_TOOL,
                serde_json::json!({ "path": ".agents/skills/demo/SKILL.md" }),
            )],
            ToolOutput::text("正文"),
        )
        .await;
        assert_eq!(recorder.names(), vec!["demo"]);

        request.tools = vec![crate::tool::ToolSpec {
            name: "draw_chart_annotation".to_owned(),
            description: String::new(),
            parameters: serde_json::json!({}),
        }];
        let _ = middleware.before_model(&mut ctx, &mut request).await;
        assert_eq!(request.tools.len(), 1, "读完 SKILL.md 后下一步应看到工具");
        let after = middleware
            .before_tool(
                &mut ctx,
                &call("c3", "draw_chart_annotation", serde_json::json!({})),
                &surface,
            )
            .await;
        assert!(after.is_continue());
    }

    #[tokio::test]
    async fn known_skill_read_is_recorded_once_per_turn() {
        let recorder = Arc::new(RecordingRecorder::default());
        let middleware =
            SkillsReadMiddleware::new(["demo".to_owned(), "review".to_owned()], recorder.clone());
        let calls = vec![call(
            "c1",
            READ_FILE_TOOL,
            json!({ "path": ".agents/skills/Demo/SKILL.md" }),
        )];
        run_after_tool(&middleware, calls, ToolOutput::text("正文")).await;
        assert_eq!(recorder.names(), vec!["demo"]);

        // 同一回合再读一次（大小写不同）：去重。
        let again = vec![call(
            "c2",
            READ_FILE_TOOL,
            json!({ "path": "./.agents/skills/demo/SKILL.md" }),
        )];
        run_after_tool(&middleware, again, ToolOutput::text("正文")).await;
        assert_eq!(recorder.names(), vec!["demo"]);
    }

    #[tokio::test]
    async fn non_matching_reads_are_ignored() {
        let recorder = Arc::new(RecordingRecorder::default());
        let middleware = SkillsReadMiddleware::new(["demo".to_owned()], recorder.clone());

        // 非 SKILL.md 的 read。
        run_after_tool(
            &middleware,
            vec![call("c1", READ_FILE_TOOL, json!({ "path": "README.md" }))],
            ToolOutput::text("hi"),
        )
        .await;
        // 未知技能名：文件存在也不记录（清单里没有它）。
        run_after_tool(
            &middleware,
            vec![call(
                "c2",
                READ_FILE_TOOL,
                json!({ "path": ".agents/skills/other/SKILL.md" }),
            )],
            ToolOutput::text("正文"),
        )
        .await;
        // 不是 read_file 工具。
        run_after_tool(
            &middleware,
            vec![call(
                "c3",
                "grep",
                json!({ "path": ".agents/skills/demo/SKILL.md" }),
            )],
            ToolOutput::text("正文"),
        )
        .await;
        // 参数里没有 path。
        run_after_tool(
            &middleware,
            vec![call("c4", READ_FILE_TOOL, json!({}))],
            ToolOutput::text("正文"),
        )
        .await;
        // 已知技能名也不能让工作区里的嵌套副本触发加载。
        run_after_tool(
            &middleware,
            vec![call(
                "c5",
                READ_FILE_TOOL,
                json!({ "path": "examples/.agents/skills/demo/SKILL.md" }),
            )],
            ToolOutput::text("正文"),
        )
        .await;

        assert!(recorder.names().is_empty(), "不该记录任何技能");
    }
}
