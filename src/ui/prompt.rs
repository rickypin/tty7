//! Every confirmation the app asks — `window.prompt` — drawn as one of the
//! app's own cards.
//!
//! gpui answers `window.prompt` with the platform's dialog where there is one:
//! NSAlert on macOS, TaskDialog on Windows, and on Linux a fallback of its own
//! that clipped any sentence longer than its box (#920). The native two were
//! correct and still wrong for this app. Every other question tty7 asks — the
//! SSH sheet, the worktree prompt, New Workspace — is a card built from
//! [`crate::ui::dialog`]: the switcher's 12px corner, a title row with an
//! `esc` cap, a hairline footer, an ink-filled primary. Closing a busy tab
//! instead threw up a system alert with a centred app icon and grey stacked
//! buttons, so the same app had two ideas of what a dialog looks like, and
//! which one you got depended on which question it was.
//!
//! So all three platforms use this. It is the other cards' surface, corner,
//! scrim and buttons in v5's alert shape — title and detail as one paragraph,
//! answers beneath, no header row — wraps its text, and answers Return and
//! Escape the way the native dialogs did, which the call sites were written
//! against.

use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, FontWeight, Pixels, PromptButton,
    PromptHandle, PromptLevel, PromptResponse, RenderablePromptHandle, Window, div, prelude::*, px,
    rems,
};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use crate::ui::dialog::{self, Tone};
use crate::ui::right_panel::{TAB_TEXT, TEXT};

/// Route every `window.prompt` through [`TextPrompt`].
pub(crate) fn install(cx: &mut App) {
    cx.set_prompt_builder(build);
}

fn build(
    _level: PromptLevel,
    message: &str,
    detail: Option<&str>,
    answers: &[PromptButton],
    handle: PromptHandle,
    window: &mut Window,
    cx: &mut App,
) -> RenderablePromptHandle {
    let open = OpenPrompt::in_window(window, cx);
    let prompt = cx.new(|cx| {
        let mut prompt = TextPrompt::new(message, detail, answers, cx);
        prompt.open = Some(open);
        prompt
    });
    handle.with_view(prompt, window, cx)
}

/// The prompts up, one entry each, by app and window: gpui keeps one per
/// window, and a prompt raised over another takes its place and answers it
/// with nothing.
static OPEN: std::sync::Mutex<Vec<(u64, gpui::WindowId)>> = std::sync::Mutex::new(Vec::new());

/// Which `App` a window is in. A `WindowId` is only unique within one, and a
/// test process runs many.
struct AppMark(u64);

impl Default for AppMark {
    fn default() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
}

impl gpui::Global for AppMark {}

/// Whether `window` has a prompt up. A question raised there unasked — an
/// install a reconnect wants confirmed — waits for it to go, rather than
/// putting it away unanswered.
pub(crate) fn is_open_in(window: &Window, cx: &App) -> bool {
    let Some(app) = cx.try_global::<AppMark>() else {
        return false;
    };
    let key = (app.0, window.window_handle().window_id());
    OPEN.lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&key)
}

/// Counts a prompt as up in its window while it lives.
struct OpenPrompt((u64, gpui::WindowId));

impl OpenPrompt {
    fn in_window(window: &Window, cx: &mut App) -> Self {
        let key = (
            cx.default_global::<AppMark>().0,
            window.window_handle().window_id(),
        );
        OPEN.lock().unwrap_or_else(|e| e.into_inner()).push(key);
        Self(key)
    }
}

impl Drop for OpenPrompt {
    fn drop(&mut self) {
        let mut open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = open.iter().position(|key| *key == self.0) {
            open.swap_remove(at);
        }
    }
}

/// A confirmation card is a sentence and two buttons — v5's alert width. The
/// worktree form, with three fields, is 440.
const ALERT_W: f32 = 360.;

/// A third answer does not fit beside the other two at [`ALERT_W`]: the
/// update prompt's "Update and relaunch / Install on Next Launch / Later"
/// needs about 400 of button row, and the card clipped it.
const ALERT_W_WIDE: f32 = 460.;

/// How far down the alert sits, at most.
const ALERT_TOP: f32 = 180.;

