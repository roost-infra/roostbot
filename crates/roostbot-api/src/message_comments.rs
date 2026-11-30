//! 排队中的文件评论：下一次 send 把它们带进这一轮的上下文。
//!
//! 用户在文件上留的评论（`anchor` 记着位置、`body` 是要说的话）可以先"排"在
//! 某个线程上（`delivery = queued`）。这条线程**下一次**发消息时，服务端把这批
//! 评论领出来、渲染成一段上下文交给模型，并把它们置成 `sent`
//! （[`ArtifactStore::deliver_queued_comments`] 在一个存储动作里做，所以并发
//! 两次 send 不会重复带同一批）。
//!
//! ## 注入落点（与 prefix 缓存的关系）
//!
//! 与消息级技能（[`crate::message_skills`]）同一条规矩：**历史尾部追加一条临时
//! 消息**，不是 system、不落 items。
//!
//! ```text
//! system: 会话级头部（逐字节稳定）
//! … 历史 …
//! user:  本轮这句话
//! user:  <skill name="…">…</skill>            ← 点名的技能（若有）
//! user:  [File comments] …一行一条评论…        ← 本模块，只在这一轮
//! ```
//!
//! 为什么不是 issue #198 里写的 "system/上下文"：system 是请求的第 0 条，改它
//! 等于整段前缀失效（`docs/adr/0009`）。尾部临时消息既进上下文，又只影响尾部
//! token，且下一轮的历史投影里没有它。`"[File comments]"` 已进
//! `roostbot_agent::prefix_diag::EPHEMERAL_MARKERS`，前缀诊断不会把它算进稳定前缀。
//!
//! ## 形状
//!
//! 一条评论给出 issue #198 要求的那几项：`comment_id`、`anchor.label`、
//! `anchor.quote`、位置（`path` / `lines` / `page` / `cells`）、以及用户原话。
//! 一段文字截到 [`SHOWN_TEXT_CHARS`]，锚点上的引用截到 [`SHOWN_ANCHOR_CHARS`]：
//! 一条评论能带 2000 字引用，直接塞满 50 条会把上下文挤掉。

use roostbot_store::{ArtifactComment, CommentAnchor};

/// 一次 send 最多带多少条排队评论（前端 `MAX_COMMENTS_PER_SEND`）。
pub const MAX_COMMENTS_PER_SEND: usize = 50;

/// 一条评论的**原话**最多带多少字符（前端 `SHOWN_CHARS`）。
pub const SHOWN_TEXT_CHARS: usize = 500;

/// 一条评论的 `label` / `quote` 最多带多少字符（前端 `SHOWN_ANCHOR_CHARS`）。
pub const SHOWN_ANCHOR_CHARS: usize = 200;

/// `area` 的位置里最多列几个元素（再多就把这一行撑爆了；`count` 仍然是全量）。
const AREA_ELEMENTS_SHOWN: usize = 3;

/// 注入文本的开头。前缀诊断（`prefix_diag::EPHEMERAL_MARKERS`）认它。
pub const COMMENT_INJECTION_MARKER: &str = "[File comments]";

/// 一条要进上下文的评论。`path` 是文件在工作区里的相对路径（领取时由存储层
/// 一起返回，见 `ArtifactStore::deliver_queued_comments`）。
#[derive(Debug, Clone)]
pub struct InjectedComment {
    pub comment_id: String,
    /// 文件在工作区里的相对路径（模型靠它 `read_file`）。
    pub path: String,
    /// 评论时的文件标题（没有就用文件名）。
    pub title: Option<String>,
    /// 写这条评论的人。提示里点名它，模型不会把别人的话当成发信人自己说的。
    pub author: Option<String>,
    pub anchor: Option<CommentAnchor>,
    /// 用户原话（根评论正文）。
    pub body: String,
    /// 评论线程里的追问（`seq` 升序）。一条评论常常是"原要求"+"改成这样"，
    /// 只带根正文会让模型按旧要求做事。
    pub replies: Vec<String>,
}

