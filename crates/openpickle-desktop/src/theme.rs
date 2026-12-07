//! Colors and sizes of the chat screen, read off the Figma frames (440 pt wide, dark).
//!
//! On Linux / Omarchy, when an active Omarchy `colors.toml` theme is present (or configured via
//! `OPENPICKLE_OMARCHY_THEME`), [`color`] and [`alpha`] transparently map the semantic palette
//! constants onto the active dark or light theme and update live when the theme changes.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::RwLock,
};

use gpui::{Hsla, Pixels, Rgba, px, rgb, rgba};

pub const PAGE: u32 = 0x101113;
pub const SURFACE: u32 = 0x25272d;
pub const SURFACE_INSET: u32 = 0x1b1d21;
pub const CHROME: u32 = 0x131414;
pub const CHROME_SELECTED: u32 = 0x353536;
pub const HAIRLINE: u32 = 0x38393b;
pub const TEXT: u32 = 0xf4f5f7;
pub const TEXT_MUTED: u32 = 0xaeb1b9;
pub const TEXT_FAINT: u32 = 0x9195a1;
pub const PLACEHOLDER: u32 = 0x545457;
pub const LINK: u32 = 0x82a8f8;
pub const MINE: u32 = 0x9de68d;
pub const ON_MINE: u32 = 0x000000;
pub const DANGER: u32 = 0xff6b6b;
/// The End call control of a phone call.
pub const CALL_END: u32 = 0xf96e6e;
/// The square behind the icon of a phone card.
pub const TILE: u32 = 0x2f3137;
/// Cards on the page, and sheets that rise over it.
pub const CARD: u32 = 0x1b1d22;
pub const SHEET: u32 = 0x33363f;

/// Additional literal accents used in a couple of views so Omarchy themes remap them cleanly.
const EXPLORE_SUBTLE_TEXT: u32 = 0xc9cdd6;
const INVITE_BADGE_SURFACE: u32 = 0x363a43;

