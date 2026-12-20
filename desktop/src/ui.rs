//! The pieces the pages are made of: icons, buttons, cards, fields, rows.
//! Colors come from `assets/theme.json` (the web page's palette).

use nsh_base::{theme, tooltip};
use nsh_core::element::{ImageSrc, input};
use nsh_core::prelude::*;

use crate::Status;

/// An icon's SVG: 24 x 24, stroked in the element's text color.
pub fn icon_src(name: &str) -> ImageSrc {
    let body = match name {
        "overview" => r#"<rect x="3" y="3" width="7" height="9" rx="1.5"/><rect x="14" y="3" width="7" height="5" rx="1.5"/><rect x="14" y="12" width="7" height="9" rx="1.5"/><rect x="3" y="16" width="7" height="5" rx="1.5"/>"#,
        "activity" => r#"<path d="M22 12h-4l-3 8L9 4l-3 8H2"/>"#,
        "settings" => r#"<path d="M4 6h8M18 6h2M4 12h2M12 12h8M4 18h7M17 18h3"/><circle cx="15" cy="6" r="2.5"/><circle cx="9" cy="12" r="2.5"/><circle cx="14" cy="18" r="2.5"/>"#,
        "folder" => r#"<path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-8l-2.4-2.4A2 2 0 0 0 8.2 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z"/>"#,
        "plus" => r#"<path d="M12 5v14M5 12h14"/>"#,
        "refresh" => r#"<path d="M3 12a9 9 0 0 1 15.700-6L21 8M21 3v5h-5M21 12a9 9 0 0 1-15.700 6L3 16M3 21v-5h5"/>"#,
        "pause" => r#"<path d="M8 5v14M16 5v14"/>"#,
        "play" => r#"<path d="M7 4l12 8-12 8Z"/>"#,
        "check" => r#"<path d="M5 12.500l4.500 4.500L19 7.500"/>"#,
        "up" => r#"<path d="M12 19V5M6 11l6-6 6 6"/>"#,
        "down" => r#"<path d="M12 5v14M6 13l6 6 6-6"/>"#,
        "trash" => r#"<path d="M4 6h16M18 6v13a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2V6M9 6V4a1 1 0 0 1 1-1h4a1 1 0 0 1 1 1v2"/>"#,
        "alert" => r#"<path d="M10.300 4 2.300 18a2 2 0 0 0 1.700 3h16a2 2 0 0 0 1.700-3l-8-14a2 2 0 0 0-3.400 0ZM12 9.500v4M12 17v.1"/>"#,
        "offline" => r#"<path d="M3 3l18 18M6 7.500A6.500 6.500 0 0 0 8.500 19H17M20.500 17A4.500 4.500 0 0 0 17.500 10H16a6.500 6.500 0 0 0-5.500-5"/>"#,
        "skip" => r#"<circle cx="12" cy="12" r="9"/><path d="M8 12h8"/>"#,
        "back" => r#"<path d="M15 5l-7 7 7 7"/>"#,
        "next" => r#"<path d="M9 5l7 7-7 7"/>"#,
        "open" => r#"<path d="M14 4h6v6M20 4l-9 9M18 14v4a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h4"/>"#,
        "clock" => r#"<circle cx="12" cy="12" r="9"/><path d="M12 7v5l3.500 2"/>"#,
        "file" => r#"<path d="M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8ZM14 3v5h5"/>"#,
        "server" => r#"<rect x="3" y="4" width="18" height="7" rx="2"/><rect x="3" y="13" width="18" height="7" rx="2"/><path d="M7 7.500v.1M7 16.500v.1"/>"#,
        _ => "",
    };
    ImageSrc::svg_markup(&format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">{body}</svg>"#
    ))
}

pub fn icon(name: &'static str, size: f32) -> impl IntoElement + Styled {
    svg(icon_src(name)).w(px(size)).h(px(size)).flex_shrink_0()
}

/// Tide's mark, as in `assets/tide.png`.
pub fn logo(size: f32) -> impl IntoElement {
    svg(ImageSrc::svg_markup(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="256" height="256" viewBox="0 0 256 256"><rect width="256" height="256" rx="58" fill="#2563eb"/><path d="M40 96C70 70 92 70 128 96s62 26 88 0" fill="none" stroke="#fff" stroke-width="19" stroke-linecap="round"/><path d="M40 150c30-26 52-26 88 0s62 26 88 0v54a10 10 0 0 1-10 10H50a10 10 0 0 1-10-10Z" fill="#fff"/></svg>"##,
    ))
    .w(px(size))
    .h(px(size))
    .flex_shrink_0()
}

