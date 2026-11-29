//! A 股组合风险（`GET /ashare/combo-risk`）：纯计算，不取数。
//!
//! 输入是多只标的与基准的对齐日线收盘价；输出年化波动 / 最大回撤 / Sharpe
//! （rf = 0）/ Beta / 集中度 / 相关矩阵。取数、缓存、stale 降级在
//! [`crate::eastmoney`]，参数校验在 `roostbot-api`，这里只有可单测的数学。
//!
//! ## 口径（ADR 0019 §5 / #172）
//!
//! - **交易日对齐**：所有标的与基准取日期交集，按日期升序。对齐后不足
//!   [`MIN_HISTORY_DAYS`] 个收盘价时由调用方报"历史不足"（端点 → 422），
//!   本模块只如实给出 [`ComboRisk::aligned_days`]。
//! - **收益**：简单收益率 `close_t / close_{t-1} - 1`。
//! - **年化波动**：日收益样本标准差 × √252。
//! - **最大回撤**：净值曲线（从 1.0 起）的峰谷跌幅，负数，`-0.18` = 跌 18%。
//! - **Sharpe**：日均收益 / 日收益标准差 × √252，rf = 0；标准差为 0 时 `None`。
//! - **Beta**：收益对基准收益的协方差 / 基准收益样本方差。
//! - **组合口径**：每日按给定权重再平衡，组合日收益 = Σ wᵢ × rᵢ。
//! - **相关矩阵**：日收益 Pearson 相关系数；对称、对角 1。零方差序列与任何
//!   序列的相关系数记为 0（不返回 NaN / null，矩阵是数值矩阵）。
//!
//! 所有无法计算的指标是 `None`（响应里是 `null`），不是 0——样本不足与
//! "波动真的是 0"是两件事。

use std::collections::HashMap;

use serde_json::{Value, json};

/// 年化交易日。
pub const TRADING_DAYS_PER_YEAR: f64 = 252.0;

/// 计算组合风险所需的最少对齐交易日数（#172：不足 → 422）。
pub const MIN_HISTORY_DAYS: usize = 60;

/// 基准默认值：沪深 300。
pub const DEFAULT_BENCHMARK: &str = "000300.SH";

/// 一次最多几只标的（ADR 0019 §5）。
pub const MAX_SYMBOLS: usize = 10;

/// 回看交易日：默认 / 下限 / 上限（ADR 0019 §5：默认 120、上限 250；
/// 低于 [`MIN_HISTORY_DAYS`] 的窗口一定算不出 60 日历史，按 400 拒绝）。
pub const DEFAULT_WINDOW: u32 = 120;
/// 回看交易日下限。
pub const MIN_WINDOW: u32 = 60;
/// 回看交易日上限。
pub const MAX_WINDOW: u32 = 250;

/// 一只标的的日线序列：日期（`YYYY-MM-DD`）+ 收盘价。
#[derive(Debug, Clone, PartialEq)]
pub struct RiskSeries {
    pub symbol: String,
    pub name: Option<String>,
    pub points: Vec<SeriesPoint>,
}

/// 一个对齐前的日线点。
#[derive(Debug, Clone, PartialEq)]
pub struct SeriesPoint {
    pub date: String,
    pub close: f64,
}

/// 单标的 / 组合的风险指标；样本不足时为 `None`。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RiskMetrics {
    pub volatility: Option<f64>,
    pub max_drawdown: Option<f64>,
    pub sharpe: Option<f64>,
    pub beta: Option<f64>,
}

/// 一个标的在组合里的权重与自身指标。
#[derive(Debug, Clone, PartialEq)]
pub struct ComboRiskItem {
    pub symbol: String,
    pub name: Option<String>,
    /// 归一化后的权重（所有权重之和 = 1）。
    pub weight: f64,
    pub metrics: RiskMetrics,
}

/// 权重集中度：最大权重 / 前三权重和 / Herfindahl-Hirschman 指数。
#[derive(Debug, Clone, PartialEq)]
pub struct Concentration {
    pub top1: f64,
    pub top3: f64,
    pub hhi: f64,
}

/// 相关矩阵：`symbols` 的顺序与 `corr` 的行列一致。
#[derive(Debug, Clone, PartialEq)]
pub struct CorrelationMatrix {
    pub symbols: Vec<String>,
    pub corr: Vec<Vec<f64>>,
}

