//! 交付链路的两个工具：`show_widget`（内联 HTML 制品）与 `get_preview_url`
//! （沙箱端口 → 预览面板）。
//!
//! ## 为什么是工具而不是文件
//!
//! `publish_artifact` 交出去的是**工作区里的一个文件**：可下载、可分享、刷新后还在。
//! 但有两类交付不是文件：
//!
//! 1. **内联 widget**——一张小图、一行指标、一张表，读者要的是"就在对话里"，不是
//!    又一个需要点开的附件。HTML 直接进聊天卡片，**不写工作区**。
//! 2. **预览地址**——一个真在跑的应用（FastAPI / Vite），产物是"能点的 URL"，
//!    不是磁盘上的某个 .html。地址来自沙箱 provider 的端口映射，不是本进程拼出来的。
//!
//! ## 幂等 / 副作用
//!
//! 两个工具都**不写工作区、不起进程**。`show_widget` 只把 HTML 原样交给前端；
//! `get_preview_url` 只问 provider 一个地址，`command` 是给人和卡片看的运行说明，
//! 工具**不执行**它（docs/design/sandbox-providers.md §8.4）。所以两者都是只读，
//! 但都产出前端可见的制品，因此挂在 `Artifacts` 能力族下。
//!
//! ## 能力缺失时不注册
//!
//! `get_preview_url` 依赖 provider 的 [`PreviewService`]：本地 / 无沙箱的部署没有
//! 端口预览，注册了就是一个必然失败的工具（模型会一直重试）。所以由装配层在
//! `preview.is_none()` 时整个不注册——与 `publish_artifact` 需要工作区才注册同理。
//!
//! `show_widget` 需要文件系统才能解析 `data_files`；没有文件面时仍可注册（只给
//! 内联 HTML 一条路），`data_files` 会被明确拒绝而不是静默忽略。

use std::sync::Arc;

use async_trait::async_trait;
use roostbot_agent::ToolRegistry;
use roostbot_agent::event::AgentEvent;
use roostbot_agent::tool::{Tool, ToolCtx, ToolEffects, ToolError, ToolOutput, ToolSpec};
use roostbot_core::ThreadId;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::agent::AgentToolError;
use crate::fs::FileSystem;

// ---------------------------------------------------------------- 常量

/// 内联渲染一段 HTML。
pub const SHOW_WIDGET_TOOL: &str = "show_widget";
/// 沙箱端口 → 预览面板地址。
pub const GET_PREVIEW_URL_TOOL: &str = "get_preview_url";

/// 两个工具名（注册 / 断言共用一处）。
pub const WIDGET_TOOL_NAMES: &[&str] = &[SHOW_WIDGET_TOOL, GET_PREVIEW_URL_TOOL];

/// 前端按这个 `artifact_type` 认内联 widget
/// （`apps/web/src/pages/ChatAgent/stream/mainEventHandlers.ts` 的 `handleHtmlWidget`）。
pub const HTML_WIDGET_ARTIFACT: &str = "html_widget";
/// 前端按这个 `artifact_type` 认预览面板
/// （`historyHandlers.ts` / `processStreamEvent.ts` 的 `preview_url` 分支）。
pub const PREVIEW_URL_ARTIFACT: &str = "preview_url";

/// `html` 的上限。widget 进的是聊天卡片的 DOM，不是文件：超过这个量级说明选错了
/// 工具（该用 `html-report` + `publish_artifact`）。
pub const MAX_WIDGET_HTML_BYTES: usize = 512 * 1024;

/// `data_files` 注入后的大小上限（与技能正文写的一致：**拒绝而不截断**）。
pub const MAX_WIDGET_DATA_BYTES: usize = 500 * 1024;

/// 一次性最多接受多少个数据文件。
const MAX_DATA_FILES: usize = 20;

/// 可以按原文注入 `window.__WIDGET_DATA__` 的扩展名。
///
/// 只列**文本**类型：`FileSystem` 只有文本读取路径，二进制不该从这里进来
/// （嵌入成 `data:` URL 是调用方的事）。
const TEXT_DATA_EXTENSIONS: &[&str] = &[
    "json", "csv", "tsv", "txt", "md", "html", "xml", "svg", "yaml", "yml", "geojson", "topojson",
];

