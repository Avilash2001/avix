use super::data::lock;
use super::theme::*;
use super::{App, Page, ToastKind};
use crate::ipc::{EventKind, InstallState, Mode, Request, Status};
use crate::sys::fmt_bytes;
use eframe::egui::{self, pos2, vec2, Align, Align2, CornerRadius, Id, Layout, Rect, Sense, Stroke, StrokeKind, Ui};

pub fn fmt_dur(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}h {:02}m", secs / 3600, secs / 60 % 60)
    } else if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Metric {
    Cpu,
    Gpu,
    Memory,
    Ping,
}

struct Snap {
    engine: Option<Status>,
    cpu: f32,
    cpu_hist: Vec<f32>,
    mem: crate::sys::memory::MemStatus,
    mem_hist: Vec<f32>,
    gpu: Option<f32>,
    gpu_hist: Vec<f32>,
    vram: u64,
    top: Vec<super::data::ProcRow>,
    ping: Option<u32>,
    ping_hist: Vec<f32>,
    stats: super::data::PingStats,
    target: String,
}

fn snap(app: &App) -> Snap {
    let m = lock(&app.monitor.metrics);
    Snap {
        engine: m.engine.clone(),
        cpu: m.cpu,
        cpu_hist: m.cpu_hist.iter().copied().collect(),
        mem: m.mem,
        mem_hist: m.mem_hist.iter().copied().collect(),
        gpu: m.gpu,
        gpu_hist: m.gpu_hist.iter().copied().collect(),
        vram: m.vram_used,
        top: m.procs.iter().filter(|p| p.name != "System" && p.name != "Memory Compression").take(7).cloned().collect(),
        ping: m.ping_ms,
        ping_hist: m.ping_hist.iter().map(|p| p.map(|v| v as f32).unwrap_or(0.0)).collect(),
        stats: m.ping_stats(),
        target: m.ping_target.clone(),
    }
}

fn gb(b: u64) -> f64 {
    b as f64 / 1073741824.0
}

pub fn show(app: &mut App, ui: &mut Ui) {
    let s = snap(app);
    header(app, ui, &s);
    ui.add_space(18.0);

    let w = ui.available_width();
    if w >= 1040.0 {
        let right_w = (w * 0.31).clamp(330.0, 400.0);
        let left_w = w - right_w - 18.0;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 18.0;
            ui.allocate_ui_with_layout(vec2(left_w, 0.0), Layout::top_down(Align::Min), |ui| {
                ui.set_width(left_w);
                main_top(app, ui, &s);
                main_bottom(app, ui, &s);
            });
            ui.allocate_ui_with_layout(vec2(right_w, 0.0), Layout::top_down(Align::Min), |ui| {
                ui.set_width(right_w);
                side_column(app, ui, &s);
            });
        });
    } else {
        main_top(app, ui, &s);
        side_column(app, ui, &s);
        ui.add_space(14.0);
        main_bottom(app, ui, &s);
    }
}

/// The engine's reason often just restates the target ("x.exe is running"); show it only when it
/// adds something.
fn extra_reason(target: &str, reason: &str) -> Option<String> {
    let same = reason.eq_ignore_ascii_case(&format!("{target} is running"));
    (!same && !reason.is_empty()).then(|| reason.to_string())
}

// ---------------------------------------------------------------- header

fn header(app: &mut App, ui: &mut Ui, s: &Snap) {
    let (title, sub, tone) = match &s.engine {
        None => ("Engine offline".to_string(), "The background engine isn't running, so nothing is being optimized.".to_string(), Tone::Bad),
        Some(e) => match (&e.active, e.mode) {
            (Some(a), _) => {
                let target = if a.target.is_empty() { "your PC".to_string() } else { a.target.trim_end_matches(".exe").trim_end_matches(".EXE").to_string() };
                let mut sub = format!("{} profile  ·  {}", a.profile, fmt_dur(a.since_secs));
                if let Some(r) = extra_reason(&a.target, &a.reason) {
                    sub.push_str(&format!("  ·  {r}"));
                }
                (format!("Boosting {target}"), sub, Tone::Good)
            }
            (None, Mode::Off) => ("Auto-boost paused".into(), "Avix won't boost anything until you resume auto-boost.".into(), Tone::Neutral),
            (None, _) => ("Watching for games".into(), "Avix boosts the moment a game, stream or AI app starts, and puts everything back after.".into(), Tone::Accent),
        },
    };
    let narrow = ui.available_width() < 760.0;
    let title_block = |ui: &mut Ui| {
        ui.horizontal(|ui| {
            status_dot(ui, tone.solid(), 5.0);
            ui.add(egui::Label::new(tw(&title, 26.0, W::Semi).extra_letter_spacing(-0.6)).truncate());
        });
        ui.add(egui::Label::new(muted_t(&sub)).truncate());
    };
    let offline = s.engine.is_none();
    let action = |app: &mut App, ui: &mut Ui| {
        if offline {
            if Btn::new(Kind::Primary, "Start engine").icon(icon::PLAY).show(ui).clicked() {
                app.start_engine();
            }
        } else {
            mode_control(app, ui, s);
        }
    };
    if narrow {
        title_block(ui);
        ui.add_space(10.0);
        ui.horizontal(|ui| action(app, ui));
        return;
    }
    split_row(ui, "dash-header", if offline { 160.0 } else { 330.0 }, title_block, |ui| action(app, ui));
}

