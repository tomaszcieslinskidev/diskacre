//! Page shown before the first scan, and the ways to choose what to scan.
use super::kit::{chip, meter, section};
use super::*;

const PAGE: f32 = 920.;
const MARGIN: f32 = 24.;
const GAP: f32 = 10.;
const CARD_LEAST: f32 = 340.;

/// Dragged from Explorer: the folder itself, or the folder of a file.
fn dropped_folder(paths: &[PathBuf]) -> Option<PathBuf> {
    let path = paths.first()?;
    if path.is_dir() {
        Some(path.clone())
    } else {
        path.parent().map(PathBuf::from)
    }
}

impl AppView {
    /// Drives, favourites and earlier scans.
    pub(super) fn start_page(&self, width: f32, cx: &mut Context<Self>) -> AnyElement {
        let page_width = (width - 2. * MARGIN).min(PAGE);
        // Two cards in a row, or one when they would get too narrow.
        let card = if page_width >= 2. * CARD_LEAST + GAP {
            (page_width - GAP) / 2.
        } else {
            page_width
        };
        let actions = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .child(
                chip("start-folder", tr!("Choose folder…"), false)
                    .on_click(cx.listener(|v, _, _, cx| v.pick_folder(cx))),
            )
            .child(
                chip("start-all", tr!("All drives"), false).on_click(cx.listener(|v, _, _, cx| {
                    v.model.start_all_drives();
                    cx.notify();
                })),
            )
            .child(
                chip("start-open", tr!("Open saved scan…"), false)
                    .on_click(cx.listener(|v, _, _, cx| v.run(Command::OpenScan, cx))),
            )
            .child(
                div()
                    .pl(px(6.))
                    .text_size(px(12.5))
                    .text_color(color(INK_DIM))
                    .child(tr!("You can also drag a folder into the window.")),
            );
        let mut drives = div().flex().flex_wrap().gap(px(GAP)).pt(px(6.));
        for (index, drive) in self.drives.iter().enumerate() {
            drives = drives.child(self.drive_card(index, drive, card, cx));
        }
        let mut page = div()
            .flex()
            .flex_col()
            .w(px(page_width))
            .child(
                div()
                    .pb(px(12.))
                    .text_size(px(22.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(tr!("What should we check?")),
            )
            .child(actions)
            .child(section(tr!("Drives")).pt(px(22.)))
            .child(drives);
        if !self.settings.favorites.is_empty() {
            page = page.child(section(tr!("Favorites")).pt(px(22.)));
            for (index, path) in self.settings.favorites.iter().enumerate() {
                page = page.child(self.favorite(index, path, cx));
            }
        }
        if !self.settings.history.is_empty() {
            page = page
                .child(section(tr!("Recent scans")).pt(px(22.)))
                .child(self.history_rows(8, cx));
        }
        div()
            .id("start-page")
            .flex()
            .flex_col()
            .items_center()
            .flex_1()
            .h_full()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .py(px(28.))
            .child(page)
            .into_any_element()
    }

    fn drive_card(
        &self,
        index: usize,
        drive: &DriveButton,
        width: f32,
        cx: &mut Context<Self>,
    ) -> Div {
        let (scan_root, mft_root) = (drive.name.clone(), drive.name.clone());
        let card = div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(width))
            .gap(px(10.))
            .p(px(14.))
            .rounded(px(6.))
            .border_1()
            .border_color(color(LINE))
            .bg(color(SURFACE));
        let (free, ratio, tint) = match drive.usage {
            Some((total, free)) => {
                let ratio = (total - free) as f32 / total as f32;
                let text = tr!(
                    "{0} free of {1}",
                    format_bytes(free.into()),
                    format_bytes(total.into())
                );
                (text, ratio, if ratio >= 0.9 { WARNING } else { LINK })
            }
            None => (tr!("capacity unknown").to_owned(), 0., LINK),
        };
        let mut row = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(
                div()
                    .text_size(px(17.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(drive.label.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .pl(px(6.))
                    .text_size(px(12.5))
                    .text_color(color(INK_MUTED))
                    .child(free),
            );
        if self.elevated {
            row = row.child(action_button(
                cx,
                ("quick-mft", index),
                tr!("MFT scan"),
                tr!(
                    "Read the file table of drive {0}. Fastest on NVMe drives",
                    mft_root
                ),
                ButtonState::new(ButtonKind::Secondary),
                move |model| {
                    model.set_source_input(&mft_root);
                    model.start_mft();
                },
            ));
        }
        row = row.child(action_button(
            cx,
            ("quick-scan", index),
            tr!("Scan"),
            tr!("Scan {0}", scan_root),
            ButtonState::new(ButtonKind::Primary),
            move |model| {
                model.set_source_input(&scan_root);
                model.start_scan();
            },
        ));
        card.child(row).child(meter(ratio, 8., tint))
    }

    /// Asks for a folder and scans it.
    pub(super) fn pick_folder(&mut self, cx: &mut Context<Self>) {
        if self.refuse_while_scanning(cx) {
            return;
        }
        let chosen = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!("Scan").into()),
        });
        cx.spawn(async move |entity, cx| {
            let result = chosen.await;
            let _ = entity.update(cx, |v, cx| match result {
                Ok(Ok(Some(paths))) => v.scan_dropped(&paths, cx),
                Ok(Err(error)) => {
                    v.model.set_message(tr!("Choosing a folder: {0}", error));
                    cx.notify();
                }
                _ => {}
            });
        })
        .detach();
    }

    fn refuse_while_scanning(&mut self, cx: &mut Context<Self>) -> bool {
        let scanning = self.model.is_scanning();
        if scanning {
            self.model.set_message(tr!(
                "A scan is running. Wait for it to finish or cancel it."
            ));
            cx.notify();
        }
        scanning
    }

    /// Scans a folder chosen in a dialog or dropped on the window.
    pub(super) fn scan_dropped(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        if self.refuse_while_scanning(cx) {
            return;
        }
        if let Some(folder) = dropped_folder(paths) {
            self.report = None;
            self.model.set_source_input(&folder.display().to_string());
            self.model.start_scan();
            self.model.set_focus(Focus::Results);
            cx.notify();
        }
    }

    /// Reads capacities in the background, because a sleeping disk answers late.
    pub(super) fn load_drives(&self, cx: &mut Context<Self>) {
        let roots: Vec<_> = self.drives.iter().map(|d| d.name.clone()).collect();
        for (index, root) in roots.into_iter().enumerate() {
            let job = cx
                .background_executor()
                .spawn(async move { drive_usage(&root) });
            cx.spawn(async move |entity, cx| {
                let usage = job.await;
                let _ = entity.update(cx, |v, cx| {
                    if v.drives[index].usage != usage {
                        v.drives[index].usage = usage;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    /// Free space of the drive that holds the open folder.
    pub(super) fn free_space(&self) -> Option<String> {
        self.model.folder()?;
        let path = self.model.path_text();
        let drive = self.drives.iter().find(|d| {
            path.get(..d.name.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(&d.name))
        })?;
        let (total, free) = drive.usage?;
        Some(tr!(
            "Drive {0} {1} free of {2}",
            drive.name.trim_end_matches('\\'),
            format_bytes(free.into()),
            format_bytes(total.into())
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dropped_file_means_its_folder() {
        let dir = std::env::temp_dir();
        let file = dir.join("missing-file.txt");
        assert_eq!(
            dropped_folder(std::slice::from_ref(&dir)),
            Some(dir.clone())
        );
        assert_eq!(
            dropped_folder(&[file]).map(|p| p.join("")),
            Some(dir.join(""))
        );
        assert_eq!(dropped_folder(&[]), None);
    }
}