/// 组合风险的完整结果（不含信封的 `as_of` / `stale` / `source`）。
#[derive(Debug, Clone, PartialEq)]
pub struct ComboRisk {
    /// 对齐后的交易日数（= 收盘价数）。
    pub aligned_days: usize,
    /// 归一化后的权重，与输入序列同序。
    pub weights: Vec<f64>,
    pub items: Vec<ComboRiskItem>,
    pub portfolio: RiskMetrics,
    pub concentration: Concentration,
    pub matrix: CorrelationMatrix,
    /// 对齐后的最后一个交易日（`YYYY-MM-DD`）；没有对齐日期时为 `None`。
    pub as_of: Option<String>,
}

impl ComboRisk {
    /// 端点响应体（信封字段 `as_of` / `stale` / `source` 由取数层补）。
    ///
    /// `window` 是请求回看的交易日数（原样回显），`benchmark` 是基准代码。
    #[must_use]
    pub fn to_json(&self, window: u32, benchmark: &str) -> Value {
        let items: Vec<Value> = self
            .items
            .iter()
            .map(|item| {
                json!({
                    "symbol": item.symbol,
                    "name": item.name,
                    "weight": item.weight,
                    "volatility": item.metrics.volatility,
                    "max_drawdown": item.metrics.max_drawdown,
                    "sharpe": item.metrics.sharpe,
                    "beta": item.metrics.beta,
                })
            })
            .collect();
        json!({
            "window": window,
            "benchmark": benchmark,
            "aligned_days": self.aligned_days,
            "weights": self.weights,
            "items": items,
            "portfolio": metrics_json(self.portfolio),
            "concentration": {
                "top1": self.concentration.top1,
                "top3": self.concentration.top3,
                "hhi": self.concentration.hhi,
            },
            "matrix": {
                "symbols": self.matrix.symbols,
                "corr": self.matrix.corr,
            },
        })
    }
}

fn metrics_json(metrics: RiskMetrics) -> Value {
    json!({
        "volatility": metrics.volatility,
        "max_drawdown": metrics.max_drawdown,
        "sharpe": metrics.sharpe,
        "beta": metrics.beta,
    })
}

/// 对齐日线并计算组合风险。
///
/// 不做 IO，也不因为历史太短而报错——调用方用
/// [`ComboRisk::aligned_days`] 与 [`MIN_HISTORY_DAYS`] 决定是否 422。
#[must_use]
pub fn compute(series: &[RiskSeries], benchmark: &RiskSeries, weights: &[f64]) -> ComboRisk {
    let count = series.len();
    let weights = normalize_weights(weights, count);

    let closes: Vec<HashMap<&str, f64>> = series.iter().map(close_map).collect();
    let benchmark_closes = close_map(benchmark);

    // 日期交集：以第一只的日期为起点，保留在全部序列与基准里都出现的日期。
    let mut dates: Vec<&str> = closes
        .first()
        .map(|map| map.keys().copied().collect())
        .unwrap_or_default();
    dates.sort_unstable();
    dates.retain(|date| {
        closes.iter().all(|map| map.contains_key(date)) && benchmark_closes.contains_key(date)
    });

    let asset_returns: Vec<Vec<f64>> = closes
        .iter()
        .map(|map| {
            let closes: Vec<f64> = dates.iter().map(|date| map[date]).collect();
            returns_of(&closes)
        })
        .collect();
    let benchmark_returns = returns_of(
        &dates
            .iter()
            .map(|date| benchmark_closes[date])
            .collect::<Vec<f64>>(),
    );

    let items: Vec<ComboRiskItem> = series
        .iter()
        .zip(asset_returns.iter())
        .enumerate()
        .map(|(index, (series, returns))| ComboRiskItem {
            symbol: series.symbol.clone(),
            name: series.name.clone(),
            weight: weights.get(index).copied().unwrap_or(0.0),
            metrics: metrics_of(returns, Some(&benchmark_returns)),
        })
        .collect();

    let portfolio_returns = portfolio_returns(&asset_returns, &weights);

    ComboRisk {
        aligned_days: dates.len(),
        weights: weights.clone(),
        items,
        portfolio: metrics_of(&portfolio_returns, Some(&benchmark_returns)),
        concentration: concentration_of(&weights),
        matrix: correlation_matrix(series, &asset_returns),
        as_of: dates.last().map(|date| (*date).to_owned()),
    }
}