impl InjectedComment {
    /// 从落库的评论 + 文件路径拼一条。时间戳/作者不进提示词：模型要知道的是
    /// "哪一行、原话是什么"，不是谁在什么时候写的。
    #[must_use]
    pub fn new(comment: &ArtifactComment, path: String, replies: Vec<String>) -> Self {
        Self {
            comment_id: comment.id.to_string(),
            path,
            title: comment.title.clone(),
            author: Some(comment.author.clone()).filter(|author| !author.trim().is_empty()),
            anchor: comment.anchor.clone(),
            body: comment.body.clone(),
            replies,
        }
    }
}

/// 用户发送评论时在读哪里（前端 `ArtifactReading`，issue #239）。
///
/// `auto` 已由前端解析成这两个值：`chat` = 对话在屏幕上，完整回答进对话；
/// `file` = 用户在文件旁阅读，对话里给简短结论、细节贴着评论讲。后端只负责
/// 把这句话带给模型——"评论下的完整回答"需要 agent 侧回写评论线程，另做。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentReading {
    Chat,
    File,
}

impl CommentReading {
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "chat" => Some(Self::Chat),
            "file" => Some(Self::File),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::File => "file",
        }
    }
}

/// 渲染成一段临时消息（不带阅读位置，排队领取的旧口径）。
#[must_use]
pub fn render(comments: &[InjectedComment]) -> String {
    render_with_reading(comments, None)
}

/// 同 [`render`]，但带上 user 发送时的阅读位置（"立即发送"路径）。
#[must_use]
pub fn render_with_reading(
    comments: &[InjectedComment],
    reading: Option<CommentReading>,
) -> String {
    if comments.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    out.push_str(COMMENT_INJECTION_MARKER);
    out.push('\n');
    out.push_str(
        "下面是用户停在你正在处理的文件上留下的评论，一条一个位置。\
         每条都带着位置与用户原话：按位置理解它说的是哪里，按原话照办。\n",
    );
    match reading {
        Some(CommentReading::Chat) => {
            out.push_str("用户发送这批评论时在对话里阅读：完整回答写进对话。\n");
        }
        Some(CommentReading::File) => {
            out.push_str(
                "用户发送这批评论时在文件旁阅读：对话里给简短结论，细节按每条评论逐条对应。\n",
            );
        }
        None => {}
    }
    for comment in comments.iter().take(MAX_COMMENTS_PER_SEND) {
        out.push('\n');
        out.push_str("- ");
        out.push_str(&comment.path);
        if let Some(title) = comment.title.as_deref().filter(|title| !title.is_empty())
            && title != comment.path
        {
            out.push('（');
            out.push_str(&clip(title, SHOWN_ANCHOR_CHARS));
            out.push('）');
        }
        if let Some(place) = place_of(comment.anchor.as_ref()) {
            out.push(' ');
            out.push_str(&place);
        }
        out.push('\n');
        out.push_str("  comment_id: ");
        out.push_str(&comment.comment_id);
        out.push('\n');
        if let Some(anchor) = comment.anchor.as_ref() {
            if let Some(label) = anchor_label(anchor) {
                out.push_str("  锚点: ");
                out.push_str(&clip(label, SHOWN_ANCHOR_CHARS));
                out.push('\n');
            }
            if let Some(quote) = anchor_quote(anchor) {
                out.push_str("  引用: ");
                out.push_str(&clip(quote, SHOWN_ANCHOR_CHARS));
                out.push('\n');
            }
        }
        if let Some(author) = comment.author.as_deref() {
            out.push_str("  评论人: ");
            out.push_str(&clip(author, SHOWN_ANCHOR_CHARS));
            out.push('\n');
        }
        out.push_str("  用户原话: ");
        out.push_str(&clip(&comment.body, SHOWN_TEXT_CHARS));
        out.push('\n');
        for reply in &comment.replies {
            out.push_str("  追问: ");
            out.push_str(&clip(reply, SHOWN_TEXT_CHARS));
            out.push('\n');
        }
    }
    out
}

