//! 时钟抽象。业务代码不直接调 `Utc::now()`，测试里才能控制时间。

use chrono::{DateTime, TimeZone, Utc};

pub trait Clock: Send + Sync + std::fmt::Debug {
    fn now(&self) -> DateTime<Utc>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// 测试用：固定时间，可推进。
#[derive(Debug, Clone)]
pub struct FixedClock {
    at: std::sync::Arc<std::sync::Mutex<DateTime<Utc>>>,
}

impl FixedClock {
    #[must_use]
    pub fn at(secs: i64) -> Self {
        let at = Utc.timestamp_opt(secs, 0).single().expect("合法时间戳");
        Self {
            at: std::sync::Arc::new(std::sync::Mutex::new(at)),
        }
    }

    pub fn advance_secs(&self, secs: i64) {
        let mut guard = self.at.lock().expect("时钟锁未被毒化");
        *guard += chrono::TimeDelta::seconds(secs);
    }
}

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        *self.at.lock().expect("时钟锁未被毒化")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_clock_advances() {
        let clock = FixedClock::at(1_700_000_000);
        let first = clock.now();
        clock.advance_secs(30);
        assert_eq!((clock.now() - first).num_seconds(), 30);
    }
}
