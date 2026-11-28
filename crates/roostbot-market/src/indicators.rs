//! 技术指标库：**纯函数、无 IO、无 async**。
//!
//! 这里是"后端统一算"的唯一口径来源：#104 的 `ashare.technicals` / `comboRisk`
//! 与行情工具都调它，前端不再自己算一套。
//!
//! ## 对齐约定（硬约定，ADR 0019 §6）
//!
//! - 每个指标返回的数组与输入 `bars`（或 `close`）**等长、下标一一对应**；
//! - 窗口不足的位置是 `None`，**不是 `0`，也不截断数组**——`null` 让前端能把
//!   "还没预热"与"值是 0"分开画；
//! - 输入为空返回空数组；`window == 0` 或 `window > len` 时整列 `None`，不 panic。
//!
//! ## 口径（逐条写死，和前端 / 测试对齐）
//!
//! 括号里是 P0 固定参数（ADR 0019 §6：P0 不做可调参数）。
//!
//! - **MA(n)**：简单移动平均，`MA[i] = mean(close[i-n+1..=i])`，下标 `< n-1` 为 `None`。
//! - **EMA(n)**：`alpha = 2/(n+1)`，第 `n-1` 根用前 `n` 根的**简单平均作种子**，
//!   之后 `EMA[i] = EMA[i-1] + alpha*(close[i] - EMA[i-1])`。
//!   这与 TradingView 的 `ema`（首值种子）不同，是 A 股软件（通达信 / 东财）的写法：
//!   种子是 SMA，避免首根价格把整条线拖偏。
//! - **MACD(12,26,9)**：`DIF = EMA12 - EMA26`；`DEA = EMA9(DIF)`，对 **DIF 的有效值**
//!   做 EMA（种子同样是 SMA9），再把结果散射回原下标；`HIST = 2*(DIF - DEA)`。
//!   柱值乘 2 是东财 / 通达信口径，TradingView 不带这个系数——前端读 `hist` 直接画。
//!   前导 `None`：`DIF` 从下标 25 起有值，`DEA`/`HIST` 从下标 33 起。
//! - **KDJ(9,3,3)**：`RSV = (close - LLV(low,9)) / (HHV(high,9) - LLV(low,9)) * 100`
//!   （9 根窗口内最高价与最低价相等时 `RSV = 50`，不除零）；
//!   `K = (2*K_prev + RSV)/3`、`D = (2*D_prev + K)/3`、`J = 3K - 2D`；
//!   **K、D 初值 50**（中国软件惯例，`KDJ` 从下标 8 起有值）。
//! - **RSI(n)**：Wilder 平滑。`n` 个涨跌幅的简单平均作种子（`avg_gain`/`avg_loss`），
//!   之后 `avg = (avg*(n-1) + cur)/n`；`RSI = 100 - 100/(1+RS)`。
//!   `avg_loss == 0` 时：`avg_gain == 0` → 50，否则 100。下标 `< n` 为 `None`（要 n 个变化）。
//! - **BOLL(20,2)**：`MID = MA20`，`UP = MID + 2*STD`，`LOW = MID - 2*STD`，
//!   `STD` 是**总体标准差**（除以 n，不是 n-1）——A 股软件口径。
//! - **ATR(14)**：`TR[0] = high - low`，`TR[i] = max(high-low, |high-prev_close|,
//!   |low-prev_close|)`；`ATR[13] = mean(TR[0..14])`，之后 Wilder：
//!   `ATR[i] = (ATR[i-1]*13 + TR[i])/14`。
//! - **OBV**：`OBV[0] = 0`，收盘涨则 `+volume`、跌则 `-volume`、平则不变。
//!   首根本身就有值（不需要预热），所以整列 `Some`。
//! - **量比**（`volume_ratio`，5 日）：`今日量 / 前 5 个交易日均量`（**不含当日**）。
//!   下标 `< 5` 为 `None`；前 5 日均量为 0 时 `None`（除零不写 0）。
//! - **换手率**（`turnover_rate`）：`成交量(股) / 流通股本(股) * 100`，单位是**百分数**
//!   （与东财 `f8` 一致：`0.83` 表示 `0.83%`）。流通股本未知时上游给不出，调用方传 `0`
//!   或负值 → `None`，不猜。
//! - **振幅**（`amplitude`）：`(high - low) / 昨收 * 100`（百分数，与东财 `f7` 一致）；
//!   首根没有昨收 → `None`。
//!
//! ## 周 / 月线
//!
//! [`resample`] 由日线重采样：按 `date` 的 ISO 周（周一为一周开始）或自然月分组，
//! `open` 取组内第一根、`high`/`low` 取极值、`close` 取最后一根、`volume` 求和，
//! `date` 取组内**最后一个交易日**（通达信周线的日期口径）。输入按日期升序排列。

use chrono::{Datelike, NaiveDate};

