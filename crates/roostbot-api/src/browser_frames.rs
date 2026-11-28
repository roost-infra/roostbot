//! 浏览器帧的**抓取、缓存与合流**。
//!
//! 设计见 `docs/design/browser.md` §7.1。三件事：
//!
//! 1. [`FrameCache`]：每个工作区最近一帧（序 号、JPEG 字节、页面尺寸）。WS 帧流与
//!    REST `browser-screenshot` **共用同一份缓存**：同一时刻只有一个连接真的去
//!    抓帧（[`FrameSource::capture`] 的每工作区 `tokio::sync::Mutex`），其余连接
//!    复用刚抓到的帧——不会因为多开一个观看页就把 Chromium 的截图调用翻倍。
//! 2. [`FrameSource`]：`runtime.screenshot` + 缓存 + 最小间隔（≤2 fps 在调用侧，
//!    这里只回答"这帧还新不新"）。
//! 3. [`LatestFrame`]：一槽合流器。抓帧任务往里放，发送任务按自己的速度取；槽里
//!    已经有没发出去的帧时，新帧**覆盖**旧帧并记一次 `skipped`——这就是
//!    "latest-wins / 慢客户端丢旧帧"。
//!
//! 尺寸从图片头解析（PNG IHDR / JPEG SOF），不引入图像解码库：我们只拿它做
//! 前端指针坐标换算（`metadata.deviceWidth`），不需要像素。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use roostbot_core::WorkspaceId;
use tokio::sync::Notify;

use crate::browser::{BrowserCtx, BrowserError, BrowserRuntime};

/// 一帧缓存的最大年龄：比 2 fps 的间隔略长，两个观看端不会互相拖到 1 fps。
pub const FRAME_CACHE_TTL: Duration = Duration::from_millis(400);

/// 抓帧的最小间隔（≤2 fps 的上界在这里）。
pub const FRAME_MIN_INTERVAL: Duration = Duration::from_millis(500);

/// 一帧已抓取的画面。
#[derive(Debug, Clone)]
pub struct Frame {
    /// 每个工作区单调递增；`ack` 与前端 `seq` 对齐。
    pub seq: u64,
    /// 图片字节（JPEG 优先；MCP 回 PNG 也照收）。
    pub bytes: Arc<[u8]>,
    pub mime: &'static str,
    /// 页面（视口）宽高，CSS 像素。前端用它把指针位置换算回页面坐标。
    pub width: u32,
    pub height: u32,
    pub captured_at: Instant,
}

impl Frame {
    /// 缓存里的这一帧还新不新（`ttl` 内）。
    #[must_use]
    pub fn is_fresh(&self, now: Instant, ttl: Duration) -> bool {
        now.saturating_duration_since(self.captured_at) < ttl
    }

    /// 前端 `metadata.deviceWidth` / `deviceHeight`。
    #[must_use]
    pub fn metadata(&self) -> serde_json::Value {
        serde_json::json!({
            "deviceWidth": self.width,
            "deviceHeight": self.height,
            "displayWidth": self.width,
            "displayHeight": self.height,
        })
    }
}

/// 每个工作区的最近一帧 + 抓帧序号。
#[derive(Debug, Default)]
pub struct FrameCache {
    entries: Mutex<HashMap<WorkspaceId, CacheEntry>>,
}

#[derive(Debug, Default)]
struct CacheEntry {
    frame: Option<Frame>,
    next_seq: u64,
}

impl FrameCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 最近一帧（不论新旧）。
    #[must_use]
    pub fn latest(&self, workspace_id: WorkspaceId) -> Option<Frame> {
        self.entries
            .lock()
            .expect("帧缓存锁未被毒化")
            .get(&workspace_id)
            .and_then(|entry| entry.frame.clone())
    }

    /// `ttl` 内的最近一帧；过期 / 没有 → `None`。
    #[must_use]
    pub fn fresh(&self, workspace_id: WorkspaceId, now: Instant, ttl: Duration) -> Option<Frame> {
        self.latest(workspace_id)
            .filter(|frame| frame.is_fresh(now, ttl))
    }

    /// 存一帧，从字节里解析尺寸与图片类型。
    ///
    /// # Errors
    /// 字节不是可识别的 PNG / JPEG（没有尺寸就没有坐标换算，不能假装有）。
    pub fn store(
        &self,
        workspace_id: WorkspaceId,
        bytes: Vec<u8>,
        now: Instant,
    ) -> Result<Frame, FrameError> {
        let (width, height, mime) =
            image_size(&bytes).ok_or(FrameError::UnknownImage(bytes.len()))?;
        let mut entries = self.entries.lock().expect("帧缓存锁未被毒化");
        let entry = entries.entry(workspace_id).or_default();
        let seq = entry.next_seq;
        entry.next_seq = entry.next_seq.wrapping_add(1);
        let frame = Frame {
            seq,
            bytes: Arc::from(bytes),
            mime,
            width,
            height,
            captured_at: now,
        };
        entry.frame = Some(frame.clone());
        Ok(frame)
    }

    /// 清掉一个工作区的缓存（测试 / 浏览器关闭时）。
    pub fn clear(&self, workspace_id: WorkspaceId) {
        self.entries
            .lock()
            .expect("帧缓存锁未被毒化")
            .remove(&workspace_id);
    }
}

