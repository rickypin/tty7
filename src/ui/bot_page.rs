//! The page of a standing bot, in the place of the tab: what it said and what the
//! user said to it, and how it is doing.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, Bounds, Context, Entity, FocusHandle, FontWeight, KeyDownEvent, ListAlignment,
    ListState, Pixels, SharedString, Subscription, WeakEntity, Window, div, prelude::*, px, rems,
};
use gpui_component::input::{Input as TextInput, InputEvent, InputState};
use gpui_component::notification::Notification;
use gpui_component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use tty7_core::core::bots::{
    Entry, Input, Message, MessageKind, Rule, What, is_web_address, said_by_user,
};
use unicode_segmentation::UnicodeSegmentation as _;

use crate::ui::app::{MainSelection, OverlayTop, Tty7App};
use crate::ui::bots::{self, BotRef, BotTone, ShownBot, Way};
use crate::ui::diff_overlay::tabular;
use crate::ui::i18n::{L10nKey, t, t_fmt};
use crate::ui::own_window;

/// As wide as text is still easy to read.
const TEXT_WIDTH: f32 = 46.;

/// Of the column to the left of the text, with the times.
const TIME_WIDTH: f32 = 3.;

/// Of the page itself. The rows of a list have to bring their own.
const INSET: f32 = 24.;

/// How long a button has to be where it is before a press on it counts. The next
/// question can come to where the pointer is, and the second of two quick clicks
/// would answer what nobody has read.
const SETTLES_IN: Duration = Duration::from_millis(800);

/// What this window has of the page, whichever bot it is of.
pub(crate) struct BotPage {
    pub(crate) focus: FocusHandle,
    of: Option<BotRef>,
    rows: Rc<Vec<Row>>,
    list: ListState,
    /// The messages, by their ids, whose reason is shown.
    reasons: HashSet<u64>,
    /// Whether the rules that the bot goes by are shown.
    rules_open: bool,
    /// The rules on the page, each with when it came to where it is.
    rules: Vec<(Rule, Since)>,
    /// Where the questions are whose buttons can be pressed, by their ids and
    /// their seqs, and since when.
    places: HashMap<(u64, u64), (Option<Bounds<Pixels>>, Since)>,
    /// The rows are others than those in `places`.
    changed: bool,
    /// The user has scrolled since then.
    scrolled: Rc<Cell<bool>>,
    /// What the user writes to it.
    input: Entity<InputState>,
    /// What was written to the other bots and not sent.
    drafts: HashMap<BotRef, Draft>,
    /// The bot that it is written to: the one whose page was open last.
    writing_to: Option<BotRef>,
    /// The question that what is written answers, and not just anything.
    answering: Option<Asked>,
    /// It is not asked any more, or not like that. What was written to answer it
    /// is not to go to the bot as something else without the user knowing.
    answering_late: bool,
    _input_sub: Subscription,
}

#[derive(Default)]
struct Draft {
    text: String,
    answering: Option<Asked>,
}

/// A question, as the user had it before them.
#[derive(Clone, Debug, PartialEq)]
struct Asked {
    id: u64,
    seq: u64,
    key: String,
    reference: Option<String>,
    text: String,
}

impl Asked {
    /// `None` of a message that is no question to be answered.
    fn of(message: &Message) -> Option<Asked> {
        (message.kind == MessageKind::Ask && message.is_open()).then_some(())?;
        Some(Asked {
            id: message.id,
            seq: message.seq,
            key: message.key.clone()?,
            reference: message.reference.clone(),
            text: bots::first_line(&message.text).chars().take(200).collect(),
        })
    }

