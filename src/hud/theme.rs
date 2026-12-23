//! Semantic TrueColor theme system for Spavn HUD.
//!
//! Automatically detects terminal color capability (`NO_COLOR`, `COLORTERM=truecolor|24bit`,
//! modern macOS/Linux terminal emulators) and selects a cohesive OMP-class palette with
//! clean 256-color and monochrome fallbacks. Override with `SPAVN_THEME=dark|light|minimal`.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::LazyLock;

use crate::ansi::{truncate_ansi_to_width, visible_width};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorCapability {
    TrueColor,
    Ansi256,
    NoColor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeVariant {
    Dark,
    Tokyo,
    Catppuccin,
    Vesper,
    Light,
    Minimal,
}

impl ThemeVariant {
    pub fn as_str(&self) -> &'static str {
        match self {
            ThemeVariant::Dark => "obsidian",
            ThemeVariant::Tokyo => "tokyo",
            ThemeVariant::Catppuccin => "catppuccin",
            ThemeVariant::Vesper => "vesper",
            ThemeVariant::Light => "light",
            ThemeVariant::Minimal => "minimal",
        }
    }

    pub fn all_names() -> &'static [&'static str] {
        &[
            "obsidian",
            "tokyo",
            "catppuccin",
            "vesper",
            "light",
            "minimal",
        ]
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub capability: ColorCapability,
    pub variant: ThemeVariant,
    /// Subtle structural border/rail color (replaces harsh bright cyan boxes).
    pub border: &'static str,
    /// Focused border / prompt chevron accent.
    pub border_focus: &'static str,
    /// Primary brand/interactive accent.
    pub accent: &'static str,
    /// Secondary soft accent (model badge, subtle headings).
    pub accent_soft: &'static str,
    /// Secondary/metadata text (timestamps, line numbers, hints).
    pub muted: &'static str,
    /// Quietest structural metadata (separators, keyboard hints).
    pub subtle: &'static str,
    /// Primary body text.
    pub text: &'static str,
    /// Elevated surface background for user prompt blocks.
    pub user_bg: &'static str,
    /// Left vertical accent rail for user prompt blocks.
    pub user_bar: &'static str,
    /// Subtle elevated surface for selected menu rows / inline pills.
    pub surface_subtle: &'static str,
    /// Top command bar surface background.
    pub header_bg: &'static str,
    /// Right collapsible sidebar surface background.
    pub sidebar_bg: &'static str,
    /// Bottom floating composer surface background.
    pub composer_bg: &'static str,
    /// Compact status pill surface background.
    pub pill_bg: &'static str,
    /// Brand gradient start/end RGB for headers & welcome canvas.
    pub brand_rgb: (u8, u8, u8),
    pub brand_end_rgb: (u8, u8, u8),
    /// Clickable hyperlink foreground color.
    pub link: &'static str,
    /// Positive / pass / completion color.
    pub success: &'static str,
    /// Caution / queued / pending color.
    pub warning: &'static str,
    /// Failure / destructive / error color.
    pub error: &'static str,
    /// Diff background tints (used in toolcards).
    pub diff_add_bg: &'static str,
    pub diff_del_bg: &'static str,
    pub diff_add_word_bg: &'static str,
    pub diff_del_word_bg: &'static str,
}

impl Theme {
    pub fn is_truecolor(&self) -> bool {
        self.capability == ColorCapability::TrueColor
    }

    pub fn is_no_color(&self) -> bool {
        self.capability == ColorCapability::NoColor
    }

    /// Formats an RGB foreground escape respecting the active terminal color capability.
    pub fn rgb_fg(&self, r: u8, g: u8, b: u8) -> String {
        match self.capability {
            ColorCapability::NoColor => String::new(),
            ColorCapability::TrueColor => format!("\x1b[38;2;{};{};{}m", r, g, b),
            ColorCapability::Ansi256 => {
                let code = rgb_to_ansi256(r, g, b);
                format!("\x1b[38;5;{}m", code)
            }
        }
    }
}

