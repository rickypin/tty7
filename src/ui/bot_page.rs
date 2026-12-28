//! The page of a standing bot, in the place of the tab: what it said, and how it
//! is doing.

use std::collections::HashSet;
use std::net::IpAddr;
use std::rc::Rc;

use gpui::{
    AnyElement, App, Context, FocusHandle, FontWeight, KeyDownEvent, ListAlignment, ListState,
    SharedString, Window, div, prelude::*, px, rems,
};
use gpui_component::{ActiveTheme as _, Icon, IconName, h_flex, v_flex};
use tty7_core::core::bots::{Message, MessageKind, is_web_address};
use unicode_segmentation::UnicodeSegmentation as _;

use crate::ui::app::{MainSelection, OverlayTop, Tty7App};
use crate::ui::bots::{self, BotRef, BotTone, ShownBot};
use crate::ui::diff_overlay::tabular;
use crate::ui::i18n::{L10nKey, t, t_fmt};

/// As wide as text is still easy to read.
const TEXT_WIDTH: f32 = 46.;

/// Of the page itself. The rows of a list have to bring their own.
const INSET: f32 = 24.;

/// What this window has of the page, whichever bot it is of.
pub(crate) struct BotPage {
    pub(crate) focus: FocusHandle,
    of: Option<BotRef>,
    rows: Rc<Vec<Row>>,
    list: ListState,
    /// The messages, by their ids, whose reason is shown.
    reasons: HashSet<u64>,
}

#[derive(Clone, Debug, PartialEq)]
enum Row {
    /// What follows was said on the day of this time.
    Day(u64),
    Said(Message),
}

impl BotPage {
    pub(crate) fn new(cx: &mut Context<Tty7App>) -> Self {
        BotPage {
            focus: cx.focus_handle(),
            of: None,
            rows: Rc::default(),
            list: new_list(0),
            reasons: HashSet::new(),
        }
    }

    /// Goes over to the messages there are now. The list stays where the user
    /// has scrolled it to, or at its end if it was there.
    fn show(&mut self, it: BotRef, messages: &[Message]) {
        let rows = rows(messages);
        if self.of != Some(it) {
            self.of = Some(it);
            self.reasons.clear();
            self.list = new_list(rows.len());
            self.rows = Rc::new(rows);
            return;
        }
        if *self.rows == rows {
            return;
        }
        let same = self.rows.iter().zip(&rows).take_while(|(a, b)| a == b);
        let start = same.count();
        self.list.splice(start..self.rows.len(), rows.len() - start);
        self.rows = Rc::new(rows);
    }

    /// How far somebody who has the page in front of them has read: to its end,
    /// unless they have scrolled up from there.
    fn read_to(&self) -> Option<u64> {
        let last = match self.rows.last() {
            Some(Row::Said(message)) => message.seq,
            _ => return None,
        };
        self.list.is_following_tail().then_some(last)
    }

    fn toggle_reason(&mut self, id: u64) {
        if !self.reasons.remove(&id) {
            self.reasons.insert(id);
        }
        let row = |row: &Row| matches!(row, Row::Said(m) if m.id == id);
        if let Some(ix) = self.rows.iter().position(row) {
            self.list.remeasure_items(ix..ix + 1);
        }
    }
}

fn new_list(rows: usize) -> ListState {
    let list = ListState::new(rows, ListAlignment::Top, px(400.));
    list.set_follow_mode(gpui::FollowMode::Tail);
    list
}

fn rows(messages: &[Message]) -> Vec<Row> {
    let mut rows = Vec::with_capacity(messages.len() + 8);
    let mut last: Option<u64> = None;
    for message in messages {
        if last.is_none_or(|last| !bots::same_day(last, message.at_ms)) {
            rows.push(Row::Day(message.at_ms));
        }
        last = Some(message.at_ms);
        rows.push(Row::Said(message.clone()));
    }
    rows
}

/// `text` as Markdown that says just that, line for line. The view of Markdown
/// is the one whose text can be selected and whose links can be clicked, and an
/// address of the web is the only thing in `text` that is taken for more than
/// it is.
fn as_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    for line in text.lines() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        let body = line.trim_start_matches([' ', '\t']);
        if body.is_empty() {
            // A line of its own, where Markdown would see none.
            out.push('\u{a0}');
            continue;
        }
        for c in line[..line.len() - body.len()].chars() {
            out.push_str(if c == '\t' {
                "\u{a0}\u{a0}\u{a0}\u{a0}"
            } else {
                "\u{a0}"
            });
        }
        for (ix, word) in body.split(' ').enumerate() {
            if ix > 0 {
                out.push(' ');
            }
            word_as_markdown(word, &mut out);
        }
    }
    out
}