    fn answer(self, option: Option<String>, text: Option<String>) -> What {
        What::Answer {
            key: self.key,
            seq: self.seq,
            asked: self.text,
            reference: self.reference,
            option,
            text,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Row {
    /// What follows was said on the day of this time.
    Day(u64),
    Said(Message, Answers),
    /// What the user said. With the question that it answers, if that is not
    /// right above it.
    User(Input, Way, Option<String>),
}

/// `None` if it was there when the page was opened, or if it was the user who
/// brought it there.
type Since = Option<Instant>;

fn has_settled(since: Since, now: Instant) -> bool {
    since.is_none_or(|since| now.saturating_duration_since(since) >= SETTLES_IN)
}

/// What there is to do about a question.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Answers {
    /// It is none, or it is over, or it was answered.
    None,
    /// To read what it suggests, since the bot takes no answers here.
    Read,
    Give,
}

impl BotPage {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Tty7App>) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .auto_grow(1, 8)
                .submit_on_enter(true)
        });
        let _input_sub = own_window::subscribe(
            &input,
            cx,
            |this: &mut Tty7App, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { shift: false, .. } => this.say_to_bot(window, cx),
                InputEvent::Change => cx.notify(),
                _ => {}
            },
        );
        BotPage {
            focus: cx.focus_handle(),
            of: None,
            rows: Rc::default(),
            list: new_list(0),
            reasons: HashSet::new(),
            rules_open: false,
            rules: Vec::new(),
            places: HashMap::new(),
            changed: false,
            scrolled: Rc::default(),
            input,
            drafts: HashMap::new(),
            writing_to: None,
            answering: None,
            answering_late: false,
            _input_sub,
        }
    }

    /// Goes over to the messages there are now. The list stays where the user
    /// has scrolled it to, or at its end if it was there. `written` is whether
    /// there is something in the input.
    fn show(&mut self, it: BotRef, bot: &ShownBot, written: bool, now: Instant) {
        let rows = rows(bot);
        let rules = bot.bot.as_ref().map_or(&[][..], |bot| &bot.rules);
        // What the bot asks by now may be something else.
        let still = |asked: &Asked| {
            rows.iter().any(|row| {
                matches!(row, Row::Said(m, Answers::Give) if m.id == asked.id && m.seq == asked.seq)
            })
        };
        self.answering_late = !self.answering.as_ref().is_some_and(still);
        if self.answering_late && !written {
            self.answering = None;
        }
        if self.of != Some(it) {
            self.of = Some(it);
            self.reasons.clear();
            self.list = new_list(rows.len());
            self.rows = Rc::new(rows);
            self.rules = rules.iter().map(|rule| (rule.clone(), None)).collect();
            self.places.clear();
            self.changed = false;
            self.scrolled = Rc::default();
            let scrolled = self.scrolled.clone();
            self.list
                .set_scroll_handler(move |_, _, _| scrolled.set(true));
            return;
        }
        let same = self.rules.iter().zip(rules).take_while(|(a, b)| a.0 == **b);
        let start = same.count();
        self.rules.truncate(start);
        let moved = rules[start..].iter().map(|rule| (rule.clone(), Some(now)));
        self.rules.extend(moved);
        if *self.rows == rows {
            return;
        }
        let same = self.rows.iter().zip(&rows).take_while(|(a, b)| a == b);
        let start = same.count();
        self.list.splice(start..self.rows.len(), rows.len() - start);
        self.rows = Rc::new(rows);
        self.changed = true;
    }

    /// Notes where the questions are, once the page is drawn. One that is new, or
    /// that something else has moved, is there from `now` on.
    fn note_places(&mut self, now: Instant) {
        let opened = self.places.is_empty() && !self.changed;
        let scrolled = self.scrolled.take() || self.list.is_scrollbar_dragging();
        let by_user = opened || (scrolled && !self.changed);
        self.changed = false;
        let mut places = HashMap::new();
        for (ix, row) in self.rows.iter().enumerate() {
            let Row::Said(message, Answers::Give) = row else {
                continue;
            };
            let question = (message.id, message.seq);
            let bounds = self.list.bounds_for_item(ix);
            let since = match self.places.get(&question) {
                Some((before, since)) if *before == bounds || by_user => *since,
                None if by_user => None,
                _ => Some(now),
            };
            places.insert(question, (bounds, since));
        }
        self.places = places;
    }

    /// How far somebody who has the page in front of them has read: to its end,
    /// unless they have scrolled up from there.
    fn read_to(&self) -> Option<u64> {
        let last = self.rows.iter().rev().find_map(|row| match row {
            Row::Said(message, _) => Some(message.seq),
            Row::Day(_) | Row::User(..) => None,
        })?;
        self.list.is_following_tail().then_some(last)
    }

    fn toggle_reason(&mut self, id: u64) {
        if !self.reasons.remove(&id) {
            self.reasons.insert(id);
        }
        let row = |row: &Row| matches!(row, Row::Said(m, _) if m.id == id);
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

fn rows(bot: &ShownBot) -> Vec<Row> {
    let conversation = bot.conversation();
    let mut rows = Vec::with_capacity(conversation.len() + 8);
    let mut last: Option<u64> = None;
    let mut above: Option<&Message> = None;
    for (entry, way) in &conversation {
        let at_ms = match entry {
            Entry::Bot(message) => message.at_ms,
            Entry::User(input) => input.at_ms,
        };
        if last.is_none_or(|last| !bots::same_day(last, at_ms)) {
            rows.push(Row::Day(at_ms));
        }
        last = Some(at_ms);
        match *entry {
            Entry::Bot(message) => {
                let answers = match Asked::of(message) {
                    Some(_) if bot.is_answered(message) => Answers::None,
                    Some(_) if bot.listens() => Answers::Give,
                    Some(_) => Answers::Read,
                    None => Answers::None,
                };
                rows.push(Row::Said(message.clone(), answers));
                above = Some(message);
            }
            Entry::User(input) => {
                let question = match &input.what {
                    // It is right above.
                    What::Answer { .. } if above.is_some_and(|m| input.answers(m)) => None,
                    What::Answer { asked, .. } if !asked.is_empty() => Some(asked.clone()),
                    _ => None,
                };
                let way = way.clone().unwrap_or(Way::Waits);
                rows.push(Row::User(input.clone(), way, question));
                above = None;
            }
        }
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
            self.bot_page.rules_open = false;
            self.take_up_draft(it, window, cx);
        }
        // Away from the terminal that is not on screen now, where what is typed
        // would go to its shell.
        self.focus_active(window, cx);
        self.sync_bot_page(cx);
        cx.notify();
    }

    /// Has the input hold what was written to `it`, and keeps what is in there for
    /// the bot that it was written to.
    fn take_up_draft(&mut self, it: BotRef, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.bot_on_page(cx).map(|bot| bot.name().to_string());
        let hint = t_fmt(L10nKey::BotSayTo, &[("name", &name.unwrap_or_default())]);
        let page = &mut self.bot_page;
        let input = page.input.clone();
        input.update(cx, |input, cx| input.set_placeholder(hint, window, cx));
        let before = page.writing_to.replace(it);
        if before == Some(it) {
            return;
        }
        let draft = page.drafts.remove(&it).unwrap_or_default();
        let was = Draft {
            text: input.read(cx).value().to_string(),
            answering: std::mem::replace(&mut page.answering, draft.answering),
        };
        if let Some(before) = before.filter(|_| !was.text.is_empty()) {
            page.drafts.insert(before, was);
        }
        input.update(cx, |input, cx| input.set_value(draft.text, window, cx));
    }

    /// Where the keyboard goes on the page of a bot: to what the user writes, if
    /// the bot takes that.
    pub(crate) fn focus_bot_page(&self, window: &mut Window, cx: &mut App) {
        let listens = self.bot_on_page(cx).is_some_and(|bot| bot.listens());
        if listens {
            let input = self.bot_page.input.clone();
            input.update(cx, |input, cx| input.focus(window, cx));
        } else {
            window.focus(&self.bot_page.focus, cx);
        }
    }

    fn bot_on_page(&self, cx: &App) -> Option<ShownBot> {
        let MainSelection::Bot(it) = self.main_selection else {
            return None;
        };
        bots::board(cx)?.read(cx).bot(it).cloned()
    }

    /// Sends the bot what the user has written.
    fn say_to_bot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let written = self.bot_page.input.read(cx).value();
        let text = match said_by_user(&written) {
            Ok(text) if text.is_empty() => return,
            Ok(text) => text,
            Err(e) => {
                let title = t(L10nKey::BotCannotSend);
                let why = Notification::error(e.to_string()).title(title);
                window.push_notification(why, cx);
                return;
            }
        };
        let what = match self.bot_page.answering.clone() {
            Some(_) if self.bot_page.answering_late => {
                window.push_notification(Notification::error(t(L10nKey::BotAnsweringLate)), cx);
                return;
            }
            Some(asked) => asked.answer(None, Some(text)),
            None => What::Say { text },
        };
        if self.tell_bot(what, window, cx) {
            self.bot_page.answering = None;
            let input = self.bot_page.input.clone();
            input.update(cx, |input, cx| input.set_value("", window, cx));
            // The user wants to see that it is there, and what comes back.
            self.bot_page.list.scroll_to_end();
        }
    }

    /// Whether it is on its way. If not, the user is told.
    fn tell_bot(&mut self, what: What, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let (MainSelection::Bot(it), Some(board)) = (self.main_selection, bots::board(cx)) else {
            return false;
        };
        let told = board.update(cx, |board, cx| board.tell_bot(it, what, cx));
        if told {
            self.sync_bot_page(cx);
        } else {
            window.push_notification(Notification::error(t(L10nKey::BotCannotSend)), cx);
        }
        cx.notify();
        told
    }

    /// The user has pressed one of the answers that a question suggests.
    fn answer_bot(
        &mut self,
        id: u64,
        seq: u64,
        option: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = cx.background_executor().now();
        let place = self.bot_page.places.get(&(id, seq));
        if !place.is_some_and(|(_, since)| has_settled(*since, now)) {
            return;
        }
        // It may have become another question under the pointer.
        let asked = self.bot_page.rows.iter().find_map(|row| match row {
            Row::Said(m, Answers::Give) if m.id == id && m.seq == seq => Asked::of(m),
            _ => None,
        });
        if let Some(asked) = asked {
            self.tell_bot(asked.answer(Some(option), None), window, cx);
        }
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
            let written = !self.bot_page.input.read(cx).value().trim().is_empty();
            let now = cx.background_executor().now();
            self.bot_page.show(it, bot, written, now);
        }
    }

    /// The page was drawn. What it shows while somebody is there is read.
    fn bot_page_drawn(&mut self, cx: &mut Context<Self>) {
        let (MainSelection::Bot(it), Some(board)) = (self.main_selection, bots::board(cx)) else {
            return;
        };
        self.bot_page.note_places(cx.background_executor().now());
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
        let page = page
            .child(self.bot_page_header(&bot, connected, remote, cx))
            .when(self.bot_page.rules_open, |page| {
                page.children(self.bot_page_rules(&bot, connected, cx))
            });
        let composer = self.bot_page_composer(&bot, connected, cx);
        if self.bot_page.rows.is_empty() {
            return match bot.unreadable {
                Some(_) => page.into_any_element(),
                None => page
                    .child(empty(L10nKey::BotNothingYet))
                    .children(composer)
                    .into_any_element(),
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
                Some(Row::Said(message, answers)) => {
                    let open = reasons.contains(&message.id);
                    let answers = (*answers, connected);
                    said_row(it, message, answers, open, now_ms, &app, cx)
                }
                Some(Row::User(input, way, question)) => {
                    user_row(it, input, way, question.as_deref(), &app, cx)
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
        .children(composer)
        .into_any_element()
    }

    /// Where the user writes to the bot, or why they cannot.
    fn bot_page_composer(
        &self,
        bot: &ShownBot,
        connected: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let muted = cx.theme().muted_foreground;
        let area = || {
            v_flex()
                .flex_shrink_0()
                .w_full()
                .px(px(INSET))
                .py_3()
                .border_t_1()
                .border_color(cx.theme().border)
        };
        if !bot.listens() {
            let asks = |m: &Message| m.kind == MessageKind::Ask && m.is_open();
            return bot.messages().iter().any(asks).then(|| {
                area()
                    .debug_selector(|| "bot-page-deaf".into())
                    .text_xs()
                    .text_color(muted)
                    .child(t(L10nKey::BotDoesNotListen))
                    .into_any_element()
            });
        }
        let late = self.bot_page.answering.is_some() && self.bot_page.answering_late;
        let can_send =
            connected && !late && !self.bot_page.input.read(cx).value().trim().is_empty();
        let answering = self.bot_page.answering.as_ref().map(|asked| {
            let text = t_fmt(L10nKey::BotAnswering, &[("text", &asked.text)]);
            h_flex()
                .debug_selector(|| "bot-page-answering".into())
                .w_full()
                .min_w_0()
                .gap_1()
                .items_center()
                .text_xs()
                .text_color(if late { cx.theme().danger } else { muted })
                .child(div().min_w_0().truncate().child(match late {
                    true => t(L10nKey::BotAnsweringLate).to_string(),
                    false => text,
                }))
                .child(
                    div()
                        .id("bot-page-answering-off")
                        .debug_selector(|| "bot-page-answering-off".into())
                        .role(gpui::Role::Button)
                        .flex_none()
                        .cursor_pointer()
                        .child(Icon::new(IconName::Close).size(px(12.)))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.bot_page.answering = None;
                            this.focus_bot_page(window, cx);
                            cx.notify();
                        })),
                )
        });
        let send = crate::ui::agent_session::action_button(
            "bot-page-send",
            t(L10nKey::BotSend).to_string(),
            can_send,
            cx,
        )
        .debug_selector(|| "bot-page-send".into())
        .role(gpui::Role::Button)
        .when(can_send, |send| {
            send.on_click(cx.listener(|this, _, window, cx| this.say_to_bot(window, cx)))
        });
        let composer = area()
            .id("bot-page-composer")
            .debug_selector(|| "bot-page-composer".into())
            .gap_1()
            .child(
                v_flex()
                    .w_full()
                    .max_w(rems(TEXT_WIDTH + TIME_WIDTH))
                    .gap_1()
                    .children(answering)
                    .child(
                        h_flex()
                            .w_full()
                            .items_end()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(TextInput::new(&self.bot_page.input).small()),
                            )
                            .child(send),
                    ),
            );
        Some(composer.into_any_element())
    }

    /// What the bot goes by, each to be taken back.
    fn bot_page_rules(
        &self,
        bot: &ShownBot,
        connected: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let rules = bot.bot.as_ref().map(|bot| &bot.rules)?;
        if rules.is_empty() {
            return None;
        }
        let muted = cx.theme().muted_foreground;
        let listens = bot.listens();
        let row = |ix: usize, rule: &Rule, cx: &mut Context<Self>| {
            let dropped = bot
                .is_told(|what| matches!(what, What::Forget { rule: key, .. } if *key == rule.key));
            let quote = rule.quote.as_ref().map(|quote| {
                let day = rule.at_ms.map(|at_ms| bots::day(at_ms, bots::now_ms()));
                let quote = t_fmt(L10nKey::BotRuleQuote, &[("quote", quote)]);
                let parts: Vec<String> = [Some(quote), day].into_iter().flatten().collect();
                div().text_xs().text_color(muted).child(parts.join(" · "))
            });
            let what = What::Forget {
                rule: rule.key.clone(),
                text: rule.text.clone(),
            };
            let pressed = rule.clone();
            let end = match dropped {
                true => div()
                    .flex_none()
                    .text_xs()
                    .text_color(muted)
                    .child(t(L10nKey::BotWaits))
                    .into_any_element(),
                // The next rule comes to where one was, and a press that began on
                // that one is not to end on this.
                false => small_button(
                    SharedString::from(format!("bot-rule-drop-{:?}", (&rule.key, &rule.text))),
                    t(L10nKey::BotForget),
                    connected,
                    cx,
                )
                .debug_selector(move || format!("bot-rule-drop-{ix}"))
                .when(connected, |button| {
                    button.on_click(cx.listener(move |this, _, window, cx| {
                        let now = cx.background_executor().now();
                        let place = this.bot_page.rules.iter().find(|(it, _)| *it == pressed);
                        if place.is_some_and(|(_, since)| has_settled(*since, now)) {
                            this.tell_bot(what.clone(), window, cx);
                        }
                    }))
                })
                .into_any_element(),
            };
            h_flex()
                .w_full()
                .items_start()
                .justify_between()
                .gap_3()
                .py_1()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .child(rule.text.clone())
                        .children(quote),
                )
                .when(listens, |row| row.child(end))
        };
        let rows: Vec<_> = rules
            .iter()
            .enumerate()
            .map(|(ix, rule)| row(ix, rule, cx))
            .collect();
        let list = v_flex()
            .id("bot-page-rules")
            .debug_selector(|| "bot-page-rules".into())
            .flex_shrink_0()
            .w_full()
            .max_h(rems(18.))
            .overflow_y_scroll()
            .px(px(INSET))
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                v_flex()
                    .w_full()
                    .max_w(rems(TEXT_WIDTH + TIME_WIDTH))
                    .children(rows),
            );
        Some(list.into_any_element())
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
            let paused = bot.is_paused().then(|| t(L10nKey::BotPaused).to_string());
            let next = known.and_then(|known| known.next.clone());
            let parts: Vec<String> = [Some(alive), paused, next].into_iter().flatten().collect();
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
        let count = known.map_or(0, |known| known.rules.len());
        let rules = (count > 0).then(|| {
            crate::ui::agent_session::action_button(
                "bot-page-rules-toggle",
                t_fmt(L10nKey::BotRules, &[("count", &count.to_string())]),
                true,
                cx,
            )
            .debug_selector(|| "bot-page-rules-toggle".into())
            .role(gpui::Role::Button)
            .aria_expanded(self.bot_page.rules_open)
            .on_click(cx.listener(|this, _, _, cx| {
                this.bot_page.rules_open = !this.bot_page.rules_open;
                cx.notify();
            }))
        });
        let pause = known
            .and_then(|known| known.paused)
            .filter(|_| bot.listens())
            .map(|paused| {
                let told = bot.is_told(|what| matches!(what, What::Pause | What::Resume));
                let (label, what) = match paused {
                    _ if told => (L10nKey::BotWaits, None),
                    true => (L10nKey::BotResume, Some(What::Resume)),
                    false => (L10nKey::BotPause, Some(What::Pause)),
                };
                let what = what.filter(|_| connected);
                crate::ui::agent_session::action_button(
                    // A press that began on the one does not end on the other.
                    if paused {
                        "bot-page-resume"
                    } else {
                        "bot-page-pause"
                    },
                    t(label).to_string(),
                    what.is_some(),
                    cx,
                )
                .debug_selector(|| "bot-page-pause".into())
                .role(gpui::Role::Button)
                .when_some(what, |button, what| {
                    button.on_click(cx.listener(move |this, _, window, cx| {
                        this.tell_bot(what.clone(), window, cx);
                    }))
                })
            });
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
            .children(rules)
            .children(pause)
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

