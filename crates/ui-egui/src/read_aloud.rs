//! The Read Aloud player: a small floating window with previous / play-pause / next / stop,
//! a speed slider and "Skip citations & bibliography". Every control runs a `readAloud.*`
//! command; the player itself is [`wordcraft_engine::speech::ReadAloud`].
//!
//! While reading, the caret follows the sentence being spoken (so stopping leaves it where
//! reading stopped) and the sentence is highlighted on the page.

use egui::{Color32, Rect, Sense, Ui, vec2};
use serde_json::json;
use wordcraft_engine::speech::{MAX_RATE, MIN_RATE, State};

use crate::WordApp;
use crate::theme::Tokens;

/// Per-frame bookkeeping: follow the spoken sentence with the caret, report errors, and keep
/// frames coming while reading.
pub fn poll(app: &mut WordApp, ctx: &egui::Context) {
    let ra = &app.session.read_aloud;
    if !ra.open {
        app.read_aloud_at = None;
        return;
    }
    if ra.state() == State::Playing {
        ctx.request_repaint_after(std::time::Duration::from_millis(120));
    }
    if let Some(e) = app.session.read_aloud.error()
        && app.read_aloud_error.as_deref() != Some(e.as_str())
    {
        app.status(error_text(&e));
        app.read_aloud_error = Some(e);
    }
    let current = app.session.read_aloud.current().map(|u| u.start);
    if current != app.read_aloud_at {
        if let Some(start) = &current {
            app.session.sel = wordcraft_engine::Selection::caret(app.session.doc.clamp(start));
            app.session.goal_x = None;
            app.canvas.scroll_to_caret = true;
        }
        app.read_aloud_at = current;
    }
}

/// The page rectangles (in page units) of the sentence being read, to highlight.
pub fn highlight(app: &mut WordApp) -> Option<(wordcraft_engine::doc::Pos, wordcraft_engine::doc::Pos)> {
    if !app.session.read_aloud.open {
        return None;
    }
    let u = app.session.read_aloud.current()?;
    Some((app.session.doc.clamp(&u.start), app.session.doc.clamp(&u.end)))
}

