use std::sync::{Arc, OnceLock};

use egui::{FontData, FontDefinitions, FontFamily};
use shadcn_egui::color::oklch_to_srgb;
use shadcn_egui::components::badge::BadgeVariant;
use shadcn_egui::components::button::ButtonVariant;
use shadcn_egui::components::item::ItemVariant;
use shadcn_egui::style::{AppVariant, Paint, Role, Rule, State, Weight, When};
use shadcn_egui::{BaseColor, IconLibrary, Preset, RadiusChoice, StyleName, ThemeColor};

use crate::settings::ThemeMode;

pub const ROLE_SUCCESS: Role = Role::custom("success");
pub const ROLE_WARNING: Role = Role::custom("warning");
pub const ROLE_BRAND_ACCENT: Role = Role::custom("brand-accent");

pub const BADGE_SUCCESS: AppVariant<BadgeVariant> = BadgeVariant::app("success");
pub const BADGE_WARNING: AppVariant<BadgeVariant> = BadgeVariant::app("warning");
pub const BADGE_TELEMETRY: AppVariant<BadgeVariant> = BadgeVariant::app("telemetry");
pub const DANGER_OUTLINE: AppVariant<ButtonVariant> = ButtonVariant::app("danger-outline");
pub const NAV_ITEM: AppVariant<ItemVariant> = ItemVariant::app("nav-item");

static SEGOE_FONT_BYTES: OnceLock<Option<Vec<u8>>> = OnceLock::new();
static MONO_FONT_BYTES: OnceLock<Option<Vec<u8>>> = OnceLock::new();

fn read_first_existing_font(paths: &[&str]) -> Option<Vec<u8>> {
    paths.iter().find_map(|p| std::fs::read(p).ok())
}

/// Builds and applies the ZeroCast `shadcn-egui` theme and Vietnamese-capable fonts ONCE per context.
pub fn setup_theme(ctx: &egui::Context, mode: ThemeMode) {
    let mut fonts = FontDefinitions::default();
    if let Some(bytes) = SEGOE_FONT_BYTES.get_or_init(|| {
        read_first_existing_font(&[
            r"C:\Windows\Fonts\SegUIVar.ttf",
            r"C:\Windows\Fonts\segoeui.ttf",
        ])
    }) {
        fonts
            .font_data
            .insert("segoe-ui".into(), Arc::new(FontData::from_owned(bytes.clone())));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "segoe-ui".into());
    }
    if let Some(bytes) = MONO_FONT_BYTES.get_or_init(|| {
        read_first_existing_font(&[
            r"C:\Windows\Fonts\CascadiaMono.ttf",
            r"C:\Windows\Fonts\consola.ttf",
        ])
    }) {
        fonts
            .font_data
            .insert("consolas".into(), Arc::new(FontData::from_owned(bytes.clone())));
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .insert(0, "consolas".into());
    }

    Preset::default()
        .style(StyleName::Nova)
        .base_color(BaseColor::Zinc)
        .theme_color(ThemeColor::Sky)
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
        .color(
            ROLE_BRAND_ACCENT,
            oklch_to_srgb(0.68, 0.13, 206.0),
            oklch_to_srgb(0.80, 0.13, 206.0),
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
        .variant(BADGE_TELEMETRY, BadgeVariant::Secondary, |r, _| {
            r.badge.bg.set(Paint::Role(ROLE_BRAND_ACCENT, 0.14));
            r.badge.text.set(Paint::Role(ROLE_BRAND_ACCENT, 1.0));
            r.badge
                .border_color
                .set(Paint::Role(ROLE_BRAND_ACCENT, 0.35));
        })
        .variant(DANGER_OUTLINE, ButtonVariant::Outline, |r, _| {
            r.button.recolor(Role::Foreground, Role::Destructive);
        })
        .variant(NAV_ITEM, ItemVariant::Default, |r, _| {
            r.item.bg.on(State::HOVER, Paint::Role(Role::Accent, 1.0));
            r.item.bg.rules.push(Rule::important(
                When::all(State::SELECTED),
                Paint::Role(Role::Secondary, 1.0),
            ));
            r.item.text.set(Paint::Role(Role::MutedForeground, 1.0));
            r.item
                .text
                .on(State::HOVER, Paint::Role(Role::AccentForeground, 1.0));
            r.item.text.rules.push(Rule::important(
                When::all(State::SELECTED),
                Paint::Role(Role::Primary, 1.0),
            ));
            r.item_title
                .text
                .set(Paint::Role(Role::MutedForeground, 1.0));
            r.item_title
                .text
                .on(State::HOVER, Paint::Role(Role::AccentForeground, 1.0));
            r.item_title.text.rules.push(Rule::important(
                When::all(State::SELECTED),
                Paint::Role(Role::Foreground, 1.0),
            ));
            r.item_title.weight.set(Weight::Medium);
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