pub fn muted() -> AdaptiveColor {
    theme().muted_foreground
}

pub fn named(color: &str) -> AdaptiveColor {
    theme().color(color).unwrap_or_else(|| theme().foreground)
}

pub fn status_color(s: Status) -> AdaptiveColor {
    match s {
        Status::Idle => named("success"),
        Status::Syncing => theme().primary,
        Status::Offline | Status::Error => theme().destructive,
        Status::Starting | Status::Paused => muted(),
    }
}

pub fn status_icon(s: Status) -> &'static str {
    match s {
        Status::Idle => "check",
        Status::Syncing | Status::Starting => "refresh",
        Status::Paused => "pause",
        Status::Offline => "offline",
        Status::Error => "alert",
    }
}

/// A round, tinted badge with the status's icon, turning while it syncs.
pub fn status_badge(status: impl Fn() -> Status + Copy + 'static, size: f32) -> impl IntoElement {
    let glyph = size * 0.5;
    view()
        .w(px(size))
        .h(px(size))
        .flex_shrink_0()
        .rounded(px(size / 2.0))
        .items_center()
        .justify_center()
        .bg(move || status_color(status()).opacity(0.13))
        .child(
            when(move || status() == Status::Syncing, move || {
                icon("refresh", glyph).text_color(move || theme().primary).animate_spin()
            })
            .otherwise(move || {
                svg(move || icon_src(status_icon(status())))
                    .w(px(glyph))
                    .h(px(glyph))
                    .text_color(move || status_color(status()))
            }),
        )
}

pub fn status_dot(status: impl Fn() -> Status + 'static) -> impl IntoElement {
    view().w(px(8.0)).h(px(8.0)).flex_shrink_0().rounded(px(4.0)).bg(move || status_color(status()))
}

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Primary,
    Secondary,
    Danger,
}

impl Kind {
    fn bg(self) -> AdaptiveColor {
        match self {
            Kind::Primary => theme().primary,
            Kind::Secondary => theme().secondary,
            Kind::Danger => theme().destructive.opacity(0.12),
        }
    }
    fn fg(self) -> AdaptiveColor {
        match self {
            Kind::Primary => theme().primary_foreground,
            Kind::Secondary => theme().secondary_foreground,
            Kind::Danger => theme().destructive,
        }
    }
}

/// A button; `glyph` is an icon's name, "" for none.
pub fn button(
    kind: Kind,
    glyph: &'static str,
    label: impl IntoReactive<SharedString>,
    on_press: impl Fn() + 'static,
) -> View {
    view()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .h(px(34.0))
        .px(px(14.0))
        .flex_shrink_0()
        .rounded(px(8.0))
        .cursor_pointer()
        .bg(move || kind.bg())
        .hover(|s| s.opacity(0.88))
        .active(|s| s.opacity(0.72))
        .on_press(on_press)
        .when(!glyph.is_empty(), |v| v.child(icon(glyph, 15.0).text_color(move || kind.fg())))
        .child(text(label).text_size(px(13.0)).font_weight(FontWeight::MEDIUM).text_color(move || kind.fg()))
}

/// A square button of one icon; `label` names it (tooltip, screen readers).
pub fn icon_button(glyph: &'static str, label: &'static str, on_press: impl Fn() + 'static) -> View {
    view()
        .w(px(28.0))
        .h(px(28.0))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded(px(7.0))
        .cursor_pointer()
        .hover(|s| s.bg(theme().sidebar_accent))
        .active(|s| s.opacity(0.7))
        .label(label)
        .tooltip(
            tooltip()
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(6.0))
                .bg(move || theme().foreground)
                .child(text(label).text_size(px(12.0)).text_color(move || theme().background)),
        )
        .on_press(on_press)
        .child(icon(glyph, 15.0).text_color(muted))
}

pub fn card() -> View {
    view().rounded(px(12.0)).border_1().border_color(move || theme().border).bg(move || theme().card)
}

/// A progress bar, `part` of it (0 to 1) filled.
pub fn bar(part: impl Fn() -> f32 + 'static) -> impl IntoElement {
    view().h(px(6.0)).flex_shrink_0().rounded(px(3.0)).overflow_hidden().bg(move || theme().secondary).child(
        view().h(px(6.0)).w(move || relative(part())).rounded(px(3.0)).bg(move || theme().primary),
    )
}

