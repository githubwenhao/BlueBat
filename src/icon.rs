//! BlueBat 的程序化托盘图标。
//!
//! 视觉方向来自 Windows 自带的电源图标：白色圆角电池轮廓，内部按电量填充。
//! 在这一极简基础上，把闪电换成叠在电池左侧的蓝牙符文；不写百分比数字。
//! 电量由「填充长度 + 颜色」表达：
//!   - ≥50%  Windows 电量绿 `#9FD89F`
//!   - 20–49% 琥珀
//!   - <20%  珊瑚红
//!
//! 无读数时只保留空电池轮廓，不填色，也不再使用文字。
//!
//! 图形以 32×32 设计网格书写，再按 `size / 32` 缩放，所以 125%/150% DPI 下仍清晰。

use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, Stroke, Transform,
};

const DESIGN: f32 = 32.0;

fn paint(r: u8, g: u8, b: u8, a: u8) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color_rgba8(r, g, b, a);
    p.anti_alias = true;
    p
}

fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = r.min(w / 2.0).min(h / 2.0);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    pb.finish()
}

/// 电量档位颜色：绿色取 Windows 截图的绿色（#9FD89F）。
fn accent_for(percent: Option<u8>) -> (u8, u8, u8) {
    match percent {
        None => (148, 163, 184),               // 空电池：中性浅灰
        Some(p) if p >= 50 => (159, 216, 159), // Windows 电量绿
        Some(p) if p >= 20 => (245, 196, 81),  // 琥珀
        Some(_) => (242, 112, 112),            // 珊瑚红
    }
}

/// 以 (cx,cy) 为心的标准蓝牙符文：一条竖线 + 上下两组交叉斜线。
fn bluetooth_path(cx: f32, cy: f32, k: f32) -> Option<Path> {
    let mut pb = PathBuilder::new();
    // 右上分支 → 左下；右下分支 → 左上；竖线贯穿。
    pb.move_to(cx, cy - 8.0 * k);
    pb.line_to(cx + 4.15 * k, cy - 4.65 * k);
    pb.line_to(cx - 4.35 * k, cy + 3.1 * k);
    pb.move_to(cx, cy + 8.0 * k);
    pb.line_to(cx + 4.15 * k, cy + 4.65 * k);
    pb.line_to(cx - 4.35 * k, cy - 3.1 * k);
    pb.move_to(cx, cy - 8.0 * k);
    pb.line_to(cx, cy + 8.0 * k);
    pb.finish()
}

