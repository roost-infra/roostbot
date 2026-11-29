//! 评论锚点：一条评论钉在文件哪个位置。
//!
//! 形状就是前端 `apps/web/src/types/artifacts.ts` 的 `ArtifactCommentAnchor`
//! （dsalpha PR #91 的协议）：7 种 `kind`，每种只带自己的字段。前端用
//! `Only<T>` 把别的 kind 的字段标成 `never`，所以这里每种 kind 都
//! `deny_unknown_fields`——**跨 kind 的字段是错误，不是宽容**：宽容会让
//! "block 的 lines 落进 text"这种漂移静默通过，而 pin 的位置就错了。
//!
//! 两件刻意的事：
//!
//! 1. **数值字段用宽类型（`i64`/`f64`），范围在 [`CommentAnchor::validate`] 里查**。
//!    否则 `page: 0` 会变成 serde 的"字段类型不对"，错误码不是我们的
//!    `invalid_anchor`，调用方拿不到可解释的原因。
//! 2. **长度上限按字符数**（`chars().count()`），与前端 `text.length`
//!    （UTF-16 code unit）在中文上一致；emoji 上略有差异，宁可多放过一个，
//!    也不要按字节拒掉一条中文评论。
//!
//! 上限与前端 `pageProtocol.ts` 的 `ANCHOR_LIMITS` / `MAX_*` 逐项对齐：
//! path 1000 / label 300 / quote 2000 / prefix,suffix 200 / detail 1000；
//! sheet 300；cells 与 boxes 各 ≤ 64；area 2..=64 个 element、count ≤ 500；
//! page 1..=100_000；坐标是 0..=1 的分数。

use serde::{Deserialize, Serialize};

/// `path` 上限（前端 `ANCHOR_LIMITS.path`）。
pub const MAX_ANCHOR_PATH: usize = 1000;
/// `label` / `sheet` 上限（前端 `ANCHOR_LIMITS.label`）。
pub const MAX_ANCHOR_LABEL: usize = 300;
/// `quote` / `values` 上限（前端 `ANCHOR_LIMITS.quote` 与 `MAX_SELECTION`）。
pub const MAX_ANCHOR_QUOTE: usize = 2000;
/// `prefix` / `suffix` 上限（前端 `ANCHOR_LIMITS.prefix` / `suffix`）。
pub const MAX_ANCHOR_AROUND: usize = 200;
/// `detail` 上限（dsalpha 的 `detail` 字段）。
pub const MAX_ANCHOR_DETAIL: usize = 1000;
/// 一条评论最多列多少个单元格范围（前端 `MAX_CELL_RANGES`）。
pub const MAX_ANCHOR_CELL_RANGES: usize = 64;
/// 一条评论最多几个框（前端 `MAX_REGION_BOXES`）。
pub const MAX_ANCHOR_BOXES: usize = 64;
/// 一个 area 最多列多少个元素（前端 `MAX_AREA_ELEMENTS`）。
pub const MAX_ANCHOR_AREA_ELEMENTS: usize = 64;
/// 一个 area 最多数到多少个元素（前端 `MAX_AREA_COUNT`）。
pub const MAX_ANCHOR_AREA_COUNT: i64 = 500;
/// PDF 页号上限（前端 `page` 的 `lte(100_000)`）。
pub const MAX_ANCHOR_PAGE: i64 = 100_000;
/// 框与 area 的 rect 允许越过的边（前端 `EDGE_SLACK`，四舍五入的余量）。
pub const ANCHOR_EDGE_SLACK: f64 = 0.001;
/// `picture`（服务端写给 agent 的框内图像）的上限，防一次请求撑爆 body。
pub const MAX_ANCHOR_PICTURE: usize = 2_000_000;

/// 非法锚点。`code` 是 HTTP 错误体里的 `code`，`reason` 说明是哪个字段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnchorError {
    pub code: &'static str,
    pub reason: String,
}

impl AnchorError {
    fn new(reason: impl Into<String>) -> Self {
        Self {
            code: "invalid_anchor",
            reason: reason.into(),
        }
    }

    /// 落库时的形状转换失败（老行 / 手写 SQL 写进了别的形状）。
    #[must_use]
    pub fn malformed(reason: impl Into<String>) -> Self {
        Self::new(reason)
    }
}

impl std::fmt::Display for AnchorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.reason)
    }
}

impl std::error::Error for AnchorError {}

/// pin 在它自己的框里的位置，按框的宽高取分数。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnchorPoint {
    pub x: f64,
    pub y: f64,
}

/// area 当年在文档里的位置，按文档滚动尺寸取分数。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnchorRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// 图片或 PDF 页上的一个框（一次点击是零尺寸的框，即一个点），按所在面取分数。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegionBox {
    /// 所在的 PDF 页；图片上没有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<i64>,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    /// 这个框的图像，发出评论时由服务端写入。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture: Option<String>,
}