const DARK_TRUECOLOR: Theme = Theme {
    capability: ColorCapability::TrueColor,
    variant: ThemeVariant::Dark,
    border: "\x1b[38;2;68;76;92m",          // calm graphite rail
    border_focus: "\x1b[38;2;124;168;255m", // crisp electric periwinkle
    accent: "\x1b[38;2;110;212;255m",       // spavn sky
    accent_soft: "\x1b[38;2;162;138;255m",  // spavn violet
    muted: "\x1b[38;2;138;148;166m",        // balanced cool gray
    subtle: "\x1b[38;2;92;102;118m",        // quiet separator/hint gray
    text: "\x1b[38;2;232;237;245m",         // high-legibility off-white
    user_bg: "\x1b[48;2;24;29;40m",         // subtle obsidian-slate surface
    user_bar: "\x1b[38;2;124;168;255m",     // crisp left accent rail
    surface_subtle: "\x1b[48;2;32;38;52m",  // subtle selection/pill surface
    header_bg: "\x1b[48;2;18;22;31m",       // deep obsidian top bar
    sidebar_bg: "\x1b[48;2;16;20;28m",      // calm side rail surface
    composer_bg: "\x1b[48;2;22;27;38m",     // elevated composer dock
    pill_bg: "\x1b[48;2;34;41;56m",         // status pill background
    brand_rgb: (110, 212, 255),
    brand_end_rgb: (162, 138, 255),
    link: "\x1b[38;2;108;180;255m",          // crisp link blue
    success: "\x1b[38;2;74;210;132m",        // soft emerald
    warning: "\x1b[38;2;238;182;76m",        // warm amber
    error: "\x1b[38;2;248;113;113m",         // soft coral
    diff_add_bg: "\x1b[48;2;18;43;28m",      // dark emerald tint
    diff_del_bg: "\x1b[48;2;52;22;26m",      // dark rose tint
    diff_add_word_bg: "\x1b[48;2;30;74;46m", // stronger emerald word tint
    diff_del_word_bg: "\x1b[48;2;92;34;40m", // stronger rose word tint
};

const TOKYO_TRUECOLOR: Theme = Theme {
    capability: ColorCapability::TrueColor,
    variant: ThemeVariant::Tokyo,
    border: "\x1b[38;2;65;72;104m",
    border_focus: "\x1b[38;2;122;162;247m",
    accent: "\x1b[38;2;125;207;255m",
    accent_soft: "\x1b[38;2;187;154;247m",
    muted: "\x1b[38;2;169;177;214m",
    subtle: "\x1b[38;2;86;95;137m",
    text: "\x1b[38;2;192;202;245m",
    user_bg: "\x1b[48;2;31;35;53m",
    user_bar: "\x1b[38;2;122;162;247m",
    surface_subtle: "\x1b[48;2;41;46;66m",
    header_bg: "\x1b[48;2;22;22;30m",
    sidebar_bg: "\x1b[48;2;26;27;38m",
    composer_bg: "\x1b[48;2;31;35;53m",
    pill_bg: "\x1b[48;2;41;46;66m",
    brand_rgb: (122, 162, 247),
    brand_end_rgb: (187, 154, 247),
    link: "\x1b[38;2;125;207;255m",
    success: "\x1b[38;2;158;206;106m",
    warning: "\x1b[38;2;224;175;104m",
    error: "\x1b[38;2;247;118;142m",
    diff_add_bg: "\x1b[48;2;25;48;42m",
    diff_del_bg: "\x1b[48;2;56;26;38m",
    diff_add_word_bg: "\x1b[48;2;42;82;66m",
    diff_del_word_bg: "\x1b[48;2;96;40;56m",
};

const CATPPUCCIN_TRUECOLOR: Theme = Theme {
    capability: ColorCapability::TrueColor,
    variant: ThemeVariant::Catppuccin,
    border: "\x1b[38;2;88;91;112m",
    border_focus: "\x1b[38;2;180;190;254m",
    accent: "\x1b[38;2;137;220;235m",
    accent_soft: "\x1b[38;2;203;166;247m",
    muted: "\x1b[38;2;166;173;200m",
    subtle: "\x1b[38;2;108;112;134m",
    text: "\x1b[38;2;205;214;244m",
    user_bg: "\x1b[48;2;36;39;58m",
    user_bar: "\x1b[38;2;180;190;254m",
    surface_subtle: "\x1b[48;2;49;50;68m",
    header_bg: "\x1b[48;2;24;24;37m",
    sidebar_bg: "\x1b[48;2;30;30;46m",
    composer_bg: "\x1b[48;2;36;39;58m",
    pill_bg: "\x1b[48;2;49;50;68m",
    brand_rgb: (137, 220, 235),
    brand_end_rgb: (203, 166, 247),
    link: "\x1b[38;2;137;180;250m",
    success: "\x1b[38;2;166;227;161m",
    warning: "\x1b[38;2;249;226;175m",
    error: "\x1b[38;2;243;139;168m",
    diff_add_bg: "\x1b[48;2;28;50;42m",
    diff_del_bg: "\x1b[48;2;58;28;38m",
    diff_add_word_bg: "\x1b[48;2;46;84;68m",
    diff_del_word_bg: "\x1b[48;2;98;44;58m",
};

