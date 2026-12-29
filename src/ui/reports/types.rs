//! Space taken by every file type: categories with their extensions on the
//! left, the largest files of the chosen type on the right.
use super::table::{self, body_row, fit, head_cell, head_row, share_cell};
use super::*;
use crate::analysis::kinds::classify;
use crate::ui::kit::type_badge;

const SIDE_MIN: f32 = 300.;
/// Below this width a click opens the files as a separate report.
const SIDE_LIMIT: f32 = 700.;
const FILE_ROW: f32 = 42.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Line {
    /// Row of the page with categories and the number of its types.
    Category(usize, usize),
    /// Row of the page with extensions.
    Type(usize),
}

struct Chosen {
    group: analysis::Group,
    label: String,
    token: Arc<AtomicBool>,
    files: Option<analysis::Report>,
}

impl Drop for Chosen {
    fn drop(&mut self) {
        self.token.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub(super) struct State {
    lines: Vec<Line>,
    closed: std::collections::BTreeSet<usize>,
    pub(super) by_count: bool,
    /// Whether the files were last drawn beside the types.
    pub(super) beside: Cell<bool>,
    chosen: Option<Chosen>,
}

fn kind_of(label: &str) -> TileKind {
    classify(label.strip_prefix('.').unwrap_or(""))
}

impl State {
    /// Orders categories and the types inside them, largest first.
    pub(super) fn arrange(&mut self, r: &analysis::Report) {
        let by_count = self.by_count;
        let weight = |row: &analysis::Row| {
            if by_count {
                (u128::from(row.count), row.bytes)
            } else {
                (row.bytes, u128::from(row.count))
            }
        };
        let mut groups: Vec<_> = r.pages[CATEGORIES]
            .iter()
            .enumerate()
            .filter(|(_, row)| row.count > 0)
            .map(|(i, _)| (i, Vec::new()))
            .collect();
        for (i, row) in r.pages[EXTENSIONS].iter().enumerate() {
            let kind = kind_of(&row.label);
            if let Some((_, types)) = groups.iter_mut().find(|(c, _)| FILE_KINDS[*c].0 == kind) {
                types.push(i);
            }
        }
        groups.sort_by_key(|(i, _)| std::cmp::Reverse(weight(&r.pages[CATEGORIES][*i])));
        self.lines.clear();
        for (category, mut types) in groups {
            self.lines.push(Line::Category(category, types.len()));
            if !self.closed.contains(&category) {
                types.sort_by_key(|&i| std::cmp::Reverse(weight(&r.pages[EXTENSIONS][i])));
                self.lines.extend(types.into_iter().map(Line::Type));
            }
        }
    }
}

impl State {
    /// The table as it is shown, for the clipboard.
    pub(super) fn rows<'a>(
        &'a self,
        r: &'a analysis::Report,
    ) -> impl Iterator<Item = &'a analysis::Row> {
        self.lines.iter().map(|line| match *line {
            Line::Category(i, _) => &r.pages[CATEGORIES][i],
            Line::Type(i) => &r.pages[EXTENSIONS][i],
        })
    }
}

impl AppView {
    /// Fills the pane with files right away with the largest category.
    pub(in crate::ui) fn load_first_type(&mut self, width: f32, cx: &mut Context<Self>) {
        if width < SIDE_LIMIT || !self.shows_types() {
            return;
        }
        let first = self.report.as_ref().and_then(|p| {
            let r = p.result.as_ref()?;
            let Some(&Line::Category(i, _)) = p.types.lines.first() else {
                return None;
            };
            let row = &r.pages[CATEGORIES][i];
            let group = analysis::Group::from_row(CATEGORIES, row)?;
            p.types.chosen.is_none().then(|| (group, row.label.clone()))
        });
        if let Some((group, label)) = first {
            self.load_type(group, label, cx);
        }
    }