/// 表格里的一段单元格，`"D3:D6"`，以及它当时显示的值。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CellRange {
    pub range: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<String>,
}

/// 一个 area 的元素：按元素锚点命名，或按 Markdown 块锚点命名（`lines`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AreaElement {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
}

/// element / named / text 共有的"按路径或文字钉住"的字段。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpotAnchor {
    /// 从最近的带 id 的祖先算起的 CSS 路径。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// 选中的文字，或元素当时显示的文本。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suffix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point: Option<AnchorPoint>,
}

/// 选中的文字：还要记它在源码的哪几行，或在 PDF 的第几页。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextAnchor {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suffix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point: Option<AnchorPoint>,
    /// Markdown / 代码文件里的源码行，`"7"` 或 `"14-15"`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<String>,
    /// PDF 的页号，1 起。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<i64>,
}

/// Markdown 块，或代码文件里连续的几行：靠文字与行号一起认回来。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockAnchor {
    /// 必填：源码行，`"7"` 或 `"14-15"`。
    pub lines: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point: Option<AnchorPoint>,
}

/// 表格的若干段单元格。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CellsAnchor {
    /// 工作表名；CSV 没有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet: Option<String>,
    /// 必填，非空，最多 [`MAX_ANCHOR_CELL_RANGES`] 段。
    pub ranges: Vec<CellRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point: Option<AnchorPoint>,
}

/// 图片或 PDF 页上的框（或点）：同一页有就有，全没有就全没有。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegionAnchor {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// 必填，非空，最多 [`MAX_ANCHOR_BOXES`] 个。
    pub boxes: Vec<RegionBox>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point: Option<AnchorPoint>,
}

/// 拖出来的、或一个个点出来的区域：列出的元素加总数。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AreaAnchor {
    /// 文档顺序的元素：一次拖拽的前 8 个，或逐个点出的全部（最多 64 个）。
    pub elements: Vec<AreaElement>,
    /// 它一共有多少元素（拖拽超过 64 个时只列前 8 个，其余算在 count 里）。
    pub count: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point: Option<AnchorPoint>,
    /// 它当年在文档里的位置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rect: Option<AnchorRect>,
}

/// 一条评论钉在哪里。
///
/// 序列化形状就是前端的 `ArtifactCommentAnchor`：`kind` 是小写的 kind 名，
/// 其余字段是该 kind 自己的。存进 `artifact_comments.anchor`（jsonb）时按
/// **原样的 JSON** 存，读回时还是同一份字节——这是"字段不丢"的验收口径。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommentAnchor {
    /// 点中的元素，靠路径或文字认回来。
    Element(SpotAnchor),
    /// 选中的文字，靠文字与它前后的字认回来。
    Text(TextAnchor),
    /// 文件自己命名的位置（标了名字的图、表、页）。
    Named(SpotAnchor),
    /// 拖出的区域。
    Area(AreaAnchor),
    /// Markdown 块，或代码文件的一段连续行。
    Block(BlockAnchor),
    /// 表格的单元格。
    Cells(CellsAnchor),
    /// 图片或 PDF 页上的框。
    Region(RegionAnchor),
}