/// 画一张透明背景、可直接做托盘 HICON 的图标。
pub fn render_tray_icon(percent: Option<u8>, size: u32) -> Pixmap {
    let mut pix = Pixmap::new(size.max(16), size.max(16)).expect("valid icon pixmap size");
    let scale = size as f32 / DESIGN;
    let tf = Transform::from_scale(scale, scale);
    let (ar, ag, ab) = accent_for(percent);

    // 更长的白色电池：旧版 24.8×19 偏短，这里拉到 27×15.6，比例接近横向电池。
    // 外轮廓先来一圈很淡的深色描边当阴影（浅色任务栏上也有边界），再画白色主体。
    let Some(body) = rounded_rect(2.8, 8.2, 27.0, 15.6, 4.8) else {
        return pix;
    };
    let shadow_stroke = Stroke {
        width: 3.0,
        line_join: LineJoin::Round,
        ..Default::default()
    };
    pix.stroke_path(&body, &paint(0, 0, 0, 110), &shadow_stroke, tf, None);
    if let Some(cap_shadow) = rounded_rect(29.0, 12.1, 3.4, 7.8, 1.6) {
        pix.fill_path(
            &cap_shadow,
            &paint(0, 0, 0, 110),
            FillRule::Winding,
            tf,
            None,
        );
    }

    // 内部电量填充。先画它，白轮廓和蓝牙符文盖在上面。
    if let Some(p) = percent {
        let inner_x = 4.8_f32;
        let inner_y = 10.4_f32;
        let inner_w = 22.6_f32;
        let inner_h = 11.2_f32;
        let fw = inner_w * p.min(100) as f32 / 100.0;
        if fw > 0.3 {
            if let Some(fill) = rounded_rect(inner_x, inner_y, fw.max(1.2), inner_h, 2.6) {
                pix.fill_path(&fill, &paint(ar, ag, ab, 255), FillRule::Winding, tf, None);
            }
        }
    }

    // 电池白色轮廓：加粗、圆角，像 Windows 自带电源图标。
    let outline = paint(250, 250, 250, 255);
    let outline_stroke = Stroke {
        width: 2.4,
        line_join: LineJoin::Round,
        ..Default::default()
    };
    pix.stroke_path(&body, &outline, &outline_stroke, tf, None);
    if let Some(cap) = rounded_rect(29.45, 12.6, 2.55, 6.8, 1.25) {
        pix.fill_path(&cap, &outline, FillRule::Winding, tf, None);
    }

    // 经典蓝色圆角底 + 白色蓝牙符文：整体更靠左，压过电池左边缘（可以出界）。
    let badge_x = 0.0_f32;
    let badge_y = 8.2_f32;
    let badge_w = 15.4_f32;
    let badge_h = 15.6_f32;
    if let Some(badge) = rounded_rect(badge_x, badge_y, badge_w, badge_h, 4.4) {
        let badge_shadow = Stroke {
            width: 2.2,
            line_join: LineJoin::Round,
            ..Default::default()
        };
        pix.stroke_path(&badge, &paint(0, 0, 0, 120), &badge_shadow, tf, None);
        pix.fill_path(
            &badge,
            &paint(47, 116, 246, 255),
            FillRule::Winding,
            tf,
            None,
        );
    }
    if let Some(glyph) = bluetooth_path(7.7, 16.0, 0.82) {
        let white = Stroke {
            width: 1.7,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        };
        pix.stroke_path(&glyph, &outline, &white, tf, None);
    }

    pix
}

/// 供 UI 的百分比文字等复用的档位色。
pub fn accent(percent: Option<u8>) -> (u8, u8, u8) {
    accent_for(percent)
}

/// tiny-skia 的 Color 版本（测试/预览用）。
pub fn hex(percent: Option<u8>) -> Color {
    let (r, g, b) = accent_for(percent);
    Color::from_rgba8(r, g, b, 255)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_sizes_render_with_alpha() {
        for size in [16u32, 20, 24, 32, 48, 64] {
            let pix = render_tray_icon(Some(90), size);
            assert_eq!(pix.width(), size);
            assert_eq!(pix.height(), size);
            assert!(pix.pixels().iter().any(|p| p.alpha() > 0));
        }
        let _ = hex(Some(10));
    }

    #[test]
    fn accent_thresholds_are_simple_three_levels() {
        assert_eq!(accent(Some(90)), (159, 216, 159));
        assert_eq!(accent(Some(50)), (159, 216, 159));
        assert_eq!(accent(Some(49)), (245, 196, 81));
        assert_eq!(accent(Some(20)), (245, 196, 81));
        assert_eq!(accent(Some(19)), (242, 112, 112));
        assert_eq!(accent(None), (148, 163, 184));
    }

    #[test]
    fn low_percent_has_less_fill_than_high_percent() {
        let low = render_tray_icon(Some(20), 32);
        let high = render_tray_icon(Some(90), 32);
        let colored = |pix: &Pixmap| {
            pix.pixels()
                .iter()
                .filter(|p| p.green() as i32 > p.red() as i32 + 20 && p.alpha() > 200)
                .count()
        };
        assert!(colored(&high) > colored(&low));
    }

    #[test]
    fn has_blue_bluetooth_badge() {
        let pix = render_tray_icon(Some(90), 32);
        let blue = pix
            .pixels()
            .iter()
            .filter(|p| p.blue() > 220 && p.red() < 80 && p.alpha() > 200)
            .count();
        assert!(
            blue > 40,
            "expected a visible blue badge, got {blue} blue pixels"
        );
    }
}