/// 位置：行号 / 页 / 单元格 / 元素个数。前端 `anchorKinds` 的口径，用中文短句。
fn place_of(anchor: Option<&CommentAnchor>) -> Option<String> {
    let anchor = anchor?;
    Some(match anchor {
        CommentAnchor::Text(text) => {
            if let Some(lines) = text.lines.as_deref() {
                format!("（第 {lines} 行）")
            } else if let Some(page) = text.page {
                format!("（第 {page} 页）")
            } else {
                "（文字）".to_owned()
            }
        }
        CommentAnchor::Block(block) => format!("（源码第 {} 行）", block.lines),
        // 元素靠 `path` 认：只写"元素"等于没给位置。
        CommentAnchor::Element(spot) | CommentAnchor::Named(spot) => spot
            .path
            .as_deref()
            .filter(|path| !path.trim().is_empty())
            .map_or_else(|| "（元素）".to_owned(), |path| format!("（元素 {path}）")),
        CommentAnchor::Cells(cells) => {
            let ranges: Vec<&str> = cells.ranges.iter().map(|r| r.range.as_str()).collect();
            if let Some(sheet) = cells.sheet.as_deref() {
                format!("（表格 {sheet}!{}）", ranges.join(", "))
            } else {
                format!("（单元格 {}）", ranges.join(", "))
            }
        }
        CommentAnchor::Region(region) => {
            let count = region.boxes.len();
            match region.boxes.first().and_then(|box_| box_.page) {
                Some(page) => format!("（第 {page} 页上的 {count} 个框）"),
                None => format!("（图片上的 {count} 个框）"),
            }
        }
        CommentAnchor::Area(area) => {
            // 列出的元素各在哪里：拖出来的区域里，模型要知道覆盖了哪几段。
            let parts: Vec<String> = area
                .elements
                .iter()
                .filter_map(|element| {
                    element
                        .lines
                        .as_deref()
                        .map(|lines| format!("第 {lines} 行"))
                        .or_else(|| element.path.clone())
                })
                .take(AREA_ELEMENTS_SHOWN)
                .collect();
            if parts.is_empty() {
                format!("（区域，共 {} 个元素）", area.count)
            } else {
                format!("（区域，共 {} 个元素：{}）", area.count, parts.join("、"))
            }
        }
    })
}

/// 锚点的标签（7 种 kind 里所有带 `label` 的）。
fn anchor_label(anchor: &CommentAnchor) -> Option<&str> {
    let label = match anchor {
        CommentAnchor::Element(spot) | CommentAnchor::Named(spot) => spot.label.as_deref(),
        CommentAnchor::Text(text) => text.label.as_deref(),
        CommentAnchor::Block(block) => block.label.as_deref(),
        CommentAnchor::Cells(cells) => cells.sheet.as_deref(),
        CommentAnchor::Region(region) => region.label.as_deref(),
        CommentAnchor::Area(area) => area.label.as_deref(),
    };
    label.filter(|label| !label.trim().is_empty())
}

/// 锚点的引用（元素/文字/块/区域元素上的 `quote`）。
fn anchor_quote(anchor: &CommentAnchor) -> Option<&str> {
    let quote = match anchor {
        CommentAnchor::Element(spot) | CommentAnchor::Named(spot) => spot.quote.as_deref(),
        CommentAnchor::Text(text) => text.quote.as_deref(),
        CommentAnchor::Block(block) => block.quote.as_deref(),
        // 表格的"引用"是单元格的值，别把它当引用贴上去：一串数字模型读不出上下文。
        CommentAnchor::Cells(_) | CommentAnchor::Region(_) => None,
        CommentAnchor::Area(area) => area
            .elements
            .iter()
            .find_map(|element| element.quote.as_deref()),
    };
    quote.filter(|quote| !quote.trim().is_empty())
}