const VESPER_TRUECOLOR: Theme = Theme {
    capability: ColorCapability::TrueColor,
    variant: ThemeVariant::Vesper,
    border: "\x1b[38;2;64;64;64m",
    border_focus: "\x1b[38;2;255;199;153m",
    accent: "\x1b[38;2;255;199;153m",
    accent_soft: "\x1b[38;2;153;255;228m",
    muted: "\x1b[38;2;160;160;160m",
    subtle: "\x1b[38;2;102;102;102m",
    text: "\x1b[38;2;236;236;236m",
    user_bg: "\x1b[48;2;26;26;26m",
    user_bar: "\x1b[38;2;255;199;153m",
    surface_subtle: "\x1b[48;2;38;38;38m",
    header_bg: "\x1b[48;2;16;16;16m",
    sidebar_bg: "\x1b[48;2;20;20;20m",
    composer_bg: "\x1b[48;2;26;26;26m",
    pill_bg: "\x1b[48;2;38;38;38m",
    brand_rgb: (255, 199, 153),
    brand_end_rgb: (153, 255, 228),
    link: "\x1b[38;2;153;255;228m",
    success: "\x1b[38;2;153;255;228m",
    warning: "\x1b[38;2;255;199;153m",
    error: "\x1b[38;2;255;128;128m",
    diff_add_bg: "\x1b[48;2;20;44;38m",
    diff_del_bg: "\x1b[48;2;52;22;22m",
    diff_add_word_bg: "\x1b[48;2;34;78;66m",
    diff_del_word_bg: "\x1b[48;2;90;36;36m",
};

const LIGHT_TRUECOLOR: Theme = Theme {
    capability: ColorCapability::TrueColor,
    variant: ThemeVariant::Light,
    border: "\x1b[38;2;180;188;200m",
    border_focus: "\x1b[38;2;37;99;235m",
    accent: "\x1b[38;2;2;132;199m",
    accent_soft: "\x1b[38;2;79;70;229m",
    muted: "\x1b[38;2;100;116;139m",
    subtle: "\x1b[38;2;148;163;184m",
    text: "\x1b[38;2;15;23;42m",
    user_bg: "\x1b[48;2;241;245;249m",
    user_bar: "\x1b[38;2;37;99;235m",
    surface_subtle: "\x1b[48;2;226;232;240m",
    header_bg: "\x1b[48;2;241;245;249m",
    sidebar_bg: "\x1b[48;2;248;250;252m",
    composer_bg: "\x1b[48;2;241;245;249m",
    pill_bg: "\x1b[48;2;226;232;240m",
    brand_rgb: (2, 132, 199),
    brand_end_rgb: (79, 70, 229),
    link: "\x1b[38;2;3;105;161m",
    success: "\x1b[38;2;22;163;74m",
    warning: "\x1b[38;2;180;83;9m",
    error: "\x1b[38;2;220;38;38m",
    diff_add_bg: "\x1b[48;2;220;252;231m",
    diff_del_bg: "\x1b[48;2;254;226;226m",
    diff_add_word_bg: "\x1b[48;2;187;247;208m",
    diff_del_word_bg: "\x1b[48;2;254;202;202m",
};

const DARK_256: Theme = Theme {
    capability: ColorCapability::Ansi256,
    variant: ThemeVariant::Dark,
    border: "\x1b[38;5;240m",
    border_focus: "\x1b[38;5;75m",
    accent: "\x1b[38;5;39m",
    accent_soft: "\x1b[38;5;105m",
    muted: "\x1b[38;5;245m",
    subtle: "\x1b[38;5;241m",
    text: "\x1b[38;5;254m",
    user_bg: "\x1b[48;5;235m",
    user_bar: "\x1b[38;5;75m",
    surface_subtle: "\x1b[48;5;237m",
    header_bg: "\x1b[48;5;234m",
    sidebar_bg: "\x1b[48;5;234m",
    composer_bg: "\x1b[48;5;235m",
    pill_bg: "\x1b[48;5;237m",
    brand_rgb: (110, 212, 255),
    brand_end_rgb: (162, 138, 255),
    link: "\x1b[38;5;75m",
    success: "\x1b[38;5;71m",
    warning: "\x1b[38;5;178m",
    error: "\x1b[38;5;203m",
    diff_add_bg: "\x1b[48;5;22m",
    diff_del_bg: "\x1b[48;5;52m",
    diff_add_word_bg: "\x1b[48;5;28m",
    diff_del_word_bg: "\x1b[48;5;88m",
};