/// 抓帧失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    /// 截图字节既不是 PNG 也不是 JPEG。
    #[error("截图不是可识别的图片（{0} 字节）")]
    UnknownImage(usize),
}

/// 一个部署的抓帧入口：运行时 + 共享缓存 + 每工作区的抓帧锁。
#[derive(Debug)]
pub struct FrameSource {
    runtime: Arc<dyn BrowserRuntime>,
    cache: Arc<FrameCache>,
    locks: Mutex<HashMap<WorkspaceId, Arc<tokio::sync::Mutex<()>>>>,
}

impl FrameSource {
    #[must_use]
    pub fn new(runtime: Arc<dyn BrowserRuntime>, cache: Arc<FrameCache>) -> Self {
        Self {
            runtime,
            cache,
            locks: Mutex::new(HashMap::new()),
        }
    }

    /// 共享缓存（WS 与 REST 读同一份）。
    #[must_use]
    pub fn cache(&self) -> &Arc<FrameCache> {
        &self.cache
    }

    /// 抓（或复用）一帧。
    ///
    /// 每工作区一把异步锁：第一个调用者真的抓，同工作区的其余调用者排队后拿到
    /// 刚写进缓存的帧（`ttl` 内）。不同工作区互不阻塞。
    ///
    /// # Errors
    /// 运行时抓帧失败 / 图片格式不认识。
    pub async fn capture(&self, ctx: &BrowserCtx, ttl: Duration) -> Result<Frame, BrowserError> {
        let lock = self.workspace_lock(ctx.workspace_id);
        let _guard = lock.lock().await;
        if let Some(frame) = self.cache.fresh(ctx.workspace_id, Instant::now(), ttl) {
            return Ok(frame);
        }
        let bytes = self.runtime.screenshot(ctx).await?;
        self.cache
            .store(ctx.workspace_id, bytes, Instant::now())
            .map_err(|err| BrowserError::Failed(err.to_string()))
    }

    /// 最近一帧；没有就抓一次（REST 轮询兜底与 WS 首帧共用）。
    ///
    /// # Errors
    /// 同 [`Self::capture`]。
    pub async fn latest_or_capture(
        &self,
        ctx: &BrowserCtx,
        ttl: Duration,
    ) -> Result<Frame, BrowserError> {
        if let Some(frame) = self.cache.fresh(ctx.workspace_id, Instant::now(), ttl) {
            return Ok(frame);
        }
        self.capture(ctx, ttl).await
    }

    fn workspace_lock(&self, workspace_id: WorkspaceId) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().expect("抓帧锁表未被毒化");
        Arc::clone(
            locks
                .entry(workspace_id)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }
}

/// 一槽合流器：`publish` 永远不阻塞，`next` 拿到的是**最新**一帧。
///
/// 发送端慢（客户端慢 / TCP 背压）时槽里只留最新的一帧；被覆盖的帧记进
/// [`LatestFrame::skipped`]，指标与测试都看这个数。
#[derive(Debug, Default)]
pub struct LatestFrame {
    slot: Mutex<Option<Frame>>,
    notify: Notify,
    skipped: AtomicU64,
}

impl LatestFrame {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 放一帧；槽里已有没取走的帧时覆盖它并记一次 `skipped`。
    pub fn publish(&self, frame: Frame) {
        let replaced = {
            let mut slot = self.slot.lock().expect("合流槽锁未被毒化");
            slot.replace(frame).is_some()
        };
        if replaced {
            self.skipped.fetch_add(1, Ordering::SeqCst);
        }
        self.notify.notify_one();
    }

    /// 等下一帧；已有积压时立刻返回最新的一帧。
    pub async fn next(&self) -> Frame {
        loop {
            if let Some(frame) = self.take() {
                return frame;
            }
            self.notify.notified().await;
        }
    }