fn close_map(series: &RiskSeries) -> HashMap<&str, f64> {
    series
        .points
        .iter()
        .map(|point| (point.date.as_str(), point.close))
        .collect()
}

/// 简单收益率；前收为 0 的坏点按 0 收益处理（真实行情不会发生）。
fn returns_of(closes: &[f64]) -> Vec<f64> {
    closes
        .windows(2)
        .map(|pair| {
            if pair[0] == 0.0 {
                0.0
            } else {
                pair[1] / pair[0] - 1.0
            }
        })
        .collect()
}

fn metrics_of(returns: &[f64], benchmark: Option<&[f64]>) -> RiskMetrics {
    RiskMetrics {
        volatility: annualized_volatility(returns),
        max_drawdown: max_drawdown(returns),
        sharpe: sharpe(returns),
        beta: benchmark.and_then(|benchmark| beta(returns, benchmark)),
    }
}

fn annualized_volatility(returns: &[f64]) -> Option<f64> {
    sample_std(returns).map(|std| std * TRADING_DAYS_PER_YEAR.sqrt())
}

/// 净值曲线的最大回撤（负数）；没有收益样本时 `None`。
fn max_drawdown(returns: &[f64]) -> Option<f64> {
    if returns.is_empty() {
        return None;
    }
    let mut equity = 1.0;
    let mut peak = 1.0;
    let mut worst = 0.0;
    for value in returns {
        equity *= 1.0 + value;
        if equity > peak {
            peak = equity;
        }
        let drawdown = equity / peak - 1.0;
        if drawdown < worst {
            worst = drawdown;
        }
    }
    Some(worst)
}

fn sharpe(returns: &[f64]) -> Option<f64> {
    let mean = mean(returns)?;
    let std = sample_std(returns)?;
    if std <= f64::EPSILON {
        return None;
    }
    Some(mean / std * TRADING_DAYS_PER_YEAR.sqrt())
}

fn beta(returns: &[f64], benchmark: &[f64]) -> Option<f64> {
    let covariance = covariance(returns, benchmark)?;
    let variance = sample_variance(benchmark)?;
    if variance <= f64::EPSILON {
        return None;
    }
    Some(covariance / variance)
}

/// Pearson 相关系数；零方差序列记为 0，保证矩阵是有限数值矩阵。
fn correlation(left: &[f64], right: &[f64]) -> f64 {
    let (Some(left_std), Some(right_std), Some(covariance)) =
        (sample_std(left), sample_std(right), covariance(left, right))
    else {
        return 0.0;
    };
    if left_std <= f64::EPSILON || right_std <= f64::EPSILON {
        return 0.0;
    }
    (covariance / (left_std * right_std)).clamp(-1.0, 1.0)
}

fn mean(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    Some(values.iter().sum::<f64>() / as_f64(values.len()))
}

fn sample_variance(values: &[f64]) -> Option<f64> {
    if values.len() < 2 {
        return None;
    }
    let mean = mean(values)?;
    let sum: f64 = values.iter().map(|value| (value - mean).powi(2)).sum();
    Some(sum / as_f64(values.len() - 1))
}

fn sample_std(values: &[f64]) -> Option<f64> {
    sample_variance(values).map(f64::sqrt)
}

fn covariance(left: &[f64], right: &[f64]) -> Option<f64> {
    if left.len() != right.len() || left.len() < 2 {
        return None;
    }
    let left_mean = mean(left)?;
    let right_mean = mean(right)?;
    let sum: f64 = left
        .iter()
        .zip(right)
        .map(|(left, right)| (left - left_mean) * (right - right_mean))
        .sum();
    Some(sum / as_f64(left.len() - 1))
}

/// 组合日收益：每日再平衡，Σ wᵢ × rᵢ。
fn portfolio_returns(assets: &[Vec<f64>], weights: &[f64]) -> Vec<f64> {
    let Some(len) = assets.first().map(Vec::len) else {
        return Vec::new();
    };
    (0..len)
        .map(|index| {
            assets
                .iter()
                .zip(weights)
                .map(|(returns, weight)| returns.get(index).copied().unwrap_or(0.0) * weight)
                .sum()
        })
        .collect()
}