fn mode_control(app: &mut App, ui: &mut Ui, s: &Snap) {
    let Some(e) = &s.engine else { return };
    let sel = match e.mode {
        Mode::Auto => 0,
        Mode::On => 1,
        Mode::Off => 2,
    };
    let items = [(Some(icon::GAUGE), "Auto"), (Some(icon::ZAP), "Boost now"), (Some(icon::PAUSE), "Pause")];
    let (clicked, rect) = segmented(ui, "mode", &items, sel, false);
    let names: Vec<String> = app.cfg.profiles.iter().filter(|p| p.enabled).map(|p| p.name.clone()).collect();
    let popup = Id::new("boost-profile-picker");
    match clicked {
        Some(0) => app.monitor.send(Request::SetMode { mode: Mode::Auto, profile: None }),
        Some(2) => app.monitor.send(Request::SetMode { mode: Mode::Off, profile: None }),
        Some(1) if names.len() <= 1 => app.monitor.send(Request::SetMode { mode: Mode::On, profile: names.first().cloned() }),
        Some(1) => ui.memory_mut(|m| m.toggle_popup(popup)),
        _ => {}
    }
    let resp = ui.interact(rect, Id::new("mode-anchor"), Sense::hover());
    egui::popup_below_widget(ui, popup, &resp, egui::PopupCloseBehavior::CloseOnClick, |ui| {
        ui.set_min_width(200.0);
        ui.label(label_t("Boost with profile"));
        for n in names {
            if ui.button(&n).clicked() {
                app.monitor.send(Request::SetMode { mode: Mode::On, profile: Some(n) });
            }
        }
    });
}

// ---------------------------------------------------------------- main column

fn main_top(app: &mut App, ui: &mut Ui, s: &Snap) {
    let update_shown = s.engine.as_ref().is_some_and(|e| e.update.available.is_some());
    if !update_shown && app.star_card_due() {
        star_card(app, ui);
    }
    if let Some(e) = &s.engine {
        if let Some(u) = &e.update.available {
            let boosting = e.active.is_some();
            card_tinted(ui, Tone::Accent, |ui| {
                split_row(
                    ui,
                    "update",
                    250.0,
                    |ui| {
                        ui.label(tw(format!("Avix {} is available", u.version), 15.0, W::Semi));
                        let line = match &e.update.install {
                            InstallState::Idle => format!(
                                "You have {}. Avix downloads the new version from its GitHub release, checks it against the release's checksum, and restarts. Your settings stay.",
                                e.update.current
                            ),
                            InstallState::Downloading => "Downloading and checking the new version…".to_string(),
                            InstallState::Ready if boosting => "Downloaded and verified. It installs as soon as the current boost ends, never mid-game.".to_string(),
                            InstallState::Ready => "Downloaded and verified. Restarting Avix…".to_string(),
                            InstallState::Failed(why) => format!("The update didn't install: {why}. Nothing was changed."),
                        };
                        ui.add(egui::Label::new(small(line)).wrap());
                    },
                    |ui| match &e.update.install {
                        InstallState::Downloading | InstallState::Ready => busy(ui, "Updating"),
                        state => {
                            let failed = matches!(state, InstallState::Failed(_));
                            if Btn::new(Kind::Primary, if failed { "Try again" } else { "Update now" }).icon(icon::DOWNLOAD).show(ui).clicked() {
                                app.monitor.send(Request::InstallUpdate);
                            }
                            let (label, tip) = if failed { ("Download page", "Get Avix.exe from GitHub yourself") } else { ("What's new", "Release notes on GitHub") };
                            if Btn::new(Kind::Ghost, label).icon(icon::EXTERNAL).show(ui).on_hover_text(tip).clicked() {
                                crate::sys::elevation::open_url(&u.url);
                            }
                        }
                    },
                );
            });
            ui.add_space(14.0);
        }
    }

    live_card(app, ui, s);
    ui.add_space(14.0);
}