    /// 不等待地取走当前最新帧（测试 / 诊断）。
    #[must_use]
    pub fn take(&self) -> Option<Frame> {
        self.slot.lock().expect("合流槽锁未被毒化").take()
    }

    /// 被覆盖掉的帧数（latest-wins 的代价，按连接计）。
    #[must_use]
    pub fn skipped(&self) -> u64 {
        self.skipped.load(Ordering::SeqCst)
    }

    /// 槽里现在有没有积压。
    #[must_use]
    pub fn pending(&self) -> bool {
        self.slot.lock().expect("合流槽锁未被毒化").is_some()
    }
}

/// 从图片字节里读出 `(width, height, mime)`。
///
/// 只认 PNG 与 JPEG：它们是 Playwright 截图能产出的两种（我们请求 JPEG）。
#[must_use]
pub fn image_size(bytes: &[u8]) -> Option<(u32, u32, &'static str)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return png_size(bytes).map(|(width, height)| (width, height, "image/png"));
    }
    if bytes.starts_with(&[0xFF, 0xD8]) {
        return jpeg_size(bytes).map(|(width, height)| (width, height, "image/jpeg"));
    }
    None
}

fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    // 8 字节签名 + 4 长度 + 4 "IHDR" + width(4) + height(4)
    let header = bytes.get(16..24)?;
    let width = u32::from_be_bytes(header[0..4].try_into().ok()?);
    let height = u32::from_be_bytes(header[4..8].try_into().ok()?);
    (width > 0 && height > 0).then_some((width, height))
}

