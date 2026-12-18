//! Look and feel: fonts, colours, and the few custom-drawn widgets the panes share.

use std::sync::Arc;

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Rect, Response, Sense, Stroke,
    StrokeKind, Ui, Vec2, pos2, vec2,
};

/// Phosphor icon codepoints used by the app (font bundled in `assets/`, MIT licence).
pub mod icon {
    pub const ARROW_LEFT: &str = "\u{E058}";
    pub const ARROW_RIGHT: &str = "\u{E06C}";
    pub const ARROW_UP: &str = "\u{E08E}";
    pub const ARROW_CLOCKWISE: &str = "\u{E036}";
    pub const CARET_DOWN: &str = "\u{E136}";
    pub const CARET_RIGHT: &str = "\u{E13A}";
    pub const CARET_UP: &str = "\u{E13C}";
    pub const CHART_PIE: &str = "\u{E158}";
    pub const CHECK: &str = "\u{E182}";
    pub const CHECK_CIRCLE: &str = "\u{E184}";
    pub const CLIPBOARD: &str = "\u{E196}";
    pub const COPY: &str = "\u{E1CA}";
    pub const DESKTOP: &str = "\u{E560}";
    pub const DEVICE_MOBILE: &str = "\u{E1E0}";
    pub const DEVICE_TABLET: &str = "\u{E1E6}";
    pub const DOWNLOAD: &str = "\u{E20C}";
    pub const FILE: &str = "\u{E230}";
    pub const FILE_AUDIO: &str = "\u{EA20}";
    pub const FILE_CODE: &str = "\u{E914}";
    pub const FILE_DOC: &str = "\u{EB1E}";
    pub const FILE_IMAGE: &str = "\u{EA24}";
    pub const FILE_PDF: &str = "\u{E702}";
    pub const FILE_TEXT: &str = "\u{E23A}";
    pub const FILE_VIDEO: &str = "\u{EA22}";
    pub const FILE_ZIP: &str = "\u{E958}";
    pub const FOLDER: &str = "\u{E24A}";
    pub const FOLDER_PLUS: &str = "\u{E258}";
    pub const GEAR: &str = "\u{E270}";
    pub const HARD_DRIVE: &str = "\u{E29E}";
    pub const INFO: &str = "\u{E2CE}";
    pub const LIGHTNING: &str = "\u{E2DE}";
    pub const MAGNIFYING_GLASS: &str = "\u{E30C}";
    pub const PAUSE: &str = "\u{E39E}";
    pub const PENCIL: &str = "\u{E3B4}";
    pub const PLAY: &str = "\u{E3D0}";
    pub const PUSH_PIN: &str = "\u{E3E2}";
    pub const PUSH_PIN_SLASH: &str = "\u{E3E4}";
    pub const PLUGS: &str = "\u{EB56}";
    pub const TRASH: &str = "\u{E4A6}";
    pub const USB: &str = "\u{E956}";
    pub const WARNING: &str = "\u{E4E0}";
    pub const X: &str = "\u{E4F6}";
    pub const X_CIRCLE: &str = "\u{E4F8}";
    pub const ARROW_LINE_UP: &str = "\u{E066}";
    pub const ARROWS_LEFT_RIGHT: &str = "\u{E0A0}";
    pub const PAUSE_CIRCLE: &str = "\u{E3A0}";
    pub const PLAY_CIRCLE: &str = "\u{E3D2}";
    pub const SCISSORS: &str = "\u{EAE0}";
    pub const STOP_CIRCLE: &str = "\u{E46E}";
    pub const LIST: &str = "\u{E2F0}";
    pub const SQUARES_FOUR: &str = "\u{E464}";
    pub const ARCHIVE: &str = "\u{E00C}";
    pub const PLUS: &str = "\u{E3D4}";
    pub const ARROW_SQUARE_OUT: &str = "\u{E5DE}";
}

pub const BODY: f32 = 13.5;
pub const SMALL: f32 = 12.0;

