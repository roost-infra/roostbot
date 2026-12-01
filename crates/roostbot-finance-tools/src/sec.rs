//! `get_sec_filing`：美国 SEC filer 的 10-K / 10-Q / 8-K 快照。
//!
//! 数据源是 SEC EDGAR 的公开 JSON 与 HTML：
//!
//! | 用途 | 地址 |
//! |---|---|
//! | ticker → CIK | `https://www.sec.gov/files/company_tickers.json` |
//! | 最近 filing 列表 | `https://data.sec.gov/submissions/CIK##########.json` |
//! | 原始文档 | `https://www.sec.gov/Archives/edgar/data/<cik>/<accession>/<primaryDocument>` |
//! | XBRL facts | `https://data.sec.gov/api/xbrl/companyfacts/CIK##########.json` |
//!
//! 与行情工具同一分层：这一层只定义"要什么"、解析回包并给出模型可读的摘要 /
//! artifact；HTTP 抓取由宿主的 [`SecGateway`] 实现（`roostbot-api` 复用已有的
//! `SecFetcher`，不新建客户端）。
//!
//! ## 边界
//!
//! - **只支持美国 SEC filer**：带 `.SH` / `.SZ` / `.HK` 等交易所后缀或纯数字
//!   代码会直接报 `sec_not_us_filer`，不会悄悄查错公司。
//! - filing 里没有电话会录音链接；`earnings_call_url` 只指向 8-K Item 2.02
//!   的 exhibit 99.1（业绩发布），找不到就写进 `fallbacks`，不编造 URL。
//! - 章节正文按 6k 字符截断，全文仍可用 `primary_document_url` 打开；摘要只列
//!   标题，避免把整份 10-K 塞进上下文。

use std::sync::Arc;

use async_trait::async_trait;
use roostbot_agent::ToolRegistry;
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolSpec};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// 工具名。
pub const GET_SEC_FILING_TOOL: &str = "get_sec_filing";

/// 单个章节正文最多保留多少字符。
const MAX_SECTION_CHARS: usize = 6_000;
/// 最多返回多少个章节。
const MAX_SECTIONS: usize = 12;
/// 最多返回多少期 XBRL facts。
const MAX_FACT_PERIODS: usize = 4;
/// HTML 解析上限（SEC 的 10-K 通常几 MiB，超过这个只解析前 8 MiB）。
const MAX_HTML_BYTES: usize = 8 * 1024 * 1024;
/// 非美国交易所后缀：命中即明确报 `sec_not_us_filer`。
const NON_US_SUFFIXES: &[&str] = &[
    ".SH", ".SZ", ".BJ", ".SS", ".HK", ".T", ".L", ".TO", ".AX", ".DE", ".PA", ".MI", ".MC", ".SW",
    ".KS", ".KQ", ".TW", ".TWO", ".SI", ".NS", ".BO", ".SA", ".MX", ".ST", ".OL", ".HE", ".CO",
    ".VI", ".IR", ".AS", ".BR", ".NZ", ".F",
];

/// SEC 抓取端口的错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SecGatewayError {
    /// 网络 / 5xx / 超时。
    #[error("SEC 上游暂时不可用：{message}")]
    Unavailable { message: String },
    /// 404 / ticker 不在 SEC 名单里。
    #[error("SEC 上游没有数据：{message}")]
    NotFound { message: String },
    /// 429。
    #[error("SEC 上游限流（429）")]
    RateLimited { retry_after_secs: u64 },
    /// 回包无法解析。
    #[error("SEC 响应无法解析：{message}")]
    Invalid { message: String },
}

impl SecGatewayError {
    /// 翻成模型能读懂的稳定工具错误。
    #[must_use]
    pub fn into_tool_error(self) -> ToolError {
        match self {
            Self::Unavailable { message } => ToolError::coded(
                "sec_upstream_unavailable",
                format!("SEC EDGAR 暂时不可用（{message}）；稍后重试。"),
            ),
            Self::NotFound { message } => ToolError::coded(
                "sec_not_found",
                format!("SEC EDGAR 没有这条数据：{message}"),
            ),
            Self::RateLimited { retry_after_secs } => ToolError::coded(
                "sec_upstream_rate_limited",
                format!("SEC EDGAR 正在限流（429），请等待 {retry_after_secs} 秒后再试。"),
            ),
            Self::Invalid { message } => ToolError::coded(
                "sec_upstream_invalid",
                format!("SEC EDGAR 返回了无法解析的数据（{message}）。"),
            ),
        }
    }
}

