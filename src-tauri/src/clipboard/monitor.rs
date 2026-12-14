use super::{ClipboardContent, ClipboardHandler, handler::is_video_files};
use crate::database::Database;
#[cfg(not(windows))]
use clipboard_master::Master;
use clipboard_master::{CallbackResult, ClipboardHandler as CMHandler};
#[cfg(windows)]
#[path = "monitor_health.rs"]
mod monitor_health;
#[cfg(all(test, windows, feature = "native-smoke"))]
#[path = "monitor_smoke.rs"]
mod smoke;
#[cfg(windows)]
#[path = "windows_monitor.rs"]
mod windows_monitor;

fn clipboard_sequence() -> u32 {
    #[cfg(windows)]
    {
        unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() }
    }
    #[cfg(not(windows))]
    {
        0
    }
}
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use tauri::{AppHandle, Emitter};
use tracing::{debug, error, info, warn};

use super::capture_format;

/// 剪贴板监听服务
#[derive(Clone)]
pub struct ClipboardMonitor {
    running: Arc<AtomicBool>,
    #[cfg(not(windows))]
    baseline_sequence: Arc<AtomicU32>,
    /// 暂停计数器：> 0 时忽略剪贴板变化，防止并发复制操作竞态
    pause_count: Arc<AtomicU32>,
    /// 用户手动暂停（托盘菜单），独立于内部 pause_count
    user_paused: Arc<AtomicBool>,
    handler: Arc<Mutex<Option<ClipboardHandler>>>,
    thread_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
    #[cfg(windows)]
    watchdog_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
    #[cfg(windows)]
    health: Arc<monitor_health::Health>,
}

impl ClipboardMonitor {
    pub fn new() -> Self {
        Self {
            running: Arc::new(AtomicBool::new(false)),
            #[cfg(not(windows))]
            baseline_sequence: Arc::new(AtomicU32::new(clipboard_sequence())),
            pause_count: Arc::new(AtomicU32::new(0)),
            user_paused: Arc::new(AtomicBool::new(false)),
            handler: Arc::new(Mutex::new(None)),
            thread_handle: Arc::new(Mutex::new(None)),
            #[cfg(windows)]
            watchdog_handle: Arc::new(Mutex::new(None)),
            #[cfg(windows)]
            health: Arc::new(monitor_health::Health::new(clipboard_sequence())),
        }
    }

    /// 初始化监控器（数据库与图片路径）
    pub fn init(&self, db: &Database, images_path: std::path::PathBuf) {
        let handler = ClipboardHandler::new(db, images_path);
        *self.handler.lock() = Some(handler);
        info!("Clipboard monitor initialized");
    }

    /// Serialize lifecycle changes: never replace a worker still inside a provider.
    pub fn start(&self, app_handle: AppHandle) {
        let mut slot = self.thread_handle.lock();
        #[cfg(windows)]
        let mut watchdog = self.watchdog_handle.lock();
        if slot.as_ref().is_some_and(|thread| !thread.is_finished()) {
            warn!("Clipboard monitor is already running or still stopping");
            return;
        }
        #[cfg(windows)]
        if watchdog
            .as_ref()
            .is_some_and(|thread| !thread.is_finished())
        {
            warn!("Clipboard supervisor is already running or still stopping");
            return;
        }
        if let Some(old) = slot.take() {
            let _ = old.join();
        }
        self.running.store(true, Ordering::Release);
        match self.spawn_worker(app_handle.clone()) {
            Ok(thread) => *slot = Some(thread),
            Err(error) => {
                self.running.store(false, Ordering::Release);
                error!(%error, "Failed to spawn clipboard monitor worker");
                return;
            }
        }
        #[cfg(windows)]
        {
            if let Some(old) = watchdog.take() {
                let _ = old.join();
            }
            let monitor = self.clone();
            match std::thread::Builder::new()
                .name("clipboard-watchdog".into())
                .spawn(move || monitor.supervise(app_handle))
            {
                Ok(thread) => *watchdog = Some(thread),
                Err(error) => {
                    self.running.store(false, Ordering::Release);
                    error!(%error, "Failed to spawn clipboard watchdog; stopping unsupervised worker");
                }
            }
        }
    }

