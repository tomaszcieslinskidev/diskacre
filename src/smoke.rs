use gpui::{
    App, Bounds, Context, Div, FocusHandle, KeyDownEvent, Render, Role, Stateful, TitlebarOptions,
    Window, WindowBounds, WindowOptions, div, prelude::*, px, rgb, size,
};
use std::cell::Cell;
use std::process::ExitCode;
use std::rc::Rc;

const BACKGROUND: u32 = 0x101827;
const PANEL: u32 = 0x1b273a;
const COPY: u32 = 0xe9f2fc;
const MUTED: u32 = 0xaebed2;
const BUTTON: u32 = 0x2563eb;
const BUTTON_HOVER: u32 = 0x1d4ed8;
const SELECTED: u32 = 0xffffff;

pub(crate) fn run() -> ExitCode {
    let failed = Rc::new(Cell::new(false));
    let window_failed = failed.clone();
    gpui_platform::application().run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1000.), px(700.)), cx);
        let window = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(600.), px(400.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Smoke canvas".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |window, cx| cx.new(|cx| SmokeView::new(window, cx)),
        );
        cx.spawn(async move |cx| {
            if let Err(error) = window.await {
                eprintln!("GPUI: {error}");
                window_failed.set(true);
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
    if failed.get() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

enum Screen {
    Menu,
    Canvas {
        count: usize,
        hit: Option<usize>,
        clicks: usize,
    },
}

struct SmokeView {
    screen: Screen,
    focus_handle: FocusHandle,
    menu_focus: [FocusHandle; 3],
    back_focus: FocusHandle,
}

impl SmokeView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        let menu_focus = [
            cx.focus_handle().tab_index(1).tab_stop(true),
            cx.focus_handle().tab_index(2).tab_stop(true),
            cx.focus_handle().tab_index(3).tab_stop(true),
        ];
        let back_focus = cx.focus_handle().tab_index(1).tab_stop(true);
        let view = Self {
            screen: Screen::Menu,
            focus_handle,
            menu_focus,
            back_focus,
        };
        window.focus(&view.focus_handle, cx);
        view
    }

    fn open_canvas(&mut self, count: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.screen = Screen::Canvas {
            count,
            hit: None,
            clicks: 0,
        };
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn back_to_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.screen = Screen::Menu;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn hit_tile(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Screen::Canvas { hit, clicks, .. } = &mut self.screen {
            *hit = Some(index);
            *clicks += 1;
            cx.notify();
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let shift = event.keystroke.modifiers.shift;
        if matches!(self.screen, Screen::Menu) {
            if key == "tab" {
                if shift {
                    window.focus_prev(cx);
                } else {
                    window.focus_next(cx);
                }
                cx.notify();
                return;
            }
            let count = match key {
                "1" => Some(500),
                "2" => Some(2_000),
                "3" => Some(5_000),
                "enter" | "space" => [(0usize, 500usize), (1, 2_000), (2, 5_000)]
                    .into_iter()
                    .find(|(index, _)| self.menu_focus[*index].is_focused(window))
                    .map(|(_, count)| count),
                _ => None,
            };
            if let Some(count) = count {
                self.open_canvas(count, window, cx);
            }
        } else {
            match key {
                "escape" => self.back_to_menu(window, cx),
                "tab" => {
                    if shift {
                        window.focus_prev(cx);
                    } else {
                        window.focus_next(cx);
                    }
                    cx.notify();
                }
                "enter" | "space" if self.back_focus.is_focused(window) => {
                    self.back_to_menu(window, cx);
                }
                _ => {}
            }
        }
    }

    fn render_menu(&self, scale_percent: u32, cx: &mut Context<Self>) -> impl IntoElement {
        let choices = [(500usize, "1"), (2_000usize, "2"), (5_000usize, "3")];
        let mut buttons: Vec<Stateful<Div>> = Vec::with_capacity(choices.len());
        for (index, (count, key)) in choices.into_iter().enumerate() {
            let label = format!("{} kafli", format_count(count));
            let aria = format!("Pokaż {} kafli (klawisz {key})", format_count(count));
            buttons.push(
                div()
                    .id(("smoke-choice", index))
                    .role(Role::Button)
                    .aria_label(aria)
                    .track_focus(&self.menu_focus[index])
                    .px_4()
                    .py_2()
                    .rounded_md()
                    .bg(rgb(BUTTON))
                    .text_color(rgb(COPY))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(BUTTON_HOVER)))
                    .focus(|style| style.border_2().border_color(rgb(SELECTED)))
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.open_canvas(count, window, cx)),
                    )
                    .child(label),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(div().text_2xl().child("Syntetyczny smoke canvas"))
            .child(
                div()
                    .text_color(rgb(MUTED))
                    .child(format!("Skala: {scale_percent}%")),
            )
            .child(
                div().text_sm().text_color(rgb(MUTED)).child(
                    "Wybierz liczbę kafli: kliknij przycisk, naciśnij 1/2/3 albo Tab i Enter.",
                ),
            )
            .child(div().flex().gap_3().children(buttons))
    }

    fn render_canvas(
        &self,
        count: usize,
        hit: Option<usize>,
        clicks: usize,
        scale_percent: u32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let viewport = window.viewport_size();
        // `viewport_size()` returns the platform window's `content_size()`, which
        // GPUI documents and implements as the logical drawable size (the same unit
        // as `px()`), not physical pixels. No scale_factor conversion is needed here;
        // the layout is recomputed on every frame so DPI changes are picked up.
        let w = (f32::from(viewport.width) - 80.0).max(1.0);
        let h = (f32::from(viewport.height) - 140.0).max(1.0);
        let rects = grid_rects(count, w, h);
        let hit_text = match hit {
            Some(index) => {
                let (x, y) = rects.get(index).map_or((0.0, 0.0), |rect| (rect.0, rect.1));
                format!("Trafiono kafel #{index} ({x:.0}, {y:.0})")
            }
            None => "Kliknij kafel, aby go zaznaczyć. Esc wraca do menu.".into(),
        };
        let mut canvas = div()
            .relative()
            .flex_none()
            .w(px(w))
            .h(px(h))
            .rounded_md()
            .overflow_hidden()
            .bg(rgb(PANEL));
        for (index, (x, y, tile_w, tile_h)) in rects.into_iter().enumerate() {
            let selected = hit == Some(index);
            let mut tile = div()
                .absolute()
                .left(px(x))
                .top(px(y))
                .w(px(tile_w))
                .h(px(tile_h))
                .border_1()
                .border_color(rgb(BACKGROUND))
                .bg(rgb(tile_color(index)))
                .overflow_hidden();
            if selected {
                tile = tile.border_2().border_color(rgb(SELECTED)).child(
                    div()
                        .px_1()
                        .text_xs()
                        .text_color(rgb(BACKGROUND))
                        .child(format!("#{index}")),
                );
            } else if tile_w >= 36.0 && tile_h >= 20.0 {
                tile = tile.child(
                    div()
                        .px_1()
                        .text_xs()
                        .text_color(rgb(BACKGROUND))
                        .child(format!("#{index}")),
                );
            }
            canvas = canvas.child(
                tile.id(("smoke-tile", index))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| this.hit_tile(index, cx))),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_4()
                    .child(div().text_xl().child("Syntetyczny canvas"))
                    .child(
                        div()
                            .text_color(rgb(MUTED))
                            .child(format!("Kafle: {count}")),
                    )
                    .child(
                        div()
                            .text_color(rgb(MUTED))
                            .child(format!("Skala: {scale_percent}%")),
                    )
                    .child(
                        div()
                            .text_color(rgb(MUTED))
                            .child(format!("Kliknięcia: {clicks}")),
                    )
                    .child(
                        div()
                            .id("smoke-back")
                            .role(Role::Button)
                            .aria_label("Wróć do menu")
                            .track_focus(&self.back_focus)
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(PANEL))
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(BUTTON)))
                            .focus(|style| style.border_2().border_color(rgb(SELECTED)))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.back_to_menu(window, cx)),
                            )
                            .child("Wróć"),
                    ),
            )
            .child(div().text_sm().text_color(rgb(MUTED)).child(hit_text))
            .child(canvas)
    }
}