/// SEC 抓取端口。实现方只需要 GET 一个 `sec.gov` URL 并回字节 / JSON。
#[async_trait]
pub trait SecGateway: Send + Sync + std::fmt::Debug {
    /// 抓一个 JSON 文档。
    async fn fetch_json(&self, url: &str) -> Result<Value, SecGatewayError>;
    /// 抓一个文本 / HTML 文档。
    async fn fetch_text(&self, url: &str) -> Result<String, SecGatewayError>;
}

/// SEC 工具的装配依赖。`gateway = None` 时一个都不注册。
#[derive(Clone)]
pub struct SecToolsDeps {
    gateway: Option<Arc<dyn SecGateway>>,
}

impl SecToolsDeps {
    /// 有 SEC 抓取能力。
    #[must_use]
    pub fn enabled(gateway: Arc<dyn SecGateway>) -> Self {
        Self {
            gateway: Some(gateway),
        }
    }

    /// 没有 SEC 抓取能力。
    #[must_use]
    pub const fn unavailable() -> Self {
        Self { gateway: None }
    }

    /// 这次装配是否会注册 SEC 工具。
    #[must_use]
    pub const fn is_available(&self) -> bool {
        self.gateway.is_some()
    }
}

impl std::fmt::Debug for SecToolsDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecToolsDeps")
            .field("available", &self.is_available())
            .finish()
    }
}

/// 构造 SEC 工具（抓取能力可用时）。
#[must_use]
pub fn sec_tools(gateway: Arc<dyn SecGateway>) -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(GetSecFiling { gateway })]
}

/// 把 SEC 工具注册进 registry；不可用时原样返回。
#[must_use]
pub fn with_sec_tools(registry: ToolRegistry, deps: SecToolsDeps) -> ToolRegistry {
    let Some(gateway) = deps.gateway else {
        return registry;
    };
    for tool in sec_tools(gateway) {
        registry.register(tool);
    }
    registry
}

/// 工具层内部错误别名（宿主实现会用到）。
pub type SecToolsError = SecGatewayError;

/// filing 类型。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum FilingType {
    /// 年报。
    #[default]
    #[serde(rename = "10-K")]
    TenK,
    /// 季报。
    #[serde(rename = "10-Q")]
    TenQ,
    /// 重大事件。
    #[serde(rename = "8-K")]
    EightK,
}

impl FilingType {
    /// SEC `form` 字段的精确拼写。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TenK => "10-K",
            Self::TenQ => "10-Q",
            Self::EightK => "8-K",
        }
    }
}

/// `get_sec_filing` 的参数。
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct GetSecFilingArgs {
    /// 美国上市标的代码（如 `AAPL` / `BRK-B`）。A 股 / 港股等非 SEC filer 会明确报错。
    #[schemars(length(min = 1, max = 16), pattern(r"^\s*[A-Za-z0-9.\-]+\s*$"))]
    pub symbol: String,
    /// filing 类型：`10-K`（默认）/ `10-Q` / `8-K`。
    #[serde(default)]
    pub filing_type: FilingType,
}

/// `get_sec_filing`：最近一份指定类型的 filing + XBRL 财务 + EDGAR URL。
#[derive(Debug)]
pub struct GetSecFiling {
    gateway: Arc<dyn SecGateway>,
}

impl GetSecFiling {
    #[must_use]
    pub fn new(gateway: Arc<dyn SecGateway>) -> Self {
        Self { gateway }
    }
}

#[async_trait]
impl Tool for GetSecFiling {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<GetSecFilingArgs>(
            GET_SEC_FILING_TOOL,
            "查美国 SEC filer 最近一份 10-K / 10-Q / 8-K：章节正文（Business / Risk Factors / MD&A…）、\
             XBRL 财务事实、SEC EDGAR 原始 URL，以及最近 8-K Item 2.02 的业绩发布链接。\
             只支持美股 / SEC filer；A 股 / 港股请用对应 MCP。\
             引用时必须给出 artifact.edgar_url 或 primary_document_url；大段正文在 artifact.sections，\
             摘要只列标题。",
        )
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let spec = <Self as Tool>::spec(self);
        roostbot_tools::tool_args::validate_args(&spec.parameters, &args)
            .map_err(ToolError::from)?;
        let parsed: GetSecFilingArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let ticker = us_ticker(&parsed.symbol)?;
        let filing_type = parsed.filing_type;

        let company = self
            .gateway
            .fetch_json("https://www.sec.gov/files/company_tickers.json")
            .await
            .map_err(SecGatewayError::into_tool_error)?;
        let company = lookup_company(&company, &ticker).ok_or_else(|| {
            ToolError::coded(
                "sec_ticker_not_found",
                format!(
                    "SEC 的 ticker 名单里没有 {ticker}；确认是美国上市代码（A 股 / 港股不支持）。"
                ),
            )
        })?;