/// 走「JSON 家族」处理的扩展名：`NaN` / `Infinity` 在 JS 里是合法字面量，
/// 在严格 JSON 里不是，注入前统一改写成 `null`。
const JSON_FAMILY_EXTENSIONS: &[&str] = &["json", "geojson", "topojson"];

// ---------------------------------------------------------------- 后端能力

/// 端口预览能力（由装配层注入）。
///
/// 实现住在上层（`roostbot-api` 的 `sandbox` 模块），因为它要拿到本部署的
/// `SandboxProvider`；工具层只认这个 trait，所以 `roostbot-tools` 不依赖
/// `roostbot-sandbox`（与 `run_command` 只认 `ExecServer` 同一条约定）。
#[async_trait]
pub trait PreviewService: Send + Sync + std::fmt::Debug {
    /// `port` 对应的可访问地址。
    ///
    /// `Ok(None)` = 本部署 / 这台机器**不提供**端口预览。调用方必须回工具错误，
    /// 不能拼一个看起来像真的 URL 出去。
    async fn preview_url(
        &self,
        user_id: &str,
        thread_id: ThreadId,
        port: u16,
    ) -> Result<Option<PreviewUrl>, AgentToolError>;
}

/// 一条预览地址。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewUrl {
    /// 可直接在浏览器打开的地址。
    pub url: String,
    /// 过期时刻（RFC 3339）；`None` = 不主动过期（随机器生命周期）。
    pub expires_at: Option<String>,
}

/// 装配 `show_widget` / `get_preview_url` 需要的东西。
#[derive(Debug, Clone, Default)]
pub struct WidgetToolDeps {
    /// 读 `data_files` 的工作区文件面。没有它 `show_widget` 仍可用，但拒绝 `data_files`。
    pub fs: Option<Arc<dyn FileSystem>>,
    /// 端口预览能力。没有它 `get_preview_url` **整个不注册**。
    pub preview: Option<Arc<dyn PreviewService>>,
    /// 归属判定的主体（由适配层从线程所有者解析，不由模型提供）。
    pub user_id: String,
}

impl WidgetToolDeps {
    /// 只有身份的最小装配：两个工具都不会被注册（都没有后端）。
    #[must_use]
    pub fn new(user_id: impl Into<String>) -> Self {
        Self {
            fs: None,
            preview: None,
            user_id: user_id.into(),
        }
    }

    #[must_use]
    pub fn with_fs(mut self, fs: Arc<dyn FileSystem>) -> Self {
        self.fs = Some(fs);
        self
    }

    #[must_use]
    pub fn with_preview(mut self, preview: Arc<dyn PreviewService>) -> Self {
        self.preview = Some(preview);
        self
    }
}

/// 注册两个交付工具。
///
/// `show_widget` 没有后端也能工作（内联 HTML 一行数据都不需要），所以总是注册；
/// `data_files` 在没有文件面时自己报错，而不是静默忽略。
/// `get_preview_url` 只在有 [`PreviewService`] 时注册——否则它是一个必然失败的
/// 工具，模型会反复重试（与 `publish_artifact` 需要工作区才注册同理）。
#[must_use]
pub fn with_widget_tools(registry: ToolRegistry, deps: WidgetToolDeps) -> ToolRegistry {
    if let Some(preview) = deps.preview {
        registry.register(Arc::new(GetPreviewUrl {
            service: preview,
            user_id: deps.user_id,
        }));
    }
    registry.register(Arc::new(ShowWidget { fs: deps.fs }));
    registry
}

// ------------------------------------------------------------ show_widget

/// `show_widget` 的参数。
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ShowWidgetArgs {
    /// HTML 片段。**不要**带 `<!DOCTYPE>` / `<html>` / `<head>` / `<body>`——
    /// 它会被塞进聊天卡片里已有的 iframe。
    pub html: String,
    /// 卡片标题；省略时用 "Widget"。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// 工作区相对路径的文本文件，内容注入 `window.__WIDGET_DATA__`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_files: Option<Vec<String>>,
}