/// Asked once, after the dashboard was opened on a few different days; either button retires it.
fn star_card(app: &mut App, ui: &mut Ui) {
    let mut answer = None;
    card(ui, |ui| {
        split_row(
            ui,
            "star-card",
            250.0,
            |ui| {
                ui.horizontal(|ui| {
                    icon_badge(ui, icon::STAR, Tone::Accent, 34.0);
                    ui.add_space(4.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(tw("Enjoying Avix?", 15.0, W::Semi));
                        ui.add(egui::Label::new(small("It's free, open source and made by one developer. A star on GitHub helps other gamers find it.")).wrap());
                    });
                });
            },
            |ui| {
                if Btn::new(Kind::Primary, "Star on GitHub").icon(icon::STAR).show(ui).clicked() {
                    answer = Some(true);
                }
                if Btn::new(Kind::Ghost, "Not now").show(ui).clicked() {
                    answer = Some(false);
                }
            },
        );
    });
    ui.add_space(14.0);
    if let Some(star) = answer {
        app.answer_star_card(star);
    }
}

fn main_bottom(app: &mut App, ui: &mut Ui, s: &Snap) {
    detected_games(app, ui, s);
    recent_sessions(ui, s);
    top_processes(app, ui, s);
}

fn live_card(app: &mut App, ui: &mut Ui, s: &Snap) {
    let id = Id::new("dash-metric");
    let mut metric = ui.data(|d| d.get_temp::<u8>(id)).unwrap_or(0);
    let ctx = ui.ctx().clone();
    card(ui, |ui| {
        let w = ui.available_width();
        let cols = if w >= 560.0 { 4 } else { 2 };
        let gap = 10.0;
        let tile_w = (w - gap * (cols as f32 - 1.0)) / cols as f32;
        let tile_h = 82.0;
        let used = s.mem.total.saturating_sub(s.mem.avail);
        // Live values update in place once a second: easing them would keep the window repainting
        // most of the time, which costs CPU while you game.
        let cpu_v = s.cpu;
        let gpu_v = s.gpu;
        let mem_v = gb(used) as f32;
        let (ping_txt, ping_tone) = match s.ping {
            Some(p) => (format!("{p} ms"), if p < 40 { None } else if p < 90 { Some(Tone::Warn) } else { Some(Tone::Bad) }),
            None if s.stats.samples > 0 => ("timeout".into(), Some(Tone::Bad)),
            None if s.target.is_empty() => ("off".into(), None),
            None => ("…".into(), None),
        };
        let tiles: [(Metric, char, &str, String, String, Option<egui::Color32>); 4] = [
            (Metric::Cpu, icon::CPU, "CPU", format!("{cpu_v:.0}%"), format!("{} logical cores", crate::sys::process::logical_cpus()), Some(load_color(s.cpu))),
            (
                Metric::Gpu,
                icon::LAYERS,
                "GPU",
                gpu_v.map(|g| format!("{g:.0}%")).unwrap_or_else(|| "n/a".into()),
                if s.gpu.is_some() { format!("VRAM {}", fmt_bytes(s.vram)) } else { "Counters unavailable".into() },
                s.gpu.map(load_color),
            ),
            (Metric::Memory, icon::MEMORY, "Memory", format!("{mem_v:.1} GB"), format!("{}% of {:.1} GB", s.mem.load, gb(s.mem.total)), Some(load_color(s.mem.load as f32))),
            (Metric::Ping, icon::WIFI, "Ping", ping_txt, format!("jitter {:.0} ms · loss {:.0}%", s.stats.jitter, s.stats.loss), ping_tone.map(|t| t.fg())),
        ];
        let origin = ui.cursor().min;
        let rows = (tiles.len() as f32 / cols as f32).ceil();
        let grid_h = rows * tile_h + (rows - 1.0) * gap;
        let (_, _) = ui.allocate_exact_size(vec2(w, grid_h), Sense::hover());
        let p = pal();
        let sel_rect = |i: usize| {
            let (c, r) = (i % cols, i / cols);
            Rect::from_min_size(pos2(origin.x + c as f32 * (tile_w + gap), origin.y + r as f32 * (tile_h + gap)), vec2(tile_w, tile_h))
        };
        // sliding selection
        let target = sel_rect(metric as usize);
        let sx = ease_value(&ctx, Id::new("dash-sel-x"), target.left() - origin.x, 0.28) + origin.x;
        let sy = ease_value(&ctx, Id::new("dash-sel-y"), target.top() - origin.y, 0.28) + origin.y;
        let sel = Rect::from_min_size(pos2(sx, sy), target.size());
        ui.painter().rect_filled(sel, CornerRadius::same(12), p.accent_soft);
        for (i, (_, ic, label, value, sub, color)) in tiles.iter().enumerate() {
            let r = sel_rect(i);
            let resp = ui.interact(r, Id::new(("metric-tile", i)), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
            if resp.clicked() {
                metric = i as u8;
            }
            if resp.hovered() && metric as usize != i {
                ui.painter().rect_stroke(r, CornerRadius::same(12), Stroke::new(1.0_f32, p.border), StrokeKind::Inside);
            }
            let x = r.left() + 14.0;
            let head = if metric as usize == i { p.accent_text } else { p.muted };
            paint_icon(ui, pos2(x + 7.0, r.top() + 20.0), *ic, 14.0, head);
            ui.painter().text(pos2(x + 20.0, r.top() + 20.0), Align2::LEFT_CENTER, *label, font(12.5, W::Medium), head);
            ui.painter().text(pos2(x, r.top() + 46.0), Align2::LEFT_CENTER, value, font(24.0, W::Semi), color.unwrap_or(p.text));
            let sub_g = ui.painter().layout_no_wrap(sub.clone(), font(11.5, W::Regular), p.muted);
            let clip = Rect::from_min_max(pos2(x, r.top() + 58.0), pos2(r.right() - 10.0, r.bottom()));
            ui.painter().with_clip_rect(clip).galley(pos2(x, r.top() + 62.0), sub_g, p.muted);
        }
        ui.data_mut(|d| d.insert_temp(id, metric));
        ui.add_space(16.0);

        let h = if w >= 560.0 { 196.0 } else { 150.0 };
        let accent = p.accent;
        match tiles[metric as usize].0 {
            Metric::Cpu => area_chart(ui, "cpu", &s.cpu_hist, 100.0, accent, h, &|v| format!("{v:.0}%")),
            Metric::Gpu => {
                if s.gpu.is_some() {
                    area_chart(ui, "gpu", &s.gpu_hist, 100.0, accent, h, &|v| format!("{v:.0}%"))
                } else {
                    empty_state(ui, icon::LAYERS, "GPU counters unavailable", "Windows didn't expose GPU usage counters on this PC.");
                }
            }
            Metric::Memory => area_chart(ui, "mem", &s.mem_hist, 100.0, accent, h, &|v| format!("{v:.0}%")),
            Metric::Ping => {
                if s.target.is_empty() {
                    empty_state(ui, icon::WIFI, "Latency monitor is off", "Set a ping target in Settings to watch jitter and packet loss.");
                } else {
                    area_chart(ui, "ping", &s.ping_hist, 60.0, accent, h, &|v| format!("{v:.0} ms"))
                }
            }
        }

        // context line under the chart
        ui.add_space(8.0);
        match tiles[metric as usize].0 {
            Metric::Memory => {
                ui.horizontal_wrapped(|ui| {
                    match s.engine.as_ref().and_then(|e| e.standby.zip(e.free)) {
                        Some((standby, free)) => ui.label(small(format!("Standby {}  ·  Free {}", fmt_bytes(standby), fmt_bytes(free)))),
                        None => ui.label(small(format!("{}% in use", s.mem.load))),
                    };
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if Btn::new(Kind::Secondary, "Free standby memory")
                            .icon(icon::REFRESH)
                            .small()
                            .show(ui)
                            .on_hover_text("Empties Windows' file cache. Safe, but apps and games re-read what they need from disk, so don't do it mid-match")
                            .clicked()
                        {
                            if s.engine.as_ref().is_some_and(|e| e.elevated) {
                                app.monitor.send(Request::PurgeStandby);
                                app.toast(ToastKind::Info, "Purging standby memory…");
                            } else {
                                app.toast(ToastKind::Err, "Needs the engine running as admin");
                            }
                        }
                    });
                });
            }
            Metric::Ping if !s.target.is_empty() => {
                ui.label(small(format!("Pinging {} once a second while the dashboard is open  ·  average {:.0} ms", s.target, s.stats.avg)));
            }
            Metric::Cpu => {
                ui.label(small("System-wide CPU load, sampled once a second while the dashboard is open."));
            }
            _ => {}
        }
    });
}

