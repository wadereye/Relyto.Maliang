//! 全局主题:两套配色,同一套版式。
//!
//! - `浅色`(默认):白灰面 + 系统蓝,亮色方案。
//! - `深色`:深灰面 + 亮蓝,暗色方案。
//!
//! 配色通过 `Kind` 在运行时切换(`选项 > 常规`),取色一律走 `theme::p()`,
//! 不要新增写死颜色的常量。

use std::sync::atomic::{AtomicU8, Ordering};

use egui::{Color32, CornerRadius, FontFamily, FontId, Margin, Stroke, TextStyle, Visuals};

/// 缩略图卡片圆角(与配色无关)。
pub const CARD_RADIUS: u8 = 8;
/// 图片圆角(卡片内;与配色无关)。
pub const IMAGE_RADIUS: u8 = 6;

/// 当前配色方案。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// 浅色方案,默认。
    Gray,
    /// 深色方案。
    Blue,
}

impl Kind {
    /// 设置项 `ui_theme` 的取值(沿用旧 key,避免已有设置失效)。
    pub fn key(self) -> &'static str {
        match self {
            Kind::Gray => "gray",
            Kind::Blue => "blue",
        }
    }

    pub fn from_key(s: &str) -> Option<Kind> {
        match s {
            "gray" | "warm" => Some(Kind::Gray),
            "blue" => Some(Kind::Blue),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Gray => "浅色(默认)",
            Kind::Blue => "深色",
        }
    }

    /// 下一档配色(工具栏点击循环用)。
    pub fn next(self) -> Kind {
        match self {
            Kind::Gray => Kind::Blue,
            Kind::Blue => Kind::Gray,
        }
    }
}

/// 一套配色。字段只描述颜色,版式(圆角/间距/字号)两套共用。
pub struct Palette {
    pub kind: Kind,
    /// 照片网格所在的画布底色。
    pub bg: Color32,
    /// 顶栏/底栏/侧栏的抬升面。
    pub surface: Color32,
    /// 缩略图卡片底色。
    pub card: Color32,
    /// 卡片悬停底色。
    pub card_hover: Color32,
    /// 占位块底色(缩略图未解码)。
    pub placeholder: Color32,
    /// 常规分隔线。
    pub stroke: Color32,
    /// 悬停时的描边。
    pub stroke_light: Color32,
    /// 主文字。
    pub text: Color32,
    /// 次要文字。
    pub muted: Color32,
    /// 更弱的提示文字。
    pub faint: Color32,
    /// 强调色(选中描边、链接)。
    pub accent: Color32,
    /// 强调色深/亮调(激活文字)。
    pub accent_strong: Color32,
    /// 强调色的浅铺底(选中行、选中控件)。
    pub accent_soft: Color32,
    /// 输入框底色。
    pub extreme_bg: Color32,
    /// 控件(勾选框、下拉、按钮)底色。
    pub widget_bg: Color32,
    /// 控件悬停底色。
    pub widget_hover: Color32,
    /// 控件按下/展开底色。
    pub widget_active: Color32,
    /// 窗口与弹层的投影色。
    pub shadow: Color32,
    /// 缩略图角标(星标)的圆底。
    pub badge: Color32,
    /// 角标上「未加星」图形色(强调态直接用 `accent`)。
    pub badge_mute: Color32,
    /// 警示文字(橙系,两主题各自保对比)。
    pub warn: Color32,
    /// 错误/危险文字(红系)。
    pub danger: Color32,
    /// 成功/新增文字(绿系)。
    pub success: Color32,
    /// 是否为亮色方案(决定 egui 基线 visuals)。
    pub is_light: bool,
}

impl Palette {
    /// 浅色:系统灰白底 + 苹果蓝。
    const GRAY: Palette = Palette {
        kind: Kind::Gray,
        bg: Color32::from_rgb(0xF5, 0xF5, 0xF7),
        surface: Color32::from_rgb(0xFF, 0xFF, 0xFF),
        card: Color32::from_rgb(0xFF, 0xFF, 0xFF),
        card_hover: Color32::from_rgb(0xFA, 0xFA, 0xFC),
        placeholder: Color32::from_rgb(0xE8, 0xE8, 0xED),
        stroke: Color32::from_rgb(0xD2, 0xD2, 0xD7),
        stroke_light: Color32::from_rgb(0xB0, 0xB0, 0xB5),
        text: Color32::from_rgb(0x1D, 0x1D, 0x1F),
        muted: Color32::from_rgb(0x6E, 0x6E, 0x73),
        faint: Color32::from_rgb(0xA1, 0xA1, 0xA6),
        accent: Color32::from_rgb(0x0A, 0x6E, 0xDB),
        accent_strong: Color32::from_rgb(0x00, 0x56, 0xB8),
        accent_soft: Color32::from_rgb(0xE8, 0xF1, 0xFC),
        extreme_bg: Color32::from_rgb(0xFF, 0xFF, 0xFF),
        widget_bg: Color32::from_rgb(0xFF, 0xFF, 0xFF),
        widget_hover: Color32::from_rgb(0xF2, 0xF2, 0xF7),
        widget_active: Color32::from_rgb(0xE8, 0xF1, 0xFC),
        shadow: Color32::from_rgba_premultiplied(0, 0, 0, 30),
        badge: Color32::from_rgba_premultiplied(255, 255, 255, 230),
        badge_mute: Color32::from_rgb(0x8E, 0x8E, 0x93),
        warn: Color32::from_rgb(0xB2, 0x50, 0x0A),
        danger: Color32::from_rgb(0xD1, 0x32, 0x2A),
        success: Color32::from_rgb(0x1D, 0x8A, 0x45),
        is_light: true,
    };