/// 按**字符**截断（不是字节）：中文/emoji 不能被切成半个。
fn clip(text: &str, limit: usize) -> String {
    let mut out: String = text.chars().take(limit).collect();
    if text.chars().count() > limit {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_store::CommentDelivery;
    use uuid::Uuid;

    fn comment(body: &str, anchor: Option<CommentAnchor>) -> ArtifactComment {
        ArtifactComment {
            id: Uuid::now_v7(),
            artifact_id: Uuid::now_v7(),
            version_seq: None,
            author: "alice".to_owned(),
            body: body.to_owned(),
            anchor,
            delivery: CommentDelivery::Queued,
            thread_id: None,
            file_sha256: None,
            title: None,
            created_at: "2026-11-29T00:00:00Z".to_owned(),
            updated_at: "2026-11-29T00:00:00Z".to_owned(),
            deleted_at: None,
        }
    }

    #[test]
    fn empty_list_renders_nothing() {
        assert_eq!(render(&[]), "");
    }

    /// 一条评论的注入带上 issue #198 要求的每一项：id、标签、引用、位置、原话。
    #[test]
    fn a_comment_carries_its_anchor_and_words() {
        let anchor: CommentAnchor = serde_json::from_value(serde_json::json!({
            "kind": "block",
            "lines": "14-15",
            "label": "需求",
            "quote": "光模块需求翻倍"
        }))
        .expect("合法 anchor");
        let comment = comment("这里改成 2027", Some(anchor));
        let text = render(&[InjectedComment::new(
            &comment,
            "reports/a.md".to_owned(),
            Vec::new(),
        )]);
        assert!(text.starts_with(COMMENT_INJECTION_MARKER), "{text}");
        assert!(text.contains("reports/a.md"), "{text}");
        assert!(text.contains("源码第 14-15 行"), "{text}");
        assert!(text.contains(&comment.id.to_string()), "{text}");
        assert!(text.contains("锚点: 需求"), "{text}");
        assert!(text.contains("引用: 光模块需求翻倍"), "{text}");
        assert!(text.contains("用户原话: 这里改成 2027"), "{text}");
    }

    #[test]
    fn a_comment_without_an_anchor_still_renders() {
        let comment = comment("这句整体重写", None);
        let text = render(&[InjectedComment::new(
            &comment,
            "reports/a.md".to_owned(),
            Vec::new(),
        )]);
        assert!(text.contains("用户原话: 这句整体重写"), "{text}");
        assert!(!text.contains("锚点:"), "{text}");
    }

    #[test]
    fn cells_report_their_sheet_and_ranges() {
        let anchor: CommentAnchor = serde_json::from_value(serde_json::json!({
            "kind": "cells",
            "sheet": "Model",
            "ranges": [{ "range": "D3:D6" }, { "range": "F3:F6" }]
        }))
        .expect("合法 anchor");
        let comment = comment("这两列换一下", Some(anchor));
        let text = render(&[InjectedComment::new(
            &comment,
            "q3.xlsx".to_owned(),
            Vec::new(),
        )]);
        assert!(text.contains("表格 Model!D3:D6, F3:F6"), "{text}");
        assert!(!text.contains("引用:"), "{text}");
    }

    #[test]
    fn long_text_is_clipped_by_chars_not_bytes() {
        let body = "字".repeat(SHOWN_TEXT_CHARS + 10);
        let comment = comment(&body, None);
        let text = render(&[InjectedComment::new(
            &comment,
            "a.md".to_owned(),
            Vec::new(),
        )]);
        assert!(text.contains('…'), "{text}");
        let line = text
            .lines()
            .find(|line| line.starts_with("  用户原话: "))
            .expect("有原话行");
        // 前缀 + 500 个字 + 省略号。
        assert_eq!(
            line.chars().count(),
            "  用户原话: ".chars().count() + 500 + 1
        );
    }

    #[test]
    fn at_most_the_limit_is_rendered() {
        let comments: Vec<InjectedComment> = (0..MAX_COMMENTS_PER_SEND + 5)
            .map(|index| {
                InjectedComment::new(
                    &comment(&format!("第 {index} 条"), None),
                    format!("f{index}.md"),
                    Vec::new(),
                )
            })
            .collect();
        let text = render(&comments);
        assert_eq!(
            text.matches("  comment_id: ").count(),
            MAX_COMMENTS_PER_SEND
        );
    }
}
