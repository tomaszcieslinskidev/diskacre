//! Details of the selected entry. Files and folders share one layout: the same
//! sections in the same order, with a dash where a value does not apply yet.
use super::kit::{fact_row, file_icon, folder_icon, meter, percent, section};
use super::*;
use crate::metadata::{Fact, Info};

const SPACE: [(Fact, &str); 1] = [(Fact::Allocated, "On disk")];
const FOLDER: [(Fact, &str); 4] = [
    (Fact::Files, "Files"),
    (Fact::Folders, "Folders"),
    (Fact::EmptyFiles, "Empty files"),
    (Fact::Average, "Average file"),
];
const DATES: [(Fact, &str); 3] = [
    (Fact::Created, "Created"),
    (Fact::Modified, "Modified"),
    (Fact::Accessed, "Last access"),
];
const TECHNICAL: [(Fact, &str); 7] = [
    (Fact::Changed, "Metadata change"),
    (Fact::AttributeBits, "Attribute bits"),
    (Fact::HardLinks, "Hard links"),
    (Fact::ExtraAttributes, "Extended attributes"),
    (Fact::Reparse, "Reparse point"),
    (Fact::Volume, "Volume number"),
    (Fact::FileId, "Identifier"),
];

impl AppView {
    pub(super) fn render_details(
        &self,
        width: f32,
        cx: &mut Context<Self>,
        details: Option<&Details>,
        can_explore: bool,
    ) -> AnyElement {
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .h(px(LIST_HEADER_HEIGHT))
            .pl(px(12.))
            .pr(px(6.))
            .border_b_1()
            .border_color(color(LINE))
            .text_size(px(12.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(color(INK_DIM))
            .child(tr!("Details"))
            .child(action_button(
                cx,
                "btn-hide-details",
                tr!("Hide"),
                tr!("Hide the details panel (Ctrl+P)"),
                ButtonState::new(ButtonKind::GhostSmall),
                |model| model.toggle_details(),
            ));
        let panel = div()
            .flex()
            .flex_none()
            .flex_col()
            .w(px(width))
            .h_full()
            .min_h_0()
            .bg(color(PANEL))
            .child(header);
        let Some(details) = details else {
            return panel
                .child(
                    div()
                        .p(px(12.))
                        .text_color(color(INK_DIM))
                        .child(tr!("Choose a file or folder.")),
                )
                .into_any_element();
        };
        let body = div()
            .id("details-content")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(12.))
            .py(px(12.));
        let (marked, bytes) = self.model.marked_summary();
        let body = if marked > 1 {
            body.child(
                div()
                    .text_size(px(15.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(trn!(
                        marked as u64,
                        "{0} item selected|{0} items selected",
                        format_count(marked as u64)
                    )),
            )
            .child(
                div()
                    .pt(px(10.))
                    .text_size(px(22.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format_bytes(bytes)),
            )
        } else {
            self.entry_details(body, details, cx)
        };
        panel
            .child(body)
            .child(self.details_actions(details, can_explore, cx))
            .into_any_element()
    }

    fn entry_details(
        &self,
        body: Stateful<Div>,
        details: &Details,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let text = self.details_text(details);
        let (path, _) = self.selection_texts(details);
        let id = match details.subject {
            DetailsSubject::Node(id) => Some(id),
            DetailsSubject::Issue(_) => None,
        };
        let kind: SharedString = match (&text.extension, id) {
            (_, None) => tr!("Skipped during the scan").into(),
            _ if details.is_dir => tr!("Folder").into(),
            (Some(extension), _) => {
                let kind = crate::analysis::kinds::classify(extension);
                let group = FILE_KINDS
                    .iter()
                    .find(|k| k.0 == kind)
                    .map_or("", |k| crate::lang::get(k.1));
                tr!(
                    "{0} file, {1}#kind",
                    extension,
                    crate::lang::inside_sentence(group)
                )
                .into()
            }
            (None, _) => tr!("File without an extension").into(),
        };
        let icon = if details.is_dir {
            folder_icon(26.)
        } else {
            file_icon(26., text.fill)
        };
        let body = body
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .w(px(28.))
                            .justify_center()
                            .child(icon),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(15.))
                                    .line_height(px(19.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .whitespace_normal()
                                    .line_clamp(3)
                                    .child(text.name.clone()),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(12.5))
                                    .text_color(color(INK_DIM))
                                    .child(kind),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .pt(px(8.))
                    .font_family(MONO)
                    .text_size(px(12.))
                    .line_height(px(17.))
                    .whitespace_normal()
                    .line_clamp(5)
                    .text_color(color(INK_MUTED))
                    .child(path),
            );
        let size: SharedString = match (&text.known_size, id) {
            (Some(size), _) => size.clone(),
            (None, Some(id)) => {
                let shown = self.model.node_size_text(id);
                if shown.is_empty() {
                    tr!("Size unknown").into()
                } else {
                    shown.into()
                }
            }
            (None, None) => tr!("Size unknown").into(),
        };
        let ratio = details.share.map(Share::fraction);
        let whole = id.is_some() && id == self.model.folder();
        let body = body
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_end()
                    .justify_between()
                    .pt(px(14.))
                    .pb(px(6.))
                    .child(
                        div()
                            .text_size(px(22.))
                            .line_height(px(26.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(size),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(color(INK_MUTED))
                            .child(match ratio {
                                _ if whole => tr!("current folder").into(),
                                Some(ratio) => tr!("{0} of the folder", percent(ratio)),
                                None => String::new(),
                            }),
                    ),
            )
            .child(
                meter(
                    if whole {
                        1.
                    } else {
                        ratio.unwrap_or(0.) as f32
                    },
                    6.,
                    LINK,
                )
                .flex_none(),
            )
            .when_some(text.reason_line.clone(), |el, reason| {
                el.child(
                    div()
                        .flex_none()
                        .mt(px(10.))
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(px(4.))
                        .bg(color(SURFACE))
                        .text_size(px(12.5))
                        .text_color(color(WARNING))
                        .whitespace_normal()
                        .child(reason),
                )
            });
        let Some(id) = id else {
            return body;
        };
        // Until the disk answers, the values known from the scan are shown.
        let loaded = self.metadata.get(id);
        let quick;
        let info = match loaded {
            Some(info) => info,
            None => {
                quick = self
                    .model
                    .metadata_source()
                    .map_or_else(Info::default, |(data, _)| {
                        let data = data.read().unwrap_or_else(|e| e.into_inner());
                        crate::metadata::scanned(&data.tree, id)
                    });
                &quick
            }
        };
        // A dash means that there is no value. While the disk is still being
        // asked the place stays empty, so nothing blinks on every selection.
        let waiting = loaded.is_none();
        let row = |fact: Fact, label: &'static str| {
            let value = info.fact(fact).map(SharedString::new);
            fact_row(
                crate::lang::get(label),
                value.or(waiting.then(SharedString::default)),
            )
        };
        let mut body = body.child(section(tr!("Space"))).children(
            SPACE
                .into_iter()
                .chain(details.is_dir.then_some(FOLDER).into_iter().flatten())
                .map(|(fact, label)| row(fact, label)),
        );
        body = body.child(section(tr!("Dates")));
        if details.is_dir {
            body = body.child(row(Fact::Newest, tr!("Newest file")));
        }
        body = body
            .children(DATES.into_iter().map(|(fact, label)| row(fact, label)))
            .child(section(tr!("Attributes")))
            .child(
                div()
                    .flex_none()
                    .py(px(3.))
                    .text_size(px(12.5))
                    .whitespace_normal()
                    .child(SharedString::new(
                        info.fact(Fact::Attributes)
                            .unwrap_or(if waiting { " " } else { "—" }),
                    )),
            )
            .when(info.unavailable, |el| {
                el.child(
                    div()
                        .flex_none()
                        .pt(px(6.))
                        .text_size(px(12.5))
                        .text_color(color(WARNING))
                        .whitespace_normal()
                        .child(tr!(
                            "Could not open this item. The data comes from the scan."
                        )),
                )
            });
        let open = self.technical_open;
        body = body.child(
            section(if open {
                tr!("▾  Technical data")
            } else {
                tr!("▸  Technical data")
            })
            .id("details-technical")
            .role(Role::Button)
            .cursor_pointer()
            .hover(|el| el.text_color(color(INK)))
            .on_click(cx.listener(|v, _, _, cx| {
                v.technical_open = !v.technical_open;
                cx.notify();
            })),
        );
        if open {
            body = body.children(
                TECHNICAL
                    .into_iter()
                    .filter(|(fact, _)| !(details.is_dir && *fact == Fact::HardLinks))
                    .map(|(fact, label)| row(fact, label)),
            );
        }
        body
    }

    /// The same four buttons for every entry, always in the same place.
    fn details_actions(&self, details: &Details, can_explore: bool, cx: &mut Context<Self>) -> Div {
        let chosen = self.model.chosen();
        let one = chosen.len() == 1 && matches!(details.subject, DetailsSubject::Node(_));
        let some = !chosen.is_empty();
        let idle = !self.model.is_scanning();
        let mut button = |id: &'static str, label: &'static str, hint, kind, on, command| {
            action_button(
                cx,
                id,
                label,
                hint,
                ButtonState::new(kind).enabled(on),
                |_| {},
            )
            .flex_1()
            .min_w_0()
            .when(on, |el| {
                el.on_click(cx.listener(move |v, _, _, cx| v.run(command, cx)))
            })
        };
        let line = || div().flex().gap(px(6.));
        let first = line()
            .child(button(
                "btn-details-open",
                tr!("Open"),
                tr!("Open the file or folder (Enter)"),
                ButtonKind::Primary,
                one,
                Command::Open,
            ))
            .child(button(
                "btn-show-explorer",
                tr!("Explorer"),
                tr!("Show in File Explorer (Ctrl+E)"),
                ButtonKind::Secondary,
                can_explore,
                Command::Show,
            ));
        let second = line()
            .child(button(
                "btn-details-copy",
                tr!("Copy path"),
                tr!("Copy the full path (Ctrl+C)"),
                ButtonKind::Secondary,
                true,
                Command::CopyPath,
            ))
            .child(button(
                "btn-details-recycle",
                tr!("Recycle…"),
                tr!("Move to the Recycle Bin after confirmation (Delete)"),
                ButtonKind::Secondary,
                some && idle,
                Command::Recycle,
            ));
        div()
            .flex()
            .flex_none()
            .flex_col()
            .gap(px(6.))
            .p(px(10.))
            .border_t_1()
            .border_color(color(LINE))
            .child(first)
            .child(second)
    }
}