fn word_as_markdown(word: &str, out: &mut String) {
    let plain = |text: &str, out: &mut String| {
        for c in text.chars() {
            if c.is_ascii_punctuation() {
                out.push('\\');
            }
            out.push(c);
        }
    };
    let address = ["https://", "http://"]
        .iter()
        .filter_map(|scheme| word.find(scheme))
        .min()
        .map(|at| {
            let rest = &word[at..];
            // No space is written before what follows it in Chinese, and what
            // ends a sentence is not of the address that ends it.
            let end = rest
                .find(|c: char| !c.is_ascii() || matches!(c, '<' | '>' | '"' | '`' | '\\'))
                .unwrap_or(rest.len());
            let address = rest[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', '\'']);
            (at, address)
        })
        .filter(|(_, address)| is_web_address(address) && !address.ends_with("://"));
    match address {
        Some((at, address)) => {
            plain(&word[..at], out);
            out.push('<');
            out.push_str(address);
            out.push('>');
            plain(&word[at + address.len()..], out);
        }
        None => plain(word, out),
    }
}

/// Whether `url` names whatever machine it is opened on, in any of the ways that
/// a browser takes for one.
fn is_loopback(url: &str) -> bool {
    let Ok(url) = url::Url::parse(url) else {
        return false;
    };
    let ip = match url.host() {
        Some(url::Host::Domain(name)) => {
            let name = name.strip_suffix('.').unwrap_or(name);
            return name == "localhost" || name.ends_with(".localhost");
        }
        Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip),
        Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip).to_canonical(),
        None => return false,
    };
    ip.is_loopback() || ip.is_unspecified()
}

/// A bot by the first letter of its name.
pub(crate) fn bot_avatar(name: &str, size: f32, cx: &App) -> gpui::Div {
    let first = name.graphemes(true).next().unwrap_or("·").to_uppercase();
    div()
        .flex_shrink_0()
        .size(px(size))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(cx.theme().muted_foreground)
        .text_color(cx.theme().background)
        .text_size(px(size * 0.6))
        .font_weight(FontWeight::MEDIUM)
        .child(first)
}

impl BotTone {
    pub(crate) fn ink(self, quiet: gpui::Hsla, cx: &App) -> gpui::Hsla {
        match self {
            BotTone::Quiet => quiet,
            BotTone::Waits => cx.theme().warning,
            BotTone::Broken => cx.theme().danger,
        }
    }
}

impl Tty7App {
    /// The bots of the machine that this window's workspace is on.
    pub(crate) fn bots_here(&self, cx: &App) -> Vec<ShownBot> {
        let host = self.spawn_host(cx);
        bots::board(cx).map_or_else(Vec::new, |board| board.read(cx).bots(host).to_vec())
    }

    pub(crate) fn has_bots_here(&self, cx: &App) -> bool {
        let host = self.spawn_host(cx);
        bots::board(cx).is_some_and(|board| !board.read(cx).bots(host).is_empty())
    }

    /// Whether the page of a bot is in the place of the tab.
    pub(crate) fn on_bot_page(&self) -> bool {
        matches!(self.main_selection, MainSelection::Bot(_))
    }

    /// Whether the user, looking at this window, has what `it` says in front of
    /// them. Its row in the sidebar is not that: it can change unnoticed.
    pub(crate) fn shows_bot(&self, it: BotRef) -> bool {
        self.window_active()
            && self.main_selection == MainSelection::Bot(it)
            && !self.settings_in_front()
    }

    pub(crate) fn select_bot(&mut self, it: BotRef, window: &mut Window, cx: &mut Context<Self>) {
        if self.main_selection != MainSelection::Bot(it) {
            self.clear_virtual_selection();
            self.main_selection = MainSelection::Bot(it);
            // From a page that was scrolled up, the way back is to the end.
            self.bot_page.of = None;
        }
        // Away from the terminal that is not on screen now, where what is typed
        // would go to its shell.
        self.focus_active(window, cx);
        self.sync_bot_page(cx);
        cx.notify();
    }