pub fn divider() -> impl IntoElement {
    view().h(px(1.0)).flex_shrink_0().bg(move || theme().border)
}

pub fn section(title: &'static str) -> impl IntoElement {
    text(title).text_size(px(14.0)).font_weight(FontWeight::SEMIBOLD)
}

pub fn hint(t: impl IntoReactive<SharedString>) -> Text {
    text(t).text_size(px(12.0)).line_height(px(18.0)).text_color(muted)
}

/// A titled group of a page: its heading, a line about it, its content.
pub fn group(title: &'static str, about: &'static str, content: impl IntoElement) -> impl IntoElement {
    view()
        .gap(px(10.0))
        .child(view().gap(px(2.0)).child(section(title)).when(!about.is_empty(), |v| v.child(hint(about))))
        .child(content)
}

pub fn field(label: &'static str, input_el: impl IntoElement) -> impl IntoElement {
    view()
        .gap(px(6.0))
        .child(text(label).text_size(px(13.0)).font_weight(FontWeight::MEDIUM))
        .child(input_el)
}

pub fn text_input(value: Signal<String>, placeholder: &'static str, masked: bool) -> impl IntoElement {
    input()
        .value(move || value.get())
        .placeholder(placeholder)
        .masked(masked)
        .on_change(move |t: &str| value.set(t.to_string()))
        .text_size(px(13.0))
        .h(px(36.0))
        .px(px(12.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(move || theme().input)
        .bg(move || theme().background)
        .focus(|s| s.border_color(theme().ring))
}

/// What went wrong, in a tinted bar; nothing while `message` is empty.
pub fn banner(message: impl Fn() -> String + Copy + 'static) -> impl IntoElement {
    when(move || !message().is_empty(), move || {
        view()
            .flex_row()
            .gap(px(10.0))
            .px(px(14.0))
            .py(px(10.0))
            .flex_shrink_0()
            .rounded(px(10.0))
            .bg(move || theme().destructive.opacity(0.1))
            .child(icon("alert", 16.0).text_color(move || theme().destructive))
            .child(
                text(message)
                    .flex_1()
                    .text_size(px(13.0))
                    .line_height(px(18.0))
                    .number_of_lines(6)
                    .text_color(move || theme().destructive),
            )
    })
}

/// A labelled on/off switch; pressing anywhere on the row toggles it.
pub fn switch_row(
    label: &'static str,
    about: &'static str,
    value: Signal<bool>,
    on_toggle: impl Fn() + 'static,
) -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .gap(px(16.0))
        .px(px(16.0))
        .py(px(13.0))
        .cursor_pointer()
        .role(AccessibilityRole::Switch)
        .label(label)
        .accessibility_state(move || AccessibilityState {
            checked: Some(if value.get() { nsh_core::Checked::True } else { nsh_core::Checked::False }),
            ..AccessibilityState::default()
        })
        .on_press(on_toggle)
        .child(
            view()
                .flex_1()
                .gap(px(2.0))
                .child(text(label).text_size(px(13.0)).font_weight(FontWeight::MEDIUM))
                .child(hint(about)),
        )
        .child(
            view()
                .w(px(38.0))
                .h(px(22.0))
                .flex_shrink_0()
                .rounded(px(11.0))
                .p(px(3.0))
                .flex_row()
                .bg(move || if value.get() { theme().primary } else { muted().opacity(0.45) })
                .child(when(move || value.get(), || view().flex_1()))
                .child(view().w(px(16.0)).h(px(16.0)).rounded(px(8.0)).bg(rgb(0xffffff))),
        )
}

/// One of a few choices side by side, the chosen one raised.
pub fn segment(label: &'static str, chosen: impl Fn() -> bool + Copy + 'static, on_press: impl Fn() + 'static) -> View {
    view()
        .items_center()
        .justify_center()
        .h(px(28.0))
        .px(px(14.0))
        .rounded(px(6.0))
        .cursor_pointer()
        .bg(move || if chosen() { theme().background } else { theme().secondary })
        .on_press(on_press)
        .child(
            text(label)
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(move || if chosen() { theme().foreground } else { muted() }),
        )
}

pub fn segments() -> View {
    view().flex_row().gap(px(2.0)).p(px(3.0)).rounded(px(8.0)).bg(move || theme().secondary)
}
