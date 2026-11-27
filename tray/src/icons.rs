//! Status icons (drawn by `agent_common::icon`).

use agent_common::icon;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warning,
    Error,
    Running,
    Inactive,
}

impl Level {
    pub fn rgb(self) -> [u8; 3] {
        match self {
            Level::Ok => [79, 178, 110],
            Level::Warning => [208, 154, 58],
            Level::Error => [229, 84, 75],
            Level::Running => icon::BRAND_RGB,
            Level::Inactive => [107, 108, 115],
        }
    }
}

pub fn tray_icon(level: Level) -> tray_icon::Icon {
    tray_icon::Icon::from_rgba(icon::render(level.rgb(), 32), 32, 32).expect("valid icon")
}

pub fn window_icon() -> eframe::egui::IconData {
    eframe::egui::IconData { rgba: icon::render(icon::BRAND_RGB, 64), width: 64, height: 64 }
}
