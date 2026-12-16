use std::sync::Arc;

use egui::{FontData, FontDefinitions, FontFamily};
use shadcn_egui::color::oklch_to_srgb;
use shadcn_egui::components::badge::BadgeVariant;
use shadcn_egui::components::button::ButtonVariant;
use shadcn_egui::style::{AppVariant, Paint, Role};
use shadcn_egui::{BaseColor, IconLibrary, Preset, RadiusChoice, StyleName, ThemeColor};

use crate::settings::ThemeMode;

pub const ROLE_SUCCESS: Role = Role::custom("success");
pub const ROLE_WARNING: Role = Role::custom("warning");

pub const BADGE_SUCCESS: AppVariant<BadgeVariant> = BadgeVariant::app("success");
pub const BADGE_WARNING: AppVariant<BadgeVariant> = BadgeVariant::app("warning");
pub const DANGER_OUTLINE: AppVariant<ButtonVariant> = ButtonVariant::app("danger-outline");

/// Builds and applies the ZeroCast `shadcn-egui` theme and Vietnamese-capable fonts ONCE per context.
pub fn setup_theme(ctx: &egui::Context, mode: ThemeMode) {
    let mut fonts = FontDefinitions::default();
    if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\segoeui.ttf") {
        fonts
            .font_data
            .insert("segoe-ui".into(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .push("segoe-ui".into());
    }
    if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\consola.ttf") {
        fonts
            .font_data
            .insert("consolas".into(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .push("consolas".into());
    }

    Preset::default()
        .style(StyleName::Nova)
        .base_color(BaseColor::Zinc)
        .theme_color(ThemeColor::Blue)
        .icons(IconLibrary::Lucide)
        .radius(RadiusChoice::Medium)
        .theme()
        .color(
            ROLE_SUCCESS,
            oklch_to_srgb(0.54, 0.16, 148.0),
            oklch_to_srgb(0.70, 0.16, 148.0),
        )
        .color(
            ROLE_WARNING,
            oklch_to_srgb(0.60, 0.16, 72.0),
            oklch_to_srgb(0.76, 0.15, 72.0),
        )
        .variant(BADGE_SUCCESS, BadgeVariant::Secondary, |r, _| {
            r.badge.bg.set(Paint::Role(ROLE_SUCCESS, 0.16));
            r.badge.text.set(Paint::Role(ROLE_SUCCESS, 1.0));
            r.badge.border_color.set(Paint::Role(ROLE_SUCCESS, 0.35));
        })
        .variant(BADGE_WARNING, BadgeVariant::Secondary, |r, _| {
            r.badge.bg.set(Paint::Role(ROLE_WARNING, 0.16));
            r.badge.text.set(Paint::Role(ROLE_WARNING, 1.0));
            r.badge.border_color.set(Paint::Role(ROLE_WARNING, 0.35));
        })
        .variant(DANGER_OUTLINE, ButtonVariant::Outline, |r, _| {
            r.button.recolor(Role::Foreground, Role::Destructive);
        })
        .apply_with_fonts(ctx, fonts);

    ctx.all_styles_mut(|s| s.interaction.selectable_labels = false);
    apply_theme_mode(ctx, mode);
}

/// Switches Light / Dark / System mode without rebuilding or reapplying the theme.
pub fn apply_theme_mode(ctx: &egui::Context, mode: ThemeMode) {
    match mode {
        ThemeMode::Dark => ctx.set_theme(egui::Theme::Dark),
        ThemeMode::Light => ctx.set_theme(egui::Theme::Light),
        ThemeMode::System => ctx.set_theme(egui::ThemePreference::System),
    }
}
