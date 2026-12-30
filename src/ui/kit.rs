//! Small parts shared by all views, so the same thing looks the same everywhere.
use super::*;

/// Share of a whole with one decimal place.
pub(super) fn percent(ratio: f64) -> String {
    if ratio > 0. && ratio < 0.0005 {
        return crate::lang::decimal("<0.1%".into());
    }
    crate::lang::decimal(format!("{:.1}%", ratio * 100.))
}

/// Share counted in tenths of a percent. Zero stands for less than one.
pub(super) fn permille(share: u16) -> String {
    percent(if share == 0 {
        0.0001
    } else {
        f64::from(share) / 1000.
    })
}

/// Horizontal bar filled in proportion to `ratio`.
pub(super) fn meter(ratio: f32, height: f32, tint: u32) -> Div {
    div()
        .h(px(height))
        .rounded(px(height / 2.))
        .overflow_hidden()
        .bg(color(EDGE).opacity(0.16))
        .child(
            div()
                .h_full()
                .w(gpui::relative(ratio.clamp(0., 1.)))
                .rounded(px(height / 2.))
                .bg(color(tint)),
        )
}

/// Folder shape drawn from two boxes, since the fonts have no icons.
pub(super) fn folder_icon(width: f32) -> Div {
    let height = (width * 0.74).round();
    div()
        .relative()
        .flex_none()
        .w(px(width))
        .h(px(height))
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .w(px((width * 0.48).round()))
                .h(px(height * 0.4))
                .rounded(px(1.5))
                .bg(color(FOLDER_ICON)),
        )
        .child(
            div()
                .absolute()
                .top(px((height * 0.2).round()))
                .left_0()
                .w_full()
                .bottom_0()
                .rounded(px(1.5))
                .bg(color(FOLDER_ICON)),
        )
}

/// Page shape in the colour of the file's category.
pub(super) fn file_icon(width: f32, fill: u32) -> Div {
    div()
        .flex_none()
        .w(px((width * 0.78).round()))
        .h(px(width))
        .rounded(px(2.))
        .bg(color(fill))
}

/// Name of a type on the background of its category.
pub(super) fn type_badge(extension: &str, width: f32) -> Div {
    let fill = kind_fill(crate::analysis::kinds::classify(extension));
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .w(px(width))
        .h(px(18.))
        .px(px(4.))
        .rounded(px(3.))
        .overflow_hidden()
        .bg(color(fill))
        .font_family(MONO)
        .text_size(px(11.5))
        .text_color(color(INK))
        .child(badge_text(extension))
}

/// Heading of a group of rows inside a pane.
pub(super) fn section(title: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .pt(px(12.))
        .pb(px(4.))
        .text_size(px(12.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(color(INK_DIM))
        .child(title.into())
}

/// Label on the left and its value on the right.
pub(super) fn fact_row(label: &'static str, value: Option<SharedString>) -> Div {
    let known = value.is_some();
    div()
        .flex()
        .flex_none()
        .items_start()
        .justify_between()
        .gap(px(12.))
        .py(px(3.))
        .text_size(px(12.5))
        .child(div().flex_none().text_color(color(INK_DIM)).child(label))
        .child(
            div()
                .min_w_0()
                .text_right()
                .whitespace_normal()
                .text_color(color(if known { INK } else { INK_FAINT }))
                .child(value.unwrap_or_else(|| SharedString::new_static("—"))),
        )
}

/// Key figure with a caption, used above reports.
pub(super) fn figure(caption: &'static str, value: impl Into<SharedString>, tint: u32) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_none()
        .min_w(px(92.))
        .child(
            div()
                .text_size(px(12.))
                .text_color(color(INK_DIM))
                .child(caption),
        )
        .child(
            div()
                .text_size(px(18.))
                .line_height(px(24.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(color(tint))
                .child(value.into()),
        )
}

/// Push button used by the reports and their dialogs.
pub(super) fn chip(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    active: bool,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .flex()
        .flex_none()
        .items_center()
        .h(px(26.))
        .px(px(10.))
        .rounded(px(5.))
        .border_1()
        .cursor_pointer()
        .text_size(px(12.5))
        .border_color(color(if active { LINK } else { LINE_STRONG }))
        .bg(color(if active { ROW_ACTIVE } else { BUTTON }))
        .text_color(color(INK))
        .hover(|s| s.bg(color(BUTTON_HOVER)))
        .child(label.into())
}

/// Text shown in place of an empty table.
pub(super) fn empty(title: impl Into<SharedString>, hint: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .p(px(24.))
        .child(
            div()
                .text_size(px(15.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(color(INK_SOFT))
                .child(title.into()),
        )
        .child(
            div()
                .max_w(px(460.))
                .text_center()
                .text_size(px(13.))
                .text_color(color(INK_DIM))
                .child(hint.into()),
        )
}

#[cfg(test)]
mod tests {
    #[test]
    fn percentages_use_a_comma_and_never_hide_small_shares() {
        assert_eq!(super::percent(0.8534), "85,3%");
        assert_eq!(super::percent(0.0001), "<0,1%");
        assert_eq!(super::percent(0.), "0,0%");
        assert_eq!(super::percent(1.), "100,0%");
    }
}