/// The player window.
pub fn show(app: &mut WordApp, ctx: &egui::Context) {
    if !app.session.read_aloud.open {
        return;
    }
    let t = Tokens::get(ctx);
    let state = app.session.read_aloud.state();
    let (index, count) = app.session.read_aloud.progress();
    let mut run: Option<(&str, serde_json::Value)> = None;
    let right_top = app.canvas.canvas_rect.map_or(ctx.content_rect().right_top() + vec2(-24.0, 160.0), |r| r.right_top() + vec2(-24.0, 16.0));
    let window = egui::Window::new(tl!("Read Aloud"))
        .id(egui::Id::new("read-aloud-player"))
        .collapsible(false)
        .resizable(false)
        .pivot(egui::Align2::RIGHT_TOP)
        .default_pos(right_top);
    let shown = crate::window_close::window(ctx, window).show(ctx, |ui| {
        ui.set_width(236.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if button(ui, &t, "mediaPrev", tl!("Previous sentence"), count > 0 && index > 0) {
                run = Some(("readAloud.previous", json!({})));
            }
            let (icon, tip) = if state == State::Playing { ("mediaPause", tl!("Pause")) } else { ("mediaPlay", tl!("Play")) };
            if button(ui, &t, icon, tip, true) {
                run = Some(("readAloud.playPause", json!({})));
            }
            if button(ui, &t, "mediaNext", tl!("Next sentence"), index + 1 < count) {
                run = Some(("readAloud.next", json!({})));
            }
            if button(ui, &t, "mediaStop", tl!("Stop"), true) {
                run = Some(("readAloud.stop", json!({})));
            }
            ui.add_space(4.0);
            let what = match state {
                State::Playing => format!("{} {} / {}", tl!("Sentence"), (index + 1).min(count), count),
                State::Paused => tl!("Paused").to_string(),
                State::Stopped if count > 0 && index >= count => tl!("Finished").to_string(),
                State::Stopped => tl!("Stopped").to_string(),
            };
            ui.label(egui::RichText::new(what).color(t.text_dim).small());
        });
        ui.add_space(6.0);
        // Speed: applied when the slider is let go, so dragging doesn't restart the sentence
        // on every frame.
        let id = egui::Id::new("read-aloud-rate");
        let mut rate = ui.data(|d| d.get_temp::<f32>(id)).unwrap_or_else(|| app.session.read_aloud.rate());
        ui.horizontal(|ui| {
            ui.label(tl!("Speed"));
            ui.spacing_mut().slider_width = 110.0;
            let r = ui.add(
                egui::Slider::new(&mut rate, MIN_RATE..=MAX_RATE)
                    .step_by(0.05)
                    .trailing_fill(true)
                    .custom_formatter(|v, _| format!("{v:.2}×"))
                    .custom_parser(|s| s.trim().trim_end_matches(['×', 'x']).trim().parse().ok()),
            );
            if r.dragged() {
                ui.data_mut(|d| d.insert_temp(id, rate));
            } else {
                ui.data_mut(|d| d.remove::<f32>(id));
                if r.changed() || r.drag_stopped() {
                    run = Some(("readAloud.speed", json!({"value": rate})));
                }
            }
            if ui.small_button("1×").on_hover_text(tl!("Normal speed")).clicked() {
                run = Some(("readAloud.speed", json!({"value": 1.0})));
            }
        });
        let mut skip = app.session.read_aloud.skip_citations;
        if ui
            .checkbox(&mut skip, tl!("Skip citations & bibliography"))
            .on_hover_text(tl!("Don't read Zotero, Mendeley or EndNote citations and bibliographies"))
            .changed()
        {
            run = Some(("readAloud.skipCitations", json!({"value": skip})));
        }
        // The error `poll` saw this frame, not the worker's latest: the player thread can set
        // one between the two, and the window would show a message the status bar hasn't.
        if let Some(e) = app.read_aloud_error.as_ref().filter(|e| app.session.read_aloud.error().as_ref() == Some(*e)) {
            ui.label(egui::RichText::new(error_text(e)).color(t.red).small());
        }
    });
    if shown.is_some_and(|s| crate::window_close::show(ctx, &s.response, &t)) {
        run = Some(("readAloud.stop", json!({})));
    }
    if let Some((id, params)) = run {
        let _ = app.run(id, params);
        app.ui.read_aloud_rate = app.session.read_aloud.rate();
        app.ui.read_aloud_skip_citations = app.session.read_aloud.skip_citations;
        ctx.request_repaint();
    }
}

/// An icon button; returns whether it was clicked.
fn button(ui: &mut Ui, t: &Tokens, icon: &str, tip: &str, enabled: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(30.0, 30.0), if enabled { Sense::click() } else { Sense::hover() });
    let resp = resp.on_hover_text(tip);
    if enabled && resp.hovered() {
        ui.painter().rect_filled(rect, 4.0, if resp.is_pointer_button_down_on() { t.pressed } else { t.hover });
    }
    let c = if enabled { t.icon } else { t.text_disabled };
    let r = Rect::from_center_size(rect.center(), vec2(20.0, 20.0));
    crate::icons::paint(ui.painter(), r, icon, c, if enabled { t.accent } else { Color32::TRANSPARENT });
    enabled && resp.clicked()
}