fn detected_games(app: &mut App, ui: &mut Ui, s: &Snap) {
    let Some(e) = &s.engine else { return };
    let profile_names: Vec<String> = app.cfg.profiles.iter().map(|p| p.name.clone()).collect();
    let undetected: Vec<String> = e
        .detected_games
        .iter()
        .filter(|g| !app.cfg.profiles.iter().any(|p| p.triggers.iter().any(|t| t.eq_ignore_ascii_case(g))))
        .cloned()
        .collect();
    if undetected.is_empty() {
        return;
    }
    card_tinted(ui, Tone::Accent, |ui| {
        ui.horizontal(|ui| {
            icon_label(ui, icon::GAMEPAD, 16.0, Tone::Accent.fg());
            section(ui, "New games detected");
        });
        ui.add(egui::Label::new(small("Avix spotted these on its own (fullscreen or heavy GPU use). Add them to a profile so they boost the moment they launch.")).wrap());
        ui.add_space(6.0);
        for g in undetected {
            ui.horizontal_wrapped(|ui| {
                ui.label(strong(&g));
                for (i, n) in profile_names.iter().enumerate() {
                    if Btn::new(Kind::Outline, &format!("Add to {n}")).icon(icon::PLUS).small().show(ui).clicked() {
                        app.cfg.profiles[i].triggers.push(g.to_lowercase());
                        app.save_config();
                    }
                }
            });
        }
    });
    ui.add_space(14.0);
}

