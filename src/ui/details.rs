//! Details of the selected entry. Files and folders share one layout: the same
//! sections in the same order, with a dash where a value does not apply yet.
use super::kit::{fact_row, file_icon, folder_icon, meter, percent, section};
use super::*;
use crate::metadata::{Fact, Info};

const SPACE: [(Fact, &str); 1] = [(Fact::Allocated, "Na dysku")];
const FOLDER: [(Fact, &str); 4] = [
    (Fact::Files, "Pliki"),
    (Fact::Folders, "Foldery"),
    (Fact::EmptyFiles, "Puste pliki"),
    (Fact::Average, "Średni plik"),
];
const DATES: [(Fact, &str); 3] = [
    (Fact::Created, "Utworzono"),
    (Fact::Modified, "Zmodyfikowano"),
    (Fact::Accessed, "Ostatni dostęp"),
];
const TECHNICAL: [(Fact, &str); 7] = [
    (Fact::Changed, "Zmiana metadanych"),
    (Fact::AttributeBits, "Bity atrybutów"),
    (Fact::HardLinks, "Dowiązania twarde"),
    (Fact::ExtraAttributes, "Atrybuty rozszerzone"),
    (Fact::Reparse, "Punkt ponownej analizy"),
    (Fact::Volume, "Numer woluminu"),
    (Fact::FileId, "Identyfikator"),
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
            .child("Szczegóły")
            .child(action_button(
                cx,
                "btn-hide-details",
                "Ukryj",
                "Ukryj panel szczegółów (Ctrl+P)",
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
                        .child("Wybierz plik lub folder."),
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
                    .child(format!(
                        "Zaznaczono {} pozycji",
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
            (_, None) => "Pominięte podczas skanu".into(),
            _ if details.is_dir => "Folder".into(),
            (Some(extension), _) => {
                let kind = crate::analysis::kinds::classify(extension);
                let group = FILE_KINDS.iter().find(|k| k.0 == kind).map_or("", |k| k.1);
                format!("Plik {extension}, {}", group.to_lowercase()).into()
            }
            (None, _) => "Plik bez rozszerzenia".into(),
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
                    "Rozmiar nieznany".into()
                } else {
                    shown.into()
                }
            }
            (None, None) => "Rozmiar nieznany".into(),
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
                                _ if whole => "bieżący folder".into(),
                                Some(ratio) => format!("{} folderu", percent(ratio)),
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
        let row = |fact: Fact, label: &'static str| {
            fact_row(label, info.fact(fact).map(SharedString::new))
        };
        let mut body = body.child(section("Miejsce")).children(
            SPACE
                .into_iter()
                .chain(details.is_dir.then_some(FOLDER).into_iter().flatten())
                .map(|(fact, label)| row(fact, label)),
        );
        body = body.child(section("Daty"));
        if details.is_dir {
            body = body.child(row(Fact::Newest, "Najnowszy plik"));
        }
        body = body
            .children(DATES.into_iter().map(|(fact, label)| row(fact, label)))
            .child(section("Atrybuty"))
            .child(
                div()
                    .flex_none()
                    .py(px(3.))
                    .text_size(px(12.5))
                    .whitespace_normal()
                    .child(SharedString::new(
                        info.fact(Fact::Attributes).unwrap_or("—"),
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
                        .child("Nie udało się otworzyć tej pozycji. Widać dane ze skanu."),
                )
            });
        let open = self.technical_open;
        body = body.child(
            section(if open {
                "▾  Dane techniczne"
            } else {
                "▸  Dane techniczne"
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
                "Otwórz",
                "Otwórz plik lub folder (Enter)",
                ButtonKind::Primary,
                one,
                Command::Open,
            ))
            .child(button(
                "btn-show-explorer",
                "Eksplorator",
                "Pokaż w Eksploratorze (Ctrl+E)",
                ButtonKind::Secondary,
                can_explore,
                Command::Show,
            ));
        let second = line()
            .child(button(
                "btn-details-copy",
                "Kopiuj ścieżkę",
                "Kopiuj pełną ścieżkę (Ctrl+C)",
                ButtonKind::Secondary,
                true,
                Command::CopyPath,
            ))
            .child(button(
                "btn-details-recycle",
                "Do Kosza…",
                "Przenieś do Kosza po potwierdzeniu (Delete)",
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
