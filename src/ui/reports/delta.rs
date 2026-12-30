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
    #[cfg(all(test, feature = "gui-test"))]
    pub(super) fn loaded(&self) -> bool {
        self.current.is_some() || self.failed
    }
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
const CELL: f32 = 104.;

fn size_text(t: Option<Totals>) -> String {
    t.map_or_else(
        || "—".into(),
        |x| {
            format!(
                "{}{}",
                if x.partial { "≥ " } else { "" },
                format_bytes(x.bytes)
            )
        },
    )
}

/// Growth is a warning and shrinking is good news.
fn tone(delta: i128) -> u32 {
    match delta {
        0 => INK_DIM,
        1.. => WARNING,
        _ => SUCCESS,
    }
}

fn signed_count(n: i64) -> String {
    let sign = match n {
        0 => "",
        1.. => "+",
        _ => "−",
    };
    format!("{sign}{}", format_count(n.unsigned_abs()))
}

impl AppView {
    pub(in crate::ui) fn toggle_delta(&mut self, cx: &mut Context<Self>) {
        if self.report.take().is_some_and(|p| p.delta.is_some()) {
            cx.notify();
            return;
        }
        self.open_panel(None, tr!("Changes").into(), true, None, cx);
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
    fn save_snapshot(&mut self, cx: &mut Context<Self>) {
        let Some(s) = self.report.as_mut().and_then(|p| p.delta.as_mut()) else {
            return;
        };
        let Some(now) = s.current.clone() else { return };
        s.rows.clear();
        s.select(0);
        self.baseline = Some(now.clone());
        if let Some(store) = self.store.clone() {
            cx.background_executor()
                .spawn(async move {
                    if let Err(error) = changes::save(&now, &store) {
                        eprintln!("snapshot: {error}");
                    }
                })
                .detach();
        }
        cx.notify();
    }

    fn drop_snapshot(&mut self, cx: &mut Context<Self>) {
        if let (Some(store), Some(old)) = (&self.store, self.baseline.take()) {
            changes::forget(store, &old.path, old.deep);
        }
        if let Some(s) = self.report.as_mut().and_then(|p| p.delta.as_mut()) {
            s.rows.clear();
            s.select(0);
        }
        cx.notify();
    }

    pub(super) fn render_delta(&self, s: &State, width: f32, cx: &mut Context<Self>) -> AnyElement {
        let mut actions = Vec::new();
        if !s.visible.is_empty() {
            actions.push(
                chip(
                    "copy-diff",
                    if s.copied {
                        tr!("Copied")
                    } else {
                        tr!("Copy CSV")
                    },
                    false,
                )
                .on_click(cx.listener(|v, _, _, cx| v.copy_delta(cx)))
                .into_any_element(),
            );
        }
        if self.baseline.is_some() {
            actions.push(
                chip("clear-snapshot", tr!("Delete snapshot"), false)
                    .on_click(cx.listener(|v, _, _, cx| v.drop_snapshot(cx)))
                    .into_any_element(),
            );
        }
        if s.current.is_some() {
            let label = if self.baseline.is_some() {
                tr!("Replace snapshot")
            } else {
                tr!("Save snapshot")
            };
            actions.push(
                chip("save-snapshot", label, true)
                    .on_click(cx.listener(|v, _, _, cx| v.save_snapshot(cx)))
                    .into_any_element(),
            );
        }
        let head = table::Head {
            title: tr!("Changes since the snapshot").into(),
            note: match &self.baseline {
                Some(old) => tr!("Snapshot from {0}", crate::metadata::stamp(old.when)).into(),
                None => tr!("Compares folder sizes between two scans").into(),
            },
            back: false,
            nav: false,
            actions,
        };
        let mut content = Vec::new();
        let mut scopes = div().flex().flex_none().gap(px(4.)).pb(px(12.));
        for (i, (title, hint)) in [
            (
                tr!("Subfolders"),
                tr!("Totals of the subfolders with all their contents"),
            ),
            (
                tr!("All levels"),
                tr!("Each folder counts only its own files"),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let deep = i == 1;
            scopes = scopes.child(
                chip(("delta-depth", i), title, self.deep_changes == deep)
                    .tooltip(panels::tip(hint))
                    .on_click(cx.listener(move |v, _, _, cx| {
                        if v.deep_changes != deep {
                            v.deep_changes = deep;
                            std::mem::swap(&mut v.baseline, &mut v.alternate_baseline);
                            v.report = None;
                            v.toggle_delta(cx);
                        }
                    })),
            );
        }
        let Some(now) = &s.current else {
            content.push(
                if s.failed {
                    empty(tr!("No data"), tr!("The comparison needs a finished scan."))
                } else {
                    empty(tr!("Collecting folder totals…"), tr!("Esc cancels"))
                }
                .into_any_element(),
            );
            return self.report_frame(width, head, content, cx);
        };
        let old = self.baseline.as_ref().filter(|b| b.path == now.path);
        let mut figures = div()
            .flex()
            .flex_1()
            .flex_wrap()
            .gap_x(px(26.))
            .gap_y(px(6.))
            .child(figure(tr!("Now"), format_bytes(now.total.bytes), INK))
            .child(figure(tr!("Files"), format_count(now.total.files), INK));
        if let Some(before) = old {
            let delta = now.total.bytes as i128 - before.total.bytes as i128;
            let files = now.total.files as i64 - before.total.files as i64;
            let tint = |n| if n == 0 { INK } else { tone(n) };
            figures = figures
                .child(figure(tr!("Before"), format_bytes(before.total.bytes), INK))
                .child(figure(tr!("Change in size"), signed(delta), tint(delta)))
                .child(figure(
                    tr!("Change in file count"),
                    signed_count(files),
                    INK,
                ));
        }
        content.push(
            div()
                .flex()
                .flex_none()
                .items_end()
                .gap(px(12.))
                .px(px(12.))
                .child(figures.pb(px(10.)))
                .child(scopes)
                .into_any_element(),
        );
        let limited = now.limited || old.is_some_and(|b| b.limited);
        let mut warnings = Vec::new();
        if now.total.partial || old.is_some_and(|o| o.total.partial) {
            warnings.push(tr!(
                "The scan was partial, so a missing entry does not confirm a deletion."
            ));
        }
        if limited {
            warnings.push(tr!(
                "The folder limit was exceeded. Only totals are available."
            ));
        }
        if !warnings.is_empty() {
            content.push(
                div()
                    .flex_none()
                    .px(px(12.))
                    .pb(px(8.))
                    .text_size(px(12.5))
                    .text_color(color(WARNING))
                    .child(warnings.join(" "))
                    .into_any_element(),
            );
        }
        let message = match (old, &self.baseline) {
            (None, Some(other)) => Some((
                tr!("The snapshot is of a different folder"),
                other.path.display().to_string(),
            )),
            (None, None) => Some((
                tr!("There is no snapshot yet"),
                tr!("Save a snapshot. After the next scan of this folder you will see here what grew and what shrank.").into(),
            )),
            (Some(before), _) if Arc::ptr_eq(now, before) => Some((
                tr!("Snapshot saved"),
                tr!("Refresh the scan (F5) and come back here to see the changes.").into(),
            )),
            _ if s.rows.is_empty() && !limited => Some((
                tr!("No change"),
                tr!("Sizes and file counts are the same as in the snapshot.").into(),
            )),
            _ => None,
        };
        if let Some((title, hint)) = message {
            content.push(empty(title, hint).into_any_element());
            return self.report_frame(width, head, content, cx);
        }
        if limited {
            return self.report_frame(width, head, content, cx);
        }
        let mut filters = div()
            .flex()
            .flex_none()
            .flex_wrap()
            .items_center()
            .gap(px(4.))
            .px(px(12.))
            .pb(px(10.));
        for (i, label) in [
            tr!("All"),
            tr!("Growth"),
            tr!("Decrease"),
            tr!("New"),
            tr!("Removed"),
            tr!("Only file count"),
        ]
        .into_iter()
        .enumerate()
        {
            filters = filters.child(chip(("diff-mode", i), label, s.mode == i).on_click(
                cx.listener(move |v, _, _, cx| {
                    if let Some(s) = v.report.as_mut().and_then(|p| p.delta.as_mut()) {
                        s.select(i);
                        cx.notify();
                    }
                }),
            ));
        }
        let (up, down) = s.gross;
        filters = filters.child(
            div()
                .flex()
                .flex_1()
                .justify_end()
                .gap(px(14.))
                .text_size(px(12.5))
                .child(
                    div()
                        .text_color(color(WARNING))
                        .child(format!("+{}", format_bytes(up))),
                )
                .child(
                    div()
                        .text_color(color(SUCCESS))
                        .child(format!("−{}", format_bytes(down))),
                )
                .child(div().text_color(color(INK_DIM)).child(trn!(
                    s.visible.len() as u64,
                    "{0} item|{0} items",
                    format_count(s.visible.len() as u64)
                ))),
        );
        content.push(filters.into_any_element());
        let mut header = table::head_row()
            .child(table::head_cell(tr!("Folder"), None))
            .child(table::head_cell(tr!("Status"), Some(CELL)))
            .child(table::head_cell(tr!("Before"), Some(CELL)))
            .child(table::head_cell(tr!("Now"), Some(CELL)));
        for (i, label) in [tr!("Change"), tr!("Files")].into_iter().enumerate() {
            let on = s.by_files == (i == 1);
            header = header.child(
                table::head_cell(
                    if on {
                        format!("{label} ↓")
                    } else {
                        label.into()
                    },
                    Some(CELL),
                )
                .id(("delta-order", i))
                .role(Role::Button)
                .cursor_pointer()
                .when(on, |el| el.text_color(color(LINK)))
                .hover(|s| s.text_color(color(INK)))
                .on_click(cx.listener(move |v, _, _, cx| {
                    if let Some(s) = v.report.as_mut().and_then(|p| p.delta.as_mut()) {
                        s.by_files = i == 1;
                        s.select(s.mode);
                        cx.notify();
                    }
                })),
            );
        }
        content.push(header.into_any_element());
        if s.visible.is_empty() {
            content.push(empty(tr!("No changes of this kind"), "").into_any_element());
            return self.report_frame(width, head, content, cx);
        }
        let list = uniform_list(
            ("change-list", s.mode + usize::from(s.by_files) * 6),
            s.visible.len(),
            cx.processor(|v, range: Range<usize>, _, cx| v.delta_rows(range, cx)),
        )
        .flex_1()
        .min_h_0()
        .w_full();
        content.push(list.into_any_element());
        self.report_frame(width, head, content, cx)
    }

    fn delta_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some((p, s)) = self
            .report
            .as_ref()
            .and_then(|p| Some((p, p.delta.as_ref()?)))
        else {
            return Vec::new();
        };
        range
            .filter_map(|index| {
                let r = s.rows.get(*s.visible.get(index)?)?;
                let mut row = table::body_row(("delta", index), false, r.target.is_some())
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap(px(8.))
                            .child(kit::folder_icon(15.))
                            .child(
                                div()
                                    .truncate()
                                    .when(r.target.is_none(), |el| el.text_color(color(INK_DIM)))
                                    .child(r.name.clone()),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(CELL))
                            .text_right()
                            .text_size(px(12.5))
                            .text_color(color(INK_DIM))
                            .child(r.status()),
                    )
                    .child(panels::number(size_text(r.before), CELL))
                    .child(panels::number(size_text(r.now), CELL))
                    .child(
                        panels::number(signed(r.delta()), CELL).text_color(color(tone(r.delta()))),
                    )
                    .child(panels::number(signed_count(r.file_delta()), CELL));
                if let Some(id) = r.target {
                    let key = p.key;
                    row = row.on_click(cx.listener(move |v, _, _, cx| {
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
            .collect()
    }
}
