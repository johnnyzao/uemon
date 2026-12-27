use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayStatus {
    Idle,
    Cpp,
    Shaders,
    Error,
    Done,
}

pub struct TrayController {
    tray: TrayIcon,
    icons: TrayIconSet,
    current_status: TrayStatus,
    pub id_toggle: MenuId,
    pub id_pill: MenuId,
    pub id_auto_pill: MenuId,
    pub id_autostart: MenuId,
    pub id_demo: MenuId,
    pub id_quit: MenuId,
    pub item_auto_pill: CheckMenuItem,
    pub item_autostart: CheckMenuItem,
}

struct TrayIconSet {
    idle: Icon,
    cpp: Icon,
    shaders: Icon,
    error: Icon,
    done: Icon,
}

pub enum TrayAction {
    ToggleWindow,
    TogglePill,
    ToggleAutoPill,
    ToggleAutostart,
    ToggleDemo,
    Quit,
}

impl TrayController {
    pub fn new(
        base_rgba: &[u8],
        width: u32,
        height: u32,
        auto_pill: bool,
        autostart: bool,
    ) -> Option<Self> {
        let icons = TrayIconSet {
            idle: Icon::from_rgba(base_rgba.to_vec(), width, height).ok()?,
            cpp: make_badged_icon(base_rgba, width, height, [56, 189, 248])?,
            shaders: make_badged_icon(base_rgba, width, height, [251, 191, 36])?,
            error: make_badged_icon(base_rgba, width, height, [248, 113, 113])?,
            done: make_badged_icon(base_rgba, width, height, [52, 211, 153])?,
        };

        let menu = Menu::new();
        let item_toggle = MenuItem::new("Mostrar / Esconder UEMon", true, None);
        let item_pill = MenuItem::new("Alternar Modo Cápsula", true, None);
        let item_auto_pill = CheckMenuItem::new("Auto-Cápsula ao compilar", true, auto_pill, None);
        let item_autostart = CheckMenuItem::new("Arrancar com o Windows", true, autostart, None);
        let item_demo = MenuItem::new("Alternar Modo Demo", true, None);
        let item_quit = MenuItem::new("Sair", true, None);

        let id_toggle = item_toggle.id().clone();
        let id_pill = item_pill.id().clone();
        let id_auto_pill = item_auto_pill.id().clone();
        let id_autostart = item_autostart.id().clone();
        let id_demo = item_demo.id().clone();
        let id_quit = item_quit.id().clone();

        let _ = menu.append(&item_toggle);
        let _ = menu.append(&item_pill);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&item_auto_pill);
        let _ = menu.append(&item_autostart);
        let _ = menu.append(&item_demo);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&item_quit);

        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("UEMon — Unreal Engine Build Monitor")
            .with_icon(icons.idle.clone())
            .build()
            .ok()?;

        Some(Self {
            tray,
            icons,
            current_status: TrayStatus::Idle,
            id_toggle,
            id_pill,
            id_auto_pill,
            id_autostart,
            id_demo,
            id_quit,
            item_auto_pill,
            item_autostart,
        })
    }

    pub fn set_tooltip(&self, text: &str) {
        let _ = self.tray.set_tooltip(Some(text));
    }

    pub fn set_status(&mut self, status: TrayStatus) {
        if self.current_status == status {
            return;
        }
        self.current_status = status;
        let icon = match status {
            TrayStatus::Idle => self.icons.idle.clone(),
            TrayStatus::Cpp => self.icons.cpp.clone(),
            TrayStatus::Shaders => self.icons.shaders.clone(),
            TrayStatus::Error => self.icons.error.clone(),
            TrayStatus::Done => self.icons.done.clone(),
        };
        let _ = self.tray.set_icon(Some(icon));
    }

    pub fn sync_checks(&self, auto_pill: bool, autostart: bool) {
        self.item_auto_pill.set_checked(auto_pill);
        self.item_autostart.set_checked(autostart);
    }

    pub fn poll_action(&self) -> Option<TrayAction> {
        if let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == self.id_toggle {
                return Some(TrayAction::ToggleWindow);
            }
            if event.id == self.id_pill {
                return Some(TrayAction::TogglePill);
            }
            if event.id == self.id_auto_pill {
                return Some(TrayAction::ToggleAutoPill);
            }
            if event.id == self.id_autostart {
                return Some(TrayAction::ToggleAutostart);
            }
            if event.id == self.id_demo {
                return Some(TrayAction::ToggleDemo);
            }
            if event.id == self.id_quit {
                return Some(TrayAction::Quit);
            }
        }
        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = ev
            {
                return Some(TrayAction::ToggleWindow);
            }
        }
        None
    }
}

/// Stamps a crisp circular status dot with a dark halo on the bottom-right corner
/// of the 64x64 tray icon so the build state is readable directly on the taskbar.
fn make_badged_icon(base: &[u8], width: u32, height: u32, rgb: [u8; 3]) -> Option<Icon> {
    let mut rgba = base.to_vec();
    let cx = (width as f32) * 0.76;
    let cy = (height as f32) * 0.76;
    let outer_r = (width as f32) * 0.22;
    let inner_r = (width as f32) * 0.16;

    for y in 0..height {
        for x in 0..width {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist <= outer_r {
                let idx = ((y * width + x) * 4) as usize;
                if dist <= inner_r {
                    rgba[idx] = rgb[0];
                    rgba[idx + 1] = rgb[1];
                    rgba[idx + 2] = rgb[2];
                    rgba[idx + 3] = 255;
                } else {
                    rgba[idx] = 13;
                    rgba[idx + 1] = 15;
                    rgba[idx + 2] = 20;
                    rgba[idx + 3] = 255;
                }
            }
        }
    }

    Icon::from_rgba(rgba, width, height).ok()
}
