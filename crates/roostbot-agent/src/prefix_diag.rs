//! 前缀缓存的**内容无关**指纹（参考用户 relay-aggregator 的 `PrefixDiag`/`FoldSeam`）。
//!
//! provider 缓存的是**精确字节前缀**。所以"这一步还能不能命中上一步"等价于：
//! `system`、`tools`、以及"第一条临时消息之前的全部消息"是否逐字节相同。
//!
//! 本模块只产出 **hash / 计数 / 角色 / 大小 / 位置**，**绝不携带 prompt 正文**，
//! 因此可以安全地在生产日志里每步打一条。
//!
//! 两个用途：
//! 1. `PrefixDiag::of(&request)`：这一步的前缀形状；
//! 2. `PrefixDiag::compare(&a, &b)`：第一次分叉出现在第几条、角色是什么、两边多大。
//!
//! 以及 `FoldSeam`：压缩（fold）那一轮把指纹存下来，下一步拿来对比一次——
//! 折叠本身必然改写历史，但**折叠点之前的头不该动**，这个对比就是证据。

use std::fmt::Write as _;

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::message::{Message, Role, SUMMARY_PREFIX};
use crate::model::ModelRequest;
use crate::tool::ToolSpec;

/// 一条消息的"线上形状"（provider 真正发出去的字段）。
///
/// 与 `roostbot-providers` 的 `to_sdk_message` 必须同形：`id` / `created_at` 不上线，
/// 因为它们不进 prompt 字节。
#[must_use]
pub fn wire_message(message: &Message) -> Value {
    let tool_calls: Vec<Value> = message
        .tool_calls
        .iter()
        .map(|call| serde_json::json!({ "id": call.id, "name": call.name, "args": call.args }))
        .collect();
    // 用户消息的 content 可能是 content parts（带图片时）：与 provider 的
    // `Message::wire_content` 同源，前缀指纹才不会对图片消息说谎。
    let content = match message.role {
        Role::User => message.wire_content(),
        _ => serde_json::Value::String(message.content.clone()),
    };
    let mut wire = serde_json::json!({
        "role": match message.role {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        },
        "content": content,
        "reasoning": message.reasoning,
        "tool_calls": tool_calls,
        "tool_call_id": message.tool_call_id,
    });
    // provider 不透明内容只在真的会回传给上游时（Anthropic thinking 签名）
    // 才影响前缀字节；空数组不写，旧消息的指纹逐字节不变。
    if !message.opaque.is_empty() {
        wire["provider_opaque"] = serde_json::to_value(&message.opaque)
            .expect("ProviderOpaqueBlock 的 JSON 序列化不会失败");
    }
    wire
}

/// 一条消息的线上字节（紧凑 JSON，键序由 `json!` 的构造顺序固定）。
#[must_use]
pub fn wire_bytes(message: &Message) -> Vec<u8> {
    wire_message(message).to_string().into_bytes()
}

/// 平台/工具链**自己插入**的临时消息标记。
///
/// 这些字节不是对话内容，而是我们每轮/每步追加的提示：压缩摘要、技能清单、
/// 上下文更新说明。它们**必须追加在稳定内容之后**——插到前面就等于改写前缀。
///
/// 与 relay 的 `ephemeralMessageMarkers` 同思路：只认我们自己的开头字节，
/// 因此分类本身也是内容无关的。
#[must_use]
pub fn is_ephemeral(message: &Message) -> bool {
    if message.content.is_empty() {
        return false;
    }
    EPHEMERAL_MARKERS
        .iter()
        .any(|marker| message.content.contains(marker))
}

/// 我们自己的临时消息开头。新增平台提示时**加到这张表**，否则前缀诊断会把它当稳定内容。
pub const EPHEMERAL_MARKERS: &[&str] = &[
    SUMMARY_PREFIX,
    "可用技能（Skills）",
    "[System context update]",
    "上下文压缩",
    // 消息级技能：`<skill name="…">…</skill>`，由 API 追加在本轮历史尾部
    // （见 `roostbot_api::message_skills`）。它只在这一轮存在，不是对话内容。
    "<skill name=",
    // 排队的文件评论：`[File comments] …`，同样由 API 追加在本轮历史尾部
    // （见 `roostbot_api::message_comments`），只在这一轮存在。
    "[File comments]",
];

fn short_hash(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest
        .iter()
        .take(8)
        .fold(String::with_capacity(16), |mut out, byte| {
            // `write!` 到 String 不会失败；忽略返回值即可（clippy 也要求别用 push_str+format!）。
            let _ = write!(out, "{byte:02x}");
            out
        })
}