        let submissions_url = format!(
            "https://data.sec.gov/submissions/CIK{:010}.json",
            company.cik
        );
        let submissions = self
            .gateway
            .fetch_json(&submissions_url)
            .await
            .map_err(SecGatewayError::into_tool_error)?;
        let filing = select_filing(&submissions, filing_type).ok_or_else(|| {
            ToolError::coded(
                "sec_filing_not_found",
                format!(
                    "{} 最近的 filing 列表里没有 {}；可以换一种 filing_type，或确认这家公司是否已上市。",
                    filing_type.as_str(),
                    company.ticker
                ),
            )
        })?;

        let nodash = filing.accession.replace('-', "");
        let base = format!(
            "https://www.sec.gov/Archives/edgar/data/{}/{}",
            company.cik, nodash
        );
        let primary_document_url = format!("{base}/{}", filing.primary_document);
        let edgar_url = format!("{base}/{}-index.htm", filing.accession);

        let html = self
            .gateway
            .fetch_text(&primary_document_url)
            .await
            .map_err(SecGatewayError::into_tool_error)?;
        let text = html_to_text(&html);
        let sections = extract_sections(&text, filing_type);

        let facts_url = format!(
            "https://data.sec.gov/api/xbrl/companyfacts/CIK{:010}.json",
            company.cik
        );
        let mut fallbacks: Vec<Value> = Vec::new();
        let financials = match self.gateway.fetch_json(&facts_url).await {
            Ok(facts) => financials_from_facts(&facts),
            Err(err) => {
                fallbacks.push(json!({
                    "source": "xbrl",
                    "reason": format!("companyfacts 取不到：{err}"),
                }));
                Value::Null
            }
        };
        if sections.is_empty() {
            fallbacks.push(json!({
                "source": "sections",
                "reason": "没有在正文里识别出 Item 标题；请直接读 primary_document_url 的原文",
            }));
        }
        let earnings_call_url = self
            .find_earnings_release(&submissions, company.cik, filing_type, &filing)
            .await;
        if earnings_call_url.is_none() {
            fallbacks.push(json!({
                "source": "earnings-call",
                "reason": "SEC filing 不含电话会录音；没有找到最近 8-K Item 2.02 的 exhibit 99.1 业绩发布",
            }));
        }

        let mut lines = vec![
            format!(
                "## SEC {} {}（{}）",
                filing_type.as_str(),
                company.ticker,
                company.title
            ),
            format!(
                "提交日期：{} · 报告期：{} · 来源：sec.gov · 币种：USD",
                filing.filed_at, filing.report_date
            ),
            format!("CIK：{} · Accession：{}", company.cik, filing.accession),
            format!("EDGAR：{edgar_url}"),
            format!("原始文档：{primary_document_url}"),
        ];
        if sections.is_empty() {
            lines.push("章节：没有识别出 Item 标题（正文仍可按原始文档读取）".to_owned());
        } else {
            lines.push(format!("章节（{} 个，正文在 artifact）：", sections.len()));
            for section in &sections {
                let title = section.get("title").and_then(Value::as_str).unwrap_or("?");
                lines.push(format!("- {title}"));
            }
        }
        if let Some(latest) = latest_financial_line(&financials) {
            lines.push(format!("财务（最新 XBRL）：{latest}"));
        }
        match &earnings_call_url {
            Some(url) => lines.push(format!("Earnings release：{url}")),
            None => {
                lines.push("Earnings release：没有找到 8-K Item 2.02 的 exhibit 99.1".to_owned());
            }
        }
        if !fallbacks.is_empty() {
            lines.push("## Fallback".to_owned());
            for note in &fallbacks {
                let source = note.get("source").and_then(Value::as_str).unwrap_or("?");
                let reason = note.get("reason").and_then(Value::as_str).unwrap_or("?");
                lines.push(format!("- {source}：{reason}"));
            }
        }

        let artifact = json!({
            "type": "sec_filing",
            "symbol": company.ticker,
            "company": company.title,
            "cik": company.cik,
            "filing_type": filing_type.as_str(),
            "filed_at": filing.filed_at,
            "report_date": filing.report_date,
            "items": filing.items,
            "accession": filing.accession,
            "edgar_url": edgar_url,
            "primary_document_url": primary_document_url,
            "as_of": filing.filed_at,
            "source": "sec.gov",
            "currency": "USD",
            "sections": sections,
            "financials": financials,
            "earnings_call_url": earnings_call_url,
            "fallbacks": fallbacks,
        });
        Ok(output(&lines.join("\n"), &artifact))
    }
}