const TOKYO_256: Theme = Theme {
    capability: ColorCapability::Ansi256,
    variant: ThemeVariant::Tokyo,
    border: "\x1b[38;5;239m",
    border_focus: "\x1b[38;5;111m",
    accent: "\x1b[38;5;117m",
    accent_soft: "\x1b[38;5;141m",
    muted: "\x1b[38;5;146m",
    subtle: "\x1b[38;5;60m",
    text: "\x1b[38;5;153m",
    user_bg: "\x1b[48;5;235m",
    user_bar: "\x1b[38;5;111m",
    surface_subtle: "\x1b[48;5;236m",
    header_bg: "\x1b[48;5;234m",
    sidebar_bg: "\x1b[48;5;234m",
    composer_bg: "\x1b[48;5;235m",
    pill_bg: "\x1b[48;5;236m",
    brand_rgb: (122, 162, 247),
    brand_end_rgb: (187, 154, 247),
    link: "\x1b[38;5;117m",
    success: "\x1b[38;5;149m",
    warning: "\x1b[38;5;179m",
    error: "\x1b[38;5;210m",
    // Dark tints collapse to one gray in the 256 cube; keep add/delete distinguishable.
    ..DARK_256
};

const CATPPUCCIN_256: Theme = Theme {
    capability: ColorCapability::Ansi256,
    variant: ThemeVariant::Catppuccin,
    border: "\x1b[38;5;241m",
    border_focus: "\x1b[38;5;147m",
    accent: "\x1b[38;5;116m",
    accent_soft: "\x1b[38;5;183m",
    muted: "\x1b[38;5;146m",
    subtle: "\x1b[38;5;243m",
    text: "\x1b[38;5;189m",
    user_bg: "\x1b[48;5;236m",
    user_bar: "\x1b[38;5;147m",
    surface_subtle: "\x1b[48;5;237m",
    header_bg: "\x1b[48;5;234m",
    sidebar_bg: "\x1b[48;5;235m",
    composer_bg: "\x1b[48;5;236m",
    pill_bg: "\x1b[48;5;237m",
    brand_rgb: (137, 220, 235),
    brand_end_rgb: (203, 166, 247),
    link: "\x1b[38;5;111m",
    success: "\x1b[38;5;151m",
    warning: "\x1b[38;5;223m",
    error: "\x1b[38;5;211m",
    // Dark tints collapse to one gray in the 256 cube; keep add/delete distinguishable.
    ..DARK_256
};

const VESPER_256: Theme = Theme {
    capability: ColorCapability::Ansi256,
    variant: ThemeVariant::Vesper,
    border: "\x1b[38;5;238m",
    border_focus: "\x1b[38;5;222m",
    accent: "\x1b[38;5;222m",
    accent_soft: "\x1b[38;5;122m",
    muted: "\x1b[38;5;247m",
    subtle: "\x1b[38;5;241m",
    text: "\x1b[38;5;255m",
    user_bg: "\x1b[48;5;234m",
    user_bar: "\x1b[38;5;222m",
    surface_subtle: "\x1b[48;5;235m",
    header_bg: "\x1b[48;5;233m",
    sidebar_bg: "\x1b[48;5;233m",
    composer_bg: "\x1b[48;5;234m",
    pill_bg: "\x1b[48;5;235m",
    brand_rgb: (255, 199, 153),
    brand_end_rgb: (153, 255, 228),
    link: "\x1b[38;5;122m",
    success: "\x1b[38;5;122m",
    warning: "\x1b[38;5;222m",
    error: "\x1b[38;5;210m",
    // Dark tints collapse to one gray in the 256 cube; keep add/delete distinguishable.
    ..DARK_256
};

const LIGHT_256: Theme = Theme {
    capability: ColorCapability::Ansi256,
    variant: ThemeVariant::Light,
    border: "\x1b[38;5;250m",
    border_focus: "\x1b[38;5;26m",
    accent: "\x1b[38;5;32m",
    accent_soft: "\x1b[38;5;62m",
    muted: "\x1b[38;5;66m",
    subtle: "\x1b[38;5;109m",
    text: "\x1b[38;5;234m",
    user_bg: "\x1b[48;5;255m",
    user_bar: "\x1b[38;5;26m",
    surface_subtle: "\x1b[48;5;254m",
    header_bg: "\x1b[48;5;255m",
    sidebar_bg: "\x1b[48;5;231m",
    composer_bg: "\x1b[48;5;255m",
    pill_bg: "\x1b[48;5;254m",
    brand_rgb: (2, 132, 199),
    brand_end_rgb: (79, 70, 229),
    link: "\x1b[38;5;25m",
    success: "\x1b[38;5;35m",
    warning: "\x1b[38;5;130m",
    error: "\x1b[38;5;160m",
    diff_add_bg: "\x1b[48;5;194m",
    diff_del_bg: "\x1b[48;5;224m",
    diff_add_word_bg: "\x1b[48;5;158m",
    diff_del_word_bg: "\x1b[48;5;217m",
};