/// 内联 HTML 制品。
#[derive(Debug)]
pub struct ShowWidget {
    fs: Option<Arc<dyn FileSystem>>,
}

#[async_trait]
impl Tool for ShowWidget {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<ShowWidgetArgs>(
            SHOW_WIDGET_TOOL,
            "把一段 HTML 内联渲染在对话里（图表、指标卡、数据表）。不写工作区、\
             不生成文件：读者要的是「就在对话里」的小图或小表，不是又一个附件。\
             html 是**片段**（不带 doctype/html/head/body），外层元素必须是透明的\
             （宿主画卡片）。data_files 给工作区相对路径的文本文件，内容进\
             `window.__WIDGET_DATA__`，合计上限 500 KB——超了会被拒绝而不是截断。\
             需要用户保存/打印/分享的文档不要用这个，用 html-report + publish_artifact。",
        )
    }

    fn effects(&self) -> ToolEffects {
        // 不写工作区、不起进程：只把 HTML 交给前端。
        ToolEffects::READ_ONLY
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: ShowWidgetArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let html = parsed.html.trim();
        if html.is_empty() {
            return Err(ToolError::InvalidArgs("html 不能为空".to_owned()));
        }
        if html.len() > MAX_WIDGET_HTML_BYTES {
            return Err(ToolError::InvalidArgs(format!(
                "html 太大（{} 字节）：上限 {MAX_WIDGET_HTML_BYTES} 字节。\
                 这么大的内容属于文档而不是 widget——改用 html-report + publish_artifact。",
                html.len()
            )));
        }
        let data = self.load_data_files(parsed.data_files.as_deref()).await?;
        validate_widget_html(html)?;

        let title = parsed
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned);
        // `widget_` 前缀是前端建 id 的依据（`widgetId = "widget-" + artifactId` 的
        // 历史形状保持一致：前端会把下划线换成连字符再拼，见 `handleHtmlWidget`）。
        //
        // 取 simple 串的**后** 8 位：UUIDv7 的前 48 位是毫秒时间戳，只留前 8 位等于
        // 把时间戳截到 65.536 秒一格——同一分钟里生成的两个 widget 会拿到同一个 id，
        // 前端把第二个判成重复事件**直接丢掉**。后 62 位才是随机的，取尾巴 8 位
        // （32 bit）在同一回合的十几个 widget 之间足够，也不必给 `uuid` 加 `v4` 特性。
        let uuid = Uuid::now_v7().simple().to_string();
        let artifact_id = format!("widget_{}", &uuid[uuid.len() - 8..]);

        let mut payload = json!({
            "type": HTML_WIDGET_ARTIFACT,
            "html": html,
        });
        if let Value::Object(object) = &mut payload {
            if let Some(title) = &title {
                object.insert("title".to_owned(), json!(title));
            }
            if !data.is_empty() {
                object.insert("data".to_owned(), json!(data));
            }
        }

        let display = title.clone().unwrap_or_else(|| artifact_id.clone());
        Ok(ToolOutput {
            content: format!("Widget rendered: {display}"),
            preview: format!("内联 widget：{display}"),
            events: vec![AgentEvent::Artifact {
                artifact_type: HTML_WIDGET_ARTIFACT.to_owned(),
                artifact_id,
                payload: payload.clone(),
            }],
            artifact: Some(payload),
        })
    }
}

