//! Grok Bot-inspired neutral dark colors and type for the Rune shell.

use std::sync::LazyLock;

use rune::color::hex;
use rune::{Color, TextStyle};

fn color(value: &str) -> Color {
    hex(value).expect("theme color is a valid hex color")
}

macro_rules! palette {
    ($($name:ident = $hex:expr;)*) => {
        $(pub static $name: LazyLock<Color> = LazyLock::new(|| color($hex));)*
    };
}

palette! {
    BG_CANVAS = "#101014";
    BG_PANEL = "#141416";
    BG_SURFACE = "#1F1F21";
    BG_SURFACE_HOVER = "#242426";
    BG_SELECTED = "#242426";
    BG_RAISED = "#2A2A2D";
    BUBBLE_IN = "#242426";
    BUBBLE_OUT = "#F5F5F5";
    ACCENT = "#FF6B35";
    ACTION_LIGHT = "#F5F5F5";
    ACTION_LIGHT_HOVER = "#FFFFFF";
    ACTION_LIGHT_PRESS = "#D9D9DE";
    TEXT_PRIMARY = "#F5F5F5";
    TEXT_INVERSE = "#17171A";
    TEXT_OUT_SUBTLE = "#5D5D64";
    TEXT_MUTED = "#8E8E93";
    TEXT_FAINT = "#626268";
    SEPARATOR = "#28282D";
    HAIRLINE = "#232328";
    CODE_BG = "#17171A";
    CODE_BG_OUT = "#E4E4E8";
    LINK_IN = "#FF8A5C";
    LINK_OUT = "#C64716";
    SPOILER_BG = "#55555C";
    SPOILER_BG_OUT = "#C9C9CF";
    SUCCESS = "#73C991";
    ERROR = "#E06C75";
}

pub static BG_COMPOSER: LazyLock<Color> = LazyLock::new(|| color("#1F1F21"));
pub static REACTION_BG: LazyLock<Color> = LazyLock::new(|| color("#FFFFFF").alpha(0.10));
pub static REACTION_BG_OUT: LazyLock<Color> = LazyLock::new(|| color("#17171A").alpha(0.08));
pub static REACTION_CHOSEN: LazyLock<Color> = LazyLock::new(|| color("#FF6B35").alpha(0.30));
pub static REACTION_CHOSEN_OUT: LazyLock<Color> = LazyLock::new(|| color("#FF6B35").alpha(0.24));

pub const CORNERS_OUT: [f32; 4] = [18.0, 18.0, 18.0, 18.0];
pub const CORNERS_IN: [f32; 4] = [18.0, 18.0, 18.0, 18.0];

pub const TITLE: TextStyle = TextStyle::new(15.0, 650.0);
pub const BODY: TextStyle = TextStyle::new(14.0, 400.0).lh(19.0);
pub const BODY_MEDIUM: TextStyle = TextStyle::new(14.0, 550.0).lh(19.0);
pub const LABEL: TextStyle = TextStyle::new(12.0, 500.0).lh(15.0);
pub const SMALL: TextStyle = TextStyle::new(11.5, 400.0).lh(14.0);
pub const BUTTON: TextStyle = TextStyle::new(14.0, 600.0).lh(18.0);
pub const MONO: TextStyle = TextStyle::new(13.0, 400.0).mono().lh(17.0);