impl CommentAnchor {
    /// kind 的线上写法（与前端 `ArtifactCommentAnchor['kind']` 一致）。
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Element(_) => "element",
            Self::Text(_) => "text",
            Self::Named(_) => "named",
            Self::Area(_) => "area",
            Self::Block(_) => "block",
            Self::Cells(_) => "cells",
            Self::Region(_) => "region",
        }
    }

    /// 校验：字段上限、kind 专属的必填项、几何范围。
    ///
    /// 失败一律 [`AnchorError`]（HTTP 上是 400 `invalid_anchor`）；这里**不修**数据，
    /// 也不截断——被截断的锚点会让 pin 落到别处，比拒绝更糟。
    pub fn validate(&self) -> Result<(), AnchorError> {
        match self {
            Self::Element(spot) | Self::Named(spot) => {
                spot.validate()?;
                // 前端的 element 锚点要求"路径或文字至少一个"：两个都没有就找不回来。
                // `named` 不要求：名字来自文件本身，不是每次都在。
                if matches!(self, Self::Element(_)) && !spot.has_path() && !spot.has_quote() {
                    return Err(AnchorError::new("element 锚点需要 path 或 quote"));
                }
                Ok(())
            }
            Self::Text(text) => {
                text.spot().validate()?;
                if !filled(text.quote.as_deref()) {
                    return Err(AnchorError::new("text 锚点需要 quote"));
                }
                if let Some(lines) = text.lines.as_deref() {
                    check_lines("lines", lines)?;
                }
                check_page("page", text.page)?;
                Ok(())
            }
            Self::Block(block) => {
                check_lines("lines", &block.lines)?;
                check_text("label", block.label.as_deref(), MAX_ANCHOR_LABEL)?;
                check_text("quote", block.quote.as_deref(), MAX_ANCHOR_QUOTE)?;
                check_point(block.point.as_ref())?;
                Ok(())
            }
            Self::Cells(cells) => {
                check_text("sheet", cells.sheet.as_deref(), MAX_ANCHOR_LABEL)?;
                if cells.ranges.is_empty() {
                    return Err(AnchorError::new("cells 锚点需要至少一段 ranges"));
                }
                if cells.ranges.len() > MAX_ANCHOR_CELL_RANGES {
                    return Err(AnchorError::new(format!(
                        "ranges 最多 {MAX_ANCHOR_CELL_RANGES} 段，收到 {}",
                        cells.ranges.len()
                    )));
                }
                for (index, range) in cells.ranges.iter().enumerate() {
                    check_cell_range(&format!("ranges[{index}].range"), &range.range)?;
                    check_text(
                        &format!("ranges[{index}].values"),
                        range.values.as_deref(),
                        MAX_ANCHOR_QUOTE,
                    )?;
                }
                check_point(cells.point.as_ref())?;
                Ok(())
            }
            Self::Region(region) => {
                check_text("label", region.label.as_deref(), MAX_ANCHOR_LABEL)?;
                if region.boxes.is_empty() {
                    return Err(AnchorError::new("region 锚点需要至少一个 box"));
                }
                if region.boxes.len() > MAX_ANCHOR_BOXES {
                    return Err(AnchorError::new(format!(
                        "boxes 最多 {MAX_ANCHOR_BOXES} 个，收到 {}",
                        region.boxes.len()
                    )));
                }
                check_pages_agree(&region.boxes)?;
                for (index, bx) in region.boxes.iter().enumerate() {
                    check_page(&format!("boxes[{index}].page"), bx.page)?;
                    check_box(&format!("boxes[{index}]"), bx)?;
                    check_text(
                        &format!("boxes[{index}].picture"),
                        bx.picture.as_deref(),
                        MAX_ANCHOR_PICTURE,
                    )?;
                }
                check_point(region.point.as_ref())?;
                Ok(())
            }
            Self::Area(area) => {
                if area.elements.len() < 2 {
                    return Err(AnchorError::new(format!(
                        "area 锚点需要至少 2 个 elements，收到 {}",
                        area.elements.len()
                    )));
                }
                if area.elements.len() > MAX_ANCHOR_AREA_ELEMENTS {
                    return Err(AnchorError::new(format!(
                        "elements 最多 {MAX_ANCHOR_AREA_ELEMENTS} 个，收到 {}",
                        area.elements.len()
                    )));
                }
                if !(0..=MAX_ANCHOR_AREA_COUNT).contains(&area.count) {
                    return Err(AnchorError::new(format!(
                        "count 必须在 0..={MAX_ANCHOR_AREA_COUNT}，收到 {}",
                        area.count
                    )));
                }
                if area.count < i64::try_from(area.elements.len()).unwrap_or(i64::MAX) {
                    return Err(AnchorError::new(format!(
                        "count({}) 不能小于列出的 elements({})",
                        area.count,
                        area.elements.len()
                    )));
                }
                check_text("label", area.label.as_deref(), MAX_ANCHOR_LABEL)?;
                for (index, element) in area.elements.iter().enumerate() {
                    element.validate(&format!("elements[{index}]"))?;
                }
                check_point(area.point.as_ref())?;
                if let Some(rect) = area.rect.as_ref() {
                    check_unit("rect.x", rect.x)?;
                    check_unit("rect.y", rect.y)?;
                    check_unit("rect.w", rect.w)?;
                    check_unit("rect.h", rect.h)?;
                    // 四个分量都在 0..=1 还不够：`x+w` 越过右边界同样是错的位置。
                    if rect.x + rect.w > 1.0 + ANCHOR_EDGE_SLACK
                        || rect.y + rect.h > 1.0 + ANCHOR_EDGE_SLACK
                    {
                        return Err(AnchorError::new(format!(
                            "rect 越过了文档（x+w={}, y+h={}）",
                            rect.x + rect.w,
                            rect.y + rect.h
                        )));
                    }
                }
                Ok(())
            }
        }
    }

    /// 从落库的 JSON 读回。形状不认识 → [`AnchorError::malformed`]。
    pub fn from_json(value: &serde_json::Value) -> Result<Self, AnchorError> {
        let anchor: Self = serde_json::from_value(value.clone())
            .map_err(|err| AnchorError::malformed(err.to_string()))?;
        anchor.validate()?;
        Ok(anchor)
    }

    /// 落库的形状（jsonb）。
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}

impl SpotAnchor {
    /// `path` 有没有**有效**内容：空串 / 空白不算（前端的 `undefined` 与空串等价）。
    fn has_path(&self) -> bool {
        filled(self.path.as_deref())
    }