/// A button in the text, which is less than one of the page.
fn small_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    enabled: bool,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    let label: SharedString = label.into();
    let hover = cx.theme().secondary;
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label.clone())
        .flex_none()
        .px_2()
        .py(px(3.))
        .rounded(crate::ui::rounding::ROW_RADIUS)
        .border_1()
        .border_color(cx.theme().border)
        .text_xs()
        .when(!enabled, |b| b.text_color(cx.theme().muted_foreground))
        .when(enabled, |b| {
            b.cursor_pointer().hover(move |style| style.bg(hover))
        })
        .child(label)
}

/// What the user said, on the other side of the page.
fn user_row(
    it: BotRef,
    input: &Input,
    way: &Way,
    question: Option<&str>,
    app: &WeakEntity<Tty7App>,
    cx: &App,
) -> AnyElement {
    let muted = cx.theme().muted_foreground;
    let (said, noted) = match &input.what {
        What::Say { text } => (Some(text.as_str()), None),
        What::Answer { option, text, .. } => (option.as_deref().or(text.as_deref()), None),
        What::Pause => (None, Some(t(L10nKey::BotToldPause).to_string())),
        What::Resume => (None, Some(t(L10nKey::BotToldResume).to_string())),
        What::Forget { rule, text } => {
            let rule = if text.is_empty() { rule } else { text };
            let noted = t_fmt(L10nKey::BotToldForget, &[("rule", rule)]);
            (None, Some(noted))
        }
    };
    let state = match way {
        Way::Taken => None,
        Way::Waits => Some(t(L10nKey::BotWaits).to_string()),
        Way::UnderWay => Some(t(L10nKey::BotUnderWay).to_string()),
        Way::Failed(why) => Some(t_fmt(L10nKey::BotNotSent, &[("error", why)])),
    };
    let failed = matches!(way, Way::Failed(_));
    let ink = if failed { cx.theme().danger } else { muted };
    let line: Vec<String> = [noted, Some(bots::clock_time(input.at_ms)), state]
        .into_iter()
        .flatten()
        .collect();
    let id = input.id.clone();
    let unsent = |key: L10nKey, name: &'static str, again: bool| {
        let (app, id) = (app.clone(), id.clone());
        small_button(SharedString::from(format!("{name}-{id}")), t(key), true, cx)
            .debug_selector(move || name.into())
            .on_click(move |_, _, cx| {
                if let Some(board) = bots::board(cx) {
                    board.update(cx, |board, cx| board.unsent(it, &id, again, cx));
                }
                let _ = app.update(cx, |app, cx| app.sync_bot_page(cx));
            })
    };
    let name = SharedString::from(format!("bot-user-{}-{}", it.index(), input.id));
    v_flex()
        .debug_selector(|| "bot-user".into())
        .w_full()
        .max_w(rems(TEXT_WIDTH + TIME_WIDTH))
        .items_end()
        .gap_1()
        .py_2()
        .children(question.map(|question| {
            div()
                .max_w_full()
                .truncate()
                .text_xs()
                .text_color(muted)
                .child(t_fmt(L10nKey::BotAnswering, &[("text", question)]))
        }))
        .children(said.map(|said| {
            div()
                .max_w(rems(TEXT_WIDTH * 0.75))
                .px_3()
                .py(px(6.))
                .rounded(px(10.))
                .bg(cx.theme().secondary)
                .text_sm()
                .child(selectable(name.to_string(), said, cx))
        }))
        .child(
            h_flex()
                .debug_selector(|| "bot-user-state".into())
                .gap_2()
                .items_center()
                .text_xs()
                .text_color(ink)
                .font_features(tabular())
                .child(line.join(" · "))
                .when(failed, |line| {
                    line.child(unsent(L10nKey::BotSendAgain, "bot-send-again", true))
                        .child(unsent(L10nKey::BotDropUnsent, "bot-drop-unsent", false))
                }),
        )
        .into_any_element()
}

