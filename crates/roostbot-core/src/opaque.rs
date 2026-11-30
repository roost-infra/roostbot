//! Provider 不透明内容：必须**原样回传**给 provider、但不属于用户可见正文的块。
//!
//! 目前唯一的来源是 Anthropic 扩展思考（extended thinking）：开了 `thinking`
//! 之后，assistant 响应里的 `thinking` block 带一个 `signature`；继续带工具结果
//! 发下一轮时，协议要求把上一轮的 thinking block（连同签名）按原样放回 assistant
//! 的 content。`signature` 是 provider 生成的不透明串，我们不能重算、不能改写，
//! 也不该把它拼进 `Message::content` 或前端可见的 reasoning 文本。
//!
//! 这个类型放在 `roostbot-core`：`roostbot-agent`（消息 / 模型响应）、
//! `roostbot-protocol`（item 持久化）和 `roostbot-store`（历史投影）都要用它，
//! 而 core 是它们共同依赖的基座。这里只有值类型，没有任何 I/O。

use serde::{Deserialize, Serialize};

/// 一个需要原样回传的 provider block。
///
/// `index` 是它在 provider 原始 assistant `content` 数组里的下标：回放时按原位置
/// 插回 text / tool_use 之间（Anthropic 要求 thinking 块保持原始顺序）。它不参与
/// 线上 provider 请求体，只用于我们自己的重建与 transcript 的可读性。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProviderOpaqueBlock {
    /// Anthropic 的 `{"type":"thinking","thinking":…,"signature":…}`。
    Thinking {
        #[serde(default)]
        index: u32,
        /// thinking 正文。它同时会以 reasoning 展示，但**不**进 `Message::content`。
        #[serde(default)]
        thinking: String,
        /// provider 生成的签名；没有签名的 thinking block 不能回放给上游。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// Anthropic 的 `{"type":"redacted_thinking","data":…}`：正文被加密 / 隐去，
    /// 但 `data` 同样必须原样带回。
    RedactedThinking {
        #[serde(default)]
        index: u32,
        #[serde(default)]
        data: String,
    },
}

impl ProviderOpaqueBlock {
    /// 原始 assistant content 数组里的下标。
    #[must_use]
    pub const fn index(&self) -> u32 {
        match self {
            Self::Thinking { index, .. } | Self::RedactedThinking { index, .. } => *index,
        }
    }

    /// 这块内容能不能真正回放（签名 / 密文非空）。
    ///
    /// 没有签名的 thinking 只保留在 `reasoning` 里——回放一个 unsigned 的
    /// thinking block 会被 Anthropic 拒绝，不如不带。
    #[must_use]
    pub fn is_replayable(&self) -> bool {
        match self {
            Self::Thinking { signature, .. } => {
                signature.as_ref().is_some_and(|value| !value.is_empty())
            }
            Self::RedactedThinking { data, .. } => !data.is_empty(),
        }
    }

    /// 这块内容里算进上下文预算的正文（redacted 没有可读正文）。
    #[must_use]
    pub fn text(&self) -> &str {
        match self {
            Self::Thinking { thinking, .. } => thinking,
            Self::RedactedThinking { .. } => "",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replayability_requires_the_provider_blob() {
        let signed = ProviderOpaqueBlock::Thinking {
            index: 0,
            thinking: "先看盘口".into(),
            signature: Some("sig".into()),
        };
        assert!(signed.is_replayable());
        assert_eq!(signed.text(), "先看盘口");

        let unsigned = ProviderOpaqueBlock::Thinking {
            index: 0,
            thinking: "先看盘口".into(),
            signature: None,
        };
        assert!(!unsigned.is_replayable(), "没有签名不能回放");

        let redacted = ProviderOpaqueBlock::RedactedThinking {
            index: 1,
            data: "ciphertext".into(),
        };
        assert!(redacted.is_replayable());
        assert_eq!(redacted.index(), 1);
        assert_eq!(redacted.text(), "");
    }

    /// 序列化形状就是 item / transcript 的线上形状；`index` 缺省为 0。
    #[test]
    fn serde_shape_is_stable_and_additive() {
        let json = serde_json::to_value(ProviderOpaqueBlock::Thinking {
            index: 2,
            thinking: "想想".into(),
            signature: Some("sig".into()),
        })
        .unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "type": "thinking",
                "index": 2,
                "thinking": "想想",
                "signature": "sig",
            })
        );
        let back: ProviderOpaqueBlock = serde_json::from_value(json).unwrap();
        assert_eq!(back.index(), 2);

        // 旧数据 / 未来 provider 没有 index 时也能读。
        let legacy: ProviderOpaqueBlock =
            serde_json::from_value(serde_json::json!({"type":"redacted_thinking","data":"x"}))
                .unwrap();
        assert_eq!(legacy.index(), 0);
    }
}