/// Install Segoe UI (with CJK fallback) as the text font and Phosphor for icons.
pub fn install(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let mut add = |name: &str, data: FontData| {
        fonts.font_data.insert(name.to_owned(), Arc::new(data));
    };
    let system = |file: &str| std::fs::read(format!("C:/Windows/Fonts/{file}")).ok();

    let mut proportional: Vec<String> = Vec::new();
    if let Some(bytes) = system("segoeui.ttf") {
        add("segoe", FontData::from_owned(bytes));
        proportional.push("segoe".into());
    }
    add("phosphor", FontData::from_static(include_bytes!("../../assets/Phosphor.ttf")));
    let mut semibold = Vec::new();
    if let Some(bytes) = system("seguisb.ttf") {
        add("segoe-semibold", FontData::from_owned(bytes));
        semibold.push("segoe-semibold".to_string());
    }

    let defaults = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    proportional.push("phosphor".into());
    proportional.extend(defaults.iter().cloned());
    // Chinese and Japanese file names.
    if let Some(bytes) = system("msyh.ttc") {
        add("yahei", FontData::from_owned(bytes));
        proportional.push("yahei".into());
    }
    semibold.extend(proportional.iter().cloned());
    fonts.families.insert(FontFamily::Proportional, proportional);
    fonts.families.insert(FontFamily::Name("semibold".into()), semibold);
    ctx.set_fonts(fonts);

    ctx.all_styles_mut(|style| {
        use egui::TextStyle::*;
        style.text_styles.insert(Body, FontId::proportional(BODY));
        style.text_styles.insert(Button, FontId::proportional(BODY));
        style.text_styles.insert(Small, FontId::proportional(SMALL));
        style.text_styles.insert(Heading, FontId::new(17.0, FontFamily::Name("semibold".into())));
        style.spacing.item_spacing = vec2(8.0, 6.0);
        style.spacing.button_padding = vec2(10.0, 5.0);
        style.spacing.interact_size.y = 28.0;
        style.interaction.selectable_labels = false;
        style.visuals.widgets.noninteractive.corner_radius = CornerRadius::same(6);
        style.visuals.widgets.inactive.corner_radius = CornerRadius::same(6);
        style.visuals.widgets.hovered.corner_radius = CornerRadius::same(6);
        style.visuals.widgets.active.corner_radius = CornerRadius::same(6);
        style.visuals.widgets.open.corner_radius = CornerRadius::same(6);
        style.visuals.window_corner_radius = CornerRadius::same(10);
        style.visuals.menu_corner_radius = CornerRadius::same(8);
    });
    let light = Pal::light();
    let dark = Pal::dark();
    ctx.style_mut_of(egui::Theme::Light, |s| light.apply(&mut s.visuals));
    ctx.style_mut_of(egui::Theme::Dark, |s| dark.apply(&mut s.visuals));
    match std::env::var("DROIDHAUL_THEME").as_deref() {
        Ok("light") => ctx.set_theme(egui::Theme::Light),
        Ok("dark") => ctx.set_theme(egui::Theme::Dark),
        _ => {}
    }
}

#[derive(Clone, Copy)]
pub struct Pal {
    pub window: Color32,
    pub pane: Color32,
    pub border: Color32,
    pub border_strong: Color32,
    pub text: Color32,
    pub text2: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub on_accent: Color32,
    pub accent_bg: Color32,
    pub accent_text: Color32,
    pub hover: Color32,
    pub chip: Color32,
    pub folder: Color32,
    pub success: Color32,
    pub danger: Color32,
    pub warning: Color32,
}

impl Pal {
    fn light() -> Pal {
        Pal {
            window: Color32::from_rgb(0xF3, 0xF3, 0xF3),
            pane: Color32::WHITE,
            border: Color32::from_rgb(0xE3, 0xE3, 0xE3),
            border_strong: Color32::from_rgb(0xB8, 0xB8, 0xB8),
            text: Color32::from_rgb(0x1B, 0x1B, 0x1B),
            text2: Color32::from_rgb(0x5C, 0x5C, 0x5C),
            muted: Color32::from_rgb(0x8A, 0x8A, 0x8A),
            accent: Color32::from_rgb(0x00, 0x67, 0xC0),
            on_accent: Color32::WHITE,
            accent_bg: Color32::from_rgb(0xE3, 0xEF, 0xFB),
            accent_text: Color32::from_rgb(0x00, 0x4F, 0x94),
            hover: Color32::from_rgb(0xF4, 0xF4, 0xF5),
            chip: Color32::from_rgb(0xEC, 0xEC, 0xEC),
            folder: Color32::from_rgb(0xD6, 0x9E, 0x2E),
            success: Color32::from_rgb(0x10, 0x7C, 0x10),
            danger: Color32::from_rgb(0xC4, 0x2B, 0x1C),
            warning: Color32::from_rgb(0x9D, 0x5D, 0x00),
        }
    }