/// A speech error of the engine's as the interface shows it: translated around what the system
/// said, which stays as it is. The engine's value stays English (scripts and the host read it).
fn error_text(e: &str) -> String {
    let wrapped = [
        ("couldn't start Read Aloud: ", tl!("couldn't start Read Aloud: {error}")),
        ("Read Aloud couldn't start the speech program: ", tl!("Read Aloud couldn't start the speech program: {error}")),
    ];
    for (said, shown) in wrapped {
        if let Some(why) = e.strip_prefix(said) {
            return crate::i18n::fmt(shown, &[("error", crate::i18n::t(why))]);
        }
    }
    crate::i18n::engine_error(e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{Lang, set_current};
    use egui_kittest::kittest::Queryable;
    use wordcraft_engine::speech::{Backend, NOT_IN_BROWSER};

    /// The player and the status bar say why nothing is read in the interface's language, also
    /// after it changes; the engine's error stays as it is.
    #[test]
    fn a_speech_error_is_shown_translated() {
        let mut a = WordApp::new(wordcraft_engine::Session::new(wordcraft_engine::sample::sample_document()), crate::Services::default());
        a.session.read_aloud.backend = Backend::Missing;
        a.run("review.readAloud", json!({})).unwrap();
        while a.session.read_aloud.error().is_none() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let mut h = egui_kittest::Harness::builder().with_size(egui::vec2(1200.0, 800.0)).build_ui_state(
            |ui, app: &mut WordApp| {
                let ctx = ui.ctx().clone();
                app.logic(&ctx);
                app.ui(ui);
            },
            a,
        );
        let said = [
            ("ko", "브라우저에서는 소리 내어 읽기를 사용할 수 없습니다"),
            ("ja", "ブラウザーでは音声読み上げを使えません"),
            ("en", "Read Aloud isn't available in the browser"),
        ];
        for (code, text) in said {
            h.state_mut().ui.language = code.into();
            // The status bar says it once, as the error arrives.
            h.state_mut().read_aloud_error = None;
            h.run_steps(4);
            assert_eq!(h.state().status_msg.as_ref().map(|(m, _)| m.as_str()), Some(text), "{code}");
            assert!(h.query_by_label(text).is_some(), "{code}: the player");
            assert_eq!(h.state().session.read_aloud.error().as_deref(), Some(NOT_IN_BROWSER));
            assert_eq!(h.state().session.read_aloud.status()["error"], NOT_IN_BROWSER);
        }
        set_current(Lang::EN);
    }

    #[test]
    fn what_the_system_said_stays_in_a_speech_error() {
        let shown = |code: &str, e: &str| {
            set_current(Lang::from_code(code).unwrap());
            let s = error_text(e);
            set_current(Lang::EN);
            s
        };
        let start = "couldn't start Read Aloud: Resource busy (os error 35)";
        let none = "Read Aloud couldn't start the speech program: no speech program on this system";
        let missing = "Read Aloud couldn't start the speech program: No such file or directory (os error 2)";
        assert_eq!(shown("ko", start), "소리 내어 읽기를 시작하지 못했습니다: Resource busy (os error 35)");
        assert_eq!(shown("ja", start), "音声読み上げを開始できませんでした: Resource busy (os error 35)");
        assert_eq!(shown("ko", none), "소리 내어 읽기의 음성 프로그램을 시작하지 못했습니다: 이 시스템에 음성 프로그램이 없습니다");
        assert_eq!(shown("ja", none), "音声読み上げの音声プログラムを開始できませんでした: このシステムには音声プログラムがありません");
        assert_eq!(shown("ko", missing), "소리 내어 읽기의 음성 프로그램을 시작하지 못했습니다: No such file or directory (os error 2)");
        for e in [start, none, missing, "Broken pipe (os error 32)"] {
            assert_eq!(shown("en", e), e);
        }
        assert_eq!(shown("ko", "Broken pipe (os error 32)"), "Broken pipe (os error 32)");
        // What `review.readAloud` answers in an empty document goes to the status bar the same way.
        for (code, text) in [("ko", "읽을 내용이 없습니다"), ("ja", "読み上げる内容がありません"), ("en", "there's nothing to read")] {
            set_current(Lang::from_code(code).unwrap());
            let mut a = WordApp::new(wordcraft_engine::Session::new(wordcraft_doc::Document::new()), crate::Services::default());
            a.session.read_aloud.backend = Backend::Hold;
            let answer = a.run("review.readAloud", json!({})).unwrap_err();
            let said = a.status_msg.as_ref().map(|(m, _)| m.clone());
            set_current(Lang::EN);
            assert_eq!((answer.as_str(), said.as_deref()), ("there's nothing to read", Some(text)), "{code}");
        }
    }
}
