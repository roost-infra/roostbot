//! 分层配置与溯源（骨架）。
//!
//! 参考 Codex `config/src/config_layer_source.rs`：配置不是一个平面 map，
//! 而是**带来源的多层叠加**，合并后仍能回答"这个键最终由哪一层决定"。
//!
//! 我们比 Codex 少三层（没有 MDM / Enterprise / Legacy），保留四层：
//! `Defaults < System < Project < Session`，之后再加 `Workspace`（租户级）。

use std::collections::BTreeMap;

use serde_json::Value;

/// 一层的来源。序列化出去就是"这个值从哪来"。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigLayerSource {
    /// 内置默认值。
    Defaults,
    /// 主机/系统级配置文件。
    System { file: String },
    /// 项目目录下的配置文件。
    Project { dir: String },
    /// 进程启动参数。
    Session,
    /// 预留：工作区/租户级覆盖（多租户上线时启用）。
    Workspace { workspace_id: String },
}

impl ConfigLayerSource {
    /// 优先级：数值越大越优先。合并时高优先级覆盖低优先级。
    #[must_use]
    pub const fn precedence(&self) -> u8 {
        match self {
            Self::Defaults => 0,
            Self::System { .. } => 1,
            Self::Project { .. } => 2,
            Self::Workspace { .. } => 3,
            Self::Session => 4,
        }
    }

    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Defaults => "defaults".to_owned(),
            Self::System { file } => format!("system:{file}"),
            Self::Project { dir } => format!("project:{dir}"),
            Self::Workspace { workspace_id } => format!("workspace:{workspace_id}"),
            Self::Session => "session".to_owned(),
        }
    }
}

/// 一层配置。`values` 是扁平的键值（`"model.default"` 这种点分键）。
#[derive(Debug, Clone)]
pub struct ConfigLayer {
    pub source: ConfigLayerSource,
    pub values: BTreeMap<String, Value>,
}

impl ConfigLayer {
    #[must_use]
    pub fn new(source: ConfigLayerSource) -> Self {
        Self {
            source,
            values: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn with(mut self, key: impl Into<String>, value: Value) -> Self {
        self.values.insert(key.into(), value);
        self
    }
}

/// 合并结果：最终值 + 每个键的来源 + 被覆盖的历史。
#[derive(Debug, Clone, Default)]
pub struct ConfigSnapshot {
    pub values: BTreeMap<String, Value>,
    pub provenance: BTreeMap<String, ConfigLayerSource>,
    /// 键 → 按优先级从低到高的所有取值，供 `explain` 展示。
    pub history: BTreeMap<String, Vec<(ConfigLayerSource, Value)>>,
}

impl ConfigSnapshot {
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.values.get(key)
    }

    /// "这个键是谁定的、之前被谁覆盖过"。
    #[must_use]
    pub fn explain(&self, key: &str) -> Option<&[(ConfigLayerSource, Value)]> {
        self.history.get(key).map(Vec::as_slice)
    }
}

/// 多层配置栈。
#[derive(Debug, Default, Clone)]
pub struct ConfigLayerStack {
    layers: Vec<ConfigLayer>,
}

impl ConfigLayerStack {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 追加一层。顺序不重要——合并时按 `precedence()` 排序。
    pub fn push(&mut self, layer: ConfigLayer) {
        self.layers.push(layer);
        self.layers.sort_by_key(|layer| layer.source.precedence());
    }

    /// 合并成一份快照。
    #[must_use]
    pub fn merge(&self) -> ConfigSnapshot {
        let mut snapshot = ConfigSnapshot::default();
        for layer in &self.layers {
            for (key, value) in &layer.values {
                snapshot
                    .history
                    .entry(key.clone())
                    .or_default()
                    .push((layer.source.clone(), value.clone()));
                snapshot.values.insert(key.clone(), value.clone());
                snapshot
                    .provenance
                    .insert(key.clone(), layer.source.clone());
            }
        }
        snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn stack() -> ConfigLayerStack {
        let mut stack = ConfigLayerStack::new();
        stack.push(
            ConfigLayer::new(ConfigLayerSource::Defaults)
                .with("model.default", json!("deepseek-chat"))
                .with("sandbox.mode", json!("read_only")),
        );
        stack.push(
            ConfigLayer::new(ConfigLayerSource::Project {
                dir: "/repo".to_owned(),
            })
            .with("model.default", json!("claude-sonnet")),
        );
        stack
    }

    #[test]
    fn higher_precedence_wins() {
        let snapshot = stack().merge();
        assert_eq!(snapshot.get("model.default"), Some(&json!("claude-sonnet")));
        assert_eq!(snapshot.get("sandbox.mode"), Some(&json!("read_only")));
    }

    #[test]
    fn provenance_names_the_winner() {
        let snapshot = stack().merge();
        assert_eq!(
            snapshot.provenance.get("model.default"),
            Some(&ConfigLayerSource::Project {
                dir: "/repo".to_owned()
            })
        );
    }

    #[test]
    fn explain_shows_the_whole_chain() {
        let snapshot = stack().merge();
        let chain = snapshot.explain("model.default").expect("有历史");
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0].0, ConfigLayerSource::Defaults);
        assert_eq!(chain[1].0.precedence(), 2);
    }

    #[test]
    fn session_layer_beats_everything() {
        let mut stack = stack();
        stack.push(ConfigLayer::new(ConfigLayerSource::Session).with("model.default", json!("x")));
        assert_eq!(stack.merge().get("model.default"), Some(&json!("x")));
    }
}
