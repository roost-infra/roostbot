//! 内容寻址的 blob 存储：**按 sha256 存字节，同一摘要只存一份**。
//!
//! 工作区备份（issue #20）只需要"按摘要放字节 / 按摘要取字节"，
//! 不需要"哪个工作区拥有哪些字节"——所有权在 `workspace_files` 清单里。
//! 因此这里是最小接口：`put` / `get` / `has` / `delete`。
//!
//! ## 为什么是一个 trait
//!
//! 生产是 [`LocalBlobStore`]（`<data_dir>/blobs/<前两位>/<sha256>`，与
//! `docs/design/workspaces-backup.md` 的磁盘布局一致）。接 S3 / 对象存储时
//! 只换实现，不动路由、清单或恢复逻辑：
//!
//! - `put` 必须**幂等**：同摘要重复写不报错，也不产生第二份字节；
//! - `get` 缺失返回 `Ok(None)`，不把"没有"当错误；
//! - 接口是 `async`，因为对象存储的写是网络 IO；本地实现只是薄薄一层
//!   `tokio::fs`。
//!
//! 摘要由调用方算（`roostbot_core::hash::sha256_hex`）；实现只校验形状
//! （64 位小写十六进制），不重复哈希内容——一次备份里同一份字节只该被
//! 哈希一次。

pub mod local;

pub use local::LocalBlobStore;

use async_trait::async_trait;

/// blob 存储错误。消息只进日志，不出网（路径可能含宿主绝对路径）。
#[derive(Debug, thiserror::Error)]
pub enum BlobError {
    #[error("摘要非法（要 64 位小写十六进制）: {0}")]
    InvalidDigest(String),
    #[error("blob 存储不可用: {0}")]
    Io(String),
}

/// 内容寻址 blob 存储。
///
/// 语义（所有实现都必须满足）：
/// 1. **幂等**：`put(digest, bytes)` 重复调用成功，且只保留一份字节；
/// 2. **原子**：`put` 返回后要么旧值/无值，要么完整的新值，读不到半份；
/// 3. `get` 只对"摘要不存在"返回 `Ok(None)`，IO 失败仍是 `Err`；
/// 4. 实现不解释摘要的内容（不重算、不比较），只当不透明键。
#[async_trait]
pub trait BlobStore: Send + Sync + std::fmt::Debug {
    /// 写入一份字节。已存在（同摘要）时**不重写**，直接成功。
    async fn put(&self, digest: &str, bytes: &[u8]) -> Result<(), BlobError>;

    /// 读取一份字节；摘要不存在返回 `Ok(None)`。
    async fn get(&self, digest: &str) -> Result<Option<Vec<u8>>, BlobError>;

    /// 摘要是否存在。`false` 是正常状态（例如清单行标了 `backed_up`
    /// 但 blob 被运维删掉），调用方据此把文件报成未备份。
    async fn has(&self, digest: &str) -> Result<bool, BlobError>;

    /// 删除一份字节；不存在视为成功（幂等）。
    async fn delete(&self, digest: &str) -> Result<(), BlobError>;
}

/// 校验摘要形状：64 位**小写**十六进制。
///
/// 只允许小写是为了让磁盘布局与比较是规范形式：`AB…` 与 `ab…` 若都能写，
/// 同一份内容会在两个路径各存一份，去重就失效了。
pub(crate) fn validate_digest(digest: &str) -> Result<(), BlobError> {
    if digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Ok(());
    }
    Err(BlobError::InvalidDigest(digest.to_owned()))
}