/// 权重归一化；非法输入（长度不符 / 负数 / 和为 0）退回等权。
fn normalize_weights(weights: &[f64], count: usize) -> Vec<f64> {
    if count == 0 {
        return Vec::new();
    }
    let equal = || vec![1.0 / as_f64(count); count];
    if weights.len() != count
        || !weights
            .iter()
            .all(|weight| weight.is_finite() && *weight >= 0.0)
    {
        return equal();
    }
    let sum: f64 = weights.iter().sum();
    if sum <= f64::EPSILON {
        return equal();
    }
    weights.iter().map(|weight| weight / sum).collect()
}

fn concentration_of(weights: &[f64]) -> Concentration {
    if weights.is_empty() {
        return Concentration {
            top1: 0.0,
            top3: 0.0,
            hhi: 0.0,
        };
    }
    let mut sorted = weights.to_vec();
    sorted.sort_by(|left, right| right.total_cmp(left));
    Concentration {
        top1: sorted.first().copied().unwrap_or(0.0),
        top3: sorted.iter().take(3).sum(),
        hhi: weights.iter().map(|weight| weight * weight).sum(),
    }
}

fn correlation_matrix(series: &[RiskSeries], returns: &[Vec<f64>]) -> CorrelationMatrix {
    let count = series.len();
    let mut corr = vec![vec![0.0; count]; count];
    for (row, row_returns) in returns.iter().enumerate() {
        for (column, column_returns) in returns.iter().enumerate().take(row + 1) {
            let value = if row == column {
                1.0
            } else {
                correlation(row_returns, column_returns)
            };
            corr[row][column] = value;
            corr[column][row] = value;
        }
    }
    CorrelationMatrix {
        symbols: series.iter().map(|series| series.symbol.clone()).collect(),
        corr,
    }
}