    fn spawn_worker(&self, app_handle: AppHandle) -> std::io::Result<JoinHandle<()>> {
        #[cfg(windows)]
        let health = self.health.clone();
        // Shared acknowledgement is published by the native loop immediately,
        // so a worker unwind cannot revert to the original startup sequence.
        #[cfg(windows)]
        let baseline = health.snapshot().acknowledged;
        let running = self.running.clone();
        #[cfg(not(windows))]
        let baseline_sequence = self.baseline_sequence.clone();
        let pause_count = self.pause_count.clone();
        let user_paused = self.user_paused.clone();
        let handler = self.handler.clone();
        std::thread::Builder::new()
            .name("clipboard-monitor".into())
            .spawn(move || {
                // On Windows `running` is supervisor intent, not worker liveness.
                // Preserve the previous unsupervised behavior on other platforms.
                #[cfg(not(windows))]
                struct Finished(Arc<AtomicBool>);
                #[cfg(not(windows))]
                impl Drop for Finished {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                #[cfg(not(windows))]
                let _finished = Finished(running.clone());
                info!("Clipboard monitor worker started (main window may remain hidden)");
                let mut clipboard_handler = MonitorHandler {
                    running: running.clone(),
                    pause_count: pause_count.clone(),
                    user_paused: user_paused.clone(),
                    handler,
                    app_handle,
                    retry_pending: false,
                };
                #[cfg(windows)]
                windows_monitor::run_supervised(
                    &running,
                    &health,
                    baseline,
                    clipboard_sequence,
                    || {
                        pause_count.load(Ordering::Acquire) > 0
                            || user_paused.load(Ordering::Acquire)
                    },
                    || {
                        let _ = clipboard_handler.on_clipboard_change();
                        !clipboard_handler.retry_pending
                    },
                );
                #[cfg(not(windows))]
                while running.load(Ordering::Acquire) {
                    match Master::new(clipboard_handler.clone()) {
                        Ok(mut master) => {
                            if let Err(error) = master.run() {
                                error!(%error, "Clipboard monitor failed; retrying");
                            }
                        }
                        Err(error) => {
                            error!(%error, "Clipboard monitor initialization failed; retrying")
                        }
                    }
                    if running.load(Ordering::Acquire) {
                        std::thread::sleep(std::time::Duration::from_millis(250));
                    }
                }
                #[cfg(not(windows))]
                baseline_sequence.store(clipboard_sequence(), Ordering::Release);
                info!("Clipboard monitor worker stopped");
            })
    }

    #[cfg(windows)]
    fn supervise(&self, app: AppHandle) {
        use monitor_health::{RestartBudget, RestartDecision, Status, Supervisor};
        use std::time::{Duration, Instant};
        let mut supervisor = Supervisor::new(self.health.snapshot());
        let mut restart_budget = RestartBudget::default();
        let mut previous_status = None;
        loop {
            std::thread::sleep(Duration::from_secs(1));
            // stop/start and all restart decisions share this lock. The watchdog
            // never acquires the handler/database/provider lock or invokes UI IPC.
            let mut slot = self.thread_handle.lock();
            let now = Instant::now();
            let finished = slot.as_ref().is_none_or(|thread| thread.is_finished());
            let telemetry = self.health.snapshot();
            restart_budget.observe_progress(now, !finished, telemetry.loops);
            let status = supervisor.observe(
                now,
                self.running.load(Ordering::Acquire),
                finished,
                self.is_paused(),
                clipboard_sequence(),
                telemetry,
            );
            if previous_status != Some(status) {
                debug!(?status,
                    user_paused = self.user_paused.load(Ordering::Acquire),
                    internal_pause_count = self.pause_count.load(Ordering::Acquire),
                    telemetry = ?self.health.snapshot(), "Clipboard monitor health");
                previous_status = Some(status);
            }
            match status {
                Status::Stopped => break,
                Status::Restart => {
                    match restart_budget.replacement(now) {
                        RestartDecision::Replace => {}
                        RestartDecision::Recover => {
                            error!(
                                "Clipboard worker exhausted 3 replacement attempts in 10 minutes; requesting application recovery and fusing local restarts"
                            );
                            drop(slot);
                            if self.running.load(Ordering::Acquire) {
                                crate::webview_runtime::request_recovery(
                                    &app,
                                    "clipboard worker exhausted 3 replacement attempts in 10 minutes",
                                );
                            }
                            continue;
                        }
                        RestartDecision::Fused => continue,
                    }
                    // is_finished above is mandatory; never cancel/detach a reader.
                    if let Some(old) = slot.take() {
                        let panicked = old.join().is_err();
                        warn!(panicked, "Clipboard worker terminated; restarting monitor");
                    }
                    match self.spawn_worker(app.clone()) {
                        Ok(thread) => {
                            *slot = Some(thread);
                            supervisor = Supervisor::new(self.health.snapshot());
                        }
                        Err(error) => {
                            error!(%error, "Clipboard worker restart failed; retrying next watchdog tick")
                        }
                    }
                }
                Status::Recover => {
                    error!(telemetry = ?self.health.snapshot(), "Clipboard worker blocked with sequence evidence for 60s; requesting application recovery (no duplicate reader)");
                    // Recovery may re-enter monitor.stop(); never hold the
                    // lifecycle lock across an application-level recovery call.
                    drop(slot);
                    if self.running.load(Ordering::Acquire) {
                        crate::webview_runtime::request_recovery(
                            &app,
                            "clipboard worker stalled with sequence evidence for at least 60 seconds",
                        );
                    }
                }
                _ => {}
            }
        }
    }

    /// Stop without an unbounded join on an external delayed-rendering provider.
    #[allow(dead_code)]
    pub fn stop(&self) {
        let mut slot = self.thread_handle.lock();
        self.running.store(false, Ordering::Release);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while slot.as_ref().is_some_and(|thread| !thread.is_finished())
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if slot.as_ref().is_some_and(|thread| thread.is_finished()) {
            if let Some(thread) = slot.take() {
                let _ = thread.join();
            }
        } else if slot.is_some() {
            // Retain the handle: start() must not create a duplicate reader.
            warn!("Clipboard provider still returning; worker will stop when the call finishes");
        }
    }

    /// 暂停监控（递增暂停计数，支持多个并发暂停）
    pub fn pause(&self) {
        let count = self.pause_count.fetch_add(1, Ordering::SeqCst);
        debug!("Clipboard monitor paused (count: {})", count + 1);
    }

    /// 恢复监控（递减暂停计数，归零时真正恢复）
    pub fn resume(&self) {
        // 原子递减，仅当 > 0 时执行，避免 u32 下溢
        match self
            .pause_count
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                if current > 0 { Some(current - 1) } else { None }
            }) {
            Ok(prev) => debug!("Clipboard monitor resume (count: {})", prev - 1),
            Err(_) => warn!("Resume called when not paused"),
        }
    }

    /// 是否已暂停（计数 > 0）
    pub fn is_paused(&self) -> bool {
        self.pause_count.load(Ordering::SeqCst) > 0 || self.user_paused.load(Ordering::SeqCst)
    }

    /// 是否运行中
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// 用户手动切换暂停状态，返回切换后的暂停状态
    pub fn toggle_user_pause(&self) -> bool {
        let was = self.user_paused.fetch_xor(true, Ordering::SeqCst);
        let now = !was;
        info!("Clipboard monitor user pause toggled: {}", now);
        now
    }
}