/// 一根 K 线（日线 / 周线 / 月线同构）。
///
/// `date` 是**交易所本地交易日**：周线 / 月线的重采样与端点的 `t` 都按它，
/// 不用 UTC 时间戳（`2026-11-27 00:00+08:00` 的 UTC 日期是 11-26，直接按 UTC
/// 分组会把周一归到上一周）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bar {
    /// 交易日（交易所本地）。
    pub date: NaiveDate,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    /// 成交量。单位由上游决定（A 股日线是手）；量比 / OBV 只用比值与增减，单位不影响。
    pub volume: f64,
}

/// K 线周期。字符串形状钉在 ADR 0019 §6：`1day|1week|1month`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Period {
    Day,
    Week,
    Month,
}

impl Period {
    /// 协议里的取值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Day => "1day",
            Self::Week => "1week",
            Self::Month => "1month",
        }
    }

    /// 解析协议取值；未知值返回 `None`（端点据此 400，不静默回落）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "1day" => Some(Self::Day),
            "1week" => Some(Self::Week),
            "1month" => Some(Self::Month),
            _ => None,
        }
    }
}

/// MA 的窗口（P0 固定）。
pub const MA_WINDOWS: [usize; 4] = [5, 10, 20, 60];
/// EMA 的窗口（P0 固定）。
pub const EMA_WINDOWS: [usize; 2] = [12, 26];
/// MACD 的 `(fast, slow, signal)`。
pub const MACD_PARAMS: (usize, usize, usize) = (12, 26, 9);
/// KDJ 的 `(rsv 窗口, K 平滑, D 平滑)`。
pub const KDJ_PARAMS: (usize, usize, usize) = (9, 3, 3);
/// RSI 的窗口（P0 固定三档）。
pub const RSI_WINDOWS: [usize; 3] = [6, 12, 24];
/// BOLL 的 `(窗口, 倍数)`。
pub const BOLL_PARAMS: (usize, f64) = (20, 2.0);
/// ATR 的窗口。
pub const ATR_WINDOW: usize = 14;
/// 量比的比较窗口（前 N 个交易日均量）。
pub const VOLUME_RATIO_WINDOW: usize = 5;

/// usize → f64。窗口长度都远小于 2^53，这里的精度损失可以忽略；
/// 集中一处 allow，免得每个指标里都写一遍。
#[allow(clippy::cast_precision_loss)]
fn as_f64(value: usize) -> f64 {
    value as f64
}

/// 所有元素都是 `None` 的定长序列（"预热期还不够"）。
fn empty_slots(len: usize) -> Vec<Option<f64>> {
    vec![None; len]
}

/// 简单移动平均。下标 `< window-1` 为 `None`。
#[must_use]
pub fn sma(values: &[f64], window: usize) -> Vec<Option<f64>> {
    let mut out = empty_slots(values.len());
    if window == 0 || values.len() < window {
        return out;
    }
    let mut sum: f64 = values[..window].iter().sum();
    out[window - 1] = Some(sum / as_f64(window));
    for (index, value) in values.iter().enumerate().skip(window) {
        sum += value - values[index - window];
        out[index] = Some(sum / as_f64(window));
    }
    out
}

/// 指数移动平均：第 `window-1` 根用前 `window` 根的简单平均作种子（见模块文档）。
#[must_use]
pub fn ema(values: &[f64], window: usize) -> Vec<Option<f64>> {
    let mut out = empty_slots(values.len());
    if window == 0 || values.len() < window {
        return out;
    }
    let alpha = 2.0 / (as_f64(window) + 1.0);
    let mut previous: f64 = values[..window].iter().sum::<f64>() / as_f64(window);
    out[window - 1] = Some(previous);
    for (index, value) in values.iter().enumerate().skip(window) {
        previous += alpha * (value - previous);
        out[index] = Some(previous);
    }
    out
}

/// 对"带前导 `None`"的序列做 EMA：只在有效值上递推，再散射回原下标。
///
/// MACD 的 `DEA` 需要它：`DIF` 的前 25 根是 `None`，`DEA` 的窗口从**第一个有效
/// `DIF`** 开始数，而不是从数组下标 0 开始数。
fn ema_over_valid(values: &[Option<f64>], window: usize) -> Vec<Option<f64>> {
    let mut out = empty_slots(values.len());
    let valid: Vec<(usize, f64)> = values
        .iter()
        .enumerate()
        .filter_map(|(index, value)| value.map(|value| (index, value)))
        .collect();
    if window == 0 || valid.len() < window {
        return out;
    }
    let series: Vec<f64> = valid.iter().map(|(_, value)| *value).collect();
    for (position, value) in ema(&series, window).into_iter().enumerate() {
        if let Some(value) = value {
            out[valid[position].0] = Some(value);
        }
    }
    out
}

/// MACD 三条线，全部与输入等长。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Macd {
    pub dif: Vec<Option<f64>>,
    pub dea: Vec<Option<f64>>,
    pub hist: Vec<Option<f64>>,
}