    fn has_quote(&self) -> bool {
        filled(self.quote.as_deref())
    }

    fn validate(&self) -> Result<(), AnchorError> {
        check_text("path", self.path.as_deref(), MAX_ANCHOR_PATH)?;
        check_text("label", self.label.as_deref(), MAX_ANCHOR_LABEL)?;
        check_text("quote", self.quote.as_deref(), MAX_ANCHOR_QUOTE)?;
        check_text("prefix", self.prefix.as_deref(), MAX_ANCHOR_AROUND)?;
        check_text("suffix", self.suffix.as_deref(), MAX_ANCHOR_AROUND)?;
        check_text("detail", self.detail.as_deref(), MAX_ANCHOR_DETAIL)?;
        check_point(self.point.as_ref())
    }
}

impl TextAnchor {
    /// 与 [`SpotAnchor`] 相同的那部分，只为复用校验。
    fn spot(&self) -> SpotAnchor {
        SpotAnchor {
            path: self.path.clone(),
            label: self.label.clone(),
            quote: self.quote.clone(),
            prefix: self.prefix.clone(),
            suffix: self.suffix.clone(),
            detail: self.detail.clone(),
            point: self.point,
        }
    }
}

impl AreaElement {
    fn validate(&self, field: &str) -> Result<(), AnchorError> {
        if let Some(lines) = self.lines.as_deref() {
            check_lines(&format!("{field}.lines"), lines)?;
        }
        check_text(
            &format!("{field}.path"),
            self.path.as_deref(),
            MAX_ANCHOR_PATH,
        )?;
        check_text(
            &format!("{field}.label"),
            self.label.as_deref(),
            MAX_ANCHOR_LABEL,
        )?;
        check_text(
            &format!("{field}.quote"),
            self.quote.as_deref(),
            MAX_ANCHOR_QUOTE,
        )?;
        // 前端的 area element 要求"路径 / 文字 / 行号至少一个"，否则认不回来。
        if !filled(self.path.as_deref())
            && !filled(self.quote.as_deref())
            && !filled(self.lines.as_deref())
        {
            return Err(AnchorError::new(format!(
                "{field} 需要 path、quote、lines 中的至少一个"
            )));
        }
        Ok(())
    }
}

/// 有没有**有效**内容：空串与纯空白按"没给"处理（前端不发，但手写的请求可能给空串）。
fn filled(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.trim().is_empty())
}

/// 文本字段的长度上限。空字符串不算"给了值"，但也不算错（前端会直接不发）。
fn check_text(field: &str, value: Option<&str>, limit: usize) -> Result<(), AnchorError> {
    let Some(value) = value else {
        return Ok(());
    };
    let chars = value.chars().count();
    if chars > limit {
        return Err(AnchorError::new(format!(
            "{field} 最多 {limit} 个字符，收到 {chars}"
        )));
    }
    Ok(())
}

/// "这条边是零"：点与框的区别就靠它（`clippy::float_cmp` 不让直接 `== 0.0`，
/// 而这里要的恰好是"没有长度"，用一个极小的容差表达）。
fn is_zero(value: f64) -> bool {
    value.abs() < f64::EPSILON
}

fn check_unit(field: &str, value: f64) -> Result<(), AnchorError> {
    // `contains` 顺带把 NaN / inf 挡在外面（NaN 不在任何区间里）。
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(AnchorError::new(format!(
            "{field} 必须是 0..1 的分数，收到 {value}"
        )));
    }
    Ok(())
}

fn check_point(point: Option<&AnchorPoint>) -> Result<(), AnchorError> {
    let Some(point) = point else {
        return Ok(());
    };
    check_unit("point.x", point.x)?;
    check_unit("point.y", point.y)
}

/// 框：坐标是分数，且不越出自己的面（留 [`ANCHOR_EDGE_SLACK`] 给四舍五入）。
/// 一个点是零尺寸的框：宽高要么都为 0，要么都不为 0。
fn check_box(field: &str, box_: &RegionBox) -> Result<(), AnchorError> {
    check_unit(&format!("{field}.x"), box_.x)?;
    check_unit(&format!("{field}.y"), box_.y)?;
    check_unit(&format!("{field}.w"), box_.w)?;
    check_unit(&format!("{field}.h"), box_.h)?;
    if box_.x + box_.w > 1.0 + ANCHOR_EDGE_SLACK || box_.y + box_.h > 1.0 + ANCHOR_EDGE_SLACK {
        return Err(AnchorError::new(format!(
            "{field} 越过了它的面（x+w={}, y+h={}）",
            box_.x + box_.w,
            box_.y + box_.h
        )));
    }
    if is_zero(box_.w) != is_zero(box_.h) {
        return Err(AnchorError::new(format!(
            "{field} 只有一条边为 0：点要两条边都为 0，框要都不为 0"
        )));
    }
    Ok(())
}