fn jpeg_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut index = 2;
    while index + 1 < bytes.len() {
        if bytes[index] != 0xFF {
            return None;
        }
        // 填充字节：连续的 0xFF 是合法的。
        let mut marker_index = index + 1;
        while bytes.get(marker_index) == Some(&0xFF) {
            marker_index += 1;
        }
        let marker = *bytes.get(marker_index)?;
        // `0xD8`(SOI) / `0xD9`(EOI) / `0x01`(TEM) 没有长度段。
        if marker == 0x01 || (0xD0..=0xD9).contains(&marker) {
            index = marker_index + 1;
            continue;
        }
        let length_index = marker_index + 1;
        let length = usize::from(u16::from_be_bytes(
            bytes.get(length_index..length_index + 2)?.try_into().ok()?,
        ));
        if length < 2 {
            return None;
        }
        // SOF0..SOF15（除 DHT/JPG/DAC 那三个不可能的号）。
        if (0xC0..=0xCF).contains(&marker) && marker != 0xC4 && marker != 0xC8 && marker != 0xCC {
            let height = usize::from(u16::from_be_bytes(
                bytes
                    .get(length_index + 3..length_index + 5)?
                    .try_into()
                    .ok()?,
            ));
            let width = usize::from(u16::from_be_bytes(
                bytes
                    .get(length_index + 5..length_index + 7)?
                    .try_into()
                    .ok()?,
            ));
            if width == 0 || height == 0 {
                return None;
            }
            return Some((u32::try_from(width).ok()?, u32::try_from(height).ok()?));
        }
        index = length_index.checked_add(length)?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一个 2x3 的 PNG 头（后面没有真实像素数据，尺寸解析不需要）。
    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 2, 0, 0, 0]);
        bytes
    }

    /// 一个最小的 JPEG 头：SOI + APP0(空段) + SOF0(宽高)，后面不含熵编码数据。
    fn jpeg_header(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xD8];
        // APP0，长度 4（长度字段含自身），内容 2 字节。
        bytes.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00]);
        // SOF0：长度 8 + 精度 1 + 高 2 + 宽 2 是 7 字节，长度字段=11。
        bytes.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 0x08]);
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]);
        bytes
    }

    /// PNG / JPEG 的宽高都读得出来；不认识的字节拒绝。
    #[test]
    fn image_sizes_are_read_from_the_headers() {
        assert_eq!(
            image_size(&png_header(960, 600)),
            Some((960, 600, "image/png"))
        );
        assert_eq!(
            image_size(&jpeg_header(1280, 800)),
            Some((1280, 800, "image/jpeg"))
        );
        assert_eq!(png_size(&png_header(0, 600)), None, "0 宽不是图");
        assert_eq!(image_size(b"not an image"), None);
        assert_eq!(image_size(b""), None);
    }

    /// 缓存按工作区隔离，序号递增；`fresh` 按 TTL 过期。
    #[test]
    fn the_cache_is_per_workspace_and_expires() {
        let cache = FrameCache::new();
        let alice = WorkspaceId::now();
        let bob = WorkspaceId::now();
        let now = Instant::now();
        let first = cache
            .store(alice, png_header(100, 50), now)
            .expect("存第一帧");
        assert_eq!((first.seq, first.width, first.height), (0, 100, 50));
        assert_eq!(first.mime, "image/png");
        let second = cache
            .store(alice, jpeg_header(200, 100), now)
            .expect("存第二帧");
        assert_eq!(second.seq, 1, "同一工作区序号递增");
        assert!(cache.latest(bob).is_none(), "别的工区看不到");

        assert!(
            cache
                .fresh(alice, now + Duration::from_millis(399), FRAME_CACHE_TTL)
                .is_some()
        );
        assert!(
            cache
                .fresh(alice, now + FRAME_CACHE_TTL, FRAME_CACHE_TTL)
                .is_none()
        );
        cache.clear(alice);
        assert!(cache.latest(alice).is_none());
    }

    /// 坏字节不写缓存，返回稳定错误。
    #[test]
    fn storing_an_unknown_image_is_refused() {
        let cache = FrameCache::new();
        let workspace = WorkspaceId::now();
        assert!(matches!(
            cache.store(workspace, b"garbage".to_vec(), Instant::now()),
            Err(FrameError::UnknownImage(7))
        ));
        assert!(cache.latest(workspace).is_none());
    }

    /// latest-wins：槽里积压时新帧覆盖旧帧，`skipped` 记账；`next` 拿最新。
    #[tokio::test]
    async fn a_slow_consumer_gets_the_latest_frame_and_the_old_ones_are_skipped() {
        let cache = FrameCache::new();
        let workspace = WorkspaceId::now();
        let latest = LatestFrame::new();
        let now = Instant::now();
        for size in [10_u32, 20, 30] {
            latest.publish(
                cache
                    .store(workspace, png_header(size, size), now)
                    .expect("存帧"),
            );
        }
        assert_eq!(latest.skipped(), 2, "两帧被覆盖");
        let frame = latest.next().await;
        assert_eq!(frame.width, 30, "拿到的是最新一帧");
        assert!(!latest.pending(), "取走后槽空");
        assert!(latest.take().is_none());

        // 槽空之后再放：不记 skipped，`next` 立刻返回。
        latest.publish(
            cache
                .store(workspace, png_header(40, 40), now)
                .expect("存帧"),
        );
        assert_eq!(latest.skipped(), 2);
        assert_eq!(latest.next().await.width, 40);
    }

    /// 抓帧：同一工作区并发只真的抓一次（共享缓存），不同工作区各自抓。
    #[tokio::test]
    async fn concurrent_captures_share_one_screenshot() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use async_trait::async_trait;

        use crate::browser::{BrowserView, ControlRole};

        #[derive(Debug, Default)]
        struct Counting {
            calls: AtomicUsize,
        }

        #[async_trait]
        impl BrowserRuntime for Counting {
            async fn view(&self, _ctx: &BrowserCtx) -> Result<BrowserView, BrowserError> {
                Ok(BrowserView::Idle)
            }
            async fn control(
                &self,
                _ctx: &BrowserCtx,
                _role: ControlRole,
            ) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn navigate(&self, _ctx: &BrowserCtx, _url: &str) -> Result<(), BrowserError> {
                Ok(())
            }
            async fn screenshot(&self, _ctx: &BrowserCtx) -> Result<Vec<u8>, BrowserError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                // 慢一点，让并发调用真的重叠。
                tokio::time::sleep(Duration::from_millis(20)).await;
                Ok(png_header(640, 480))
            }
            async fn send_input(
                &self,
                _ctx: &BrowserCtx,
                _calls: &[(&'static str, serde_json::Value)],
            ) -> Result<(), BrowserError> {
                Ok(())
            }
        }

        let runtime = Arc::new(Counting::default());
        let source = FrameSource::new(
            Arc::clone(&runtime) as Arc<dyn BrowserRuntime>,
            Arc::new(FrameCache::new()),
        );
        let ctx = BrowserCtx::new(WorkspaceId::now(), "user-alice", false);
        let (left, right) = tokio::join!(
            source.capture(&ctx, FRAME_CACHE_TTL),
            source.capture(&ctx, FRAME_CACHE_TTL)
        );
        assert_eq!(left.expect("抓帧").seq, right.expect("抓帧").seq);
        assert_eq!(runtime.calls.load(Ordering::SeqCst), 1, "只抓一次");
    }
}