/// The card's insets and gaps, and the leading of its two paragraphs.
const PAD_X: f32 = 20.;
const PAD_TOP: f32 = 20.;
const PAD_BOTTOM: f32 = 16.;
const DETAIL_GAP: f32 = 4.;
const ANSWERS_GAP: f32 = 16.;
const ANSWER_GAP: f32 = 8.;
const MESSAGE_LEADING: f32 = 1.4;
const DETAIL_LEADING: f32 = 1.45;

/// Lower than the switcher's drop: an alert is read, not typed into, and v5
/// sets it at eye height. A short window pulls it up rather than pushing the
/// buttons off the bottom.
fn alert_top(window: &Window) -> f32 {
    (window.viewport_size().height.as_f32() * 0.22).clamp(16., ALERT_TOP)
}

/// Whether a question of up to two answers has all of `message` and `detail`
/// on its card, with the answers, in a window of this size and font.
///
/// The card does not scroll, so what has no room is cut off. The answers are
/// last on it: made too small later, the window loses them before any text.
pub(crate) fn shows_whole(message: &str, detail: &str, window: &Window, cx: &App) -> bool {
    const BORDER: f32 = 1.;
    let viewport = window.viewport_size();
    let rem = window.rem_size();
    let width = px(ALERT_W).min(viewport.width * 0.9) - px(2. * (PAD_X + BORDER));
    let height = |text: &str, size: f32, leading: f32, weight: FontWeight| -> Option<Pixels> {
        let style = gpui::TextStyle {
            font_family: cx.theme().font_family.clone(),
            font_weight: weight,
            ..Default::default()
        };
        let lines = window
            .text_system()
            .shape_text(
                text.to_string().into(),
                rems(size).to_pixels(rem),
                &[style.to_run(text.len())],
                Some(width),
                None,
            )
            .ok()?;
        let line_height = window.pixel_snap(rems(size * leading).to_pixels(rem));
        Some(
            lines
                .iter()
                .fold(px(0.), |sum, line| sum + line.size(line_height).height),
        )
    };
    let Some(message) = height(message, TEXT, MESSAGE_LEADING, FontWeight::SEMIBOLD) else {
        return false;
    };
    let Some(detail) = height(detail, TAB_TEXT, DETAIL_LEADING, FontWeight::NORMAL) else {
        return false;
    };
    // Long labels put the second answer on a row of its own.
    let answers = 2. * dialog::BUTTON_H + ANSWER_GAP;
    let around = PAD_TOP + DETAIL_GAP + ANSWERS_GAP + answers + PAD_BOTTOM + 2. * BORDER;
    px(alert_top(window) + around) + message + detail <= viewport.height
}

pub(crate) struct TextPrompt {
    message: String,
    detail: Option<String>,
    answers: Vec<PromptButton>,
    focus: FocusHandle,
    /// Set when raised in a window; see [`is_open_in`].
    open: Option<OpenPrompt>,
}

impl TextPrompt {
    fn new(
        message: &str,
        detail: Option<&str>,
        answers: &[PromptButton],
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            message: message.to_string(),
            detail: detail.map(str::to_string).filter(|d| !d.trim().is_empty()),
            answers: answers.to_vec(),
            focus: cx.focus_handle(),
            open: None,
        }
    }

    /// The answer a key picks. Return is answer 0 — `confirm_answers` puts the
    /// action there for exactly this — and Escape is [`Self::cancel_answer`];
    /// a prompt with no way out has nothing Escape can safely mean.
    fn answer_for_key(&self, key: &str) -> Option<usize> {
        match key {
            "enter" if !self.answers.is_empty() => Some(0),
            "escape" => self.cancel_answer(),
            _ => None,
        }
    }

    /// The answer that backs out: the one marked cancel, or a lone
    /// acknowledgement — an `OK` with nothing else to pick is also the way
    /// out, and a card Escape cannot close is a trap.
    fn cancel_answer(&self) -> Option<usize> {
        match self.answers.as_slice() {
            [_] => Some(0),
            answers => answers.iter().position(PromptButton::is_cancel),
        }
    }

    /// Whether answer `ix` sits apart, at the footer's far left. Answers
    /// listed after the cancel in a prompt of three or more are the ones a
    /// caller wants away from Return — Discard beside Save / Cancel — and
    /// packed in with the rest it would sit one button from the default.
    fn stands_apart(&self, ix: usize) -> bool {
        self.answers.len() >= 3
            && self
                .answers
                .iter()
                .position(PromptButton::is_cancel)
                .is_some_and(|cancel| ix > cancel)
    }

    /// How answer `ix` is painted.
    ///
    /// Answer 0 is the one Return picks, so it is the one filled in — unless
    /// it is the cancel. A caller only puts Cancel first when the action is
    /// one Return must never reach by accident (discarding changes, a hard
    /// reset); that action is the one the card warns about, so it goes red,
    /// and the safe answer keeps the quiet paint.
    fn tone(&self, ix: usize) -> Tone {
        let answer = &self.answers[ix];
        let cancel_first = self.answers.first().is_some_and(PromptButton::is_cancel);
        match (ix, answer.is_cancel()) {
            (_, true) => Tone::Secondary,
            (0, false) => Tone::Primary,
            (_, false) if cancel_first => Tone::Danger,
            _ => Tone::Secondary,
        }
    }
}