/// MACD(12,26,9)。口径见模块文档。
#[must_use]
pub fn macd(close: &[f64]) -> Macd {
    let (fast, slow, signal) = MACD_PARAMS;
    let fast_ema = ema(close, fast);
    let slow_ema = ema(close, slow);
    let dif: Vec<Option<f64>> = fast_ema
        .iter()
        .zip(&slow_ema)
        .map(|(fast, slow)| match (fast, slow) {
            (Some(fast), Some(slow)) => Some(fast - slow),
            _ => None,
        })
        .collect();
    let dea = ema_over_valid(&dif, signal);
    let hist = dif
        .iter()
        .zip(&dea)
        .map(|(dif, dea)| match (dif, dea) {
            (Some(dif), Some(dea)) => Some(2.0 * (dif - dea)),
            _ => None,
        })
        .collect();
    Macd { dif, dea, hist }
}

/// KDJ 三条线，全部与输入等长。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Kdj {
    pub k: Vec<Option<f64>>,
    pub d: Vec<Option<f64>>,
    pub j: Vec<Option<f64>>,
}

/// KDJ(9,3,3)，K / D 初值 50。口径见模块文档。
#[must_use]
pub fn kdj(bars: &[Bar]) -> Kdj {
    let (window, smooth_k, smooth_d) = KDJ_PARAMS;
    let len = bars.len();
    let mut k = empty_slots(len);
    let mut d = empty_slots(len);
    let mut j = empty_slots(len);
    if window == 0 || len < window {
        return Kdj { k, d, j };
    }
    let mut previous_k = 50.0;
    let mut previous_d = 50.0;
    for (index, bar) in bars.iter().enumerate().skip(window - 1) {
        let start = index + 1 - window;
        let high = bars[start..=index]
            .iter()
            .fold(f64::NEG_INFINITY, |acc, bar| acc.max(bar.high));
        let low = bars[start..=index]
            .iter()
            .fold(f64::INFINITY, |acc, bar| acc.min(bar.low));
        let range = high - low;
        let rsv = if range.abs() <= f64::EPSILON {
            50.0
        } else {
            (bar.close - low) / range * 100.0
        };
        previous_k = (previous_k * as_f64(smooth_k - 1) + rsv) / as_f64(smooth_k);
        previous_d = (previous_d * as_f64(smooth_d - 1) + previous_k) / as_f64(smooth_d);
        k[index] = Some(previous_k);
        d[index] = Some(previous_d);
        j[index] = Some(3.0 * previous_k - 2.0 * previous_d);
    }
    Kdj { k, d, j }
}

/// RSI（Wilder 平滑）。下标 `< window` 为 `None`。
#[must_use]
pub fn rsi(close: &[f64], window: usize) -> Vec<Option<f64>> {
    let mut out = empty_slots(close.len());
    if window == 0 || close.len() <= window {
        return out;
    }
    let mut gain = 0.0;
    let mut loss = 0.0;
    for index in 1..=window {
        let change = close[index] - close[index - 1];
        if change >= 0.0 {
            gain += change;
        } else {
            loss -= change;
        }
    }
    let mut average_gain = gain / as_f64(window);
    let mut average_loss = loss / as_f64(window);
    out[window] = Some(rsi_value(average_gain, average_loss));
    for (index, value) in close.iter().enumerate().skip(window + 1) {
        let change = value - close[index - 1];
        let (gain, loss) = if change >= 0.0 {
            (change, 0.0)
        } else {
            (0.0, -change)
        };
        average_gain = (average_gain * as_f64(window - 1) + gain) / as_f64(window);
        average_loss = (average_loss * as_f64(window - 1) + loss) / as_f64(window);
        out[index] = Some(rsi_value(average_gain, average_loss));
    }
    out
}

/// `RS = avg_gain / avg_loss` 的边界（见模块文档：都平盘是 50，不是 NaN）。
fn rsi_value(average_gain: f64, average_loss: f64) -> f64 {
    if average_loss <= f64::EPSILON {
        if average_gain <= f64::EPSILON {
            50.0
        } else {
            100.0
        }
    } else {
        100.0 - 100.0 / (1.0 + average_gain / average_loss)
    }
}

/// BOLL 三条线，全部与输入等长。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Boll {
    pub upper: Vec<Option<f64>>,
    pub mid: Vec<Option<f64>>,
    pub lower: Vec<Option<f64>>,
}

/// BOLL(20,2)，标准差是总体标准差（除以 n）。口径见模块文档。
#[must_use]
pub fn boll(close: &[f64]) -> Boll {
    boll_with(close, BOLL_PARAMS.0, BOLL_PARAMS.1)
}

/// BOLL 的参数化版本：P0 固定是 `(20, 2.0)`，这里拆开只为了让 golden 单测能用
/// 小窗口手算（5 根数据验算总体标准差），生产只走 [`boll`]。
fn boll_with(close: &[f64], window: usize, mult: f64) -> Boll {
    let mid = sma(close, window);
    let mut upper = empty_slots(close.len());
    let mut lower = empty_slots(close.len());
    if window == 0 {
        return Boll { upper, mid, lower };
    }
    for (index, middle) in mid.iter().enumerate() {
        let Some(middle) = middle else {
            continue;
        };
        let start = index + 1 - window;
        let variance = close[start..=index]
            .iter()
            .map(|value| (value - middle).powi(2))
            .sum::<f64>()
            / as_f64(window);
        let deviation = variance.sqrt();
        upper[index] = Some(middle + mult * deviation);
        lower[index] = Some(middle - mult * deviation);
    }
    Boll { upper, mid, lower }
}

