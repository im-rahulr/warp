//! OG Warp theme tokens: the original Warp "Dark" theme, used to style this
//! CLI's interactive surfaces (`warp term`, `warp ui`).
//!
//! Values are taken from upstream `warpdotdev/warp`:
//! - `app/src/themes/default_themes.rs::dark_theme()` — background
//!   `#050505`, foreground `#FFFFFF`, accent (cursor) `#19AAD8`,
//!   `Details::Darker`, and the `DARK_MODE_*` ANSI palettes.
//! - `crates/warp_core/src/ui/theme/color.rs` — `Details::Darker`
//!   opacities (main 90 / sub 60 / hint 40 / disabled 20) and the
//!   `internal_colors` surface ramp: `neutral_N` is the theme foreground
//!   blended over the background at 5/10/15/20/40/60/90%.
//! - `Fill::success()` / `Fill::error()` status colors.
//!
//! Unlike upstream's derived UI chrome (windows, buttons), a terminal TUI
//! can only use these as text/background colors — but every color the TUI
//! draws comes from this module, so the result tracks the OG theme.

/// An RGB truecolor triple.
pub type Rgb = (u8, u8, u8);

/// OG Warp Dark background (`0x050505`).
pub const BG: Rgb = (5, 5, 5);
/// OG Warp Dark foreground (`0xFFFFFF`); the default terminal text color.
pub const FG: Rgb = (255, 255, 255);
/// OG Warp Dark accent / cursor color (`0x19AAD8`).
pub const ACCENT: Rgb = (0x19, 0xAA, 0xD8);

/// Alpha-composites `overlay` at `pct`% over `base`, per channel
/// (upstream's `coloru_with_opacity(...).blend(...)`).
pub const fn over(base: Rgb, overlay: Rgb, pct: u8) -> Rgb {
    const fn mix(b: u8, o: u8, pct: u16) -> u8 {
        ((b as u16 * (100 - pct) + o as u16 * pct) / 100) as u8
    }
    let pct = pct as u16;
    (
        mix(base.0, overlay.0, pct),
        mix(base.1, overlay.1, pct),
        mix(base.2, overlay.2, pct),
    )
}

// Surfaces: theme foreground over the background (`neutral_1`..`neutral_4`).
/// `surface_1`: foreground at 5% over the background (header / prompt box).
pub const SURFACE_1: Rgb = over(BG, FG, 5);
/// `surface_2`: foreground at 10% (active tab pill).
pub const SURFACE_2: Rgb = over(BG, FG, 10);
/// `surface_3`: foreground at 15% (borders, settled-block bar).
pub const SURFACE_3: Rgb = over(BG, FG, 15);
/// `surface_4`: foreground at 20% (subshell background).
pub const SURFACE_4: Rgb = over(BG, FG, 20);

// Text opacities (`Details::Darker`): main 90 / sub 60 / hint 40 / disabled 20.
/// Main UI text: foreground at 90% over the background.
pub const TEXT_MAIN: Rgb = over(BG, FG, 90);
/// Sub-headers / secondary text: foreground at 60%.
pub const TEXT_SUB: Rgb = over(BG, FG, 60);
/// Hint text: foreground at 40%.
pub const TEXT_HINT: Rgb = over(BG, FG, 40);
/// Disabled text: foreground at 20%.
pub const TEXT_DISABLED: Rgb = over(BG, FG, 20);

/// Unfocused border color: `surface_3`.
pub const BORDER: Rgb = SURFACE_3;

// Warp Agent CLI rich-input tokens (see the real `!` shell-command chip and
// `@`-mention file picker in the Warp CLI): the highlighted completion row
// is a pale lavender wash with near-black text, `@mentions` render in the
// same lavender, and a `!command` in the prompt box sits on a slate chip.
/// Lavender used for the selected completion row background and mentions.
pub const HIGHLIGHT: Rgb = (0xB8, 0xBC, 0xF0);
/// Text on the lavender highlight wash.
pub const HIGHLIGHT_FG: Rgb = (0x16, 0x16, 0x1A);
/// Slate background chip behind a `! shell command` in the prompt box.
pub const CHIP_BG: Rgb = over(BG, (0x5A, 0x63, 0x7A), 45);

// Command-block accent bars (the gutter left of each block).
/// Running block: the theme accent.
pub const BLOCK_RUNNING: Rgb = ACCENT;
/// Finished blocks recede to hint grey (foreground at 40%).
pub const BLOCK_SETTLED: Rgb = over(BG, FG, 40);
/// Rows before the first detected prompt: `surface_3`, barely visible.
pub const BLOCK_IDLE: Rgb = SURFACE_3;