impl ShowWidget {
    /// 读 `data_files` → `{文件名: 正文}`（重名只保留第一份，与上游一致）。
    async fn load_data_files(
        &self,
        paths: Option<&[String]>,
    ) -> Result<std::collections::BTreeMap<String, String>, ToolError> {
        let Some(paths) = paths else {
            return Ok(std::collections::BTreeMap::new());
        };
        if paths.is_empty() {
            return Ok(std::collections::BTreeMap::new());
        }
        let Some(fs) = self.fs.as_ref() else {
            return Err(ToolError::InvalidArgs(
                "这个部署没有工作区文件面，data_files 不可用：把数据直接内联到 html 里。"
                    .to_owned(),
            ));
        };
        if paths.len() > MAX_DATA_FILES {
            return Err(ToolError::InvalidArgs(format!(
                "data_files 最多 {MAX_DATA_FILES} 个，收到 {}",
                paths.len()
            )));
        }

        let mut data = std::collections::BTreeMap::new();
        let mut total = 0usize;
        for path in paths {
            let path = path.trim();
            if path.is_empty() {
                return Err(ToolError::InvalidArgs("data_files 里有空路径".to_owned()));
            }
            // `.agents` 是技能/记忆的只读挂载点：读得到，但把技能脚本当数据内联进
            // 页面是没有意义的（而且是内容外泄的一条缝）。指一条明路。
            if path.starts_with(".agents/") || path.contains("/.agents/") {
                return Err(ToolError::InvalidArgs(format!(
                    "{path} 在 .agents/ 下，不能作为 widget 数据：先把它复制到任务目录\
                     （write_file <task>/…），再把那一份传给 data_files。"
                )));
            }
            let extension = path
                .rsplit_once('.')
                .map(|(_, extension)| extension.to_ascii_lowercase())
                .unwrap_or_default();
            if !TEXT_DATA_EXTENSIONS.contains(&extension.as_str()) {
                return Err(ToolError::InvalidArgs(format!(
                    "{path} 是二进制或不受支持的扩展名（.{}）：data_files 只接受文本\
                     （{}）。把字节自己嵌成 data: URL 放进 html。",
                    if extension.is_empty() {
                        "?"
                    } else {
                        extension.as_str()
                    },
                    TEXT_DATA_EXTENSIONS.join(" / ")
                )));
            }
            let body = fs
                .read_whole_file(path)
                .await
                .map_err(|err| ToolError::InvalidArgs(format!("读不到 {path}：{err}")))?;
            let body = if JSON_FAMILY_EXTENSIONS.contains(&extension.as_str()) {
                sanitize_json_literals(&body)
            } else {
                body
            };
            total = total.saturating_add(body.len());
            if total > MAX_WIDGET_DATA_BYTES {
                return Err(ToolError::InvalidArgs(format!(
                    "data_files 合计超过 {MAX_WIDGET_DATA_BYTES} 字节上限（拒绝而不是截断）：\
                     先聚合/采样再传，或者改用 html-report + publish_artifact。"
                )));
            }
            let name = path.rsplit('/').next().unwrap_or(path).to_owned();
            // 重名只保留第一份：`__WIDGET_DATA__` 是个字典，后来的会覆盖前者，
            // 静默覆盖比跳过更难查。
            data.entry(name).or_insert(body);
        }
        Ok(data)
    }
}