impl GetSecFiling {
    /// 最近 8-K Item 2.02 的 exhibit 99.1（业绩发布）。找不到返回 `None`。
    async fn find_earnings_release(
        &self,
        submissions: &Value,
        cik: u64,
        filing_type: FilingType,
        selected: &FilingRef,
    ) -> Option<String> {
        let candidate = if filing_type == FilingType::EightK {
            Some(selected.clone())
        } else {
            select_8k_earnings_item(submissions)
        }?;
        let nodash = candidate.accession.replace('-', "");
        let index_url =
            format!("https://www.sec.gov/Archives/edgar/data/{cik}/{nodash}/index.json");
        let index = self.gateway.fetch_json(&index_url).await.ok()?;
        let item = index
            .pointer("/directory/item")
            .and_then(Value::as_array)?
            .iter()
            .filter_map(|item| item.get("name").and_then(Value::as_str))
            .find(|name| is_earnings_exhibit(name))?;
        Some(format!(
            "https://www.sec.gov/Archives/edgar/data/{cik}/{nodash}/{item}"
        ))
    }
}

/// 公司名单里的一行。
#[derive(Debug, Clone)]
struct CompanyRef {
    cik: u64,
    ticker: String,
    title: String,
}

/// 最近的 filing 一列（submissions.recent 是并列数组）。
#[derive(Debug, Clone)]
struct FilingRef {
    accession: String,
    filed_at: String,
    report_date: String,
    primary_document: String,
    items: String,
}

/// `company_tickers.json` → 目标 ticker。接受 `BRK-B` / `BRK.B` 两种拼写。
fn lookup_company(payload: &Value, ticker: &str) -> Option<CompanyRef> {
    let needle = ticker_key(ticker);
    payload.as_object()?.values().find_map(|row| {
        let symbol = row.get("ticker").and_then(Value::as_str)?;
        if ticker_key(symbol) != needle {
            return None;
        }
        Some(CompanyRef {
            cik: row.get("cik_str").and_then(Value::as_u64)?,
            ticker: symbol.to_ascii_uppercase(),
            title: row
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(symbol)
                .to_owned(),
        })
    })
}

fn ticker_key(raw: &str) -> String {
    raw.trim().to_ascii_uppercase().replace('.', "-")
}

/// `submissions.recent` → 指定 form 的最新一条。
fn select_filing(submissions: &Value, filing_type: FilingType) -> Option<FilingRef> {
    let recent = submissions.get("filings")?.get("recent")?;
    let forms = recent.get("form")?.as_array()?;
    let accessions = recent.get("accessionNumber")?.as_array()?;
    let filed = recent.get("filingDate")?.as_array()?;
    let reports = recent.get("reportDate")?.as_array()?;
    let documents = recent.get("primaryDocument")?.as_array()?;
    let items = recent.get("items").and_then(Value::as_array);
    let target_form = filing_type.as_str();
    for (index, form) in forms.iter().enumerate() {
        if form.as_str() != Some(target_form) {
            continue;
        }
        return Some(FilingRef {
            accession: accessions.get(index)?.as_str()?.to_owned(),
            filed_at: filed.get(index)?.as_str()?.to_owned(),
            report_date: reports
                .get(index)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            primary_document: documents.get(index)?.as_str()?.to_owned(),
            items: items
                .and_then(|items| items.get(index))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        });
    }
    None
}

/// 最近一条 Item 2.02（业绩与财务状况）的 8-K。
fn select_8k_earnings_item(submissions: &Value) -> Option<FilingRef> {
    let recent = submissions.get("filings")?.get("recent")?;
    let forms = recent.get("form")?.as_array()?;
    let accessions = recent.get("accessionNumber")?.as_array()?;
    let filed = recent.get("filingDate")?.as_array()?;
    let reports = recent.get("reportDate")?.as_array()?;
    let documents = recent.get("primaryDocument")?.as_array()?;
    let items = recent.get("items")?.as_array()?;
    for (index, form) in forms.iter().enumerate() {
        if form.as_str() != Some("8-K") {
            continue;
        }
        let item = items.get(index).and_then(Value::as_str).unwrap_or("");
        if !item.split(',').any(|code| code.trim() == "2.02") {
            continue;
        }
        return Some(FilingRef {
            accession: accessions.get(index)?.as_str()?.to_owned(),
            filed_at: filed.get(index)?.as_str()?.to_owned(),
            report_date: reports
                .get(index)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            primary_document: documents.get(index)?.as_str()?.to_owned(),
            items: item.to_owned(),
        });
    }
    None
}