impl Render for SmokeView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let scale_percent = scale_percent(window.scale_factor());
        let canvas = match &self.screen {
            Screen::Menu => None,
            Screen::Canvas { count, hit, clicks } => Some((*count, *hit, *clicks)),
        };
        let root = div()
            .id("smoke-root")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.on_key_down(event, window, cx);
            }))
            .size_full()
            .overflow_hidden()
            .bg(rgb(BACKGROUND))
            .text_color(rgb(COPY))
            .px_6()
            .py_4()
            .flex()
            .flex_col()
            .gap_4();
        match canvas {
            None => root.child(self.render_menu(scale_percent, cx)),
            Some((count, hit, clicks)) => {
                root.child(self.render_canvas(count, hit, clicks, scale_percent, window, cx))
            }
        }
    }
}

fn scale_percent(scale_factor: f32) -> u32 {
    (scale_factor * 100.0).round() as u32
}

fn format_count(count: usize) -> String {
    let digits = count.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(ch);
    }
    out
}

fn tile_color(index: usize) -> u32 {
    let hue = (index as u32).wrapping_mul(137) % 360;
    let sector = hue / 60;
    let offset = hue % 60;
    let rise = 90 + (offset * 140) / 60;
    let fall = 230 - (offset * 140) / 60;
    let (r, g, b) = match sector {
        0 => (230, rise, 90),
        1 => (fall, 230, 90),
        2 => (90, 230, rise),
        3 => (90, fall, 230),
        4 => (rise, 90, 230),
        _ => (230, 90, fall),
    };
    (r << 16) | (g << 8) | b
}

