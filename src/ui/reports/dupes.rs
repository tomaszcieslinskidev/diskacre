//! Files with identical contents, grouped, with safe selection of copies.
use super::*;
use crate::dedup::{self, Outcome, Progress};
use std::collections::BTreeSet;

/// Groups shown at once. The summary still covers all of them.
const SHOWN: usize = 5000;

#[derive(Clone, Copy)]
enum Line {
    Group(usize),
    File(usize, usize),
}

pub(super) struct State {
    min: u64,
    progress: Arc<Progress>,
    outcome: Option<Outcome>,
    lines: Vec<Line>,
    picked: BTreeSet<NodeId>,
    picked_bytes: u128,
}

impl State {
    pub(super) fn ticked(&self) -> Vec<NodeId> {
        self.picked.iter().copied().collect()
    }

    pub(super) fn new(min: u64) -> Self {
        Self {
            min,
            progress: Default::default(),
            outcome: None,
            lines: Vec::new(),
            picked: BTreeSet::new(),
            picked_bytes: 0,
        }
    }

    pub(super) fn running(&self) -> bool {
        self.outcome.is_none()
    }

    fn arrange(&mut self) {
        self.lines.clear();
        let Some(outcome) = &self.outcome else {
            return;
        };
        for (g, group) in outcome.groups.iter().enumerate().take(SHOWN) {
            self.lines.push(Line::Group(g));
            self.lines
                .extend((0..group.members.len()).map(|m| Line::File(g, m)));
        }
    }

    fn sum(&mut self) {
        let Some(outcome) = &self.outcome else {
            return;
        };
        self.picked_bytes = outcome
            .groups
            .iter()
            .flat_map(|g| g.members.iter().map(move |m| (m.id, g.size)))
            .filter(|(id, _)| self.picked.contains(id))
            .map(|(_, size)| u128::from(size))
            .sum();
    }

    /// Removes files that left the tree and groups without copies.
    pub(super) fn prune(&mut self, alive: impl Fn(NodeId) -> bool) {
        if let Some(outcome) = &mut self.outcome {
            for group in &mut outcome.groups {
                group.members.retain(|m| alive(m.id));
                let files: BTreeSet<_> = group.members.iter().map(|m| m.file).collect();
                group.files = files.len() as u32;
            }
            outcome.groups.retain(|g| g.members.len() > 1);
            outcome.wasted = outcome.groups.iter().map(dedup::Group::wasted).sum();
        }
        self.picked.retain(|&id| alive(id));
        self.sum();
        self.arrange();
    }

    /// Groups in which no copy would remain after removing `ids`.
    fn lost(&self, ids: &[NodeId]) -> usize {
        let ids: BTreeSet<_> = ids.iter().copied().collect();
        self.outcome.as_ref().map_or(0, |outcome| {
            outcome
                .groups
                .iter()
                .filter(|g| g.members.iter().all(|m| ids.contains(&m.id)))
                .count()
        })
    }
}

impl AppView {
    /// Warns when a removal would take the last copy of some contents.
    pub(in crate::ui) fn lost_groups(&self, ids: &[NodeId]) -> Option<String> {
        let state = self.report.as_ref()?.dupes.as_ref()?;
        let lost = state.lost(ids);
        (lost > 0).then(|| {
            tr!("All copies are selected in this many groups: {0}. None of them will remain after deletion.", lost)
        })
    }