/// A neutral disc with the app's initial: gives lists a visual anchor without spending colour.
pub fn app_avatar(ui: &mut Ui, name: &str, size: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    let initial = name.chars().find(|c| c.is_alphanumeric()).map(|c| c.to_ascii_uppercase()).unwrap_or('?');
    ui.painter().circle_filled(rect.center(), size / 2.0, pal().hover);
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, initial, font(size * 0.42, W::Semi), muted());
}

fn top_processes(app: &mut App, ui: &mut Ui, s: &Snap) {
    card(ui, |ui| {
        section_with(ui, "Top processes", |ui| {
            if Btn::new(Kind::Ghost, "See all").icon(icon::ARROW_RIGHT).small().show(ui).clicked() {
                app.go(Page::Processes);
            }
        });
        ui.add_space(6.0);
        let w = ui.available_width();
        let (cpu_w, mem_w) = (64.0, 84.0);
        let name_w = (w - cpu_w - mem_w - 92.0).max(80.0);
        ui.horizontal(|ui| {
            ui.add_space(36.0);
            cell(ui, name_w, 18.0, label_t("Name"));
            cell_right(ui, cpu_w, 18.0, label_t("CPU"));
            cell_right(ui, mem_w, 18.0, label_t("Memory"));
        });
        for p in &s.top {
            divider(ui);
            ui.horizontal(|ui| {
                ui.set_height(34.0);
                app_avatar(ui, &p.name, 26.0);
                ui.add_space(2.0);
                cell(ui, name_w, 30.0, t(&p.name));
                cell_right(ui, cpu_w, 30.0, tw(format!("{:.1}%", p.cpu), 13.5, W::Medium).color(if p.cpu > 10.0 { Tone::Warn.fg() } else { text() }));
                cell_right(ui, mem_w, 30.0, muted_t(fmt_bytes(p.mem)));
            });
        }
    });
}

// ---------------------------------------------------------------- side column

fn side_column(app: &mut App, ui: &mut Ui, s: &Snap) {
    boost_card(app, ui, s);
    ui.add_space(14.0);
    if session_card(ui, s) {
        ui.add_space(14.0);
    }
    activity(ui, s);
}

fn stat(ui: &mut Ui, label: &str, value: String, color: Option<egui::Color32>) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        ui.label(label_t(label));
        ui.label(tw(value, 20.0, W::Semi).color(color.unwrap_or_else(text)));
    });
}

fn count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// What the app's frame rate looks like, and what the PC was doing whenever it hitched: for the
/// boost in progress, or for a game being measured while Avix is paused.
fn session_card(ui: &mut Ui, s: &Snap) -> bool {
    let Some(e) = &s.engine else { return false };
    let (se, paused_target) = match (&e.active, &e.observing) {
        (Some(a), _) if !a.target.is_empty() => match &a.session {
            Some(se) => (se, None),
            None => return false,
        },
        (None, Some(o)) => (&o.session, Some(o.target.as_str())),
        _ => return false,
    };
    card(ui, |ui| {
        section_with(ui, "This session", |ui| {
            if se.frames_on && se.measured_secs > 0 {
                ui.label(small(format!("{} measured", fmt_dur(se.measured_secs))));
            }
        });
        if let Some(target) = paused_target {
            ui.add(egui::Label::new(small(format!("Avix is paused: {target} is only being measured, nothing is changed. It gives your boosted sessions something to compare with."))).wrap());
        }
        ui.add_space(6.0);
        if !se.frames_on {
            ui.add(egui::Label::new(small(&se.frames_note)).wrap());
        } else if se.measured_secs == 0 {
            ui.add(egui::Label::new(small("Frame rate shows up here once the app is in focus and drawing. It's read from Windows' graphics events, never from inside the game.")).wrap());
        } else {
            let fps = |v: f32| if v > 0.0 { format!("{v:.0}") } else { "–".to_string() };
            ui.columns(4, |c| {
                stat(&mut c[0], "FPS now", fps(se.fps), None);
                stat(&mut c[1], "Average", fps(se.avg_fps), None);
                stat(&mut c[2], "1% low", fps(se.low1_fps), None);
                stat(&mut c[3], "Hitches", se.hitches.to_string(), (se.hitches > 0).then(|| Tone::Warn.fg()));
            });
            if !se.causes.is_empty() {
                ui.add_space(8.0);
                ui.label(label_t("What the hitches coincided with"));
                ui.add_space(2.0);
                for (label, n) in se.causes.iter().take(4) {
                    ui.horizontal_top(|ui| {
                        cell_right(ui, 26.0, 18.0, tw(n.to_string(), 13.0, W::Semi));
                        ui.add(egui::Label::new(tw(label, 13.0, W::Regular)).wrap());
                    });
                }
            } else if se.hitches == 0 && se.measured_secs >= 60 {
                ui.add_space(6.0);
                ui.label(small("No hitches so far."));
            }
        }
        ui.add_space(8.0);
        divider(ui);
        ui.add_space(6.0);
        let speed = match se.speed_limit {
            Some(p) if p < 100 => format!("Limited to {p}%"),
            Some(_) => "Full".to_string(),
            None => "n/a".to_string(),
        };
        change_row(ui, icon::GAUGE, "CPU speed", &speed).on_hover_text("Below full means Windows or the firmware is slowing the CPU down, usually because of heat.");
        change_row(ui, icon::CHIP, "Driver time, busiest core", &format!("{:.1}%", se.driver_percent))
            .on_hover_text("CPU time taken by drivers (DPCs and interrupts). A few percent is normal; a core that stays above 25% causes stutter and input lag.");
        change_row(ui, icon::TIMER, "Longest wait for the CPU", &format!("{} ms", se.worst_late_ms))
            .on_hover_text("How long an ordinary app had to wait for CPU time at worst. Above 100 ms, hotkey, voice and peripheral apps start to lag.");
        change_row(ui, icon::DRIVE, "Game memory read back from disk", &format!("{} pages", count(se.game_faults)))
            .on_hover_text("Hard page faults in the boosted app. A steady stream means the PC is short of RAM.");
    });
    true
}

