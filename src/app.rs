//! BlueBat 的 Win32 托盘宿主、弹窗与绘制。
//!
//! 整个程序只有一个 UI 线程：
//!   - 一个隐藏的顶层窗口接收托盘回调、热键/右键菜单、5 秒定时器；
//!   - 一个按需显示的 WS_POPUP 窗口画设备列表；
//!   - 没有 WebView、没有运行时依赖、没有管理员权限要求。

use std::ffi::c_void;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::mem::size_of;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, BOOL, COLORREF, ERROR_ALREADY_EXISTS, HINSTANCE, HWND, LPARAM,
    LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi as gdi;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Shell as shell;
use windows::Win32::UI::WindowsAndMessaging as wm;

use crate::battery::{scan_snapshot, BatteryDevice, DeviceKind};
use crate::icon::{accent, render_tray_icon};
use crate::select::Tracker;

const TRAY_UID: u32 = 1;
const TIMER_ID: usize = 0xB1;
const POLL_MS: u32 = 5_000;

const WM_APP_TRAY: u32 = wm::WM_APP + 1;
const WM_APP_SHOW: u32 = wm::WM_APP + 2;
const WM_APP_QUIT: u32 = wm::WM_APP + 3;

const MENU_REFRESH: u32 = 1001;
const MENU_SETTINGS: u32 = 1002;
const MENU_EXIT: u32 = 1003;
const MENU_AUTO: u32 = 1004;
const NIN_KEYSELECT: u32 = 1025;

/// 极简列表唯一的“热区”：鼠标悬停在某一行上（只为轻微高亮）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hover {
    None,
    Row(usize),
}

#[derive(Clone)]
struct Layout {
    scale: f32,
    width: i32,
    height: i32,
    rows: Vec<RECT>,
}

struct App {
    tray_hwnd: HWND,
    popup_hwnd: HWND,
    taskbar_created_msg: u32,
    tracker: Tracker,
    devices: Vec<BatteryDevice>,
    auto_selected: Option<String>,
    manual_selected: Option<String>,
    last_error: Option<String>,
    last_updated: Option<Instant>,
    shown_at: Option<Instant>,
    tray_icon: Option<wm::HICON>,
    tray_key: Option<(Option<String>, Option<u8>, bool)>,
    tray_added: bool,
    popup_visible: bool,
    hover: Hover,
    layout: Option<Layout>,
    anchor: (i32, i32),
    anchor_point: (i32, i32),
    last_log_signature: Option<String>,
}

impl App {
    fn new() -> Self {
        let persisted = load_state();
        Self {
            tray_hwnd: HWND::default(),
            popup_hwnd: HWND::default(),
            taskbar_created_msg: 0,
            tracker: Tracker::new(persisted.last_connected),
            devices: Vec::new(),
            auto_selected: None,
            manual_selected: persisted.manual_selected,
            last_error: None,
            last_updated: None,
            shown_at: None,
            tray_icon: None,
            tray_key: None,
            tray_added: false,
            popup_visible: false,
            hover: Hover::None,
            layout: None,
            anchor: (0, 0),
            anchor_point: (0, 0),
            last_log_signature: None,
        }
    }

    fn effective_selected(&self) -> Option<&str> {
        self.manual_selected
            .as_deref()
            .or(self.auto_selected.as_deref())
    }

    fn selected_device(&self) -> Option<&BatteryDevice> {
        let addr = self.effective_selected()?;
        self.devices.iter().find(|d| d.address == addr)
    }

    fn tooltip(&self) -> String {
        if let Some(d) = self.selected_device() {
            if self.last_error.is_some() {
                return format!("BlueBat · {} · 电量 {}% · 读取失败", d.name, d.percent);
            }
            return format!("BlueBat · {} · 电量 {}%", d.name, d.percent);
        }
        if self.last_error.is_some() {
            "BlueBat · 读取失败".to_string()
        } else {
            "BlueBat · 暂无已连接的蓝牙设备".to_string()
        }
    }

    fn log_signature(&self) -> String {
        let devs = self
            .devices
            .iter()
            .map(|d| format!("{}={}%", d.name, d.percent))
            .collect::<Vec<_>>()
            .join(" | ");
        format!(
            "auto={:?}; manual={:?}; active={:?}; devices=[{}]; error={:?}",
            self.auto_selected,
            self.manual_selected,
            self.effective_selected(),
            devs,
            self.last_error
        )
    }

    /// 重新扫一遍并刷新托盘/弹窗。失败时保留上次成功的数据，并在界面标注“读取暂时失败”。
    fn refresh_now(&mut self) {
        let old_auto = self.auto_selected.clone();
        match scan_snapshot() {
            Ok(snap) => {
                self.last_error = None;
                self.last_updated = Some(Instant::now());
                self.devices = snap.devices;
                self.auto_selected = self.tracker.update(&self.devices);
                if self.auto_selected != old_auto {
                    save_state(
                        self.auto_selected.as_deref(),
                        self.manual_selected.as_deref(),
                    );
                    if let Some(d) = self
                        .devices
                        .iter()
                        .find(|d| Some(&d.address) == self.auto_selected.as_ref())
                    {
                        log_line(&format!("最近连接：{}（{}%）", d.name, d.percent));
                    } else {
                        log_line("最近连接：无在线可读设备");
                    }
                }
            }
            Err(e) => {
                if self.last_error.as_deref() != Some(e.as_str()) {
                    log_line(&format!("扫描失败：{e}"));
                }
                self.last_error = Some(e);
            }
        }

        self.sync_tray();

        if self.popup_visible {
            self.relayout_and_reposition();
            unsafe {
                let _ = gdi::InvalidateRect(self.popup_hwnd, None, false);
            }
        }

        let sig = self.log_signature();
        if self.last_log_signature.as_ref() != Some(&sig) {
            self.last_log_signature = Some(sig.clone());
            log_line(&format!("状态：{sig}"));
        }
    }