/// The system font; Hangul falls back to the system's Korean face.
#[cfg(target_os = "windows")]
pub const FONT: &str = "Segoe UI";
#[cfg(target_os = "macos")]
pub const FONT: &str = ".SystemUIFont";
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub const FONT: &str = "sans-serif";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OmarchyPalette {
    pub page: u32,
    pub surface: u32,
    pub surface_inset: u32,
    pub chrome: u32,
    pub chrome_selected: u32,
    pub hairline: u32,
    pub text: u32,
    pub text_muted: u32,
    pub text_faint: u32,
    pub placeholder: u32,
    pub link: u32,
    pub mine: u32,
    pub danger: u32,
    pub call_end: u32,
    pub tile: u32,
    pub card: u32,
    pub sheet: u32,
    pub overlay_fg: u32,
    pub light_mode: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OmarchyState {
    raw: String,
    palette: OmarchyPalette,
}

static OMARCHY: RwLock<Option<OmarchyState>> = RwLock::new(None);

impl OmarchyPalette {
    /// Parses an Omarchy `colors.toml` file (e.g. `~/.local/state/omarchy/current/theme/colors.toml`).
    pub fn parse_toml(content: &str) -> Option<Self> {
        let mut raw_values = HashMap::<String, String>::new();
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let value = strip_toml_comment(value.trim()).trim();
            let unquoted = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .unwrap_or(value);
            raw_values.insert(key, unquoted.trim().to_owned());
        }

        let hex = |key: &str| raw_values.get(key).and_then(|v| parse_hex_color(v));

        let background = hex("background")?;
        let foreground = hex("foreground")?;
        let light_mode = match raw_values.get("mode").map(|s| s.to_ascii_lowercase()) {
            Some(mode) if mode == "light" => true,
            Some(mode) if mode == "dark" => false,
            _ => relative_luminance(background) > 0.45,
        };

        let dark_bg = hex("dark_background");
        let darker_bg = hex("darker_background");
        let lighter_bg = hex("lighter_background");
        let selection = hex("selection").or_else(|| hex("selection_background"));
        let muted = hex("muted").or_else(|| hex("color8"));
        let dark_fg = hex("dark_foreground");
        let light_fg = hex("light_foreground");
        let accent = hex("accent");
        let blue = hex("blue").or_else(|| hex("color4"));
        let cyan = hex("cyan").or_else(|| hex("color6"));
        let green = hex("green").or_else(|| hex("color2"));
        let red = hex("red").or_else(|| hex("color1"));
        let orange = hex("orange").or_else(|| hex("color3"));

        let (
            surface,
            surface_inset,
            chrome,
            chrome_selected,
            hairline,
            text_muted,
            text_faint,
            placeholder,
            tile,
            card,
            sheet,
            overlay_fg,
        ) = if light_mode {
            let surface = dark_bg.unwrap_or_else(|| blend(background, foreground, 0.07));
            let surface_inset = dark_bg.unwrap_or_else(|| blend(background, foreground, 0.04));
            let chrome = darker_bg
                .or(dark_bg)
                .unwrap_or_else(|| blend(background, foreground, 0.06));
            let chrome_selected = selection.unwrap_or_else(|| blend(background, foreground, 0.14));
            let hairline = blend(background, muted.unwrap_or(foreground), 0.24);
            let text_muted = light_fg.unwrap_or_else(|| blend(foreground, background, 0.30));
            let text_faint = muted.unwrap_or_else(|| blend(foreground, background, 0.46));
            let placeholder = blend(foreground, background, 0.58);
            let tile = darker_bg.unwrap_or_else(|| blend(background, foreground, 0.10));
            let card = lighter_bg.unwrap_or_else(|| blend(background, 0xffffff, 0.65));
            let sheet = lighter_bg.unwrap_or_else(|| blend(background, 0xffffff, 0.80));
            (
                surface,
                surface_inset,
                chrome,
                chrome_selected,
                hairline,
                text_muted,
                text_faint,
                placeholder,
                tile,
                card,
                sheet,
                0x000000,
            )
        } else {
            let surface = lighter_bg.unwrap_or_else(|| blend(background, foreground, 0.10));
            let surface_inset = darker_bg.unwrap_or_else(|| blend(background, foreground, 0.05));
            let chrome = dark_bg.unwrap_or_else(|| blend(background, 0x000000, 0.16));
            let chrome_selected = selection.unwrap_or_else(|| blend(surface, foreground, 0.14));
            let hairline = blend(background, muted.unwrap_or(foreground), 0.36);
            let text_muted = dark_fg.unwrap_or_else(|| blend(foreground, background, 0.28));
            let text_faint = muted.unwrap_or_else(|| blend(foreground, background, 0.44));
            let placeholder = blend(foreground, background, 0.62);
            let tile = blend(surface, foreground, 0.06);
            let card = blend(background, foreground, 0.06);
            let sheet = blend(surface, foreground, 0.12);
            (
                surface,
                surface_inset,
                chrome,
                chrome_selected,
                hairline,
                text_muted,
                text_faint,
                placeholder,
                tile,
                card,
                sheet,
                0xffffff,
            )
        };

        let link = accent.or(blue).or(cyan).unwrap_or(LINK);
        let raw_mine = green.or(accent).unwrap_or(MINE);
        // Outgoing chat bubbles draw black (`ON_MINE`) text; ensure >= 4.5:1 contrast.
        let mine = ensure_dark_text_contrast(raw_mine);
        let danger = red.unwrap_or(DANGER);
        let call_end = red.or(orange).unwrap_or(CALL_END);

        Some(Self {
            page: background,
            surface,
            surface_inset,
            chrome,
            chrome_selected,
            hairline,
            text: foreground,
            text_muted,
            text_faint,
            placeholder,
            link,
            mine,
            danger,
            call_end,
            tile,
            card,
            sheet,
            overlay_fg,
            light_mode,
        })
    }

    pub fn resolve_hex(&self, hex: u32) -> u32 {
        match hex {
            PAGE => self.page,
            SURFACE => self.surface,
            SURFACE_INSET => self.surface_inset,
            CHROME => self.chrome,
            CHROME_SELECTED => self.chrome_selected,
            HAIRLINE => self.hairline,
            TEXT => self.text,
            TEXT_MUTED | EXPLORE_SUBTLE_TEXT => self.text_muted,
            TEXT_FAINT => self.text_faint,
            PLACEHOLDER => self.placeholder,
            LINK => self.link,
            MINE => self.mine,
            DANGER => self.danger,
            CALL_END => self.call_end,
            TILE => self.tile,
            CARD => self.card,
            SHEET | INVITE_BADGE_SURFACE => self.sheet,
            0xffffff => self.overlay_fg,
            other => other,
        }
    }
}

fn strip_toml_comment(value: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    for (idx, ch) in value.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double => return &value[..idx],
            _ => {}
        }
    }
    value
}

