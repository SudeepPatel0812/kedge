//! kedge's palette: a harbour at work. Painted steel deck, dock-safety
//! yellow for actions and kedge's own footprint, plain status colours.

use gpui::{App, Hsla, rgb};
use std::borrow::Cow;
use gpui_component::{Theme, ThemeMode};

pub const DECK: u32 = 0x1E2B35; // page
pub const HULL: u32 = 0x253641; // raised surfaces
pub const RIB: u32 = 0x34495A; // borders and rules
pub const INK: u32 = 0x16212A; // wells: logs, inputs
pub const FOG: u32 = 0xE4EAEE; // primary text
pub const MIST: u32 = 0x93A4B2; // secondary text
pub const HAZARD: u32 = 0xF2C230; // primary actions, kedge's overhead
pub const GO: u32 = 0x5DBB8A; // running
pub const HALT: u32 = 0xE26D5A; // failed / destructive

pub fn c(hex: u32) -> Hsla {
    rgb(hex).into()
}

/// Roboto, bundled so the app looks the same on every system. SIL Open Font
/// License; see assets/fonts/LICENSE-Roboto.txt.
const ROBOTO: [&[u8]; 4] = [
    include_bytes!("../assets/fonts/Roboto-400.ttf"),
    include_bytes!("../assets/fonts/Roboto-500.ttf"),
    include_bytes!("../assets/fonts/Roboto-600.ttf"),
    include_bytes!("../assets/fonts/Roboto-700.ttf"),
];

pub fn apply(cx: &mut App) {
    let fonts = ROBOTO.iter().map(|f| Cow::Borrowed(*f)).collect();
    if let Err(e) = cx.text_system().add_fonts(fonts) {
        eprintln!("kedge-desktop: couldn't load Roboto, using the system font: {e}");
    }
    Theme::change(ThemeMode::Dark, None, cx);
    let theme = Theme::global_mut(cx);
    theme.font_family = "Roboto".into();
    let k = &mut theme.colors;
    k.background = c(DECK);
    k.foreground = c(FOG);
    k.border = c(RIB);
    k.input = c(RIB);
    k.ring = c(HAZARD);
    k.caret = c(HAZARD);
    k.selection = c(HAZARD).opacity(0.3);
    k.primary = c(HAZARD);
    k.primary_hover = c(0xF7D35C);
    k.primary_active = c(0xE0B228);
    k.primary_foreground = c(DECK);
    k.secondary = c(HULL);
    k.secondary_hover = c(RIB);
    k.secondary_active = c(RIB);
    k.secondary_foreground = c(FOG);
    k.muted = c(HULL);
    k.muted_foreground = c(MIST);
    k.accent = c(RIB);
    k.accent_foreground = c(FOG);
    k.danger = c(HALT);
    k.danger_hover = c(0xEA8574);
    k.danger_active = c(0xD45A47);
    k.danger_foreground = c(0xFFFFFF);
    k.popover = c(HULL);
    k.popover_foreground = c(FOG);
    k.tab_bar = c(HULL);
    k.tab = c(HULL);
    k.tab_active = c(HULL);
    k.tab_foreground = c(MIST);
    k.tab_active_foreground = c(FOG);
    k.scrollbar_thumb = c(RIB);
    k.scrollbar_thumb_hover = c(MIST);
    k.title_bar = c(DECK);
    k.title_bar_border = c(RIB);
}
