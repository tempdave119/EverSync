//! 菜单栏常驻与任务健康摘要（FR-01 / FR-03 / FR-33）。
//!
//! - 菜单栏图标常驻；关闭主窗口只隐藏不退出（退出走菜单「退出 EverSync」）。
//! - 摘要一眼可见各任务健康状态：尚未同步 / 同步中 / 正常 / 错误（错误文案醒目）。
//! - 菜单在健康状态变化时重建（`record_health` → `refresh`）。
//!
//! 状态来源：app 内 `TaskHealth`（内存），由同步 / 恢复完成点写入；
//! 任务名读注册表（低频，菜单重建时一次）。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager};

use crate::commands;

const TRAY_ID: &str = "main";

/// 健康状态；无记录 = 创建后尚未同步过（不单独设变体，避免不可达分支）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthStatus {
    Running,
    Ok,
    /// 用户取消（FR-47）：本轮未提交，不算完成也不算失败。
    Cancelled,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthEntry {
    pub status: HealthStatus,
    pub last_at: u64,
    /// 错误摘要（成功时为空；菜单展示时截断）。
    pub message: String,
}

/// 任务健康状态表（内存态；重启后为「尚未同步」——健康是运行时信息，不落盘）。
#[derive(Default)]
pub struct TaskHealth(pub Mutex<HashMap<String, HealthEntry>>);

/// 记录一次健康状态变化并刷新菜单。
pub fn record_health(app: &AppHandle, task_id: &str, status: HealthStatus, message: &str) {
    {
        let health = app.state::<TaskHealth>();
        let mut map = health.0.lock().unwrap();
        map.insert(
            task_id.to_string(),
            HealthEntry {
                status,
                last_at: now_secs(),
                message: truncate_chars(message, 80),
            },
        );
    }
    refresh(app);
}

/// 任务删除：清掉健康状态并刷新菜单。
pub fn forget(app: &AppHandle, task_id: &str) {
    app.state::<TaskHealth>().0.lock().unwrap().remove(task_id);
    refresh(app);
}

/// 菜单摘要文案（纯函数，便于单测；FR-33 错误醒目）。
///
/// 状态语义（用户定义）：
/// - 同步中：正在处理本轮同步；
/// - 已完成：最近一轮同步成功（且本进程已解锁）；
/// - 待解锁：加密任务自动同步开启，但本进程还没有主密钥（重启后常见）——
///   自动同步不会跑，需要用户输入一次口令；
/// - 未启动：自动同步未开启（用户选择）；
/// - 暂停：由调用方优先判断；
/// - 错误：最近一轮失败（带原因）。
pub fn health_label(task_name: &str, needs_unlock: bool, entry: Option<&HealthEntry>) -> String {
    match entry.map(|e| e.status) {
        Some(HealthStatus::Running) => format!("{task_name} · 同步中…"),
        Some(HealthStatus::Cancelled) => format!("{task_name} · 已取消"),
        Some(HealthStatus::Error) => format!(
            "{task_name} · 错误：{}",
            truncate_chars(&entry.unwrap().message, 48)
        ),
        // 上次成功但本进程未解锁：自动同步不会跑，提示解锁比「已完成」更有行动指引
        Some(HealthStatus::Ok) if !needs_unlock => {
            format!("{task_name} · 已完成 · {}", fmt_short_time(entry.unwrap().last_at))
        }
        Some(HealthStatus::Ok) => format!("{task_name} · 待解锁"),
        None if needs_unlock => format!("{task_name} · 待解锁"),
        None => format!("{task_name} · 未启动"),
    }
}

/// 初始化菜单栏（setup 调用一次）；图标 44×44（icons/tray.png）。
pub fn install(app: &AppHandle) -> tauri::Result<()> {
    let menu = build_menu(app)?;
    let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/tray.png"))?;
    let tray = TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon)
        // 模板图标：macOS 按菜单栏明暗自动反色（单色剪影 + 透明背景，无白圈）
        .icon_as_template(true)
        .tooltip("EverSync")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => show_main_window(app),
            "quit" => app.exit(0),
            // 任务行点击同样回到主窗口（MVP 不做定位到具体任务）
            id if id.starts_with("task-") => show_main_window(app),
            _ => {}
        })
        .build(app)?;
    // TrayIcon drop 会移除图标：交给 app 托管保活
    app.manage(tray);
    Ok(())
}