    /// Back to the tab, if the page is open. For a command that is for a tab or a
    /// pane without saying which, that is all it does then: it is for the ones
    /// behind the page, where nobody sees what comes of it.
    pub(crate) fn leave_bot_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.on_bot_page() {
            return false;
        }
        self.clear_virtual_selection();
        let file = self.document_front() == Some(OverlayTop::Code);
        if file && self.document_dock_px(window, cx).is_none() {
            // The terminal is behind that one.
            self.focus_code_panel(window, cx);
        } else {
            self.focus_active(window, cx);
        }
        cx.notify();
        true
    }

    /// Brings the page, if it is open, up to what is known of its bot.
    pub(crate) fn sync_bot_page(&mut self, cx: &App) {
        let (MainSelection::Bot(it), Some(board)) = (self.main_selection, bots::board(cx)) else {
            return;
        };
        if let Some(bot) = board.read(cx).bot(it) {
            self.bot_page.show(it, bot.messages());
        }
    }

    /// The page was drawn. What it shows while somebody is there is read.
    fn bot_page_drawn(&mut self, cx: &mut Context<Self>) {
        let (MainSelection::Bot(it), Some(board)) = (self.main_selection, bots::board(cx)) else {
            return;
        };
        if self.bot_page.of == Some(it)
            && self.shows_bot(it)
            && let Some(seq) = self.bot_page.read_to()
        {
            board.update(cx, |board, cx| board.mark_read(it, seq, cx));
        }
    }

    pub(crate) fn render_bot_page(&self, it: BotRef, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let page = v_flex()
            .id("bot-page")
            .debug_selector(|| "bot-page".into())
            .track_focus(&self.bot_page.focus)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" && !ev.keystroke.modifiers.modified() {
                    cx.stop_propagation();
                    this.leave_bot_page(window, cx);
                }
            }))
            .size_full()
            .bg(crate::ui::theme::workspace_surface_color(cx))
            .text_color(cx.theme().foreground);
        let empty = |text: L10nKey| {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(muted)
                .child(t(text))
        };
        let board = bots::board(cx).map(|board| {
            let board = board.read(cx);
            let connected = board
                .host_of(it)
                .is_some_and(|host| board.is_connected(host));
            let remote = board.host_of(it).is_some_and(|host| !host.is_local());
            (board.bot(it).cloned(), connected, remote)
        });
        let Some((Some(bot), connected, remote)) = board else {
            return page.child(empty(L10nKey::BotGone)).into_any_element();
        };
        let page = page.child(self.bot_page_header(&bot, connected, remote, cx));
        if self.bot_page.rows.is_empty() {
            return match bot.unreadable {
                Some(_) => page.into_any_element(),
                None => page.child(empty(L10nKey::BotNothingYet)).into_any_element(),
            };
        }
        let rows = self.bot_page.rows.clone();
        let list = self.bot_page.list.clone();
        let app = cx.entity().downgrade();
        let now_ms = bots::now_ms();
        let reasons = Rc::new(self.bot_page.reasons.clone());
        let body = gpui::list(list.clone(), move |ix, _window, cx| {
            let row = match rows.get(ix) {
                Some(Row::Day(at_ms)) => day_row(*at_ms, now_ms, cx),
                Some(Row::Said(message)) => {
                    let open = reasons.contains(&message.id);
                    said_row(it, message, open, now_ms, &app, cx)
                }
                None => div().into_any_element(),
            };
            div().w_full().px(px(INSET)).child(row).into_any_element()
        })
        .size_full()
        .pb(px(INSET));
        let app = cx.entity().downgrade();
        page.child(crate::ui::scrollbar::with_vertical_scrollbar(
            "bot-page-scrollbar",
            body,
            &list,
        ))
        // After the list, which knows by then whether it is at its end.
        .child(gpui::canvas(
            |_, _, _| {},
            move |_, _, _, cx| {
                cx.defer(move |cx| {
                    let _ = app.update(cx, |app, cx| app.bot_page_drawn(cx));
                });
            },
        ))
        .into_any_element()
    }

    fn bot_page_header(
        &self,
        bot: &ShownBot,
        connected: bool,
        remote: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let now_ms = bots::now_ms();
        let known = bot.bot.as_ref();
        let (state, ink) = if let Some(why) = &bot.unreadable {
            let text = format!("{} ({why})", t(L10nKey::BotUnreadable));
            (text, cx.theme().danger)
        } else if bot.lost {
            (bot.lost_text(now_ms), cx.theme().danger)
        } else {
            let alive = match known {
                // Only of one that says when it is to be missed can it be told.
                Some(known) if connected && known.stale_after_secs.is_some() => {
                    t(L10nKey::BotOnline).to_string()
                }
                Some(known) => bots::heard(L10nKey::BotHeard, known.seen_at_ms, now_ms),
                None => String::new(),
            };
            let next = known.and_then(|known| known.next.clone());
            let parts: Vec<String> = [Some(alive), next].into_iter().flatten().collect();
            (parts.join(" · "), muted)
        };
        let url = known
            .and_then(|known| known.url.clone())
            .filter(|url| is_web_address(url));
        let elsewhere = url.clone().filter(|url| remote && is_loopback(url));
        let line = |text: String, ink| {
            div()
                .w_full()
                .min_w_0()
                .whitespace_normal()
                .text_xs()
                .text_color(ink)
                .child(text)
        };
        h_flex()
            .flex_shrink_0()
            .w_full()
            .items_start()
            .gap_3()
            .px(px(INSET))
            .pt(px(INSET))
            .pb_3()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(bot_avatar(bot.name(), 28., cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
                    .child(
                        div()
                            .debug_selector(|| "bot-page-name".into())
                            .w_full()
                            .truncate()
                            .text_size(rems(1.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(bot.name().to_string()),
                    )
                    .child(line(state, ink))
                    .when(!connected, |lines| {
                        lines.child(line(t(L10nKey::BotOutOfTouch).to_string(), muted))
                    })
                    .when_some(elsewhere.clone(), |lines, url| {
                        let text = t_fmt(L10nKey::BotUrlElsewhere, &[("url", &url)]);
                        lines.child(line(text, muted))
                    }),
            )
            .when_some(url.filter(|_| elsewhere.is_none()), |header, url| {
                header.child(
                    crate::ui::agent_session::action_button(
                        "bot-page-url",
                        t(L10nKey::BotOpenUrl).to_string(),
                        true,
                        cx,
                    )
                    .debug_selector(|| "bot-page-url".into())
                    .role(gpui::Role::Button)
                    .on_click(move |_, window, cx| crate::ui::links::open(&url, window, cx)),
                )
            })
            .into_any_element()
    }
}

fn day_row(at_ms: u64, now_ms: u64, cx: &App) -> AnyElement {
    div()
        .w_full()
        .pt_5()
        .pb_1()
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(cx.theme().muted_foreground)
        .child(bots::day(at_ms, now_ms))
        .into_any_element()
}

fn said_row(
    it: BotRef,
    message: &Message,
    reason_open: bool,
    now_ms: u64,
    app: &gpui::WeakEntity<Tty7App>,
    cx: &App,
) -> AnyElement {
    let muted = cx.theme().muted_foreground;
    let id = message.id;
    let label = match message.kind {
        MessageKind::Ask => Some((L10nKey::BotAsksLabel, BotTone::Waits)),
        MessageKind::Problem => Some((L10nKey::BotProblemLabel, BotTone::Broken)),
        MessageKind::Tell | MessageKind::Reply => None,
    };
    let labelled = label.is_some();
    let done = message.done_at_ms;
    let label = label.map(|(text, tone)| {
        let ink = if done.is_some() {
            muted
        } else {
            tone.ink(muted, cx)
        };
        div()
            .text_xs()
            .line_height(rems(1.25))
            .font_weight(FontWeight::MEDIUM)
            .text_color(ink)
            .child(t(text))
    });
    let text = |part: &str, text: &str| {
        selectable(
            format!("bot-{}-{part}-{id}-{}", it.index(), message.seq),
            text,
            cx,
        )
    };
    let reason = message.because.as_deref().map(|because| {
        let app = app.clone();
        v_flex()
            .w_full()
            .gap_1()
            .child(
                h_flex()
                    .id(("bot-reason", id))
                    .debug_selector(move || format!("bot-reason-{id}"))
                    .role(gpui::Role::Button)
                    .aria_expanded(reason_open)
                    .items_center()
                    .gap(px(4.))
                    .text_xs()
                    .text_color(muted)
                    .cursor_pointer()
                    .child(t(L10nKey::BotBecause))
                    .child(
                        Icon::new(match reason_open {
                            true => IconName::ChevronDown,
                            false => IconName::ChevronRight,
                        })
                        .size(px(10.)),
                    )
                    .on_click(move |_, _window, cx| {
                        let _ = app.update(cx, |app, cx| {
                            app.bot_page.toggle_reason(id);
                            cx.notify();
                        });
                    }),
            )
            .when(reason_open, |block| {
                block.child(
                    div()
                        .debug_selector(move || format!("bot-reason-text-{id}"))
                        .w_full()
                        .p_2()
                        .rounded(crate::ui::rounding::ROW_RADIUS)
                        .bg(cx.theme().secondary.opacity(0.5))
                        .text_xs()
                        .text_color(muted)
                        .child(text("because", because)),
                )
            })
    });
    let ended = done.map(|at_ms| {
        let when = match bots::same_day(at_ms, message.at_ms) {
            true => bots::clock_time(at_ms),
            false => format!("{} {}", bots::day(at_ms, now_ms), bots::clock_time(at_ms)),
        };
        v_flex()
            .w_full()
            .pl_2()
            .border_l_2()
            .border_color(cx.theme().border)
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .font_features(tabular())
                    .child(format!("{} · {when}", t(L10nKey::BotDone))),
            )
            .children(message.outcome.as_deref().map(|o| text("outcome", o)))
    });
    // What suggests an answer is of no use once there was one.
    let options = (done.is_none() && !message.options.is_empty()).then(|| {
        let options = message.options.join(" / ");
        div()
            .text_xs()
            .text_color(muted)
            .child(t_fmt(L10nKey::BotSuggests, &[("options", &options)]))
    });
    h_flex()
        .id(("bot-said", id))
        .debug_selector(move || format!("bot-said-{id}"))
        .w_full()
        .items_start()
        .gap_2()
        .py_2()
        .child(
            div()
                .flex_none()
                .w(rems(3.))
                .text_xs()
                // Next to the label, or else to the text, whose lines are higher.
                .line_height(rems(if labelled { 1.25 } else { 1.4 }))
                .text_color(muted)
                .font_features(tabular())
                .child(bots::clock_time(message.at_ms)),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .max_w(rems(TEXT_WIDTH))
                .gap_1()
                .text_sm()
                .children(label)
                .child(text("text", &message.text))
                .children(options)
                .children(ended)
                .children(reason),
        )
        .into_any_element()
}

/// Text that can be selected and copied, just as it is.
fn selectable(id: String, text: &str, cx: &App) -> AnyElement {
    let style = gpui_component::text::TextViewStyle {
        paragraph_gap: rems(0.),
        ..crate::ui::theme::markdown_style(cx)
    };
    gpui_component::text::TextView::markdown(SharedString::from(id), as_markdown(text))
        .style(style)
        .selectable(true)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::app::quit_gpui_tests::{Win, launch, open_window};
    use crate::ui::bots::tests::{say, take_told, wait_until};
    use gpui::{Modifiers, TestAppContext};
    use tty7_core::core::bots::{BOTS_DIR, Store};
    use tty7_core::host::HostId;

    #[test]
    fn text_is_shown_as_it_is() {
        for (text, markdown) in [
            ("One is in.", r"One is in\."),
            ("# not *a* heading", r"\# not \*a\* heading"),
            ("- a\n- b", "\\- a\n\n\\- b"),
            ("a\n\nb", "a\n\n\u{a0}\n\nb"),
            ("  in", "\u{a0}\u{a0}in"),
            ("a  b", "a  b"),
            (
                "See https://a.example/x_y?z=1, please",
                r"See <https://a.example/x_y?z=1>\, please",
            ),
            ("看（http://a.example/x）。", "看（<http://a.example/x>）。"),
            ("https:// alone", r"https\:\/\/ alone"),
            ("file:///etc", r"file\:\/\/\/etc"),
        ] {
            assert_eq!(as_markdown(text), markdown, "{text}");
        }
    }

    #[test]
    fn a_local_address_is_told_from_one_that_others_can_open() {
        for url in [
            "http://localhost:8080/x",
            "http://LOCALHOST",
            "http://127.0.0.1/",
            "http://127.1.2.3:80",
            "http://[::1]:8080/",
            "http://0.0.0.0:8080?x",
            "http://me@localhost/",
            "http://localhost.:8080/",
            "http://bills.localhost/",
            "http://127.1:8080/",
            "http://2130706433/",
            "http://0x7f.0.0.1/",
            "http://[::ffff:127.0.0.1]/",
        ] {
            assert!(is_loopback(url), "{url}");
        }
        for url in [
            "https://localhost.example/",
            "http://192.168.1.2/",
            "http://box:8080/localhost",
            "http://[fe80::1]/",
        ] {
            assert!(!is_loopback(url), "{url}");
        }
    }

    #[test]
    fn each_day_has_its_line() {
        let day = 24 * 60 * 60 * 1000;
        let said = |seq: u64, at_ms: u64| Message {
            id: seq,
            seq,
            at_ms,
            key: None,
            kind: MessageKind::Tell,
            text: "x".into(),
            options: Vec::new(),
            because: None,
            done_at_ms: None,
            outcome: None,
        };
        let now = 1_800_000_000_000;
        let messages = [said(1, now), said(2, now), said(3, now + day)];
        let rows = rows(&messages);
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0], Row::Day(now));
        assert_eq!(rows[3], Row::Day(now + day));
    }

    /// A window on this machine, which has the bot `invoice`.
    fn window_with_a_bot(cx: &mut TestAppContext) -> (Win, Store, BotRef) {
        launch(cx, false);
        let config_dir = crate::core::config::config_dir_path().expect("a directory");
        let _ = std::fs::remove_dir_all(config_dir.join(BOTS_DIR));
        let store = Store::new(&config_dir);
        let said = tty7_core::core::bots::Said {
            kind: MessageKind::Tell,
            key: Some("a".into()),
            text: "One is in".into(),
            options: Vec::new(),
            because: Some("A mail came".into()),
        };
        let id = "invoice".parse().expect("an id");
        store.say(&id, said, bots::now_ms()).expect("filed");
        say(&store, "invoice", MessageKind::Ask, "b", "Stopped?");
        cx.update(crate::ui::bots::init);
        let mut win = open_window(cx);
        let mut it = None;
        wait_until(&mut win.vcx, "the bot is known", |cx| {
            let board = bots::board(cx).expect("there");
            it = board.read(cx).bots(HostId::LOCAL).first().map(|bot| bot.it);
            it.is_some()
        });
        draw(&mut win);
        (win, store, it.expect("there"))
    }

    fn draw(win: &mut Win) {
        win.vcx.run_until_parked();
        win.vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
    }

    fn click(win: &mut Win, selector: &'static str) {
        let at = win.vcx.debug_bounds(selector).expect(selector).center();
        win.vcx.simulate_click(at, Modifiers::none());
        draw(win);
    }

    fn open(win: &mut Win, it: BotRef) {
        let app = win.app.clone();
        win.vcx
            .update(|window, cx| app.update(cx, |app, cx| app.select_bot(it, window, cx)));
        draw(win);
        assert_eq!(selection(win), MainSelection::Bot(it));
    }

    /// How many messages of `it` wait to be read.
    fn unread(win: &Win, it: BotRef) -> usize {
        win.vcx.read(|cx| {
            let board = bots::board(cx).expect("there").read(cx);
            let bot = board.bot(it).expect("there");
            bot.messages().iter().filter(|m| m.seq > bot.read).count()
        })
    }

    /// How many messages are on the page. The days between them are as many as
    /// there were midnights.
    fn said(app: &gpui::Entity<Tty7App>, cx: &App) -> usize {
        let rows = &app.read(cx).bot_page.rows;
        let is_said = |row: &&Row| matches!(row, Row::Said(_));
        rows.iter().filter(is_said).count()
    }

    fn selection(win: &Win) -> MainSelection {
        win.app.read_with(&win.vcx, |app, _| app.main_selection())
    }

    #[gpui::test]
    fn a_click_on_a_bot_opens_what_it_said_and_escape_goes_back(cx: &mut TestAppContext) {
        let (mut win, store, it) = window_with_a_bot(cx);
        assert_eq!(unread(&win, it), 2);
        assert!(win.vcx.debug_bounds("bot-page").is_none());

        click(&mut win, "sidebar-bot-invoice");
        assert_eq!(selection(&win), MainSelection::Bot(it));
        assert!(win.vcx.debug_bounds("bot-page-name").is_some());
        assert_eq!(unread(&win, it), 0);
        let app = win.app.clone();
        win.vcx.update(|window, cx| {
            let app = app.read(cx);
            assert!(app.bot_page.focus.is_focused(window));
            assert!(
                app.pane_in_front(window, cx).is_none(),
                "nobody types there"
            );
        });
        assert_eq!(win.vcx.read(|cx| said(&app, cx)), 2);

        // What is said while the user is there is read as well.
        say(&store, "invoice", MessageKind::Tell, "c", "Another one");
        wait_until(&mut win.vcx, "it is on the page", |cx| said(&app, cx) == 3);
        draw(&mut win);
        assert_eq!(unread(&win, it), 0);

        win.vcx.simulate_keystrokes("escape");
        draw(&mut win);
        assert_eq!(selection(&win), MainSelection::Tab);
        assert!(win.vcx.debug_bounds("bot-page").is_none());
        win.vcx.update(|window, cx| {
            assert!(app.read(cx).pane_in_front(window, cx).is_some());
        });
    }

    /// What is for a tab or a pane without saying which is for one that is not
    /// in sight then. It comes back, and that is all.
    #[gpui::test]
    fn no_command_reaches_a_terminal_that_is_not_in_sight(cx: &mut TestAppContext) {
        use crate::core::actions as a;
        use crate::terminal::view::quiet_test_pane;
        use crate::ui::app::Tab;
        use crate::ui::pane::{Pane, PaneSlot};
        use crate::ui::search::CommandKind;
        use gpui::Axis;

        let (mut win, _store, it) = window_with_a_bot(cx);
        let app = win.app.clone();
        let _streams = win.vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                let mut streams = Vec::new();
                let mut pane = |id| {
                    let (view, stream) = quiet_test_pane(id, window, cx);
                    streams.push(stream);
                    Pane::leaf(PaneSlot::Ready(view))
                };
                let split = Pane::split_node(Axis::Horizontal, 0.5, pane(2), pane(3));
                app.tabs.insert(0, Tab::new(split));
                app.tabs.push(Tab::new(pane(4)));
                app.active = 0;
                let left = app.tabs[0].pane.leaves()[0].clone();
                app.focus_leaf(&left, window, cx);
                streams
            })
        });
        draw(&mut win);
        let layout = |win: &mut Win| {
            win.vcx.update(|window, cx| {
                let app = app.read(cx);
                let panes: Vec<_> = app
                    .tabs
                    .iter()
                    .flat_map(|tab| tab.pane.leaves())
                    .map(|leaf| leaf.entity_id())
                    .collect();
                let front = app.pane_in_front(window, cx).map(|pane| pane.entity_id());
                (panes, front, app.maximized.is_some(), app.tabs.len())
            })
        };
        let before = layout(&mut win);
        assert_eq!((before.0.len(), before.2, before.3), (4, false, 3));
        assert_eq!(before.1, Some(before.0[0]));

        let actions: [fn() -> Box<dyn gpui::Action>; 11] = [
            || Box::new(a::CloseActiveTab),
            || Box::new(a::CloseOtherTabs),
            || Box::new(a::CloseTabsToTheRight),
            || Box::new(a::HibernateTab),
            || Box::new(a::ToggleMaximizePane),
            || Box::new(a::FocusPaneRight),
            || Box::new(a::FocusNextPane),
            || Box::new(a::ResizePaneRight),
            || Box::new(a::SwapPaneNext),
            || Box::new(a::ForkAgentSession),
            || Box::new(a::ForkAgentSessionRight),
        ];
        for action in actions {
            open(&mut win, it);
            let action = action();
            let name = action.name();
            win.vcx
                .update(|window, cx| window.dispatch_action(action, cx));
            draw(&mut win);
            assert_eq!(selection(&win), MainSelection::Tab, "{name}");
            assert_eq!(layout(&mut win), before, "{name}");
        }
        for kind in [
            CommandKind::ClosePane,
            CommandKind::CloseOtherTabs,
            CommandKind::CloseTabsToTheRight,
            CommandKind::HibernateTab,
            CommandKind::ToggleMaximizePane,
            CommandKind::SwapPanePrev,
            CommandKind::SendSelectionToAgent,
            CommandKind::SendGitDiffToAgent,
        ] {
            open(&mut win, it);
            let name = format!("{kind:?}");
            win.vcx.update(|window, cx| {
                app.update(cx, |app, cx| {
                    assert!(app.focused_leaf(window, cx).is_none());
                    app.run_command(kind, window, cx);
                })
            });
            draw(&mut win);
            assert_eq!(selection(&win), MainSelection::Tab, "{name}");
            assert_eq!(layout(&mut win), before, "{name}");
        }

        open(&mut win, it);
        win.vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                let leaf = app.tabs[0].pane.leaves()[0].clone();
                app.focus_leaf(&leaf, window, cx);
            });
        });
        assert_eq!(selection(&win), MainSelection::Tab);
    }

    /// An open file is of its tab: it goes and comes back with that, also where
    /// it takes all of the room.
    #[gpui::test]
    fn the_page_takes_the_place_of_an_open_file(cx: &mut TestAppContext) {
        use crate::core::config::DocumentLayout;
        let (mut win, _store, it) = window_with_a_bot(cx);
        let app = win.app.clone();
        for layout in [DocumentLayout::Fill, DocumentLayout::Dock] {
            win.vcx.update(|window, cx| {
                app.update(cx, |app, cx| {
                    app.tabs[0].document_layout = Some(layout);
                    if !app.code_panel_visible() {
                        app.toggle_code_panel(window, cx);
                    }
                    assert!(app.document_front().is_some());
                })
            });
            open(&mut win, it);
            app.read_with(&win.vcx, |app, _| assert!(app.document_front().is_none()));
            // Nothing lies over it that would take the click.
            let id = app.read_with(&win.vcx, |app, _| match &app.bot_page.rows[1] {
                Row::Said(message) => message.id,
                Row::Day(_) => unreachable!("one day has one row"),
            });
            click(&mut win, format!("bot-reason-{id}").leak());
            let text = format!("bot-reason-text-{id}").leak();
            assert!(win.vcx.debug_bounds(text).is_some());

            win.vcx.simulate_keystrokes("escape");
            draw(&mut win);
            win.vcx.update(|window, cx| {
                app.update(cx, |app, cx| {
                    assert_eq!(app.main_selection(), MainSelection::Tab);
                    if app.document_dock_px(window, cx).is_none() {
                        let file = app.editor_panel_has_focus(window, cx);
                        assert!(file, "nobody types into a terminal behind a file");
                    }
                })
            });

            // What shows a file shows its tab, and the file with it.
            open(&mut win, it);
            win.vcx.update(|window, cx| {
                app.update(cx, |app, cx| {
                    app.toggle_code_panel(window, cx);
                    assert_eq!(app.main_selection(), MainSelection::Tab);
                    assert!(app.document_front().is_some());
                })
            });
        }
    }

    #[gpui::test]
    fn what_comes_in_below_is_not_read_until_the_user_gets_there(cx: &mut TestAppContext) {
        let (mut win, store, it) = window_with_a_bot(cx);
        for n in 0..40 {
            say(&store, "invoice", MessageKind::Tell, &format!("n{n}"), "x");
        }
        let app = win.app.clone();
        open(&mut win, it);
        wait_until(&mut win.vcx, "all are there", |cx| said(&app, cx) == 42);
        draw(&mut win);
        assert_eq!(unread(&win, it), 0);

        let middle = win.vcx.debug_bounds("bot-page").expect("there").center();
        let scroll = |win: &mut Win, by: f32| {
            win.vcx.simulate_event(gpui::ScrollWheelEvent {
                position: middle,
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(by))),
                ..Default::default()
            });
            draw(win);
        };
        scroll(&mut win, 300.);
        say(&store, "invoice", MessageKind::Tell, "last", "the last");
        wait_until(&mut win.vcx, "it came in", |cx| said(&app, cx) == 43);
        draw(&mut win);
        assert_eq!(unread(&win, it), 1);

        scroll(&mut win, -5000.);
        assert_eq!(unread(&win, it), 0);
    }

    /// The page of another bot does not show it, and nor does a page that nobody
    /// looks at.
    #[gpui::test]
    fn the_user_is_told_of_what_is_not_in_front_of_them(cx: &mut TestAppContext) {
        let (mut win, store, it) = window_with_a_bot(cx);
        say(&store, "mail", MessageKind::Tell, "a", "Hello");
        wait_until(&mut win.vcx, "both are known", |cx| {
            let board = bots::board(cx).expect("there");
            board.read(cx).bots(HostId::LOCAL).len() == 2
        });
        open(&mut win, it);
        take_told();
        let app = win.app.clone();
        say(&store, "invoice", MessageKind::Ask, "c", "Which one?");
        wait_until(&mut win.vcx, "it is on the page", |cx| said(&app, cx) == 3);
        assert_eq!(take_told(), []);

        say(&store, "mail", MessageKind::Problem, "b", "No mail");
        let mut told = Vec::new();
        wait_until(&mut win.vcx, "they are told", |_| {
            told.extend(take_told());
            !told.is_empty()
        });
        assert_eq!((told.len(), &*told[0].title), (1, "mail"));

        win.vcx.deactivate_window();
        say(&store, "invoice", MessageKind::Ask, "d", "Still there?");
        wait_until(&mut win.vcx, "they are told of both", |_| {
            told.extend(take_told());
            told.len() == 2
        });
        assert_eq!(told[1].body, "Still there?");
        draw(&mut win);
        assert_eq!(unread(&win, it), 1);
    }

    /// Both happen to a window whose connection comes back.
    #[gpui::test]
    fn the_page_stays_as_the_workspace_is_read_anew(cx: &mut TestAppContext) {
        let (mut win, _store, it) = window_with_a_bot(cx);
        let app = win.app.clone();
        win.vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.select_bot(it, window, cx);
                app.reset_agent_session_state(cx);
                assert_eq!(app.main_selection(), MainSelection::Bot(it));
                let same = app.workspace;
                app.adopt_workspace(same, Default::default(), window, cx);
                assert_eq!(app.main_selection(), MainSelection::Bot(it));
                assert!(app.bot_page.focus.is_focused(window));
            })
        });
        draw(&mut win);
        assert!(win.vcx.debug_bounds("bot-page").is_some());
        assert!(
            win.vcx.debug_bounds("sidebar-bot-invoice").is_some(),
            "also without a tab"
        );

        let other = tty7_core::core::session::WorkspaceId::new();
        win.vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.adopt_workspace(other, Default::default(), window, cx);
                assert_eq!(app.main_selection(), MainSelection::Tab);
            })
        });
    }
}
