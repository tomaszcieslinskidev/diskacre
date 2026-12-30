//! Renders the whole view in memory, without a window or a pointer.
//! Run with `cargo test --features gui-test`.
use super::*;
use gpui::{TestAppContext, VisualTestContext};

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sample(label: &str) -> Dir {
    let dir = Dir(std::env::temp_dir().join(format!("disk-ui-{}-{label}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    for folder in ["alpha", "beta\\inner", "empty"] {
        std::fs::create_dir_all(dir.0.join(folder)).unwrap();
    }
    for (name, size) in [
        ("alpha\\film.mkv", 90_000),
        ("alpha\\film copy.mkv", 90_000),
        ("alpha\\notes.tmp", 3_000),
        ("beta\\inner\\photo.jpg", 60_000),
        (
            "beta\\a very long file name that has to be shortened.pdf",
            40_000,
        ),
        ("top.zip", 20_000),
        ("zero", 0),
    ] {
        std::fs::write(dir.0.join(name), vec![7; size]).unwrap();
    }
    dir
}

type View = gpui::Entity<AppView>;

fn open<'a>(
    dir: &std::path::Path,
    settings: Settings,
    cx: &'a mut TestAppContext,
) -> (View, &'a mut VisualTestContext) {
    let path = dir.to_path_buf();
    let (view, cx) =
        cx.add_window_view(move |window, cx| AppView::new(path, 2, (settings, None), window, cx));
    cx.simulate_resize(size(px(1300.), px(850.)));
    (view, cx)
}

fn frame(view: &View, cx: &mut VisualTestContext) {
    view.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
}

fn scan(view: &View, cx: &mut VisualTestContext) {
    view.update(cx, |v, cx| {
        v.model.start_scan();
        v.model.wait_for_scan();
        cx.notify();
    });
    cx.run_until_parked();
}

fn find(view: &View, cx: &mut VisualTestContext, path: PathBuf) -> NodeId {
    view.update(cx, |v, _| v.model.find_path(&path).unwrap())
}

#[gpui::test]
fn every_view_and_panel_renders(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let dir = sample("views");
    let mut settings = Settings {
        details_open: true,
        tile_counts: true,
        columns: Columns {
            allocated: true,
            ..Columns::default()
        },
        ..Settings::default()
    };
    settings.toggle_favorite(&dir.0.display().to_string());
    let (view, cx) = open(&dir.0, settings, cx);
    frame(&view, cx);
    scan(&view, cx);
    let alpha = find(&view, cx, dir.0.join("alpha"));
    let film = find(&view, cx, dir.0.join("alpha\\film.mkv"));
    for mode in [ViewMode::List, ViewMode::Map, ViewMode::Split] {
        for (w, h) in [(1300., 850.), (760., 480.), (2400., 1300.)] {
            cx.simulate_resize(size(px(w), px(h)));
            view.update(cx, |v, _| v.model.set_view_mode(mode));
            frame(&view, cx);
        }
    }
    view.update(cx, |v, _| {
        // A nested file points at the row of its folder.
        assert!(v.model.select_node(film));
        assert_eq!(v.model.selected_branch(), Some(alpha));
        v.spotlight = Some(Spotlight::Extension("MKV".into()));
        let rows = v.branches.rows(
            &v.model.metadata_source().unwrap().0.read().unwrap().tree,
            v.model.view_revision(),
        );
        assert_eq!(rows.len(), 4);
    });
    frame(&view, cx);
    for command in [
        Command::Settings,
        Command::Diagnostics,
        Command::History,
        Command::Shortcuts,
        Command::Recycle,
        Command::Toggle(Toggle::Tree),
        Command::Toggle(Toggle::Allocation),
        Command::Toggle(Toggle::Legend),
        Command::Toggle(Toggle::Details),
        Command::HighlightExtension,
    ] {
        view.update(cx, |v, cx| {
            v.model.select_node(film);
            v.run(command, cx);
        });
        frame(&view, cx);
        view.update(cx, |v, _| v.close_overlay());
    }
    view.update(cx, |v, cx| {
        let at = point(px(1290.), px(840.));
        v.open_menu_for(film, at, cx);
        assert!(v.menu.is_some());
    });
    frame(&view, cx);
    view.update(cx, |v, cx| {
        v.close_overlay();
        v.record_scan(cx);
        v.record_scan(cx);
        assert_eq!(v.settings.history.len(), 1);
        v.model.set_focus(Focus::FilterName);
        v.model
            .set_filter_field(crate::app::FilterField::Name, "*.mkv");
        cx.notify();
    });
    frame(&view, cx);
}

#[gpui::test]
fn reports_and_duplicates_render_and_follow_removals(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let dir = sample("reports");
    let (view, cx) = open(&dir.0, Settings::default(), cx);
    scan(&view, cx);
    view.update(cx, |v, cx| v.toggle_report(cx));
    cx.run_until_parked();
    for page in 0..crate::analysis::PAGES {
        view.update(cx, |v, cx| {
            assert!(v.report.is_some());
            v.report_page(page, cx);
        });
        frame(&view, cx);
    }
    view.update(cx, |v, cx| v.toggle_delta(cx));
    cx.run_until_parked();
    view.update(cx, |v, cx| v.find_identical(1, cx));
    cx.run_until_parked();
    frame(&view, cx);
    let copy = find(&view, cx, dir.0.join("alpha\\film copy.mkv"));
    view.update(cx, |v, cx| {
        assert!(!v.working() && v.report.is_some());
        v.pick_report_files(true, cx);
        // Nothing is removed here: the dialog alone must not touch files.
        v.ask_recycle(vec![copy]);
        assert!(v.dialog.is_some());
        v.close_overlay();
    });
    assert!(dir.0.join("alpha\\film copy.mkv").exists());
    std::fs::remove_file(dir.0.join("alpha\\film copy.mkv")).unwrap();
    view.update(cx, |v, _| {
        assert_eq!(v.model.forget(&[copy]), 1);
    });
    frame(&view, cx);
    view.update(cx, |v, cx| {
        assert!(v.report.is_some());
        v.report = None;
        v.model.set_focus(Focus::Results);
        cx.notify();
    });
    frame(&view, cx);
}

#[gpui::test]
fn types_renaming_and_stored_scans_work_together(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let dir = sample("types");
    let settings = Settings {
        details_open: true,
        ..Settings::default()
    };
    let (view, cx) = open(&dir.0, settings, cx);
    cx.simulate_resize(size(px(1500.), px(900.)));
    scan(&view, cx);
    cx.simulate_keystrokes("ctrl-4");
    frame(&view, cx);
    view.update(cx, |v, cx| {
        assert!(v.shows_types());
        v.copy_report(cx);
        // The neighbouring view opens instead of closing both.
        v.toggle_report(cx);
        assert!(v.report.is_some() && !v.shows_types());
    });
    let table = cx.read_from_clipboard().unwrap().text().unwrap();
    assert!(
        table.to_lowercase().contains("mkv") && table.contains("Wideo"),
        "{table}"
    );
    frame(&view, cx);

    let film = dir.0.join("alpha\\film.mkv");
    let id = find(&view, cx, film.clone());
    view.update(cx, |v, _| assert!(v.model.select_node(id)));
    cx.simulate_keystrokes("f2");
    view.update(cx, |v, _| {
        assert!(matches!(&v.dialog, Some(commands::Dialog::Rename(r)) if r.name == "film.mkv"));
    });
    // Keys of the dialog type and never reach the window behind it.
    cx.simulate_keystrokes("ctrl-backspace ctrl-backspace n o w y enter");
    assert!(!film.exists() && dir.0.join("alpha\\nowy").exists());
    frame(&view, cx);
    view.update(cx, |v, _| {
        assert_eq!(v.model.node_name(id).as_deref(), Some("nowy"));
        assert!(
            v.dialog.is_none() && v.report.is_some(),
            "the report is built again"
        );
    });

    let file = dir.0.join("wynik.adskan");
    let before = view.update(cx, |v, _| {
        let (data, base) = v.model.metadata_source().unwrap();
        let (done, stop) = Default::default();
        crate::archive::save(&data, &base, 1_700_000_000, &file, &done, &stop).unwrap();
        let status = v.model.status_view();
        v.open_scan(file.clone());
        (status.files, status.directories, status.bytes_text.clone())
    });
    view.update(cx, |v, _| v.model.wait_for_scan());
    cx.run_until_parked();
    frame(&view, cx);
    view.update(cx, |v, cx| {
        let status = v.model.status_view();
        assert!(status.detail.contains("Zapisany skan"), "{}", status.detail);
        assert_eq!(
            before,
            (status.files, status.directories, status.bytes_text.clone())
        );
        assert_eq!(v.model.saved_time(), Some(1_700_000_000));
        let id = v.model.find_path(&dir.0.join("alpha\\nowy")).unwrap();
        v.ask_recycle(vec![id]);
        assert!(matches!(&v.dialog, Some(commands::Dialog::Recycle(_))));
        v.close_overlay();
        let days = v.settings.history.len();
        v.record_scan(cx);
        assert_eq!(
            v.settings.history.len(),
            days,
            "an opened scan is not a new one"
        );
    });
}

#[gpui::test]
fn the_details_button_acts_at_once(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let dir = sample("details");
    for remembered in [false, true] {
        let settings = Settings {
            details_open: remembered,
            ..Settings::default()
        };
        let (view, cx) = open(&dir.0, settings, cx);
        cx.simulate_resize(size(px(1240.), px(800.)));
        scan(&view, cx);
        let shown = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| view.read(cx).frame(window).details > 0.)
        };
        assert_eq!(shown(cx), remembered);
        for on in [!remembered, remembered] {
            // The key, the menu and both buttons end in the same command.
            cx.simulate_keystrokes("ctrl-p");
            frame(&view, cx);
            assert_eq!(shown(cx), on);
            view.update(cx, |v, _| assert_eq!(v.current_settings().details_open, on));
        }
        view.update(cx, |v, _| {
            v.model.toggle_details();
        });
        assert_eq!(shown(cx), !remembered);
    }
}