    fn relayout_and_reposition(&mut self) {
        if self.popup_hwnd.0.is_null() || self.devices.is_empty() && self.layout.is_none() {
            return;
        }
        let new_layout = self.build_layout();
        let (x, y) = (self.anchor.0, self.anchor.1);
        let (x, y) =
            self.clamp_position(x, y, new_layout.width, new_layout.height, self.anchor_point);
        self.anchor = (x, y);
        unsafe {
            let _ = wm::SetWindowPos(
                self.popup_hwnd,
                wm::HWND_TOPMOST,
                x,
                y,
                new_layout.width,
                new_layout.height,
                wm::SWP_NOACTIVATE | wm::SWP_SHOWWINDOW,
            );
            apply_round_region(
                self.popup_hwnd,
                new_layout.width,
                new_layout.height,
                new_layout.scale,
            );
        }
        self.layout = Some(new_layout);
    }

    fn build_layout(&self) -> Layout {
        let dpi = unsafe { GetDpiForWindow(self.popup_hwnd) }.max(96) as f32;
        let s = dpi / 96.0;
        let sc = |v: f32| (v * s).round() as i32;
        let width = sc(360.0);
        let row_h = sc(44.0);
        let pad_y = sc(8.0);
        let n = self.devices.len() as i32;
        let height = if n > 0 {
            n * row_h + pad_y * 2
        } else {
            sc(64.0)
        };

        let mut rows = Vec::with_capacity(n.max(0) as usize);
        for i in 0..n {
            let top = pad_y + i * row_h;
            rows.push(RECT {
                left: sc(8.0),
                right: width - sc(8.0),
                top,
                bottom: top + row_h,
            });
        }

        Layout {
            scale: s,
            width,
            height,
            rows,
        }
    }

    fn hit_test(&self, x: i32, y: i32) -> Hover {
        let Some(l) = &self.layout else {
            return Hover::None;
        };
        for (i, r) in l.rows.iter().enumerate() {
            if in_rect(r, x, y) {
                return Hover::Row(i);
            }
        }
        Hover::None
    }

    fn clamp_position(&self, x: i32, y: i32, w: i32, h: i32, probe: (i32, i32)) -> (i32, i32) {
        unsafe {
            let pt = POINT {
                x: probe.0,
                y: probe.1,
            };
            let mon = gdi::MonitorFromPoint(pt, gdi::MONITOR_DEFAULTTONEAREST);
            let mut mi = gdi::MONITORINFO {
                cbSize: size_of::<gdi::MONITORINFO>() as u32,
                ..Default::default()
            };
            if gdi::GetMonitorInfoW(mon, &mut mi).as_bool() {
                let work = mi.rcWork;
                let gap = (8.0 * self.dpi_scale()) as i32;
                let mut xx = x;
                let mut yy = y;
                if xx < work.left + gap {
                    xx = work.left + gap;
                }
                if xx + w > work.right - gap {
                    xx = work.right - gap - w;
                }
                if yy < work.top + gap {
                    yy = work.top + gap;
                }
                if yy + h > work.bottom - gap {
                    yy = work.bottom - gap - h;
                }
                return (xx, yy);
            }
            (x, y)
        }
    }

    fn dpi_scale(&self) -> f32 {
        if self.popup_hwnd.0.is_null() {
            1.0
        } else {
            unsafe { GetDpiForWindow(self.popup_hwnd) }.max(96) as f32 / 96.0
        }
    }

    fn show_popup(&mut self, anchor: Option<(i32, i32)>) {
        // 打开前刷新一次；有托盘回调提供的点击坐标就用它，否则用当前光标位置。
        self.refresh_now();
        let layout = self.build_layout();
        let s = layout.scale;
        unsafe {
            let (px, py) = match anchor {
                Some(p) => p,
                None => {
                    let mut pt = POINT::default();
                    let _ = wm::GetCursorPos(&mut pt);
                    (pt.x, pt.y)
                }
            };
            let x = px - layout.width + (24.0 * s) as i32;
            let y = py - layout.height - (12.0 * s) as i32;
            self.anchor_point = (px, py);
            let (x, y) = self.clamp_position(x, y, layout.width, layout.height, (px, py));
            self.anchor = (x, y);
            let _ = wm::SetWindowPos(
                self.popup_hwnd,
                wm::HWND_TOPMOST,
                x,
                y,
                layout.width,
                layout.height,
                wm::SWP_NOACTIVATE | wm::SWP_SHOWWINDOW,
            );
            apply_round_region(self.popup_hwnd, layout.width, layout.height, s);
            self.layout = Some(layout);
            self.hover = Hover::None;
            self.popup_visible = true;
            self.shown_at = Some(Instant::now());
            let _ = wm::ShowWindow(self.popup_hwnd, wm::SW_SHOW);
            let fg_ok = wm::SetForegroundWindow(self.popup_hwnd).as_bool();
            log_line(if fg_ok {
                "打开弹窗"
            } else {
                "打开弹窗（未取得前台焦点）"
            });
            let _ = gdi::InvalidateRect(self.popup_hwnd, None, false);
            let _ = gdi::UpdateWindow(self.popup_hwnd);
        }
    }

    fn hide_popup(&mut self) {
        if !self.popup_visible {
            return;
        }
        unsafe {
            let _ = wm::ShowWindow(self.popup_hwnd, wm::SW_HIDE);
        }
        self.popup_visible = false;
        self.hover = Hover::None;
    }