/// 一个请求体的前缀指纹。内容无关。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixDiag {
    /// 渲染后的 body 字节数（system + tools + 全部消息的线上字节）。
    pub bytes: usize,
    /// `system` 字段的 hash；缺省为 [`Self::EMPTY_HASH`]。
    pub system_hash: String,
    /// `tools` 的 hash；没有工具时也是 [`Self::EMPTY_HASH`]。
    pub tools_hash: String,
    /// 每条消息线上字节的短 hash。
    pub message_hashes: Vec<String>,
    /// 每条消息的角色（`system`/`user`/`assistant`/`tool`）。
    pub message_roles: Vec<&'static str>,
    /// 每条消息线上字节数。
    pub message_bytes: Vec<usize>,
    /// 第一条临时消息 / fold 锚点的下标；没有则是 `messages.len()`。
    pub first_ephemeral: usize,
    /// `first_ephemeral` 之前的消息条数（= 稳定消息数）。
    pub stable_messages: usize,
    /// `hash(system + tools + first_ephemeral 之前的全部消息)`。**这是缓存命中的判据。**
    pub stable_prefix_hash: String,
    /// `hash(system + tools + 全部消息)`。用来判断"两个 body 是否渲染了同一段对话"。
    pub full_hash: String,
}

impl PrefixDiag {
    /// 缺省字段的 hash 占位（与 relay 的 `EmptyHash` 同义）。
    pub const EMPTY_HASH: &'static str = "-";

    /// 算一个请求体的指纹。
    #[must_use]
    pub fn of(request: &ModelRequest) -> Self {
        let system_hash = request.system.as_deref().map_or_else(
            || Self::EMPTY_HASH.to_owned(),
            |system| short_hash(system.as_bytes()),
        );
        let tools_hash = if request.tools.is_empty() {
            Self::EMPTY_HASH.to_owned()
        } else {
            short_hash(tools_bytes(&request.tools).as_slice())
        };

        let mut message_hashes = Vec::with_capacity(request.messages.len());
        let mut message_roles = Vec::with_capacity(request.messages.len());
        let mut message_bytes = Vec::with_capacity(request.messages.len());
        let mut first_ephemeral = request.messages.len();
        let mut bytes =
            request.system.as_ref().map_or(0, String::len) + tools_bytes(&request.tools).len();

        for (index, message) in request.messages.iter().enumerate() {
            let wire = wire_bytes(message);
            bytes += wire.len();
            if first_ephemeral == request.messages.len() && is_ephemeral(message) {
                first_ephemeral = index;
            }
            message_hashes.push(short_hash(&wire));
            message_roles.push(role_name(message.role));
            message_bytes.push(wire.len());
        }

        let stable_messages = first_ephemeral;
        let mut stable = Sha256::new();
        stable.update(request.system.as_deref().unwrap_or("").as_bytes());
        stable.update([0u8]);
        stable.update(tools_bytes(&request.tools));
        stable.update([0u8]);
        for hash in &message_hashes[..stable_messages] {
            stable.update(hash.as_bytes());
            stable.update([0u8]);
        }

        let mut full = Sha256::new();
        full.update(request.system.as_deref().unwrap_or("").as_bytes());
        full.update([0u8]);
        full.update(tools_bytes(&request.tools));
        full.update([0u8]);
        for hash in &message_hashes {
            full.update(hash.as_bytes());
            full.update([0u8]);
        }

        Self {
            bytes,
            system_hash,
            tools_hash,
            message_hashes,
            message_roles,
            message_bytes,
            first_ephemeral,
            stable_messages,
            stable_prefix_hash: short_hash(&stable.finalize()),
            full_hash: short_hash(&full.finalize()),
        }
    }

    /// 两份指纹的第一次分叉。
    #[must_use]
    pub fn compare(&self, other: &Self) -> PrefixDiff {
        PrefixDiff::between(self, other)
    }

    /// 稳定前缀是否逐字节相同——**这就是"这一步能不能吃到上一步缓存"的答案**。
    #[must_use]
    pub fn stable_prefix_equal(&self, other: &Self) -> bool {
        self.stable_prefix_hash == other.stable_prefix_hash
    }

    /// 这一步是不是在上一步之后**只追加**（system/tools 不变，消息是前缀扩展）。
    ///
    /// 与 [`Self::stable_prefix_equal`] 的区别：后者问"稳定前缀是否相同"（relay 的
    /// 折叠接缝判据）；这里问"上一次的整个请求是不是这一次的前缀"——命中缓存的实际条件。
    #[must_use]
    pub fn extends(&self, previous: &Self) -> bool {
        self.system_hash == previous.system_hash
            && self.tools_hash == previous.tools_hash
            && previous.message_hashes.len() <= self.message_hashes.len()
            && previous
                .message_hashes
                .iter()
                .zip(&self.message_hashes)
                .all(|(earlier, later)| earlier == later)
    }

