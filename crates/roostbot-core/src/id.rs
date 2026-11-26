//! 标识符。全部是 UUIDv7：按时间排序，索引友好，且能直接从 id 读出发出时间。

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

macro_rules! id_type {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(
            Debug,
            Clone,
            Copy,
            Default,
            PartialEq,
            Eq,
            Hash,
            PartialOrd,
            Ord,
            Serialize,
            Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(Uuid);

        impl $name {
            /// 生成新的 id（UUIDv7）。
            #[must_use]
            pub fn now() -> Self {
                Self(Uuid::now_v7())
            }

            /// 从已有 UUID 构造，主要用于从数据库读取。
            #[must_use]
            pub const fn from_uuid(id: Uuid) -> Self {
                Self(id)
            }

            /// 取出底层 UUID。
            #[must_use]
            pub const fn as_uuid(&self) -> Uuid {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }

        impl FromStr for $name {
            type Err = uuid::Error;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Uuid::from_str(s).map(Self)
            }
        }
    };
}

id_type!(ThreadId, "一条对话线程。");
id_type!(RunId, "一次回合执行（run ledger 的主键）。");
id_type!(TurnId, "用户可见的一个回合（一次提问 + 一次回答）。");
id_type!(
    ItemId,
    "最小持久单元：服务端生成，跨 turn 唯一，前端按它 upsert。"
);
id_type!(UserId, "账号 id。");
id_type!(WorkspaceId, "工作区 id（文件与配额的边界）。");
id_type!(BotId, "一个 bot 身份：线程属于它（见批次 6b）。");
id_type!(
    ComputerId,
    "一台电脑（沙箱）id。工作区落在它上面（ADR 0014）。"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip() {
        let id = ThreadId::now();
        let parsed: ThreadId = id.to_string().parse().unwrap();
        assert_eq!(id, parsed);
    }

    #[test]
    fn ids_are_time_ordered() {
        // UUIDv7 的前 48 位是毫秒时间戳，连续生成应有序（同一毫秒内也成立）。
        let a = RunId::now();
        let b = RunId::now();
        assert!(a <= b);
    }
}
