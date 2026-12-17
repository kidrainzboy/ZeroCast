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
    server_online: bool,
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

        let icon = Icon::from_rgba(crate::brand::render_app_icon_rgba(32, false), 32, 32)?;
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
            server_online: false,
        })
    }

    pub fn set_server_online(&mut self, online: bool) {
        if self.server_online == online {
            return;
        }
        self.server_online = online;
        if let Ok(icon) = Icon::from_rgba(crate::brand::render_app_icon_rgba(32, online), 32, 32) {
            let _ = self.tray.set_icon(Some(icon));
        }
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
