use crate::config::AppConfig;
use super::deferred_task::DeferredTask;
use std::sync::atomic::{AtomicU64, Ordering};
use tauri::{Emitter, Manager};

/// 文本预览更新序列号，用于取消过期的延迟重试
pub(crate) static TEXT_PREVIEW_UPDATE_SEQ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static IMAGE_PREVIEW_TOKEN: AtomicU64 = AtomicU64::new(0);
static TEXT_PREVIEW_TOKEN: AtomicU64 = AtomicU64::new(0);
static IMAGE_PREVIEW_DESTROY_SEQ: std::sync::LazyLock<DeferredTask> = std::sync::LazyLock::new(DeferredTask::default);
static TEXT_PREVIEW_DESTROY_SEQ: std::sync::LazyLock<DeferredTask> = std::sync::LazyLock::new(DeferredTask::default);
const PREVIEW_DESTROY_DELAY: std::time::Duration = std::time::Duration::from_secs(15);

fn ensure_hover_preview_allowed(app: &tauri::AppHandle) -> Result<(), String> {
    // A newly built settings WebView starts hidden while waiting for readiness.
    // Its presence, not just visibility, must block late preview work too.
    if app.get_webview_window("settings").is_some() {
        return Err("设置窗口打开期间已取消悬停预览".into());
    }
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::{HWND, POINT};
        use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GetCursorPos, WindowFromPoint, GA_ROOT};
        let main = app.get_webview_window("main").ok_or("主窗口已关闭，取消悬停预览")?;
        let hwnd = HWND(main.hwnd().map_err(|e| e.to_string())?.0 as *mut _);
        let mut point = POINT::default();
        unsafe {
            GetCursorPos(&mut point).map_err(|e| e.to_string())?;
            if GetAncestor(WindowFromPoint(point), GA_ROOT) != hwnd {
                return Err("鼠标已离开主窗口或被其他窗口遮挡，取消悬停预览".into());
            }
        }
    }
    Ok(())
}

#[inline]
fn promote_preview_token(slot: &AtomicU64, token: u64) -> bool {
    slot.fetch_max(token, Ordering::AcqRel);
    slot.load(Ordering::Acquire) == token
}

#[inline]
fn is_preview_token_current(slot: &AtomicU64, token: u64) -> bool {
    slot.load(Ordering::Acquire) == token
}

#[inline]
fn invalidate_preview_token(slot: &AtomicU64, token: u64) {
    slot.fetch_max(token.saturating_add(1), Ordering::AcqRel);
}

#[inline]
fn cancel_preview_destroy(slot: &DeferredTask) {
    slot.cancel();
}

fn schedule_preview_destroy<R: tauri::Runtime>(app: tauri::AppHandle<R>, label: &'static str, slot: &'static DeferredTask) {
    slot.replace(move |seq| async move {
        tokio::time::sleep(PREVIEW_DESTROY_DELAY).await;
        if !slot.is_current(seq) { return; }
        let queue_guard = super::WINDOW_CREATION.clone().lock_owned().await;
        if crate::webview_runtime::ensure_runtime_current(&app).is_err() { return; }
        let _ = super::run_blocking("destroy_preview", move || {
            let _queue_guard = queue_guard;
            if !slot.is_current(seq) { return Ok(()); }
            if let Some(window) = app.get_webview_window(label)
                && !window.is_visible().unwrap_or(false) {
                let _ = window.close();
            }
            Ok(())
        }).await;
    });
}

pub(crate) fn hide_preview_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>, image: bool) {
    let (label, event, token, destroy) = if image {
        ("image-preview", "image-preview-clear", &IMAGE_PREVIEW_TOKEN, &IMAGE_PREVIEW_DESTROY_SEQ)
    } else {
        TEXT_PREVIEW_UPDATE_SEQ.fetch_add(1, Ordering::AcqRel);
        ("text-preview", "text-preview-clear", &TEXT_PREVIEW_TOKEN, &TEXT_PREVIEW_DESTROY_SEQ)
    };
    token.fetch_add(1, Ordering::AcqRel);
    if let Some(window) = app.get_webview_window(label) {
        let _ = window.hide();
        let _ = window.emit(event, ());
        schedule_preview_destroy(app.clone(), label, destroy);
    }
}