    fn dark() -> Pal {
        Pal {
            window: Color32::from_rgb(0x1C, 0x1C, 0x1C),
            pane: Color32::from_rgb(0x27, 0x27, 0x27),
            border: Color32::from_rgb(0x38, 0x38, 0x38),
            border_strong: Color32::from_rgb(0x5A, 0x5A, 0x5A),
            text: Color32::from_rgb(0xF2, 0xF2, 0xF2),
            text2: Color32::from_rgb(0xC2, 0xC2, 0xC2),
            muted: Color32::from_rgb(0x8E, 0x8E, 0x8E),
            accent: Color32::from_rgb(0x4C, 0xA0, 0xFF),
            on_accent: Color32::from_rgb(0x0B, 0x0B, 0x0B),
            accent_bg: Color32::from_rgb(0x1D, 0x36, 0x55),
            accent_text: Color32::from_rgb(0xA8, 0xCF, 0xFF),
            hover: Color32::from_rgb(0x31, 0x31, 0x31),
            chip: Color32::from_rgb(0x36, 0x36, 0x36),
            folder: Color32::from_rgb(0xE8, 0xB8, 0x4A),
            success: Color32::from_rgb(0x6C, 0xCB, 0x5F),
            danger: Color32::from_rgb(0xFF, 0x99, 0xA4),
            warning: Color32::from_rgb(0xF2, 0xC6, 0x4A),
        }
    }

    pub fn of(ctx: &egui::Context) -> Pal {
        if ctx.style().visuals.dark_mode { Pal::dark() } else { Pal::light() }
    }

    fn apply(&self, v: &mut egui::Visuals) {
        v.panel_fill = self.window;
        v.window_fill = self.pane;
        v.extreme_bg_color = self.pane;
        v.faint_bg_color = self.hover;
        v.window_stroke = Stroke::new(1.0, self.border);
        v.selection.bg_fill = self.accent;
        v.selection.stroke = Stroke::new(1.0, self.on_accent);
        v.hyperlink_color = self.accent;
        v.override_text_color = Some(self.text);
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, self.border);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, self.text);
        v.widgets.inactive.weak_bg_fill = self.chip;
        v.widgets.inactive.bg_fill = self.chip;
        v.widgets.inactive.bg_stroke = Stroke::NONE;
        v.widgets.inactive.fg_stroke = Stroke::new(1.0, self.text);
        v.widgets.hovered.weak_bg_fill = self.hover;
        v.widgets.hovered.bg_fill = self.hover;
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, self.border_strong);
        v.widgets.hovered.fg_stroke = Stroke::new(1.0, self.text);
        v.widgets.active.weak_bg_fill = self.chip;
        v.widgets.active.bg_fill = self.chip;
        v.widgets.active.bg_stroke = Stroke::new(1.0, self.accent);
        v.widgets.active.fg_stroke = Stroke::new(1.0, self.text);
        v.widgets.open.weak_bg_fill = self.chip;
        v.text_cursor.stroke = Stroke::new(1.5, self.accent);
    }
}

pub fn font(size: f32) -> FontId {
    FontId::proportional(size)
}

pub fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("semibold".into()))
}

/// Paint one line of text in `rect`, cut with an ellipsis if it does not fit.
pub fn clipped_text(ui: &Ui, rect: Rect, text: &str, font: FontId, color: Color32, align: Align2) {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping {
        max_width: rect.width().max(1.0),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    let galley = ui.painter().layout_job(job);
    let pos = align.align_size_within_rect(galley.size(), rect).min;
    ui.painter().galley(pos, galley, color);
}

/// A square, frameless icon button with a hover background.
pub fn icon_button(ui: &mut Ui, glyph: &str, tooltip: &str, enabled: bool) -> Response {
    let pal = Pal::of(ui.ctx());
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(vec2(28.0, 28.0), sense);
    if enabled && response.hovered() {
        ui.painter().rect_filled(rect, 6.0, pal.hover);
    }
    let color = if enabled { pal.text2 } else { pal.border_strong };
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, glyph, font(16.0), color);
    let response = response.on_hover_text(tooltip);
    if enabled { response.on_hover_cursor(egui::CursorIcon::PointingHand) } else { response }
}

/// Filled accent button with an optional leading or trailing icon.
pub fn primary_button(ui: &mut Ui, label: &str, enabled: bool) -> Response {
    let pal = Pal::of(ui.ctx());
    let galley = ui.painter().layout_no_wrap(label.to_owned(), semibold(BODY), pal.on_accent);
    let size = vec2(galley.size().x + 24.0, 28.0);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    let fill = if !enabled {
        pal.chip
    } else if response.is_pointer_button_down_on() {
        pal.accent.gamma_multiply(0.85)
    } else if response.hovered() {
        pal.accent.gamma_multiply(0.92)
    } else {
        pal.accent
    };
    ui.painter().rect_filled(rect, 6.0, fill);
    let color = if enabled { pal.on_accent } else { pal.muted };
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, label, semibold(BODY), color);
    if enabled { response.on_hover_cursor(egui::CursorIcon::PointingHand) } else { response }
}