#[gpui::test]
fn keyboard_drives_the_list_and_never_confirms_a_removal(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let dir = sample("keys");
    let (view, cx) = open(&dir.0, Settings::default(), cx);
    scan(&view, cx);
    cx.simulate_keystrokes("home shift-down shift-down");
    view.update(cx, |v, _| assert_eq!(v.model.marked_summary().0, 3));
    cx.simulate_keystrokes("delete enter space");
    view.update(cx, |v, _| {
        assert!(matches!(v.dialog, Some(commands::Dialog::Recycle(_))));
    });
    cx.simulate_keystrokes("escape");
    view.update(cx, |v, _| assert!(v.dialog.is_none()));
    assert!(dir.0.join("alpha").exists() && dir.0.join("top.zip").exists());
    cx.simulate_keystrokes("escape ctrl-3 ctrl-b");
    view.update(cx, |v, _| {
        assert_eq!(v.model.marked_summary().0, 0);
        assert_eq!(v.model.view_mode(), ViewMode::Map);
        assert!(!v.settings.tree_open);
    });
    cx.simulate_keystrokes("ctrl-1 home enter");
    view.update(cx, |v, _| {
        assert_eq!(v.model.breadcrumb().len(), 2);
        assert_eq!(v.model.view_mode(), ViewMode::List);
    });
    cx.simulate_keystrokes("backspace");
    view.update(cx, |v, _| assert_eq!(v.model.breadcrumb().len(), 1));
}