/// Upstream `Fill::success()` (`#008E41`), brightened 35% toward the
/// foreground so glyphs such as the checkmark stay legible on near-black.
pub const SUCCESS: Rgb = over((0, 142, 65), FG, 35);
/// Upstream `Fill::error()` (`#BC362A`), brightened the same way.
pub const ERROR: Rgb = over((188, 54, 42), FG, 35);

/// OG Warp Dark normal ANSI palette (`DARK_MODE_NORMAL_COLORS`):
/// black, red, green, yellow, blue, magenta, cyan, white.
pub const ANSI_NORMAL: [Rgb; 8] = [
    (0x61, 0x61, 0x61),
    (0xFF, 0x82, 0x72),
    (0xB4, 0xFA, 0x72),
    (0xFE, 0xFD, 0xC2),
    (0xA5, 0xD5, 0xFE),
    (0xFF, 0x8F, 0xFD),
    (0xD0, 0xD1, 0xFE),
    (0xF1, 0xF1, 0xF1),
];

/// OG Warp Dark bright ANSI palette (`DARK_MODE_BRIGHT_COLORS`).
pub const ANSI_BRIGHT: [Rgb; 8] = [
    (0x8E, 0x8E, 0x8E),
    (0xFF, 0xC4, 0xBD),
    (0xD6, 0xFC, 0xB9),
    (0xFE, 0xFD, 0xD5),
    (0xC1, 0xE3, 0xFE),
    (0xFF, 0xB1, 0xFE),
    (0xE5, 0xE6, 0xFE),
    (0xFF, 0xFF, 0xFF),
];

/// Maps a VT indexed color 0..=15 to the OG Warp palette (0..=7 normal,
/// 8..=15 bright). Higher indexes (256-color cube/grays) pass through to
/// the host terminal, as Warp leaves non-palette colors untouched.
pub fn ansi_color(idx: u8) -> Option<Rgb> {
    match idx {
        0..=7 => Some(ANSI_NORMAL[idx as usize]),
        8..=15 => Some(ANSI_BRIGHT[(idx - 8) as usize]),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn og_dark_theme_core_colors() {
        // `dark_theme()` in upstream default_themes.rs.
        assert_eq!(BG, (0x05, 0x05, 0x05));
        assert_eq!(FG, (0xFF, 0xFF, 0xFF));
        assert_eq!(ACCENT, (0x19, 0xAA, 0xD8));
        assert_eq!(BLOCK_RUNNING, ACCENT);
    }

    #[test]
    fn surfaces_and_text_follow_upstream_opacities() {
        // neutral_1..4 = fg at 5/10/15/20% over bg; text = 90/60/40/20%.
        assert_eq!(SURFACE_1, (17, 17, 17));
        assert_eq!(SURFACE_2, (30, 30, 30));
        assert_eq!(SURFACE_3, (42, 42, 42));
        assert_eq!(SURFACE_4, (55, 55, 55));
        assert_eq!(TEXT_MAIN, (230, 230, 230));
        assert_eq!(TEXT_SUB, (155, 155, 155));
        assert_eq!(TEXT_HINT, (105, 105, 105));
        assert_eq!(TEXT_DISABLED, (55, 55, 55));
        assert_eq!(BORDER, SURFACE_3);
        assert_eq!(BLOCK_SETTLED, TEXT_HINT);
        assert_eq!(BLOCK_IDLE, SURFACE_3);
    }

    #[test]
    fn ansi_palette_is_the_og_dark_one() {
        assert_eq!(ansi_color(0), Some((0x61, 0x61, 0x61)));
        assert_eq!(ansi_color(1), Some((0xFF, 0x82, 0x72)));
        assert_eq!(ansi_color(2), Some((0xB4, 0xFA, 0x72)));
        assert_eq!(ansi_color(4), Some((0xA5, 0xD5, 0xFE)));
        assert_eq!(ansi_color(7), Some((0xF1, 0xF1, 0xF1)));
        assert_eq!(ansi_color(9), Some((0xFF, 0xC4, 0xBD)));
        assert_eq!(ansi_color(15), Some((0xFF, 0xFF, 0xFF)));
        assert_eq!(ansi_color(16), None); // cube/gray indexes pass through
    }

    #[test]
    fn agent_cli_highlight_tokens() {
        // Warp Agent CLI file-picker selection wash + shell-command chip.
        assert_eq!(HIGHLIGHT, (0xB8, 0xBC, 0xF0));
        assert_eq!(HIGHLIGHT_FG, (0x16, 0x16, 0x1A));
        assert_eq!(CHIP_BG, over(BG, (0x5A, 0x63, 0x7A), 45));
    }

    #[test]
    fn blends_match_upstream_compositing() {
        assert_eq!(over(BG, FG, 0), BG);
        assert_eq!(over(BG, FG, 100), FG);
        assert_eq!(SUCCESS, (89, 181, 131));
    }
}