/// usize → f64。序列长度远小于 2^53，精度损失可以忽略。
#[allow(clippy::cast_precision_loss)]
fn as_f64(value: usize) -> f64 {
    value as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(index: usize) -> String {
        let start = chrono::NaiveDate::from_ymd_opt(2026, 1, 1).expect("合法日期");
        (start + chrono::TimeDelta::days(i64::try_from(index).expect("小下标")))
            .format("%Y-%m-%d")
            .to_string()
    }

    /// 从「日收益序列」反推收盘价（首日 100），日期从 2026-01-01 连续。
    fn series_from_returns(symbol: &str, returns: &[f64]) -> RiskSeries {
        let mut close = 100.0;
        let mut points = vec![SeriesPoint {
            date: date(0),
            close,
        }];
        for (index, value) in returns.iter().enumerate() {
            close *= 1.0 + value;
            points.push(SeriesPoint {
                date: date(index + 1),
                close,
            });
        }
        RiskSeries {
            symbol: symbol.to_owned(),
            name: None,
            points,
        }
    }

    fn series_from_closes(symbol: &str, closes: &[f64]) -> RiskSeries {
        RiskSeries {
            symbol: symbol.to_owned(),
            name: None,
            points: closes
                .iter()
                .enumerate()
                .map(|(index, close)| SeriesPoint {
                    date: date(index),
                    close: *close,
                })
                .collect(),
        }
    }

    fn repeat(pattern: &[f64], times: usize) -> Vec<f64> {
        pattern
            .iter()
            .copied()
            .cycle()
            .take(pattern.len() * times)
            .collect()
    }

    fn approx(left: f64, right: f64) {
        assert!(
            (left - right).abs() < 1e-9,
            "期望 {right}，实际 {left}（差 {}）",
            (left - right).abs()
        );
    }

    fn finite(value: Option<f64>) -> f64 {
        value.expect("指标应有值")
    }

    /// 验收「golden 单测」：2 只样例（A 收益 ±10%、B 收益 ±20%，基准 = B）
    /// 的波动 / 回撤 / Sharpe / Beta 与手算一致。样本从 5 个收盘价来，短样本
    /// 不影响纯函数的正确性（60 日门槛在取数层判定）。
    #[test]
    fn golden_two_symbols_match_hand_calculation() {
        let a = series_from_returns("600519.SH", &[0.10, -0.10, 0.10, -0.10]);
        let b = series_from_returns("000001.SZ", &[0.20, -0.20, 0.20, -0.20]);
        let benchmark = series_from_returns("000300.SH", &[0.20, -0.20, 0.20, -0.20]);
        let risk = compute(&[a, b], &benchmark, &[0.5, 0.5]);

        assert_eq!(risk.aligned_days, 5);
        assert_eq!(risk.as_of, Some(date(4)));
        assert_eq!(risk.weights.len(), 2);
        approx(risk.weights[0], 0.5);

        // A：收益 [+10%, -10%, +10%, -10%]，均值 0，样本方差 = 4×0.01/3。
        let a = risk.items[0].metrics;
        approx(
            finite(a.volatility),
            (0.04 / 3.0_f64).sqrt() * TRADING_DAYS_PER_YEAR.sqrt(),
        );
        // 净值 1 → 1.1 → 0.99 → 1.089 → 0.9801，峰值 1.1，回撤 = 0.9801/1.1 − 1。
        approx(finite(a.max_drawdown), -0.109);
        approx(finite(a.sharpe), 0.0);
        // B 的日收益 = 2 × A，对基准（B）的 Beta = 1。
        approx(finite(a.beta), 0.5);

        // B：样本方差 = 4×0.04/3，净值回撤 = 0.9216/1.2 − 1。
        let b = risk.items[1].metrics;
        approx(
            finite(b.volatility),
            (0.16 / 3.0_f64).sqrt() * TRADING_DAYS_PER_YEAR.sqrt(),
        );
        approx(finite(b.max_drawdown), -0.232);
        approx(finite(b.sharpe), 0.0);
        approx(finite(b.beta), 1.0);

        // 等权组合日收益 = 1.5 × A：方差 = 4×0.0225/3，回撤按 0.95550625/1.15 − 1。
        let portfolio = risk.portfolio;
        approx(
            finite(portfolio.volatility),
            (0.09 / 3.0_f64).sqrt() * TRADING_DAYS_PER_YEAR.sqrt(),
        );
        approx(finite(portfolio.max_drawdown), -0.169_125);
        approx(finite(portfolio.sharpe), 0.0);
        approx(finite(portfolio.beta), 0.75);

        // 集中度：等权 2 只。
        approx(risk.concentration.top1, 0.5);
        approx(risk.concentration.top3, 1.0);
        approx(risk.concentration.hhi, 0.5);

        // 相关矩阵：B = 2A，相关系数 1。
        assert_eq!(risk.matrix.symbols, vec!["600519.SH", "000001.SZ"]);
        approx(risk.matrix.corr[0][0], 1.0);
        approx(risk.matrix.corr[1][1], 1.0);
        approx(risk.matrix.corr[0][1], 1.0);
    }

    /// 验收「相关矩阵对称、对角 1」：三只标的、两两相关 1 / 0 / 0。
    #[test]
    fn correlation_matrix_is_symmetric_with_unit_diagonal() {
        let a = series_from_returns("A", &repeat(&[0.01, -0.01], 30));
        let b = series_from_returns("B", &repeat(&[0.02, -0.02], 30));
        let c = series_from_returns("C", &repeat(&[0.01, 0.01, -0.01, -0.01], 15));
        let benchmark = series_from_returns("000300.SH", &repeat(&[0.02, -0.02], 30));
        let risk = compute(&[a, b, c], &benchmark, &[1.0 / 3.0, 1.0 / 3.0, 1.0 / 3.0]);

        assert_eq!(risk.aligned_days, 61);
        assert_eq!(risk.matrix.symbols, vec!["A", "B", "C"]);
        for (index, row) in risk.matrix.corr.iter().enumerate() {
            approx(row[index], 1.0);
            for (column, value) in row.iter().enumerate() {
                approx(*value, risk.matrix.corr[column][index]);
            }
        }
        approx(risk.matrix.corr[0][1], 1.0);
        approx(risk.matrix.corr[0][2], 0.0);
        approx(risk.matrix.corr[1][2], 0.0);
    }

    /// 对齐取日期交集：任一序列或基准缺一天，那天就不进入计算。
    #[test]
    fn alignment_takes_the_date_intersection() {
        let a = series_from_closes("A", &[100.0, 101.0, 102.0, 103.0, 104.0, 105.0]);
        // B 缺 2026-01-03（下标 2，停牌），其余日期与 A 相同。
        let b = RiskSeries {
            symbol: "B".to_owned(),
            name: None,
            points: [0, 1, 3, 4, 5]
                .into_iter()
                .zip([100.0, 100.5, 101.0, 101.5, 102.0])
                .map(|(index, close)| SeriesPoint {
                    date: date(index),
                    close,
                })
                .collect(),
        };
        let benchmark = series_from_closes("000300.SH", &[100.0; 6]);
        let risk = compute(&[a, b], &benchmark, &[1.0, 1.0]);

        // B 缺一天，交集是 5（不是 4）：其余 5 天都在三条序列里。
        assert_eq!(risk.aligned_days, 5);
        assert_eq!(risk.as_of, Some(date(5)));
        assert_eq!(risk.matrix.corr.len(), 2);
    }

    #[test]
    fn constant_series_has_zero_volatility_and_no_sharpe_or_beta() {
        let flat = series_from_closes("FLAT", &[100.0; 61]);
        let moving = series_from_returns("MOVE", &repeat(&[0.01, -0.01], 30));
        let benchmark = series_from_closes("000300.SH", &[100.0; 61]);
        let risk = compute(&[flat, moving], &benchmark, &[0.5, 0.5]);

        approx(finite(risk.items[0].metrics.volatility), 0.0);
        approx(finite(risk.items[0].metrics.max_drawdown), 0.0);
        assert!(risk.items[0].metrics.sharpe.is_none());
        assert!(risk.items[0].metrics.beta.is_none());
        // 零方差序列与任何序列的相关系数是 0，矩阵仍是有限数值。
        approx(risk.matrix.corr[0][1], 0.0);
        approx(risk.matrix.corr[0][0], 1.0);
    }

    #[test]
    fn weights_are_normalized_and_illegal_input_falls_back_to_equal() {
        let a = series_from_returns("A", &repeat(&[0.01, -0.01], 30));
        let b = series_from_returns("B", &repeat(&[0.02, -0.02], 30));
        let benchmark = series_from_returns("000300.SH", &repeat(&[0.02, -0.02], 30));

        let risk = compute(&[a.clone(), b.clone()], &benchmark, &[3.0, 1.0]);
        approx(risk.weights[0], 0.75);
        approx(risk.weights[1], 0.25);
        approx(risk.concentration.top1, 0.75);
        approx(risk.concentration.top3, 1.0);
        approx(risk.concentration.hhi, 0.625);

        // 长度不符 / 负数 / 零和都退回等权，不 panic。
        for illegal in [vec![1.0], vec![-1.0, 2.0], vec![0.0, 0.0]] {
            let risk = compute(&[a.clone(), b.clone()], &benchmark, &illegal);
            approx(risk.weights[0], 0.5);
            approx(risk.weights[1], 0.5);
        }
    }

    #[test]
    fn json_shape_carries_every_contract_field() {
        let a = series_from_returns("600519.SH", &repeat(&[0.01, -0.01], 30));
        let benchmark = series_from_returns("000300.SH", &repeat(&[0.02, -0.02], 30));
        let risk = compute(std::slice::from_ref(&a), &benchmark, &[1.0]);
        let body = risk.to_json(120, "000300.SH");

        assert_eq!(body["window"], json!(120));
        assert_eq!(body["benchmark"], json!("000300.SH"));
        assert_eq!(body["aligned_days"], json!(61));
        assert_eq!(body["items"][0]["symbol"], json!("600519.SH"));
        assert!(body["items"][0]["name"].is_null());
        assert_eq!(body["portfolio"]["beta"].as_f64(), Some(0.5));
        assert!(body["concentration"]["top1"].as_f64().is_some());
        assert_eq!(body["matrix"]["symbols"], json!(["600519.SH"]));
        assert_eq!(body["matrix"]["corr"], json!([[1.0]]));
        assert_eq!(
            body["matrix"]["corr"][0][0].as_f64(),
            Some(1.0),
            "对角必须是 1"
        );
    }
}