/// Quiet bordered button.
pub fn secondary_button(ui: &mut Ui, label: &str, enabled: bool) -> Response {
    let pal = Pal::of(ui.ctx());
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font(BODY), pal.text);
    let size = vec2(galley.size().x + 22.0, 28.0);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    let fill = if enabled && response.hovered() { pal.hover } else { pal.pane };
    ui.painter().rect_filled(rect, 6.0, fill);
    ui.painter().rect_stroke(rect, 6.0, Stroke::new(1.0, pal.border), StrokeKind::Inside);
    let color = if enabled { pal.text } else { pal.muted };
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, label, font(BODY), color);
    if enabled { response.on_hover_cursor(egui::CursorIcon::PointingHand) } else { response }
}

/// A rounded checkbox square. `state`: 0 empty, 1 checked, 2 partly checked.
pub fn paint_checkbox(ui: &Ui, center: egui::Pos2, state: u8, hovered: bool) {
    let pal = Pal::of(ui.ctx());
    let rect = Rect::from_center_size(center, Vec2::splat(15.0));
    if state == 0 {
        let stroke = if hovered { pal.text2 } else { pal.border_strong };
        ui.painter().rect_filled(rect, 4.0, pal.pane);
        ui.painter().rect_stroke(rect, 4.0, Stroke::new(1.2, stroke), StrokeKind::Inside);
    } else {
        ui.painter().rect_filled(rect, 4.0, pal.accent);
        let glyph = if state == 1 { icon::CHECK } else { "\u{E32A}" };
        if state == 1 {
            ui.painter().text(center + vec2(0.0, 0.5), Align2::CENTER_CENTER, glyph, font(11.5), pal.on_accent);
        } else {
            let y = center.y;
            ui.painter().line_segment(
                [pos2(center.x - 4.0, y), pos2(center.x + 4.0, y)],
                Stroke::new(1.8, pal.on_accent),
            );
        }
    }
}

/// Thin progress bar.
pub fn progress_bar(ui: &mut Ui, width: f32, fraction: f32, color: Color32) -> Response {
    let pal = Pal::of(ui.ctx());
    let (rect, response) = ui.allocate_exact_size(vec2(width, 6.0), Sense::hover());
    ui.painter().rect_filled(rect, 3.0, pal.chip);
    let mut fill = rect;
    fill.set_width(rect.width() * fraction.clamp(0.0, 1.0));
    if fill.width() > 0.5 {
        ui.painter().rect_filled(fill, 3.0, color);
    }
    response
}

/// Small rounded label.
pub fn chip(ui: &mut Ui, text: &str, fill: Color32, color: Color32) -> Response {
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font(SMALL), color);
    let (rect, response) = ui.allocate_exact_size(vec2(galley.size().x + 16.0, 22.0), Sense::click());
    ui.painter().rect_filled(rect, 11.0, fill);
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, text, font(SMALL), color);
    response
}

/// Icon for a file name.
pub fn file_icon(name: &str, is_dir: bool) -> &'static str {
    if is_dir {
        return icon::FOLDER;
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "heif" | "bmp" | "dng" | "raw" | "avif" | "tif" | "tiff" | "svg" => {
            icon::FILE_IMAGE
        }
        "mp4" | "mov" | "mkv" | "avi" | "webm" | "3gp" | "m4v" | "wmv" | "ts" => icon::FILE_VIDEO,
        "mp3" | "m4a" | "flac" | "wav" | "ogg" | "opus" | "aac" | "wma" | "amr" => icon::FILE_AUDIO,
        "pdf" => icon::FILE_PDF,
        "zip" | "7z" | "rar" | "apk" | "tar" | "gz" | "xz" | "zst" | "bz2" | "obb" => icon::FILE_ZIP,
        "txt" | "md" | "log" | "csv" | "srt" | "ini" | "cfg" => icon::FILE_TEXT,
        "doc" | "docx" | "odt" | "rtf" | "xls" | "xlsx" | "ppt" | "pptx" | "epub" => icon::FILE_DOC,
        "rs" | "py" | "js" | "json" | "xml" | "html" | "css" | "c" | "cpp" | "h" | "java" | "kt" | "sh" => {
            icon::FILE_CODE
        }
        _ => icon::FILE,
    }
}