/// 把 JSON 里的 `NaN` / `Infinity` / `-Infinity` 字面量改写成 `null`。
///
/// pandas 的 `to_json` 会写出这三种字面量：Python 的 `json` 接受、浏览器的
/// `JSON.parse` 不接受。注入前改掉，widget 里的 `JSON.parse` 就不会炸。
fn sanitize_json_literals(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let bytes = body.as_bytes();
    let mut index = 0usize;
    let mut in_string = false;
    while index < bytes.len() {
        // 字符串里的 `"NaN"` 是一个字符串值，不是字面量：只有**结构位置**上的
        // 裸标识符才该改写。`"NaNCount"` 这类键名同理（前一字节是标识符字符）。
        if in_string {
            let ch = body[index..].chars().next().expect("非空");
            out.push(ch);
            index += ch.len_utf8();
            if ch == '\\' {
                // 转义：把下一个字符原样搬过去，`\"` 不会提前收尾。
                if let Some(next) = body[index..].chars().next() {
                    out.push(next);
                    index += next.len_utf8();
                }
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if bytes[index] == b'"' {
            in_string = true;
            out.push('"');
            index += 1;
            continue;
        }
        let previous_is_boundary = index == 0 || !is_ident_byte(bytes[index - 1]);
        if previous_is_boundary {
            // 长的先试：`-Infinity` 必须先于 `Infinity`，否则会留下一个孤立的 `-`。
            let matched = ["-Infinity", "Infinity", "NaN"]
                .into_iter()
                .find(|literal| {
                    let end = index + literal.len();
                    body[index..].starts_with(literal)
                        && (end >= bytes.len() || !is_ident_byte(bytes[end]))
                });
            if let Some(literal) = matched {
                out.push_str("null");
                index += literal.len();
                continue;
            }
        }
        let ch = body[index..].chars().next().expect("非空");
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

/// widget HTML 的拒收规则。
///
/// 每条都是**渲染后才不可挽回**的问题，所以是拒绝而不是警告：`position: fixed`
/// 会让宿主算出的高度塌成 0，第二个体积观测器与宿主打架，`parent.postMessage`
/// 与 `window.top` 是跨出 iframe 的路。外层元素带背景/边框/圆角则是宿主画了
/// 卡片、widget 又画一层，视觉上是一张卡嵌在另一张里。
fn validate_widget_html(html: &str) -> Result<(), ToolError> {
    let mut issues = Vec::new();
    if strip_css_whitespace(html).contains("position:fixed") {
        issues.push("`position: fixed` 会破坏 iframe 自动高度，改用 `position: relative`");
    }
    if html.contains("new ResizeObserver") || html.contains("newResizeObserver") {
        issues.push("不要自己 `new ResizeObserver`：宿主已经在量这个 widget，两个观测器会打架");
    }
    if html.contains("parent.postMessage") || html.contains("window.parent.postMessage") {
        issues.push("不要 `parent.postMessage`：唯一的出口是 `sendPrompt()`");
    }
    if html.contains("window.top") {
        issues.push("不要读 `window.top`：iframe 里跨不出去");
    }
    if html.contains("window.parent") {
        issues.push("不要读 `window.parent`：iframe 里跨不出去；徽标/通知走 `sendPrompt()`");
    }
    if outer_element_sets_surface(html) {
        issues.push(
            "最外层元素设了 background / border / border-radius：卡片由宿主画，\
             外层必须是透明的，样式加在内层元素上",
        );
    }
    if issues.is_empty() {
        return Ok(());
    }
    let mut message = String::from(
        "Widget HTML rejected — fix the following issues and call show_widget again:\n",
    );
    for issue in &issues {
        message.push_str("  - ");
        message.push_str(issue);
        message.push('\n');
    }
    message.push_str(
        "\n外层元素必须透明（无 background / border / border-radius），不要用 \
         `position: fixed`、不要自己装 ResizeObserver、不要碰 parent/top。",
    );
    Err(ToolError::InvalidArgs(message))
}

/// 去掉全部空白，好让 `position :  fixed` / `position:\n  fixed` 这类写法也被认出来。
///
/// 只在**属性值**层面做判定，所以粗暴地去空白是安全的：它会同时把
/// `position:relative` 变成 `position:relative`（不变），不会造出假的 `position:fixed`。
fn strip_css_whitespace(html: &str) -> String {
    html.chars().filter(|ch| !ch.is_whitespace()).collect()
}

/// 最外层元素是否设了背景/边框/圆角。
///
/// 只看**第一个开标签**的 `style`：内层元素带卡片样式是正确写法，只有最外层
/// 不许。找第一个 `<tag>`（跳过注释与 doctype），读它的 `style` 属性。
fn outer_element_sets_surface(html: &str) -> bool {
    let Some(tag) = first_open_tag(html) else {
        return false;
    };
    let Some(style) = tag_style_attribute(tag) else {
        return false;
    };
    let compact = style.replace(' ', "").to_ascii_lowercase();
    let has_background = compact.split(';').any(|rule| {
        let Some((property, value)) = rule.split_once(':') else {
            return false;
        };
        if property != "background" && property != "background-color" {
            return false;
        }
        let value = value.trim();
        !value.is_empty() && value != "transparent" && value != "none"
    });
    let has_border = compact.split(';').any(|rule| {
        let Some((property, value)) = rule.split_once(':') else {
            return false;
        };
        // `border` / `border-color` / `border-width`… 都算（`border: none` 不算）。
        if !(property == "border" || property.starts_with("border-")) {
            return false;
        }
        let value = value.trim();
        !value.is_empty() && value != "none" && value != "0" && value != "0px"
    });
    let has_radius = compact.split(';').any(|rule| {
        let Some((property, value)) = rule.split_once(':') else {
            return false;
        };
        if property != "border-radius" {
            return false;
        }
        let value = value.trim();
        !value.is_empty() && value != "0" && value != "0px"
    });
    has_background || has_border || has_radius
}

/// HTML 的第一个开标签（跳过 `<!-- -->` / `<!doctype>`）。
fn first_open_tag(html: &str) -> Option<&str> {
    let mut rest = html;
    loop {
        let start = rest.find('<')?;
        rest = &rest[start..];
        if rest.starts_with("<!--") {
            let end = rest.find("-->")?;
            rest = &rest[end + 3..];
            continue;
        }
        if rest.starts_with("<!") || rest.starts_with("<?") {
            let end = rest.find('>')?;
            rest = &rest[end + 1..];
            continue;
        }
        if rest.starts_with("</") {
            let end = rest.find('>')?;
            rest = &rest[end + 1..];
            continue;
        }
        let end = rest.find('>')?;
        return Some(&rest[..=end]);
    }
}

/// 开标签上的 `style` 属性值。
fn tag_style_attribute(tag: &str) -> Option<&str> {
    let lower = tag.to_ascii_lowercase();
    let position = lower.find("style")?;
    // 必须是属性名而不是某个属性值里的子串：`style` 前面得是空白。
    let before = tag[..position].chars().next_back();
    if before.is_some_and(|ch| !ch.is_whitespace()) {
        return None;
    }
    let rest = &tag[position + "style".len()..];
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let rest = &rest[quote.len_utf8()..];
    let end = rest.find(quote)?;
    Some(&rest[..end])
}

// ------------------------------------------------------- get_preview_url

/// `get_preview_url` 的参数。
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct GetPreviewUrlArgs {
    /// 沙箱里监听的那个端口（1..=65535）。
    pub port: u16,
    /// 怎么把服务跑起来——**给人看的运行说明**。工具不执行它。
    pub command: String,
    /// 卡片标题；省略时用 "App on port {port}"。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// 落在预览面板里的应用内路径（如 `/dashboard`）。工具按字面规范化，不请求它。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// 沙箱端口的预览地址。
#[derive(Debug)]
pub struct GetPreviewUrl {
    service: Arc<dyn PreviewService>,
    user_id: String,
}

#[async_trait]
impl Tool for GetPreviewUrl {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<GetPreviewUrlArgs>(
            GET_PREVIEW_URL_TOOL,
            "把沙箱里已经在跑的服务暴露到右侧预览面板，返回可访问的 URL，并在聊天里\
             生成预览卡片。**它不启动你的服务**：先用 run_command 后台起服务\
             （`… > /tmp/app.log 2>&1 &`），再单独前台轮询到端口有应答，最后再调这个\
             工具。command 是给人和卡片看的运行说明，不会被这个工具执行。端口没在\
             监听时预览是空白，没有重试循环。工作区重启后进程不会复活，重跑同一条\
             command 即可（写成幂等的）。",
        )
    }

    fn effects(&self) -> ToolEffects {
        // 只问 provider 一个地址；不起进程、不写工作区。
        ToolEffects::READ_ONLY
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: GetPreviewUrlArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        if parsed.port == 0 {
            return Err(ToolError::InvalidArgs(
                "port 必须是 1..=65535：0 不是可以预览的端口".to_owned(),
            ));
        }
        let command = parsed.command.trim();
        if command.is_empty() {
            return Err(ToolError::InvalidArgs(
                "command 不能为空：写清怎么把服务跑起来（人和卡片都靠它）".to_owned(),
            ));
        }
        let path = parsed.path.as_deref().and_then(normalize_app_path);

        let resolved = self
            .service
            .preview_url(&self.user_id, ctx.thread_id, parsed.port)
            .await
            .map_err(AgentToolError::into_tool_error)?;
        let Some(resolved) = resolved else {
            // 能力缺失不是模型的错，但也不能装作成功：给一句能照做的话。
            return Err(ToolError::Failed(
                "preview URLs are not supported in this deployment：这台 provider 不提供\
                 端口预览。把同样的内容做成自包含的 html-report 文件，用 publish_artifact\
                 交付。"
                    .to_owned(),
            ));
        };

        // 应用内路径拼在 provider 给的基础地址后面（provider 的 URL 可能带自己的
        // 前缀与签名，所以只做尾部拼接，不解析重写）。
        let url = match &path {
            Some(path) => format!("{}{}", resolved.url.trim_end_matches('/'), path),
            None => resolved.url.clone(),
        };
        let title = parsed
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map_or_else(|| format!("App on port {}", parsed.port), str::to_owned);
        let artifact_id = format!("preview_{}", parsed.port);

        let mut payload = json!({
            "type": PREVIEW_URL_ARTIFACT,
            "port": parsed.port,
            "title": title,
            "command": command,
            "url": url,
        });
        if let Value::Object(object) = &mut payload {
            if let Some(path) = &path {
                object.insert("path".to_owned(), json!(path));
            }
            if let Some(expires_at) = &resolved.expires_at {
                object.insert("expires_at".to_owned(), json!(expires_at));
            }
        }

        Ok(ToolOutput {
            content: format!("Preview URL for port {}: {url}", parsed.port),
            preview: format!("预览：{title}"),
            events: vec![AgentEvent::Artifact {
                artifact_type: PREVIEW_URL_ARTIFACT.to_owned(),
                artifact_id,
                payload: payload.clone(),
            }],
            artifact: Some(payload),
        })
    }
}

/// 把应用内路径规范化成以 `/` 开头、没有 `..` 的相对路径。
///
/// 只做**词法**规范化，不请求这个地址：工具不验证路径是否存在，那是服务端的事。
///
/// 路径段与查询串分开处理。**查询串与片段原样保留**（不做百分号解码）：那里
/// `%26` 与 `&` 是两种不同的东西，整体解码会把 `/dash?label=A%26B` 变成
/// `label=A&B`——一个用户没写的双参数查询；`%23` 解码成 `#` 更会把后半段变成
/// 片段。路径段本身也原样保留转义，只有**判断是不是 `.` / `..` / 空段**时才解码，
/// 所以 `%2E%2E` 这种写法同样收敛得住，输出仍是用户写的那份转义。
fn normalize_app_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // 绝对 URL 不接受：那是另一个地址，不是"应用内路径"。
    if trimmed.contains("://") {
        return None;
    }
    // 先按 `?` / `#` 切开，只规范化路径部分；其余原样拼回去。
    let (before_fragment, fragment) = match trimmed.split_once('#') {
        Some((head, fragment)) => (head, Some(fragment)),
        None => (trimmed, None),
    };
    let (path_part, query) = match before_fragment.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (before_fragment, None),
    };
    let mut segments: Vec<&str> = Vec::new();
    for segment in path_part.split('/') {
        let segment = segment.trim();
        // 判定用解码后的值（`%2E%2E` 也是 `..`），输出用原文。
        let decoded = percent_decode(segment);
        match decoded.as_str() {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            _ => segments.push(segment),
        }
    }
    let mut path = format!("/{}", segments.join("/"));
    if let Some(query) = query {
        path.push('?');
        path.push_str(query);
    }
    if let Some(fragment) = fragment {
        path.push('#');
        path.push_str(fragment);
    }
    Some(path)
}

/// 只解 `%XX`（够用于路径）；非法转义原样保留。
fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_literals_become_null() {
        assert_eq!(
            sanitize_json_literals(r#"{"a": NaN, "b": Infinity, "c": -Infinity}"#),
            r#"{"a": null, "b": null, "c": null}"#
        );
    }

    #[test]
    fn identifiers_containing_nan_are_left_alone() {
        // 属性名 / 字符串里的 "NaN" 不是字面量，不能动。
        assert_eq!(
            sanitize_json_literals(r#"{"NaNCount": 1, "name": "NaN"}"#),
            r#"{"NaNCount": 1, "name": "NaN"}"#
        );
    }

    #[test]
    fn app_paths_are_normalized() {
        assert_eq!(
            normalize_app_path("/dash//../board?x=1").as_deref(),
            Some("/board?x=1")
        );
        assert_eq!(normalize_app_path("board").as_deref(), Some("/board"));
        // `%2F` 是**编码过的**斜杠，解码它会凭空多出一级路径，所以原样保留。
        assert_eq!(normalize_app_path("%2Fboard").as_deref(), Some("/%2Fboard"));
        // 转义过的 `..` 同样收敛得住。
        assert_eq!(normalize_app_path("/a/%2E%2E/b").as_deref(), Some("/b"));
        // 绝对 URL 不是"应用内路径"。
        assert_eq!(normalize_app_path("https://example.com/app"), None);
        assert_eq!(normalize_app_path("   "), None);
    }

    /// 查询串与片段不做解码：`%26` 是值里的字面 `&`，解码它就变成了两个参数；
    /// `%23` 解码成 `#` 会把后半段变成片段。
    #[test]
    fn query_and_fragment_keep_their_escaping() {
        assert_eq!(
            normalize_app_path("/dashboard?label=A%26B").as_deref(),
            Some("/dashboard?label=A%26B")
        );
        assert_eq!(
            normalize_app_path("/dashboard?q=a%23b").as_deref(),
            Some("/dashboard?q=a%23b")
        );
        // 片段也原样保留。
        assert_eq!(
            normalize_app_path("/report#section%202").as_deref(),
            Some("/report#section%202")
        );
    }

    /// widget 的 artifact id 必须真的互不相同：取 UUIDv7 前 8 位等于把毫秒时间戳
    /// 截到 65.536 秒一格，同一分钟的两个 widget 会撞成同一个 id，前端把第二个
    /// 当重复事件丢掉。这条钉住"连续生成也各不相同"。
    #[test]
    fn widget_artifact_ids_do_not_collide() {
        // 同一毫秒内连续生成，模拟一个回合里连着画好几张图。
        let ids: std::collections::BTreeSet<String> = (0..256)
            .map(|_| {
                let uuid = Uuid::now_v7().simple().to_string();
                format!("widget_{}", &uuid[uuid.len() - 8..])
            })
            .collect();
        assert_eq!(ids.len(), 256, "256 个 id 必须互不相同");
    }

    #[test]
    fn outer_wrapper_surface_is_rejected() {
        let bad = r#"<div style="background: var(--color-bg-card); padding: 8px"></div>"#;
        let err = validate_widget_html(bad).expect_err("外层带背景要拒收");
        assert!(err.to_string().contains("Widget HTML rejected"), "{err}");
        let transparent = r#"<div style="background: transparent; border: none"></div>"#;
        assert!(validate_widget_html(transparent).is_ok());
        // 内层带卡片样式是正确写法。
        let inner = r#"<div><div style="background: #fff; border-radius: 8px"></div></div>"#;
        assert!(validate_widget_html(inner).is_ok());
    }

    #[test]
    fn fixed_position_and_observers_are_rejected() {
        for html in [
            r#"<div style="position: fixed"></div>"#,
            r#"<div style="position:fixed"></div>"#,
            r#"<div style="position :  fixed"></div>"#,
        ] {
            assert!(
                validate_widget_html(html).is_err(),
                "应当拒收 position:fixed：{html}"
            );
        }
        assert!(validate_widget_html(r#"<div style="position: relative"></div>"#).is_ok());
        assert!(validate_widget_html("<script>new ResizeObserver(() => {})</script>").is_err());
        assert!(validate_widget_html("<script>window.top.location</script>").is_err());
        assert!(validate_widget_html("<script>parent.postMessage('x','*')</script>").is_err());
    }
}