/// exhibit 文件名是否是业绩发布（99.1 / ex-99 / exhibit99）。
fn is_earnings_exhibit(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let is_doc = std::path::Path::new(&lower)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext, "htm" | "html" | "txt"));
    is_doc
        && (lower.contains("ex99")
            || lower.contains("ex-99")
            || lower.contains("exhibit99")
            || lower.contains("exhibit-99"))
}

/// ticker 校验：只放行美国 SEC filer 的形状。
fn us_ticker(raw: &str) -> Result<String, ToolError> {
    let mut symbol = raw.trim().to_ascii_uppercase();
    if let Some(stripped) = symbol.strip_suffix(".US") {
        symbol = stripped.to_owned();
    }
    if symbol.is_empty() {
        return Err(ToolError::InvalidArgs(
            "symbol 不能为空：给一个美国上市代码，如 AAPL / BRK-B".to_owned(),
        ));
    }
    if NON_US_SUFFIXES
        .iter()
        .any(|suffix| symbol.ends_with(suffix))
    {
        return Err(ToolError::coded(
            "sec_not_us_filer",
            format!(
                "{raw:?} 不是美国 SEC filer（交易所后缀被识别为非美股）。\
                 get_sec_filing 只支持 10-K / 10-Q / 8-K 的美股申报；A 股 / 港股请用对应 MCP。"
            ),
        ));
    }
    if symbol.chars().all(|ch| ch.is_ascii_digit()) {
        return Err(ToolError::coded(
            "sec_not_us_filer",
            format!(
                "{raw:?} 是纯数字代码，通常属于 A 股 / 港股，不是美国 SEC filer。\
                 美股代码请用字母 ticker（如 AAPL）。"
            ),
        ));
    }
    if !symbol
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '.'))
    {
        return Err(ToolError::InvalidArgs(format!(
            "symbol 含非法字符：{raw:?}（只允许字母、数字与 - .）"
        )));
    }
    Ok(symbol)
}

/// XBRL companyfacts → 最近几期的核心财务事实。
fn financials_from_facts(facts: &Value) -> Value {
    let us_gaap = facts.get("facts").and_then(|facts| facts.get("us-gaap"));
    let Some(us_gaap) = us_gaap else {
        return Value::Null;
    };
    let mut out = serde_json::Map::new();
    for (label, keys) in [
        (
            "revenue",
            &[
                "RevenueFromContractWithCustomerExcludingAssessedTax",
                "RevenueFromContractWithCustomerIncludingAssessedTax",
                "Revenues",
                "SalesRevenueNet",
            ][..],
        ),
        ("net_income", &["NetIncomeLoss", "ProfitLoss"][..]),
        (
            "eps_diluted",
            &["EarningsPerShareDiluted", "EarningsPerShareBasicAndDiluted"][..],
        ),
        ("assets", &["Assets"][..]),
        ("liabilities", &["Liabilities"][..]),
        (
            "cash",
            &[
                "CashAndCashEquivalentsAtCarryingValue",
                "CashCashEquivalentsRestrictedCashAndRestrictedCashEquivalents",
            ][..],
        ),
    ] {
        let Some(rows) = keys
            .iter()
            .find_map(|key| us_gaap.get(*key).and_then(fact_rows))
        else {
            continue;
        };
        out.insert(label.to_owned(), Value::Array(rows));
    }
    if out.is_empty() {
        Value::Null
    } else {
        Value::Object(out)
    }
}

/// 一个 XBRL concept 的最近几期（按 `end` 倒序取前几，再按时间正序输出）。
fn fact_rows(concept: &Value) -> Option<Vec<Value>> {
    let units = concept.get("units")?.as_object()?;
    let rows = units.values().find_map(Value::as_array)?;
    let mut picked: Vec<Value> = rows
        .iter()
        .filter(|row| row.get("end").and_then(Value::as_str).is_some())
        .filter(|row| row.get("val").is_some())
        .cloned()
        .collect();
    picked.sort_by(|left, right| {
        left.get("end")
            .and_then(Value::as_str)
            .cmp(&right.get("end").and_then(Value::as_str))
    });
    picked.dedup_by(|left, right| {
        left.get("end").and_then(Value::as_str) == right.get("end").and_then(Value::as_str)
    });
    if picked.len() > MAX_FACT_PERIODS {
        picked = picked.split_off(picked.len() - MAX_FACT_PERIODS);
    }
    Some(
        picked
            .into_iter()
            .map(|row| {
                json!({
                    "end": row.get("end"),
                    "val": row.get("val"),
                    "fy": row.get("fy"),
                    "fp": row.get("fp"),
                    "form": row.get("form"),
                    "filed": row.get("filed"),
                })
            })
            .collect(),
    )
}