impl Default for ClipboardMonitor {
    fn default() -> Self {
        Self::new()
    }
}

/// clipboard-master 事件处理器
#[derive(Clone)]
struct MonitorHandler {
    running: Arc<AtomicBool>,
    pause_count: Arc<AtomicU32>,
    user_paused: Arc<AtomicBool>,
    handler: Arc<Mutex<Option<ClipboardHandler>>>,
    app_handle: AppHandle,
    retry_pending: bool,
}

impl MonitorHandler {
    fn process_change(
        &mut self,
        source: impl FnOnce() -> Option<super::source_app::SourceAppInfo>,
        read: impl FnOnce(bool) -> Option<ClipboardContent>,
    ) -> CallbackResult {
        self.retry_pending = false;
        // 检查是否应停止
        if !self.running.load(Ordering::SeqCst) {
            return CallbackResult::Stop;
        }

        // 检查是否已暂停（内部计数或用户手动）
        if self.pause_count.load(Ordering::SeqCst) > 0 || self.user_paused.load(Ordering::SeqCst) {
            debug!("Clipboard change ignored (paused)");
            return CallbackResult::Next;
        }

        // 先获取来源应用（在读取内容之前）
        let source = source();

        // 检查来源应用是否在排除列表中（使用缓存设置，避免数据库查询）
        if let Some(ref handler) = *self.handler.lock() {
            let settings = handler.get_filter_settings();
            if handler.is_source_app_excluded_cached(&source, &settings) {
                debug!(
                    "Clipboard change ignored (source app excluded: {:?})",
                    source.as_ref().map(|s| &s.app_name)
                );
                return CallbackResult::Next;
            }
        }

        // 读取剪贴板内容（带重试，应对剪贴板锁竞争）
        let prefer_screenshot = source.as_ref().is_some_and(|info| {
            capture_format::is_pixpin(&info.exe_path)
        });
        let content = match read(prefer_screenshot) {
            Some(c) => c,
            None => {
                self.retry_pending = true;
                return CallbackResult::Next;
            }
        };

        // 检查内容类型 + 处理内容（单次加锁，使用缓存设置）
        if let Some(ref handler) = *self.handler.lock() {
            let settings = handler.get_filter_settings();
            if !handler.is_content_type_allowed_cached(&content, &settings) {
                debug!("Clipboard change ignored (content type not allowed)");
                return CallbackResult::Next;
            }
            if handler.is_content_excluded_by_rules_cached(&content, &settings) {
                debug!("剪贴板变化已忽略（内容被过滤规则排除）");
                return CallbackResult::Next;
            }
            match handler.process(content, source) {
                Ok(Some(id)) => {
                    debug!("Processed clipboard item: {}", id);
                    // emit may wait for the GUI runtime. Clipboard recording must
                    // not stop inside WM_CLIPBOARDUPDATE while a webview is created.
                    let app = self.app_handle.clone();
                    if let Err(error) = self.app_handle.run_on_main_thread(move || {
                        let _ = app.emit("clipboard-updated", id);
                    }) {
                        warn!("Failed to dispatch clipboard update: {}", error);
                    }
                }
                Ok(None) => {
                    debug!("Clipboard content already exists");
                }
                Err(e) => {
                    error!("Failed to process clipboard: {}", e);
                    self.retry_pending = true;
                }
            }
        }

        CallbackResult::Next
    }
}