/// 一个 PDF 里的框全在页上，图片上的框全不在页上；混着来的锚点认不回来。
fn check_pages_agree(boxes: &[RegionBox]) -> Result<(), AnchorError> {
    let with_page = boxes.iter().filter(|b| b.page.is_some()).count();
    if with_page != 0 && with_page != boxes.len() {
        return Err(AnchorError::new(
            "boxes 要么全部带 page（PDF），要么全部不带（图片）",
        ));
    }
    Ok(())
}

fn check_page(field: &str, page: Option<i64>) -> Result<(), AnchorError> {
    let Some(page) = page else {
        return Ok(());
    };
    if !(1..=MAX_ANCHOR_PAGE).contains(&page) {
        return Err(AnchorError::new(format!(
            "{field} 必须在 1..={MAX_ANCHOR_PAGE}，收到 {page}"
        )));
    }
    Ok(())
}

/// 源码行：`"7"` 或 `"14-15"`，1 起，跨度向前。
fn check_lines(field: &str, lines: &str) -> Result<(), AnchorError> {
    let (first, last) = parse_lines(lines).ok_or_else(|| {
        AnchorError::new(format!(
            "{field} 必须形如 \"7\" 或 \"14-15\"，收到 {lines:?}"
        ))
    })?;
    if first > last {
        return Err(AnchorError::new(format!(
            "{field} 的跨度要向前（{first} > {last}）"
        )));
    }
    Ok(())
}

/// 源码行的解析：`(first, last)`，行号 1 起。给别的模块复用（前端 `parseLines` 的镜像）。
#[must_use]
pub fn parse_lines(lines: &str) -> Option<(i64, i64)> {
    let (first, last) = match lines.split_once('-') {
        Some((first, last)) => (first, Some(last)),
        None => (lines, None),
    };
    let first = parse_line_no(first)?;
    let last = match last {
        Some(last) => parse_line_no(last)?,
        None => first,
    };
    Some((first, last))
}

/// 行号：1 起，最多 7 位（前端 `SOURCE_LINES` 的 `[1-9][0-9]{0,6}`）。
fn parse_line_no(raw: &str) -> Option<i64> {
    if raw.is_empty() || raw.len() > 7 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value: i64 = raw.parse().ok()?;
    (value >= 1).then_some(value)
}

/// 单元格范围：`"D3"` 或 `"D3:D6"`，列 1..=3 个字母、行 1 起（前端 `CELL_RANGE`）。
fn check_cell_range(field: &str, range: &str) -> Result<(), AnchorError> {
    let invalid = || {
        AnchorError::new(format!(
            "{field} 必须形如 \"D3\" 或 \"D3:D6\"（列最多 3 个字母，行 1 起），收到 {range:?}"
        ))
    };
    let (start, end) = match range.split_once(':') {
        Some((start, end)) => (start, Some(end)),
        None => (range, None),
    };
    let (first_col, first_row) = parse_cell(start).ok_or_else(invalid)?;
    if let Some(end) = end {
        let (last_col, last_row) = parse_cell(end).ok_or_else(invalid)?;
        // 两个维度**分别**不能倒退：按元组比较会在列变大时放过行倒退
        // （`A10:B2` 的列在增、行在减）。
        if last_col < first_col || last_row < first_row {
            return Err(AnchorError::new(format!(
                "{field} 的跨度要向前，收到 {range:?}"
            )));
        }
    }
    Ok(())
}

