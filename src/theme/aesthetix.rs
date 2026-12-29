//! Inlined `Aesthetix` trait and built-in theme palettes.
//!
//! Adapted from `egui-aesthetix` (MIT License, Copyright (c) 2023 Matt Williams)
//! so the app stays aligned with the `egui` version provided by `bevy_egui`.

use bevy_egui::egui;

/// Programmatic theme trait that builds a complete [`egui::Style`] from a
/// compact set of semantic colors and spacing values.
pub trait Aesthetix {
    fn name(&self) -> &str;
    fn primary_accent_color_visuals(&self) -> egui::Color32;
    fn secondary_accent_color_visuals(&self) -> egui::Color32;
    fn bg_primary_color_visuals(&self) -> egui::Color32;
    fn bg_secondary_color_visuals(&self) -> egui::Color32;
    fn bg_triage_color_visuals(&self) -> egui::Color32;
    fn bg_auxiliary_color_visuals(&self) -> egui::Color32;
    fn bg_contrast_color_visuals(&self) -> egui::Color32;
    fn fg_primary_text_color_visuals(&self) -> Option<egui::Color32>;
    fn fg_success_text_color_visuals(&self) -> egui::Color32;
    fn fg_warn_text_color_visuals(&self) -> egui::Color32;
    fn fg_error_text_color_visuals(&self) -> egui::Color32;
    fn dark_mode_visuals(&self) -> bool;
    fn margin_style(&self) -> i8;
    fn button_padding(&self) -> egui::Vec2;
    fn item_spacing_style(&self) -> f32;
    fn scroll_bar_width_style(&self) -> f32;
    fn rounding_visuals(&self) -> u8;