impl CMHandler for MonitorHandler {
    fn on_clipboard_change(&mut self) -> CallbackResult {
        self.process_change(
            super::source_app::get_clipboard_source_app,
            read_clipboard_content_with_retry,
        )
    }

    fn on_clipboard_error(&mut self, error: std::io::Error) -> CallbackResult {
        error!("Clipboard error: {}", error);
        CallbackResult::Next
    }
}

/// 带重试的剪贴板读取，应对剪贴板锁竞争（如截图工具延迟渲染）
fn read_clipboard_content_with_retry(prefer_screenshot: bool) -> Option<ClipboardContent> {
    const MAX_RETRIES: u32 = 3;
    const RETRY_DELAY_MS: u64 = 50;

    for attempt in 0..MAX_RETRIES {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(
                RETRY_DELAY_MS * attempt as u64,
            ));
            debug!("Clipboard read retry {}/{}", attempt + 1, MAX_RETRIES);
        }

        match read_clipboard_content(prefer_screenshot) {
            Some(content) => return Some(content),
            None if attempt + 1 < MAX_RETRIES => {
                debug!("Clipboard read returned nothing, will retry");
                continue;
            }
            None => {
                warn!("Clipboard read failed after {} attempts", MAX_RETRIES);
                return None;
            }
        }
    }
    None
}