impl EventEmitter<PromptResponse> for TextPrompt {}

impl Focusable for TextPrompt {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for TextPrompt {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        // gpui paints the prompt as a root of its own, beside the window's
        // `Root` rather than inside it, so nothing it sets is inherited here:
        // left alone the card is set in gpui's `.SystemUIFont`, not the
        // Interface font the rest of the chrome uses (#920).
        let font_family = theme.font_family.clone();
        let rungs = dialog::popover_rungs(cx);

        // Answer 0 goes rightmost, where the native dialogs put it and where
        // `confirm_answers` expects it to land.
        let mut apart = Vec::new();
        let mut packed = Vec::new();
        for ix in (0..self.answers.len()).rev() {
            let button = dialog::button(
                ("prompt-answer", ix),
                self.answers[ix].label().clone(),
                self.tone(ix),
                true,
                rungs,
                cx,
                cx.listener(move |_, _, _, cx| {
                    cx.emit(PromptResponse(ix));
                    cx.stop_propagation();
                }),
            )
            .debug_selector(|| format!("prompt-answer-{ix}"));
            match self.stands_apart(ix) {
                true => apart.push(button),
                false => packed.push(button),
            }
        }

        // The v5 confirm card: no title row and no footer rule — a question
        // is one thought, not a form, so it is set as a paragraph with its
        // answers under it. The title wraps: cut short, a question no longer
        // asks anything.
        let text = v_flex()
            .gap(px(DETAIL_GAP))
            .min_w_0()
            .child(
                div()
                    .text_size(rems(TEXT))
                    .line_height(rems(TEXT * MESSAGE_LEADING))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(self.message.clone()),
            )
            .children(self.detail.clone().map(|detail| {
                div()
                    .debug_selector(|| "prompt-detail".into())
                    .text_size(rems(TAB_TEXT))
                    .line_height(rems(TAB_TEXT * DETAIL_LEADING))
                    .text_color(muted)
                    .child(detail)
            }));

        // Buttons never shrink, so a row too long for the card — a locale
        // with longer labels than the width was sized for — wraps onto a
        // second line, still flush right, rather than running off the edge.
        let answers = h_flex()
            .flex_wrap()
            .justify_end()
            .items_center()
            .gap(px(ANSWER_GAP))
            .children(apart)
            .child(div().flex_1())
            .children(packed);

        let width = match self.answers.len() {
            0..=2 => ALERT_W,
            _ => ALERT_W_WIDE,
        };
        let card = dialog::card("prompt-card", self.message.clone(), width, cx)
            .max_w(gpui::relative(0.9))
            .gap(px(ANSWERS_GAP))
            .pt(px(PAD_TOP))
            .px(px(PAD_X))
            .pb(px(PAD_BOTTOM))
            .child(text)
            .child(answers);

        div()
            .id("text-prompt")
            .track_focus(&self.focus)
            .size_full()
            .font_family(font_family)
            // Nothing under the scrim answers the pointer while the question
            // is up: the prompt is painted over the window, not into it, and
            // gpui hands a click to every hitbox under it that is not
            // occluded — the dimmed window would still take it.
            .occlude()
            .cursor_default()
            .bg(crate::ui::presets::scrim_fill(cx))
            .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, _, cx| {
                if let Some(ix) = this.answer_for_key(&ev.keystroke.key) {
                    cx.emit(PromptResponse(ix));
                    cx.stop_propagation();
                }
            }))
            // Clicking the scrim backs out, as it does around the other
            // cards — when there is a safe answer to back out to.
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _: &gpui::MouseDownEvent, _, cx| {
                    if let Some(ix) = this.cancel_answer() {
                        cx.emit(PromptResponse(ix));
                    }
                }),
            )
            .flex()
            .flex_col()
            .items_center()
            .justify_start()
            .pt(px(alert_top(window)))
            .child(card)
    }
}