    /// 深色:深空灰底 + 亮蓝。
    const BLUE: Palette = Palette {
        kind: Kind::Blue,
        bg: Color32::from_rgb(0x1C, 0x1C, 0x1E),
        surface: Color32::from_rgb(0x2C, 0x2C, 0x2E),
        card: Color32::from_rgb(0x3A, 0x3A, 0x3C),
        card_hover: Color32::from_rgb(0x44, 0x44, 0x46),
        placeholder: Color32::from_rgb(0x2C, 0x2C, 0x2E),
        stroke: Color32::from_rgb(0x3A, 0x3A, 0x3C),
        stroke_light: Color32::from_rgb(0x54, 0x54, 0x56),
        text: Color32::from_rgb(0xF5, 0xF5, 0xF7),
        muted: Color32::from_rgb(0xA1, 0xA1, 0xA6),
        faint: Color32::from_rgb(0x6E, 0x6E, 0x73),
        accent: Color32::from_rgb(0x0A, 0x84, 0xFF),
        accent_strong: Color32::from_rgb(0x64, 0xD2, 0xFF),
        accent_soft: Color32::from_rgb(0x00, 0x2E, 0x5C),
        extreme_bg: Color32::from_rgb(0x1C, 0x1C, 0x1E),
        widget_bg: Color32::from_rgb(0x3A, 0x3A, 0x3C),
        widget_hover: Color32::from_rgb(0x4A, 0x4A, 0x4C),
        widget_active: Color32::from_rgb(0x2C, 0x5A, 0x8C),
        shadow: Color32::from_rgba_premultiplied(0, 0, 0, 150),
        badge: Color32::from_rgba_premultiplied(0, 0, 0, 180),
        badge_mute: Color32::from_rgb(0xD1, 0xD1, 0xD6),
        warn: Color32::from_rgb(0xFF, 0x9F, 0x0A),
        danger: Color32::from_rgb(0xFF, 0x45, 0x3A),
        success: Color32::from_rgb(0x30, 0xD1, 0x58),
        is_light: false,
    };
}

static PALETTES: [Palette; 2] = [Palette::GRAY, Palette::BLUE];
const DEFAULT_KIND: Kind = Kind::Gray;

static CURRENT: AtomicU8 = AtomicU8::new(match DEFAULT_KIND {
    Kind::Gray => 0,
    Kind::Blue => 1,
});

/// 当前生效的配色。渲染期随处可取。
pub fn p() -> &'static Palette {
    let i = CURRENT.load(Ordering::Relaxed) as usize;
    &PALETTES[i.min(PALETTES.len() - 1)]
}

/// accent 底上的文字色:亮主题白字,暗主题深字。
pub fn on_accent() -> Color32 {
    let t = p();
    if t.is_light { Color32::WHITE } else { t.bg }
}

/// 主操作按钮:accent 填充,文字色随主题自适应。
pub fn primary_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(egui::RichText::new(text.to_string()).color(on_accent())).fill(p().accent)
}

pub fn kind() -> Kind {
    p().kind
}

/// 切换配色(只改状态,不重刷 visuals;配合 `apply` 使用)。
pub fn set_kind(k: Kind) {
    CURRENT.store(
        match k {
            Kind::Gray => 0,
            Kind::Blue => 1,
        },
        Ordering::Relaxed,
    );
}

/// 按设置项取值切换并落回 egui style。
pub fn switch(ctx: &egui::Context, k: Kind) {
    set_kind(k);
    apply(ctx);
}