fn parse_hex_color(raw: &str) -> Option<u32> {
    let hex = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

fn split_rgb(hex: u32) -> (f32, f32, f32) {
    (
        ((hex >> 16) & 0xff) as f32 / 255.0,
        ((hex >> 8) & 0xff) as f32 / 255.0,
        (hex & 0xff) as f32 / 255.0,
    )
}

fn join_rgb(r: f32, g: f32, b: f32) -> u32 {
    let r = (r.clamp(0.0, 1.0) * 255.0).round() as u32;
    let g = (g.clamp(0.0, 1.0) * 255.0).round() as u32;
    let b = (b.clamp(0.0, 1.0) * 255.0).round() as u32;
    (r << 16) | (g << 8) | b
}

fn blend(base: u32, target: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let (r1, g1, b1) = split_rgb(base);
    let (r2, g2, b2) = split_rgb(target);
    join_rgb(r1 + (r2 - r1) * t, g1 + (g2 - g1) * t, b1 + (b2 - b1) * t)
}

fn relative_luminance(hex: u32) -> f32 {
    let linearize = |c: f32| {
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    let (r, g, b) = split_rgb(hex);
    0.2126 * linearize(r) + 0.7152 * linearize(g) + 0.0722 * linearize(b)
}

fn ensure_dark_text_contrast(hex: u32) -> u32 {
    if relative_luminance(hex) >= 0.36 {
        return hex;
    }
    let mut current = hex;
    for step in 1..=10 {
        let candidate = blend(hex, 0xffffff, step as f32 * 0.08);
        current = candidate;
        if relative_luminance(candidate) >= 0.38 {
            break;
        }
    }
    current
}

fn omarchy_colors_path_from(
    env_override: Option<&str>,
    state_dir: Option<&Path>,
    config_dir: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(raw) = env_override {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || matches!(
                trimmed.to_ascii_lowercase().as_str(),
                "off" | "0" | "false" | "default" | "none"
            )
        {
            return None;
        }
        return Some(PathBuf::from(trimmed));
    }
    for base in [state_dir, config_dir].into_iter().flatten() {
        let candidate = base.join("omarchy/current/theme/colors.toml");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Resolves the active Omarchy `colors.toml` path, if any.
pub fn omarchy_colors_path() -> Option<PathBuf> {
    let env_override = std::env::var("OPENPICKLE_OMARCHY_THEME").ok();
    #[cfg(target_os = "linux")]
    let (state_dir, config_dir) = (
        dirs::state_dir().or_else(|| dirs::home_dir().map(|h| h.join(".local/state"))),
        dirs::config_dir(),
    );
    #[cfg(not(target_os = "linux"))]
    let (state_dir, config_dir): (Option<PathBuf>, Option<PathBuf>) = (None, None);

    omarchy_colors_path_from(
        env_override.as_deref(),
        state_dir.as_deref(),
        config_dir.as_deref(),
    )
}

/// Reloads the Omarchy palette from disk if present. Returns `true` when the active palette
/// changed so callers can repaint open windows.
pub fn reload_omarchy() -> bool {
    let raw = omarchy_colors_path().and_then(|path| fs::read_to_string(path).ok());
    if let Ok(guard) = OMARCHY.read()
        && guard.as_ref().map(|s| s.raw.as_str()) == raw.as_deref()
    {
        return false;
    }

    let next = raw.and_then(|raw| {
        let palette = OmarchyPalette::parse_toml(&raw)?;
        Some(OmarchyState { raw, palette })
    });

    let Ok(mut guard) = OMARCHY.write() else {
        return false;
    };
    if *guard == next {
        return false;
    }
    *guard = next;
    true
}

/// Returns `true` when an Omarchy palette override is active.
pub fn is_omarchy_active() -> bool {
    OMARCHY.read().ok().is_some_and(|guard| guard.is_some())
}

/// Returns `true` when the active Omarchy theme is a light theme.
pub fn is_light_mode() -> bool {
    OMARCHY
        .read()
        .ok()
        .is_some_and(|guard| guard.as_ref().is_some_and(|state| state.palette.light_mode))
}

fn resolve(hex: u32) -> u32 {
    if let Ok(guard) = OMARCHY.read()
        && let Some(state) = guard.as_ref()
    {
        return state.palette.resolve_hex(hex);
    }
    hex
}

pub fn color(hex: u32) -> Hsla {
    rgb(resolve(hex)).into()
}

pub fn alpha(hex: u32, alpha: f32) -> Rgba {
    rgba((resolve(hex) << 8) | (alpha.clamp(0., 1.) * 255.) as u32)
}

/// Body text: 15 pt on a 20 pt line.
pub const BODY: Pixels = px(15.);
pub const BODY_LINE: Pixels = px(20.);
/// Card labels and subtitles: 12 pt on a 16 pt line.
pub const SMALL: Pixels = px(12.);
pub const SMALL_LINE: Pixels = px(16.);
/// Header labels: 16 pt on a 22 pt line.
pub const LABEL: Pixels = px(16.);
pub const LABEL_LINE: Pixels = px(22.);

/// The design column. Wider windows keep the conversation this wide and centered.
pub const COLUMN_MAX: Pixels = px(720.);
pub const GUTTER: Pixels = px(16.);
pub const BUBBLE_RADIUS: Pixels = px(21.);
pub const CARD_RADIUS: Pixels = px(26.);
/// Corners where two bubbles of one group meet.
pub const JOINED_RADIUS: Pixels = px(6.);
/// Gap between bubbles of one group, and between groups.
pub const JOINED_GAP: Pixels = px(2.);
pub const GROUP_GAP: Pixels = px(12.);

/// Space the header and the bottom bar cover; the list scrolls underneath both.
pub const HEADER_HEIGHT: Pixels = px(132.);
pub const BOTTOM_BAR_HEIGHT: Pixels = px(146.);

#[cfg(test)]
mod tests {
    use super::*;

    const TOKYO_NIGHT: &str = r##"
# Omarchy Tokyo Night
mode = "dark"
accent = "#7aa2f7"
selection = "#33467c"
muted = "#565f89"
background = "#1a1b26"
dark_background = "#16161e"
darker_background = "#13131a"
lighter_background = "#24283b"
foreground = "#c0caf5"
dark_foreground = "#a9b1d6"
green = "#9ece6a"
red = "#f7768e"
"##;

    const CATPPUCCIN_LATTE: &str = r##"
mode = "light"
accent = "#1e66f5"
selection = "#ccd0da"
muted = "#9ca0b0"
background = "#eff1f5"
dark_background = "#e6e9ef"
darker_background = "#dce0e8"
lighter_background = "#ffffff"
foreground = "#4c4f69"
light_foreground = "#5c5f77"
green = "#40a02b"
red = "#d20f39"
"##;

    #[test]
    fn parses_dark_omarchy_theme() {
        let palette = OmarchyPalette::parse_toml(TOKYO_NIGHT).expect("tokyo night");
        assert!(!palette.light_mode);
        assert_eq!(palette.resolve_hex(PAGE), 0x1a1b26);
        assert_eq!(palette.resolve_hex(CHROME), 0x16161e);
        assert_eq!(palette.resolve_hex(SURFACE), 0x24283b);
        assert_eq!(palette.resolve_hex(TEXT), 0xc0caf5);
        assert_eq!(palette.resolve_hex(LINK), 0x7aa2f7);
        assert_eq!(palette.resolve_hex(MINE), 0x9ece6a);
        assert_eq!(palette.resolve_hex(DANGER), 0xf7768e);
        assert_eq!(palette.resolve_hex(0xffffff), 0xffffff);
        assert_eq!(palette.resolve_hex(ON_MINE), 0x000000);
    }

    #[test]
    fn parses_light_omarchy_theme_and_flips_overlay_and_contrast() {
        let palette = OmarchyPalette::parse_toml(CATPPUCCIN_LATTE).expect("catppuccin latte");
        assert!(palette.light_mode);
        assert_eq!(palette.resolve_hex(PAGE), 0xeff1f5);
        assert_eq!(palette.resolve_hex(TEXT), 0x4c4f69);
        assert_eq!(palette.resolve_hex(CARD), 0xffffff);
        assert_eq!(palette.resolve_hex(LINK), 0x1e66f5);
        // Subtle translucent white overlays become dark overlays in light mode.
        assert_eq!(palette.resolve_hex(0xffffff), 0x000000);
        // Modal scrims remain black.
        assert_eq!(palette.resolve_hex(0x000000), 0x000000);
        // Outgoing bubble retains readable contrast against black ON_MINE text.
        assert!(relative_luminance(palette.resolve_hex(MINE)) >= 0.36);
    }

    #[test]
    fn rejects_incomplete_theme_files() {
        assert!(OmarchyPalette::parse_toml("accent = \"#7aa2f7\"\n").is_none());
    }

    #[test]
    fn resolves_omarchy_path_precedence_and_opt_out() {
        let root =
            std::env::temp_dir().join(format!("openpickle-omarchy-{}", uuid::Uuid::new_v4()));
        let state = root.join("state");
        let config = root.join("config");
        let state_file = state.join("omarchy/current/theme/colors.toml");
        let config_file = config.join("omarchy/current/theme/colors.toml");
        fs::create_dir_all(config_file.parent().unwrap()).unwrap();
        fs::write(&config_file, TOKYO_NIGHT).unwrap();

        assert_eq!(
            omarchy_colors_path_from(None, Some(&state), Some(&config)),
            Some(config_file.clone())
        );

        fs::create_dir_all(state_file.parent().unwrap()).unwrap();
        fs::write(&state_file, CATPPUCCIN_LATTE).unwrap();
        assert_eq!(
            omarchy_colors_path_from(None, Some(&state), Some(&config)),
            Some(state_file.clone())
        );

        assert_eq!(
            omarchy_colors_path_from(Some("off"), Some(&state), Some(&config)),
            None
        );
        assert_eq!(
            omarchy_colors_path_from(Some("default"), Some(&state), Some(&config)),
            None
        );
        assert_eq!(
            omarchy_colors_path_from(Some("/tmp/custom.toml"), Some(&state), Some(&config)),
            Some(PathBuf::from("/tmp/custom.toml"))
        );

        fs::remove_dir_all(root).ok();
    }
}
