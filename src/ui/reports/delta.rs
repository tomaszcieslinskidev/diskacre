use super::*;
use crate::changes::{self, Change, Snapshot, Totals};

#[derive(Default)]
pub(super) struct State {
    current: Option<Arc<Snapshot>>,
    rows: Vec<Change>,
    visible: Vec<usize>,
    mode: usize,
    gross: (u128, u128),
    by_files: bool,
    failed: bool,
    copied: bool,
}
impl State {
    fn select(&mut self, mode: usize) {
        self.copied = false;
        self.mode = mode;
        self.visible.clear();
        self.visible.extend(
            self.rows
                .iter()
                .enumerate()
                .filter(|(_, r)| match mode {
                    1 => r.delta() > 0,
                    2 => r.delta() < 0,
                    3 => r.before.is_none(),
                    4 => r.now.is_none(),
                    5 => r.delta() == 0 && r.file_delta() != 0,
                    _ => true,
                })
                .map(|(i, _)| i),
        );
        if self.by_files {
            self.visible.sort_unstable_by_key(|&i| {
                (
                    std::cmp::Reverse(self.rows[i].file_delta().unsigned_abs()),
                    i,
                )
            });
        }
        self.gross = self.visible.iter().fold((0, 0), |(up, down), &i| {
            let n = self.rows[i].delta();
            if n >= 0 {
                (up + n as u128, down)
            } else {
                (up, down + n.unsigned_abs())
            }
        });
    }
}
fn signed(n: i128) -> String {
    format!(
        "{}{}",
        if n > 0 {
            "+"
        } else if n < 0 {
            "−"
        } else {
            ""
        },
        format_bytes(n.unsigned_abs())
    )
}
fn metric(label: &'static str, value: String, tint: u32) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .bg(color(PANEL))
        .px(px(12.))
        .py(px(8.))
        .child(
            div()
                .text_size(px(12.))
                .text_color(color(INK_DIM))
                .child(label),
        )
        .child(
            div()
                .truncate()
                .text_size(px(17.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(color(tint))
                .child(value),
        )
}
fn size_cell(t: Option<Totals>) -> Div {
    div().w(px(120.)).text_right().child(t.map_or_else(
        || "—".into(),
        |x| {
            format!(
                "{}{}",
                if x.partial { "≥ " } else { "" },
                format_bytes(x.bytes)
            )
        },
    ))
}

impl AppView {
    pub(in crate::ui) fn delta_toggle(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        button(
            "changes",
            "Zmiany",
            self.report.as_ref().is_some_and(|p| p.delta.is_some()),
        )
        .on_click(cx.listener(|v, _, _, cx| v.toggle_delta(cx)))
    }
    pub(in crate::ui) fn toggle_delta(&mut self, cx: &mut Context<Self>) {
        if self.report.take().is_some_and(|p| p.delta.is_some()) {
            cx.notify();
            return;
        }
        self.open_panel(None, "Zmiany".into(), true, None, cx);
    }
    pub(super) fn load_delta(
        &self,
        data: Arc<crate::scan::SharedData>,
        base: PathBuf,
        root: NodeId,
        token: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        // A stored snapshot replaces one of another folder, or none at all.
        let old = self
            .baseline
            .clone()
            .filter(|s| Some(&s.path) == self.model.path_of(root).as_ref());
        let store = self.store.clone();
        let deep = self.deep_changes;
        let cancel = token.clone();
        let job = cx.background_executor().spawn(async move {
            let now = if deep {
                changes::capture_deep(&data, &base, root, &cancel)?
            } else {
                changes::capture(&data, &base, root, &cancel)?
            };
            let old = old.or_else(|| changes::load(&store?, &now.path, deep).map(Arc::new));
            let rows = old
                .as_ref()
                .and_then(|s| changes::compare(s, &now))
                .unwrap_or_default();
            Some((Arc::new(now), rows, old))
        });
        cx.spawn(async move |entity, cx| {
            let result = job.await;
            let _ = entity.update(cx, |v, cx| {
                if let Some(p) = &mut v.report
                    && Arc::ptr_eq(&p.token, &token)
                    && let Some(s) = &mut p.delta
                {
                    if let Some((now, rows, old)) = result {
                        v.baseline = old;
                        s.current = Some(now);
                        s.rows = rows;
                        s.select(0);
                    } else {
                        s.failed = true;
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }
    pub(super) fn copy_delta(&mut self, cx: &mut Context<Self>) {
        if let Some(s) = self.report.as_mut().and_then(|p| p.delta.as_mut())
            && !s.visible.is_empty()
        {
            let partial = self.baseline.as_ref().is_some_and(|b| b.total.partial)
                || s.current.as_ref().is_some_and(|b| b.total.partial);
            let text = changes::csv(s.visible.iter().map(|&i| &s.rows[i]), partial);
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
            s.copied = true;
            cx.notify();
        }
    }
    pub(super) fn render_delta(&self, s: &State, cx: &mut Context<Self>) -> AnyElement {
        let mut panel = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .bg(color(CANVAS))
            .gap(px(6.))
            .p(px(8.));
        let mut bar = div().flex().items_center().gap(px(5.)).child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(color(INK_SOFT))
                .child(match &self.baseline {
                    Some(old) => format!(
                        "Zmiany   ·   {}   ·   od {}",
                        self.model.path_text(),
                        crate::metadata::stamp(old.when)
                    ),
                    None => format!("Zmiany   ·   {}", self.model.path_text()),
                }),
        );
        if s.current.is_some() {
            bar = bar.child(
                button(
                    "save-snapshot",
                    if self.baseline.is_some() {
                        "Zastąp migawkę"
                    } else {
                        "Zapisz migawkę"
                    },
                    true,
                )
                .on_click(cx.listener(|v, _, _, cx| {
                    if let Some(s) = v.report.as_mut().and_then(|p| p.delta.as_mut())
                        && let Some(now) = &s.current
                    {
                        v.baseline = Some(now.clone());
                        if let Some(store) = v.store.clone() {
                            let now = now.clone();
                            cx.background_executor()
                                .spawn(async move {
                                    if let Err(error) = changes::save(&now, &store) {
                                        eprintln!("snapshot: {error}");
                                    }
                                })
                                .detach();
                        }
                        s.rows.clear();
                        s.select(0);
                        cx.notify();
                    }
                })),
            );
        }
        if self.baseline.is_some() {
            bar = bar.child(
                button("clear-snapshot", "Usuń migawkę", false).on_click(cx.listener(
                    |v, _, _, cx| {
                        if let (Some(store), Some(old)) = (&v.store, v.baseline.take()) {
                            changes::forget(store, &old.path, old.deep);
                        }
                        if let Some(s) = v.report.as_mut().and_then(|p| p.delta.as_mut()) {
                            s.rows.clear();
                            s.select(0);
                        }
                        cx.notify();
                    },
                )),
            );
        }
        panel = panel.child(
            bar.child(
                button("close-changes", "Zamknij  Esc", false)
                    .on_click(cx.listener(|v, _, _, cx| v.toggle_delta(cx))),
            ),
        );
        let mut scopes = div().flex().flex_wrap().items_center().gap(px(5.));
        for (i, title) in ["Jeden poziom", "Wszystkie poziomy"]
            .into_iter()
            .enumerate()
        {
            let deep = i == 1;
            scopes = scopes.child(
                button(("delta-depth", i), title, self.deep_changes == deep).on_click(cx.listener(
                    move |v, _, _, cx| {
                        if v.deep_changes != deep {
                            v.deep_changes = deep;
                            std::mem::swap(&mut v.baseline, &mut v.alternate_baseline);
                            v.report = None;
                            v.toggle_delta(cx);
                        }
                    },
                )),
            );
        }
        panel = panel.child(
            scopes.child(div().text_size(px(12.)).text_color(color(INK_DIM)).child(
                if self.deep_changes {
                    "Każdy folder liczy tylko własne pliki · osobna migawka"
                } else {
                    "Sumy podfolderów z całą zawartością · osobna migawka"
                },
            )),
        );
        let Some(now) = &s.current else {
            return panel
                .child(if s.failed {
                    "Porównanie wymaga ukończonego skanu."
                } else {
                    "Zbieranie sum folderów…"
                })
                .into_any_element();
        };
        let old = self.baseline.as_ref().filter(|b| b.path == now.path);
        let mut cards = div()
            .flex()
            .gap(px(5.))
            .child(metric("Teraz", format_bytes(now.total.bytes), INK))
            .child(metric("Pliki", format_count(now.total.files), INK));
        if let Some(before) = old {
            let delta = now.total.bytes as i128 - before.total.bytes as i128;
            cards = cards
                .child(metric(
                    "Wcześniej",
                    format_bytes(before.total.bytes),
                    INK_DIM,
                ))
                .child(metric(
                    "Zmiana rozmiaru",
                    signed(delta),
                    if delta > 0 {
                        WARNING
                    } else if delta < 0 {
                        SUCCESS
                    } else {
                        INK
                    },
                ))
                .child(metric(
                    "Zmiana liczby plików",
                    format!("{:+}", now.total.files as i64 - before.total.files as i64),
                    INK,
                ));
        }
        panel = panel.child(cards).child(
            div()
                .text_color(color(INK_DIM))
                .child("Rozmiary logiczne bez filtrów · migawka zostaje zapisana na dysku"),
        );
        if now.total.partial || old.is_some_and(|o| o.total.partial) {
            panel=panel.child(div().text_color(color(WARNING)).child("Wynik częściowy. Różnice dotyczą odczytanych danych. Brak wpisu nie potwierdza usunięcia."));
        }
        if now.limited || old.is_some_and(|b| b.limited) {
            panel = panel.child(
                div()
                    .text_color(color(WARNING))
                    .child("Przekroczono limit folderów lub nazw. Dostępne są tylko sumy."),
            );
        }
        let Some(before) = old else {
            let message = self.baseline.as_ref().map_or_else(
                || "Zapisz migawkę, odśwież skan i otwórz Zmiany w tym samym folderze.".to_owned(),
                |b| format!("Migawka dotyczy innej lokalizacji — {}", b.path.display()),
            );
            return panel
                .child(div().p(px(12.)).child(message))
                .into_any_element();
        };
        if now.limited || before.limited {
            return panel.into_any_element();
        }
        if s.rows.is_empty() {
            return panel
                .child(div().p(px(12.)).child(if Arc::ptr_eq(now, before) {
                    "Zapisano migawkę. Po kolejnym skanie otwórz Zmiany w tym folderze."
                } else {
                    "Rozmiary i liczby plików w tym zakresie pozostały bez zmian."
                }))
                .into_any_element();
        }
        let mut filters = div().flex().flex_wrap().items_center().gap(px(4.));
        for (i, label) in [
            "Wszystkie",
            "Wzrost",
            "Spadek",
            "Tylko teraz",
            "Tylko wcześniej",
            "Inna liczba plików bez zmiany rozmiaru",
        ]
        .iter()
        .enumerate()
        {
            filters = filters.child(button(("diff-mode", i), *label, s.mode == i).on_click(
                cx.listener(move |v, _, _, cx| {
                    if let Some(s) = v.report.as_mut().and_then(|p| p.delta.as_mut()) {
                        s.select(i);
                        cx.notify();
                    }
                }),
            ));
        }
        panel = panel.child(
            filters
                .child(div().flex_1().child(format!("  {}", s.visible.len())))
                .when(!s.visible.is_empty(), |el| {
                    el.child(
                        button(
                            "copy-diff",
                            if s.copied { "Skopiowano" } else { "Kopiuj CSV" },
                            false,
                        )
                        .on_click(cx.listener(|v, _, _, cx| v.copy_delta(cx))),
                    )
                }),
        );
        let (up, down) = s.gross;
        let mut strip = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(px(8.))
            .text_size(px(12.))
            .child(
                div()
                    .text_color(color(WARNING))
                    .child(format!("Wzrost  +{}", format_bytes(up))),
            )
            .child(
                div()
                    .text_color(color(SUCCESS))
                    .child(format!("Spadek  −{}", format_bytes(down))),
            )
            .child(div().text_color(color(INK_SOFT)).child(format!(
                "Bilans widocznych  {}",
                signed(up as i128 - down as i128)
            )));
        if up + down > 0 {
            strip = strip.child(
                div().flex().flex_1().h(px(6.)).bg(color(SUCCESS)).child(
                    div()
                        .h_full()
                        .w(gpui::relative((up as f64 / (up + down) as f64) as f32))
                        .bg(color(WARNING)),
                ),
            );
        }
        for (i, label) in ["Δ rozmiaru", "Δ liczby plików"].into_iter().enumerate() {
            strip = strip.child(
                button(("delta-order", i), label, s.by_files == (i == 1)).on_click(cx.listener(
                    move |v, _, _, cx| {
                        if let Some(s) = v.report.as_mut().and_then(|p| p.delta.as_mut()) {
                            s.by_files = i == 1;
                            s.select(s.mode);
                            cx.notify();
                        }
                    },
                )),
            );
        }
        panel = panel.child(strip);
        let mut header = div()
            .flex()
            .px(px(9.))
            .py(px(5.))
            .text_color(color(INK_DIM))
            .bg(color(PANEL))
            .child(div().flex_1().child("Folder / grupa"));
        for name in ["Stan", "Wcześniej", "Teraz", "Zmiana", "Δ plików"] {
            header = header.child(div().w(px(120.)).text_right().child(name));
        }
        panel = panel.child(header);
        if s.visible.is_empty() {
            return panel.child("Brak zmian w tej kategorii").into_any_element();
        }
        let list = uniform_list(
            ("change-list", s.mode + usize::from(s.by_files) * 6),
            s.visible.len(),
            cx.processor(|v, range: Range<usize>, _, cx| {
                range
                    .filter_map(|index| {
                        let p = v.report.as_ref()?;
                        let s = p.delta.as_ref()?;
                        let r = s.rows.get(*s.visible.get(index)?)?;
                        let tint = if r.delta() > 0 {
                            WARNING
                        } else if r.delta() < 0 {
                            SUCCESS
                        } else {
                            INK_DIM
                        };
                        let mut row = div()
                            .id(("delta", index))
                            .flex()
                            .items_center()
                            .px(px(9.))
                            .h(px(29.))
                            .bg(color(if index.is_multiple_of(2) {
                                SURFACE
                            } else {
                                CANVAS
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(color(if r.target.is_some() {
                                        LINK
                                    } else {
                                        INK_SOFT
                                    }))
                                    .child(r.name.clone()),
                            )
                            .child(
                                div()
                                    .w(px(120.))
                                    .text_right()
                                    .text_color(color(INK_DIM))
                                    .child(r.status()),
                            )
                            .child(size_cell(r.before))
                            .child(size_cell(r.now))
                            .child(
                                div()
                                    .w(px(120.))
                                    .text_right()
                                    .text_color(color(tint))
                                    .child(signed(r.delta())),
                            )
                            .child(
                                div()
                                    .w(px(120.))
                                    .text_right()
                                    .child(format!("{:+}", r.file_delta())),
                            );
                        if let Some(id) = r.target {
                            let key = p.key;
                            row = row
                                .cursor_pointer()
                                .hover(|el| el.bg(color(HOVER)))
                                .on_click(cx.listener(move |v, _, _, cx| {
                                    if v.model.scan_generation().zip(v.model.folder()) == Some(key)
                                        && v.model.open_folder(id)
                                    {
                                        v.report = None;
                                        cx.notify();
                                    }
                                }));
                        }
                        Some(row.into_any_element())
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .flex_1()
        .min_h_0()
        .w_full();
        panel.child(list).into_any_element()
    }
}
