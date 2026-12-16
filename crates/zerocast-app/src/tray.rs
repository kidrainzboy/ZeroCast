use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder,
    menu::{Menu, MenuEvent, MenuId, MenuItem},
};

use crate::i18n::{Language, tr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Show,
    Quit,
}

pub struct SystemTrayState {
    tray: TrayIcon,
    show_item: MenuItem,
    quit_item: MenuItem,
    show_id: MenuId,
    quit_id: MenuId,
}

impl SystemTrayState {
    pub fn create(lang: Language) -> anyhow::Result<Self> {
        let s = tr(lang);
        let menu = Menu::new();
        let show_item = MenuItem::new(s.tray_show, true, None);
        let quit_item = MenuItem::new(s.tray_quit, true, None);
        let show_id = show_item.id().clone();
        let quit_id = quit_item.id().clone();
        menu.append(&show_item)?;
        menu.append(&quit_item)?;

        let icon = build_rgba_icon()?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip(s.tray_tooltip)
            .with_icon(icon)
            .build()?;

        Ok(Self {
            tray,
            show_item,
            quit_item,
            show_id,
            quit_id,
        })
    }

    pub fn set_language(&self, lang: Language) {
        let s = tr(lang);
        self.show_item.set_text(s.tray_show);
        self.quit_item.set_text(s.tray_quit);
        let _ = self.tray.set_tooltip(Some(s.tray_tooltip));
    }

    pub fn poll_action(&self) -> Option<TrayAction> {
        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            if ev.id == self.show_id {
                return Some(TrayAction::Show);
            }
            if ev.id == self.quit_id {
                return Some(TrayAction::Quit);
            }
        }
        None
    }
}

fn build_rgba_icon() -> anyhow::Result<Icon> {
    let w = 32u32;
    let h = 32u32;
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            let border = x < 2 || x >= w - 2 || y < 2 || y >= h - 2;
            let top_bar = (8..=10).contains(&y) && (8..=23).contains(&x);
            let bot_bar = (21..=23).contains(&y) && (8..=23).contains(&x);
            let diag = (10..=21).contains(&y) && (22 - (y - 9) * 14 / 12).abs_diff(x) <= 1;
            let (r, g, b, a) = if border {
                (56, 189, 248, 255)
            } else if top_bar || bot_bar || diag {
                (56, 189, 248, 255)
            } else {
                (14, 21, 36, 255)
            };
            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = a;
        }
    }
    Ok(Icon::from_rgba(rgba, w, h)?)
}