#[tauri::command]
pub fn get_app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn show_image_preview(
    app: tauri::AppHandle,
    image_path: String,
    img_width: f64,
    img_height: f64,
    offset_y: f64,
    win_x: f64,
    win_y: f64,
    win_width: f64,
    win_height: f64,
    align: Option<String>,
    token: Option<u64>,
) -> Result<(), String> {
    let _health = crate::window_requests::watch_operation(&app, "show_image_preview")?;
    let queue_guard = super::WINDOW_CREATION.clone().lock_owned().await;
    crate::webview_runtime::ensure_runtime_current(&app)?;
    super::run_blocking("show_image_preview", move || {
        let _queue_guard = queue_guard;
        ensure_hover_preview_allowed(&app)?;
        let token = token.unwrap_or(0);
        if token != 0 && !promote_preview_token(&IMAGE_PREVIEW_TOKEN, token) {
            return Ok(());
        }
        cancel_preview_destroy(&IMAGE_PREVIEW_DESTROY_SEQ);

        let mut newly_created = false;
        let window = if let Some(w) = app.get_webview_window("image-preview") {
            w
        } else {
            crate::webview_runtime::ensure_runtime_current(&app)?;
            let creation_guard =
                crate::webview_runtime::WindowCreationGuard::start(&app, "image-preview");
            let page_load_guard = creation_guard.clone();
            newly_created = true;
            let build_result = tauri::WebviewWindowBuilder::new(
                &app,
                "image-preview",
                tauri::WebviewUrl::App("/image-preview.html".into()),
            )
            .title("")
            .decorations(false)
            .transparent(true)
            .shadow(false)
            .resizable(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .focused(false)
            .visible(false)
            .on_page_load(move |window, payload| {
                page_load_guard.on_page_load(&window, &payload);
            })
            .build();
            match build_result {
                Ok(window) => window,
                Err(error) => {
                    creation_guard.cancel();
                    return Err(crate::webview_runtime::window_operation_error(
                        &app,
                        "image-preview",
                        "创建预览窗口失败",
                        error,
                    ));
                }
            }
        };

        if token != 0 && !is_preview_token_current(&IMAGE_PREVIEW_TOKEN, token) {
            return Ok(());
        }

        let _ = window.set_size(tauri::Size::Physical(tauri::PhysicalSize {
            width: win_width as u32,
            height: win_height as u32,
        }));
        let _ = window.set_position(tauri::Position::Physical(tauri::PhysicalPosition {
            x: win_x as i32,
            y: win_y as i32,
        }));

        if newly_created {
            std::thread::sleep(std::time::Duration::from_millis(200));
            if token != 0 && !is_preview_token_current(&IMAGE_PREVIEW_TOKEN, token) {
                return Ok(());
            }
        }

        let _ = window.set_always_on_top(true);
        // 透明区域点击穿透，避免截图工具捕获
        let _ = window.set_ignore_cursor_events(true);

        let _ = window.emit(
            "image-preview-update",
            serde_json::json!({
                "imagePath": image_path,
                "width": img_width,
                "height": img_height,
                "offsetY": offset_y,
                "align": align.as_deref().unwrap_or("left"),
            }),
        );

        if token != 0 && !is_preview_token_current(&IMAGE_PREVIEW_TOKEN, token) {
            return Ok(());
        }

        ensure_hover_preview_allowed(&app)?;
        let _ = window.show();
        if token != 0 && !is_preview_token_current(&IMAGE_PREVIEW_TOKEN, token) {
            let _ = window.hide();
            return Ok(());
        }
        crate::positioning::force_topmost(&window);
        tracing::debug!("image-preview shown at ({}, {}), size {}x{}, created={}", win_x, win_y, win_width, win_height, newly_created);
        Ok(())
    }).await
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn show_video_preview(
    app: tauri::AppHandle,
    video_path: String,
    width: f64,
    height: f64,
    offset_y: f64,
    win_x: f64,
    win_y: f64,
    win_width: f64,
    win_height: f64,
    align: Option<String>,
    duration: Option<f64>,
    token: Option<u64>,
) -> Result<(), String> {
    let _health = crate::window_requests::watch_operation(&app, "show_video_preview")?;
    let queue_guard = super::WINDOW_CREATION.clone().lock_owned().await;
    crate::webview_runtime::ensure_runtime_current(&app)?;
    super::run_blocking("show_video_preview", move || {
        let _queue_guard = queue_guard;
        ensure_hover_preview_allowed(&app)?;
        let token = token.unwrap_or(0);
        if token != 0 && !promote_preview_token(&IMAGE_PREVIEW_TOKEN, token) {
            return Ok(());
        }
        cancel_preview_destroy(&IMAGE_PREVIEW_DESTROY_SEQ);

        // 守卫：主窗必须可见，否则拒绝显示预览（防止孤儿预览窗口）
        if !app
            .get_webview_window("main")
            .and_then(|w| w.is_visible().ok())
            .unwrap_or(false)
        {
            crate::commands::hide_image_preview_window(&app);
            return Ok(());
        }

        let mut newly_created = false;
        let window = if let Some(w) = app.get_webview_window("image-preview") {
            w
        } else {
            crate::webview_runtime::ensure_runtime_current(&app)?;
            let creation_guard =
                crate::webview_runtime::WindowCreationGuard::start(&app, "image-preview");
            let page_load_guard = creation_guard.clone();
            newly_created = true;
            let build_result = tauri::WebviewWindowBuilder::new(
                &app,
                "image-preview",
                tauri::WebviewUrl::App("/image-preview.html".into()),
            )
            .title("")
            .decorations(false)
            .transparent(true)
            .shadow(false)
            .resizable(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .focused(false)
            .visible(false)
            .on_page_load(move |window, payload| {
                page_load_guard.on_page_load(&window, &payload);
            })
            .build();
            match build_result {
                Ok(window) => window,
                Err(error) => {
                    creation_guard.cancel();
                    return Err(crate::webview_runtime::window_operation_error(
                        &app,
                        "image-preview",
                        "创建视频预览窗口失败",
                        error,
                    ));
                }
            }
        };

        if token != 0 && !is_preview_token_current(&IMAGE_PREVIEW_TOKEN, token) {
            return Ok(());
        }

        let _ = window.set_size(tauri::Size::Physical(tauri::PhysicalSize {
            width: win_width as u32,
            height: win_height as u32,
        }));
        let _ = window.set_position(tauri::Position::Physical(tauri::PhysicalPosition {
            x: win_x as i32,
            y: win_y as i32,
        }));

        if newly_created {
            std::thread::sleep(std::time::Duration::from_millis(200));
            if token != 0 && !is_preview_token_current(&IMAGE_PREVIEW_TOKEN, token) {
                return Ok(());
            }
        }

        let _ = window.set_always_on_top(true);
        let _ = window.set_ignore_cursor_events(true);

        let _ = window.emit(
            "video-preview-update",
            serde_json::json!({
                "videoPath": video_path,
                "width": width,
                "height": height,
                "offsetY": offset_y,
                "align": align.as_deref().unwrap_or("left"),
                "duration": duration.unwrap_or(5.0),
            }),
        );

        if token != 0 && !is_preview_token_current(&IMAGE_PREVIEW_TOKEN, token) {
            return Ok(());
        }

        ensure_hover_preview_allowed(&app)?;
        let _ = window.show();
        if token != 0 && !is_preview_token_current(&IMAGE_PREVIEW_TOKEN, token) {
            let _ = window.hide();
            return Ok(());
        }
        crate::positioning::force_topmost(&window);
        tracing::debug!("video-preview shown at ({}, {}), size {}x{}, created={}", win_x, win_y, win_width, win_height, newly_created);
        Ok(())
    }).await
}

#[tauri::command]
pub async fn hide_image_preview(app: tauri::AppHandle, token: Option<u64>) {
    if let Some(t) = token
        && t != 0
    {
        if !is_preview_token_current(&IMAGE_PREVIEW_TOKEN, t) {
            return;
        }
        invalidate_preview_token(&IMAGE_PREVIEW_TOKEN, t);
    }
    hide_preview_window(&app, true);
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn show_text_preview(
    app: tauri::AppHandle,
    text: String,
    win_x: f64,
    win_y: f64,
    win_width: f64,
    win_height: f64,
    align: Option<String>,
    theme: Option<String>,
    sharp_corners: Option<bool>,
    window_effect: Option<String>,
    font_family: Option<String>,
    font_size: Option<f64>,
    token: Option<u64>,
) -> Result<(), String> {
    let _health = crate::window_requests::watch_operation(&app, "show_text_preview")?;
    let queue_guard = super::WINDOW_CREATION.clone().lock_owned().await;
    crate::webview_runtime::ensure_runtime_current(&app)?;
    super::run_blocking("show_text_preview", move || {
        let _queue_guard = queue_guard;
        ensure_hover_preview_allowed(&app)?;
        let token = token.unwrap_or(0);
        if token != 0 && !promote_preview_token(&TEXT_PREVIEW_TOKEN, token) {
            return Ok(());
        }
        cancel_preview_destroy(&TEXT_PREVIEW_DESTROY_SEQ);

        if token != 0 && !is_preview_token_current(&TEXT_PREVIEW_TOKEN, token) {
            return Ok(());
        }

        let seq = TEXT_PREVIEW_UPDATE_SEQ.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
        let mut newly_created = false;
        let window = if let Some(w) = app.get_webview_window("text-preview") {
            w
        } else {
            crate::webview_runtime::ensure_runtime_current(&app)?;
            let creation_guard =
                crate::webview_runtime::WindowCreationGuard::start(&app, "text-preview");
            let page_load_guard = creation_guard.clone();
            newly_created = true;
            let build_result = tauri::WebviewWindowBuilder::new(
                &app,
                "text-preview",
                tauri::WebviewUrl::App("/text-preview.html".into()),
            )
            .title("")
            .decorations(false)
            .transparent(true)
            .shadow(false)
            .resizable(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .focused(false)
            .visible(false)
            .on_page_load(move |window, payload| {
                page_load_guard.on_page_load(&window, &payload);
            })
            .build();
            let w = match build_result {
                Ok(window) => window,
                Err(error) => {
                    creation_guard.cancel();
                    return Err(crate::webview_runtime::window_operation_error(
                        &app,
                        "text-preview",
                        "创建文本预览窗口失败",
                        error,
                    ));
                }
            };

            // 应用窗口特效，与主窗口保持一致
            apply_preview_window_effect(&w, window_effect.as_deref());

            w
        };

        if token != 0 && !is_preview_token_current(&TEXT_PREVIEW_TOKEN, token) {
            return Ok(());
        }

        let _ = window.set_size(tauri::Size::Physical(tauri::PhysicalSize {
            width: win_width as u32,
            height: win_height as u32,
        }));
        let _ = window.set_position(tauri::Position::Physical(tauri::PhysicalPosition {
            x: win_x as i32,
            y: win_y as i32,
        }));

        let _ = window.set_always_on_top(true);
        // 点击穿透，滚动由主窗口 Ctrl+滚轮驱动
        let _ = window.set_ignore_cursor_events(true);

        let update_payload = serde_json::json!({
            "text": text,
            "align": align.as_deref().unwrap_or("left"),
            "theme": theme.as_deref().unwrap_or("light"),
            "sharpCorners": sharp_corners.unwrap_or(false),
            "fontFamily": font_family,
            "fontSize": font_size,
        });
        let _ = window.emit("text-preview-update", update_payload.clone());
        if token != 0 && !is_preview_token_current(&TEXT_PREVIEW_TOKEN, token) {
            return Ok(());
        }
        ensure_hover_preview_allowed(&app)?;
        let _ = window.show();
        if token != 0 && !is_preview_token_current(&TEXT_PREVIEW_TOKEN, token) {
            let _ = window.hide();
            return Ok(());
        }
        crate::positioning::force_topmost(&window);
        tracing::debug!("text-preview shown at ({}, {}), size {}x{}, created={}", win_x, win_y, win_width, win_height, newly_created);

        if newly_created {
            let window_clone = window.clone();
            tauri::async_runtime::spawn(async move {
                for delay_ms in [120_u64, 260, 420, 680] {
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    if TEXT_PREVIEW_UPDATE_SEQ.load(std::sync::atomic::Ordering::Acquire) != seq {
                        return;
                    }
                    let _ = window_clone.emit("text-preview-update", update_payload.clone());
                }
            });
        }

        Ok(())
    }).await
}

#[tauri::command]
pub async fn hide_text_preview(app: tauri::AppHandle, token: Option<u64>) {
    if let Some(t) = token
        && t != 0
    {
        if !is_preview_token_current(&TEXT_PREVIEW_TOKEN, t) {
            return;
        }
        invalidate_preview_token(&TEXT_PREVIEW_TOKEN, t);
    }
    TEXT_PREVIEW_UPDATE_SEQ.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    hide_preview_window(&app, false);
}

#[tauri::command]
pub async fn open_text_editor_window(app: tauri::AppHandle, id: i64) -> Result<(), String> {
    let request_app = app.clone();
    let request_label = format!("text-editor-{id}");
    let request_payload = String::new();
    crate::window_requests::run(&request_app, &request_label, request_payload, async move {
        let queue_guard = super::WINDOW_CREATION.clone().lock_owned().await;
        crate::webview_runtime::ensure_runtime_current(&app)?;
        super::run_blocking("open_text_editor_window", move || {
            let _queue_guard = queue_guard;
            let label = format!("text-editor-{}", id);

            if let Some(window) = app.get_webview_window(&label) {
                crate::webview_runtime::show_reused_window(&window)?;
                return Ok(());
            }

            crate::webview_runtime::ensure_runtime_current(&app)?;
            let creation_guard = crate::webview_runtime::WindowCreationGuard::start(&app, label.clone());
            let page_load_guard = creation_guard.clone();
            let build_result = tauri::WebviewWindowBuilder::new(
                &app,
                &label,
                tauri::WebviewUrl::App(format!("/editor?id={}", id).into()),
            )
            .title("编辑")
            .inner_size(600.0, 460.0)
            .min_inner_size(400.0, 300.0)
            .decorations(false)
            .transparent(true)
            .shadow(true)
            .visible(false)
            .resizable(true)
            .always_on_top(true)
            .center()
            .on_page_load(move |window, payload| {
                page_load_guard.on_page_load(&window, &payload);
            })
            .build();
            let window = match build_result {
                Ok(window) => window,
                Err(error) => {
                    creation_guard.cancel();
                    return Err(crate::webview_runtime::window_operation_error(
                        &app,
                        &label,
                        "创建编辑器窗口失败",
                        error,
                    ));
                }
            };

            let _ = window;
            Ok(())
        }).await
    }).await
}

#[tauri::command]
pub async fn open_settings_window(app: tauri::AppHandle) -> Result<(), String> {
    let request_app = app.clone();
    let request_label = "settings".to_string();
    let request_payload = String::new();
    crate::window_requests::run(&request_app, &request_label, request_payload, async move {
        let queue_guard = super::WINDOW_CREATION.clone().lock_owned().await;
        crate::webview_runtime::ensure_runtime_current(&app)?;
        super::run_blocking("open_settings_window", move || {
            let _queue_guard = queue_guard;
            crate::tray::open_settings_window(&app)
        }).await
    }).await
}

#[tauri::command]
pub fn is_log_to_file_enabled() -> bool {
    AppConfig::load().is_log_to_file()
}

/// 为预览窗口应用系统级窗口特效（Acrylic/Mica/Tabbed）
#[cfg(target_os = "windows")]
fn apply_preview_window_effect(window: &tauri::WebviewWindow, effect: Option<&str>) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongW, SetWindowLongW, SetWindowPos, GWL_EXSTYLE, WS_EX_LAYERED,
        SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    };

    let effect = match effect {
        Some(e) if e != "none" => e,
        _ => return,
    };

    let Ok(raw_hwnd) = window.hwnd() else { return };
    let hwnd = HWND(raw_hwnd.0 as *mut _);

    // 移除 WS_EX_LAYERED 支持合成特效
    unsafe {
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE);
        if (ex_style as u32) & WS_EX_LAYERED.0 != 0 {
            SetWindowLongW(hwnd, GWL_EXSTYLE, ((ex_style as u32) & !WS_EX_LAYERED.0) as i32);
            let _ = SetWindowPos(
                hwnd, None, 0, 0, 0, 0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }

    let result = match effect {
        "mica" => window_vibrancy::apply_mica(window, None),
        "acrylic" => window_vibrancy::apply_acrylic(window, Some((0, 0, 0, 0))),
        "tabbed" => window_vibrancy::apply_tabbed(window, None),
        _ => return,
    };

    if let Err(e) = result {
        tracing::debug!("Preview window effect '{}' failed: {}", effect, e);
    }
}

#[cfg(not(target_os = "windows"))]
fn apply_preview_window_effect(_window: &tauri::WebviewWindow, _effect: Option<&str>) {}

#[tauri::command]
pub fn set_log_to_file(enabled: bool) -> Result<(), String> {
    let mut config = AppConfig::load();
    config.log_to_file = Some(enabled);
    config.save()
}

#[tauri::command]
pub fn get_log_file_path() -> String {
    AppConfig::load().get_log_path().to_string_lossy().to_string()
}