const MINIMAL_THEME: Theme = Theme {
    capability: ColorCapability::NoColor,
    variant: ThemeVariant::Minimal,
    border: "",
    border_focus: "",
    accent: "",
    accent_soft: "",
    muted: "",
    subtle: "",
    text: "",
    user_bg: "",
    user_bar: "",
    surface_subtle: "",
    header_bg: "",
    sidebar_bg: "",
    composer_bg: "",
    pill_bg: "",
    brand_rgb: (200, 200, 200),
    brand_end_rgb: (200, 200, 200),
    link: "",
    success: "",
    warning: "",
    error: "",
    diff_add_bg: "",
    diff_del_bg: "",
    diff_add_word_bg: "",
    diff_del_word_bg: "",
};

pub fn detect_color_capability() -> ColorCapability {
    if std::env::var_os("NO_COLOR").is_some() {
        return ColorCapability::NoColor;
    }
    let colorterm = std::env::var("COLORTERM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if colorterm.contains("truecolor") || colorterm.contains("24bit") {
        return ColorCapability::TrueColor;
    }
    let term_prog = std::env::var("TERM_PROGRAM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(
        term_prog.as_str(),
        "iterm.app" | "wezterm" | "ghostty" | "warpterminal" | "vscode" | "hyper"
    ) {
        return ColorCapability::TrueColor;
    }
    let term = std::env::var("TERM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if term.contains("kitty") || term.contains("ghostty") || term.contains("alacritty") {
        return ColorCapability::TrueColor;
    }
    if term == "dumb" {
        return ColorCapability::NoColor;
    }
    // Windows Terminal and conhost (Windows 10 1703+) render 24-bit color but advertise it through
    // none of the Unix variables above.
    if std::env::var_os("WT_SESSION").is_some() || (cfg!(windows) && term.is_empty()) {
        return ColorCapability::TrueColor;
    }
    ColorCapability::Ansi256
}

pub fn resolve_theme(cap: ColorCapability, variant_env: Option<&str>) -> Theme {
    if cap == ColorCapability::NoColor {
        return MINIMAL_THEME;
    }
    let variant = match variant_env
        .unwrap_or("obsidian")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "tokyo" | "tokyonight" | "tokyo-night" => ThemeVariant::Tokyo,
        "catppuccin" | "mocha" | "cat" => ThemeVariant::Catppuccin,
        "vesper" | "amber" | "gold" => ThemeVariant::Vesper,
        "light" => ThemeVariant::Light,
        "minimal" | "none" | "mono" => ThemeVariant::Minimal,
        _ => ThemeVariant::Dark,
    };
    match (cap, variant) {
        (_, ThemeVariant::Minimal) => MINIMAL_THEME,
        (ColorCapability::TrueColor, ThemeVariant::Tokyo) => TOKYO_TRUECOLOR,
        (ColorCapability::TrueColor, ThemeVariant::Catppuccin) => CATPPUCCIN_TRUECOLOR,
        (ColorCapability::TrueColor, ThemeVariant::Vesper) => VESPER_TRUECOLOR,
        (ColorCapability::TrueColor, ThemeVariant::Light) => LIGHT_TRUECOLOR,
        (ColorCapability::TrueColor, ThemeVariant::Dark) => DARK_TRUECOLOR,
        (ColorCapability::Ansi256, ThemeVariant::Tokyo) => TOKYO_256,
        (ColorCapability::Ansi256, ThemeVariant::Catppuccin) => CATPPUCCIN_256,
        (ColorCapability::Ansi256, ThemeVariant::Vesper) => VESPER_256,
        (ColorCapability::Ansi256, ThemeVariant::Light) => LIGHT_256,
        (ColorCapability::Ansi256, ThemeVariant::Dark) => DARK_256,
        (ColorCapability::NoColor, _) => MINIMAL_THEME,
    }
}

const SLOT_DARK: u8 = 0;
const SLOT_TOKYO: u8 = 1;
const SLOT_CATPPUCCIN: u8 = 2;
const SLOT_VESPER: u8 = 3;
const SLOT_LIGHT: u8 = 4;
const SLOT_DARK_256: u8 = 5;
const SLOT_MINIMAL: u8 = 6;
const SLOT_TOKYO_256: u8 = 7;
const SLOT_CATPPUCCIN_256: u8 = 8;
const SLOT_VESPER_256: u8 = 9;
const SLOT_LIGHT_256: u8 = 10;
const SLOT_UNINIT: u8 = 255;

static DETECTED_CAP: LazyLock<ColorCapability> = LazyLock::new(detect_color_capability);
static ACTIVE_THEME_SLOT: AtomicU8 = AtomicU8::new(SLOT_UNINIT);