/// What a message has to say line by line, and what the bot makes of it.
fn facts_and_advice(message: &Message, cx: &App) -> Vec<AnyElement> {
    let muted = cx.theme().muted_foreground;
    let mut parts = Vec::new();
    if !message.facts.is_empty() {
        let lines = message.facts.iter().map(|fact| {
            h_flex()
                .w_full()
                .items_start()
                .gap_3()
                .child(
                    div()
                        .flex_none()
                        .w(rems(8.))
                        .text_color(muted)
                        .child(fact.label.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_features(tabular())
                        .child(fact.value.clone()),
                )
        });
        parts.push(
            v_flex()
                .debug_selector(|| "bot-facts".into())
                .w_full()
                .my_1()
                .gap_1()
                .px_3()
                .py_2()
                .rounded(crate::ui::rounding::ROW_RADIUS)
                .border_1()
                .border_color(cx.theme().border)
                .children(lines)
                .into_any_element(),
        );
    }
    if let Some(advice) = &message.advice {
        parts.push(
            v_flex()
                .w_full()
                .child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child(t(L10nKey::BotAdvice)),
                )
                .child(advice.clone())
                .into_any_element(),
        );
    }
    parts
}

fn said_row(
    it: BotRef,
    message: &Message,
    (answers, connected): (Answers, bool),
    reason_open: bool,
    now_ms: u64,
    app: &WeakEntity<Tty7App>,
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
        let answered = message.kind == MessageKind::Ask && matches!(answers, Answers::None);
        let ink = if done.is_some() || answered {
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
    let options = match answers {
        Answers::None => None,
        Answers::Read => (!message.options.is_empty()).then(|| {
            let options = message.options.join(" / ");
            div()
                .text_xs()
                .text_color(muted)
                .child(t_fmt(L10nKey::BotSuggests, &[("options", &options)]))
                .into_any_element()
        }),
        Answers::Give => {
            let seq = message.seq;
            let option = |(ix, option): (usize, &String)| {
                let (app, option) = (app.clone(), option.clone());
                // With the `seq`: the bot can put another question here while the
                // button is held down, and the user has not agreed to that one.
                let name = SharedString::from(format!("bot-option-{id}-{seq}-{ix}"));
                small_button(name, option.clone(), connected, cx)
                    .debug_selector(move || format!("bot-option-{ix}"))
                    .when(connected, |button| {
                        button.on_click(move |_, window, cx| {
                            let _ = app.update(cx, |app, cx| {
                                app.answer_bot(id, seq, option.clone(), window, cx);
                            });
                        })
                    })
            };
            let own = {
                let (app, asked) = (app.clone(), Asked::of(message));
                let name = SharedString::from(format!("bot-answer-own-{id}-{seq}"));
                small_button(name, t(L10nKey::BotAnswerOwn), true, cx)
                    .debug_selector(|| "bot-answer-own".into())
                    .text_color(muted)
                    .on_click(move |_, window, cx| {
                        let _ = app.update(cx, |app, cx| {
                            app.bot_page.answering = asked.clone();
                            app.bot_page.answering_late = false;
                            app.focus_bot_page(window, cx);
                            cx.notify();
                        });
                    })
            };
            Some(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .gap_2()
                    .py_1()
                    .children(message.options.iter().enumerate().map(option))
                    .child(own)
                    .into_any_element(),
            )
        }
    };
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
                .w(rems(TIME_WIDTH))
                .text_xs()
                // Next to the label, or else to the text, whose lines are higher.
                .line_height(rems(if labelled { 1.25 } else { 1.4 }))
                .text_color(muted)
                .font_features(tabular())
                .child(bots::clock_time(message.at_ms)),
        )
        .child(
            // A width of its own, to give way in a narrow window. As the rest of the row
            // up to a maximum, its text would be counted in the lines that it takes at
            // the width of the whole row, and run over what comes next.
            v_flex()
                .w(rems(TEXT_WIDTH))
                .min_w_0()
                .gap_1()
                .text_sm()
                .children(label)
                .child(text("text", &message.text))
                .children(facts_and_advice(message, cx))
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
    use tty7_core::core::bots::{BOTS_DIR, Fact, INBOX_DIR, Said, StateChange, Store};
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
            facts: Vec::new(),
            advice: None,
            options: Vec::new(),
            because: None,
            reference: None,
            done_at_ms: None,
            outcome: None,
        };
        let now = 1_800_000_000_000;
        let messages = [said(1, now), said(2, now), said(3, now + day)];
        let rows = rows(&bots::tests::shown(messages.to_vec()));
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
        let said = Said {
            kind: MessageKind::Tell,
            key: Some("a".into()),
            text: "One is in".into(),
            facts: Vec::new(),
            advice: None,
            options: Vec::new(),
            because: Some("A mail came".into()),
            reference: None,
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
        let is_said = |row: &&Row| matches!(row, Row::Said(..));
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

    /// A text has all the lines that it takes at the width it is given, and what
    /// comes after it is below them: where a text is as wide as it gets, and
    /// where the window holds it narrower.
    #[gpui::test]
    fn what_is_said_is_clear_of_what_comes_after_it(cx: &mut TestAppContext) {
        let (mut win, store, it) = window_with_a_bot(cx);
        listens(&mut win, &store, it, card("k", &[]));
        open(&mut win, it);
        let id = "invoice".parse().expect("an id");
        // From one line to several, so that some take a line more at the width
        // that they are given than they would at that of the window.
        for n in (4..48).step_by(4) {
            let words = vec!["invoice"; n].join(" ");
            let said = Said {
                kind: MessageKind::Tell,
                key: Some(format!("said-{n}")),
                text: words.clone(),
                facts: Vec::new(),
                advice: None,
                options: Vec::new(),
                because: Some("A mail came".into()),
                reference: None,
            };
            let (said, _) = store.say(&id, said, bots::now_ms()).expect("filed");
            let app = win.app.clone();
            wait_until(&mut win.vcx, "it is on the page", |cx| {
                let there = |row: &Row| matches!(row, Row::Said(it, _) if it.id == said.id);
                app.read(cx).bot_page.rows.iter().any(there)
            });
            win.vcx.update(|_, cx| {
                let board = bots::board(cx).expect("there");
                let what = What::Say { text: words };
                assert!(board.update(cx, |board, cx| board.tell_bot(it, what, cx)));
                app.update(cx, |app, cx| app.sync_bot_page(cx));
            });
            for width in [1500., 1000., 700.] {
                win.vcx.simulate_resize(gpui::size(px(width), px(1600.)));
                draw(&mut win);
                let mut bounds = |selector: String| {
                    let selector: &'static str = selector.leak();
                    win.vcx.debug_bounds(selector).expect(selector)
                };
                // That of the user is the last on the page, and so the one with the name.
                for (row, last) in [
                    (
                        format!("bot-said-{}", said.id),
                        format!("bot-reason-{}", said.id),
                    ),
                    ("bot-user".into(), "bot-user-state".into()),
                ] {
                    let (row_ends, last_ends) =
                        (bounds(row.clone()).bottom(), bounds(last).bottom());
                    assert!(
                        last_ends <= row_ends,
                        "{n} words at {width}: {row} ends at {row_ends:?}, what is in it at \
                         {last_ends:?}"
                    );
                }
            }
        }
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
                Row::Said(message, _) => message.id,
                _ => unreachable!("one day has one row"),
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

    /// Has the bot ask for what the user says, and say this.
    fn listens(win: &mut Win, store: &Store, it: BotRef, said: Said) {
        let id = "invoice".parse().expect("an id");
        store.listen(&id, bots::now_ms()).expect("noted");
        let (message, _) = store.say(&id, said, bots::now_ms()).expect("filed");
        wait_until(&mut win.vcx, "it is known", |cx| {
            let bot = bots::board(cx).expect("there").read(cx).bot(it).cloned();
            bot.is_some_and(|bot| bot.listens() && bot.messages().contains(&message))
        });
        settle(win);
    }

    /// Until the user has had time to see what is there.
    fn settle(win: &mut Win) {
        draw(win);
        win.vcx.executor().advance_clock(SETTLES_IN);
        draw(win);
    }

    fn card(key: &str, options: &[&str]) -> Said {
        Said {
            kind: MessageKind::Ask,
            key: Some(key.into()),
            text: "Approve?\nAll of it.".into(),
            facts: vec![Fact {
                label: "Bills".into(),
                value: "6".into(),
            }],
            advice: Some("Fine by me".into()),
            options: options.iter().map(|option| option.to_string()).collect(),
            because: None,
            reference: Some("v1".into()),
        }
    }

    /// What has arrived where the bot looks, once that are so many.
    fn arrived(win: &mut Win, store: &Store, count: usize) -> Vec<What> {
        let id = "invoice".parse().expect("an id");
        let waiting = || store.waiting(&id).expect("read").0;
        wait_until(&mut win.vcx, "it arrives", |_| waiting().len() == count);
        draw(win);
        waiting().into_iter().map(|input| input.what).collect()
    }

    #[gpui::test]
    fn a_button_under_a_question_answers_it(cx: &mut TestAppContext) {
        let (mut win, store, it) = window_with_a_bot(cx);
        listens(
            &mut win,
            &store,
            it,
            card("k", &["Approve", "Send it back"]),
        );
        open(&mut win, it);
        let open_now = |win: &Win| {
            win.vcx.read(|cx| {
                let board = bots::board(cx).expect("there").read(cx);
                board.bot(it).expect("there").open()
            })
        };
        assert_eq!(open_now(&win), 2);
        assert!(win.vcx.debug_bounds("bot-facts").is_some());

        click(&mut win, "bot-option-1");
        assert!(win.vcx.debug_bounds("bot-option-1").is_none(), "only once");
        assert!(win.vcx.debug_bounds("bot-user").is_some());
        assert_eq!(open_now(&win), 1, "the user has nothing to do about it");
        let answers = arrived(&mut win, &store, 1);
        let What::Answer {
            key,
            reference,
            option,
            text,
            ..
        } = &answers[0]
        else {
            panic!("{answers:?}");
        };
        assert_eq!((key.as_str(), reference.as_deref()), ("k", Some("v1")));
        assert_eq!((option.as_deref(), text), (Some("Send it back"), &None));

        // Another card in its place wants another answer. What was said is still
        // about the one before.
        let other = Said {
            text: "And now?".into(),
            reference: Some("v2".into()),
            ..card("k", &["Approve", "Send it back"])
        };
        listens(&mut win, &store, it, other);
        assert_eq!(open_now(&win), 2);
        assert!(win.vcx.debug_bounds("bot-option-1").is_some());
        let about = win.app.read_with(&win.vcx, |app, _| {
            app.bot_page.rows.iter().find_map(|row| match row {
                Row::User(_, _, about) => about.clone(),
                _ => None,
            })
        });
        assert_eq!(about.as_deref(), Some("Approve?"));
    }

    /// Presses the button, has `then` happen, and lets go where that button is
    /// still, or another one by now.
    fn hold(win: &mut Win, selector: &'static str, then: impl FnOnce(&mut Win)) {
        let bounds = |win: &mut Win| win.vcx.debug_bounds(selector).expect(selector);
        let at = bounds(win).center();
        let (button, no_keys) = (gpui::MouseButton::Left, Modifiers::none());
        win.vcx.simulate_mouse_down(at, button, no_keys);
        draw(win);
        then(win);
        assert!(bounds(win).contains(&at), "there is no button here now");
        win.vcx.simulate_mouse_up(at, button, no_keys);
        draw(win);
    }

    /// To approve 5 is not to approve 500.
    #[gpui::test]
    fn a_button_is_of_the_question_that_it_was_pressed_under(cx: &mut TestAppContext) {
        let (mut win, store, it) = window_with_a_bot(cx);
        let of = |sum: &str| Said {
            text: format!("Approve {sum}?"),
            ..card("k", &["Approve"])
        };
        listens(&mut win, &store, it, of("5"));
        open(&mut win, it);
        let told = |win: &Win| {
            win.vcx.read(|cx| {
                let bot = bots::board(cx).expect("there").read(cx).bot(it).cloned();
                bot.expect("there").is_told(|_| true)
            })
        };
        hold(&mut win, "bot-option-0", |win| {
            listens(win, &store, it, of("500"));
        });
        assert!(!told(&win));
        hold(&mut win, "bot-option-0", |win| {
            let news = Said {
                kind: MessageKind::Tell,
                text: "One more is in".into(),
                ..card("z", &[])
            };
            listens(win, &store, it, news);
        });
        assert!(told(&win), "it is the same question");
    }

    /// The question with the key `key` as it is on the page, once `is` is so.
    fn question(win: &mut Win, key: &str, is: impl Fn(&Message) -> bool) -> (u64, u64) {
        let app = win.app.clone();
        let mut found = None;
        wait_until(&mut win.vcx, "it is on the page", |cx| {
            let rows = &app.read(cx).bot_page.rows;
            found = rows.iter().find_map(|row| match row {
                Row::Said(m, Answers::Give) if m.key.as_deref() == Some(key) && is(m) => {
                    Some((m.id, m.seq))
                }
                _ => None,
            });
            found.is_some()
        });
        draw(win);
        found.expect("there")
    }

    /// Since when its buttons are where they are.
    fn since(win: &Win, question: (u64, u64)) -> Since {
        win.app
            .read_with(&win.vcx, |app, _| app.bot_page.places[&question].1)
    }

    /// Presses the first button of `question`, wherever that is.
    fn press(win: &mut Win, (id, seq): (u64, u64)) {
        let app = win.app.clone();
        win.vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                let option = app.bot_page.rows.iter().find_map(|row| match row {
                    Row::Said(m, _) if m.id == id => m.options.first().cloned(),
                    _ => None,
                });
                app.answer_bot(id, seq, option.expect("a button"), window, cx);
            })
        });
        draw(win);
    }

    fn waiting(store: &Store) -> usize {
        let id = "invoice".parse().expect("an id");
        store.waiting(&id).expect("read").0.len()
    }

    /// The button of the next question comes to where the one of the last was.
    #[gpui::test]
    fn the_second_of_two_quick_clicks_is_not_for_what_has_come_there(cx: &mut TestAppContext) {
        let (mut win, store, it) = window_with_a_bot(cx);
        let id = "invoice".parse().expect("an id");
        listens(&mut win, &store, it, card("again", &["Draft it again"]));
        open(&mut win, it);
        click(&mut win, "bot-option-0");
        arrived(&mut win, &store, 1);

        store
            .done(&id, "again", None, bots::now_ms())
            .expect("done");
        let next = card("approve", &["Approve"]);
        store.say(&id, next, bots::now_ms()).expect("filed");
        let asked = question(&mut win, "approve", |_| true);
        click(&mut win, "bot-option-0");
        assert!(
            win.vcx.debug_bounds("bot-option-0").is_some(),
            "still asked"
        );
        assert_eq!(waiting(&store), 1);

        let at = since(&win, asked).expect("it is new");
        assert!(!has_settled(Some(at), at + Duration::from_millis(799)));
        assert!(has_settled(Some(at), at + Duration::from_millis(800)));
        win.vcx.executor().advance_clock(Duration::from_millis(800));
        click(&mut win, "bot-option-0");
        let answers = arrived(&mut win, &store, 2);
        assert!(matches!(&answers[1], What::Answer { key, .. } if key == "approve"));
    }

    /// Also a question that was there before can come to where another was.
    #[gpui::test]
    fn a_question_that_was_moved_is_not_answered_at_once(cx: &mut TestAppContext) {
        let (mut win, store, it) = window_with_a_bot(cx);
        let id = "invoice".parse().expect("an id");
        listens(&mut win, &store, it, card("again", &["Draft it again"]));
        listens(&mut win, &store, it, card("approve", &["Approve"]));
        open(&mut win, it);
        settle(&mut win);
        let asked = question(&mut win, "approve", |_| true);
        let before = since(&win, asked);
        assert!(before.is_none_or(|at| has_settled(Some(at), win.vcx.executor().now())));

        // As many rows as before, and none that is new asks anything.
        let told = Said {
            kind: MessageKind::Tell,
            options: Vec::new(),
            ..card("again", &[])
        };
        store.say(&id, told, bots::now_ms()).expect("filed");
        let app = win.app.clone();
        wait_until(&mut win.vcx, "it is no question now", |cx| {
            let asks = |row: &Row| matches!(row, Row::Said(m, Answers::Give) if m.key.as_deref() == Some("again"));
            !app.read(cx).bot_page.rows.iter().any(asks)
        });
        draw(&mut win);
        press(&mut win, asked);
        assert_eq!(waiting(&store), 0);
        settle(&mut win);
        press(&mut win, asked);
        arrived(&mut win, &store, 1);
    }

    /// Only what has moved is held back, and not by the user's own doing.
    #[gpui::test]
    fn a_button_that_stays_where_it_is_works_all_the_while(cx: &mut TestAppContext) {
        let (mut win, store, it) = window_with_a_bot(cx);
        let id = "invoice".parse().expect("an id");
        listens(&mut win, &store, it, card("approve", &["Approve"]));
        open(&mut win, it);
        let far = |percent: u32| Said {
            text: format!("{percent} % done. Stop?"),
            ..card("far", &["Stop"])
        };
        store.say(&id, far(1), bots::now_ms()).expect("filed");
        question(&mut win, "far", |_| true);
        settle(&mut win);
        let asked = question(&mut win, "approve", |_| true);
        let at = since(&win, asked);
        for percent in 2..6 {
            store.say(&id, far(percent), bots::now_ms()).expect("filed");
            let text = far(percent).text;
            let new = question(&mut win, "far", |m| m.text == text);
            assert!(since(&win, new).is_some(), "that one asks something else");
            assert_eq!(since(&win, asked), at);
        }

        win.vcx.simulate_resize(gpui::size(px(1000.), px(420.)));
        settle(&mut win);
        let (at, place) = (since(&win, asked), |win: &Win| {
            win.app
                .read_with(&win.vcx, |app, _| app.bot_page.places[&asked].0)
        });
        let before = place(&win);
        let list = win.vcx.debug_bounds("bot-page").expect("the page");
        win.vcx.simulate_event(gpui::ScrollWheelEvent {
            position: list.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(60.))),
            ..Default::default()
        });
        draw(&mut win);
        assert_ne!(place(&win), before, "it has scrolled");
        assert_eq!(since(&win, asked), at);
        press(&mut win, asked);
        arrived(&mut win, &store, 1);
    }

    /// The next rule comes to where the one that was dropped was.
    #[gpui::test]
    fn two_quick_clicks_drop_one_rule(cx: &mut TestAppContext) {
        let (mut win, store, it) = window_with_a_bot(cx);
        listens(&mut win, &store, it, card("k", &[]));
        open(&mut win, it);
        let id = "invoice".parse().expect("an id");
        let app = win.app.clone();
        let goes_by = |win: &mut Win, keys: &[&str]| {
            let rule = |key: &&str| Rule {
                key: key.to_string(),
                text: format!("Leave {key} alone"),
                quote: None,
                at_ms: None,
            };
            let rules: Vec<Rule> = keys.iter().map(rule).collect();
            let change = StateChange {
                rules: Some(rules.clone()),
                ..Default::default()
            };
            store.state(&id, change, bots::now_ms()).expect("noted");
            wait_until(&mut win.vcx, "it is known", |cx| {
                let known = app.read(cx).bot_page.rules.iter().map(|(rule, _)| rule);
                known.eq(&rules)
            });
            draw(win);
        };
        goes_by(&mut win, &["w", "x", "y"]);
        click(&mut win, "bot-page-rules-toggle");
        settle(&mut win);
        click(&mut win, "bot-rule-drop-1");
        arrived(&mut win, &store, 1);
        goes_by(&mut win, &["w", "y"]);
        click(&mut win, "bot-rule-drop-1");
        assert_eq!(waiting(&store), 1);
        click(&mut win, "bot-rule-drop-0");
        let told = arrived(&mut win, &store, 2);
        assert!(
            matches!(&told[1], What::Forget { rule, .. } if rule == "w"),
            "that one has not moved: {told:?}"
        );
        settle(&mut win);
        click(&mut win, "bot-rule-drop-1");
        let told = arrived(&mut win, &store, 3);
        assert!(matches!(&told[2], What::Forget { rule, .. } if rule == "y"));
    }

    /// Nor does what was written for a question go out as something else.
    #[gpui::test]
    fn an_answer_that_comes_too_late_is_not_sent(cx: &mut TestAppContext) {
        let (mut win, store, it) = window_with_a_bot(cx);
        listens(&mut win, &store, it, card("k", &["Approve"]));
        open(&mut win, it);
        click(&mut win, "bot-answer-own");
        win.vcx.simulate_input("fine");
        let other = Said {
            text: "Approve 500?".into(),
            ..card("k", &["Approve"])
        };
        listens(&mut win, &store, it, other);
        win.vcx.simulate_keystrokes("enter");
        click(&mut win, "bot-page-send");
        let page = |win: &Win| {
            win.app.read_with(&win.vcx, |app, cx| {
                let page = &app.bot_page;
                let sent = page.rows.iter().any(|row| matches!(row, Row::User(..)));
                (page.input.read(cx).value().trim().to_string(), sent)
            })
        };
        assert_eq!(page(&win), ("fine".into(), false));

        click(&mut win, "bot-answer-own");
        win.vcx.simulate_keystrokes("enter");
        draw(&mut win);
        assert!(matches!(&arrived(&mut win, &store, 1)[0],
            What::Answer { asked, .. } if asked == "Approve 500?"));
        assert_eq!(page(&win), (String::new(), true));
    }

    #[gpui::test]
    fn what_the_user_writes_goes_to_the_bot_or_answers_its_question(cx: &mut TestAppContext) {
        let (mut win, store, it) = window_with_a_bot(cx);
        open(&mut win, it);
        assert!(win.vcx.debug_bounds("bot-page-composer").is_none());
        assert!(win.vcx.debug_bounds("bot-page-deaf").is_some());

        listens(&mut win, &store, it, card("k", &[]));
        let app = win.app.clone();
        win.vcx
            .update(|window, cx| app.update(cx, |app, cx| app.focus_active(window, cx)));
        draw(&mut win);
        win.vcx.simulate_input("Leave X alone");
        win.vcx.simulate_keystrokes("shift-enter");
        win.vcx.simulate_input("please");
        win.vcx.simulate_keystrokes("enter");
        draw(&mut win);
        let said = What::Say {
            text: "Leave X alone\nplease".into(),
        };
        assert_eq!(arrived(&mut win, &store, 1), [said]);
        let written =
            |win: &Win| app.read_with(&win.vcx, |app, cx| app.bot_page.input.read(cx).value());
        assert_eq!(written(&win), "");
        win.vcx.simulate_keystrokes("enter");
        draw(&mut win);

        let own: &'static str = "bot-answer-own";
        click(&mut win, own);
        assert!(win.vcx.debug_bounds("bot-page-answering").is_some());
        win.vcx.simulate_input("Only half");
        click(&mut win, "bot-page-send");
        let answers = arrived(&mut win, &store, 2);
        assert!(
            matches!(&answers[1], What::Answer { key, option: None, text: Some(text), .. }
                if key == "k" && text == "Only half"),
            "{answers:?}"
        );
        assert!(win.vcx.debug_bounds("bot-page-answering").is_none());
        assert_eq!(selection(&win), MainSelection::Bot(it));
        win.vcx.simulate_keystrokes("escape");
        draw(&mut win);
        assert_eq!(selection(&win), MainSelection::Tab);
    }

    #[gpui::test]
    fn what_was_written_to_one_bot_is_not_sent_to_another(cx: &mut TestAppContext) {
        let (mut win, store, it) = window_with_a_bot(cx);
        listens(&mut win, &store, it, card("k", &[]));
        say(&store, "mail", MessageKind::Tell, "a", "Hello");
        store
            .listen(&"mail".parse().expect("an id"), bots::now_ms())
            .expect("noted");
        let mut mail = None;
        wait_until(&mut win.vcx, "both are known", |cx| {
            let board = bots::board(cx).expect("there");
            let bots = board.read(cx).bots(HostId::LOCAL).to_vec();
            mail = bots
                .iter()
                .find(|b| b.name() == "mail" && b.listens())
                .map(|b| b.it);
            mail.is_some()
        });
        let mail = mail.expect("there");
        let app = win.app.clone();
        let written = |win: &Win| {
            app.read_with(&win.vcx, |app, cx| {
                let page = &app.bot_page;
                (
                    page.input.read(cx).value().to_string(),
                    page.answering.is_some(),
                )
            })
        };
        open(&mut win, it);
        click(&mut win, "bot-answer-own");
        win.vcx.simulate_input("half a");
        open(&mut win, mail);
        assert_eq!(written(&win), (String::new(), false));
        win.vcx.simulate_input("hi");
        open(&mut win, it);
        assert_eq!(written(&win), ("half a".into(), true));
        win.vcx.simulate_keystrokes("escape");
        draw(&mut win);
        open(&mut win, it);
        assert_eq!(written(&win).0, "half a", "also from the tab and back");
        open(&mut win, mail);
        assert_eq!(written(&win), ("hi".into(), false));
    }

    #[gpui::test]
    fn a_bot_is_paused_and_a_rule_dropped_once_it_has_heard(cx: &mut TestAppContext) {
        let (mut win, store, it) = window_with_a_bot(cx);
        listens(&mut win, &store, it, card("k", &[]));
        open(&mut win, it);
        for selector in ["bot-page-pause", "bot-page-rules-toggle"] {
            assert!(win.vcx.debug_bounds(selector).is_none(), "{selector}");
        }
        let id = "invoice".parse().expect("an id");
        let state = |win: &mut Win, paused: bool, rules: Vec<Rule>| {
            let change = StateChange {
                paused: Some(paused),
                rules: Some(rules.clone()),
                ..Default::default()
            };
            store.state(&id, change, bots::now_ms()).expect("noted");
            wait_until(&mut win.vcx, "it is known", |cx| {
                let board = bots::board(cx).expect("there").read(cx);
                let bot = board.bot(it).expect("there").bot.clone().expect("read");
                bot.paused == Some(paused) && bot.rules == rules
            });
            settle(win);
        };
        let rule = |key: &str| Rule {
            key: key.into(),
            text: "Leave X alone".into(),
            quote: Some("no more X".into()),
            at_ms: Some(bots::now_ms()),
        };
        let (x, y) = (rule("x"), rule("y"));
        state(&mut win, false, vec![y, x.clone()]);
        click(&mut win, "bot-page-rules-toggle");
        hold(&mut win, "bot-rule-drop-0", |win| {
            state(win, false, vec![x.clone()]);
        });
        hold(&mut win, "bot-page-pause", |win| {
            state(win, true, vec![x.clone()]);
        });
        state(&mut win, false, vec![x]);
        let waiting = store.waiting(&id).expect("read").0;
        assert_eq!(waiting, [], "what was pressed is not there now");
        click(&mut win, "bot-rule-drop-0");
        assert!(win.vcx.debug_bounds("bot-rule-drop-0").is_none());
        click(&mut win, "bot-page-pause");
        click(&mut win, "bot-page-pause");
        let told = arrived(&mut win, &store, 2);
        assert!(matches!(&told[0], What::Forget { rule, .. } if rule == "x"));
        assert_eq!(told[1], What::Pause, "and that once");

        let ids: Vec<String> = store
            .waiting(&id)
            .expect("read")
            .0
            .into_iter()
            .map(|i| i.id)
            .collect();
        store.take(&id, &ids, bots::now_ms()).expect("taken");
        state(&mut win, true, Vec::new());
        assert!(win.vcx.debug_bounds("bot-page-rules").is_none());
        click(&mut win, "bot-page-pause");
        assert_eq!(arrived(&mut win, &store, 1), [What::Resume]);
    }

    /// The disk over there may be full, or the bot just removed.
    #[gpui::test]
    fn what_could_not_be_sent_is_there_to_try_again(cx: &mut TestAppContext) {
        let (mut win, store, it) = window_with_a_bot(cx);
        listens(&mut win, &store, it, card("k", &["Yes"]));
        open(&mut win, it);
        let id = "invoice".parse().expect("an id");
        let inbox = store.dir_of(&id).join(INBOX_DIR);
        std::fs::remove_dir(&inbox).expect("removed");
        click(&mut win, "bot-option-0");
        let app = win.app.clone();
        let failed = |app: &Tty7App| {
            let rows = app.bot_page.rows.iter();
            rows.filter(|row| matches!(row, Row::User(_, Way::Failed(_), _)))
                .count()
        };
        wait_until(&mut win.vcx, "it fails", |cx| failed(app.read(cx)) == 1);
        draw(&mut win);
        let option = win.vcx.debug_bounds("bot-option-0");
        assert!(option.is_some(), "the question is still not answered");

        std::fs::create_dir(&inbox).expect("made");
        click(&mut win, "bot-send-again");
        assert_eq!(arrived(&mut win, &store, 1).len(), 1);
        wait_until(&mut win.vcx, "it is there", |cx| failed(app.read(cx)) == 0);

        listens(&mut win, &store, it, card("k2", &["No"]));
        std::fs::remove_dir_all(&inbox).expect("removed");
        click(&mut win, "bot-option-0");
        wait_until(&mut win.vcx, "it fails", |cx| failed(app.read(cx)) == 1);
        draw(&mut win);
        click(&mut win, "bot-drop-unsent");
        assert_eq!(app.read_with(&win.vcx, |app, _| failed(app)), 0);
    }
}