    /// 给日志用的一行摘要（内容无关）。
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "stable={} full={} stable_msgs={} total_msgs={} first_ephemeral={} bytes={}",
            self.stable_prefix_hash,
            self.full_hash,
            self.stable_messages,
            self.message_hashes.len(),
            self.first_ephemeral,
            self.bytes
        )
    }
}

/// 第一次分叉的报告。内容无关。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixDiff {
    /// `system` 字段是否不同。
    pub system_diff: bool,
    /// `tools` 是否不同。
    pub tools_diff: bool,
    /// 第一条字节不同的消息下标；`-1` 表示共享部分完全一致。
    pub first_diff_index: i64,
    /// 那条消息的角色（没有分叉时为空串）。
    pub first_diff_role: &'static str,
    /// 两边在那条消息上的字节数。
    pub first_diff_bytes: usize,
    pub second_diff_bytes: usize,
    /// 开头逐字节相同的消息条数。
    pub shared_messages: usize,
    /// `hash(system + tools + 共享消息)`。
    pub shared_hash: String,
    /// 稳定前缀是否相同。
    pub stable_prefix_equal: bool,
}

impl PrefixDiff {
    fn between(left: &PrefixDiag, right: &PrefixDiag) -> Self {
        let mut diff = Self {
            system_diff: left.system_hash != right.system_hash,
            tools_diff: left.tools_hash != right.tools_hash,
            first_diff_index: -1,
            first_diff_role: "",
            first_diff_bytes: 0,
            second_diff_bytes: 0,
            shared_messages: 0,
            shared_hash: String::new(),
            stable_prefix_equal: left.stable_prefix_hash == right.stable_prefix_hash,
        };

        let limit = left.message_hashes.len().min(right.message_hashes.len());
        for index in 0..limit {
            if left.message_hashes[index] != right.message_hashes[index] {
                diff.first_diff_index = i64::try_from(index).unwrap_or(i64::MAX);
                diff.first_diff_role = left.message_roles[index];
                diff.first_diff_bytes = left.message_bytes[index];
                diff.second_diff_bytes = right.message_bytes[index];
                break;
            }
            diff.shared_messages += 1;
        }
        if diff.first_diff_index < 0 && left.message_hashes.len() != right.message_hashes.len() {
            diff.first_diff_index = i64::try_from(limit).unwrap_or(i64::MAX);
            if limit < left.message_roles.len() {
                diff.first_diff_role = left.message_roles[limit];
                diff.first_diff_bytes = left.message_bytes[limit];
            } else if limit < right.message_roles.len() {
                diff.first_diff_role = right.message_roles[limit];
                diff.second_diff_bytes = right.message_bytes[limit];
            }
        }

        let mut shared = Sha256::new();
        shared.update(left.system_hash.as_bytes());
        shared.update([0u8]);
        shared.update(left.tools_hash.as_bytes());
        shared.update([0u8]);
        for hash in &left.message_hashes[..diff.shared_messages] {
            shared.update(hash.as_bytes());
            shared.update([0u8]);
        }
        diff.shared_hash = short_hash(&shared.finalize());
        diff
    }
}

/// 折叠（压缩）那一轮的指纹。存活到下一轮对比一次就清掉。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldSeam {
    pub diag: PrefixDiag,
    /// 记录它时的步骤号，便于日志归因。
    pub step: u32,
}

impl FoldSeam {
    #[must_use]
    pub fn new(diag: PrefixDiag, step: u32) -> Self {
        Self { diag, step }
    }

    /// 下一轮与折叠轮的分叉报告。调用方负责随后清掉它（一次折叠只比一次）。
    #[must_use]
    pub fn compare(&self, next: &PrefixDiag) -> PrefixDiff {
        self.diag.compare(next)
    }
}