/// 一个单元格：`(列序号, 行号)`，列序号是字母的序号（A=1），便于比较跨度。
fn parse_cell(raw: &str) -> Option<(u32, i64)> {
    let letters = raw.bytes().take_while(u8::is_ascii_uppercase).count();
    if letters == 0 || letters > 3 {
        return None;
    }
    let (col, row) = raw.split_at(letters);
    if !row.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let col = col.bytes().try_fold(0u32, |acc, b| {
        let digit = u32::from(b - b'A') + 1;
        acc.checked_mul(26)?.checked_add(digit)
    })?;
    let row = parse_line_no(row)?;
    Some((col, row))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn anchor(value: Value) -> CommentAnchor {
        serde_json::from_value(value).expect("形状是合法 anchor")
    }

    // ---------------------------------------------------------- 7 种 kind 的往返

    /// 每种 kind 都能从 JSON 读进来、原样写回去（round-trip 的字段不丢）。
    #[test]
    fn every_kind_round_trips_verbatim() {
        let cases: [(&str, Value); 7] = [
            (
                "element",
                json!({
                    "kind": "element",
                    "path": "div#root > p:nth-child(2)",
                    "label": "第三段",
                    "quote": "这一段要改",
                    "prefix": "前面的话",
                    "suffix": "后面的话",
                    "detail": "高亮：这一段要改",
                    "point": { "x": 0.25, "y": 0.75 }
                }),
            ),
            (
                "text",
                json!({
                    "kind": "text",
                    "quote": "选中的文字",
                    "label": "光模块",
                    "lines": "14-15",
                    "page": 3,
                    "prefix": "之前的字",
                    "suffix": "之后的字",
                    "path": "span.k",
                    "detail": "细节",
                    "point": { "x": 0.5, "y": 0.5 }
                }),
            ),
            (
                "named",
                json!({ "kind": "named", "label": "光模块出货量", "quote": "图 3" }),
            ),
            (
                "area",
                json!({
                    "kind": "area",
                    "elements": [
                        { "lines": "7", "label": "标题", "quote": "光模块" },
                        { "path": "p:nth-child(4)", "quote": "出货量" }
                    ],
                    "count": 4,
                    "label": "标题, 出货量",
                    "point": { "x": 0.1, "y": 0.2 },
                    "rect": { "x": 0.05, "y": 0.1, "w": 0.9, "h": 0.3 }
                }),
            ),
            (
                "block",
                json!({ "kind": "block", "lines": "14-15", "label": "需求", "quote": "光模块需求", "point": { "x": 0.5, "y": 0.5 } }),
            ),
            (
                "cells",
                json!({
                    "kind": "cells",
                    "sheet": "Model",
                    "ranges": [
                        { "range": "D3:D6", "values": "1\n2\n3\n4" },
                        { "range": "F3:F6" }
                    ],
                    "point": { "x": 0.4, "y": 0.2 }
                }),
            ),
            (
                "region",
                json!({
                    "kind": "region",
                    "label": "出货量图",
                    "boxes": [
                        { "page": 2, "x": 0.1, "y": 0.2, "w": 0.3, "h": 0.4, "picture": "data:image/png;base64,AA" },
                        { "page": 2, "x": 0.0, "y": 0.0, "w": 0.0, "h": 0.0 }
                    ],
                    "point": { "x": 0.5, "y": 0.5 }
                }),
            ),
        ];
        for (kind, value) in cases {
            let parsed = anchor(value.clone());
            assert_eq!(parsed.kind(), kind, "{kind}: kind 名");
            parsed
                .validate()
                .unwrap_or_else(|err| panic!("{kind}: 应当合法: {err}"));
            assert_eq!(
                parsed.to_json(),
                value,
                "{kind}: 读回再写出的 JSON 必须逐字段相同"
            );
        }
    }

    /// 图片上的框不带 page；全带或全不带都合法。
    #[test]
    fn region_boxes_on_an_image_need_no_pages() {
        let parsed = anchor(json!({
            "kind": "region",
            "boxes": [{ "x": 0.25, "y": 0.25, "w": 0.5, "h": 0.5 }]
        }));
        parsed.validate().expect("图片上的框合法");
        assert_eq!(parsed.kind(), "region");
    }

    // ---------------------------------------------------------- kind 专属的必填项

    #[test]
    fn block_needs_lines() {
        let err = serde_json::from_value::<CommentAnchor>(json!({ "kind": "block", "label": "x" }))
            .expect_err("block 没有 lines");
        assert!(err.to_string().contains("lines"), "{err}");
    }

    #[test]
    fn text_needs_quote() {
        let err = anchor(json!({ "kind": "text", "lines": "7" }))
            .validate()
            .expect_err("text 没有 quote");
        assert!(err.reason.contains("quote"), "{err}");
        assert_eq!(err.code, "invalid_anchor");
    }

    #[test]
    fn element_needs_path_or_quote() {
        anchor(json!({ "kind": "element", "label": "只有标签" }))
            .validate()
            .expect_err("element 既没 path 也没 quote");
    }

    #[test]
    fn cells_need_a_non_empty_range_list() {
        let err = anchor(json!({ "kind": "cells", "ranges": [] }))
            .validate()
            .expect_err("cells 的 ranges 不能为空");
        assert!(err.reason.contains("ranges"), "{err}");
    }

    #[test]
    fn region_needs_a_non_empty_box_list() {
        let err = anchor(json!({ "kind": "region", "boxes": [] }))
            .validate()
            .expect_err("region 的 boxes 不能为空");
        assert!(err.reason.contains("box"), "{err}");
    }

    #[test]
    fn area_needs_two_elements_and_a_count() {
        let single = anchor(json!({
            "kind": "area",
            "elements": [{ "quote": "只有一个" }],
            "count": 1
        }));
        let err = single.validate().expect_err("area 一个元素不是区域");
        assert!(err.reason.contains("2 个 elements"), "{err}");

        let missing_count = serde_json::from_value::<CommentAnchor>(json!({
            "kind": "area",
            "elements": [{ "quote": "一" }, { "quote": "二" }]
        }))
        .expect_err("area 必须带 count");
        assert!(
            missing_count.to_string().contains("count"),
            "{missing_count}"
        );

        let under = anchor(json!({
            "kind": "area",
            "elements": [{ "quote": "一" }, { "quote": "二" }],
            "count": 1
        }));
        assert!(under.validate().is_err(), "count 不能小于列出的 elements");
    }

    #[test]
    fn area_elements_need_something_to_find_them_by() {
        let err = anchor(json!({
            "kind": "area",
            "elements": [{ "label": "只有标签" }, { "quote": "有文字" }],
            "count": 2
        }))
        .validate()
        .expect_err("area 的元素要 path / quote / lines 之一");
        assert!(err.reason.contains("elements[0]"), "{err}");
    }

    // ---------------------------------------------------------- 几何

    #[test]
    fn point_must_be_a_fraction() {
        for (x, y) in [(1.5, 0.5), (-0.1, 0.5), (0.5, 2.0)] {
            let err = anchor(json!({
                "kind": "element",
                "quote": "q",
                "point": { "x": x, "y": y }
            }))
            .validate()
            .expect_err("点越界");
            assert!(err.reason.contains("point"), "({x},{y}): {err}");
        }
        anchor(json!({ "kind": "element", "quote": "q", "point": { "x": 0.0, "y": 1.0 } }))
            .validate()
            .expect("0 与 1 都在范围内");
    }

    #[test]
    fn box_must_stay_on_its_surface() {
        let over = anchor(json!({
            "kind": "region",
            "boxes": [{ "x": 0.8, "y": 0.1, "w": 0.5, "h": 0.1 }]
        }));
        assert!(over.validate().is_err(), "x+w > 1");

        let slack = anchor(json!({
            "kind": "region",
            "boxes": [{ "x": 0.8, "y": 0.1, "w": 0.2005, "h": 0.1 }]
        }));
        slack.validate().expect("四舍五入的余量之内");
    }

    #[test]
    fn a_point_is_a_box_of_no_size() {
        let lopsided = anchor(json!({
            "kind": "region",
            "boxes": [{ "x": 0.1, "y": 0.1, "w": 0.0, "h": 0.2 }]
        }));
        let err = lopsided.validate().expect_err("只有一条边为 0");
        assert!(err.reason.contains("两条边"), "{err}");
    }

    #[test]
    fn region_boxes_are_all_on_pages_or_none() {
        let mixed = anchor(json!({
            "kind": "region",
            "boxes": [
                { "page": 1, "x": 0.1, "y": 0.1, "w": 0.2, "h": 0.2 },
                { "x": 0.1, "y": 0.1, "w": 0.2, "h": 0.2 }
            ]
        }));
        let err = mixed.validate().expect_err("混着带 page");
        assert!(err.reason.contains("全部带 page"), "{err}");
    }

    #[test]
    fn page_starts_at_one() {
        for page in [0, -1, MAX_ANCHOR_PAGE + 1] {
            let err = anchor(json!({ "kind": "text", "quote": "q", "page": page }))
                .validate()
                .expect_err("页号越界");
            assert!(err.reason.contains("page"), "{page}: {err}");
        }
        anchor(json!({ "kind": "text", "quote": "q", "page": 1 }))
            .validate()
            .expect("第 1 页合法");
        anchor(json!({ "kind": "text", "quote": "q", "page": MAX_ANCHOR_PAGE }))
            .validate()
            .expect("上限页合法");
    }

    #[test]
    fn lines_must_be_a_forward_span() {
        anchor(json!({ "kind": "block", "lines": "7" }))
            .validate()
            .expect("单行合法");
        anchor(json!({ "kind": "block", "lines": "14-15" }))
            .validate()
            .expect("跨度合法");
        for bad in ["0", "15-14", "a", "", "1-", "-2", "12345678"] {
            let parsed = serde_json::from_value::<CommentAnchor>(json!({
                "kind": "block",
                "lines": bad
            }))
            .expect("字符串本身能读进来，交给校验");
            assert!(parsed.validate().is_err(), "lines={bad:?} 应当被拒");
        }
    }

    #[test]
    fn cell_ranges_are_column_and_row() {
        let bad = ["", "D", "3", "d3", "AAAA1", "A0", "A1:B0", "D6:D3", "A1-B2"];
        for bad in bad {
            let parsed = anchor(json!({ "kind": "cells", "ranges": [{ "range": bad }] }));
            assert!(parsed.validate().is_err(), "range={bad:?} 应当被拒");
        }
        for good in ["D3", "D3:D6", "AA10:AB12", "A1"] {
            anchor(json!({ "kind": "cells", "ranges": [{ "range": good }] }))
                .validate()
                .unwrap_or_else(|err| panic!("range={good:?} 应当合法: {err}"));
        }
    }

    // ---------------------------------------------------------- 上限

    #[test]
    fn text_fields_are_capped_exactly_where_the_frontend_caps_them() {
        // 注意 `json!` 的键是**字面量**：要按字段名动态拼，得自己往对象里塞。
        let at = |field: &str, limit: usize| -> Value {
            let mut value = json!({ "kind": "element", "quote": "q" });
            value[field] = Value::String("字".repeat(limit));
            value
        };
        for (field, limit) in [
            ("path", MAX_ANCHOR_PATH),
            ("label", MAX_ANCHOR_LABEL),
            ("quote", MAX_ANCHOR_QUOTE),
            ("prefix", MAX_ANCHOR_AROUND),
            ("suffix", MAX_ANCHOR_AROUND),
            ("detail", MAX_ANCHOR_DETAIL),
        ] {
            anchor(at(field, limit))
                .validate()
                .unwrap_or_else(|err| panic!("{field} 正好到上限应当合法: {err}"));
            let err = anchor(at(field, limit + 1))
                .validate()
                .expect_err("超过上限");
            assert!(err.reason.contains(field), "{field}: {err}");
        }
    }

    #[test]
    fn lists_are_capped() {
        let ranges: Vec<Value> = (0..=MAX_ANCHOR_CELL_RANGES)
            .map(|i| json!({ "range": format!("A{}", i + 1) }))
            .collect();
        let err = anchor(json!({ "kind": "cells", "ranges": ranges }))
            .validate()
            .expect_err("65 段单元格超上限");
        assert!(err.reason.contains("64"), "{err}");

        let boxes: Vec<Value> = (0..=MAX_ANCHOR_BOXES)
            .map(|_| json!({ "x": 0.1, "y": 0.1, "w": 0.2, "h": 0.2 }))
            .collect();
        assert!(
            anchor(json!({ "kind": "region", "boxes": boxes }))
                .validate()
                .is_err(),
            "65 个框超上限"
        );

        let elements: Vec<Value> = (0..=MAX_ANCHOR_AREA_ELEMENTS)
            .map(|i| json!({ "quote": format!("第 {i} 段") }))
            .collect();
        assert!(
            anchor(json!({ "kind": "area", "count": 65, "elements": elements }))
                .validate()
                .is_err(),
            "65 个元素超上限"
        );
    }

    #[test]
    fn area_count_is_capped() {
        let err = anchor(json!({
            "kind": "area",
            "elements": [{ "quote": "一" }, { "quote": "二" }],
            "count": MAX_ANCHOR_AREA_COUNT + 1
        }))
        .validate()
        .expect_err("count 超上限");
        assert!(err.reason.contains("count"), "{err}");
    }

    // ---------------------------------------------------------- deny_unknown_fields

    #[test]
    fn another_kinds_fields_are_rejected() {
        // `lines` 是 block 的字段，不能落进 element；`ranges` 不是 region 的。
        let cases = [
            json!({ "kind": "element", "quote": "q", "lines": "7" }),
            json!({ "kind": "region", "boxes": [], "ranges": [] }),
            json!({ "kind": "cells", "ranges": [{ "range": "A1" }], "boxes": [] }),
            json!({ "kind": "block", "lines": "7", "prefix": "不该有" }),
            // 拼错的 kind 不静默退化成别的 kind。
            json!({ "kind": "elemnt", "quote": "q" }),
            json!({ "quote": "q" }),
        ];
        for case in cases {
            assert!(
                serde_json::from_value::<CommentAnchor>(case.clone()).is_err(),
                "{case} 应当被拒"
            );
        }
    }

    #[test]
    fn unknown_nested_fields_are_rejected() {
        for case in [
            json!({ "kind": "region", "boxes": [{ "x": 0.1, "y": 0.1, "w": 0.2, "h": 0.2, "z": 1 }] }),
            json!({ "kind": "cells", "ranges": [{ "range": "A1", "colour": "red" }] }),
            json!({ "kind": "area", "count": 2, "elements": [{ "quote": "一" }, { "quote": "二" }], "rect": { "x": 0.0, "y": 0.0, "w": 0.1 } }),
            json!({ "kind": "element", "quote": "q", "point": { "x": 0.5, "y": 0.5, "z": 0.5 } }),
        ] {
            assert!(
                serde_json::from_value::<CommentAnchor>(case.clone()).is_err(),
                "{case} 应当被拒"
            );
        }
    }

    // ---------------------------------------------------------- 落库形状

    #[test]
    fn stored_json_parses_back_and_validates() {
        let stored = json!({ "kind": "cells", "sheet": "Q3 ", "ranges": [{ "range": "B2:C3" }] });
        let parsed = CommentAnchor::from_json(&stored).expect("落库的形状能读回");
        assert_eq!(parsed.to_json(), stored);
        assert_eq!(parsed.kind(), "cells");
    }

    #[test]
    fn a_malformed_stored_anchor_is_reported_not_guessed() {
        let err = CommentAnchor::from_json(&json!({ "kind": "text" })).expect_err("缺 quote");
        assert_eq!(err.code, "invalid_anchor");
    }
}