#[cfg(test)]
mod tests {
    use super::TextPrompt;
    use gpui::{AppContext as _, PromptButton, TestAppContext, px, size};

    fn prompt(cx: &mut TestAppContext, answers: &[PromptButton]) -> gpui::Entity<TextPrompt> {
        cx.update(|cx| {
            cx.new(|cx| {
                TextPrompt::new(
                    "Quit and stop tty7 server?",
                    Some("a detail long enough to need more than one line"),
                    answers,
                    cx,
                )
            })
        })
    }

    #[gpui::test]
    fn return_confirms_and_escape_takes_the_cancel_answer(cx: &mut TestAppContext) {
        let p = prompt(cx, &crate::ui::confirm_answers("Quit", "Cancel"));
        p.read_with(cx, |p, _| {
            assert_eq!(p.answer_for_key("enter"), Some(0));
            assert_eq!(p.answer_for_key("escape"), Some(1));
            assert_eq!(p.answer_for_key("a"), None);
        });
    }

    #[gpui::test]
    fn the_action_is_filled_and_the_safe_answer_stays_quiet(cx: &mut TestAppContext) {
        use crate::ui::dialog::Tone;
        let p = prompt(cx, &crate::ui::confirm_answers("Close", "Keep"));
        p.read_with(cx, |p, _| {
            assert_eq!(p.tone(0), Tone::Primary);
            assert_eq!(p.tone(1), Tone::Secondary);
        });
    }

    #[gpui::test]
    fn cancel_first_marks_the_other_answer_as_the_dangerous_one(cx: &mut TestAppContext) {
        // Discard puts Cancel at 0 so Return cannot throw work away; the card
        // has to say which button does.
        use crate::ui::dialog::Tone;
        let p = prompt(
            cx,
            &[PromptButton::cancel("Cancel"), PromptButton::new("Discard")],
        );
        p.read_with(cx, |p, _| {
            assert_eq!(p.answer_for_key("enter"), Some(0));
            assert_eq!(p.answer_for_key("escape"), Some(0));
            assert_eq!(p.tone(0), Tone::Secondary);
            assert_eq!(p.tone(1), Tone::Danger);
        });
    }

    #[gpui::test]
    fn discard_stands_apart_from_save_and_cancel(cx: &mut TestAppContext) {
        let p = prompt(
            cx,
            &[
                PromptButton::ok("Save"),
                PromptButton::cancel("Cancel"),
                PromptButton::ok("Discard"),
            ],
        );
        p.read_with(cx, |p, _| {
            assert!(!p.stands_apart(0));
            assert!(!p.stands_apart(1));
            assert!(p.stands_apart(2));
            assert_eq!(p.answer_for_key("escape"), Some(1));
        });
    }

    /// #920. The quit-and-stop question is asked through `window.prompt`, and
    /// with the builder installed it must never reach the platform — on Linux
    /// that meant gpui's fallback, a white box that clipped the text to one
    /// line and ignored the theme. Return still answers it.
    #[gpui::test]
    fn the_quit_prompt_is_drawn_by_the_app_not_the_platform(cx: &mut TestAppContext) {
        use crate::ui::i18n::{L10nKey, t};

        let (_app, mut vcx) = crate::ui::app::test_window::harness(cx);
        let mut answer = vcx.update(|window, cx| {
            super::install(cx);
            window.prompt(
                gpui::PromptLevel::Warning,
                t(L10nKey::QuitStopServerTitle),
                Some(t(L10nKey::QuitStopServerBody)),
                &crate::ui::confirm_answers(t(L10nKey::QuitAndStop), t(L10nKey::Cancel)),
                cx,
            )
        });
        vcx.run_until_parked();
        assert!(
            !vcx.has_pending_prompt(),
            "the quit prompt fell through to the platform dialog"
        );

        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert_eq!(answer.try_recv().ok().flatten(), Some(0));
    }

