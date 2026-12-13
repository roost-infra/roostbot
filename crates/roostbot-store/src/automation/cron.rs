//! 最小 cron 解析与下一次触发时间。
//!
//! 语法是**手写子集**（不引 cron crate，见批次 07 §6 与 ADR 0056）：
//!
//! ```text
//! 分 时 日 月 周
//! *          任意值
//! */n        从字段下界开始每 n 个取一个
//! 数字        单个值
//! a-b        闭区间（含端点）；不接受 a-b/n、英文星期名
//! a,b,c      逗号列表（列表项可以是数字或 a-b）
//! L          仅日字段：当月最后一天（28/29/30/31 都算）
//! ```
//!
//! 前端排班实际发出工作日 `1-5` 与月末 `L`（`apps/web/.../utils/cron.ts` 的
//! `buildCron`）。周字段 0 = 周日 … 6 = 周六，兼容标准 cron 的 7 = 周日。
//! 日与周**同时受限**时按 Vixie 语义取"或"（先到者触发）；否则取"与"。
//!
//! `next_after` 按 UTC 算（老调用方）；`next_after_in_timezone` 按 IANA 时区算，
//! 数据库里始终存 UTC 的 timestamptz。

use chrono::{
    DateTime, Datelike, Days, LocalResult, NaiveDate, NaiveDateTime, TimeDelta, TimeZone, Timelike,
    Utc,
};
use chrono_tz::Tz;
use thiserror::Error;