    fn on_popup_mouse_move(&mut self, x: i32, y: i32) {
        let h = self.hit_test(x, y);
        if h != self.hover {
            self.hover = h;
            unsafe {
                let _ = gdi::InvalidateRect(self.popup_hwnd, None, false);
            }
        }
    }

    /// 弹窗里单击一行：设为手动选择；再次单击已选手动项 = 取消选择、回到默认（最近连接）。
    fn toggle_manual_selection(&mut self, index: usize) {
        let Some(d) = self.devices.get(index).cloned() else {
            return;
        };
        if self.manual_selected.as_deref() == Some(d.address.as_str()) {
            self.manual_selected = None;
            log_line("取消手动选择，恢复跟随最后连接");
        } else {
            self.manual_selected = Some(d.address.clone());
            log_line(&format!("手动选择托盘显示：{}（{}%）", d.name, d.percent));
        }
        save_state(
            self.auto_selected.as_deref(),
            self.manual_selected.as_deref(),
        );
        self.sync_tray();
        if self.popup_visible {
            unsafe {
                let _ = gdi::InvalidateRect(self.popup_hwnd, None, false);
            }
        }
    }

    fn clear_manual_selection(&mut self) {
        if self.manual_selected.take().is_some() {
            log_line("取消手动选择，恢复跟随最后连接");
            save_state(self.auto_selected.as_deref(), None);
            self.sync_tray();
            if self.popup_visible {
                unsafe {
                    let _ = gdi::InvalidateRect(self.popup_hwnd, None, false);
                }
            }
        }
    }

    fn request_exit(&mut self) {
        unsafe { wm::PostQuitMessage(0) };
    }

    fn on_tray_event(&mut self, event: u32, x: i32, y: i32) {
        match event {
            // NOTIFYICON_VERSION_4: 事件在 LOWORD(lParam)；这些是 shell 定义的“左键选中”事件。
            shell::NIN_SELECT | NIN_KEYSELECT => self.show_popup(Some((x, y))),
            wm::WM_CONTEXTMENU => self.show_context_menu(),
            _ => {}
        }
    }

    fn show_context_menu(&mut self) {
        unsafe {
            let Ok(menu) = wm::CreatePopupMenu() else {
                return;
            };
            let auto_flags = if self.manual_selected.is_none() {
                wm::MF_STRING | wm::MF_CHECKED
            } else {
                wm::MF_STRING
            };
            let _ = wm::AppendMenuW(
                menu,
                auto_flags,
                MENU_AUTO as usize,
                w!("跟随最后连接（自动）"),
            );
            let _ = wm::AppendMenuW(menu, wm::MF_SEPARATOR, 0, PCWSTR::null());
            let _ = wm::AppendMenuW(menu, wm::MF_STRING, MENU_REFRESH as usize, w!("刷新电量"));
            let _ = wm::AppendMenuW(
                menu,
                wm::MF_STRING,
                MENU_SETTINGS as usize,
                w!("打开蓝牙设置"),
            );
            let _ = wm::AppendMenuW(menu, wm::MF_SEPARATOR, 0, PCWSTR::null());
            let _ = wm::AppendMenuW(menu, wm::MF_STRING, MENU_EXIT as usize, w!("退出 BlueBat"));
            let mut pt = POINT::default();
            let _ = wm::GetCursorPos(&mut pt);
            let _ = wm::SetForegroundWindow(self.tray_hwnd);
            let _ = wm::TrackPopupMenu(
                menu,
                wm::TPM_RIGHTBUTTON | wm::TPM_BOTTOMALIGN | wm::TPM_LEFTALIGN,
                pt.x,
                pt.y,
                0,
                self.tray_hwnd,
                None,
            );
            let _ = wm::PostMessageW(self.tray_hwnd, wm::WM_NULL, WPARAM(0), LPARAM(0));
            let _ = wm::DestroyMenu(menu);
        }
    }

    fn on_menu_command(&mut self, id: u32) {
        match id {
            MENU_REFRESH => self.refresh_now(),
            MENU_SETTINGS => open_bluetooth_settings(),
            MENU_EXIT => self.request_exit(),
            MENU_AUTO => self.clear_manual_selection(),
            _ => {}
        }
    }

    fn sync_tray(&mut self) {
        let selected_percent = self.selected_device().map(|d| d.percent);
        let key = (
            self.effective_selected().map(str::to_string),
            selected_percent,
            self.last_error.is_some(),
        );
        if self.tray_added && self.tray_key.as_ref() == Some(&key) {
            return;
        }

        let size = unsafe { wm::GetSystemMetrics(wm::SM_CXSMICON) }.max(16) as u32;
        let new_icon = match make_hicon(selected_percent, size) {
            Ok(i) => Some(i),
            Err(e) => {
                log_line(&format!("创建托盘图标失败：{e}"));
                None
            }
        };
        let Some(hicon) = new_icon.or(self.tray_icon) else {
            return;
        };
        let tip = self.tooltip();
        let nid = make_nid(self.tray_hwnd, hicon, &tip);

        let ok = unsafe {
            if !self.tray_added {
                let ok = shell::Shell_NotifyIconW(shell::NIM_ADD, &nid).as_bool();
                if ok {
                    let mut vn = nid;
                    vn.uFlags = shell::NOTIFY_ICON_DATA_FLAGS(0);
                    vn.Anonymous.uVersion = shell::NOTIFYICON_VERSION_4;
                    let _ = shell::Shell_NotifyIconW(shell::NIM_SETVERSION, &vn);
                    self.tray_added = true;
                }
                ok
            } else {
                shell::Shell_NotifyIconW(shell::NIM_MODIFY, &nid).as_bool()
            }
        };
        if !ok {
            log_line("Shell_NotifyIcon 更新失败（将等待 TaskbarCreated 重建）");
            return;
        }

        let old = self.tray_icon.replace(hicon);
        self.tray_key = Some(key);
        if let Some(oldh) = old {
            if oldh != hicon {
                unsafe {
                    let _ = wm::DestroyIcon(oldh);
                }
            }
        }
    }

