//! Pictures of every view, drawn by the real renderer in a window on the
//! second monitor. Nothing is clicked and no user settings are read.
//! `DISK_SHOT_ROOT` names the folder to scan, `DISK_SHOT_DIR` the output,
//! `DISK_SHOT_PART` one of `main`, `analysis`, `dupes` and `overlays`,
//! `DISK_SHOT_SIZE` the window (`1440x900`), `DISK_SHOT_ONLY` a part of a name,
//! `DISK_SHOT_LANG` the language (`de`).
use super::*;
use crate::lang::Lang;
use gpui::{AsyncApp, WindowHandle};
use std::path::Path;

struct Shots {
    cx: AsyncApp,
    window: WindowHandle<AppView>,
    out: PathBuf,
    only: Option<String>,
}

/// Writes a 32-bit BMP, which needs no encoder.
fn save(path: &Path, width: u32, height: u32, rgba: &[u8]) {
    let mut bytes = Vec::with_capacity(54 + rgba.len());
    bytes.extend(b"BM");
    bytes.extend((54 + rgba.len() as u32).to_le_bytes());
    bytes.extend([0; 4]);
    bytes.extend(54_u32.to_le_bytes());
    bytes.extend(40_u32.to_le_bytes());
    bytes.extend(width.to_le_bytes());
    bytes.extend((-(height as i32)).to_le_bytes());
    bytes.extend(1_u16.to_le_bytes());
    bytes.extend(32_u16.to_le_bytes());
    bytes.extend([0; 24]);
    for pixel in rgba.as_chunks::<4>().0 {
        bytes.extend([pixel[2], pixel[1], pixel[0], 255]);
    }
    std::fs::write(path, bytes).unwrap();
}

impl Shots {
    async fn pause(&self, ms: u64) {
        self.cx
            .background_executor()
            .timer(Duration::from_millis(ms))
            .await;
    }

    async fn act(&mut self, act: impl FnOnce(&mut AppView, &mut Context<AppView>)) {
        self.window
            .update(&mut self.cx, |v, _, cx| {
                act(v, cx);
                cx.notify();
            })
            .unwrap();
        self.settle().await;
    }

    async fn speak(&mut self, lang: Option<Lang>) {
        if lang.is_some() {
            self.window
                .update(&mut self.cx, |v, _, cx| v.set_language(lang, cx))
                .unwrap();
            self.settle().await;
        }
    }

    /// Waits for the scan, the views built in the background and the reports.
    async fn settle(&mut self) {
        loop {
            self.pause(120).await;
            let busy = self
                .window
                .update(&mut self.cx, |v, _, _| {
                    v.model.is_scanning() || v.model.building() || v.working() || v.report_loading()
                })
                .unwrap();
            if !busy {
                break;
            }
        }
        self.pause(120).await;
    }

    async fn shot(&mut self, name: &str) {
        if self
            .only
            .as_ref()
            .is_some_and(|only| !name.contains(only.as_str()))
        {
            return;
        }
        let image = self
            .cx
            .update_window(self.window.into(), |_, window, cx| {
                window.draw(cx).clear(cx);
                window.render_to_image()
            })
            .unwrap()
            .unwrap();
        save(
            &self.out.join(format!("{name}.bmp")),
            image.width(),
            image.height(),
            image.as_raw(),
        );
        println!("SHOT {name} {}x{}", image.width(), image.height());
    }
}

fn first_row(v: &AppView, dir: bool) -> Option<NodeId> {
    v.model
        .visible_rows(0..v.model.row_count())
        .iter()
        .find(|row| row.is_dir == dir)
        .map(|row| row.id)
}

async fn tour(s: &mut Shots, part: &str) {
    s.pause(300).await;
    let lang = std::env::var("DISK_SHOT_LANG")
        .ok()
        .map(|code| Lang::from_code(&code).expect("DISK_SHOT_LANG"));
    s.speak(lang).await;
    if part == "main" {
        s.shot("00-start").await;
    }
    // The scan runs in Polish, so the change has old texts to replace.
    s.speak(lang.map(|_| Lang::Polish)).await;
    s.act(|v, _| assert!(v.model.start_scan())).await;
    s.speak(lang).await;
    match part {
        "main" => main_views(s).await,
        "analysis" => analysis(s).await,
        "dupes" => dupes(s).await,
        _ => overlays(s).await,
    }
}

async fn main_views(s: &mut Shots) {
    s.shot("01-split").await;
    for (name, dir) in [("02-folder-details", true), ("03-file-details", false)] {
        s.act(move |v, _| {
            if let Some(id) = first_row(v, dir) {
                v.model.select_node(id);
            }
        })
        .await;
        s.shot(name).await;
    }
    s.act(|v, _| v.model.set_view_mode(ViewMode::List)).await;
    s.shot("04-list").await;
    s.act(|v, _| v.model.set_view_mode(ViewMode::Map)).await;
    s.shot("05-map").await;
    s.act(|v, cx| v.run(Command::Toggle(Toggle::Details), cx))
        .await;
    s.shot("06-details-hidden").await;
    s.act(|v, cx| {
        v.settings.tree_width = 341.;
        v.run(Command::Toggle(Toggle::Details), cx);
        v.toggle_report(cx);
    })
    .await;
    s.shot("07-details-beside-report").await;
    s.act(|v, cx| {
        v.toggle_report(cx);
        v.technical_open = true;
        v.model.set_view_mode(ViewMode::Split);
    })
    .await;
    s.shot("08-details-technical").await;
}