    pub(super) fn load_type(
        &mut self,
        group: analysis::Group,
        label: String,
        cx: &mut Context<Self>,
    ) {
        let Some((data, base)) = self.model.metadata_source() else {
            return;
        };
        let Some(p) = &mut self.report else { return };
        if p.types.chosen.as_ref().is_some_and(|c| c.label == label) {
            return;
        }
        let folder = p.key.1;
        let token = Arc::new(AtomicBool::new(false));
        p.types.chosen = Some(Chosen {
            group: group.clone(),
            label,
            token: Arc::clone(&token),
            files: None,
        });
        let cancel = Arc::clone(&token);
        let job = cx
            .background_executor()
            .spawn(async move { analysis::collect(&data, &base, folder, &cancel, Some(&group)) });
        cx.spawn(async move |entity, cx| {
            let files = job.await;
            let _ = entity.update(cx, |v, cx| {
                let mut panel = v.report.as_mut();
                while let Some(p) = panel {
                    if let Some(chosen) = &mut p.types.chosen
                        && Arc::ptr_eq(&chosen.token, &token)
                    {
                        chosen.files = files;
                        cx.notify();
                        return;
                    }
                    panel = p.parent.as_deref_mut();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Colours the files of one extension on the map.
    fn show_on_map(&mut self, extension: &str, cx: &mut Context<Self>) {
        self.report = None;
        self.spotlight = Some(Spotlight::Extension(extension.to_owned()));
        if !self.model.view_mode().shows_map() {
            self.model.set_view_mode(ViewMode::Split);
        }
        cx.notify();
    }

    pub(super) fn types_content(
        &self,
        p: &Panel,
        r: &analysis::Report,
        width: f32,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let top = div()
            .flex()
            .flex_none()
            .items_end()
            .child(self.figures(p, r, cx).flex_1().min_w_0())
            .child(self.unit_switch(p.by_count, cx).pr(px(12.)).pb(px(12.)));
        let mut content = vec![
            top.into_any_element(),
            self.split_bar(CATEGORIES, r, p.by_count, cx)
                .into_any_element(),
        ];
        if p.types.lines.is_empty() {
            content.push(
                empty(
                    "Brak plików",
                    "Ten folder nie zawiera plików o znanym rozmiarze.",
                )
                .into_any_element(),
            );
            return content;
        }
        let beside = width >= SIDE_LIMIT;
        p.types.beside.set(beside);
        let side = if beside {
            (width * 0.4).clamp(SIDE_MIN, 560.)
        } else {
            0.
        };
        let table = width - side;
        let columns = fit(table);
        let mut header = head_row().child(head_cell("Typ", None));
        if columns.count {
            header = header.child(head_cell("Pliki", Some(84.)));
        }
        header = header.child(head_cell("Rozmiar", Some(table::SIZE)));
        if columns.allocated {
            header = header.child(head_cell("Na dysku", Some(table::SIZE)));
        }
        if columns.share {
            header = header.child(head_cell("Udział", Some(128.)));
        }
        let list = uniform_list(
            "types",
            p.types.lines.len(),
            cx.processor(move |v, range: Range<usize>, _, cx| v.type_rows(range, table, cx)),
        )
        .flex_1()
        .min_h_0()
        .w_full();
        let left = div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(table))
            .h_full()
            .min_h_0()
            .child(header)
            .child(list);
        content.push(
            div()
                .flex()
                .flex_1()
                .min_h_0()
                .child(left)
                .when(beside, |el| el.child(self.type_files(p, side, cx)))
                .into_any_element(),
        );
        content
    }

    fn type_rows(
        &self,
        range: Range<usize>,
        width: f32,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some((p, r)) = self
            .report
            .as_ref()
            .and_then(|p| Some((p, p.result.as_ref()?)))
        else {
            return Vec::new();
        };
        let columns = fit(width);
        let chosen = p.types.chosen.as_ref().map(|c| c.label.as_str());
        let mut rows = Vec::with_capacity(range.len());
        for index in range {
            let Some(&line) = p.types.lines.get(index) else {
                break;
            };
            let (page, row) = match line {
                Line::Category(i, _) => (CATEGORIES, &r.pages[CATEGORIES][i]),
                Line::Type(i) => (EXTENSIONS, &r.pages[EXTENSIONS][i]),
            };
            let group = analysis::Group::from_row(page, row);
            let kind = match line {
                Line::Category(i, _) => FILE_KINDS[i].0,
                Line::Type(_) => kind_of(&row.label),
            };
            let selected = p.types.beside.get() && chosen == Some(row.label.as_str());
            let mut el = body_row(("type-row", index), selected, group.is_some());
            el = match line {
                Line::Category(i, count) => {
                    let closed = p.types.closed.contains(&i);
                    el.when(!selected, |el| el.bg(color(PANEL)))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(
                            div()
                                .flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .id(("type-fold", index))
                                        .role(Role::Button)
                                        .aria_label("Zwiń lub rozwiń kategorię")
                                        .flex_none()
                                        .w(px(14.))
                                        .text_color(color(INK_DIM))
                                        .hover(|s| s.text_color(color(INK)))
                                        .child(if closed { "▸" } else { "▾" })
                                        .on_click(cx.listener(move |v, _, _, cx| {
                                            cx.stop_propagation();
                                            if let Some(p) = &mut v.report
                                                && let Some(r) = &p.result
                                            {
                                                if !p.types.closed.remove(&i) {
                                                    p.types.closed.insert(i);
                                                }
                                                p.types.arrange(r);
                                            }
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .size(px(12.))
                                        .rounded(px(2.))
                                        .bg(color(kind_fill(kind))),
                                )
                                .child(div().truncate().child(row.label.clone()))
                                .child(
                                    div()
                                        .flex_none()
                                        .font_weight(FontWeight::NORMAL)
                                        .text_size(px(12.))
                                        .text_color(color(INK_DIM))
                                        .child(match count {
                                            1 => "1 typ".to_owned(),
                                            n if (2..5).contains(&n) => format!("{n} typy"),
                                            n => format!("{n} typów"),
                                        }),
                                ),
                        )
                }
                Line::Type(_) => el.child(
                    div()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .pl(px(22.))
                        .child(match row.label.strip_prefix('.') {
                            Some(extension) => type_badge(extension, 78.),
                            None => div().text_color(color(INK_MUTED)).child(row.label.clone()),
                        }),
                ),
            };
            if columns.count {
                el = el.child(panels::number(format_count(row.count), 84.));
            }
            el = el
                .child(panels::number(format_bytes(row.bytes), table::SIZE).text_color(color(INK)));
            if columns.allocated {
                el = el.child(panels::number(
                    row.allocated.map_or("—".into(), format_bytes),
                    table::SIZE,
                ));
            }
            if columns.share {
                let ratio = if p.by_count {
                    row.count as f64 / r.files.max(1) as f64
                } else {
                    row.bytes as f64 / r.bytes.max(1) as f64
                };
                el = el.child(share_cell(ratio, kind_fill(kind)));
            }
            if let Some(group) = group {
                let label = row.label.clone();
                el = el.on_click(cx.listener(move |v, _, _, cx| {
                    v.open_group(page, group.clone(), label.clone(), cx);
                }));
            }
            rows.push(el.into_any_element());
        }
        rows
    }

    /// Largest files of the chosen type.
    fn type_files(&self, p: &Panel, width: f32, cx: &mut Context<Self>) -> Div {
        let pane = div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(width))
            .h_full()
            .min_h_0()
            .bg(color(SURFACE))
            .border_l_1()
            .border_color(color(LINE));
        let Some(chosen) = &p.types.chosen else {
            return pane.child(empty(
                "Wybierz typ",
                "Tu pojawią się jego największe pliki.",
            ));
        };
        let pane = pane.child(
            head_row()
                .child(head_cell(
                    format!("Największe pliki: {}", chosen.label),
                    None,
                ))
                .child(head_cell("Rozmiar", Some(table::SIZE))),
        );
        let Some(files) = &chosen.files else {
            return pane.child(empty("Szukanie plików…", ""));
        };
        let list = uniform_list(
            "type-files",
            files.pages[FILES].len(),
            cx.processor(|v, range: Range<usize>, _, cx| v.type_file_rows(range, cx)),
        )
        .flex_1()
        .min_h_0()
        .w_full();
        let extension = match &chosen.group {
            analysis::Group::Extension(units) if !units.is_empty() => {
                Some(String::from_utf16_lossy(units))
            }
            _ => None,
        };
        let (group, label) = (chosen.group.clone(), chosen.label.clone());
        pane.child(list).child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(6.))
                .h(px(40.))
                .px(px(12.))
                .bg(color(PANEL))
                .border_t_1()
                .border_color(color(LINE))
                .child(
                    chip("type-report", "Wybierz pliki…", false)
                        .tooltip(panels::tip(
                            "Pełny raport tego typu: zaznaczanie, Kosz i podział na foldery",
                        ))
                        .on_click(cx.listener(move |v, _, _, cx| {
                            v.start_report(Some(group.clone()), label.clone(), cx);
                        })),
                )
                .when_some(extension, |el, extension| {
                    el.child(
                        chip("type-map", "Pokaż na mapie", false)
                            .tooltip(panels::tip("Wyróżnij te pliki na mapie i liście"))
                            .on_click(
                                cx.listener(move |v, _, _, cx| v.show_on_map(&extension, cx)),
                            ),
                    )
                }),
        )
    }

    fn type_file_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(files) = self
            .report
            .as_ref()
            .and_then(|p| p.types.chosen.as_ref()?.files.as_ref())
        else {
            return Vec::new();
        };
        let base = self.model.path_text();
        let selection = self.model.selection();
        range
            .filter_map(|index| {
                let row = files.pages[FILES].get(index)?;
                let id = row.target?.0;
                let (name, folder) = table::split(&row.label, &base);
                let el = body_row(
                    ("type-file", index),
                    selection == Some(Selection::Node(id)),
                    true,
                )
                .h(px(FILE_ROW))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(div().truncate().child(name))
                        .child(
                            div()
                                .truncate()
                                .text_ellipsis_start()
                                .text_size(px(12.))
                                .text_color(color(INK_DIM))
                                .child(folder),
                        ),
                )
                .child(panels::number(format_bytes(row.bytes), table::SIZE).text_color(color(INK)));
                // Rows here are not for choosing, so Ctrl acts like a plain click.
                Some(self.entry_clicks(el, id, CATEGORIES, cx).into_any_element())
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::{ScanData, SharedData};

    #[test]
    fn types_are_grouped_by_category_and_ordered_by_the_chosen_unit() {
        let mut data = ScanData::new(ScanId::next());
        let root = data.tree.root();
        let wide = |s: &str| s.encode_utf16().collect::<Vec<_>>();
        for (name, size) in [
            ("a.png", 5),
            ("b.png", 5),
            ("c.PNG", 5),
            ("d.jpg", 100),
            ("e.mp4", 1000),
            ("f", 1),
        ] {
            data.tree.add_file(root, &wide(name), Some(size));
        }
        data.tree.seal_dir(root);
        data.tree.finalize();
        data.phase = ScanPhase::Complete;
        let data = SharedData::new(data);
        let cancel = AtomicBool::new(false);
        let r = analysis::collect(&data, "X:\\".as_ref(), root, &cancel, None).unwrap();
        let mut state = State::default();
        let names = |state: &State| -> Vec<String> {
            let label = |line: &Line| match *line {
                Line::Category(i, _) => r.pages[CATEGORIES][i].label.clone(),
                Line::Type(i) => r.pages[EXTENSIONS][i].label.clone(),
            };
            state.lines.iter().map(label).collect()
        };
        state.arrange(&r);
        assert_eq!(
            names(&state),
            [
                "Wideo",
                ".MP4",
                "Obrazy",
                ".JPG",
                ".PNG",
                "Inne pliki",
                "Bez rozszerzenia"
            ]
        );
        state.by_count = true;
        state.arrange(&r);
        assert_eq!(names(&state)[..3], ["Obrazy", ".PNG", ".JPG"]);
        state.closed.insert(1);
        state.arrange(&r);
        assert_eq!(names(&state)[..2], ["Obrazy", "Wideo"]);
    }
}