    fn on_taskbar_created(&mut self) {
        self.tray_added = false;
        self.tray_key = None;
        self.sync_tray();
        log_line("Explorer 任务栏重建，托盘图标已重新添加");
    }

    fn cleanup(&mut self) {
        unsafe {
            let _ = wm::KillTimer(self.tray_hwnd, TIMER_ID);
            let nid = make_nid(self.tray_hwnd, self.tray_icon.unwrap_or_default(), "");
            if self.tray_added {
                let _ = shell::Shell_NotifyIconW(shell::NIM_DELETE, &nid);
            }
            if !self.popup_hwnd.0.is_null() {
                let _ = wm::DestroyWindow(self.popup_hwnd);
            }
            if !self.tray_hwnd.0.is_null() {
                let _ = wm::DestroyWindow(self.tray_hwnd);
            }
            if let Some(i) = self.tray_icon.take() {
                let _ = wm::DestroyIcon(i);
            }
        }
        log_line("BlueBat 退出");
    }
}

fn in_rect(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn color(t: (u8, u8, u8)) -> COLORREF {
    COLORREF(t.0 as u32 | ((t.1 as u32) << 8) | ((t.2 as u32) << 16))
}

fn blend(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let f = |x: u8, y: u8| {
        (x as f32 + (y as f32 - x as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    (f(a.0, b.0), f(a.1, b.1), f(a.2, b.2))
}

// ---- 调色板：Windows 风格中性深灰，极简列表 ------------------------------------------
const C_BG: (u8, u8, u8) = (32, 32, 32);
const C_TEXT: (u8, u8, u8) = (245, 245, 245);
const C_MUTED: (u8, u8, u8) = (160, 160, 160);
const C_SEP: (u8, u8, u8) = (62, 62, 62);
const C_ICON: (u8, u8, u8) = (150, 170, 190);
const C_BLUE: (u8, u8, u8) = (96, 165, 250);

// ---- GDI 绘制小工具 ----------------------------------------------------------------

struct Fonts {
    name: gdi::HFONT,
    percent: gdi::HFONT,
    empty: gdi::HFONT,
}

impl Fonts {
    unsafe fn new(s: f32) -> Self {
        let mk = |px: f32, weight: i32, face: PCWSTR| -> gdi::HFONT {
            let h = -(px * s).round() as i32;
            gdi::CreateFontW(h, 0, 0, 0, weight, 0, 0, 0, 1, 0, 0, 5, 0, face)
        };
        Self {
            name: mk(15.5, 500, w!("Microsoft YaHei UI")),
            percent: mk(16.5, 600, w!("Segoe UI")),
            empty: mk(14.0, 400, w!("Microsoft YaHei UI")),
        }
    }

    unsafe fn destroy(self) {
        for f in [self.name, self.percent, self.empty] {
            let _ = gdi::DeleteObject(f);
        }
    }
}

unsafe fn fill_rect(hdc: gdi::HDC, x: i32, y: i32, w: i32, h: i32, c: (u8, u8, u8)) {
    let brush = gdi::CreateSolidBrush(color(c));
    let rc = RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    };
    let _ = gdi::FillRect(hdc, &rc, brush);
    let _ = gdi::DeleteObject(brush);
}

#[allow(clippy::too_many_arguments)]
unsafe fn round_rect(
    hdc: gdi::HDC,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    fill: (u8, u8, u8),
    border: Option<(u8, u8, u8)>,
) {
    let brush = gdi::CreateSolidBrush(color(fill));
    let pen = gdi::CreatePen(gdi::PS_SOLID, 1, color(border.unwrap_or(fill)));
    let old_b = gdi::SelectObject(hdc, gdi::HGDIOBJ(brush.0));
    let old_p = gdi::SelectObject(hdc, gdi::HGDIOBJ(pen.0));
    let _ = gdi::RoundRect(hdc, x, y, x + w, y + h, radius * 2, radius * 2);
    gdi::SelectObject(hdc, old_b);
    gdi::SelectObject(hdc, old_p);
    let _ = gdi::DeleteObject(brush);
    let _ = gdi::DeleteObject(pen);
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_text(
    hdc: gdi::HDC,
    text: &str,
    font: gdi::HFONT,
    c: (u8, u8, u8),
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    format: gdi::DRAW_TEXT_FORMAT,
) {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    let mut rc = RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    };
    let old = gdi::SelectObject(hdc, gdi::HGDIOBJ(font.0));
    gdi::SetBkMode(hdc, gdi::TRANSPARENT);
    gdi::SetTextColor(hdc, color(c));
    let _ = gdi::DrawTextW(hdc, &mut wide, &mut rc, format | gdi::DT_NOPREFIX);
    gdi::SelectObject(hdc, old);
}

unsafe fn draw_selection_radio(hdc: gdi::HDC, cx: i32, cy: i32, s: f32, selected: bool) {
    let d = (16.0 * s).round() as i32;
    let thick = (2.0 * s).round().max(1.0) as i32;
    let ring = if selected { C_BLUE } else { (116, 116, 116) };
    round_rect(hdc, cx - d / 2, cy - d / 2, d, d, d / 2, ring, None);
    let inner = d - thick * 2;
    round_rect(
        hdc,
        cx - inner / 2,
        cy - inner / 2,
        inner,
        inner,
        inner / 2,
        C_BG,
        None,
    );
    if selected {
        let dot = (7.0 * s).round() as i32;
        round_rect(
            hdc,
            cx - dot / 2,
            cy - dot / 2,
            dot,
            dot,
            dot / 2,
            C_BLUE,
            None,
        );
    }
}

/// 弹窗里按设备类型画的小线稿图标（GDI 基本图元，20×20 逻辑像素内）。
unsafe fn draw_device_icon(hdc: gdi::HDC, kind: DeviceKind, cx: i32, cy: i32, s: f32) {
    let pen = |w: f32| {
        gdi::CreatePen(
            gdi::PS_SOLID,
            (w * s).round().max(1.0) as i32,
            color(C_ICON),
        )
    };
    let line = |pts: &[POINT], w: f32| {
        let p = pen(w);
        let old = gdi::SelectObject(hdc, gdi::HGDIOBJ(p.0));
        let _ = gdi::Polyline(hdc, pts);
        gdi::SelectObject(hdc, old);
        let _ = gdi::DeleteObject(p);
    };

    match kind {
        DeviceKind::Mouse => {
            let bw = (10.0 * s).round() as i32;
            let bh = (17.5 * s).round() as i32;
            round_rect(
                hdc,
                cx - bw / 2,
                cy - bh / 2,
                bw,
                bh,
                bw / 2,
                C_BG,
                Some(C_ICON),
            );
            let seam = cy - bh / 2 + (5.0 * s).round() as i32;
            line(
                &[
                    POINT {
                        x: cx,
                        y: cy - bh / 2 + 2,
                    },
                    POINT { x: cx, y: seam },
                ],
                1.3,
            );
            let ww = (2.2 * s).round() as i32;
            let wh = (4.2 * s).round() as i32;
            round_rect(
                hdc,
                cx - ww / 2,
                cy - bh / 2 + (2.2 * s).round() as i32,
                ww,
                wh,
                ww / 2,
                C_ICON,
                None,
            );
        }
        DeviceKind::Headset => {
            let mut pts: Vec<POINT> = Vec::new();
            for i in 0..=12 {
                let a = std::f32::consts::PI + std::f32::consts::PI * (i as f32) / 12.0;
                pts.push(POINT {
                    x: cx + (a.cos() * 7.3 * s).round() as i32,
                    y: cy + (a.sin() * 6.3 * s).round() as i32 + (2.0 * s).round() as i32,
                });
            }
            line(&pts, 1.7);
            let ew = (4.6 * s).round() as i32;
            let eh = (7.0 * s).round() as i32;
            let ey = cy - (1.0 * s).round() as i32;
            round_rect(
                hdc,
                cx - (7.4 * s).round() as i32 - ew / 2,
                ey - eh / 2,
                ew,
                eh,
                ew / 2,
                C_ICON,
                None,
            );
            round_rect(
                hdc,
                cx + (7.4 * s).round() as i32 - ew / 2,
                ey - eh / 2,
                ew,
                eh,
                ew / 2,
                C_ICON,
                None,
            );
        }
        DeviceKind::Keyboard => {
            let kw = (18.0 * s).round() as i32;
            let kh = (11.0 * s).round() as i32;
            round_rect(
                hdc,
                cx - kw / 2,
                cy - kh / 2,
                kw,
                kh,
                (2.5 * s).round() as i32,
                C_BG,
                Some(C_ICON),
            );
            let dot = (1.8 * s).round().max(1.0) as i32;
            for row in 0..2 {
                let y = cy - kh / 2 + (3.0 * s).round() as i32 + row * (3.0 * s).round() as i32;
                let n = if row == 0 { 4 } else { 3 };
                let sw = (4.2 * s).round() as i32;
                let gap = (1.2 * s).round() as i32;
                let total = n * sw + (n - 1) * gap;
                let x0 = cx - total / 2;
                for i in 0..n {
                    round_rect(hdc, x0 + i * (sw + gap), y, sw, dot, 1, C_ICON, None);
                }
            }
        }
        DeviceKind::Phone => {
            let pw = (9.0 * s).round() as i32;
            let ph = (17.0 * s).round() as i32;
            round_rect(
                hdc,
                cx - pw / 2,
                cy - ph / 2,
                pw,
                ph,
                (2.3 * s).round() as i32,
                C_BG,
                Some(C_ICON),
            );
            let dot = (2.0 * s).round().max(1.0) as i32;
            round_rect(
                hdc,
                cx - dot / 2,
                cy + ph / 2 - (3.5 * s).round() as i32,
                dot,
                dot,
                dot / 2,
                C_ICON,
                None,
            );
        }
        DeviceKind::Other => {
            let d = (15.0 * s).round() as i32;
            round_rect(hdc, cx - d / 2, cy - d / 2, d, d, d / 2, C_BG, Some(C_ICON));
            let dot = (4.0 * s).round() as i32;
            round_rect(
                hdc,
                cx - dot / 2,
                cy - dot / 2,
                dot,
                dot,
                dot / 2,
                C_ICON,
                None,
            );
        }
    }
}

unsafe fn paint_popup(app: &App) {
    let Some(l) = app.layout.clone() else { return };
    if l.width <= 0 || l.height <= 0 {
        return;
    }

    let hwnd = app.popup_hwnd;
    let mut ps = gdi::PAINTSTRUCT::default();
    let hdc = gdi::BeginPaint(hwnd, &mut ps);
    let mem = gdi::CreateCompatibleDC(hdc);
    let bmp = gdi::CreateCompatibleBitmap(hdc, l.width, l.height);
    let old_bmp = gdi::SelectObject(mem, gdi::HGDIOBJ(bmp.0));
    let s = l.scale;
    let sc = |v: f32| (v * s).round() as i32;

    fill_rect(mem, 0, 0, l.width, l.height, C_BG);
    let fonts = Fonts::new(s);

    if app.devices.is_empty() {
        let msg = if app.last_error.is_some() {
            "读取失败"
        } else {
            "暂无设备"
        };
        draw_text(
            mem,
            msg,
            fonts.empty,
            C_MUTED,
            0,
            0,
            l.width,
            l.height,
            gdi::DT_CENTER | gdi::DT_VCENTER | gdi::DT_SINGLELINE,
        );
    } else {
        let hover_bg = blend(C_BG, C_TEXT, 0.07);
        let total = app.devices.len();
        for (i, d) in app.devices.iter().enumerate() {
            let Some(r) = l.rows.get(i) else { continue };
            if app.hover == Hover::Row(i) {
                round_rect(
                    mem,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    sc(8.0),
                    hover_bg,
                    None,
                );
            }

            let text_h = r.bottom - r.top;
            let cy = r.top + text_h / 2;
            let icon_cx = r.left + sc(23.0);
            draw_device_icon(mem, d.kind, icon_cx, cy, s);

            let tx = r.left + sc(40.0);
            let radio_d = sc(16.0);
            let radio_cx = r.right - sc(12.0) - radio_d / 2;
            let pct_w = sc(60.0);
            let pct_right = radio_cx - radio_d / 2 - sc(8.0);
            let name_w = pct_right - pct_w - sc(4.0) - tx;

            draw_text(
                mem,
                &d.name,
                fonts.name,
                C_TEXT,
                tx,
                r.top,
                name_w,
                text_h,
                gdi::DT_LEFT | gdi::DT_VCENTER | gdi::DT_SINGLELINE | gdi::DT_END_ELLIPSIS,
            );

            let pct = format!("{}%", d.percent);
            draw_text(
                mem,
                &pct,
                fonts.percent,
                accent(Some(d.percent)),
                pct_right - pct_w,
                r.top,
                pct_w,
                text_h,
                gdi::DT_RIGHT | gdi::DT_VCENTER | gdi::DT_SINGLELINE,
            );

            let is_manual = app.manual_selected.as_deref() == Some(d.address.as_str());
            draw_selection_radio(mem, radio_cx, cy, s, is_manual);

            if i + 1 < total {
                fill_rect(
                    mem,
                    r.left + sc(12.0),
                    r.bottom - sc(1.0),
                    r.right - r.left - sc(24.0),
                    1,
                    C_SEP,
                );
            }
        }
    }

    // 提交双缓冲。
    let _ = gdi::BitBlt(hdc, 0, 0, l.width, l.height, mem, 0, 0, gdi::SRCCOPY);
    gdi::SelectObject(mem, old_bmp);
    let _ = gdi::DeleteObject(bmp);
    let _ = gdi::DeleteDC(mem);
    fonts.destroy();
    let _ = gdi::EndPaint(hwnd, &ps);
}

// ---- 托盘窗口 / 弹窗窗口 ------------------------------------------------------------

unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = wm::GetWindowLongPtrW(hwnd, wm::GWLP_USERDATA) as *mut App;
    if ptr.is_null() {
        return wm::DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let app = &mut *ptr;

    if msg == app.taskbar_created_msg && msg != 0 {
        app.on_taskbar_created();
        return LRESULT(0);
    }
    match msg {
        WM_APP_TRAY => {
            // NOTIFYICON_VERSION_4: wParam = MAKELPARAM(x, y)；lParam 的低字是事件、
            // 高字是 icon id。注意这与旧版本（wParam=uID，lParam=事件）相反。
            let event = (lparam.0 as u32) & 0xffff;
            let x = (wparam.0 as u32 & 0xffff) as u16 as i16 as i32;
            let y = (((wparam.0 as u32) >> 16) & 0xffff) as u16 as i16 as i32;
            app.on_tray_event(event, x, y);
            LRESULT(0)
        }
        WM_APP_SHOW => {
            app.show_popup(None);
            LRESULT(0)
        }
        WM_APP_QUIT => {
            app.request_exit();
            LRESULT(0)
        }
        wm::WM_TIMER => {
            if wparam.0 == TIMER_ID {
                app.refresh_now();
            }
            LRESULT(0)
        }
        wm::WM_COMMAND => {
            app.on_menu_command((wparam.0 as u32) & 0xffff);
            LRESULT(0)
        }
        wm::WM_CLOSE => {
            app.request_exit();
            LRESULT(0)
        }
        wm::WM_DESTROY => {
            wm::PostQuitMessage(0);
            LRESULT(0)
        }
        wm::WM_ENDSESSION => {
            if wparam.0 != 0 {
                wm::PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => wm::DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn popup_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = wm::GetWindowLongPtrW(hwnd, wm::GWLP_USERDATA) as *mut App;
    if ptr.is_null() {
        return wm::DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let app = &mut *ptr;

    match msg {
        wm::WM_PAINT => {
            paint_popup(app);
            LRESULT(0)
        }
        wm::WM_ERASEBKGND => LRESULT(1),
        wm::WM_MOUSEMOVE => {
            let x = (lparam.0 as i32) & 0xffff;
            let y = ((lparam.0 as i32) >> 16) & 0xffff;
            app.on_popup_mouse_move(x, y);
            LRESULT(0)
        }
        wm::WM_LBUTTONUP => {
            let x = (lparam.0 as i32) & 0xffff;
            let y = ((lparam.0 as i32) >> 16) & 0xffff;
            if let Hover::Row(i) = app.hit_test(x, y) {
                app.toggle_manual_selection(i);
            }
            LRESULT(0)
        }
        wm::WM_ACTIVATE => {
            let active = (wparam.0 as u32) & 0xffff;
            if active == wm::WA_INACTIVE {
                // 点击托盘后 Shell 收回焦点可能比 SetForegroundWindow 晚一步；
                // 极短时间内（<250ms）的失焦是显示瞬间的噪声，不要立刻把弹窗吞掉。
                let fresh = app
                    .shown_at
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(250));
                if !fresh {
                    log_line("弹窗失焦，隐藏");
                    app.hide_popup();
                }
            }
            LRESULT(0)
        }
        wm::WM_KEYDOWN => {
            // VK_ESCAPE = 0x1B; VK_F5 = 0x74
            if wparam.0 == 0x1B {
                app.hide_popup();
            } else if wparam.0 == 0x74 {
                app.refresh_now();
            }
            LRESULT(0)
        }
        wm::WM_RBUTTONUP => {
            app.hide_popup();
            LRESULT(0)
        }
        wm::WM_DESTROY => LRESULT(0),
        _ => wm::DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn register_window_class(
    class_name: PCWSTR,
    wndproc: wm::WNDPROC,
    hinstance: HINSTANCE,
) -> Result<(), String> {
    unsafe {
        let wc = wm::WNDCLASSEXW {
            cbSize: size_of::<wm::WNDCLASSEXW>() as u32,
            style: wm::CS_HREDRAW | wm::CS_VREDRAW,
            lpfnWndProc: wndproc,
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: wm::HICON::default(),
            hCursor: wm::LoadCursorW(None, wm::IDC_ARROW).unwrap_or_default(),
            hbrBackground: gdi::HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: class_name,
            hIconSm: wm::HICON::default(),
        };
        let atom = wm::RegisterClassExW(&wc);
        if atom == 0 {
            return Err(format!(
                "RegisterClassExW({:?}) 失败: {}",
                class_name,
                GetLastError().0
            ));
        }
        Ok(())
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn write_fixed(dest: &mut [u16], s: &str) {
    dest.fill(0);
    for (i, c) in s.encode_utf16().take(dest.len() - 1).enumerate() {
        dest[i] = c;
    }
}

fn make_nid(hwnd: HWND, icon: wm::HICON, tip: &str) -> shell::NOTIFYICONDATAW {
    let mut nid = shell::NOTIFYICONDATAW {
        cbSize: size_of::<shell::NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_UID,
        uFlags: shell::NIF_MESSAGE | shell::NIF_ICON | shell::NIF_TIP | shell::NIF_SHOWTIP,
        uCallbackMessage: WM_APP_TRAY,
        hIcon: icon,
        ..Default::default()
    };
    write_fixed(&mut nid.szTip, tip);
    nid
}

fn apply_round_region(hwnd: HWND, width: i32, height: i32, s: f32) {
    unsafe {
        let r = ((14.0 * s).round() as i32).max(1);
        let hrgn = gdi::CreateRoundRectRgn(0, 0, width + 1, height + 1, r * 2, r * 2);
        if !hrgn.0.is_null() {
            let _ = gdi::SetWindowRgn(hwnd, hrgn, true);
        }
        // Win11 的 DWM 圆角 + 阴影；旧系统失败也无妨（区域裁切已生效）。
        let pref = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &pref as *const _ as *const c_void,
            size_of_val(&pref) as u32,
        );
    }
}

fn make_hicon(percent: Option<u8>, size: u32) -> Result<wm::HICON, String> {
    let pix = render_tray_icon(percent, size);
    let png = pix.encode_png().map_err(|e| format!("PNG 编码失败: {e}"))?;
    unsafe {
        wm::CreateIconFromResourceEx(
            &png,
            BOOL(1),
            0x00030000,
            size as i32,
            size as i32,
            wm::LR_DEFAULTCOLOR,
        )
        .map_err(|e| format!("CreateIconFromResourceEx 失败: {e}"))
    }
}

fn open_bluetooth_settings() {
    unsafe {
        let _ = shell::ShellExecuteW(
            HWND::default(),
            w!("open"),
            w!("ms-settings:bluetooth"),
            PCWSTR::null(),
            PCWSTR::null(),
            wm::SW_SHOWNORMAL,
        );
    }
}

// ---- 状态文件 / 日志 / 入口 ---------------------------------------------------------

fn data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("BlueBat")
}

fn state_path() -> PathBuf {
    data_dir().join("state.txt")
}

fn log_path() -> PathBuf {
    data_dir().join("bluebat.log")
}

pub fn log_line(msg: &str) {
    let _ = fs::create_dir_all(data_dir());
    let unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path())
    {
        let _ = writeln!(f, "[{unix}] {msg}");
    }
}

struct PersistedState {
    last_connected: Option<String>,
    manual_selected: Option<String>,
}

fn normalize_state_address(v: &str) -> Option<String> {
    let v = v.trim().to_ascii_uppercase();
    (v.len() == 12 && v.chars().all(|c| c.is_ascii_hexdigit())).then_some(v)
}

fn load_state() -> PersistedState {
    let mut state = PersistedState {
        last_connected: None,
        manual_selected: None,
    };
    let Ok(s) = fs::read_to_string(state_path()) else {
        return state;
    };
    for line in s.lines() {
        if let Some(v) = line.strip_prefix("last_connected=") {
            state.last_connected = normalize_state_address(v);
        } else if let Some(v) = line.strip_prefix("manual_selected=") {
            state.manual_selected = normalize_state_address(v);
        }
    }
    state
}

fn save_state(last_connected: Option<&str>, manual_selected: Option<&str>) {
    let _ = fs::create_dir_all(data_dir());
    let mut out = String::new();
    if let Some(addr) = last_connected {
        out.push_str(&format!("last_connected={}\n", addr.to_ascii_uppercase()));
    }
    if let Some(addr) = manual_selected {
        out.push_str(&format!("manual_selected={}\n", addr.to_ascii_uppercase()));
    }
    let _ = fs::write(state_path(), out);
}

pub fn report_fatal(msg: &str) {
    log_line(&format!("致命错误：{msg}"));
    let wide = wide(msg);
    unsafe {
        wm::MessageBoxW(
            HWND::default(),
            PCWSTR(wide.as_ptr()),
            w!("BlueBat"),
            wm::MB_OK | wm::MB_ICONERROR,
        );
    }
}

struct SingleInstanceGuard(windows::Win32::Foundation::HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// 程序入口（由 `main.rs` 调用）。
pub fn run() -> Result<(), String> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    // --show / --quit 供命令行或快捷方式唤醒已运行的一份。
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--show" || a == "--quit") {
        unsafe {
            if let Ok(hwnd) = wm::FindWindowW(w!("BlueBat.TrayWindow"), w!("BlueBat")) {
                let m = if args.iter().any(|a| a == "--quit") {
                    WM_APP_QUIT
                } else {
                    WM_APP_SHOW
                };
                let _ = wm::PostMessageW(hwnd, m, WPARAM(0), LPARAM(0));
            }
        }
        return Ok(());
    }

    let single_handle = unsafe { CreateMutexW(None, true, w!("Local\\BlueBat.SingleInstance")) }
        .map_err(|e| format!("CreateMutexW 失败: {e}"))?;
    let _single = SingleInstanceGuard(single_handle);
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        // 已有一份在运行：请它弹出面板而不是再开一个托盘图标。
        unsafe {
            if let Ok(hwnd) = wm::FindWindowW(w!("BlueBat.TrayWindow"), w!("BlueBat")) {
                let _ = wm::PostMessageW(hwnd, WM_APP_SHOW, WPARAM(0), LPARAM(0));
            }
        }
        return Ok(());
    }

    let module =
        unsafe { GetModuleHandleW(None) }.map_err(|e| format!("GetModuleHandleW 失败: {e}"))?;
    let hinstance = HINSTANCE(module.0);

    register_window_class(w!("BlueBat.TrayWindow"), Some(tray_wndproc), hinstance)?;
    register_window_class(w!("BlueBat.PopupWindow"), Some(popup_wndproc), hinstance)?;

    let mut app = Box::new(App::new());
    let app_ptr: *mut App = &mut *app;

    let tray_hwnd = unsafe {
        wm::CreateWindowExW(
            wm::WINDOW_EX_STYLE(0),
            w!("BlueBat.TrayWindow"),
            w!("BlueBat"),
            wm::WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            HWND::default(),
            wm::HMENU::default(),
            hinstance,
            Some(app_ptr as *const c_void),
        )
    }
    .map_err(|e| format!("创建托盘窗口失败: {e}"))?;
    app.tray_hwnd = tray_hwnd;
    unsafe {
        wm::SetWindowLongPtrW(tray_hwnd, wm::GWLP_USERDATA, app_ptr as isize);
    }

    let popup_hwnd = unsafe {
        wm::CreateWindowExW(
            wm::WS_EX_TOOLWINDOW | wm::WS_EX_TOPMOST,
            w!("BlueBat.PopupWindow"),
            w!("BlueBat"),
            wm::WS_POPUP,
            0,
            0,
            380,
            300,
            HWND::default(),
            wm::HMENU::default(),
            hinstance,
            Some(app_ptr as *const c_void),
        )
    }
    .map_err(|e| format!("创建弹窗失败: {e}"))?;
    app.popup_hwnd = popup_hwnd;
    unsafe {
        wm::SetWindowLongPtrW(popup_hwnd, wm::GWLP_USERDATA, app_ptr as isize);
    }

    app.taskbar_created_msg = unsafe { wm::RegisterWindowMessageW(w!("TaskbarCreated")) };

    log_line(&format!("BlueBat 启动 pid={}", std::process::id()));
    app.refresh_now();
    if !app.tray_added {
        return Err("无法添加系统托盘图标（Shell_NotifyIcon 失败）".into());
    }
    unsafe {
        wm::SetTimer(tray_hwnd, TIMER_ID, POLL_MS, None);
    }

    let mut msg = wm::MSG::default();
    loop {
        let ret = unsafe { wm::GetMessageW(&mut msg, HWND::default(), 0, 0) };
        if ret.0 <= 0 {
            break;
        }
        unsafe {
            let _ = wm::TranslateMessage(&msg);
            let _ = wm::DispatchMessageW(&msg);
        }
    }

    app.cleanup();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_is_bgr() {
        assert_eq!(color((1, 2, 3)).0, 0x030201);
    }

    #[test]
    fn blend_endpoints() {
        assert_eq!(blend((0, 0, 0), (100, 100, 100), 0.0), (0, 0, 0));
        assert_eq!(blend((0, 0, 0), (100, 100, 100), 1.0), (100, 100, 100));
    }

    #[test]
    fn manual_choice_wins_and_survives_auto_changes() {
        let mut app = App::new();
        app.auto_selected = Some("AAAA".into());
        app.manual_selected = None;
        assert_eq!(app.effective_selected(), Some("AAAA"));
        app.manual_selected = Some("BBBB".into());
        // 新连接改变 auto，不会动手动选择；auto 暂时为空（断开）也保持。
        app.auto_selected = Some("CCCC".into());
        assert_eq!(app.effective_selected(), Some("BBBB"));
        app.auto_selected = None;
        assert_eq!(app.effective_selected(), Some("BBBB"));
        // 取消手动选择后，回到自动（最近连接）的选择。
        app.manual_selected = None;
        app.auto_selected = Some("CCCC".into());
        assert_eq!(app.effective_selected(), Some("CCCC"));
    }
}