/// 真实波幅的 Wilder 平均（ATR14）。下标 `< 13` 为 `None`。
#[must_use]
pub fn atr(bars: &[Bar], window: usize) -> Vec<Option<f64>> {
    let mut out = empty_slots(bars.len());
    if window == 0 || bars.len() < window {
        return out;
    }
    let true_ranges: Vec<f64> = bars
        .iter()
        .enumerate()
        .map(|(index, bar)| {
            let range = bar.high - bar.low;
            if index == 0 {
                range
            } else {
                let previous = bars[index - 1].close;
                range
                    .max((bar.high - previous).abs())
                    .max((bar.low - previous).abs())
            }
        })
        .collect();
    let mut previous: f64 = true_ranges[..window].iter().sum::<f64>() / as_f64(window);
    out[window - 1] = Some(previous);
    for (index, true_range) in true_ranges.iter().enumerate().skip(window) {
        previous = (previous * as_f64(window - 1) + true_range) / as_f64(window);
        out[index] = Some(previous);
    }
    out
}

/// OBV（能量潮）：首根 0，之后按收盘涨跌加减成交量。整列有值。
#[must_use]
pub fn obv(bars: &[Bar]) -> Vec<Option<f64>> {
    let mut out = empty_slots(bars.len());
    let mut running = 0.0;
    for (index, bar) in bars.iter().enumerate() {
        if index > 0 {
            let previous = bars[index - 1].close;
            if bar.close > previous {
                running += bar.volume;
            } else if bar.close < previous {
                running -= bar.volume;
            }
        }
        out[index] = Some(running);
    }
    out
}

/// 量比：今日成交量 / 前 `window` 个交易日均量（不含当日）。下标 `< window` 为 `None`。
#[must_use]
pub fn volume_ratio(bars: &[Bar], window: usize) -> Vec<Option<f64>> {
    let mut out = empty_slots(bars.len());
    if window == 0 || bars.len() <= window {
        return out;
    }
    for index in window..bars.len() {
        let average = bars[index - window..index]
            .iter()
            .map(|bar| bar.volume)
            .sum::<f64>()
            / as_f64(window);
        if average > f64::EPSILON {
            out[index] = Some(bars[index].volume / average);
        }
    }
    out
}

/// 换手率（百分数）：成交量（股）/ 流通股本（股）× 100。
///
/// 流通股本拿不到（`float_shares <= 0`）时返回 `None`：宁可空着，也不猜一个股本。
#[must_use]
pub fn turnover_rate(volume_shares: f64, float_shares: f64) -> Option<f64> {
    if float_shares <= f64::EPSILON || volume_shares < 0.0 {
        return None;
    }
    Some(volume_shares / float_shares * 100.0)
}

/// 振幅（百分数）：`(high - low) / 昨收 * 100`。首根没有昨收 → `None`。
#[must_use]
pub fn amplitude(bars: &[Bar]) -> Vec<Option<f64>> {
    let mut out = empty_slots(bars.len());
    for (index, bar) in bars.iter().enumerate().skip(1) {
        let previous = bars[index - 1].close;
        if previous.abs() > f64::EPSILON {
            out[index] = Some((bar.high - bar.low) / previous * 100.0);
        }
    }
    out
}