/// Boosted against paused sessions of the same game, when there are both: (game, text).
fn comparisons(history: &[crate::ipc::SessionRecord]) -> Vec<(String, String)> {
    let mut games: Vec<&str> = history.iter().map(|r| r.game.as_str()).collect();
    games.sort_unstable();
    games.dedup();
    let mut out = Vec::new();
    for g in games {
        // time-weighted, so a two-minute session doesn't count like a two-hour one
        let stats = |boosted: bool| {
            let rs: Vec<&crate::ipc::SessionRecord> = history.iter().filter(|r| r.game == g && r.boosted == boosted && r.measured_secs >= 300).collect();
            let secs: f64 = rs.iter().map(|r| r.measured_secs as f64).sum();
            (secs > 0.0).then(|| {
                let w = |f: fn(&crate::ipc::SessionRecord) -> f32| rs.iter().map(|r| f(r) as f64 * r.measured_secs as f64).sum::<f64>() / secs;
                let hitches: f64 = rs.iter().map(|r| f64::from(r.hitches)).sum();
                (rs.len(), w(|r| r.avg_fps), w(|r| r.low1_fps), hitches / secs * 3600.0)
            })
        };
        if let (Some((nb, ab, lb, hb)), Some((np, ap, lp, hp))) = (stats(true), stats(false)) {
            let plural = |n: usize| if n == 1 { "" } else { "s" };
            out.push((
                g.to_string(),
                format!(
                    "Boosted ({nb} session{}): {ab:.0} FPS, 1% low {lb:.0}, {hb:.1} hitches an hour.  Paused ({np} session{}): {ap:.0} FPS, 1% low {lp:.0}, {hp:.1} hitches an hour.",
                    plural(nb),
                    plural(np)
                ),
            ));
        }
    }
    out
}

fn recent_sessions(ui: &mut Ui, s: &Snap) {
    let Some(e) = &s.engine else { return };
    if e.history.is_empty() {
        return;
    }
    card(ui, |ui| {
        section(ui, "Recent sessions");
        ui.add(egui::Label::new(small("Measured from Windows' graphics events while each app was in focus. Games you play while Avix is paused are measured too (nothing is changed), so you can see what the boost is worth on your PC.")).wrap());
        for (game, line) in comparisons(&e.history) {
            ui.add_space(6.0);
            ui.label(strong(format!("{game}: boosted against paused")));
            ui.add(egui::Label::new(small(line)).wrap());
            ui.add(egui::Label::new(time_t("Sessions of five minutes or more. Matches differ, so treat a small gap as no difference.")).wrap());
        }
        ui.add_space(6.0);
        for r in e.history.iter().rev().take(5) {
            divider(ui);
            ui.add_space(4.0);
            split_row(
                ui,
                ("session", r.when.as_str()),
                250.0,
                |ui| {
                    ui.horizontal(|ui| {
                        app_avatar(ui, &r.game, 26.0);
                        ui.add_space(2.0);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            ui.add(egui::Label::new(t(&r.game)).truncate());
                            // "2026-12-22 21:14:07" -> "2026-12-22 21:14"
                            let how = if r.boosted { r.profile.as_str() } else { "Avix paused" };
                            ui.label(time_t(format!("{}  ·  {} min  ·  {how}", r.when.get(..16).unwrap_or(&r.when), r.minutes)));
                        });
                    });
                },
                |ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.with_layout(Layout::top_down(Align::Max), |ui| {
                            ui.label(tw(format!("{:.0} FPS  ·  1% low {:.0}", r.avg_fps, r.low1_fps), 13.5, W::Medium));
                            let h = match r.hitches {
                                0 => "no hitches".to_string(),
                                1 => "1 hitch".to_string(),
                                n => format!("{n} hitches"),
                            };
                            ui.label(time_t(h));
                        });
                    });
                },
            );
            if let Some((label, n)) = r.causes.first() {
                ui.add(egui::Label::new(small(format!("Most hitches ({n}): {label}"))).wrap());
            }
            ui.add_space(4.0);
        }
    });
    ui.add_space(14.0);
}