fn tools_bytes(tools: &[ToolSpec]) -> Vec<u8> {
    if tools.is_empty() {
        return Vec::new();
    }
    let rendered: Vec<Value> = tools
        .iter()
        .map(|spec| {
            serde_json::json!({
                "name": spec.name,
                "description": spec.description,
                "parameters": spec.parameters,
            })
        })
        .collect();
    Value::Array(rendered).to_string().into_bytes()
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::message::summary_message;

    fn tool(name: &str) -> ToolSpec {
        ToolSpec {
            name: name.to_owned(),
            description: "d".to_owned(),
            parameters: json!({"type": "object"}),
        }
    }

    fn base() -> ModelRequest {
        ModelRequest {
            system: None,
            messages: vec![Message::user("第一句"), Message::user("第二句")],
            tools: vec![tool("run_command")],
            temperature: None,
            max_output_tokens: None,
        }
    }

    #[test]
    fn append_only_extends_the_previous_request() {
        let previous = PrefixDiag::of(&base());
        let mut next = base();
        next.messages.push(Message::user("第三句"));
        let current = PrefixDiag::of(&next);
        assert!(current.extends(&previous), "只追加时上一步应是这一步的前缀");

        let diff = previous.compare(&current);
        // relay 的 `compare` 语义：多出来的那条算"在该下标处开始不同"，
        // 这正是"缓存可以命中到第 2 条为止"的答案。
        assert_eq!(diff.first_diff_index, 2);
        assert_eq!(diff.shared_messages, 2);
    }

    #[test]
    fn appended_ephemeral_does_not_move_the_stable_prefix() {
        let mut next = base();
        next.messages.push(summary_message("更早的对话"));
        let diag = PrefixDiag::of(&next);
        assert_eq!(diag.first_ephemeral, 2, "摘要应被识别为临时消息");
        assert_eq!(diag.stable_messages, 2);
        let previous = PrefixDiag::of(&base());
        assert!(
            previous.stable_prefix_equal(&diag),
            "追加临时消息不得影响稳定前缀"
        );
    }

    #[test]
    fn ephemeral_inserted_at_the_head_moves_the_prefix() {
        // 这就是我们之前 `insert(0, system)` 的错误形状：临时消息跑到稳定内容前面。
        let mut bad = base();
        bad.messages
            .insert(0, Message::system("可用技能（Skills）\n- dcf"));
        let diag = PrefixDiag::of(&bad);
        assert_eq!(diag.first_ephemeral, 0);
        assert_eq!(diag.stable_messages, 0);
        assert!(!PrefixDiag::of(&base()).stable_prefix_equal(&diag));
    }

    #[test]
    fn summary_message_is_ephemeral() {
        assert!(
            is_ephemeral(&Message::user(
                "<skill name=\"chart-annotation\">\n# Chart\n</skill>"
            )),
            "消息级技能注入是临时消息，不能算进稳定前缀"
        );
        assert!(is_ephemeral(&summary_message("x")));
        assert!(is_ephemeral(&Message::system("可用技能（Skills）\n- a")));
        assert!(!is_ephemeral(&Message::user("普通问题")));
    }

    #[test]
    fn system_change_is_reported() {
        let mut next = base();
        next.system = Some("平台提示".to_owned());
        let diff = PrefixDiag::of(&base()).compare(&PrefixDiag::of(&next));
        assert!(diff.system_diff);
        assert!(!diff.stable_prefix_equal);
    }

    #[test]
    fn tools_change_is_reported() {
        let mut next = base();
        next.tools.push(tool("publish_artifact"));
        let diff = PrefixDiag::of(&base()).compare(&PrefixDiag::of(&next));
        assert!(diff.tools_diff);
        assert!(!diff.stable_prefix_equal);
    }

    #[test]
    fn rewritten_head_reports_the_first_message() {
        let mut next = base();
        next.messages[0] = Message::user("改写后的第一句");
        let diff = PrefixDiag::of(&base()).compare(&PrefixDiag::of(&next));
        assert_eq!(diff.first_diff_index, 0);
        assert_eq!(diff.first_diff_role, "user");
        assert_eq!(diff.shared_messages, 0);
    }

    #[test]
    fn fold_seam_compares_the_next_turn_once() {
        // 折叠轮：历史被替换成摘要 + 最近消息。
        let mut folded = base();
        folded.messages = vec![summary_message("更早的对话"), Message::user("最近的回合")];
        let seam = FoldSeam::new(PrefixDiag::of(&folded), 0);

        // 下一轮：同一前缀之后只追加。
        let mut next = folded.clone();
        next.messages.push(Message::assistant("回答", Vec::new()));
        next.messages.push(Message::user("再问一句"));
        let current = PrefixDiag::of(&next);
        let diff = seam.compare(&current);
        assert!(
            current.extends(&seam.diag),
            "折叠之后只追加：折叠轮应是下一轮的前缀"
        );
        assert_eq!(diff.shared_messages, folded.messages.len());
        assert_eq!(diff.first_diff_index, 2);
    }

    #[test]
    fn diag_carries_no_prompt_text() {
        let diag = PrefixDiag::of(&base());
        let rendered = format!("{diag:?}") + &diag.summary();
        assert!(!rendered.contains("第一句"), "诊断信息不得包含正文");
        assert!(!rendered.contains("run_command"));
    }

    #[test]
    fn bytes_cover_system_tools_and_messages() {
        let with_system = PrefixDiag::of(&ModelRequest {
            system: Some("sys".to_owned()),
            ..base()
        });
        assert!(with_system.bytes > PrefixDiag::of(&base()).bytes);
        assert_ne!(with_system.system_hash, PrefixDiag::EMPTY_HASH);
    }
}