    fn spacing_style(&self) -> egui::style::Spacing {
        egui::style::Spacing {
            item_spacing: egui::Vec2 {
                x: self.item_spacing_style(),
                y: self.item_spacing_style(),
            },
            window_margin: egui::Margin {
                left: self.margin_style(),
                right: self.margin_style(),
                top: self.margin_style(),
                bottom: self.margin_style(),
            },
            button_padding: self.button_padding(),
            menu_margin: egui::Margin {
                left: self.margin_style(),
                right: self.margin_style(),
                top: self.margin_style(),
                bottom: self.margin_style(),
            },
            indent: 18.0,
            interact_size: egui::Vec2 { x: 40.0, y: 20.0 },
            slider_width: 100.0,
            combo_width: 100.0,
            text_edit_width: 280.0,
            icon_width: 14.0,
            icon_width_inner: 8.0,
            icon_spacing: 6.0,
            tooltip_width: 600.0,
            indent_ends_with_horizontal_line: false,
            combo_height: 200.0,
            scroll: egui::style::ScrollStyle {
                bar_width: self.scroll_bar_width_style(),
                handle_min_length: 12.0,
                bar_inner_margin: 4.0,
                bar_outer_margin: 0.0,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn interaction_style(&self) -> egui::style::Interaction {
        egui::style::Interaction {
            resize_grab_radius_side: 5.0,
            resize_grab_radius_corner: 10.0,
            show_tooltips_only_when_still: true,
            ..Default::default()
        }
    }

    fn custom_noninteractive_widget_visuals(&self) -> egui::style::WidgetVisuals {
        egui::style::WidgetVisuals {
            bg_fill: self.bg_auxiliary_color_visuals(),
            weak_bg_fill: self.bg_auxiliary_color_visuals(),
            bg_stroke: egui::Stroke {
                width: 1.0,
                color: self.bg_auxiliary_color_visuals(),
            },
            corner_radius: egui::CornerRadius::same(self.rounding_visuals()),
            fg_stroke: egui::Stroke {
                width: 1.0,
                color: self.fg_primary_text_color_visuals().unwrap_or_default(),
            },
            expansion: 0.0,
        }
    }

    fn widget_inactive_visual(&self) -> egui::style::WidgetVisuals {
        egui::style::WidgetVisuals {
            bg_fill: self.bg_auxiliary_color_visuals(),
            weak_bg_fill: self.bg_auxiliary_color_visuals(),
            bg_stroke: egui::Stroke {
                width: 0.0,
                color: egui::Color32::from_rgba_premultiplied(0, 0, 0, 0),
            },
            corner_radius: egui::CornerRadius::same(self.rounding_visuals()),
            fg_stroke: egui::Stroke {
                width: 1.0,
                color: self.fg_primary_text_color_visuals().unwrap_or_default(),
            },
            expansion: 0.0,
        }
    }

    fn widget_hovered_visual(&self) -> egui::style::WidgetVisuals {
        egui::style::WidgetVisuals {
            bg_fill: self.bg_auxiliary_color_visuals(),
            weak_bg_fill: self.bg_auxiliary_color_visuals(),
            bg_stroke: egui::Stroke {
                width: 1.0,
                color: self.bg_triage_color_visuals(),
            },
            corner_radius: egui::CornerRadius::same(self.rounding_visuals()),
            fg_stroke: egui::Stroke {
                width: 1.5,
                color: self.fg_primary_text_color_visuals().unwrap_or_default(),
            },
            expansion: 2.0,
        }
    }

    fn custom_active_widget_visual(&self) -> egui::style::WidgetVisuals {
        egui::style::WidgetVisuals {
            bg_fill: self.bg_primary_color_visuals(),
            weak_bg_fill: self.primary_accent_color_visuals(),
            bg_stroke: egui::Stroke {
                width: 1.0,
                color: self.bg_primary_color_visuals(),
            },
            corner_radius: egui::CornerRadius::same(self.rounding_visuals()),
            fg_stroke: egui::Stroke {
                width: 2.0,
                color: self.fg_primary_text_color_visuals().unwrap_or_default(),
            },
            expansion: 1.0,
        }
    }

    fn custom_open_widget_visual(&self) -> egui::style::WidgetVisuals {
        egui::style::WidgetVisuals {
            bg_fill: self.bg_secondary_color_visuals(),
            weak_bg_fill: self.bg_secondary_color_visuals(),
            bg_stroke: egui::Stroke {
                width: 1.0,
                color: self.bg_triage_color_visuals(),
            },
            corner_radius: egui::CornerRadius::same(self.rounding_visuals()),
            fg_stroke: egui::Stroke {
                width: 1.0,
                color: self.bg_contrast_color_visuals(),
            },
            expansion: 0.0,
        }
    }

    fn custom_selection_visual(&self) -> egui::style::Selection {
        egui::style::Selection {
            bg_fill: self.primary_accent_color_visuals(),
            stroke: egui::Stroke {
                width: 1.0,
                color: self.bg_primary_color_visuals(),
            },
        }
    }

    fn custom_text_styles(&self) -> std::collections::BTreeMap<egui::TextStyle, egui::FontId> {
        use egui::FontFamily::{Monospace, Proportional};
        [
            (
                egui::TextStyle::Small,
                egui::FontId::new(10.0, Proportional),
            ),
            (egui::TextStyle::Body, egui::FontId::new(14.0, Proportional)),
            (
                egui::TextStyle::Button,
                egui::FontId::new(14.0, Proportional),
            ),
            (
                egui::TextStyle::Heading,
                egui::FontId::new(18.0, Proportional),
            ),
            (
                egui::TextStyle::Monospace,
                egui::FontId::new(12.0, Monospace),
            ),
        ]
        .into()
    }

    fn custom_style(&self) -> egui::Style {
        egui::style::Style {
            override_text_style: None,
            override_font_id: None,
            text_styles: self.custom_text_styles(),
            spacing: self.spacing_style(),
            interaction: self.interaction_style(),
            visuals: egui::Visuals {
                dark_mode: self.dark_mode_visuals(),
                override_text_color: None,
                widgets: egui::style::Widgets {
                    noninteractive: self.custom_noninteractive_widget_visuals(),
                    inactive: self.widget_inactive_visual(),
                    hovered: self.widget_hovered_visual(),
                    active: self.custom_active_widget_visual(),
                    open: self.custom_open_widget_visual(),
                },
                selection: self.custom_selection_visual(),
                hyperlink_color: self.bg_contrast_color_visuals(),
                panel_fill: self.bg_primary_color_visuals(),
                faint_bg_color: self.bg_secondary_color_visuals(),
                extreme_bg_color: self.bg_triage_color_visuals(),
                code: egui::CodeVisuals {
                    bg_color: self.bg_auxiliary_color_visuals(),
                    ..Default::default()
                },
                warn_fg_color: self.fg_warn_text_color_visuals(),
                error_fg_color: self.fg_error_text_color_visuals(),
                window_corner_radius: egui::CornerRadius::same(self.rounding_visuals()),
                window_shadow: egui::epaint::Shadow {
                    spread: 32,
                    color: egui::Color32::from_rgba_premultiplied(0, 0, 0, 96),
                    ..Default::default()
                },
                window_fill: self.bg_primary_color_visuals(),
                window_stroke: egui::Stroke {
                    width: 1.0,
                    color: self.bg_contrast_color_visuals(),
                },
                menu_corner_radius: egui::CornerRadius::same(self.rounding_visuals()),
                popup_shadow: egui::epaint::Shadow {
                    spread: 16,
                    color: egui::Color32::from_rgba_premultiplied(19, 18, 18, 96),
                    ..Default::default()
                },
                resize_corner_size: 12.0,
                button_frame: true,
                collapsing_header_frame: true,
                indent_has_left_vline: true,
                striped: true,
                slider_trailing_fill: true,
                ..Default::default()
            },
            animation_time: 0.083_333_336,
            explanation_tooltips: true,
            ..Default::default()
        }
    }
}

pub mod themes {
    use super::Aesthetix;
    use bevy_egui::egui;

    macro_rules! define_palette_theme {
        (
            $struct_name:ident,
            name: $name:literal,
            dark: $dark:expr,
            primary_accent: ($pa_r:expr, $pa_g:expr, $pa_b:expr),
            secondary_accent: ($sa_r:expr, $sa_g:expr, $sa_b:expr),
            bg_primary: ($bp_r:expr, $bp_g:expr, $bp_b:expr),
            bg_secondary: ($bs_r:expr, $bs_g:expr, $bs_b:expr),
            bg_triage: ($bt_r:expr, $bt_g:expr, $bt_b:expr),
            bg_auxiliary: ($ba_r:expr, $ba_g:expr, $ba_b:expr),
            bg_contrast: ($bc_r:expr, $bc_g:expr, $bc_b:expr),
            fg_primary: ($fp_r:expr, $fp_g:expr, $fp_b:expr),
            fg_success: ($fs_r:expr, $fs_g:expr, $fs_b:expr),
            fg_warn: ($fw_r:expr, $fw_g:expr, $fw_b:expr),
            fg_error: ($fe_r:expr, $fe_g:expr, $fe_b:expr),
        ) => {
            pub struct $struct_name;

            impl Aesthetix for $struct_name {
                fn name(&self) -> &'static str {
                    $name
                }
                fn primary_accent_color_visuals(&self) -> egui::Color32 {
                    egui::Color32::from_rgb($pa_r, $pa_g, $pa_b)
                }
                fn secondary_accent_color_visuals(&self) -> egui::Color32 {
                    egui::Color32::from_rgb($sa_r, $sa_g, $sa_b)
                }
                fn bg_primary_color_visuals(&self) -> egui::Color32 {
                    egui::Color32::from_rgb($bp_r, $bp_g, $bp_b)
                }
                fn bg_secondary_color_visuals(&self) -> egui::Color32 {
                    egui::Color32::from_rgb($bs_r, $bs_g, $bs_b)
                }
                fn bg_triage_color_visuals(&self) -> egui::Color32 {
                    egui::Color32::from_rgb($bt_r, $bt_g, $bt_b)
                }
                fn bg_auxiliary_color_visuals(&self) -> egui::Color32 {
                    egui::Color32::from_rgb($ba_r, $ba_g, $ba_b)
                }
                fn bg_contrast_color_visuals(&self) -> egui::Color32 {
                    egui::Color32::from_rgb($bc_r, $bc_g, $bc_b)
                }
                fn fg_primary_text_color_visuals(&self) -> Option<egui::Color32> {
                    Some(egui::Color32::from_rgb($fp_r, $fp_g, $fp_b))
                }
                fn fg_success_text_color_visuals(&self) -> egui::Color32 {
                    egui::Color32::from_rgb($fs_r, $fs_g, $fs_b)
                }
                fn fg_warn_text_color_visuals(&self) -> egui::Color32 {
                    egui::Color32::from_rgb($fw_r, $fw_g, $fw_b)
                }
                fn fg_error_text_color_visuals(&self) -> egui::Color32 {
                    egui::Color32::from_rgb($fe_r, $fe_g, $fe_b)
                }
                fn dark_mode_visuals(&self) -> bool {
                    $dark
                }
                fn margin_style(&self) -> i8 {
                    12
                }
                fn button_padding(&self) -> egui::Vec2 {
                    egui::Vec2 { x: 12.0, y: 10.0 }
                }
                fn item_spacing_style(&self) -> f32 {
                    18.0
                }
                fn scroll_bar_width_style(&self) -> f32 {
                    14.0
                }
                fn rounding_visuals(&self) -> u8 {
                    6
                }
            }
        };
    }

    define_palette_theme!(
        StandardDark,
        name: "Standard Dark",
        dark: true,
        primary_accent: (98, 160, 234),
        secondary_accent: (53, 132, 228),
        bg_primary: (30, 30, 30),
        bg_secondary: (48, 48, 48),
        bg_triage: (40, 40, 40),
        bg_auxiliary: (72, 72, 72),
        bg_contrast: (109, 109, 109),
        fg_primary: (255, 255, 255),
        fg_success: (38, 162, 105),
        fg_warn: (205, 147, 9),
        fg_error: (192, 28, 40),
    );

    define_palette_theme!(
        StandardLight,
        name: "Standard Light",
        dark: false,
        primary_accent: (98, 160, 234),
        secondary_accent: (53, 132, 228),
        bg_primary: (255, 255, 255),
        bg_secondary: (246, 246, 246),
        bg_triage: (222, 221, 221),
        bg_auxiliary: (192, 191, 188),
        bg_contrast: (154, 153, 150),
        fg_primary: (16, 16, 16),
        fg_success: (46, 194, 126),
        fg_warn: (229, 165, 10),
        fg_error: (224, 27, 36),
    );

    define_palette_theme!(
        CarlDark,
        name: "Carl Dark",
        dark: true,
        primary_accent: (135, 169, 241),
        secondary_accent: (56, 114, 238),
        bg_primary: (12, 12, 15),
        bg_secondary: (17, 18, 22),
        bg_triage: (25, 27, 33),
        bg_auxiliary: (72, 72, 72),
        bg_contrast: (109, 109, 109),
        fg_primary: (207, 216, 220),
        fg_success: (42, 172, 170),
        fg_warn: (191, 54, 198),
        fg_error: (255, 55, 102),
    );

    define_palette_theme!(
        NordDark,
        name: "Nord Dark",
        dark: true,
        primary_accent: (94, 129, 172),
        secondary_accent: (129, 161, 193),
        bg_primary: (46, 52, 64),
        bg_secondary: (59, 66, 82),
        bg_triage: (59, 66, 82),
        bg_auxiliary: (59, 66, 82),
        bg_contrast: (59, 66, 82),
        fg_primary: (216, 222, 233),
        fg_success: (80, 250, 123),
        fg_warn: (255, 215, 64),
        fg_error: (255, 121, 121),
    );

    define_palette_theme!(
        NordLight,
        name: "Nord Light",
        dark: false,
        primary_accent: (104, 161, 210),
        secondary_accent: (129, 161, 193),
        bg_primary: (216, 222, 233),
        bg_secondary: (229, 233, 240),
        bg_triage: (255, 255, 255),
        bg_auxiliary: (206, 212, 224),
        bg_contrast: (180, 186, 189),
        fg_primary: (0, 0, 0),
        fg_success: (82, 163, 137),
        fg_warn: (255, 179, 71),
        fg_error: (228, 97, 107),
    );

    define_palette_theme!(
        TokyoNightStorm,
        name: "Tokyo Night Storm",
        dark: true,
        primary_accent: (138, 171, 244),
        secondary_accent: (97, 175, 239),
        bg_primary: (23, 24, 38),
        bg_secondary: (31, 31, 51),
        bg_triage: (33, 35, 53),
        bg_auxiliary: (27, 29, 45),
        bg_contrast: (42, 42, 68),
        fg_primary: (204, 204, 204),
        fg_success: (86, 209, 123),
        fg_warn: (255, 161, 90),
        fg_error: (255, 121, 121),
    );
}