/// 最新一期财务的一行摘要（没有财务时返回 `None`）。
fn latest_financial_line(financials: &Value) -> Option<String> {
    let revenue = financials
        .get("revenue")?
        .as_array()?
        .last()?
        .get("val")?
        .as_f64()?;
    let end = financials
        .get("revenue")?
        .as_array()?
        .last()?
        .get("end")?
        .as_str()
        .unwrap_or("?");
    let mut parts = vec![format!("营收 {revenue:.0} USD")];
    if let Some(net) = financials
        .get("net_income")
        .and_then(Value::as_array)
        .and_then(|rows| rows.last())
        .and_then(|row| row.get("val"))
        .and_then(Value::as_f64)
    {
        parts.push(format!("净利 {net:.0} USD"));
    }
    if let Some(eps) = financials
        .get("eps_diluted")
        .and_then(Value::as_array)
        .and_then(|rows| rows.last())
        .and_then(|row| row.get("val"))
        .and_then(Value::as_f64)
    {
        parts.push(format!("稀释 EPS {eps:.2} USD"));
    }
    Some(format!("截至 {end}：{}", parts.join(" · ")))
}

// ---------------------------------------------------------------- HTML

/// HTML → 纯文本。跳过 script / style，块级标签换成换行，表格单元格加空格。
fn html_to_text(html: &str) -> String {
    let html = html.get(..html.len().min(MAX_HTML_BYTES)).unwrap_or(html);
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len() / 2);
    let mut index = 0usize;
    while index < html.len() {
        if html.as_bytes()[index] == b'<' {
            let Some(end_rel) = html[index..].find('>') else {
                break;
            };
            let end = index + end_rel;
            let raw_tag = lower.get(index + 1..end).unwrap_or("");
            let tag = raw_tag.trim().trim_start_matches('/');
            let name = tag
                .split(|ch: char| ch.is_whitespace() || ch == '/')
                .next()
                .unwrap_or("");
            if !raw_tag.starts_with('/') && (name == "script" || name == "style") {
                let close = format!("</{name}");
                if let Some(close_rel) = lower.get(end..).and_then(|rest| rest.find(close.as_str()))
                {
                    index = end + close_rel + close.len();
                    continue;
                }
            }
            if is_block_tag(name) {
                out.push('\n');
            } else if name == "td" || name == "th" {
                out.push(' ');
            }
            index = end + 1;
            continue;
        }
        let ch = html[index..].chars().next().unwrap_or(' ');
        out.push(if ch == '\t' || ch == '\r' { ' ' } else { ch });
        index += ch.len_utf8();
    }
    let decoded = decode_entities(&out);
    decoded
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_block_tag(name: &str) -> bool {
    matches!(
        name,
        "p" | "div"
            | "br"
            | "tr"
            | "li"
            | "ul"
            | "ol"
            | "table"
            | "section"
            | "article"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "hr"
    )
}

/// 常见的 HTML 实体。不引入解析库：SEC 文档里几乎只有这几个。
fn decode_entities(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let Some(end) = tail.find(';').filter(|end| *end <= 10) else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "rsquo" | "lsquo" => Some('\''),
            "nbsp" => Some(' '),
            "mdash" => Some('—'),
            "ndash" => Some('–'),
            "ldquo" => Some('“'),
            "rdquo" => Some('”'),
            _ => None,
        };
        match decoded {
            Some(ch) => {
                out.push(ch);
                rest = &tail[end + 1..];
            }
            None => {
                if let Some(ch) = numeric_entity(entity) {
                    out.push(ch);
                    rest = &tail[end + 1..];
                } else {
                    out.push('&');
                    rest = &tail[1..];
                }
            }
        }
    }
    out.push_str(rest);
    out
}

fn numeric_entity(entity: &str) -> Option<char> {
    let code = entity.strip_prefix('#').and_then(|raw| {
        raw.strip_prefix('x')
            .or_else(|| raw.strip_prefix('X'))
            .map_or_else(
                || raw.parse::<u32>().ok(),
                |hex| u32::from_str_radix(hex, 16).ok(),
            )
    })?;
    char::from_u32(code)
}