    pub(in crate::ui) fn find_identical(&mut self, min: u64, cx: &mut Context<Self>) {
        if self.model.is_scanning() {
            return;
        }
        let (Some(key), Some((data, base))) = (
            self.model.scan_generation().zip(self.model.folder()),
            self.model.metadata_source(),
        ) else {
            return;
        };
        self.clear_map_hover();
        self.model.set_focus(Focus::Results);
        let token = Arc::new(AtomicBool::new(false));
        let state = State::new(min);
        let progress = state.progress.clone();
        let mut panel = Panel::new(key, token.clone(), tr!("Identical files").into());
        panel.dupes = Some(state);
        self.report = Some(panel);
        let cancel = token.clone();
        let job = cx
            .background_executor()
            .spawn(async move { dedup::find(&data, &base, key.1, min, &progress, &cancel) });
        cx.spawn(async move |entity, cx| {
            let result = job.await;
            let _ = entity.update(cx, |v, cx| {
                if let Some(panel) = v.report.as_mut()
                    && Arc::ptr_eq(&panel.token, &token)
                    && let Some(state) = &mut panel.dupes
                {
                    if result.is_none() {
                        v.report = None;
                    } else {
                        state.outcome = result;
                        state.arrange();
                    }
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn dupes(&mut self) -> Option<&mut State> {
        self.report.as_mut()?.dupes.as_mut()
    }

    pub(super) fn pick_redundant(&mut self, cx: &mut Context<Self>) {
        let Some((data, _)) = self.model.metadata_source() else {
            return;
        };
        let Some(state) = self.dupes() else {
            return;
        };
        let Some(outcome) = &state.outcome else {
            return;
        };
        let data = data.read().unwrap_or_else(|e| e.into_inner());
        // An unknown time must not make a file look like the oldest one.
        let time = |id| data.tree.modified(id).unwrap_or(u32::MAX);
        state.picked = outcome
            .groups
            .iter()
            .take(SHOWN)
            .flat_map(|g| g.redundant(time))
            .collect();
        state.sum();
        cx.notify();
    }

    pub(super) fn clear_dupes(&mut self, cx: &mut Context<Self>) {
        if let Some(state) = self.dupes() {
            state.picked.clear();
            state.picked_bytes = 0;
            cx.notify();
        }
    }

    pub(in crate::ui) fn recycle_dupes(&mut self, cx: &mut Context<Self>) {
        if let Some(state) = self.dupes()
            && !state.picked.is_empty()
        {
            let ids = state.picked.iter().copied().collect();
            self.ask_recycle(ids);
            cx.notify();
        }
    }

    pub(super) fn copy_dupes(&mut self, cx: &mut Context<Self>) {
        let mut text = format!("{}\r\n", tr!("Group;Path;Bytes;Separate file"));
        let mut count = 0;
        if let Some(state) = self.report.as_ref().and_then(|p| p.dupes.as_ref())
            && let Some(outcome) = &state.outcome
        {
            for (g, group) in outcome.groups.iter().enumerate().take(SHOWN) {
                for member in &group.members {
                    if !state.picked.is_empty() && !state.picked.contains(&member.id) {
                        continue;
                    }
                    let Some(path) = self.model.path_of(member.id) else {
                        continue;
                    };
                    let _ = write!(text, "{};", g + 1);
                    crate::export::csv_field(&mut text, &path.display().to_string());
                    let _ = write!(text, ";{};{}\r\n", group.size, member.file + 1);
                    count += 1;
                }
            }
        }
        if count > 0 {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
            self.notice = Some(
                trn!(
                    count,
                    "Copied {0} CSV row|Copied {0} CSV rows",
                    format_count(count)
                )
                .into(),
            );
            cx.notify();
        }
    }

    pub(super) fn render_dupes(
        &self,
        state: &State,
        width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut actions = Vec::new();
        if state.outcome.is_some() {
            actions.push(
                chip("dupes-csv", tr!("Copy CSV"), false)
                    .on_click(cx.listener(|v, _, _, cx| v.copy_dupes(cx)))
                    .into_any_element(),
            );
        }
        let head = table::Head {
            title: tr!("Duplicates").into(),
            note: tr!(
                "Files with identical contents, compared by the SHA-256 hash of the whole file"
            )
            .into(),
            back: false,
            nav: true,
            actions,
        };
        let mut sizes = div().flex().flex_none().flex_wrap().gap(px(4.));
        for (i, (value, label)) in MIN_SIZES.into_iter().enumerate() {
            let min = state.min;
            sizes = sizes.child(
                chip(("dupes-min", i), crate::lang::get(label), min == value).on_click(
                    cx.listener(move |v, _, _, cx| {
                        if min != value {
                            v.find_identical(value, cx);
                        }
                    }),
                ),
            );
        }
        let bar = |left: Div| {
            div()
                .flex()
                .flex_none()
                .items_end()
                .justify_between()
                .gap(px(12.))
                .px(px(12.))
                .pb(px(10.))
                .child(left.flex_1().min_w_0())
                .child(sizes)
                .into_any_element()
        };
        let Some(outcome) = &state.outcome else {
            let (stage, done, total) = state.progress.read();
            let ratio = done as f64 / total.max(1) as f64;
            let (text, ratio) = match stage {
                0 => (tr!("Looking for files of equal size…").to_owned(), 0.),
                1 => (
                    tr!(
                        "Comparing the beginnings and ends of files: {0} of {1}",
                        format_count(done),
                        format_count(total)
                    ),
                    ratio,
                ),
                _ => (
                    tr!(
                        "Comparing whole contents: {0} of {1}",
                        format_bytes(done.into()),
                        format_bytes(total.into())
                    ),
                    ratio,
                ),
            };
            let progress = div()
                .flex()
                .flex_col()
                .flex_1()
                .items_center()
                .justify_center()
                .gap(px(12.))
                .p(px(24.))
                .child(div().text_color(color(INK_SOFT)).child(text))
                .child(kit::meter(ratio.min(1.) as f32, 6., LINK).w(px(420.)))
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(color(INK_DIM))
                        .child(tr!("Esc cancels")),
                );
            let content = vec![bar(div()), progress.into_any_element()];
            return self.report_frame(width, head, content, cx);
        };
        let mut figures = div()
            .flex()
            .flex_wrap()
            .gap_x(px(26.))
            .gap_y(px(6.))
            .child(figure(
                tr!("Reclaimable"),
                format_bytes(outcome.wasted),
                if outcome.wasted > 0 { WARNING } else { INK },
            ))
            .child(figure(
                tr!("Groups"),
                format_count(outcome.groups.len() as u64),
                INK,
            ))
            .child(figure(
                tr!("Compared"),
                format_count(outcome.candidates),
                INK,
            ))
            .child(figure(
                tr!("Read"),
                format_bytes(outcome.hashed_bytes.into()),
                INK,
            ));
        if outcome.skipped > 0 {
            figures = figures.child(figure(
                tr!("Skipped"),
                format_count(outcome.skipped),
                WARNING,
            ));
        }
        let mut content = vec![bar(figures)];
        let mut limits = Vec::new();
        if outcome.partial {
            limits.push(tr!("The scan did not cover all files.").to_owned());
        }
        if outcome.skipped > 0 {
            limits.push(
                tr!("Files that are locked, changed or kept in the cloud were skipped.").to_owned(),
            );
        }
        if outcome.truncated {
            limits.push(tr!("The 2 million largest files were compared.").to_owned());
        }
        if outcome.groups.len() > SHOWN {
            limits.push(tr!("The list shows the first {0} groups.", SHOWN));
        }
        if !limits.is_empty() {
            content.push(
                div()
                    .flex_none()
                    .px(px(12.))
                    .pb(px(8.))
                    .text_size(px(12.5))
                    .text_color(color(WARNING))
                    .child(limits.join(" "))
                    .into_any_element(),
            );
        }
        if state.lines.is_empty() {
            content.push(
                empty(
                    tr!("No duplicates"),
                    tr!("No two files of the chosen size or larger have the same contents."),
                )
                .into_any_element(),
            );
            return self.report_frame(width, head, content, cx);
        }
        let list = uniform_list(
            "dupes",
            state.lines.len(),
            cx.processor(|v, range: Range<usize>, _, cx| v.dupe_rows(range, cx)),
        )
        .flex_1()
        .min_h_0()
        .w_full();
        content.push(list.into_any_element());
        let picked = state.picked.len();
        let mut bottom = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .h(px(40.))
            .px(px(12.))
            .bg(color(PANEL))
            .border_t_1()
            .border_color(color(LINE));
        if picked == 0 {
            bottom = bottom
                .child(
                    chip("dupes-pick", tr!("Select extra copies"), false)
                        .on_click(cx.listener(|v, _, _, cx| v.pick_redundant(cx))),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.5))
                        .text_color(color(INK_DIM))
                        .child(tr!("Keeps the oldest file of each group")),
                );
        } else {
            bottom = bottom
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .child(tr!(
                            "Selected {0}, {1}",
                            format_count(picked as u64),
                            format_bytes(state.picked_bytes)
                        )),
                )
                .child(
                    chip("dupes-none", tr!("Deselect"), false)
                        .on_click(cx.listener(|v, _, _, cx| v.clear_dupes(cx))),
                )
                .child(
                    chip("dupes-recycle", tr!("Move to Recycle Bin…"), true)
                        .on_click(cx.listener(|v, _, _, cx| v.recycle_dupes(cx))),
                );
        }
        content.push(bottom.into_any_element());
        self.report_frame(width, head, content, cx)
    }

    fn dupe_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(state) = self.report.as_ref().and_then(|p| p.dupes.as_ref()) else {
            return Vec::new();
        };
        let Some(outcome) = &state.outcome else {
            return Vec::new();
        };
        let mut rows = Vec::with_capacity(range.len());
        for index in range {
            let Some(&line) = state.lines.get(index) else {
                break;
            };
            let base = div()
                .id(("dupe", index))
                .flex()
                .items_center()
                .w_full()
                .h(px(table::ROW))
                .px(px(12.))
                .gap(px(10.));
            rows.push(match line {
                Line::Group(g) => {
                    let group = &outcome.groups[g];
                    let text = if group.files < 2 {
                        tr!(
                            "{0} hard links to one file, no space is wasted",
                            group.members.len()
                        )
                    } else {
                        tr!(
                            "{0} entries, {1} separate files",
                            group.members.len(),
                            group.files
                        )
                    };
                    base.bg(color(PANEL))
                        .border_t_1()
                        .border_color(color(LINE))
                        .child(
                            div()
                                .font_family(MONO)
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(format_bytes(group.size.into())),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(color(INK_MUTED))
                                .child(text),
                        )
                        .when(group.files > 1, |el| {
                            el.child(
                                div()
                                    .flex_none()
                                    .text_color(color(WARNING))
                                    .child(tr!("{0} to reclaim", format_bytes(group.wasted()))),
                            )
                        })
                        .into_any_element()
                }
                Line::File(g, m) => {
                    let group = &outcome.groups[g];
                    let member = group.members[m];
                    let id = member.id;
                    let picked = state.picked.contains(&id);
                    let path = self
                        .model
                        .path_of(id)
                        .map_or(String::new(), |p| p.display().to_string());
                    let time = self.model.modified(id);
                    let linked = group
                        .members
                        .iter()
                        .filter(|o| o.file == member.file)
                        .count()
                        > 1;
                    base.bg(color(if picked { ROW_ACTIVE } else { CANVAS }))
                        .cursor_pointer()
                        .hover(|el| el.bg(color(HOVER)))
                        .child(table::tick(picked))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(color(INK_SOFT))
                                .child(path),
                        )
                        .when(linked && group.files > 1, |el| {
                            el.child(
                                div()
                                    .flex_none()
                                    .text_size(px(12.))
                                    .text_color(color(INK_DIM))
                                    .child(tr!("link, file {0}", member.file + 1)),
                            )
                        })
                        .child(super::super::panels::number(
                            crate::metadata::stamp(time),
                            124.,
                        ))
                        .on_click(cx.listener(move |v, event: &ClickEvent, _, cx| {
                            if event.click_count() >= 2 {
                                v.go_to_entry(id, cx);
                                return;
                            }
                            v.model.select_node(id);
                            if let Some(state) = v.dupes() {
                                if !state.picked.remove(&id) {
                                    state.picked.insert(id);
                                }
                                state.sum();
                            }
                            cx.notify();
                        }))
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |v, event: &MouseDownEvent, _, cx| {
                                v.open_entry_menu(vec![id], event.position, cx);
                            }),
                        )
                        .into_any_element()
                }
            });
        }
        rows
    }
}