/// 一次解析成功的排班。矩阵比原始字符串大，但匹配是 O(1) 且不用每次重解析。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronSchedule {
    minutes: [bool; 60],
    hours: [bool; 24],
    days: [bool; 31],
    months: [bool; 12],
    weekdays: [bool; 7],
    /// 日字段是否"受限"（不是以 `*` 开头）。Vixie 的 dom/dow 或语义需要它。
    dom_restricted: bool,
    /// 周字段是否受限。
    dow_restricted: bool,
    /// 日字段含 `L`：匹配当月最后一天，不能展开成固定下标。
    last_day: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CronError {
    #[error("cron 必须是 5 段（分 时 日 月 周），实际 {0} 段")]
    FieldCount(usize),
    #[error("{field} 字段非法: {value:?}")]
    InvalidField { field: &'static str, value: String },
    #[error("{field} 字段超出范围 {value}（允许 {min}–{max}）")]
    OutOfRange {
        field: &'static str,
        value: u32,
        min: u32,
        max: u32,
    },
    #[error("{field} 的步长必须 ≥ 1")]
    ZeroStep { field: &'static str },
    #[error("cron 永远不会有下一次触发")]
    Never,
    #[error("未知 IANA 时区: {0}")]
    UnknownTimezone(String),
}

impl CronSchedule {
    /// 解析五个字段。失败时返回可展示给客户端的 [`CronError`]。
    #[allow(clippy::similar_names)] // minute/hour/day/month/weekday 字段名天然相近
    pub fn parse(raw: &str) -> Result<Self, CronError> {
        let fields: Vec<&str> = raw.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(CronError::FieldCount(fields.len()));
        }

        let minute_field = parse_field(fields[0], "分", 0, 59, false)?;
        let hour_field = parse_field(fields[1], "时", 0, 23, false)?;
        let day_field = parse_field(fields[2], "日", 1, 31, true)?;
        let month_field = parse_field(fields[3], "月", 1, 12, false)?;
        let weekday_field = parse_field(fields[4], "周", 0, 7, false)?;

        let mut schedule = Self {
            minutes: [false; 60],
            hours: [false; 24],
            days: [false; 31],
            months: [false; 12],
            weekdays: [false; 7],
            dom_restricted: day_field.restricted,
            dow_restricted: weekday_field.restricted,
            last_day: day_field.last_day,
        };
        for value in minute_field.values {
            schedule.minutes[value as usize] = true;
        }
        for value in hour_field.values {
            schedule.hours[value as usize] = true;
        }
        for value in day_field.values {
            // 日字段的 1 落到下标 0。
            schedule.days[value as usize - 1] = true;
        }
        for value in month_field.values {
            schedule.months[value as usize - 1] = true;
        }
        for value in weekday_field.values {
            // 7 视为周日；0 也是周日，所以两者都落到下标 0。
            schedule.weekdays[value as usize % 7] = true;
        }
        Ok(schedule)
    }

    /// `now` 之后（严格大于）的下一次触发时刻，按分钟对齐。
    ///
    /// 搜索窗口 10 年：足够覆盖 `0 0 29 2 *` 跨世纪闰年规则（2096 → 2104 要 8 年），
    /// 又不会为"2 月 31 日"这种永不成立的条件无限循环——找不到就返回 `None`。
    #[must_use]
    pub fn next_after(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.next_after_local(now.naive_utc())
            .map(|naive| naive.and_utc())
    }

    /// 在某个 IANA 时区的当地时钟上找下一次触发，返回 UTC。
    ///
    /// 夏令时口径（与 dsalpha 的 croniter + zoneinfo 一致，但把边界写死）：
    /// - 春季跳过的当地时间（如纽约 3 月某天的 02:30）**不存在**：跳过这个候选，
    ///   顺延到下一个匹配的时刻，而不是假装它存在；
    /// - 秋季重复的当地时间出现两次：取**较早**的那个 UTC 时刻（第一次出现）。
    pub fn next_after_in_timezone(
        &self,
        now: DateTime<Utc>,
        timezone: &str,
    ) -> Result<Option<DateTime<Utc>>, CronError> {
        let tz = parse_timezone(timezone)?;
        Ok(self.next_after_tz(now, tz))
    }

    fn next_after_tz(&self, now: DateTime<Utc>, tz: Tz) -> Option<DateTime<Utc>> {
        let mut candidate = now
            .with_timezone(&tz)
            .naive_local()
            .with_second(0)?
            .with_nanosecond(0)?
            + TimeDelta::minutes(1);
        let horizon = candidate + TimeDelta::days(366 * 10);

        while candidate < horizon {
            if !self.month_matches(candidate.month()) {
                candidate = next_month_start(candidate)?;
                continue;
            }
            if !self.day_matches(candidate) {
                candidate = next_day_start(candidate)?;
                continue;
            }
            if !self.hours[usize::try_from(candidate.hour()).ok()?] {
                candidate = next_hour_start(candidate)?;
                continue;
            }
            if !self.minutes[usize::try_from(candidate.minute()).ok()?] {
                candidate += TimeDelta::minutes(1);
                continue;
            }
            match tz.from_local_datetime(&candidate) {
                LocalResult::Single(local) => return Some(local.with_timezone(&Utc)),
                LocalResult::Ambiguous(earlier, _) => {
                    return Some(earlier.with_timezone(&Utc));
                }
                // 这个墙上时间被夏令时跳过了：继续找下一个匹配的分钟。
                LocalResult::None => {
                    candidate += TimeDelta::minutes(1);
                }
            }
        }
        None
    }

    fn next_after_local(&self, now: NaiveDateTime) -> Option<NaiveDateTime> {
        let mut candidate = now.with_second(0)?.with_nanosecond(0)? + TimeDelta::minutes(1);
        let horizon = candidate + TimeDelta::days(366 * 10);

        while candidate < horizon {
            if !self.month_matches(candidate.month()) {
                candidate = next_month_start(candidate)?;
                continue;
            }
            if !self.day_matches(candidate) {
                candidate = next_day_start(candidate)?;
                continue;
            }
            if !self.hours[usize::try_from(candidate.hour()).ok()?] {
                candidate = next_hour_start(candidate)?;
                continue;
            }
            if !self.minutes[usize::try_from(candidate.minute()).ok()?] {
                candidate += TimeDelta::minutes(1);
                continue;
            }
            return Some(candidate);
        }
        None
    }

    fn month_matches(&self, month: u32) -> bool {
        usize::try_from(month)
            .ok()
            .and_then(|month| month.checked_sub(1))
            .and_then(|index| self.months.get(index).copied())
            .unwrap_or(false)
    }

    fn day_matches(&self, candidate: NaiveDateTime) -> bool {
        let listed = usize::try_from(candidate.day())
            .ok()
            .and_then(|day| day.checked_sub(1))
            .and_then(|index| self.days.get(index).copied())
            .unwrap_or(false);
        let dom = listed || (self.last_day && is_month_end(candidate));
        let dow = usize::try_from(candidate.weekday().num_days_from_sunday())
            .ok()
            .and_then(|index| self.weekdays.get(index).copied())
            .unwrap_or(false);
        if self.dom_restricted && self.dow_restricted {
            // Vixie：两者都受限时"先到者"触发。
            dom || dow
        } else {
            dom && dow
        }
    }
}

/// 解析 IANA 时区；`UTC` 也走同一张表（chrono-tz）。
pub fn parse_timezone(name: &str) -> Result<Tz, CronError> {
    name.trim()
        .parse::<Tz>()
        .map_err(|_| CronError::UnknownTimezone(name.to_owned()))
}

/// 时区是否合法（API 校验 400 `invalid_timezone` 用）。
#[must_use]
pub fn timezone_is_valid(name: &str) -> bool {
    parse_timezone(name).is_ok()
}

/// 自动化时钟上的日期（"名称 — 2026-11-28" 的标题用）。
///
/// 时区坏了退回 UTC：一行脏数据不该让调度整条停摆。
#[must_use]
pub fn local_date(timezone: &str, now: DateTime<Utc>) -> String {
    let tz = parse_timezone(timezone).unwrap_or(Tz::UTC);
    now.with_timezone(&tz).format("%Y-%m-%d").to_string()
}

/// `next_after` 的时区版：解析 + 计算，供 store/API 共用。
pub fn next_run_in_timezone(
    cron: &str,
    timezone: &str,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, CronError> {
    CronSchedule::parse(cron)?.next_after_in_timezone(now, timezone)
}

struct ParsedField {
    values: Vec<u32>,
    /// 字段不以 `*` 开头（`*/n` 也不受限）。Vixie 的日/周"或"语义要用它。
    restricted: bool,
    /// 日字段的 `L`。其它字段恒为 false。
    last_day: bool,
}

fn parse_field(
    raw: &str,
    field: &'static str,
    min: u32,
    max: u32,
    allow_last_day: bool,
) -> Result<ParsedField, CronError> {
    if raw.is_empty() {
        return Err(CronError::InvalidField {
            field,
            value: raw.to_owned(),
        });
    }
    // "受限"按标准 cron 的定义：字段不以 `*` 开头（`*/n` 也不受限）。
    let restricted = !raw.starts_with('*');
    let mut values = std::collections::BTreeSet::new();
    let mut last_day = false;

    for item in raw.split(',') {
        if item.is_empty() {
            return Err(CronError::InvalidField {
                field,
                value: raw.to_owned(),
            });
        }
        if item == "*" {
            for value in min..=max {
                values.insert(value);
            }
        } else if let Some(step) = item.strip_prefix("*/") {
            let step = parse_number(step, field)?;
            if step == 0 {
                return Err(CronError::ZeroStep { field });
            }
            let mut value = min;
            loop {
                values.insert(value);
                let Some(next) = value.checked_add(step) else {
                    break;
                };
                if next > max {
                    break;
                }
                value = next;
            }
        } else if item == "L" {
            if !allow_last_day {
                return Err(CronError::InvalidField {
                    field,
                    value: item.to_owned(),
                });
            }
            last_day = true;
        } else if let Some((start_raw, end_raw)) = item.split_once('-') {
            // 步进范围 `a-b/n` 与倒序 `b-a` 不在子集里：前端不发出，解析失败比
            // 猜一个步长更安全。
            if start_raw.is_empty() || end_raw.is_empty() || end_raw.contains('-') {
                return Err(CronError::InvalidField {
                    field,
                    value: item.to_owned(),
                });
            }
            let start = parse_number(start_raw, field)?;
            let end = parse_number(end_raw, field)?;
            if start > end {
                return Err(CronError::InvalidField {
                    field,
                    value: item.to_owned(),
                });
            }
            check_range(field, start, min, max)?;
            check_range(field, end, min, max)?;
            for value in start..=end {
                values.insert(value);
            }
        } else {
            let value = parse_number(item, field)?;
            check_range(field, value, min, max)?;
            values.insert(value);
        }
    }

    if values.is_empty() && !last_day {
        return Err(CronError::InvalidField {
            field,
            value: raw.to_owned(),
        });
    }
    Ok(ParsedField {
        values: values.into_iter().collect(),
        restricted,
        last_day,
    })
}

fn check_range(field: &'static str, value: u32, min: u32, max: u32) -> Result<(), CronError> {
    if value < min || value > max {
        Err(CronError::OutOfRange {
            field,
            value,
            min,
            max,
        })
    } else {
        Ok(())
    }
}

/// 候选日期是不是该月最后一天。下一天跨月（或日历溢出）即是。
fn is_month_end(time: NaiveDateTime) -> bool {
    time.date()
        .checked_add_days(Days::new(1))
        .is_none_or(|next| next.month() != time.month())
}

fn parse_number(raw: &str, field: &'static str) -> Result<u32, CronError> {
    raw.parse::<u32>().map_err(|_| CronError::InvalidField {
        field,
        value: raw.to_owned(),
    })
}

/// 下一个月第一天的 00:00。
fn next_month_start(time: NaiveDateTime) -> Option<NaiveDateTime> {
    let (year, month) = if time.month() == 12 {
        (time.year().checked_add(1)?, 1)
    } else {
        (time.year(), time.month() + 1)
    };
    NaiveDate::from_ymd_opt(year, month, 1)?.and_hms_opt(0, 0, 0)
}

/// 下一天 00:00。
fn next_day_start(time: NaiveDateTime) -> Option<NaiveDateTime> {
    time.date()
        .checked_add_days(Days::new(1))?
        .and_hms_opt(0, 0, 0)
}

/// 下一个整点（23:xx → 次日 00:00）。
fn next_hour_start(time: NaiveDateTime) -> Option<NaiveDateTime> {
    Some(time.with_minute(0)?.with_second(0)?.with_nanosecond(0)? + TimeDelta::hours(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .expect("测试时间是合法 RFC 3339")
            .with_timezone(&Utc)
    }

    fn next(cron: &str, now: &str) -> DateTime<Utc> {
        CronSchedule::parse(cron)
            .expect("cron 应当合法")
            .next_after(at(now))
            .expect("应当有下一次触发")
    }

    // ------------------------------------------------------- 解析

    #[test]
    fn parses_wildcards_steps_numbers_and_lists() {
        assert!(CronSchedule::parse("* * * * *").is_ok());
        assert!(CronSchedule::parse("*/5 */2 */3 */4 */2").is_ok());
        assert!(CronSchedule::parse("0,15,30,45 9,18 1,15 1,6,12 0,3").is_ok());
        // 周 7 是周日。
        assert!(CronSchedule::parse("0 0 * * 7").is_ok());
        // 前端工作日与月末：`1-5` 与日字段 `L`。
        assert!(CronSchedule::parse("0 7 * * 1-5").is_ok());
        assert!(CronSchedule::parse("30 18 L * *").is_ok());
        assert!(CronSchedule::parse("0 9-17 * * 1-5").is_ok());
        assert!(CronSchedule::parse("1-3,5 * * * *").is_ok());
    }

    #[test]
    fn rejects_invalid_crons() {
        assert_eq!(
            CronSchedule::parse("* * * *"),
            Err(CronError::FieldCount(4))
        );
        assert_eq!(
            CronSchedule::parse("* * * * * *"),
            Err(CronError::FieldCount(6))
        );
        assert!(matches!(
            CronSchedule::parse("60 * * * *"),
            Err(CronError::OutOfRange { field: "分", .. })
        ));
        assert!(matches!(
            CronSchedule::parse("* 24 * * *"),
            Err(CronError::OutOfRange { field: "时", .. })
        ));
        assert!(matches!(
            CronSchedule::parse("* * 0 * *"),
            Err(CronError::OutOfRange { field: "日", .. })
        ));
        assert!(matches!(
            CronSchedule::parse("* * * 13 *"),
            Err(CronError::OutOfRange { field: "月", .. })
        ));
        assert!(matches!(
            CronSchedule::parse("* * * * 8"),
            Err(CronError::OutOfRange { field: "周", .. })
        ));
        assert!(matches!(
            CronSchedule::parse("*/0 * * * *"),
            Err(CronError::ZeroStep { field: "分" })
        ));
        // 倒序、步进范围、日以外的 L、英文星期名仍非法。
        assert!(CronSchedule::parse("5-1 * * * *").is_err());
        assert!(CronSchedule::parse("1-5/2 * * * *").is_err());
        assert!(CronSchedule::parse("0 0 * * L").is_err());
        assert!(CronSchedule::parse("L * * * *").is_err());
        assert!(CronSchedule::parse("0 7 LW * *").is_err());
        assert!(CronSchedule::parse("a * * * *").is_err());
        assert!(CronSchedule::parse("0 9 * * MON").is_err());
        assert!(CronSchedule::parse("1,,2 * * * *").is_err());
        assert!(CronSchedule::parse("  ").is_err());
    }

    // ------------------------------------------------------- 下一次触发

    #[test]
    fn next_is_strictly_after_now_and_minute_aligned() {
        // 10:15:30 的 */15 下一次是 10:30，不是 10:15。
        let computed = next("*/15 * * * *", "2026-11-27T10:15:30Z");
        assert_eq!(computed, at("2026-11-27T10:30:00Z"));
        // 秒与纳秒被截掉。
        let computed = next("*/15 * * * *", "2026-11-27T10:16:00Z");
        assert_eq!(computed, at("2026-11-27T10:30:00Z"));
    }

    #[test]
    fn next_crosses_hour_day_month_and_year() {
        // 跨小时。
        assert_eq!(
            next("0 * * * *", "2026-11-27T10:30:00Z"),
            at("2026-11-27T11:00:00Z")
        );
        // 跨天：04-30 之后是 05-01（4 月只有 30 天）。
        assert_eq!(
            next("0 0 1 * *", "2026-04-30T23:59:00Z"),
            at("2026-05-01T00:00:00Z")
        );
        // 跨月：11-01 之后的下一个 31 日是 12-31。
        assert_eq!(
            next("0 0 31 * *", "2026-11-01T00:00:00Z"),
            at("2026-12-31T00:00:00Z")
        );
        // 跨年。
        assert_eq!(
            next("0 0 1 1 *", "2026-11-27T01:02:00Z"),
            at("2027-01-01T00:00:00Z")
        );
        // 月末边界：12-31 23:59 之后是 01-01 00:00。
        assert_eq!(
            next("0 0 * * *", "2026-12-31T23:59:00Z"),
            at("2027-01-01T00:00:00Z")
        );
    }

    #[test]
    fn next_handles_leap_years() {
        // 2025 不是闰年：下一次 2 月 29 日是 2028。
        assert_eq!(
            next("0 0 29 2 *", "2025-01-01T00:00:00Z"),
            at("2028-02-29T00:00:00Z")
        );
        // 落在闰日当天也能继续往后算。
        assert_eq!(
            next("0 0 29 2 *", "2028-02-29T00:00:00Z"),
            at("2032-02-29T00:00:00Z")
        );
        // 2 月 31 日永远不存在。
        assert_eq!(
            CronSchedule::parse("0 0 31 2 *")
                .expect("语法合法")
                .next_after(at("2026-01-01T00:00:00Z")),
            None
        );
    }

    #[test]
    fn next_matches_weekdays_and_lists() {
        // 2026-11-27 是周五；下一个周一 09:00 是 11-30。
        let computed = next("0 9 * * 1", "2026-11-27T10:00:00Z");
        assert_eq!(computed, at("2026-11-30T09:00:00Z"));
        assert_eq!(computed.weekday(), chrono::Weekday::Mon);

        // 列表：每天 09:00 与 18:00。
        assert_eq!(
            next("0 9,18 * * *", "2026-11-27T10:00:00Z"),
            at("2026-11-27T18:00:00Z")
        );
        assert_eq!(
            next("0 9,18 * * *", "2026-11-27T19:00:00Z"),
            at("2026-11-28T09:00:00Z")
        );

        // 周 7 = 周日。
        assert_eq!(
            next("0 0 * * 7", "2026-11-27T10:00:00Z"),
            at("2026-11-29T00:00:00Z")
        );
    }

    #[test]
    fn weekday_range_matches_monday_through_friday() {
        // 2026-11-27 周五 10:00 已过 07:00，下一次工作日是 11-30 周一。
        let computed = next("0 7 * * 1-5", "2026-11-27T10:00:00Z");
        assert_eq!(computed, at("2026-11-30T07:00:00Z"));
        assert_eq!(computed.weekday(), chrono::Weekday::Mon);
        // 同一天还没到点，就落在周五。
        assert_eq!(
            next("0 7 * * 1-5", "2026-11-27T06:00:00Z"),
            at("2026-11-27T07:00:00Z")
        );
        // 周六跳过周末。
        assert_eq!(
            next("0 7 * * 1-5", "2026-11-28T08:00:00Z"),
            at("2026-11-30T07:00:00Z")
        );
        // 范围可以和逗号列表写在一起，小时范围同样展开。
        assert_eq!(
            next("0 9-10 * * 1", "2026-11-30T09:00:00Z"),
            at("2026-11-30T10:00:00Z")
        );
        assert_eq!(
            next("1-3 * * * *", "2026-11-27T10:03:00Z"),
            at("2026-11-27T11:01:00Z")
        );
    }

    #[test]
    fn last_day_follows_the_real_month_length() {
        // 2026-11 有 30 天。
        assert_eq!(
            next("0 9 L * *", "2026-11-27T10:00:00Z"),
            at("2026-11-30T09:00:00Z")
        );
        // 严格晚于这次，下一次是 12-31。
        assert_eq!(
            next("0 9 L * *", "2026-11-30T09:00:00Z"),
            at("2026-12-31T09:00:00Z")
        );
        // 2026 不是闰年：2 月最后一天是 28 日。
        assert_eq!(
            next("0 0 L 2 *", "2026-02-01T00:00:00Z"),
            at("2026-02-28T00:00:00Z")
        );
        // 2028 是闰年：2 月最后一天是 29 日。
        assert_eq!(
            next("0 0 L 2 *", "2028-02-01T00:00:00Z"),
            at("2028-02-29T00:00:00Z")
        );
        // 日与周都受限时仍是 Vixie「或」：月末或周一，先到者。
        // 2026-12-01 是周二，下一个周一 12-07 早于 12-31。
        assert_eq!(
            next("0 0 L * 1", "2026-12-01T00:00:00Z"),
            at("2026-12-07T00:00:00Z")
        );
    }

    #[test]
    fn dom_and_dow_both_restricted_use_vixie_or() {
        // 2026-11-27 周五：`1 日` 或 `周一`，先到的是 11-30 周一。
        assert_eq!(
            next("0 0 1 * 1", "2026-11-27T10:00:00Z"),
            at("2026-11-30T00:00:00Z")
        );
        // 到了 12 月，12-01 周二早于下一个周一 12-07。
        assert_eq!(
            next("0 0 1 * 1", "2026-11-30T00:00:00Z"),
            at("2026-12-01T00:00:00Z")
        );
        // 日字段为 `*` 时只看周。
        assert_eq!(
            next("0 0 * * 1", "2026-11-27T10:00:00Z"),
            at("2026-11-30T00:00:00Z")
        );
        // 周字段为 `*` 时只看日。
        assert_eq!(
            next("0 0 1 * *", "2026-11-27T10:00:00Z"),
            at("2026-12-01T00:00:00Z")
        );
    }

    #[test]
    fn boundary_values_work() {
        assert_eq!(
            next("59 23 31 12 *", "2026-11-27T00:00:00Z"),
            at("2026-12-31T23:59:00Z")
        );
    }

    // ------------------------------------------------------- IANA 时区 / 夏令时

    fn next_in(cron: &str, timezone: &str, now: &str) -> DateTime<Utc> {
        next_run_in_timezone(cron, timezone, at(now))
            .expect("时区应当合法")
            .expect("应当有下一次触发")
    }

    #[test]
    fn new_york_keeps_local_nine_across_spring_forward() {
        // 2026-03-08 02:00 EST → EDT。前一天当地 09:00 = 14:00Z，
        // 当天当地 09:00 = 13:00Z：UTC 时刻提前了一小时，当地钟点不变。
        assert_eq!(
            next_in("0 9 * * *", "America/New_York", "2026-03-07T14:00:00Z"),
            at("2026-03-08T13:00:00Z")
        );
    }

    #[test]
    fn new_york_keeps_local_nine_across_fall_back() {
        // 2026-11-01 02:00 EDT → EST。前一天当地 09:00 = 13:00Z，
        // 当天当地 09:00 = 14:00Z。
        assert_eq!(
            next_in("0 9 * * *", "America/New_York", "2026-10-31T13:00:00Z"),
            at("2026-11-01T14:00:00Z")
        );
    }

    #[test]
    fn nonexistent_local_time_is_skipped_not_invented() {
        // 2026-03-08 02:00→03:00，当地 02:30 不存在；顺延到 03-09 02:30 EDT
        // （= 06:30Z），不能返回一个不存在的墙上时间。
        assert_eq!(
            next_in("30 2 * * *", "America/New_York", "2026-03-08T06:59:00Z"),
            at("2026-03-09T06:30:00Z")
        );
    }

    #[test]
    fn invalid_timezone_is_rejected() {
        assert_eq!(
            parse_timezone("Mars/Olympus"),
            Err(CronError::UnknownTimezone("Mars/Olympus".to_owned()))
        );
        assert!(!timezone_is_valid("Not/AZone"));
        assert!(timezone_is_valid("UTC"));
        assert!(timezone_is_valid("Asia/Shanghai"));
    }

    #[test]
    fn local_date_uses_the_automation_clock() {
        // 2026-11-28T01:00Z 在纽约仍是 11-27。
        assert_eq!(
            local_date("America/New_York", at("2026-11-28T01:00:00Z")),
            "2026-11-27"
        );
        assert_eq!(
            local_date("Asia/Shanghai", at("2026-11-28T01:00:00Z")),
            "2026-11-28"
        );
    }
}
