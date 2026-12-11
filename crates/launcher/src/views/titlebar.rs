//! The window controls where the system draws none: Windows, and Wayland
//! compositors without server-side decorations (GNOME).

use gpui::{Context, Div, Window, prelude::*};
#[cfg(target_os = "linux")]
use gpui::{CursorStyle, Decorations, MouseButton, ResizeEdge};
#[cfg(not(target_os = "linux"))]
use gpui::WindowControlArea;
#[cfg(not(target_os = "macos"))]
use gpui::{div, px};

use crate::app::Root;
#[cfg(target_os = "linux")]
use crate::assets::icon;
#[cfg(not(target_os = "macos"))]
use crate::theme::{HEADER_H, Theme};
#[cfg(target_os = "linux")]
use crate::ui::icon_el;

pub const CAPTION_BUTTON_W: f32 = 36.;

pub fn has_caption_buttons(window: &Window) -> bool {
    #[cfg(target_os = "linux")]
    return matches!(window.window_decorations(), Decorations::Client { .. });
    #[cfg(not(target_os = "linux"))]
    {
        let _ = window;
        cfg!(windows)
    }
}

pub fn make_draggable(header: Div, window: &Window, cx: &mut Context<Root>) -> Div {
    #[cfg(target_os = "linux")]
    return header.when(has_caption_buttons(window), |d| {
        d.on_mouse_down(MouseButton::Left, cx.listener(|this, event: &gpui::MouseDownEvent, window, _| {
            if event.click_count == 2 {
                window.zoom_window();
            } else {
                this.header_pressed = true;
            }
        }))
        .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, _| this.header_pressed = false))
        // The compositor takes the pointer over, so a move on the press would eat clicks
        .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, window, _| {
            if std::mem::take(&mut this.header_pressed) && event.dragging() {
                window.start_window_move();
            }
        }))
    });
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (window, cx);
        header.window_control_area(WindowControlArea::Drag)
    }
}

/// GPUI draws no window buttons over a transparent title bar on Windows
#[cfg(windows)]
pub fn render_caption_buttons(theme: &Theme, window: &Window) -> impl IntoElement + use<> {
    let (hover, close_hover) = (theme.element_hover, gpui::rgb(0xe81120));
    div().absolute().top_0().right_0().flex().h(px(HEADER_H)).font_family("Segoe MDL2 Assets").text_size(px(10.)).text_color(theme.text).children(
        [
            ("minimize", "\u{e921}", WindowControlArea::Min),
            ("maximize", if window.is_maximized() { "\u{e923}" } else { "\u{e922}" }, WindowControlArea::Max),
            ("close", "\u{e8bb}", WindowControlArea::Close),
        ]
        .map(|(id, glyph, area)| {
            let is_close = area == WindowControlArea::Close;
            div()
                .id(id)
                .flex()
                .items_center()
                .justify_center()
                .w(px(CAPTION_BUTTON_W))
                .h_full()
                .occlude()
                .hover(move |s| if is_close { s.bg(close_hover).text_color(gpui::white()) } else { s.bg(hover) })
                .window_control_area(area)
                .child(glyph)
        }),
    )
}

#[cfg(target_os = "linux")]
pub fn render_caption_buttons(theme: &Theme, cx: &mut Context<Root>) -> impl IntoElement + use<> {
    let (hover, close_hover, color) = (theme.element_hover, gpui::rgb(0xe81120), theme.text);
    div().absolute().top_0().right_0().flex().h(px(HEADER_H)).children([("minimize", icon::MINUS), ("maximize", icon::SQUARE), ("close", icon::X)].map(|(id, glyph)| {
        div()
            .id(id)
            .flex()
            .items_center()
            .justify_center()
            .w(px(CAPTION_BUTTON_W))
            .h_full()
            .occlude()
            .hover(move |s| s.bg(if id == "close" { close_hover.into() } else { hover }))
            .on_click(cx.listener(move |this, _, window, cx| match id {
                "minimize" => window.minimize_window(),
                "maximize" => window.zoom_window(),
                _ => this.action_quit(&crate::app::Quit, window, cx),
            }))
            .child(icon_el(glyph, 14., color))
    }))
}

#[cfg(target_os = "linux")]
pub fn render_resize_edges() -> impl IntoElement {
    const SIZE: f32 = 6.;
    let edge = |d: Div, edge: ResizeEdge, cursor: CursorStyle| {
        d.absolute().occlude().cursor(cursor).on_mouse_down(MouseButton::Left, move |_, window, _| window.start_window_resize(edge))
    };
    let corner = || div().size(px(SIZE * 2.));
    div().children([
        edge(div().top_0().w_full().h(px(SIZE)), ResizeEdge::Top, CursorStyle::ResizeUpDown),
        edge(div().bottom_0().w_full().h(px(SIZE)), ResizeEdge::Bottom, CursorStyle::ResizeUpDown),
        edge(div().left_0().h_full().w(px(SIZE)), ResizeEdge::Left, CursorStyle::ResizeLeftRight),
        edge(div().right_0().h_full().w(px(SIZE)), ResizeEdge::Right, CursorStyle::ResizeLeftRight),
        edge(corner().top_0().left_0(), ResizeEdge::TopLeft, CursorStyle::ResizeUpLeftDownRight),
        edge(corner().bottom_0().right_0(), ResizeEdge::BottomRight, CursorStyle::ResizeUpLeftDownRight),
        edge(corner().top_0().right_0(), ResizeEdge::TopRight, CursorStyle::ResizeUpRightDownLeft),
        edge(corner().bottom_0().left_0(), ResizeEdge::BottomLeft, CursorStyle::ResizeUpRightDownLeft),
    ])
}