/// 读取当前剪贴板内容（单次尝试）
fn read_clipboard_content(prefer_screenshot: bool) -> Option<ClipboardContent> {
    use clipboard_rs::ClipboardContext;

    let ctx = match ClipboardContext::new() {
        Ok(c) => c,
        Err(e) => {
            warn!(
                "Failed to create clipboard context: {} (clipboard may be locked by another app)",
                e
            );
            return None;
        }
    };

    capture_format::prefer_screenshot_then(
        prefer_screenshot,
        || read_clipboard_image(&ctx).map(ClipboardContent::Image),
        || read_regular_clipboard_content(&ctx, !prefer_screenshot),
    )
}

fn read_regular_clipboard_content(
    ctx: &clipboard_rs::ClipboardContext,
    try_image: bool,
) -> Option<ClipboardContent> {
    use clipboard_rs::Clipboard;

    // 普通文件复制仍优先保留文件列表。
    match ctx.get_files() {
        Ok(files) if !files.is_empty() => {
            debug!("Got {} files from clipboard", files.len());
            return if is_video_files(&files) {
                Some(ClipboardContent::Video(files))
            } else {
                Some(ClipboardContent::Files(files))
            };
        }
        Ok(_) => {} // 空文件列表，继续尝试其他格式
        Err(e) => debug!("Clipboard get_files failed: {}", e),
    }

    // 富文本应用也会提供文字的位图预览，不能仅因存在图片就丢弃正文。
    let mut html = ctx.get_html().ok().filter(|value| !value.is_empty());
    let rtf = ctx.get_rich_text().ok().filter(|value| !value.is_empty());
    let mut text = ctx.get_text().ok().filter(|value| !value.is_empty());
    let prefer_image = capture_format::prefer_image(html.as_deref(), rtf.is_some(), text.is_some());
    if !prefer_image {
        if let Some(html) = html.take() {
            return Some(ClipboardContent::Html { html, text: text.take() });
        }
        if let Some(rtf) = rtf {
            return Some(ClipboardContent::Rtf { rtf, text: text.take() });
        }
        if let Some(text) = text.take() {
            return Some(ClipboardContent::Text(text));
        }
    }

    // 浏览器单图 HTML 和纯图片优先读取像素；失败后仍保留原始 HTML。
    if try_image && let Some(image) = read_clipboard_image(ctx) {
        return Some(ClipboardContent::Image(image));
    }

    if let Some(html) = html {
        return Some(ClipboardContent::Html { html, text });
    }

    // 尝试获取纯文本
    match arboard::Clipboard::new() {
        Ok(mut clipboard) => match clipboard.get_text() {
            Ok(text) if !text.is_empty() => {
                return Some(ClipboardContent::Text(text));
            }
            Ok(_) => debug!("Clipboard text is empty"),
            Err(e) => debug!("Clipboard get_text failed: {}", e),
        },
        Err(e) => warn!("Failed to create arboard clipboard: {}", e),
    }

    debug!("No recognizable content in clipboard");
    None
}

fn read_clipboard_image(ctx: &clipboard_rs::ClipboardContext) -> Option<super::image_capture::CapturedImage> {
    use super::image_capture::CapturedImage;
    use clipboard_rs::Clipboard;

    match ctx.get_image() {
        Ok(image) => match CapturedImage::encode(&image) {
            Ok(image) => return Some(image),
            Err(error) => warn!(%error, "Could not encode clipboard image"),
        },
        Err(error) => debug!(%error, "Primary clipboard image reader did not return an image"),
    }
    #[cfg(windows)]
    {
        // clipboard-rs selects one advertised format; it doesn't try alternatives
        // after a malformed/unsupported PNG or DIBV5.
        super::image_capture::read_windows_dib()
    }
    #[cfg(not(windows))]
    None
}