/// 从正文里按 Item 标题切章节。找不到 Item 标题时给一段正文摘录。
fn extract_sections(text: &str, filing_type: FilingType) -> Vec<Value> {
    let lines: Vec<&str> = text.lines().collect();
    let mut sections: Vec<(String, String)> = Vec::new();
    let mut current: Option<(String, String)> = None;
    for line in &lines {
        if is_item_heading(line) {
            if let Some((title, body)) = current.take()
                && !body.trim().is_empty()
            {
                sections.push((title, trim_chars(body.trim(), MAX_SECTION_CHARS)));
            }
            if sections.len() >= MAX_SECTIONS {
                break;
            }
            current = Some((trim_chars(line.trim(), 160), String::new()));
        } else if let Some((_, body)) = current.as_mut() {
            body.push_str(line);
            body.push('\n');
        }
    }
    if let Some((title, body)) = current
        && !body.trim().is_empty()
        && sections.len() < MAX_SECTIONS
    {
        sections.push((title, trim_chars(body.trim(), MAX_SECTION_CHARS)));
    }
    if sections.is_empty() {
        let excerpt = trim_chars(text.trim(), MAX_SECTION_CHARS);
        if !excerpt.is_empty() {
            sections.push((format!("{} 正文摘录", filing_type.as_str()), excerpt));
        }
    }
    sections
        .into_iter()
        .map(|(title, text)| json!({ "title": title, "text": text }))
        .collect()
}