/// 重建菜单（任务列表或健康状态变化后调用）。
pub fn refresh(app: &AppHandle) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    if let Ok(menu) = build_menu(app) {
        let _ = tray.set_menu(Some(menu));
    }
}

fn build_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let menu = Menu::new(app)?;
    let tasks = commands::load_registry_tasks(app).unwrap_or_default();
    let health = app.state::<TaskHealth>();
    let guard = health.0.lock().unwrap();

    if tasks.is_empty() {
        menu.append(&MenuItem::with_id(app, "no-tasks", "还没有任务", false, None::<&str>)?)?;
    } else {
        for task in &tasks {
            // 暂停优先于健康状态展示（FR-23：用户明确停止的任务不显示运行态）
            let label = if task.paused {
                format!("{} · 暂停", task.name)
            } else {
                let needs_unlock = task.encryption
                    && task.auto_sync
                    && app.state::<crate::commands::UnlockCache>().is_locked(&task.task_id);
                health_label(&task.name, needs_unlock, guard.get(&task.task_id))
            };
            menu.append(&MenuItem::with_id(
                app,
                format!("task-{}", task.task_id),
                label,
                true,
                None::<&str>,
            )?)?;
        }
    }
    drop(guard);

    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&MenuItem::with_id(app, "open", "打开主窗口", true, None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "quit", "退出 EverSync", true, None::<&str>)?)?;
    Ok(menu)
}

fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// `MM-DD HH:MM`（UTC）；菜单摘要只需相对新鲜感，不做本地时区换算。
fn fmt_short_time(epoch_secs: u64) -> String {
    let days = epoch_secs as i64 / 86_400;
    let sod = epoch_secs as i64 % 86_400;
    let (_, m, d) = civil_from_days(days);
    format!("{m:02}-{d:02} {:02}:{:02}", sod / 3600, (sod % 3600) / 60)
}

/// 与 logging 相同的时间换算（少量重复，避免为一个函数跨模块耦合）。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(status: HealthStatus, message: &str) -> HealthEntry {
        HealthEntry {
            status,
            // 基准点：1_700_000_000 = 2023-11-14T22:13:20Z（公认换算，顺带校验 civil_from_days）
            last_at: 1_700_000_000,
            message: message.to_string(),
        }
    }

    #[test]
    fn test_health_label_各状态_文案符合预期() {
        // 没有运行记录 → 未启动
        assert_eq!(health_label("工作备份", false, None), "工作备份 · 未启动");
        assert_eq!(
            health_label("工作备份", false, Some(&entry(HealthStatus::Running, ""))),
            "工作备份 · 同步中…"
        );
        assert_eq!(
            health_label("工作备份", false, Some(&entry(HealthStatus::Ok, ""))),
            "工作备份 · 已完成 · 11-14 22:13"
        );
        assert_eq!(
            health_label("工作备份", false, Some(&entry(HealthStatus::Cancelled, ""))),
            "工作备份 · 已取消"
        );
        // 加密任务本进程未解锁 → 待解锁（优先于「已完成」与「未启动」）
        assert_eq!(health_label("加密备份", true, None), "加密备份 · 待解锁");
        assert_eq!(
            health_label("加密备份", true, Some(&entry(HealthStatus::Ok, ""))),
            "加密备份 · 待解锁"
        );
        let err = health_label(
            "照片归档",
            false,
            Some(&entry(HealthStatus::Error, "同步失败：目的地不可写")),
        );
        assert_eq!(err, "照片归档 · 错误：同步失败：目的地不可写");
    }

    #[test]
    fn test_health_label_错误文案过长_截断并省略号() {
        let long = "x".repeat(100);
        let label = health_label("任务", false, Some(&entry(HealthStatus::Error, &long)));
        assert!(label.ends_with('…'), "{label}");
        assert!(label.chars().count() < 70, "{label}");
    }
}