/// 把当前配色写进 egui style。
pub fn apply(ctx: &egui::Context) {
    let t = p();
    let mut style = (*ctx.style()).clone();
    let mut v = if t.is_light {
        Visuals::light()
    } else {
        Visuals::dark()
    };

    v.panel_fill = t.bg;
    v.window_fill = t.surface;
    v.window_stroke = Stroke::new(1.0_f32, t.stroke);
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);
    let shadow = egui::epaint::Shadow {
        offset: [0, 6],
        blur: 24,
        spread: 0,
        color: t.shadow,
    };
    v.window_shadow = shadow;
    v.popup_shadow = shadow;
    v.extreme_bg_color = t.extreme_bg;
    v.text_edit_bg_color = Some(t.extreme_bg);
    v.faint_bg_color = t.surface;
    v.code_bg_color = t.card;
    v.hyperlink_color = t.accent;
    v.warn_fg_color = t.warn;
    v.error_fg_color = t.danger;
    v.weak_text_color = Some(t.muted);
    v.selection.bg_fill = t.accent_soft;
    v.selection.stroke = Stroke::new(1.0_f32, t.accent);
    v.indent_has_left_vline = false;
    v.interact_cursor = Some(egui::CursorIcon::PointingHand);

    v.widgets.noninteractive.bg_fill = t.surface;
    v.widgets.noninteractive.weak_bg_fill = Color32::TRANSPARENT;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, t.stroke);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, t.text);
    v.widgets.noninteractive.corner_radius = CornerRadius::same(IMAGE_RADIUS);

    v.widgets.inactive.bg_fill = t.widget_bg;
    v.widgets.inactive.weak_bg_fill = t.card;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, t.stroke);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, t.text);
    v.widgets.inactive.corner_radius = CornerRadius::same(IMAGE_RADIUS);

    v.widgets.hovered.bg_fill = t.widget_hover;
    v.widgets.hovered.weak_bg_fill = t.card_hover;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, t.stroke_light);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, t.accent_strong);
    v.widgets.hovered.corner_radius = CornerRadius::same(IMAGE_RADIUS);

    v.widgets.active.bg_fill = t.widget_active;
    v.widgets.active.weak_bg_fill = t.widget_active;
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, t.accent);
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, t.accent_strong);
    v.widgets.active.corner_radius = CornerRadius::same(IMAGE_RADIUS);

    v.widgets.open = v.widgets.active.clone();

    style.visuals = v;
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    style.spacing.window_margin = Margin::same(10);
    style.spacing.menu_margin = Margin::same(6);
    style.text_styles = [
        (
            TextStyle::Heading,
            FontId::new(18.0, FontFamily::Proportional),
        ),
        (TextStyle::Body, FontId::new(14.0, FontFamily::Proportional)),
        (
            TextStyle::Button,
            FontId::new(14.0, FontFamily::Proportional),
        ),
        (
            TextStyle::Small,
            FontId::new(12.0, FontFamily::Proportional),
        ),
        (
            TextStyle::Monospace,
            FontId::new(13.0, FontFamily::Monospace),
        ),
    ]
    .into();

    // egui 0.33 按主题分存 dark_style / light_style 两份,set_style 只写「当前主题」那一份。
    // 首帧之前系统主题还没传进来,写进去的往往是 dark 槽;Windows 处于浅色时,第一帧会切到
    // 从未被改过的 light_style 默认值,整套配色/间距/字号全部失效。两个槽都写才稳。
    ctx.set_style_of(egui::Theme::Dark, style.clone());
    ctx.set_style_of(egui::Theme::Light, style);
}

/// 顶栏/底栏的抬升面。
pub fn bar_frame() -> egui::Frame {
    let t = p();
    egui::Frame::new().fill(t.surface).inner_margin(Margin {
        left: 10,
        right: 10,
        top: 4,
        bottom: 4,
    })
}

/// 侧栏的抬升面。
pub fn side_frame() -> egui::Frame {
    let t = p();
    egui::Frame::new().fill(t.surface).inner_margin(Margin {
        left: 10,
        right: 10,
        top: 10,
        bottom: 10,
    })
}

/// 小节标题文字:12px 弱色加粗,不带间距,可进 horizontal。
pub fn section_label(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .size(12.0)
            .color(p().muted)
            .strong(),
    );
}

/// 侧栏小标题:小号、弱色、加粗,替代大号 heading。
pub fn section_title(ui: &mut egui::Ui, text: &str) {
    ui.add_space(2.0);
    section_label(ui, text);
    ui.add_space(4.0);
}

/// 面板小节标题:14px heading(选项页与抽屉工具页共用)。
pub fn panel_section(ui: &mut egui::Ui, text: &str) {
    ui.heading(egui::RichText::new(text).size(14.0));
}

/// 空态提示:小号弱色文字,各视图统一。
pub fn empty_state(ui: &mut egui::Ui, text: &str) {
    ui.small(egui::RichText::new(text).color(p().muted));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lum(c: Color32) -> f32 {
        let f = |v: u8| {
            let s = v as f32 / 255.0;
            if s <= 0.03928 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * f(c.r()) + 0.7152 * f(c.g()) + 0.0722 * f(c.b())
    }

    fn contrast(a: Color32, b: Color32) -> f32 {
        let (l1, l2) = (lum(a), lum(b));
        let (hi, lo) = if l1 > l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn semantic_colors_readable_on_both_themes() {
        for pal in [&Palette::GRAY, &Palette::BLUE] {
            for c in [pal.warn, pal.danger, pal.success] {
                assert!(contrast(c, pal.surface) >= 3.0, "{:?} 语义色对 surface 对比不足", pal.kind);
                assert!(contrast(c, pal.bg) >= 3.0, "{:?} 语义色对 bg 对比不足", pal.kind);
            }
        }
    }

    #[test]
    fn on_accent_text_readable_on_both_themes() {
        for pal in [&Palette::GRAY, &Palette::BLUE] {
            let fg = if pal.is_light { Color32::WHITE } else { pal.bg };
            assert!(contrast(fg, pal.accent) >= 4.5, "{:?} accent 底文字对比不足", pal.kind);
        }
    }
}