/// Frame times of the whole view. `DISK_VIEW_ROOT` names the folder to scan.
#[gpui::test]
#[ignore = "Release benchmark: DISK_VIEW_ROOT, plus a flat synthetic folder"]
fn measure_frames(cx: &mut TestAppContext) {
    use std::time::{Duration, Instant};
    fn report(label: &str, mut times: Vec<f64>) {
        times.sort_by(f64::total_cmp);
        let at = |q: f64| times[((times.len() - 1) as f64 * q) as usize];
        println!(
            "FRAME {label}: n={} median={:.2} p95={:.2} max={:.2} ms",
            times.len(),
            at(0.5),
            at(0.95),
            at(1.)
        );
    }
    fn timed(run: impl FnOnce()) -> f64 {
        let start = Instant::now();
        run();
        start.elapsed().as_secs_f64() * 1000.
    }
    /// Lets background builds finish. Returns the longest update meanwhile.
    fn settle(view: &View, cx: &mut VisualTestContext) -> f64 {
        let mut longest = 0_f64;
        while view.update(cx, |v, _| v.model.building()) {
            std::thread::sleep(Duration::from_millis(1));
            longest = longest.max(timed(|| {
                view.update(cx, |v, cx| {
                    if v.model.poll() {
                        cx.notify();
                    }
                })
            }));
        }
        longest
    }
    cx.executor().allow_parking();
    let root = std::env::var("DISK_VIEW_ROOT").expect("DISK_VIEW_ROOT");
    let (view, cx) = open(root.as_ref(), Settings::default(), cx);
    cx.simulate_resize(size(px(1900.), px(1000.)));
    view.update(cx, |v, _| {
        v.model.set_view_mode(ViewMode::Split);
        v.model.set_map_levels(4);
    });
    frame(&view, cx);
    let workers: usize = std::env::var("DISK_VIEW_WORKERS").map_or(16, |n| n.parse().unwrap());
    view.update(cx, |v, _| {
        let source = v.model.source_input().to_owned();
        v.model = crate::app::AppModel::with_source(source, workers);
        v.model.set_view_mode(ViewMode::Split);
        v.model.set_map_levels(4);
        v.model.build_in_background();
    });
    let mut live = Vec::new();
    let mut polls = Vec::new();
    for round in 0..3 {
        live.push(timed(|| {
            view.update(cx, |v, cx| {
                assert!(v.model.start_scan());
                cx.notify();
            })
        }));
        println!("FRAME start {round}: {:.2} ms", live.pop().unwrap());
        while view.update(cx, |v, _| v.model.is_scanning()) {
            std::thread::sleep(Duration::from_millis(8));
            polls.push(timed(|| {
                view.update(cx, |v, cx| {
                    v.model.poll();
                    cx.notify();
                })
            }));
        }
        settle(&view, cx);
        frame(&view, cx);
    }
    report("during scan", polls);
    // One action: the longest time the window is busy and the time to the result.
    let act_once = |cx: &mut VisualTestContext, act: &mut dyn FnMut(&mut AppView)| {
        let start = Instant::now();
        let first = timed(|| {
            view.update(cx, |v, cx| {
                act(v);
                cx.notify();
            })
        });
        let later = settle(&view, cx);
        (first.max(later), start.elapsed().as_secs_f64() * 1000.)
    };
    let show = |label: &str, times: Vec<(f64, f64)>| {
        let (busy, ready) = times.into_iter().unzip();
        report(&format!("{label}, busy"), busy);
        report(&format!("{label}, ready"), ready);
    };
    let run =
        |cx: &mut VisualTestContext, label: &str, act: &mut dyn FnMut(&mut AppView, usize)| {
            let times = (0..20).map(|i| act_once(cx, &mut |v| act(v, i))).collect();
            show(label, times);
        };
    run(cx, "repeat", &mut |_, _| {});
    run(cx, "layout", &mut |v, i| {
        v.model.set_map_levels(3 + (i % 2) as u8);
    });
    run(cx, "sort", &mut |v, i| {
        v.model.sort_rows(if i % 2 == 0 {
            crate::app::SortColumn::Name
        } else {
            crate::app::SortColumn::Size
        });
    });
    run(cx, "enter and leave", &mut |v, i| {
        if i % 2 == 0 {
            let id = v.model.visible_rows(0..1)[0].id;
            v.model.open_folder(id);
        } else {
            v.model.go_up();
        }
    });
    let bounds = view.update(cx, |v, _| v.map_bounds.get());
    let times = (0..60)
        .map(|i| {
            let at = point(
                bounds.origin.x + px(20. + i as f32 * 17.),
                bounds.origin.y + px(30. + (i % 7) as f32 * 40.),
            );
            timed(|| cx.simulate_mouse_move(at, None, gpui::Modifiers::default()))
        })
        .collect();
    report("map hover", times);
    // One folder with a million files.
    view.update(cx, |v, _| {
        let (data, _) = v.model.metadata_source().unwrap();
        let mut data = data.write().unwrap();
        let root = data.tree.root();
        let flat = data.tree.add_dir(root, &[70]);
        for i in 0..1_000_000_u64 {
            let name: Vec<u16> = format!("f{:07}.dat", i * 7919 % 1_000_000)
                .encode_utf16()
                .collect();
            data.tree
                .add_file(flat, &name, Some(1 + i * 7919 % 100_003));
        }
        data.tree.seal_dir(flat);
        data.tree.finalize();
        data.revision += 1;
    });
    let times = (0..6)
        .map(|_| {
            view.update(cx, |v, _| {
                v.model.poll();
                let root = v.model.breadcrumb()[0].id;
                if v.model.folder() != Some(root) {
                    v.model.open_folder(root);
                }
            });
            settle(&view, cx);
            frame(&view, cx);
            act_once(cx, &mut |v| {
                let (data, _) = v.model.metadata_source().unwrap();
                let flat = {
                    let data = data.read().unwrap();
                    let tree = &data.tree;
                    tree.children(tree.root()).last().unwrap()
                };
                assert!(v.model.open_folder(flat));
            })
        })
        .collect();
    show("open a million files", times);
    run(cx, "sort a million files", &mut |v, i| {
        v.model.sort_rows(if i % 2 == 0 {
            crate::app::SortColumn::Name
        } else {
            crate::app::SortColumn::Size
        });
    });
    run(cx, "filter a million files", &mut |v, i| {
        v.model.set_filter_field(
            crate::app::FilterField::Name,
            if i % 2 == 0 { "12" } else { "123" },
        );
    });
    let last = timed(|| {
        view.update(cx, |v, _| {
            v.model = crate::app::AppModel::new(1);
        })
    });
    println!("FRAME drop a result: {last:.2} ms");
}