/// Deterministic grid for `count` tiles inside (0,0,w,h). Returns (x, y, tile_w, tile_h) per tile.
fn grid_rects(count: usize, w: f32, h: f32) -> Vec<(f32, f32, f32, f32)> {
    if count == 0 || !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
        return Vec::new();
    }
    let cols = ((count as f64).sqrt().ceil() as usize).max(1);
    let rows = count.div_ceil(cols);
    let step_w = w / cols as f32;
    let step_h = h / rows as f32;
    let mut rects = Vec::with_capacity(count);
    for index in 0..count {
        let col = index % cols;
        let row = index / cols;
        let left = (col as f32 * step_w).min(w);
        let right = (((col + 1) as f32) * step_w).min(w);
        let top = (row as f32 * step_h).min(h);
        let bottom = (((row + 1) as f32) * step_h).min(h);
        rects.push((left, top, (right - left).max(0.0), (bottom - top).max(0.0)));
    }
    rects
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_no_overlap(rects: &[(f32, f32, f32, f32)]) {
        let mut order: Vec<usize> = (0..rects.len()).collect();
        order.sort_by(|&a, &b| {
            rects[a]
                .1
                .total_cmp(&rects[b].1)
                .then_with(|| rects[a].0.total_cmp(&rects[b].0))
        });
        let mut active: Vec<usize> = Vec::new();
        for &index in &order {
            let (x, y, tw, _) = rects[index];
            active.retain(|&other| {
                let (_, oy, _, oh) = rects[other];
                oy + oh > y + 1e-3
            });
            for &other in &active {
                let (ox, _, ow, _) = rects[other];
                let overlaps_x = x < ox + ow - 1e-3 && ox < x + tw - 1e-3;
                assert!(
                    !overlaps_x,
                    "tiles {index} and {other} overlap: {:?} vs {:?}",
                    rects[index], rects[other]
                );
            }
            active.push(index);
        }
    }

    fn assert_valid_grid(count: usize, w: f32, h: f32) {
        let rects = grid_rects(count, w, h);
        assert_eq!(rects.len(), count);
        for &(x, y, tw, th) in &rects {
            assert!(x >= 0.0 && y >= 0.0, "negative origin: ({x}, {y})");
            assert!(tw > 0.0 && th > 0.0, "non-positive size: {tw}x{th}");
            assert!(x + tw <= w + 0.01, "right edge {} exceeds {w}", x + tw);
            assert!(y + th <= h + 0.01, "bottom edge {} exceeds {h}", y + th);
        }
        assert_no_overlap(&rects);
        assert_eq!(rects, grid_rects(count, w, h), "grid must be deterministic");
    }

    #[test]
    fn grid_rects_for_large_counts_stays_in_bounds_without_overlap() {
        for count in [500, 2_000, 5_000] {
            for (w, h) in [(900.0, 500.0), (400.0, 650.0)] {
                assert_valid_grid(count, w, h);
            }
        }
    }

    #[test]
    fn grid_rects_rejects_empty_or_invalid_inputs() {
        assert!(grid_rects(0, 900.0, 500.0).is_empty());
        assert!(grid_rects(500, 0.0, 500.0).is_empty());
        assert!(grid_rects(500, 900.0, 0.0).is_empty());
        assert!(grid_rects(500, -10.0, 500.0).is_empty());
        assert!(grid_rects(500, 900.0, -10.0).is_empty());
    }

    #[test]
    fn tile_colors_are_deterministic() {
        for index in 0..100 {
            assert_eq!(tile_color(index), tile_color(index));
        }
    }

    #[test]
    fn counts_and_scale_format_for_display() {
        assert_eq!(format_count(500), "500");
        assert_eq!(format_count(2_000), "2 000");
        assert_eq!(format_count(5_000), "5 000");
        assert_eq!(scale_percent(1.0), 100);
        assert_eq!(scale_percent(1.5), 150);
        assert_eq!(scale_percent(2.0), 200);
    }
}