    /// Puts the question up in a window of `size` and says where its detail and
    /// its second answer are.
    fn laid_out(
        vcx: &mut gpui::VisualTestContext,
        size: gpui::Size<gpui::Pixels>,
        detail: &str,
    ) -> [gpui::Bounds<gpui::Pixels>; 2] {
        vcx.simulate_resize(size);
        let _answer = vcx.update(|window, cx| {
            window.prompt(
                gpui::PromptLevel::Warning,
                "Open?",
                Some(detail),
                &[PromptButton::cancel("Cancel"), PromptButton::new("Open")],
                cx,
            )
        });
        vcx.run_until_parked();
        ["prompt-detail", "prompt-answer-1"].map(|part| vcx.debug_bounds(part).expect(part))
    }

    /// Asked about a text that [`super::shows_whole`] passes, the card has all
    /// of it and the answers; and it passes about as much as the card holds.
    #[gpui::test]
    fn a_text_that_fits_is_on_the_card_with_its_answers(cx: &mut TestAppContext) {
        let (_app, mut vcx) = crate::ui::app::test_window::harness(cx);
        vcx.update(|_, cx| super::install(cx));
        for font_size in [16., 22.] {
            vcx.update(|_, cx| {
                cx.global_mut::<crate::core::config::Config>().ui_font_size = font_size;
            });
            for (size, unit) in [
                (size(px(720.), px(520.)), "a"),
                (size(px(720.), px(520.)), "\u{1f512}"),
                (size(px(1200.), px(900.)), "a"),
                (size(px(1200.), px(900.)), "/a-b"),
                // Narrower than the card is wide.
                (size(px(300.), px(520.)), "a"),
            ] {
                vcx.simulate_resize(size);
                vcx.run_until_parked();
                assert_eq!(vcx.update(|window, _| window.rem_size()), px(font_size));
                let fits = |vcx: &mut gpui::VisualTestContext, n: usize| {
                    vcx.update(|window, cx| {
                        super::shows_whole("Open?", &unit.repeat(n), window, cx)
                    })
                };
                let most = (1..5000).take_while(|&n| fits(&mut vcx, n)).count();
                assert!(most > 0 && most < 4999, "{unit} in {size:?}: {most}");

                let [detail, open] = laid_out(&mut vcx, size, &unit.repeat(most));
                assert!(detail.bottom() <= open.top(), "{unit} in {size:?}");
                // What is left is the second row of answers, which these do not
                // need, and less than a line of text.
                let spare = size.height - open.bottom() - px(super::PAD_BOTTOM);
                let row = px(crate::ui::dialog::BUTTON_H + super::ANSWER_GAP);
                let line = px(font_size * super::TAB_TEXT * super::DETAIL_LEADING);
                assert!(spare >= row, "{unit} in {size:?}: {spare:?}");
                assert!(
                    spare <= row + line + px(2.),
                    "{unit} in {size:?}: {spare:?}"
                );
            }
        }
    }

    /// A window made smaller under a question loses the answer before it loses
    /// any of what the answer is about.
    #[gpui::test]
    fn no_answer_is_in_sight_without_all_of_the_text(cx: &mut TestAppContext) {
        let (_app, mut vcx) = crate::ui::app::test_window::harness(cx);
        vcx.update(|_, cx| super::install(cx));
        let text = "a".repeat(1000);
        let [whole, _] = laid_out(&mut vcx, size(px(1200.), px(1200.)), &text);
        let mut out_of_sight = 0;
        for height in (200..1200).step_by(20) {
            let height = px(height as f32);
            let [detail, open] = laid_out(&mut vcx, size(px(1200.), height), &text);
            assert_eq!(detail.size, whole.size, "{height:?}");
            assert!(detail.bottom() <= open.top(), "{height:?}");
            out_of_sight += usize::from(open.top() >= height);
        }
        assert!(out_of_sight > 0, "the window did get too small");
    }

    #[gpui::test]
    fn a_lone_ok_answers_escape_too(cx: &mut TestAppContext) {
        let p = prompt(cx, &[PromptButton::new("OK")]);
        p.read_with(cx, |p, _| {
            assert_eq!(p.answer_for_key("escape"), Some(0));
        });
    }

    #[gpui::test]
    fn escape_does_nothing_without_a_cancel_answer(cx: &mut TestAppContext) {
        let p = prompt(cx, &[PromptButton::ok("OK"), PromptButton::new("Retry")]);
        p.read_with(cx, |p, _| {
            assert_eq!(p.answer_for_key("escape"), None);
        });
    }
}
