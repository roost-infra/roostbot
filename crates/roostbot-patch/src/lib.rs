//! 补丁格式（骨架）。
//!
//! 模型改文件时**写补丁比写全文省 token**，而且流式解析能边生成边应用。
//! 格式取自 Codex 的 `apply-patch`：
//!
//! ```text
//! *** Begin Patch
//! *** Update File: src/main.rs
//! @@ fn main() @@
//! -    println!("old");
//! +    println!("new");
//! *** Add File: src/new.rs
//! +fn added() {}
//! *** Delete File: old.txt
//! *** End Patch
//! ```
//!
//! 骨架范围：**只解析信封与操作头**，不做上下文匹配、不落盘。
//! 真正实现时要补：`seek_sequence`（上下文对不上时按相似度找位置）、
//! 流式解析（生成到一半就能开始应用）、以及"失败要整体回滚"。

use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchOp {
    AddFile { path: String },
    UpdateFile { path: String, hunks: usize },
    DeleteFile { path: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Patch {
    pub ops: Vec<PatchOp>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PatchError {
    #[error("缺少 *** Begin Patch")]
    MissingBegin,
    #[error("缺少 *** End Patch")]
    MissingEnd,
    #[error("无法识别的行: {0}")]
    UnknownLine(String),
    #[error("操作头缺少路径")]
    MissingPath,
    #[error("尚未实现: {0}")]
    Unsupported(String),
}

const BEGIN: &str = "*** Begin Patch";
const END: &str = "*** End Patch";

/// 解析信封与操作头，返回操作列表（不解析 hunk 内容）。
pub fn parse_patch(text: &str) -> Result<Patch, PatchError> {
    let mut lines = text.lines().map(str::trim_end).peekable();
    if lines.next() != Some(BEGIN) {
        return Err(PatchError::MissingBegin);
    }

    let mut patch = Patch::default();
    let mut saw_end = false;
    let mut current_hunks: Option<usize> = None;

    for line in lines {
        if line == END {
            saw_end = true;
            break;
        }
        if let Some(rest) = line.strip_prefix("*** Add File:") {
            patch.ops.push(PatchOp::AddFile {
                path: path_of(rest)?,
            });
            current_hunks = None;
        } else if let Some(rest) = line.strip_prefix("*** Update File:") {
            patch.ops.push(PatchOp::UpdateFile {
                path: path_of(rest)?,
                hunks: 0,
            });
            current_hunks = Some(patch.ops.len() - 1);
        } else if let Some(rest) = line.strip_prefix("*** Delete File:") {
            patch.ops.push(PatchOp::DeleteFile {
                path: path_of(rest)?,
            });
            current_hunks = None;
        } else if line.starts_with("@@") {
            if let (Some(index), Some(PatchOp::UpdateFile { hunks, .. })) =
                (current_hunks, patch.ops.get_mut(current_hunks.unwrap_or(0)))
            {
                *hunks += 1;
                let _ = index;
            }
        } else if line.starts_with('+')
            || line.starts_with('-')
            || line.starts_with(' ')
            || line.is_empty()
        {
            // hunk 正文，骨架忽略
        } else {
            return Err(PatchError::UnknownLine(line.to_owned()));
        }
    }

    if !saw_end {
        return Err(PatchError::MissingEnd);
    }
    Ok(patch)
}

fn path_of(rest: &str) -> Result<String, PatchError> {
    let path = rest.trim();
    if path.is_empty() {
        return Err(PatchError::MissingPath);
    }
    Ok(path.to_owned())
}

/// 应用补丁。骨架：明确返回未实现，避免"以为能用了"。
pub fn apply_patch(_patch: &Patch, _root: &str) -> Result<(), PatchError> {
    Err(PatchError::Unsupported(
        "apply_patch 尚未实现（需要 seek_sequence 与原子回滚）".to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_envelope_and_ops() {
        let text = "\
*** Begin Patch
*** Update File: src/main.rs
@@ fn main() @@
-    println!(\"old\");
+    println!(\"new\");
*** Add File: src/new.rs
+fn added() {}
*** Delete File: old.txt
*** End Patch";
        let patch = parse_patch(text).unwrap();
        assert_eq!(
            patch.ops,
            vec![
                PatchOp::UpdateFile {
                    path: "src/main.rs".to_owned(),
                    hunks: 1
                },
                PatchOp::AddFile {
                    path: "src/new.rs".to_owned()
                },
                PatchOp::DeleteFile {
                    path: "old.txt".to_owned()
                },
            ]
        );
    }

    #[test]
    fn rejects_missing_envelope() {
        assert_eq!(parse_patch("hello"), Err(PatchError::MissingBegin));
        assert_eq!(
            parse_patch("*** Begin Patch\n*** Add File: a\n"),
            Err(PatchError::MissingEnd)
        );
    }

    #[test]
    fn rejects_unknown_line() {
        let text = "*** Begin Patch\nwhatever\n*** End Patch";
        assert!(matches!(parse_patch(text), Err(PatchError::UnknownLine(_))));
    }

    #[test]
    fn apply_is_explicitly_unimplemented() {
        let patch = parse_patch("*** Begin Patch\n*** End Patch").unwrap();
        assert!(matches!(
            apply_patch(&patch, "/"),
            Err(PatchError::Unsupported(_))
        ));
    }
}