pub(super) const MIN_SIZES: [(u64, &str); 5] = [
    (1, "All"),
    (64 << 10, "From 64 KiB"),
    (1 << 20, "From 1 MiB"),
    (100 << 20, "From 100 MiB"),
    (1 << 30, "From 1 GiB"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dedup::{Group, Member};
    use crate::tree::Tree;

    #[test]
    fn pruning_and_last_copy_checks_follow_the_groups() {
        let mut tree = Tree::new();
        let ids: Vec<_> = (0..5)
            .map(|i| tree.add_file(tree.root(), &[97 + i], Some(10)))
            .collect();
        let group = |members: &[(usize, u32)], files| Group {
            size: 10,
            files,
            members: members
                .iter()
                .map(|&(i, file)| Member { id: ids[i], file })
                .collect(),
        };
        let mut state = State::new(1);
        state.outcome = Some(Outcome {
            groups: vec![
                group(&[(0, 0), (1, 1), (2, 1)], 2),
                group(&[(3, 0), (4, 1)], 2),
            ],
            wasted: 20,
            ..Outcome::default()
        });
        state.arrange();
        assert_eq!(state.lines.len(), 7);
        assert_eq!(state.lost(&ids[..2]), 0);
        assert_eq!(state.lost(&ids), 2);
        state.picked = [ids[1], ids[4]].into();
        state.sum();
        assert_eq!(state.picked_bytes, 20);
        state.prune(|id| id != ids[0] && id != ids[4]);
        let outcome = state.outcome.as_ref().unwrap();
        // Only the two links to one file remain, so nothing is wasted.
        assert_eq!((outcome.groups.len(), outcome.wasted), (1, 0));
        assert_eq!((state.lines.len(), state.picked_bytes), (3, 10));
    }
}