async fn analysis(s: &mut Shots) {
    s.act(|v, cx| v.toggle_report(cx)).await;
    for page in 0..crate::analysis::PAGES {
        s.act(move |v, cx| v.report_page(page, cx)).await;
        s.shot(&format!("10-analysis-{page:02}")).await;
    }
    s.act(|v, cx| v.report_page(0, cx)).await;
    s.act(|v, cx| v.pick_report_files(true, cx)).await;
    s.shot("11-analysis-picked").await;
}

async fn dupes(s: &mut Shots) {
    s.act(|v, cx| v.find_copies(1 << 20, cx)).await;
    s.shot("12-same-names").await;
    s.act(|v, cx| v.find_identical(1 << 20, cx)).await;
    s.shot("13-duplicates").await;
    s.act(|v, cx| {
        v.report = None;
        v.toggle_delta(cx);
    })
    .await;
    s.shot("14-compare").await;
}

async fn overlays(s: &mut Shots) {
    for (name, command) in [
        ("20-settings", Command::Settings),
        ("21-diagnostics", Command::Diagnostics),
        ("22-history", Command::History),
        ("23-shortcuts", Command::Shortcuts),
    ] {
        s.act(move |v, cx| v.run(command, cx)).await;
        s.shot(name).await;
        s.act(|v, _| {
            v.close_overlay();
        })
        .await;
    }
    s.act(|v, cx| v.open_main_menu(point(px(1400.), px(20.)), cx))
        .await;
    s.shot("24-main-menu").await;
    s.act(|v, cx| {
        v.close_overlay();
        if let Some(id) = first_row(v, true) {
            v.open_menu_for(id, point(px(500.), px(200.)), cx);
        }
    })
    .await;
    s.shot("25-entry-menu").await;
    s.act(|v, _| {
        v.close_overlay();
        v.model.set_focus(Focus::FilterName);
        v.model
            .set_filter_field(crate::app::FilterField::Name, "*.rs");
    })
    .await;
    s.shot("26-filter").await;
    s.act(|v, _| {
        v.model.clear_filter();
        v.model.set_focus(Focus::Source);
    })
    .await;
    s.shot("27-source").await;
    s.act(|v, cx| {
        v.model.set_focus(Focus::Results);
        if let Some(id) = first_row(v, true) {
            v.model.select_node(id);
            v.run(Command::Rename, cx);
        }
    })
    .await;
    s.shot("28-rename").await;
    s.act(|v, cx| {
        v.close_overlay();
        v.model.set_focus(Focus::FilterName);
        v.model.set_filter_age(-30);
        v.open_age_menu(point(px(620.), px(56.)), cx);
    })
    .await;
    s.shot("29-age").await;
    s.act(|v, _| {
        v.close_overlay();
        v.model.clear_filter();
        v.model.set_focus(Focus::Results);
        let (data, base) = v.model.metadata_source().unwrap();
        let file = std::env::temp_dir().join(format!("shots-{}.adskan", std::process::id()));
        let (done, stop) = (Default::default(), Default::default());
        let started = std::time::Instant::now();
        crate::archive::save(&data, &base, 1_700_000_000, &file, &done, &stop).unwrap();
        let size = std::fs::metadata(&file).unwrap().len();
        println!(
            "SAVED {done:?} entries, {size} bytes, {:?}",
            started.elapsed()
        );
        v.open_scan(file);
    })
    .await;
    s.shot("30-saved").await;
    s.act(|_, _| {
        let file = std::env::temp_dir().join(format!("shots-{}.adskan", std::process::id()));
        std::fs::remove_file(file).unwrap();
    })
    .await;
}

#[test]
#[ignore = "Draws pictures: DISK_SHOT_ROOT and DISK_SHOT_DIR"]
fn capture_views() {
    let root = PathBuf::from(std::env::var_os("DISK_SHOT_ROOT").expect("DISK_SHOT_ROOT"));
    let out = PathBuf::from(std::env::var_os("DISK_SHOT_DIR").expect("DISK_SHOT_DIR"));
    std::fs::create_dir_all(&out).unwrap();
    let (width, height) = std::env::var("DISK_SHOT_SIZE").map_or((1440., 900.), |text| {
        let (w, h) = text.split_once('x').unwrap();
        (w.parse().unwrap(), h.parse().unwrap())
    });
    let settings = Settings {
        details_open: true,
        ..Settings::default()
    };
    let part = std::env::var("DISK_SHOT_PART").unwrap_or_else(|_| "main".into());
    gpui_platform::application().run(move |cx: &mut App| {
        let fonts = FONT_FILES.iter().map(|font| Cow::Borrowed(*font)).collect();
        cx.text_system().add_fonts(fonts).unwrap();
        // On the second monitor, or outside the desktop when there is only one.
        let primary = cx.primary_display().map(|d| d.id());
        let origin = cx
            .displays()
            .iter()
            .find(|d| Some(d.id()) != primary)
            .map_or(point(px(-10000.), px(-10000.)), |d| {
                d.bounds().origin + point(px(40.), px(40.))
            });
        let window = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin,
                    size: size(px(width), px(height)),
                })),
                focus: false,
                show: true,
                ..Default::default()
            },
            move |window, cx| cx.new(|cx| AppView::new(root, 8, (settings, None), window, cx)),
        );
        cx.spawn(async move |cx| {
            let window = window.await.unwrap();
            // Bounds outside every display are replaced by the default size.
            window
                .update(cx, |_, window, _| {
                    window.resize(size(px(width), px(height)))
                })
                .unwrap();
            let mut shots = Shots {
                cx: cx.clone(),
                window,
                out,
                only: std::env::var("DISK_SHOT_ONLY").ok(),
            };
            tour(&mut shots, &part).await;
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
}