fn slot_for(cap: ColorCapability, variant_env: Option<&str>) -> u8 {
    let t = resolve_theme(cap, variant_env);
    match (t.capability, t.variant) {
        (ColorCapability::NoColor, _) | (_, ThemeVariant::Minimal) => SLOT_MINIMAL,
        (ColorCapability::Ansi256, ThemeVariant::Tokyo) => SLOT_TOKYO_256,
        (ColorCapability::Ansi256, ThemeVariant::Catppuccin) => SLOT_CATPPUCCIN_256,
        (ColorCapability::Ansi256, ThemeVariant::Vesper) => SLOT_VESPER_256,
        (ColorCapability::Ansi256, ThemeVariant::Light) => SLOT_LIGHT_256,
        (ColorCapability::Ansi256, ThemeVariant::Dark) => SLOT_DARK_256,
        (ColorCapability::TrueColor, ThemeVariant::Tokyo) => SLOT_TOKYO,
        (ColorCapability::TrueColor, ThemeVariant::Catppuccin) => SLOT_CATPPUCCIN,
        (ColorCapability::TrueColor, ThemeVariant::Vesper) => SLOT_VESPER,
        (ColorCapability::TrueColor, ThemeVariant::Light) => SLOT_LIGHT,
        (ColorCapability::TrueColor, ThemeVariant::Dark) => SLOT_DARK,
    }
}

fn theme_from_slot(slot: u8) -> &'static Theme {
    match slot {
        SLOT_TOKYO => &TOKYO_TRUECOLOR,
        SLOT_CATPPUCCIN => &CATPPUCCIN_TRUECOLOR,
        SLOT_VESPER => &VESPER_TRUECOLOR,
        SLOT_LIGHT => &LIGHT_TRUECOLOR,
        SLOT_DARK_256 => &DARK_256,
        SLOT_TOKYO_256 => &TOKYO_256,
        SLOT_CATPPUCCIN_256 => &CATPPUCCIN_256,
        SLOT_VESPER_256 => &VESPER_256,
        SLOT_LIGHT_256 => &LIGHT_256,
        SLOT_MINIMAL => &MINIMAL_THEME,
        _ => &DARK_TRUECOLOR,
    }
}

pub fn theme() -> &'static Theme {
    let mut slot = ACTIVE_THEME_SLOT.load(Ordering::Relaxed);
    if slot == SLOT_UNINIT {
        let cap = *DETECTED_CAP;
        // Unit tests must not depend on the developer's own config.
        let var = std::env::var("SPAVN_THEME").ok().or_else(|| {
            (!cfg!(test))
                .then(|| crate::config::load_user_config().theme)
                .flatten()
        });
        slot = slot_for(cap, var.as_deref());
        ACTIVE_THEME_SLOT.store(slot, Ordering::Relaxed);
    }
    theme_from_slot(slot)
}

/// Switches the active TUI theme at runtime without restarting.
pub fn set_theme_variant(name: &str) -> Result<ThemeVariant, String> {
    let norm = name.trim().to_ascii_lowercase();
    let valid = matches!(
        norm.as_str(),
        "obsidian"
            | "dark"
            | "tokyo"
            | "tokyonight"
            | "tokyo-night"
            | "catppuccin"
            | "mocha"
            | "cat"
            | "vesper"
            | "amber"
            | "light"
            | "minimal"
            | "mono"
            | "none"
    );
    if !valid {
        return Err(format!(
            "Unknown theme '{}'. Available: {}",
            name,
            ThemeVariant::all_names().join(", ")
        ));
    }
    let cap = *DETECTED_CAP;
    let slot = slot_for(cap, Some(&norm));
    ACTIVE_THEME_SLOT.store(slot, Ordering::SeqCst);
    Ok(theme_from_slot(slot).variant)
}

/// Cycles to the next TrueColor theme preset and returns its name.
pub fn cycle_theme_variant() -> &'static str {
    let next = match theme().variant {
        ThemeVariant::Dark => "tokyo",
        ThemeVariant::Tokyo => "catppuccin",
        ThemeVariant::Catppuccin => "vesper",
        ThemeVariant::Vesper => "light",
        ThemeVariant::Light => "obsidian",
        ThemeVariant::Minimal => "obsidian",
    };
    let _ = set_theme_variant(next);
    theme().variant.as_str()
}

/// Converts 24-bit RGB to the nearest xterm-256 palette index (16..=255).
pub fn rgb_to_ansi256(r: u8, g: u8, b: u8) -> u8 {
    if r == g && g == b {
        if r < 8 {
            return 16;
        }
        if r > 248 {
            return 231;
        }
        return 232 + (((r as u16 - 8) * 24) / 247) as u8;
    }
    let ri = (r as u16 * 5 / 255) as u8;
    let gi = (g as u16 * 5 / 255) as u8;
    let bi = (b as u16 * 5 / 255) as u8;
    16 + 36 * ri + 6 * gi + bi
}