/// 日线 → 周线 / 月线重采样（口径见模块文档）。`Period::Day` 原样返回。
#[must_use]
pub fn resample(bars: &[Bar], period: Period) -> Vec<Bar> {
    if period == Period::Day {
        return bars.to_vec();
    }
    let mut out: Vec<Bar> = Vec::new();
    let mut bucket: Option<(i32, u32)> = None;
    for bar in bars {
        let current = match period {
            Period::Day => unreachable!("上面已经短路返回"),
            Period::Week => {
                let week = bar.date.iso_week();
                (week.year(), week.week())
            }
            Period::Month => (bar.date.year(), bar.date.month()),
        };
        if bucket == Some(current) {
            if let Some(last) = out.last_mut() {
                last.high = last.high.max(bar.high);
                last.low = last.low.min(bar.low);
                last.close = bar.close;
                last.volume += bar.volume;
                last.date = bar.date;
            }
            continue;
        }
        bucket = Some(current);
        out.push(*bar);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(date: &str, open: f64, high: f64, low: f64, close: f64, volume: f64) -> Bar {
        Bar {
            date: NaiveDate::parse_from_str(date, "%Y-%m-%d").expect("合法日期"),
            open,
            high,
            low,
            close,
            volume,
        }
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "实际 {actual} 与手算 {expected} 不一致"
        );
    }

    fn value_at(series: &[Option<f64>], index: usize) -> f64 {
        series[index].unwrap_or_else(|| panic!("下标 {index} 应该有值"))
    }

    /// 等长的正向交易日序列（2026-01-05 起，跳过周末不必要：指标只看顺序）。
    fn rising_bars(len: usize) -> Vec<Bar> {
        (0..len)
            .map(|index| {
                let close = 10.0 + as_f64(index);
                let date = NaiveDate::from_ymd_opt(2026, 1, 5).expect("日期")
                    + chrono::Duration::days(i64::try_from(index).expect("小下标"));
                Bar {
                    date,
                    open: close - 0.5,
                    high: close + 0.5,
                    low: close - 0.5,
                    close,
                    volume: 1000.0 + as_f64(index),
                }
            })
            .collect()
    }

    // ---------------------------------------------------------------- MA / EMA

    /// 手算：[1,2,3,4,5] 的 MA3 = [-, -, 2, 3, 4]（(1+2+3)/3=2，(2+3+4)/3=3，(3+4+5)/3=4）。
    #[test]
    fn sma_matches_hand_computation() {
        let out = sma(&[1.0, 2.0, 3.0, 4.0, 5.0], 3);
        assert_eq!(out.len(), 5);
        assert_eq!(out[..2], [None, None]);
        assert_close(value_at(&out, 2), 2.0);
        assert_close(value_at(&out, 3), 3.0);
        assert_close(value_at(&out, 4), 4.0);
    }

    /// 手算：[1,2,3,4,5] 的 EMA3：种子 (1+2+3)/3=2；alpha=2/4=0.5；
    /// 3 → 2+0.5*(4-2)=3；4 → 3+0.5*(5-3)=4。
    #[test]
    fn ema_seeds_with_sma_of_first_window() {
        let out = ema(&[1.0, 2.0, 3.0, 4.0, 5.0], 3);
        assert_eq!(out[..2], [None, None]);
        assert_close(value_at(&out, 2), 2.0);
        assert_close(value_at(&out, 3), 3.0);
        assert_close(value_at(&out, 4), 4.0);
    }

    // ---------------------------------------------------------------- MACD

    /// MACD(12,26,9) 的 golden 用例：40 根，前 20 根收盘 10，后 20 根收盘 20。
    ///
    /// 期望值全部由**闭式**手算得出，不从实现反推：
    /// - `EMA12` 在 20 根之后：`EMA12(t) = 20 - 10*(11/13)^(t-19)`（t=20 起；
    ///   因为 t=19 时 EMA12 种子 = 10，之后每次向 20 收敛 2/13）；
    /// - `EMA26` 的种子在下标 25：`(20*10 + 6*20)/26 = 160/13`；
    ///   之后 `EMA26(t) = 20 - (20 - 160/13)*(25/27)^(t-25)`；
    /// - `DIF = EMA12 - EMA26`，`DEA = EMA9(DIF)`（种子是前 9 个有效 DIF 的均值，
    ///   即下标 33），`HIST = 2*(DIF - DEA)`。
    #[test]
    fn macd_matches_hand_computation() {
        let close: Vec<f64> = (0..40)
            .map(|index| if index < 20 { 10.0 } else { 20.0 })
            .collect();
        let out = macd(&close);

        // 前导 None：DIF 从 25 起，DEA / HIST 从 33 起。
        assert!(out.dif[..25].iter().all(Option::is_none));
        assert!(out.dif[25].is_some());
        assert!(out.dea[..33].iter().all(Option::is_none));
        assert!(out.dea[33].is_some());
        assert_eq!(out.hist.len(), close.len());

        let ema12 = |index: usize| {
            20.0 - 10.0 * (11.0f64 / 13.0).powi(i32::try_from(index - 19).expect("小下标"))
        };
        let ema26_seed = 160.0 / 13.0;
        let ema26 = |index: usize| {
            if index == 25 {
                ema26_seed
            } else {
                20.0 - (20.0 - ema26_seed)
                    * (25.0f64 / 27.0).powi(i32::try_from(index - 25).expect("小下标"))
            }
        };
        let dif = |index: usize| ema12(index) - ema26(index);

        for index in 25..=34 {
            assert_close(value_at(&out.dif, index), dif(index));
        }
        // DIF[25] 的闭式值：16.5643… - 12.3076… = 4.2566…
        assert_close(
            value_at(&out.dif, 25),
            20.0 - 10.0 * (11.0f64 / 13.0).powi(6) - 160.0 / 13.0,
        );

        // DEA 种子 = 前 9 个有效 DIF 的均值（下标 25..=33）。
        let seed: f64 = (25..=33).map(dif).sum::<f64>() / 9.0;
        assert_close(value_at(&out.dea, 33), seed);
        // 之后 alpha = 2/(9+1) = 0.2。
        let mut previous = seed;
        for index in 34..40 {
            previous += 0.2 * (dif(index) - previous);
            assert_close(value_at(&out.dea, index), previous);
        }
        for index in 33..40 {
            assert_close(
                value_at(&out.hist, index),
                2.0 * (value_at(&out.dif, index) - value_at(&out.dea, index)),
            );
        }
    }

    /// 全平盘时 DIF / DEA / HIST 恒为 0（EMA 收敛到同一个值）。
    #[test]
    fn macd_of_flat_series_is_zero() {
        let out = macd(&[10.0; 40]);
        for index in 33..40 {
            assert_close(value_at(&out.dif, index), 0.0);
            assert_close(value_at(&out.dea, index), 0.0);
            assert_close(value_at(&out.hist, index), 0.0);
        }
    }

    // ---------------------------------------------------------------- KDJ

    /// KDJ(9,3,3) 的 golden 用例：11 根。
    ///
    /// - 下标 0..=8：h=10 / l=9 / c=9.5 → RSV=50；K、D 初值 50 → 下标 8 全是 50；
    /// - 下标 9 起：h=11 / l=9.5 / c=11；9 根窗口里 HHV=11、LLV=9 → RSV=100。
    ///   手算：K=(2*50+100)/3=200/3，D=(2*50+200/3)/3=500/9，J=3K-2D=800/9；
    ///   下标 10：K=(2*200/3+100)/3=700/9，D=(2*500/9+700/9)/3=1700/27，
    ///   J=3K-2D=2900/27。
    #[test]
    fn kdj_matches_hand_computation() {
        let mut bars: Vec<Bar> = (0..9)
            .map(|index| {
                bar(
                    &format!("2026-01-{:02}", index + 5),
                    9.5,
                    10.0,
                    9.0,
                    9.5,
                    100.0,
                )
            })
            .collect();
        bars.push(bar("2026-01-14", 10.0, 11.0, 9.5, 11.0, 100.0));
        bars.push(bar("2026-01-15", 11.0, 11.0, 9.5, 11.0, 100.0));

        let out = kdj(&bars);
        assert_eq!(out.k.len(), bars.len());
        assert!(
            out.k[..8].iter().all(Option::is_none),
            "9 根窗口之前不能有值"
        );
        assert_close(value_at(&out.k, 8), 50.0);
        assert_close(value_at(&out.d, 8), 50.0);
        assert_close(value_at(&out.j, 8), 50.0);

        assert_close(value_at(&out.k, 9), 200.0 / 3.0);
        assert_close(value_at(&out.d, 9), 500.0 / 9.0);
        assert_close(value_at(&out.j, 9), 800.0 / 9.0);

        assert_close(value_at(&out.k, 10), 700.0 / 9.0);
        assert_close(value_at(&out.d, 10), 1700.0 / 27.0);
        assert_close(value_at(&out.j, 10), 2900.0 / 27.0);
    }

    // ---------------------------------------------------------------- RSI

    /// RSI(2) 的 golden 用例：收盘 [1,2,3,2,2,4] → 变化 [+1,+1,-1,0,+2]。
    ///
    /// - 下标 2：avg_gain=1、avg_loss=0 → RSI=100；
    /// - 下标 3：avg_gain=(1*1+0)/2=0.5、avg_loss=(0*1+1)/2=0.5 → RSI=50；
    /// - 下标 4：avg_gain=(0.5+0)/2=0.25、avg_loss=(0.5+0)/2=0.25 → RSI=50；
    /// - 下标 5：avg_gain=(0.25+2)/2=1.125、avg_loss=(0.25+0)/2=0.125 → RS=9 → RSI=90。
    #[test]
    fn rsi_matches_hand_computation() {
        let out = rsi(&[1.0, 2.0, 3.0, 2.0, 2.0, 4.0], 2);
        assert_eq!(out[..2], [None, None]);
        assert_close(value_at(&out, 2), 100.0);
        assert_close(value_at(&out, 3), 50.0);
        assert_close(value_at(&out, 4), 50.0);
        assert_close(value_at(&out, 5), 90.0);
    }

    /// 单边上涨时 RSI(6) 恒为 100（avg_loss 为 0 的分支）。
    #[test]
    fn rsi_of_monotonic_rise_is_hundred() {
        let close: Vec<f64> = (0..10).map(|index| 1.0 + as_f64(index)).collect();
        let out = rsi(&close, 6);
        assert!(out[..6].iter().all(Option::is_none));
        for index in 6..10 {
            assert_close(value_at(&out, index), 100.0);
        }
    }

    // ---------------------------------------------------------------- BOLL

    /// 手算：[1,2,3,4,5] 的 BOLL(5,2)：mid=3，总体方差=(4+1+0+1+4)/5=2，
    /// std=√2 → upper=3+2√2、lower=3-2√2。
    #[test]
    fn boll_uses_population_std() {
        let out = boll_with(&[1.0, 2.0, 3.0, 4.0, 5.0], 5, 2.0);
        assert!(out.mid[..4].iter().all(Option::is_none));
        assert_close(value_at(&out.mid, 4), 3.0);
        assert_close(value_at(&out.upper, 4), 3.0 + 2.0 * 2.0f64.sqrt());
        assert_close(value_at(&out.lower, 4), 3.0 - 2.0 * 2.0f64.sqrt());
    }

    // ---------------------------------------------------------------- ATR

    impl Bar {
        fn flat(date: &str) -> Self {
            bar(date, 10.0, 11.0, 9.0, 10.0, 100.0)
        }
    }

    /// 手算：14 根 h=11/l=9/c=10 的 TR 全是 2 → ATR14=2；
    /// 第 15 根 h=13/l=11/c=12：TR=max(2, |13-10|=3, |11-10|=1)=3 →
    /// ATR=(2*13+3)/14=29/14。
    #[test]
    fn atr_matches_hand_computation() {
        let mut bars: Vec<Bar> = (0..14)
            .map(|index| Bar::flat(&format!("2026-01-{:02}", index + 5)))
            .collect();
        bars.push(bar("2026-01-19", 12.0, 13.0, 11.0, 12.0, 100.0));

        let out = atr(&bars, 14);
        assert!(out[..13].iter().all(Option::is_none));
        assert_close(value_at(&out, 13), 2.0);
        assert_close(value_at(&out, 14), 29.0 / 14.0);
    }

    // ---------------------------------------------------------------- OBV / 量比 / 振幅 / 换手率

    /// OBV：首根 0，之后收盘涨 +量、跌 -量、平不动。
    /// [10,11,10.5,10.5,12] × [100,200,300,400,500] → 0, 200, -100, -100, 400。
    #[test]
    fn obv_accumulates_signed_volume() {
        let closes = [10.0, 11.0, 10.5, 10.5, 12.0];
        let volumes = [100.0, 200.0, 300.0, 400.0, 500.0];
        let bars: Vec<Bar> = closes
            .iter()
            .zip(volumes)
            .enumerate()
            .map(|(index, (close, volume))| {
                bar(
                    &format!("2026-01-{:02}", index + 5),
                    *close,
                    *close,
                    *close,
                    *close,
                    volume,
                )
            })
            .collect();

        let out = obv(&bars);
        let expected = [0.0, 200.0, -100.0, -100.0, 400.0];
        for (index, expected) in expected.into_iter().enumerate() {
            assert_close(value_at(&out, index), expected);
        }
    }

    /// 量比（5 日）：量 [100..600] 的第 6 根 = 600 / ((100+200+300+400+500)/5) = 2.0。
    #[test]
    fn volume_ratio_uses_previous_window_average() {
        let bars: Vec<Bar> = (0..6)
            .map(|index| {
                bar(
                    &format!("2026-01-{:02}", index + 5),
                    10.0,
                    10.0,
                    10.0,
                    10.0,
                    100.0 * as_f64(index + 1),
                )
            })
            .collect();
        let out = volume_ratio(&bars, 5);
        assert!(out[..5].iter().all(Option::is_none));
        assert_close(value_at(&out, 5), 2.0);
    }

    /// 振幅（%）：第 2 根 (12-9)/10*100 = 30；首根没有昨收 → None。
    #[test]
    fn amplitude_uses_previous_close() {
        let bars = vec![
            bar("2026-01-05", 10.0, 11.0, 9.0, 10.0, 100.0),
            bar("2026-01-06", 10.0, 12.0, 9.0, 11.0, 100.0),
        ];
        let out = amplitude(&bars);
        assert!(out[0].is_none());
        assert_close(value_at(&out, 1), 30.0);
    }

    /// 换手率是百分数：100 万股 / 1 亿股 = 1.0（即 1%）；流通股本未知一律 None。
    #[test]
    fn turnover_rate_is_percent_of_float() {
        assert_close(
            turnover_rate(1_000_000.0, 100_000_000.0).expect("有值"),
            1.0,
        );
        assert_eq!(turnover_rate(1_000_000.0, 0.0), None);
        assert_eq!(turnover_rate(1_000_000.0, -1.0), None);
    }

    // ---------------------------------------------------------------- 重采样

    /// 日线 → 周线：跨周分组，开取首、高最低取极值、收取末、量求和、日期取本周最后交易日。
    #[test]
    fn resample_to_weekly_buckets_by_iso_week() {
        // 2026-11-23(一) … 11-27(五) 是同一 ISO 周；11-30(一)、12-01(二) 是下一周。
        let bars = vec![
            bar("2026-11-23", 10.0, 11.0, 9.0, 10.5, 100.0),
            bar("2026-11-24", 10.5, 12.0, 10.0, 11.5, 200.0),
            bar("2026-11-25", 11.5, 11.8, 8.0, 9.0, 300.0),
            bar("2026-11-26", 9.0, 10.0, 8.5, 9.5, 400.0),
            bar("2026-11-27", 9.5, 10.2, 9.1, 10.0, 500.0),
            bar("2026-11-30", 10.0, 10.6, 9.8, 10.4, 600.0),
            bar("2026-12-01", 10.4, 10.9, 10.1, 10.8, 700.0),
        ];
        let weekly = resample(&bars, Period::Week);
        assert_eq!(weekly.len(), 2);
        assert_eq!(
            weekly[0].date,
            NaiveDate::from_ymd_opt(2026, 11, 27).expect("日期")
        );
        assert_close(weekly[0].open, 10.0);
        assert_close(weekly[0].high, 12.0);
        assert_close(weekly[0].low, 8.0);
        assert_close(weekly[0].close, 10.0);
        assert_close(weekly[0].volume, 1500.0);
        assert_eq!(
            weekly[1].date,
            NaiveDate::from_ymd_opt(2026, 12, 1).expect("日期")
        );
        assert_close(weekly[1].volume, 1300.0);
    }

    /// 日线 → 月线：按自然月分组。
    #[test]
    fn resample_to_monthly_buckets_by_month() {
        let bars = vec![
            bar("2026-11-27", 10.0, 11.0, 9.0, 10.5, 100.0),
            bar("2026-11-30", 10.5, 12.0, 10.0, 11.5, 200.0),
            bar("2026-12-01", 11.5, 12.5, 11.0, 12.0, 300.0),
        ];
        let monthly = resample(&bars, Period::Month);
        assert_eq!(monthly.len(), 2);
        assert_close(monthly[0].high, 12.0);
        assert_close(monthly[0].volume, 300.0);
        assert_close(monthly[1].close, 12.0);
    }

    /// `Period::Day` 原样返回（端点用同一个入口）。
    #[test]
    fn resample_day_is_identity() {
        let bars = rising_bars(5);
        assert_eq!(resample(&bars, Period::Day), bars);
    }

    // ---------------------------------------------------------------- 契约不变量

    /// ADR 0019 的硬约定：**每条线都与 bars 等长**，预热期是 None 而不是 0、不截断。
    #[test]
    fn every_indicator_is_aligned_with_input() {
        let bars = rising_bars(70);
        let close: Vec<f64> = bars.iter().map(|bar| bar.close).collect();

        let ma: Vec<Vec<Option<f64>>> = MA_WINDOWS
            .iter()
            .map(|window| sma(&close, *window))
            .collect();
        let ema: Vec<Vec<Option<f64>>> = EMA_WINDOWS
            .iter()
            .map(|window| ema(&close, *window))
            .collect();
        let macd = macd(&close);
        let kdj = kdj(&bars);
        let rsi: Vec<Vec<Option<f64>>> = RSI_WINDOWS
            .iter()
            .map(|window| rsi(&close, *window))
            .collect();
        let boll = boll(&close);
        let atr = atr(&bars, ATR_WINDOW);
        let obv = obv(&bars);
        let ratio = volume_ratio(&bars, VOLUME_RATIO_WINDOW);
        let amplitude = amplitude(&bars);

        let mut series: Vec<&Vec<Option<f64>>> = Vec::new();
        series.extend(ma.iter());
        series.extend(ema.iter());
        series.extend([&macd.dif, &macd.dea, &macd.hist]);
        series.extend([&kdj.k, &kdj.d, &kdj.j]);
        series.extend(rsi.iter());
        series.extend([&boll.upper, &boll.mid, &boll.lower]);
        series.extend([&atr, &obv, &ratio, &amplitude]);
        for line in series {
            assert_eq!(line.len(), bars.len(), "每条线必须与 bars 等长");
        }

        // 预热期长度（None 的个数）也钉死，改算法会在这里红。
        let leading_nones =
            |line: &[Option<f64>]| line.iter().take_while(|value| value.is_none()).count();
        assert_eq!(leading_nones(&ma[0]), 4); // MA5
        assert_eq!(leading_nones(&ma[3]), 59); // MA60
        assert_eq!(leading_nones(&ema[1]), 25); // EMA26
        assert_eq!(leading_nones(&macd.dif), 25);
        assert_eq!(leading_nones(&macd.dea), 33);
        assert_eq!(leading_nones(&macd.hist), 33);
        assert_eq!(leading_nones(&kdj.k), 8);
        assert_eq!(leading_nones(&rsi[0]), 6); // RSI6
        assert_eq!(leading_nones(&rsi[2]), 24); // RSI24
        assert_eq!(leading_nones(&boll.mid), 19);
        assert_eq!(leading_nones(&atr), 13);
        assert_eq!(leading_nones(&obv), 0, "OBV 首根就是 0");
        assert_eq!(leading_nones(&ratio), 5);
        assert_eq!(leading_nones(&amplitude), 1);
    }

    /// 边界：空输入、窗口 0、窗口大于长度都不 panic，返回等长的全 None。
    #[test]
    fn degenerate_inputs_stay_aligned_and_do_not_panic() {
        assert!(sma(&[], 5).is_empty());
        assert!(ema(&[1.0], 0).iter().all(Option::is_none));
        assert!(sma(&[1.0, 2.0], 5).iter().all(Option::is_none));
        assert!(ema(&[1.0, 2.0], 5).iter().all(Option::is_none));
        assert!(rsi(&[1.0, 2.0], 6).iter().all(Option::is_none));
        assert!(kdj(&[]).k.is_empty());
        assert!(atr(&[], ATR_WINDOW).is_empty());
        assert!(obv(&[]).is_empty());
        assert!(volume_ratio(&[], VOLUME_RATIO_WINDOW).is_empty());
        assert!(amplitude(&[]).is_empty());
        assert!(resample(&[], Period::Week).is_empty());
    }

    /// `Period::parse` 只认 ADR 里的三个取值，别的一律 `None`（端点据此 400）。
    #[test]
    fn period_parsing_is_strict() {
        assert_eq!(Period::parse("1day"), Some(Period::Day));
        assert_eq!(Period::parse("1week"), Some(Period::Week));
        assert_eq!(Period::parse("1month"), Some(Period::Month));
        assert_eq!(Period::parse("1d"), None);
        assert_eq!(Period::parse("weekly"), None);
        assert_eq!(Period::as_str(Period::Week), "1week");
    }
}