/// 一行是不是 `Item 1. Business` / `ITEM 1A. RISK FACTORS` 这样的标题。
fn is_item_heading(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.len() > 160 {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("item ") else {
        return false;
    };
    // `item 1.` / `item 1a.` / `item 7a.`：编号后必须跟句点，避免误伤正文里的
    // "item 2 of the agreement…" 这类句子。
    rest.chars().take_while(char::is_ascii_alphanumeric).count() >= 1
        && rest.contains('.')
        && rest.split_once('.').is_some_and(|(number, _)| {
            !number.trim().is_empty() && number.trim().chars().all(|ch| ch.is_ascii_alphanumeric())
        })
}

fn trim_chars(raw: &str, max: usize) -> String {
    let mut chars = raw.chars();
    let mut out: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// `content = {summary, artifact}`，`preview` 取摘要第一条数据行。
fn output(summary: &str, artifact: &Value) -> ToolOutput {
    let preview = summary
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with("提交日期"))
        .unwrap_or("SEC filing")
        .chars()
        .take(200)
        .collect();
    ToolOutput {
        content: json!({ "summary": summary, "artifact": artifact }).to_string(),
        preview,
        events: Vec::new(),
        artifact: None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::*;

    #[derive(Debug)]
    struct FakeSec {
        docs: Mutex<VecDeque<(String, Result<Value, SecGatewayError>)>>,
    }

    impl FakeSec {
        fn new(docs: Vec<(&str, Value)>) -> Arc<Self> {
            Arc::new(Self {
                docs: Mutex::new(
                    docs.into_iter()
                        .map(|(url, body)| (url.to_owned(), Ok(body)))
                        .collect(),
                ),
            })
        }
    }

    #[async_trait]
    impl SecGateway for FakeSec {
        async fn fetch_json(&self, url: &str) -> Result<Value, SecGatewayError> {
            let (_, body) = self
                .docs
                .lock()
                .expect("假 SEC")
                .pop_front()
                .unwrap_or_else(|| {
                    (
                        String::new(),
                        Err(SecGatewayError::NotFound {
                            message: url.to_owned(),
                        }),
                    )
                });
            body
        }

        async fn fetch_text(&self, _url: &str) -> Result<String, SecGatewayError> {
            Ok(
                "<html><body><h1>Item 1. Business</h1><p>Apple makes things.</p>\
                <h2>Item 1A. Risk Factors</h2><p>Many.</p></body></html>"
                    .to_owned(),
            )
        }
    }

    fn company_tickers() -> Value {
        json!({
            "0": {"cik_str": 320_193, "ticker": "AAPL", "title": "Apple Inc."}
        })
    }

    fn submissions() -> Value {
        json!({
            "filings": {
                "recent": {
                    "form": ["10-K", "8-K"],
                    "accessionNumber": ["0000320193-24-000123", "0000320193-24-000100"],
                    "filingDate": ["2024-11-01", "2024-10-31"],
                    "reportDate": ["2024-09-28", "2024-10-30"],
                    "primaryDocument": ["aapl-20240928.htm", "aapl-8k.htm"],
                    "items": ["", "2.02"]
                }
            }
        })
    }

    fn facts() -> Value {
        json!({
            "facts": {"us-gaap": {
                "RevenueFromContractWithCustomerExcludingAssessedTax": {
                    "units": {"USD": [
                        {"end": "2024-09-28", "val": 391_035_000_000.0, "fy": 2024, "fp": "FY", "form": "10-K", "filed": "2024-11-01"}
                    ]}
                },
                "NetIncomeLoss": {
                    "units": {"USD": [
                        {"end": "2024-09-28", "val": 93_736_000_000.0, "fy": 2024, "fp": "FY", "form": "10-K", "filed": "2024-11-01"}
                    ]}
                }
            }}
        })
    }

    fn registry(gateway: Arc<FakeSec>) -> ToolRegistry {
        with_sec_tools(ToolRegistry::new(), SecToolsDeps::enabled(gateway))
    }

    fn ctx() -> ToolCtx {
        ToolCtx {
            thread_id: roostbot_core::ThreadId::now(),
            run_id: roostbot_core::RunId::now(),
            call_id: "call-1".to_owned(),
            turn_id: None,
            preapproved: false,
        }
    }

    fn content(output: &ToolOutput) -> Value {
        serde_json::from_str(&output.content).expect("content JSON")
    }

    #[test]
    fn sec_tools_are_not_registered_without_a_gateway() {
        let registry = with_sec_tools(ToolRegistry::new(), SecToolsDeps::unavailable());
        assert!(registry.is_empty());
    }

    #[tokio::test]
    async fn returns_sections_financials_and_edgar_url() {
        let gateway = FakeSec::new(vec![
            (
                "https://www.sec.gov/files/company_tickers.json",
                company_tickers(),
            ),
            (
                "https://data.sec.gov/submissions/CIK0000320193.json",
                submissions(),
            ),
            (
                "https://data.sec.gov/api/xbrl/companyfacts/CIK0000320193.json",
                facts(),
            ),
            (
                "https://www.sec.gov/Archives/edgar/data/320193/000032019324000100/index.json",
                json!({"directory": {"item": [{"name": "ex-99-1.htm"}]}}),
            ),
        ]);
        let tool = registry(gateway).get(GET_SEC_FILING_TOOL).expect("已注册");
        let output = tool
            .call(&ctx(), json!({"symbol": "aapl", "filing_type": "10-K"}))
            .await
            .expect("SEC 成功");
        let content = content(&output);
        let artifact = &content["artifact"];
        assert_eq!(artifact["type"], "sec_filing");
        assert_eq!(artifact["symbol"], "AAPL");
        assert_eq!(artifact["filing_type"], "10-K");
        assert_eq!(
            artifact["edgar_url"],
            "https://www.sec.gov/Archives/edgar/data/320193/000032019324000123/0000320193-24-000123-index.htm"
        );
        assert!(
            artifact["primary_document_url"]
                .as_str()
                .expect("url")
                .ends_with("/aapl-20240928.htm")
        );
        let sections = artifact["sections"].as_array().expect("sections");
        assert!(sections.iter().any(|section| {
            section["title"]
                .as_str()
                .expect("title")
                .contains("Item 1.")
        }));
        assert_eq!(
            artifact["financials"]["revenue"][0]["val"],
            json!(391_035_000_000.0)
        );
        assert!(
            artifact["earnings_call_url"]
                .as_str()
                .expect("earnings release")
                .ends_with("/ex-99-1.htm")
        );
        let summary = content["summary"].as_str().expect("summary");
        assert!(summary.contains("EDGAR：https://www.sec.gov/"), "{summary}");
    }

    #[tokio::test]
    async fn non_us_symbols_error_before_any_fetch() {
        let gateway = FakeSec::new(Vec::new());
        let tool = registry(gateway).get(GET_SEC_FILING_TOOL).expect("已注册");
        for symbol in ["600519.SH", "002371.SZ", "0700.HK", "600519"] {
            let err = tool
                .call(&ctx(), json!({"symbol": symbol}))
                .await
                .expect_err("非美股必须报错");
            assert!(
                matches!(err, ToolError::Coded { ref code, .. } if code == "sec_not_us_filer"),
                "{symbol}: {err:?}"
            );
        }
    }

    #[test]
    fn html_to_text_strips_tags_and_decodes_entities() {
        let text = html_to_text(
            "<html><script>ignore()</script><style>.x{}</style>\
             <p>Revenue &amp; margin</p><table><tr><td>A</td><td>B</td></tr></table></html>",
        );
        assert!(text.contains("Revenue & margin"), "{text}");
        assert!(!text.contains("ignore"), "{text}");
        assert!(text.contains('A') && text.contains('B'), "{text}");
    }

    #[test]
    fn item_headings_do_not_match_ordinary_sentences() {
        assert!(is_item_heading("Item 1. Business"));
        assert!(is_item_heading("ITEM 1A. RISK FACTORS"));
        assert!(!is_item_heading("item 2 of the agreement is price"));
    }

    #[test]
    fn ticker_shapes() {
        assert_eq!(us_ticker(" aapl ").expect("AAPL"), "AAPL");
        assert_eq!(us_ticker("BRK.B").expect("BRK.B"), "BRK.B");
        assert!(us_ticker("AAPL.US").is_ok());
        assert!(us_ticker("600519.SH").is_err());
    }
}