fn change_row(ui: &mut Ui, ic: char, label: &str, value: &str) -> egui::Response {
    // a long value (e.g. "Balanced → Avix Ultimate Performance") gets its own line instead of an ellipsis
    let measure = |s: &str, w: W| ui.painter().layout_no_wrap(s.to_string(), font(13.5, w), text()).size().x;
    if measure(label, W::Regular) + measure(value, W::Medium) + 15.0 + 40.0 > ui.available_width() {
        return ui
            .vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.horizontal(|ui| {
                    icon_label(ui, ic, 15.0, muted());
                    ui.label(muted_t(label));
                });
                ui.horizontal(|ui| {
                    ui.add_space(25.0);
                    ui.add(egui::Label::new(strong(value)).wrap());
                });
                ui.add_space(4.0);
            })
            .response;
    }
    ui.horizontal(|ui| {
        ui.set_height(26.0);
        icon_label(ui, ic, 15.0, muted());
        ui.label(muted_t(label));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add(egui::Label::new(strong(value)).truncate());
        });
    })
    .response
}

fn boost_card(app: &mut App, ui: &mut Ui, s: &Snap) {
    let hotkey = app.cfg.hotkey;
    match &s.engine {
        None => card(ui, |ui| {
            icon_badge(ui, icon::POWER, Tone::Bad, 40.0);
            ui.add_space(6.0);
            ui.label(tw("Nothing is being boosted", 17.0, W::Semi));
            ui.add(egui::Label::new(muted_t("The engine runs in the tray using a few MB of RAM and boosts games automatically. Start it from the button at the top.")).wrap());
        }),
        Some(e) => match (&e.active, e.mode) {
            (Some(a), mode) => card_tinted(ui, Tone::Good, |ui| {
                let target = if a.target.is_empty() { "Whole system".to_string() } else { a.target.clone() };
                split_row(
                    ui,
                    "boost-head",
                    90.0,
                    |ui| {
                        ui.add(egui::Label::new(tw(&target, 18.0, W::Semi).extra_letter_spacing(-0.3)).truncate());
                        ui.label(muted_t(format!("{} profile", a.profile)));
                    },
                    |ui| {
                        ui.label(tw(fmt_dur(a.since_secs), 14.0, W::Medium).color(Tone::Good.fg()));
                    },
                );
                ui.add_space(12.0);
                ui.label(label_t("While boosting"));
                ui.add_space(2.0);
                let n = |v: u32, one: &str, many: &str| if v == 1 { format!("1 {one}") } else { format!("{v} {many}") };
                if !a.power_plan.is_empty() {
                    let v = if a.prev_power_plan.is_empty() { format!("{} (kept)", a.power_plan) } else { format!("{} → {}", a.prev_power_plan, a.power_plan) };
                    change_row(ui, icon::GAUGE, "Power plan", &v);
                }
                if a.throttled > 0 {
                    change_row(ui, icon::ARROW_DOWN, &format!("Busy background apps ({})", a.throttled), "Normal → Throttled")
                        .on_hover_text("Apps using the CPU or disk get lower CPU, memory and disk priority until the boost ends.");
                } else {
                    change_row(ui, icon::ARROW_DOWN, "Busy background apps", "None right now");
                }
                if a.idle > 0 {
                    change_row(ui, icon::CIRCLE_CHECK, &format!("Idle apps ({})", a.idle), "Not throttled")
                        .on_hover_text("Idle apps gain nothing from throttling, and some of them answer your hotkeys and peripherals. They're throttled the moment they get busy.");
                }
                if a.steered > 0 {
                    if let Some(cores) = a.session.as_ref().map(|s| s.background_cores.as_str()).filter(|c| !c.is_empty()) {
                        change_row(ui, icon::CHIP, &format!("Background apps ({})", a.steered), &format!("Kept on {cores} cores"))
                            .on_hover_text("Background apps prefer a few cores so the others stay clear for the game. Nothing is blocked from running.");
                    }
                }
                if a.plan_relaxed {
                    change_row(ui, icon::ALERT, "Heat guard", "Idle cores may slow down")
                        .on_hover_text("The CPU was being speed-limited (usually heat), so Avix stopped holding idle cores at full speed.");
                }
                if a.raised > 0 {
                    change_row(ui, icon::ARROW_UP, "Raised priority", &n(a.raised, "app", "apps"));
                }
                if !a.services_paused.is_empty() {
                    change_row(ui, icon::PAUSE, &format!("Services ({})", a.services_paused.len()), "Running → Paused").on_hover_text(a.services_paused.join(", "));
                }
                if a.timer_resolution {
                    change_row(ui, icon::TIMER, "Timer resolution", "Default → 0.5 ms");
                }
                if a.standby_purges > 0 {
                    change_row(ui, icon::MEMORY, "Standby memory", &format!("Purged {}", n(a.standby_purges, "time", "times")));
                }
                if a.apps_closed > 0 {
                    change_row(ui, icon::X, "Closed", &n(a.apps_closed, "app", "apps"));
                }
                if a.protected_target {
                    change_row(ui, icon::SHIELD_CHECK, "Game process", "Untouched (anti-cheat)");
                }
                ui.add_space(8.0);
                ui.horizontal_top(|ui| {
                    icon_label(ui, icon::UNDO, 14.0, Tone::Good.fg());
                    ui.add(egui::Label::new(small("Everything goes back exactly as it was when the app closes, even after a crash.")).wrap());
                });
                ui.add_space(10.0);
                let (label, to, tip) = if mode == Mode::On {
                    ("End boost", Mode::Auto, "Restores everything now and goes back to automatic boosting.")
                } else {
                    ("Pause boosting", Mode::Off, "Restores everything now. Auto-boost stays paused until you resume it.")
                };
                if Btn::new(Kind::Outline, label).icon(icon::PAUSE).show(ui).on_hover_text(tip).clicked() {
                    app.monitor.send(Request::SetMode { mode: to, profile: None });
                }
            }),
            (None, Mode::Off) => card(ui, |ui| {
                icon_badge(ui, icon::PAUSE, Tone::Neutral, 40.0);
                ui.add_space(6.0);
                ui.label(tw("Auto-boost is paused", 17.0, W::Semi));
                ui.add(egui::Label::new(muted_t("Games won't be boosted until you resume. Nothing Avix changed is left applied.")).wrap());
                ui.add_space(10.0);
                if Btn::new(Kind::Primary, "Resume auto-boost").icon(icon::PLAY).show(ui).clicked() {
                    app.monitor.send(Request::SetMode { mode: Mode::Auto, profile: None });
                }
            }),
            (None, _) => card(ui, |ui| {
                icon_badge(ui, icon::ROCKET, Tone::Accent, 40.0);
                ui.add_space(6.0);
                ui.label(tw("Ready to boost", 17.0, W::Semi));
                ui.add(egui::Label::new(muted_t("When a game, stream or AI model starts, Avix switches your PC into its tuned state and restores it the moment it closes.")).wrap());
                ui.add_space(10.0);
                let first = app.cfg.profiles.iter().find(|p| p.enabled).map(|p| p.name.clone());
                if Btn::new(Kind::Primary, "Boost now").icon(icon::ZAP).show(ui).clicked() {
                    app.monitor.send(Request::SetMode { mode: Mode::On, profile: first });
                }
                if hotkey {
                    ui.add_space(4.0);
                    ui.label(small("Or press Ctrl+Alt+B from anywhere."));
                }
                let enabled = app.cfg.profiles.iter().filter(|p| p.enabled).count();
                let triggers: usize = app.cfg.profiles.iter().filter(|p| p.enabled).map(|p| p.triggers.len()).sum();
                ui.add_space(10.0);
                divider(ui);
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(small(format!("{enabled} profile{} · {triggers} apps watched", if enabled == 1 { "" } else { "s" })));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if Btn::new(Kind::Ghost, "Edit").icon(icon::ARROW_RIGHT).small().show(ui).clicked() {
                            app.go(Page::Profiles);
                        }
                    });
                });
            }),
        },
    }
}