/// Strips decorative leading emojis/symbols and trailing verbose parentheticals
/// (e.g. `"🎯 AUTO (Otomatik Rol)"` -> `"AUTO"`, `"⚡ AUTO"` -> `"AUTO"`, `"code"` -> `"code"`).
pub fn clean_badge_label(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_parens = trimmed
        .split_once(" (")
        .map(|(head, _)| head)
        .unwrap_or(trimmed);
    let cleaned = without_parens
        .trim_start_matches(|c: char| !c.is_alphanumeric() && c != '@' && c != '/' && c != '#')
        .trim();
    if cleaned.is_empty() {
        trimmed.to_string()
    } else {
        cleaned.to_string()
    }
}

/// Ensures any internal SGR reset (`\x1b[0m` / `\x1b[m`) inside a surface row immediately
/// re-applies `bg` so the card background never punches a transparent hole mid-line.
fn preserve_bg(s: &str, bg: &str) -> String {
    if bg.is_empty() || (!s.contains("\x1b[0m") && !s.contains("\x1b[m")) {
        return s.to_string();
    }
    let repl = format!("\x1b[0m{}", bg);
    s.replace("\x1b[0m", &repl).replace("\x1b[m", &repl)
}

/// Renders an OMP-class user prompt card: subtle elevated surface (`user_bg`) with a crisp
/// left accent rail (`▎`), clean badge metadata, and cleanly padded lines so the surface
/// is 100% continuous from left rail to right edge and never bleeds past the card.
pub fn render_user_message_block(
    text: &str,
    badge: &str,
    activated_skills: &[String],
    cols: usize,
) -> String {
    let t = theme();
    let reset = "\x1b[0m";
    let bold = if t.is_no_color() { "" } else { "\x1b[1m" };
    let unbold = if t.is_no_color() { "" } else { "\x1b[22m" };
    // Full terminal width (1 rail + 1 left pad + content_w + 1 right pad = cols) plus `\x1b[K`
    // so `user_bg` extends flush to the right edge with zero trailing gap.
    let content_w = cols.saturating_sub(3).max(20);
    let eol_fill = if t.is_no_color() { "" } else { "\x1b[K" };

    let mut out = String::new();
    out.push('\n');

    // Compact meta header row inside the surface card — uses `\x1b[22m` (bold off)
    // instead of `\x1b[0m` so `t.user_bg` stays unbroken across the entire row.
    let clean_badge = clean_badge_label(badge);
    let meta = if clean_badge.is_empty() {
        format!("{}{}you{}", t.accent, bold, unbold)
    } else {
        format!(
            "{}{}you{} {}·{} {}{}",
            t.accent, bold, unbold, t.subtle, t.muted, clean_badge, unbold
        )
    };
    let (meta_trunc, meta_vw) = truncate_ansi_to_width(&meta, content_w);
    let meta_trimmed = meta_trunc.strip_suffix(reset).unwrap_or(&meta_trunc);
    let meta_safe = preserve_bg(meta_trimmed, t.user_bg);
    let meta_pad = " ".repeat(content_w.saturating_sub(meta_vw));
    out.push_str(&format!(
        "{}{}▎{} {}{}{}{}{}\n",
        t.user_bg, t.user_bar, t.user_bg, meta_safe, meta_pad, " ", eol_fill, reset
    ));

    // Wrap each logical line cleanly inside the surface card.
    for raw_line in text.lines() {
        for wrapped in wrap_plain_line(raw_line, content_w) {
            let vw = visible_width(&wrapped);
            let pad = " ".repeat(content_w.saturating_sub(vw));
            let safe_line = preserve_bg(&wrapped, t.user_bg);
            out.push_str(&format!(
                "{}{}▎{} {}{}{}{}{}{}\n",
                t.user_bg, t.user_bar, t.user_bg, t.text, safe_line, pad, " ", eol_fill, reset
            ));
        }
    }

    if !activated_skills.is_empty() {
        let skill_line = format!("{}▸ @{}", t.success, activated_skills.join(", @"));
        let (sk_trunc, sk_vw) = truncate_ansi_to_width(&skill_line, content_w);
        let sk_trimmed = sk_trunc.strip_suffix(reset).unwrap_or(&sk_trunc);
        let sk_safe = preserve_bg(sk_trimmed, t.user_bg);
        let sk_pad = " ".repeat(content_w.saturating_sub(sk_vw));
        out.push_str(&format!(
            "{}{}▎{} {}{}{}{}{}\n",
            t.user_bg, t.user_bar, t.user_bg, sk_safe, sk_pad, " ", eol_fill, reset
        ));
    }

    out
}

fn wrap_plain_line(line: &str, max_w: usize) -> Vec<String> {
    if line.is_empty() {
        return vec![String::new()];
    }
    let mut rows = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    for word in line.split_inclusive(' ') {
        let ww = visible_width(word);
        if cur_w > 0 && cur_w + ww > max_w {
            rows.push(cur.trim_end().to_string());
            cur.clear();
            cur_w = 0;
        }
        if ww > max_w {
            for ch in word.chars() {
                let cw = crate::ansi::char_display_width(ch);
                if cur_w + cw > max_w && !cur.is_empty() {
                    rows.push(std::mem::take(&mut cur));
                    cur_w = 0;
                }
                cur.push(ch);
                cur_w += cw;
            }
        } else {
            cur.push_str(word);
            cur_w += ww;
        }
    }
    if !cur.is_empty() {
        rows.push(cur.trim_end().to_string());
    }
    if rows.is_empty() {
        rows.push(String::new());
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_theme_honors_capability_and_variants() {
        let dark = resolve_theme(ColorCapability::TrueColor, Some("dark"));
        assert!(dark.is_truecolor());
        assert_eq!(dark.variant, ThemeVariant::Dark);
        assert!(dark.border.starts_with("\x1b[38;2;"));
        assert!(dark.user_bg.starts_with("\x1b[48;2;"));

        let light = resolve_theme(ColorCapability::TrueColor, Some("light"));
        assert_eq!(light.variant, ThemeVariant::Light);
        assert_ne!(light.user_bg, dark.user_bg);

        let fallback = resolve_theme(ColorCapability::Ansi256, Some("dark"));
        assert!(!fallback.is_truecolor());
        assert!(fallback.border.starts_with("\x1b[38;5;"));

        let no_color = resolve_theme(ColorCapability::NoColor, Some("dark"));
        assert!(no_color.is_no_color());
        assert_eq!(no_color.border, "");
        assert_eq!(no_color.rgb_fg(100, 150, 200), "");
    }

    #[test]
    fn every_variant_survives_the_256_color_fallback() {
        for cap in [ColorCapability::TrueColor, ColorCapability::Ansi256] {
            for name in ThemeVariant::all_names() {
                let slot = slot_for(cap, Some(name));
                assert_eq!(theme_from_slot(slot).variant.as_str(), *name, "{cap:?}");
            }
        }
        for name in ["obsidian", "tokyo", "catppuccin", "vesper", "light"] {
            let t = resolve_theme(ColorCapability::Ansi256, Some(name));
            assert!(t.border.starts_with("\x1b[38;5;"), "{name}");
            assert_ne!(t.diff_add_bg, t.diff_del_bg, "{name}");
        }
    }

    #[test]
    fn rgb_to_ansi256_maps_gray_and_color_cleanly() {
        assert_eq!(rgb_to_ansi256(0, 0, 0), 16);
        assert_eq!(rgb_to_ansi256(255, 255, 255), 231);
        let mid_gray = rgb_to_ansi256(128, 128, 128);
        assert!((232..=255).contains(&mid_gray));
        let pure_blue = rgb_to_ansi256(0, 0, 255);
        assert_eq!(pure_blue, 21);
    }

    #[test]
    fn render_user_message_block_wraps_and_includes_skills() {
        let rendered = render_user_message_block(
            "Build a fast Rust CLI with clean typography and syntax highlighting",
            "code",
            &["review".to_string()],
            44,
        );
        assert!(rendered.contains("▎"));
        assert!(rendered.contains("you"));
        assert!(rendered.contains("code"));
        assert!(rendered.contains("@review"));
        // Every non-empty line must end with RESET so surface background never bleeds,
        // and must NEVER contain a mid-line RESET that would punch a hole in `user_bg`.
        for line in rendered.lines().filter(|l| !l.is_empty()) {
            assert!(line.ends_with("\x1b[0m"), "unclosed line: {line:?}");
            let body = &line[..line.len() - "\x1b[0m".len()];
            assert!(
                !body.contains("\x1b[0m"),
                "mid-line reset breaks user_bg surface: {line:?}"
            );
        }
    }

    #[test]
    fn clean_badge_label_strips_emojis_and_parentheticals() {
        assert_eq!(clean_badge_label("🎯 AUTO (Otomatik Rol)"), "AUTO");
        assert_eq!(clean_badge_label("⚡ AUTO"), "AUTO");
        assert_eq!(clean_badge_label("🔒 SAFE"), "SAFE");
        assert_eq!(clean_badge_label("code"), "code");
    }
}