fn activity(ui: &mut Ui, s: &Snap) {
    card(ui, |ui| {
        section(ui, "Activity");
        ui.add_space(6.0);
        match &s.engine {
            None => empty_state(ui, icon::ACTIVITY, "No engine, no activity", "Start the engine to see what Avix is doing."),
            Some(e) if e.events.is_empty() => empty_state(ui, icon::ACTIVITY, "Nothing yet", "Boosts, purges and restores show up here."),
            Some(e) => {
                {
                    // newest first; a short fixed list instead of a nested scroll area
                    for ev in e.events.iter().rev().take(8) {
                        let tone = match ev.kind {
                            EventKind::Boost => Tone::Good,
                            EventKind::Warn => Tone::Warn,
                            EventKind::Info => Tone::Neutral,
                        };
                        ui.horizontal_top(|ui| {
                            let (r, _) = ui.allocate_exact_size(vec2(10.0, 18.0), Sense::hover());
                            ui.painter().circle_filled(pos2(r.center().x, r.top() + 9.0), 3.5, tone.solid());
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.add(egui::Label::new(tw(&ev.text, 13.0, if tone == Tone::Good { W::Medium } else { W::Regular })).wrap());
                                ui.label(time_t(&ev.time));
                            });
                        });
                        ui.add_space(6.0);
                    }
                }
            }
        }
    });
}
