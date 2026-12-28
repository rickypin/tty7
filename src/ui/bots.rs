//! What the standing bots of each connected machine have to say.
//!
//! A bot files it with `tty7 bot`, on the machine it runs on, and
//! [`tty7_core::core::bots`] says how. This reads it there, over the same
//! connection as the files of that machine, and keeps the last account of it. So
//! no server has to know about bots, and a machine that is out of reach still
//! shows what was known.
//!
//! One [`BotBoard`] serves all windows. A window shows the bots of the machine
//! its workspace is on, see [`Tty7App::bots_here`].
//!
//! [`Tty7App::bots_here`]: crate::ui::app::Tty7App::bots_here

use std::cmp::Reverse;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use gpui::{App, AppContext as _, AsyncApp, Context, Entity, Global, Task, WeakEntity};
use serde::de::DeserializeOwned;
use tty7_core::core::bots::{
    BOT_FILE, BOTS_DIR, Bot, BotId, Entry, FILE_VERSION, INBOX_DIR, Input, MAX_FILE_BYTES,
    MAX_INPUT_BYTES, MAX_WAITING, MESSAGES_FILE, Message, MessageKind, Messages, READ_FILE, Read,
    What, conversation, parse,
};
use tty7_core::host::{Host, HostId, MTime, SharedHost, WatchSub};

use crate::core::config::Config;
use crate::ui::host_ops::{HostOps, off_thread};
use crate::ui::host_registry::HostRegistry;
use crate::ui::i18n::{L10nKey, t, t_fmt, t_plural};

/// How long nothing has to be heard from a machine before its bots are read
/// again. Changes are told of at once. This is for the ones that are not, and
/// for noticing that a bot has gone quiet, of which there is nothing to tell.
const POLL: Duration = Duration::from_secs(60);

/// How long to let a bot finish before reading what it wrote: a call of
/// `tty7 bot` writes two files.
const SETTLE: Duration = Duration::from_millis(150);

/// How long a bot is to be overdue before the user is told. A laptop that wakes
/// up finds all of its bots overdue, until they had a moment to wake up as well.
const LOST_FOR: Duration = Duration::from_secs(45);

/// How many bots of one machine are read. Whatever has made more of them is
/// broken, and would keep a slow link busy.
const MAX_BOTS: usize = 64;

/// A bot of a machine, for as long as this process runs. It can be copied, so it
/// goes where a selection or a click does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct BotRef(u32);

impl BotRef {
    pub(crate) fn index(self) -> u32 {
        self.0
    }

    /// One that was not given out by this process is of no bot.
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "windows", test)),
        allow(dead_code)
    )]
    pub(crate) fn from_index(index: u32) -> BotRef {
        BotRef(index)
    }
}

/// A bot as it was last read.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ShownBot {
    pub(crate) it: BotRef,
    pub(crate) id: BotId,
    /// `None` until its `bot.json` could be read once.
    pub(crate) bot: Option<Bot>,
    /// `None` until they could be read once.
    messages: Option<Arc<Messages>>,
    stamp: Option<Stamp>,
    /// What the user has said and the bot has not taken, on this computer or
    /// another.
    waiting: Arc<Vec<Input>>,
    /// What was said on this computer and is not known to have arrived.
    outgoing: Vec<Outgoing>,
    /// How far the user has read: the highest `seq` of it.
    pub(crate) read: u64,
    /// Whether [`Self::read`] is on disk over there, too.
    read_kept: bool,
    /// Why it could not be read the last time. The rest is from before that.
    pub(crate) unreadable: Option<String>,
    /// It should have been heard of again by the time it was read.
    pub(crate) lost: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct Outgoing {
    input: Input,
    state: Sending,
}

#[derive(Clone, Debug, PartialEq)]
enum Sending {
    UnderWay,
    /// It is in the inbox since then. Reading that again tells the rest.
    There(Instant),
    /// Why not. The user can have it tried again.
    Failed(String),
}

/// How far something that the user has said has come.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Way {
    UnderWay,
    Failed(String),
    /// The bot is to take it yet.
    Waits,
    Taken,
}

/// What is known of a bot from the last time.
#[derive(Clone)]
struct Known {
    stamp: Stamp,
    messages: Arc<Messages>,
    waiting: Arc<Vec<Input>>,
}

/// What tells that a file is still the one that was read.
type Stamp = (u64, Option<MTime>);

impl ShownBot {
    pub(crate) fn name(&self) -> &str {
        match &self.bot {
            Some(bot) => bot.name_or(&self.id),
            None => self.id.as_str(),
        }
    }

    pub(crate) fn messages(&self) -> &[Message] {
        self.messages.as_deref().map_or(&[], |file| &file.messages)
    }

    fn taken(&self) -> &[Input] {
        self.messages.as_deref().map_or(&[], |file| &file.taken)
    }

    /// All that the user has said to it, and how far that has come.
    fn inputs(&self) -> impl Iterator<Item = (&Input, Way)> {
        let taken = self.taken().iter().map(|input| (input, Way::Taken));
        let waiting = self.waiting.iter().map(|input| (input, Way::Waits));
        let outgoing = self.outgoing.iter().map(|out| {
            let way = match &out.state {
                Sending::UnderWay => Way::UnderWay,
                Sending::There(_) => Way::Waits,
                Sending::Failed(why) => Way::Failed(why.clone()),
            };
            (&out.input, way)
        });
        taken.chain(waiting).chain(outgoing)
    }

    /// Both sides of what was said, in its order.
    pub(crate) fn conversation(&self) -> Vec<(Entry<'_>, Option<Way>)> {
        let ways: HashMap<&str, Way> = self
            .inputs()
            .map(|(input, way)| (input.id.as_str(), way))
            .collect();
        let inputs = self.inputs().map(|(input, _)| input);
        conversation(self.messages(), inputs)
            .into_iter()
            .map(|entry| {
                let way = match entry {
                    Entry::Bot(_) => None,
                    Entry::User(input) => ways.get(input.id.as_str()).cloned(),
                };
                (entry, way)
            })
            .collect()
    }

    /// Whether the user has answered this question, as it stands. The bot may
    /// not have taken the answer yet.
    pub(crate) fn is_answered(&self, message: &Message) -> bool {
        self.inputs()
            .any(|(input, way)| !matches!(way, Way::Failed(_)) && input.answers(message))
    }

    /// Whether the user can say anything to it at all.
    pub(crate) fn listens(&self) -> bool {
        self.bot.as_ref().is_some_and(|bot| bot.listens)
    }

    /// What the user has told it and it has not taken, of what `wanted` picks.
    pub(crate) fn is_told(&self, wanted: impl Fn(&What) -> bool) -> bool {
        self.inputs()
            .any(|(input, way)| matches!(way, Way::UnderWay | Way::Waits) && wanted(&input.what))
    }

    fn last_seq(&self) -> u64 {
        self.messages().last().map_or(0, |m| m.seq)
    }

    /// Whether this one waits for the user.
    fn wants(&self, message: &Message) -> bool {
        message.is_open() && !self.is_answered(message)
    }

    /// How many messages wait for the user.
    pub(crate) fn open(&self) -> usize {
        self.messages().iter().filter(|m| self.wants(m)).count()
    }

    fn newest(&self, wanted: impl Fn(&Message) -> bool) -> Option<&Message> {
        self.messages().iter().rev().find(|m| wanted(m))
    }

    /// The line under its name in the sidebar: the one thing that matters most
    /// about it now.
    pub(crate) fn line(&self, now_ms: u64) -> BotLine {
        let of = |text: String, tone: BotTone| BotLine {
            text,
            tone,
            open: self.open(),
            unread: false,
        };
        let open = |kind: MessageKind| self.newest(|m| m.kind == kind && self.wants(m));
        if self.unreadable.is_some() {
            return of(t(L10nKey::BotUnreadable).to_string(), BotTone::Broken);
        }
        if self.lost {
            return of(self.lost_text(now_ms), BotTone::Broken);
        }
        if let Some(problem) = open(MessageKind::Problem) {
            return of(first_line(&problem.text), BotTone::Broken);
        }
        if let Some(ask) = open(MessageKind::Ask) {
            let text = t_fmt(L10nKey::BotAsks, &[("text", &first_line(&ask.text))]);
            return of(text, BotTone::Waits);
        }
        let next = self.bot.as_ref().and_then(|bot| bot.next.as_deref());
        if self.is_paused() {
            let paused = t(L10nKey::BotPaused).to_string();
            let parts: Vec<&str> = [Some(paused.as_str()), next]
                .into_iter()
                .flatten()
                .collect();
            return of(parts.join(" · "), BotTone::Quiet);
        }
        if let Some(news) = self.newest(|m| m.seq > self.read && m.done_at_ms.is_none()) {
            return BotLine {
                unread: true,
                ..of(first_line(&news.text), BotTone::Quiet)
            };
        }
        let Some(bot) = &self.bot else {
            return of(String::new(), BotTone::Quiet);
        };
        let text = match next {
            Some(next) => next.to_string(),
            None => heard(L10nKey::BotHeard, bot.seen_at_ms, now_ms),
        };
        of(text, BotTone::Quiet)
    }

    pub(crate) fn is_paused(&self) -> bool {
        self.bot.as_ref().and_then(|bot| bot.paused) == Some(true)
    }

    pub(crate) fn lost_text(&self, now_ms: u64) -> String {
        let seen = self.bot.as_ref().map_or(0, |bot| bot.seen_at_ms);
        heard(L10nKey::BotLost, seen, now_ms)
    }

    /// Whether the search of the sidebar finds it by `query`, which is in lower
    /// case.
    pub(crate) fn matches(&self, query: &str, line: &str) -> bool {
        [self.name(), self.id.as_str(), line]
            .iter()
            .any(|text| text.to_lowercase().contains(query))
    }
}

/// See [`ShownBot::line`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BotLine {
    pub(crate) text: String,
    pub(crate) tone: BotTone,
    /// How many messages wait for the user.
    pub(crate) open: usize,
    /// The text is of a message that the user has not seen, and that wants
    /// nothing of them.
    pub(crate) unread: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BotTone {
    Quiet,
    /// The user has something to answer.
    Waits,
    Broken,
}

pub(crate) fn heard(key: L10nKey, at_ms: u64, now_ms: u64) -> String {
    t_fmt(key, &[("time", &moment(at_ms, now_ms))])
}

pub(crate) fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .to_string()
}

fn local(at_ms: u64) -> Option<chrono::DateTime<chrono::Local>> {
    use chrono::TimeZone as _;
    let at_ms = i64::try_from(at_ms).ok()?;
    chrono::Local.timestamp_millis_opt(at_ms).single()
}

/// `09:00`, by the clock of the machine the window is on.
pub(crate) fn clock_time(at_ms: u64) -> String {
    local(at_ms)
        .map(|at| at.format("%H:%M").to_string())
        .unwrap_or_default()
}

/// The day of `at_ms`, with its year if that is not this one.
pub(crate) fn day(at_ms: u64, now_ms: u64) -> String {
    use chrono::Datelike as _;
    let (Some(at), Some(now)) = (local(at_ms), local(now_ms)) else {
        return String::new();
    };
    let key = match at.year() == now.year() {
        true => L10nKey::BotDay,
        false => L10nKey::BotDayOfYear,
    };
    t_fmt(
        key,
        &[
            ("month_name", &at.format("%b").to_string()),
            ("month", &at.month().to_string()),
            ("day", &at.day().to_string()),
            ("year", &at.year().to_string()),
        ],
    )
}

pub(crate) fn same_day(a_ms: u64, b_ms: u64) -> bool {
    local(a_ms).map(|at| at.date_naive()) == local(b_ms).map(|at| at.date_naive())
}

/// A time of today as that, and any other with its day.
fn moment(at_ms: u64, now_ms: u64) -> String {
    match same_day(at_ms, now_ms) {
        true => clock_time(at_ms),
        false => format!("{} {}", day(at_ms, now_ms), clock_time(at_ms)),
    }
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// The files of one bot, as they are on its machine.
struct OnDisk {
    id: BotId,
    files: Result<Files, String>,
}

struct Files {
    bot: Bot,
    messages: Arc<Messages>,
    stamp: Option<Stamp>,
    waiting: Arc<Vec<Input>>,
    /// Whether that is all that there is. If not, one that is missing may be there.
    all_waiting: bool,
    read: Read,
}

/// Reads all bots in `dir`. `known` has the messages from the last time, which
/// are not fetched again while their file is the same.
///
/// `Err` says nothing about the bots, only that the machine did not answer.
fn read_all(host: &dyn Host, dir: &Path, known: &HashMap<BotId, Known>) -> io::Result<Vec<OnDisk>> {
    let entries = match host.read_dir(dir, None) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut ids: Vec<BotId> = entries
        .iter()
        .filter(|entry| entry.is_dir)
        .filter_map(|entry| entry.name.parse().ok())
        .collect();
    ids.sort();
    ids.truncate(MAX_BOTS);
    let mut bots = Vec::with_capacity(ids.len());
    for id in ids {
        let files = match read_one(host, &host.join(dir, id.as_str()), known.get(&id)) {
            // A directory that is no bot, or not yet.
            Ok(None) => continue,
            Ok(Some(files)) => Ok(files),
            Err(e) if no_answer(e.kind()) => return Err(e),
            Err(e) => Err(e.to_string()),
        };
        bots.push(OnDisk { id, files });
    }
    Ok(bots)
}

fn read_one(host: &dyn Host, dir: &Path, known: Option<&Known>) -> io::Result<Option<Files>> {
    let Some(bot) = read_file::<Bot>(host, dir, BOT_FILE)? else {
        return Ok(None);
    };
    // Before the messages: a bot that takes one notes it there, and only then
    // removes it here. The other way round it could be in neither.
    let (mut waiting, all_waiting) = match bot.listens {
        true => read_inbox(host, &host.join(dir, INBOX_DIR), known)?,
        false => (Vec::new(), true),
    };
    let stamp = match host.stat(&host.join(dir, MESSAGES_FILE)) {
        Ok(meta) => Some((meta.len, meta.mtime)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let same = known.filter(|known| known.stamp.1.is_some() && stamp == Some(known.stamp));
    let messages = match same {
        Some(known) => known.messages.clone(),
        None => {
            let file: Option<Messages> = read_file(host, dir, MESSAGES_FILE)?;
            Arc::new(file.unwrap_or_default())
        }
    };
    waiting.retain(|input| !messages.taken.iter().any(|taken| taken.id == input.id));
    // Only this app writes it, and what it says is worth no more than a dot.
    let read = match read_file(host, dir, READ_FILE) {
        Ok(read) => read.unwrap_or_default(),
        Err(e) if no_answer(e.kind()) => return Err(e),
        Err(_) => Read::default(),
    };
    Ok(Some(Files {
        bot,
        messages,
        stamp,
        waiting: Arc::new(waiting),
        all_waiting,
        read,
    }))
}

/// What waits in the inbox `dir`, and whether that is all of it. The files there
/// are never changed, so each is fetched once.
fn read_inbox(
    host: &dyn Host,
    dir: &Path,
    known: Option<&Known>,
) -> io::Result<(Vec<Input>, bool)> {
    let entries = match host.read_dir(dir, None) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), true)),
        Err(e) => return Err(e),
    };
    let mut waiting = Vec::new();
    let mut left_out = 0;
    let ids = entries.iter().filter_map(|e| Input::id_of_file(&e.name));
    let mut ids: Vec<&str> = ids.collect();
    let before = |id: &str| known.and_then(|known| known.waiting.iter().find(|i| i.id == id));
    // Those that are known, so that they stay so, and then the latest: the ids of
    // an app begin with their time.
    ids.sort_unstable_by_key(|id| (before(id).is_none(), Reverse(*id)));
    for id in ids {
        if waiting.len().max(left_out) >= 2 * MAX_WAITING {
            return Ok((waiting, false));
        }
        if let Some(input) = before(id) {
            waiting.push(input.clone());
            continue;
        }
        let path = host.join(dir, &format!("{id}.json"));
        let read = host.read_file(&path, MAX_INPUT_BYTES);
        match read.and_then(|bytes| Input::from_file(id, &bytes)) {
            Ok(input) => waiting.push(input),
            Err(e) if no_answer(e.kind()) => return Err(e),
            // The bot has just taken it, or a newer app has written it.
            Err(e) => {
                left_out += 1;
                log::debug!("bots: {} is left out: {e}", path.display());
            }
        }
    }
    Ok((waiting, true))
}

fn read_file<T: DeserializeOwned>(
    host: &dyn Host,
    dir: &Path,
    file: &str,
) -> io::Result<Option<T>> {
    match host.read_file(&host.join(dir, file), MAX_FILE_BYTES) {
        Ok(bytes) => parse(&bytes)
            .map(Some)
            .map_err(|e| io::Error::new(e.kind(), format!("{file}: {e}"))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io::Error::new(e.kind(), format!("{file}: {e}"))),
    }
}

/// Whether an error of this kind is the machine's, or the way there, and tells
/// nothing about a file.
fn no_answer(kind: io::ErrorKind) -> bool {
    use io::ErrorKind::*;
    matches!(
        kind,
        TimedOut
            | ConnectionReset
            | ConnectionAborted
            | ConnectionRefused
            | NotConnected
            | BrokenPipe
            | UnexpectedEof
    )
}

/// Something that the user is to be told of, wherever they are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Alert {
    pub(crate) bot: BotRef,
    pub(crate) title: String,
    pub(crate) body: String,
}

struct Machine {
    /// The connection its bots are read over.
    link: Weak<dyn Host>,
    connected: bool,
    /// Where the bots are, as told over this very connection. `None` until
    /// then, and nothing is written there before.
    dir: Option<PathBuf>,
    /// Where [`Self::bots`] were read, over this connection or one before it.
    read_in: Option<PathBuf>,
    bots: Vec<ShownBot>,
    lost: HashMap<BotId, Lost>,
    /// Whether they were read before. What there was by then is nothing new.
    was_read: bool,
    /// Whether what the user has read is just being written down. One round at a
    /// time, or an earlier one could end after a later one and undo it.
    keeping: bool,
    /// The bots of which it could not be, and when it is tried again. Before
    /// that it is not, even if they are read: the attempt itself changed
    /// something in their directory.
    not_kept: HashMap<BotId, Instant>,
    _follow: Task<()>,
}

impl Machine {
    fn new(link: Weak<dyn Host>) -> Self {
        Machine {
            link,
            connected: true,
            dir: None,
            read_in: None,
            bots: Vec::new(),
            lost: HashMap::new(),
            was_read: false,
            keeping: false,
            not_kept: HashMap::new(),
            _follow: Task::ready(()),
        }
    }

    /// The machine says that its bots are in `dir`. What is known of the ones in
    /// another directory is of other bots, even if they are called the same.
    fn found(&mut self, dir: PathBuf) {
        if self.read_in.as_ref().is_some_and(|was| *was != dir) {
            self.bots.clear();
            self.lost.clear();
            self.not_kept.clear();
            self.was_read = false;
        }
        self.read_in = Some(dir.clone());
        self.dir = Some(dir);
    }
}

/// A bot that is overdue.
struct Lost {
    since: Instant,
    /// When it was last heard of. If that changes, it was back in between.
    seen_at_ms: u64,
    /// Whether the user was told.
    told: bool,
}

/// What makes a bot this one and no other.
#[derive(Clone, PartialEq)]
struct Place {
    host: HostId,
    /// Where the bots of `host` are. It can have others, with the same names, in
    /// another directory.
    dir: PathBuf,
    id: BotId,
}

#[derive(Default)]
pub(crate) struct BotBoard {
    machines: HashMap<HostId, Machine>,
    /// Each bot there was, by its [`BotRef`].
    refs: Vec<Place>,
}

struct Shared(Entity<BotBoard>);

impl Global for Shared {}

/// Has the bots of every machine followed that is connected now or later.
pub(crate) fn init(cx: &mut App) {
    // There is one from here on, so that the first connection counts as a change.
    cx.default_global::<HostRegistry>();
    let board = cx.new(|cx| {
        cx.observe_global::<HostRegistry>(BotBoard::follow_connected)
            .detach();
        BotBoard::default()
    });
    board.update(cx, BotBoard::follow_connected);
    cx.set_global(Shared(board));
}

/// The one of this process. `None` before [`init`], as in most tests.
pub(crate) fn board(cx: &App) -> Option<Entity<BotBoard>> {
    cx.try_global::<Shared>().map(|shared| shared.0.clone())
}

impl BotBoard {
    pub(crate) fn bots(&self, host: HostId) -> &[ShownBot] {
        self.machines.get(&host).map_or(&[], |m| &m.bots)
    }

    /// `None` once it is gone.
    pub(crate) fn bot(&self, it: BotRef) -> Option<&ShownBot> {
        self.bots(self.host_of(it)?).iter().find(|bot| bot.it == it)
    }

    pub(crate) fn host_of(&self, it: BotRef) -> Option<HostId> {
        self.refs.get(it.0 as usize).map(|place| place.host)
    }

    /// Whether what is known of this machine's bots is kept up to date.
    pub(crate) fn is_connected(&self, host: HostId) -> bool {
        let machine = self.machines.get(&host);
        machine.is_some_and(|m| m.connected && m.dir.is_some())
    }

    fn follow_connected(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        let now = HostRegistry::connected(cx);
        for (id, machine) in &mut self.machines {
            if machine.connected && !now.iter().any(|host| host.id() == *id) {
                machine.connected = false;
                machine.dir = None;
                machine._follow = Task::ready(());
                changed = true;
            }
        }
        for host in now {
            let link = Arc::downgrade(&host);
            let followed = self
                .machines
                .get(&host.id())
                .is_some_and(|m| m.connected && m.link.ptr_eq(&link));
            if followed {
                continue;
            }
            changed = true;
            let _follow = cx.spawn({
                let host = host.clone();
                async move |this, cx| follow(this, host, cx).await
            });
            let machine = self.machines.entry(host.id());
            let machine = machine.or_insert_with(|| Machine::new(link.clone()));
            machine.link = link;
            machine.connected = true;
            machine.dir = None;
            machine._follow = _follow;
        }
        if changed {
            cx.notify();
        }
    }

    fn intern(refs: &mut Vec<Place>, place: Place) -> BotRef {
        let known = refs.iter().position(|other| *other == place);
        let at = known.unwrap_or_else(|| {
            refs.push(place);
            refs.len() - 1
        });
        BotRef(at as u32)
    }

    /// Takes over what was read, and returns what of it the user is to be told.
    fn take(
        &mut self,
        host: HostId,
        disk: Vec<OnDisk>,
        // When it began to be read.
        since: Instant,
        now_ms: u64,
        now: Instant,
        cx: &mut Context<Self>,
    ) -> Vec<Alert> {
        let Some(machine) = self.machines.get_mut(&host) else {
            return Vec::new();
        };
        let mut alerts = Vec::new();
        let mut bots = Vec::with_capacity(disk.len());
        for OnDisk { id, files } in disk {
            let before = machine.bots.iter().find(|bot| bot.id == id);
            let place = Place {
                host,
                dir: machine.read_in.clone().unwrap_or_default(),
                id: id.clone(),
            };
            let it = Self::intern(&mut self.refs, place);
            let shown = match files {
                Ok(files) => {
                    let read = before.map_or(0, |b| b.read).max(files.read.seq);
                    let mut outgoing = before.map_or_else(Vec::new, |b| b.outgoing.clone());
                    outgoing.retain(|out| {
                        let mut there = files.waiting.iter().chain(&files.messages.taken);
                        let gone = files.all_waiting
                            && matches!(out.state, Sending::There(at) if at < since);
                        !gone && !there.any(|input| input.id == out.input.id)
                    });
                    ShownBot {
                        waiting: files.waiting,
                        outgoing,
                        it,
                        lost: files.bot.is_overdue(now_ms),
                        bot: Some(files.bot),
                        messages: Some(files.messages),
                        stamp: files.stamp,
                        read,
                        read_kept: read == files.read.seq || files.read.version > FILE_VERSION,
                        unreadable: None,
                        id,
                    }
                }
                Err(why) => {
                    if before.is_none_or(|b| b.unreadable.as_ref() != Some(&why)) {
                        log::warn!("bot {id}: {why}");
                    }
                    match before {
                        Some(before) => ShownBot {
                            unreadable: Some(why),
                            ..before.clone()
                        },
                        None => ShownBot {
                            it,
                            id,
                            bot: None,
                            messages: None,
                            stamp: None,
                            waiting: Arc::default(),
                            outgoing: Vec::new(),
                            read: 0,
                            read_kept: true,
                            unreadable: Some(why),
                            lost: false,
                        },
                    }
                }
            };
            // Of a bot whose messages could not be read before, all are news.
            // They need not be new.
            let compare = machine.was_read && before.is_none_or(|b| b.messages.is_some());
            if compare {
                alerts.extend(asked_since(before, &shown));
            }
            let seen_at_ms = shown.bot.as_ref().map_or(0, |bot| bot.seen_at_ms);
            let still = |lost: &Lost| shown.lost && lost.seen_at_ms == seen_at_ms;
            if !machine.lost.get(&shown.id).is_some_and(still) {
                machine.lost.remove(&shown.id);
            }
            if shown.lost {
                let told = !machine.was_read;
                let lost = machine.lost.entry(shown.id.clone()).or_insert(Lost {
                    since: now,
                    seen_at_ms,
                    told,
                });
                if !lost.told && now.duration_since(lost.since) >= LOST_FOR {
                    lost.told = true;
                    alerts.push(Alert {
                        bot: it,
                        title: shown.name().to_string(),
                        body: shown.lost_text(now_ms),
                    });
                }
            }
            bots.push(shown);
        }
        let there = |id: &BotId| bots.iter().any(|bot| bot.id == *id);
        machine.lost.retain(|id, _| there(id));
        machine.not_kept.retain(|id, _| there(id));
        machine.was_read = true;
        if machine.bots != bots {
            machine.bots = bots;
            cx.notify();
        }
        self.keep_read(host, cx);
        alerts
    }

    /// The user has seen what this bot has said, up to the message `seq`.
    pub(crate) fn mark_read(&mut self, it: BotRef, seq: u64, cx: &mut Context<Self>) {
        let (Some(host), Some(bot)) = (self.host_of(it), self.bot_mut(it)) else {
            return;
        };
        let seq = seq.min(bot.last_seq());
        if bot.read >= seq {
            return;
        }
        bot.read = seq;
        bot.read_kept = false;
        cx.notify();
        self.keep_read(host, cx);
    }

    /// Writes down how far the user has read, for the next start and for the
    /// other computers they read this from. What could not be written is tried
    /// again as the bots are read, though not at once.
    fn keep_read(&mut self, host: HostId, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let Some(machine) = self.machines.get_mut(&host).filter(|m| !m.keeping) else {
            return;
        };
        let (Some(dir), Some(link)) = (machine.dir.clone(), machine.link.upgrade()) else {
            return;
        };
        let unkept: Vec<(BotId, u64)> = machine
            .bots
            .iter()
            .filter(|bot| !bot.read_kept)
            .filter(|bot| machine.not_kept.get(&bot.id).is_none_or(|at| *at <= now))
            .map(|bot| (bot.id.clone(), bot.read))
            .collect();
        if unkept.is_empty() {
            return;
        }
        machine.keeping = true;
        let there = dir.clone();
        HostOps::run(
            link,
            cx,
            move |host| {
                let keep = |(id, seq): (BotId, u64)| {
                    let kept = keep_read_of(host, &host.join(&dir, id.as_str()), seq);
                    if let Err(e) = &kept {
                        log::debug!("bot {id}: what was read of it is not kept: {e}");
                    }
                    (id, seq, kept.is_ok())
                };
                unkept.into_iter().map(keep).collect::<Vec<_>>()
            },
            move |this: &mut BotBoard, tried, cx| {
                let Some(machine) = this.machines.get_mut(&host) else {
                    return;
                };
                machine.keeping = false;
                let again = cx.background_executor().now() + POLL;
                // The bots may be others by now, see `Machine::found`.
                let same = machine.read_in.as_ref() == Some(&there);
                for (id, seq, kept) in tried.into_iter().filter(|_| same) {
                    if !kept {
                        machine.not_kept.insert(id, again);
                        continue;
                    }
                    machine.not_kept.remove(&id);
                    let bot = machine.bots.iter_mut().find(|bot| bot.id == id);
                    if let Some(bot) = bot.filter(|bot| bot.read == seq) {
                        bot.read_kept = true;
                    }
                }
                // The user may have read on.
                this.keep_read(host, cx);
            },
        );
    }

    fn known(&self, host: HostId) -> HashMap<BotId, Known> {
        let known = |bot: &ShownBot| {
            Some(Known {
                stamp: bot.stamp?,
                messages: bot.messages.clone()?,
                waiting: bot.waiting.clone(),
            })
        };
        self.bots(host)
            .iter()
            .filter_map(|bot| Some((bot.id.clone(), known(bot)?)))
            .collect()
    }

    fn bot_mut(&mut self, it: BotRef) -> Option<&mut ShownBot> {
        let host = self.host_of(it)?;
        let bots = &mut self.machines.get_mut(&host)?.bots;
        bots.iter_mut().find(|bot| bot.it == it)
    }

    /// Says `what` to the bot, for the user. `false` if there is no way to at the
    /// moment, and nothing has happened then.
    pub(crate) fn tell_bot(&mut self, it: BotRef, what: What, cx: &mut Context<Self>) -> bool {
        let connected = self.host_of(it).is_some_and(|host| self.is_connected(host));
        let Some(bot) = self.bot_mut(it).filter(|bot| connected && bot.listens()) else {
            return false;
        };
        if bot.waiting.len() + bot.outgoing.len() >= MAX_WAITING {
            return false;
        }
        let input = Input::new(what, bot.last_seq(), now_ms());
        bot.outgoing.push(Outgoing {
            input: input.clone(),
            state: Sending::UnderWay,
        });
        self.put(it, input, cx);
        cx.notify();
        true
    }

    /// Tries again what could not be said, or lets go of it.
    pub(crate) fn unsent(&mut self, it: BotRef, id: &str, again: bool, cx: &mut Context<Self>) {
        let Some(bot) = self.bot_mut(it) else {
            return;
        };
        let failed = |out: &Outgoing| out.input.id == id && matches!(out.state, Sending::Failed(_));
        let Some(ix) = bot.outgoing.iter().position(failed) else {
            return;
        };
        if again {
            bot.outgoing[ix].state = Sending::UnderWay;
            let input = bot.outgoing[ix].input.clone();
            self.put(it, input, cx);
        } else {
            bot.outgoing.remove(ix);
        }
        cx.notify();
    }

    /// Writes `input` into the inbox of the bot. That is one file under a name of
    /// its own, so to do it again after an answer that did not come back is to
    /// have done it once.
    fn put(&mut self, it: BotRef, input: Input, cx: &mut Context<Self>) {
        let Some(Place { host, dir, id }) = self.refs.get(it.0 as usize).cloned() else {
            return;
        };
        let machine = self.machines.get(&host);
        let machine = machine.filter(|m| m.dir.as_ref() == Some(&dir));
        let Some(link) = machine.and_then(|m| m.link.upgrade()) else {
            self.arrived(
                it,
                &input.id,
                Err(t(L10nKey::BotOutOfTouch).to_string()),
                cx,
            );
            return;
        };
        let name = input.id.clone();
        HostOps::run(
            link,
            cx,
            move |host| {
                let inbox = host.join(&host.join(&dir, id.as_str()), INBOX_DIR);
                host.write_file(&host.join(&inbox, &input.file_name()), &input.to_file()?)?;
                Ok(())
            },
            move |this: &mut BotBoard, put: io::Result<()>, cx| {
                this.arrived(it, &name, put.map_err(|e| e.to_string()), cx);
            },
        );
    }

    fn arrived(&mut self, it: BotRef, id: &str, put: Result<(), String>, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let outgoing = self.bot_mut(it).map(|bot| &mut bot.outgoing);
        // It may have been read back before this.
        let Some(out) = outgoing.and_then(|all| all.iter_mut().find(|out| out.input.id == id))
        else {
            return;
        };
        out.state = match put {
            Ok(()) => Sending::There(now),
            Err(why) => Sending::Failed(why),
        };
        cx.notify();
    }
}

/// Notes in `dir`, which is that of a bot, that the user has read up to `seq`.
fn keep_read_of(host: &dyn Host, dir: &Path, seq: u64) -> io::Result<()> {
    // The user may have read further on another computer.
    let there = read_file::<Read>(host, dir, READ_FILE);
    if let Ok(Some(there)) = there
        && (there.seq >= seq || there.version > FILE_VERSION)
    {
        return Ok(());
    }
    let read = Read {
        version: FILE_VERSION,
        seq,
    };
    let bytes = serde_json::to_vec(&read)?;
    host.write_file(&host.join(dir, READ_FILE), &bytes)?;
    Ok(())
}

/// Has the user told of what `now` asks and `before` did not, in one go however
/// much it is: a bot that has been away can come back with a dozen questions.
fn asked_since(before: Option<&ShownBot>, now: &ShownBot) -> Option<Alert> {
    // One that was answered and is another by now is asked anew.
    let was_open = |id: u64| {
        before.is_some_and(|before| {
            let mut messages = before.messages().iter();
            messages.any(|m| m.id == id && before.wants(m))
        })
    };
    let new: Vec<&Message> = now
        .messages()
        .iter()
        // One that was read already was read on another computer.
        .filter(|m| now.wants(m) && m.seq > now.read && !was_open(m.id))
        .collect();
    let last = new.last()?;
    let mut body = last.text.clone();
    if new.len() > 1 {
        body.push('\n');
        body.push_str(&t_plural(L10nKey::BotAndMore, new.len() - 1, &[]));
    }
    Some(Alert {
        bot: now.it,
        title: now.name().to_string(),
        body,
    })
}

/// Reads the bots of `host` again and again, for as long as it is connected.
async fn follow(this: WeakEntity<BotBoard>, host: SharedHost, cx: &mut AsyncApp) {
    let id = host.id();
    let Some(dir) = bots_dir(&host, cx).await else {
        return;
    };
    let found = this.update(cx, |board, cx| {
        if let Some(machine) = board.machines.get_mut(&id) {
            machine.found(dir.clone());
            cx.notify();
        }
    });
    if found.is_err() {
        return;
    }
    let mut watch: Option<Arc<WatchSub>> = None;
    let mut watched: Vec<PathBuf> = Vec::new();
    loop {
        let Ok(known) = this.update(cx, |board, _| board.known(id)) else {
            return;
        };
        let since = cx.background_executor().now();
        let read = {
            let (host, dir) = (host.clone(), dir.clone());
            off_thread(move || read_all(&*host, &dir, &known)).await
        };
        let mut wanted = vec![dir.clone()];
        match read {
            Some(Ok(disk)) => {
                wanted.extend(disk.iter().map(|bot| host.join(&dir, bot.id.as_str())));
                let took = this.update(cx, |board, cx| {
                    let now = cx.background_executor().now();
                    board.take(id, disk, since, now_ms(), now, cx)
                });
                let Ok(alerts) = took else { return };
                // Not from within the board, which a window is drawn by.
                cx.update(|cx| tell(alerts, cx));
            }
            Some(Err(e)) => {
                log::debug!("bots: {} could not be read: {e}", dir.display());
                wanted.extend(watched.iter().skip(1).cloned());
            }
            None => return,
        }
        // A file of a bot that is new here may have changed before its directory
        // was watched, so then all are read once more.
        if watch.is_none() || wanted != watched {
            let (host, dirs, sub) = (host.clone(), wanted.clone(), watch.take());
            let was_open = sub.is_some();
            let covered = off_thread(move || match sub {
                Some(sub) => sub.set_dirs(&dirs).map(|()| sub),
                None => host.watch(&dirs).map(Arc::new),
            })
            .await;
            match covered {
                Some(Ok(sub)) => {
                    watch = Some(sub);
                    let news = wanted != watched;
                    watched = wanted;
                    if news {
                        continue;
                    }
                }
                Some(Err(e)) => {
                    log::debug!("bots: {} is not watched: {e}", dir.display());
                    // The next round opens another one. Until then it is polled.
                    watched = Vec::new();
                    if was_open {
                        continue;
                    }
                }
                None => return,
            }
        }
        let changed = match &watch {
            Some(sub) => {
                let events = sub.events().clone();
                smol::future::or(async { Some(events.recv().await.is_ok()) }, async {
                    cx.background_executor().timer(POLL).await;
                    None
                })
                .await
            }
            None => {
                cx.background_executor().timer(POLL).await;
                None
            }
        };
        match changed {
            Some(true) => {
                cx.background_executor().timer(SETTLE).await;
                if let Some(sub) = &watch {
                    while sub.events().try_recv().is_ok() {}
                }
            }
            // The watch is over, as is the connection for all that is known. If it
            // is not, a new one is opened, though not in a circle.
            Some(false) => {
                watch = None;
                watched = Vec::new();
                cx.background_executor().timer(POLL).await;
            }
            None => {}
        }
    }
}

/// Where the bots of `host` are. `None` where that cannot be told: another
/// directory than the one its `tty7 bot` writes to would only look as if there
/// were no bots.
async fn bots_dir(host: &SharedHost, cx: &mut AsyncApp) -> Option<PathBuf> {
    use tty7_core::daemon::control::{ControlRequest, ReplyOk};
    let id = host.id();
    if id.is_local() {
        return Some(crate::core::config::config_dir_path()?.join(BOTS_DIR));
    }
    loop {
        // It is there by now, or the connection to it is over.
        let remote = cx.update(|cx| crate::ui::remote_connect::HostLinks::get(cx, id))?;
        let status = off_thread(move || remote.client().call(ControlRequest::Status)).await?;
        match status {
            Ok(ReplyOk::Status(status)) => {
                return Some(host.join(Path::new(status.config_dir()?), BOTS_DIR));
            }
            Ok(_) => return None,
            Err(e) => log::debug!("bots: the server does not say where they are: {e}"),
        }
        cx.background_executor().timer(POLL).await;
    }
}

/// Has the desktop show `alerts`, but for those of a bot that the user is looking
/// at, if they do not want to be told then.
fn tell(alerts: Vec<Alert>, cx: &mut App) {
    if alerts.is_empty() || !cx.has_global::<Config>() {
        return;
    }
    let mode = cx.global::<Config>().notify_on_command_finish;
    let windows: Vec<_> = crate::ui::windows::WindowRegistry::open_windows(cx)
        .into_iter()
        .filter_map(|(_, app)| app.upgrade())
        .collect();
    for alert in alerts {
        let watched = windows.iter().any(|app| app.read(cx).shows_bot(alert.bot));
        if !mode.allows(watched) {
            continue;
        }
        #[cfg(not(test))]
        crate::terminal::notify_desktop_for_bot(&alert.title, &alert.body, alert.bot);
        #[cfg(test)]
        tests::told(alert);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use gpui::TestAppContext;
    use std::cell::RefCell;
    use tty7_core::core::bots::{Said, StateChange, Store};
    use tty7_core::host::local::LocalHost;

    thread_local! {
        static TOLD: RefCell<Vec<Alert>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn told(alert: Alert) {
        TOLD.with_borrow_mut(|told| told.push(alert));
    }

    /// What the desktop was asked to show since the last time.
    pub(crate) fn take_told() -> Vec<Alert> {
        TOLD.take()
    }

    pub(crate) fn say(store: &Store, id: &str, kind: MessageKind, key: &str, text: &str) {
        let said = Said {
            kind,
            key: Some(key.to_string()),
            text: text.to_string(),
            facts: Vec::new(),
            advice: None,
            options: Vec::new(),
            because: None,
            reference: None,
        };
        store
            .say(&id.parse().expect("an id"), said, now_ms())
            .expect("filed");
    }

    /// Until `done`, with the clock of the app running along.
    pub(crate) fn wait_until(
        cx: &mut TestAppContext,
        what: &str,
        mut done: impl FnMut(&mut App) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
            if cx.update(&mut done) {
                return;
            }
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    const NOW: u64 = 1_800_000_000_000;

    fn message(seq: u64, kind: MessageKind, text: &str) -> Message {
        Message {
            id: seq,
            seq,
            at_ms: NOW,
            key: None,
            kind,
            text: text.to_string(),
            facts: Vec::new(),
            advice: None,
            options: Vec::new(),
            because: None,
            reference: None,
            done_at_ms: None,
            outcome: None,
        }
    }

    pub(crate) fn shown(messages: Vec<Message>) -> ShownBot {
        ShownBot {
            it: BotRef(0),
            id: "invoice".parse().expect("an id"),
            bot: Some(Bot {
                version: FILE_VERSION,
                name: "Bills".into(),
                url: None,
                next: Some("Apple on the 30th".into()),
                stale_after_secs: None,
                seen_at_ms: NOW,
                listens: true,
                paused: None,
                rules: Vec::new(),
            }),
            messages: Some(Arc::new(Messages {
                messages,
                ..Messages::default()
            })),
            stamp: None,
            waiting: Arc::default(),
            outgoing: Vec::new(),
            read: 0,
            read_kept: true,
            unreadable: None,
            lost: false,
        }
    }

    /// Each step takes away what the line was about, and the next thing shows.
    #[test]
    fn the_line_is_about_what_matters_most() {
        crate::ui::i18n::set_locale("en");
        let mut bot = shown(vec![
            message(1, MessageKind::Problem, "\n  No mail\nfor an hour"),
            message(2, MessageKind::Ask, "Stopped?"),
            message(3, MessageKind::Tell, "One is in"),
        ]);
        bot.unreadable = Some("bot.json: it is damaged".into());
        bot.lost = true;
        let line = bot.line(NOW);
        assert_eq!(line.text, t(L10nKey::BotUnreadable));
        assert_eq!((line.tone, line.open), (BotTone::Broken, 2));

        bot.unreadable = None;
        let line = bot.line(NOW);
        assert_eq!(line.text, bot.lost_text(NOW));
        assert!(line.text.contains(&clock_time(NOW)), "{}", line.text);
        assert_eq!(line.tone, BotTone::Broken);

        bot.lost = false;
        let line = bot.line(NOW);
        assert_eq!((&*line.text, line.tone), ("No mail", BotTone::Broken));

        let end = |bot: &mut ShownBot, ix: usize| {
            let messages = Arc::make_mut(bot.messages.as_mut().expect("there"));
            messages.messages[ix].done_at_ms = Some(NOW);
        };
        end(&mut bot, 0);
        let line = bot.line(NOW);
        assert!(line.text.contains("Stopped?"), "{}", line.text);
        assert_eq!((line.tone, line.open), (BotTone::Waits, 1));

        end(&mut bot, 1);
        let line = bot.line(NOW);
        assert_eq!((&*line.text, line.unread), ("One is in", true));
        assert_eq!((line.tone, line.open), (BotTone::Quiet, 0));

        bot.read = 3;
        let line = bot.line(NOW);
        assert_eq!((&*line.text, line.unread), ("Apple on the 30th", false));

        bot.bot.as_mut().expect("there").next = None;
        let line = bot.line(NOW).text;
        assert!(line.contains(&clock_time(NOW)), "{line}");
    }

    fn answer_to(message: &Message) -> Input {
        let what = What::Answer {
            key: message.key.clone().expect("a key"),
            seq: message.seq,
            asked: message.text.clone(),
            reference: None,
            option: Some("Yes".into()),
            text: None,
        };
        Input::new(what, message.seq, NOW)
    }

    #[test]
    fn a_question_that_was_answered_waits_for_the_user_no_more() {
        crate::ui::i18n::set_locale("en");
        let ask = |seq| Message {
            key: Some("k".into()),
            ..message(seq, MessageKind::Ask, "Stopped?")
        };
        let mut bot = shown(vec![ask(5)]);
        bot.read = 5;
        assert_eq!(bot.open(), 1);
        let answer = answer_to(&ask(5));
        let outgoing = |state| Outgoing {
            input: answer.clone(),
            state,
        };
        bot.outgoing = vec![outgoing(Sending::Failed("the disk is full".into()))];
        assert_eq!(bot.open(), 1, "it was never told");
        bot.outgoing = vec![outgoing(Sending::UnderWay)];
        assert_eq!(bot.open(), 0);
        assert_eq!(bot.line(NOW).text, "Apple on the 30th");
        bot.outgoing.clear();
        bot.waiting = Arc::new(vec![answer.clone()]);
        assert_eq!(bot.open(), 0);
        bot.waiting = Arc::default();
        let file = Arc::make_mut(bot.messages.as_mut().expect("there"));
        file.taken.push(answer);
        assert_eq!(bot.open(), 0);

        // Asked anew, in other words.
        let before = bot.clone();
        let again = Message { id: 5, ..ask(6) };
        let file = Arc::make_mut(bot.messages.as_mut().expect("there"));
        file.messages = vec![again.clone()];
        assert_eq!(bot.open(), 1);
        let alert = asked_since(Some(&before), &bot).map(|alert| alert.body);
        assert_eq!(alert.as_deref(), Some("Stopped?"));

        // Not so if the user still had it before them.
        let before = bot.clone();
        let file = Arc::make_mut(bot.messages.as_mut().expect("there"));
        file.messages = vec![Message { seq: 7, ..again }];
        assert_eq!(asked_since(Some(&before), &bot), None);
    }

    #[test]
    fn a_bot_that_is_paused_says_so() {
        crate::ui::i18n::set_locale("en");
        let mut bot = shown(vec![message(1, MessageKind::Tell, "One is in")]);
        bot.bot.as_mut().expect("there").paused = Some(true);
        assert_eq!(bot.line(NOW).text, "Paused · Apple on the 30th");
        bot.bot.as_mut().expect("there").paused = Some(false);
        assert_eq!(bot.line(NOW).text, "One is in");
    }

    /// It is always somewhere: on its way, in the inbox or with what was taken.
    #[gpui::test]
    fn what_was_sent_does_not_go_missing_in_between(cx: &mut TestAppContext) {
        let host = HostId::from_connection_key("ssh-direct:me@box:22");
        let board = cx.new(|_| BotBoard::default());
        let mut disk = board.update(cx, |board, _| overdue(host, board));
        let input = Input::new(What::Pause, 0, NOW);
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut take = |since, waiting: Vec<Input>, taken: Vec<Input>, all_waiting| {
            let mut disk = disk(0);
            let files = disk[0].files.as_mut().expect("read");
            files.all_waiting = all_waiting;
            files.waiting = Arc::new(waiting);
            files.messages = Arc::new(Messages {
                taken,
                ..Messages::default()
            });
            board.update(cx, |board, cx| {
                board.take(host, disk, since, NOW, since, cx);
                let bot = &mut board.machines.get_mut(&host).expect("there").bots[0];
                if bot.outgoing.is_empty() && since == at(0) {
                    bot.outgoing.push(Outgoing {
                        input: input.clone(),
                        state: Sending::There(at(2)),
                    });
                }
                bot.conversation()
                    .into_iter()
                    .filter_map(|(_, way)| way)
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(take(at(0), vec![], vec![], true), [Way::Waits]);
        let before_it_was_there = take(at(1), vec![], vec![], true);
        assert_eq!(before_it_was_there, [Way::Waits]);
        let not_seen = take(at(3), vec![], vec![], false);
        assert_eq!(not_seen, [Way::Waits], "there is more than was read");
        assert_eq!(take(at(3), vec![input.clone()], vec![], true), [Way::Waits]);
        assert_eq!(take(at(4), vec![], vec![input.clone()], true), [Way::Taken]);
        assert_eq!(take(at(5), vec![], vec![], true), [], "too old to be kept");
    }

    #[test]
    fn an_inbox_is_read_but_for_what_was_taken_from_it() {
        let dir = tempfile::tempdir().expect("a directory");
        let store = Store::new(dir.path());
        let host = LocalHost::shared();
        let bots = dir.path().join(BOTS_DIR);
        let id: BotId = "one".parse().expect("an id");
        store.listen(&id, now_ms()).expect("noted");
        let inbox = store.dir_of(&id).join(INBOX_DIR);
        let put = |input: &Input| {
            std::fs::write(
                inbox.join(input.file_name()),
                input.to_file().expect("bytes"),
            )
            .expect("written");
        };
        let inputs = [What::Pause, What::Resume].map(|what| Input::new(what, 0, now_ms()));
        inputs.iter().for_each(put);
        std::fs::write(inbox.join("1-a.json"), r#"{"version":9,"kind":"sing"}"#).expect("written");
        store
            .take(&id, std::slice::from_ref(&inputs[0].id), now_ms())
            .expect("taken");
        // An app that was not told that it has arrived writes it again.
        put(&inputs[0]);
        let read = read_all(&*host, &bots, &HashMap::new()).expect("read");
        let files = read[0]
            .files
            .as_ref()
            .expect("one that is newer is left out");
        assert_eq!(*files.waiting, [inputs[1].clone()]);
        assert_eq!(files.messages.taken.len(), 1);
    }

    #[test]
    fn what_was_just_said_is_found_among_a_lot_that_cannot_be_read() {
        let dir = tempfile::tempdir().expect("a directory");
        let damaged = |name: &str| {
            for ix in 0..2 * MAX_WAITING {
                let path = dir.path().join(format!("{name}-{ix}.json"));
                std::fs::write(path, "{").expect("written");
            }
        };
        let read = |known: Option<&Known>| {
            read_inbox(&*LocalHost::shared(), dir.path(), known).expect("read")
        };
        let input = Input::new(What::Pause, 0, now_ms());
        let path = dir.path().join(input.file_name());
        std::fs::write(path, input.to_file().expect("bytes")).expect("written");
        assert_eq!(read(None), (vec![input.clone()], true));
        damaged("1");
        assert_eq!(read(None), (vec![input.clone()], true));
        damaged("z");
        assert_eq!(
            read(None),
            (Vec::new(), false),
            "for all we know, it may be there"
        );
        let known = Known {
            stamp: (0, None),
            messages: Arc::default(),
            waiting: Arc::new(vec![input.clone()]),
        };
        assert_eq!(read(Some(&known)), (vec![input], false));
    }

    /// Another directory has other bots, though they may be called the same: what
    /// is written to one is not for the other.
    #[gpui::test]
    fn a_bot_in_another_directory_is_another_bot(cx: &mut TestAppContext) {
        let host = HostId::from_connection_key("ssh-direct:me@box:22");
        let board = cx.new(|_| BotBoard::default());
        let mut disk = board.update(cx, |board, _| overdue(host, board));
        let mut take = |dir: &str| {
            let disk = disk(0);
            let at = Instant::now();
            board.update(cx, |board, cx| {
                board
                    .machines
                    .get_mut(&host)
                    .expect("there")
                    .found(dir.into());
                board.take(host, disk, at, NOW, at, cx);
                board.bots(host)[0].it
            })
        };
        let first = take("/bots");
        assert_eq!(take("/bots"), first);
        let other = take("/other");
        assert_ne!(other, first);
        board.read_with(cx, |board, _| {
            assert!(board.bot(other).is_some());
            assert!(board.bot(first).is_none());
        });
    }

    #[test]
    fn a_time_has_its_day_unless_that_is_today() {
        crate::ui::i18n::set_locale("en");
        let (day, year) = (24 * 60 * 60 * 1000, 365 * 24 * 60 * 60 * 1000);
        assert_eq!(moment(NOW, NOW), clock_time(NOW));
        let before = moment(NOW - 2 * day, NOW);
        assert!(before.ends_with(&clock_time(NOW - 2 * day)), "{before}");
        assert!(before.len() > 5, "{before}");
        assert_ne!(
            super::day(NOW - year, NOW),
            super::day(NOW - year, NOW - year),
            "one of another year says which"
        );
    }

    #[test]
    fn the_user_is_told_of_what_is_asked_and_of_nothing_twice() {
        crate::ui::i18n::set_locale("en");
        let ask = |seq, text: &str| message(seq, MessageKind::Ask, text);
        let before = shown(vec![ask(1, "one")]);
        assert_eq!(asked_since(Some(&before), &before), None);

        let tell = shown(vec![ask(1, "one"), message(2, MessageKind::Tell, "x")]);
        assert_eq!(asked_since(Some(&before), &tell), None);

        // The same question in other words.
        let mut again = ask(3, "one, or two");
        again.id = 1;
        assert_eq!(asked_since(Some(&before), &shown(vec![again])), None);

        let more = shown(vec![ask(1, "one"), ask(2, "two"), ask(3, "three")]);
        let alert = asked_since(Some(&before), &more).expect("news");
        assert_eq!(alert.title, "Bills");
        let more_line = t_plural(L10nKey::BotAndMore, 1, &[]);
        assert_eq!(alert.body, format!("three\n{more_line}"));

        // The first word of a bot that was not there before.
        assert!(asked_since(None, &before).is_some());
        // Read on another computer.
        let read = ShownBot { read: 3, ..more };
        assert_eq!(asked_since(Some(&before), &read), None);
    }

    #[test]
    fn what_did_not_change_is_not_fetched_again() {
        let dir = tempfile::tempdir().expect("a directory");
        let store = Store::new(dir.path());
        let host = LocalHost::shared();
        let bots = dir.path().join(BOTS_DIR);
        let none = HashMap::new();
        assert!(read_all(&*host, &bots, &none).expect("read").is_empty());

        say(&store, "one", MessageKind::Tell, "a", "hello");
        say(&store, "two", MessageKind::Tell, "a", "hello");
        std::fs::create_dir(bots.join("three")).expect("made");
        std::fs::create_dir(bots.join("Not an id")).expect("made");
        let read = read_all(&*host, &bots, &none).expect("read");
        let ids: Vec<_> = read.iter().map(|bot| bot.id.as_str()).collect();
        assert_eq!(ids, ["one", "two"], "a directory alone is no bot");
        let known: HashMap<_, _> = read
            .into_iter()
            .map(|bot| {
                let files = bot.files.expect("read");
                assert_eq!(files.read.seq, 0);
                let known = Known {
                    stamp: files.stamp.expect("there"),
                    messages: files.messages,
                    waiting: files.waiting,
                };
                (bot.id, known)
            })
            .collect();

        say(&store, "two", MessageKind::Tell, "b", "again");
        std::fs::write(bots.join("one").join(BOT_FILE), "{").expect("written");
        let again = read_all(&*host, &bots, &known).expect("read");
        let why = again[0].files.as_ref().map(|_| ()).unwrap_err();
        assert!(why.contains(BOT_FILE), "{why}");
        let two = again[1].files.as_ref().expect("read");
        assert_eq!(two.messages.messages.len(), 2);

        let id: BotId = "one".parse().expect("an id");
        std::fs::remove_file(bots.join("one").join(BOT_FILE)).expect("removed");
        store
            .state(&id, StateChange::default(), now_ms())
            .expect("written");
        let last = read_all(&*host, &bots, &known).expect("read");
        let one = last[0].files.as_ref().expect("read");
        assert!(Arc::ptr_eq(&one.messages, &known[&id].messages));
    }

    /// A machine with a bot that is overdue once it was not heard of for longer
    /// than 60 seconds. What is returned reads it as of so many seconds ago.
    fn overdue(host: HostId, board: &mut BotBoard) -> impl FnMut(u64) -> Vec<OnDisk> + use<> {
        let link: SharedHost = LocalHost::shared();
        let mut machine = Machine::new(Arc::downgrade(&link));
        machine.found("/bots".into());
        board.machines.insert(host, machine);
        |secs_ago| {
            let mut bot = shown(Vec::new()).bot.expect("there");
            bot.stale_after_secs = Some(60);
            bot.seen_at_ms = NOW - secs_ago * 1000;
            vec![OnDisk {
                id: "invoice".parse().expect("an id"),
                files: Ok(Files {
                    bot,
                    messages: Arc::default(),
                    stamp: None,
                    waiting: Arc::default(),
                    all_waiting: true,
                    read: Read::default(),
                }),
            }]
        }
    }

    #[gpui::test]
    fn the_user_is_told_once_that_a_bot_is_lost(cx: &mut TestAppContext) {
        crate::ui::i18n::set_locale("en");
        let host = HostId::from_connection_key("ssh-direct:me@box:22");
        let board = cx.new(|_| BotBoard::default());
        let mut disk = board.update(cx, |board, _| overdue(host, board));
        let start = Instant::now();
        let mut take = |secs_ago, secs| {
            let disk = disk(secs_ago);
            let at = start + Duration::from_secs(secs);
            board.update(cx, |board, cx| {
                let told = board.take(host, disk, at, NOW, at, cx).len();
                (told, board.bots(host)[0].lost)
            })
        };
        assert_eq!(take(0, 0), (0, false));
        assert_eq!(take(90, 60), (0, true), "it may just be waking up");
        assert_eq!(take(90, 100), (0, true));
        assert_eq!(take(90, 105), (1, true));
        assert_eq!(take(90, 200), (0, true));
        assert_eq!(take(0, 260), (0, false));
        assert_eq!(take(80, 320), (0, true));
        assert_eq!(take(80, 380), (1, true), "it was back in between");
        // Nobody looked while it was.
        assert_eq!(take(70, 500), (0, true));
        assert_eq!(take(70, 544), (0, true));
        assert_eq!(take(70, 545), (1, true));
    }

    #[gpui::test]
    fn one_that_is_lost_already_as_the_app_starts_is_no_news(cx: &mut TestAppContext) {
        let host = HostId::from_connection_key("ssh-direct:me@box:22");
        let board = cx.new(|_| BotBoard::default());
        let mut disk = board.update(cx, |board, _| overdue(host, board));
        for secs in [0, 60, 120] {
            let at = Instant::now() + Duration::from_secs(secs);
            let disk = disk(90);
            let told = board.update(cx, |board, cx| board.take(host, disk, at, NOW, at, cx));
            assert_eq!(told, []);
        }
    }

    #[gpui::test]
    fn what_a_bot_files_shows_up_and_what_is_read_is_kept(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        crate::ui::i18n::set_locale("en");
        cx.executor().allow_parking();
        let config_dir = crate::core::config::config_dir_path().expect("a directory");
        let store = Store::new(&config_dir);
        let _ = std::fs::remove_dir_all(config_dir.join(BOTS_DIR));
        say(&store, "invoice", MessageKind::Ask, "old", "Still there?");
        cx.update(|cx| {
            cx.set_global(Config::default());
            crate::ui::windows::WindowRegistry::init(cx);
            init(cx);
        });
        let board = cx.update(|cx| board(cx)).expect("there");
        let messages = |cx: &mut App| {
            let bots = board.read(cx).bots(HostId::LOCAL);
            bots.first().map_or(0, |bot| bot.messages().len())
        };
        wait_until(cx, "the first message", |cx| messages(cx) == 1);
        assert_eq!(take_told(), [], "it was there before");

        say(&store, "invoice", MessageKind::Ask, "new", "Stopped?");
        wait_until(cx, "the second message", |cx| messages(cx) == 2);
        let told = take_told();
        assert_eq!(told.len(), 1);
        assert_eq!((&*told[0].title, &*told[0].body), ("invoice", "Stopped?"));

        let it = told[0].bot;
        assert_eq!(BotRef::from_index(it.index()), it);
        let last = board.update(cx, |board, cx| {
            assert_eq!(board.host_of(it), Some(HostId::LOCAL));
            assert_eq!(board.bot(it).expect("there").read, 0);
            board.mark_read(it, u64::MAX, cx);
            board.bot(it).expect("there").read
        });
        let file = config_dir.join(BOTS_DIR).join("invoice").join(READ_FILE);
        wait_until(cx, "what was read is kept", |_| {
            std::fs::read(&file)
                .is_ok_and(|bytes| parse::<Read>(&bytes).expect("whole").seq == last)
        });

        store
            .remove(&"invoice".parse().expect("an id"))
            .expect("removed");
        wait_until(cx, "it is gone", |cx| {
            board.read(cx).bots(HostId::LOCAL).is_empty()
        });
        board.read_with(cx, |board, _| assert!(board.bot(it).is_none()));
        assert_eq!(take_told(), []);
    }

    #[gpui::test]
    fn a_machine_out_of_reach_still_shows_what_was_known(cx: &mut TestAppContext) {
        let far = HostId::from_connection_key("ssh-direct:me@box:22");
        let board = cx.new(|_| BotBoard::default());
        board.update(cx, |board, cx| {
            let disk = overdue(far, board)(0);
            board.take(far, disk, Instant::now(), NOW, Instant::now(), cx);
            assert!(board.is_connected(far));
            // The registry has only the local machine.
            board.follow_connected(cx);
            assert!(!board.is_connected(far));
            assert_eq!(board.bots(far).len(), 1);
        });
    }

    /// The bots of the config directory of this test, and the board that reads
    /// them.
    fn board_of_this_machine(cx: &mut TestAppContext) -> (PathBuf, Store, Entity<BotBoard>) {
        crate::core::config::pin_test_config_dir();
        crate::ui::i18n::set_locale("en");
        cx.executor().allow_parking();
        let config_dir = crate::core::config::config_dir_path().expect("a directory");
        let bots = config_dir.join(BOTS_DIR);
        let _ = std::fs::remove_dir_all(&bots);
        let store = Store::new(&config_dir);
        say(&store, "invoice", MessageKind::Tell, "a", "One is in");
        cx.update(|cx| {
            cx.set_global(Config::default());
            crate::ui::windows::WindowRegistry::init(cx);
            init(cx);
        });
        let board = cx.update(|cx| board(cx)).expect("there");
        (bots, store, board)
    }

    fn kept(bots: &Path) -> Option<u64> {
        let bytes = std::fs::read(bots.join("invoice").join(READ_FILE)).ok()?;
        Some(parse::<Read>(&bytes).expect("whole").seq)
    }

    /// The attempt changes the directory of the bot, which is watched.
    #[gpui::test]
    fn what_was_read_and_cannot_be_kept_is_not_tried_in_a_circle(cx: &mut TestAppContext) {
        let (bots, store, board) = board_of_this_machine(cx);
        let id: BotId = "invoice".parse().expect("an id");
        // Nothing can be put in its place, though next to it.
        let in_the_way = bots.join("invoice").join(READ_FILE);
        std::fs::create_dir(&in_the_way).expect("made");
        let here = |cx: &mut App| board.read(cx).bots(HostId::LOCAL).to_vec();
        wait_until(cx, "it is known", |cx| here(cx).len() == 1);
        let (it, seq) = cx.update(|cx| (here(cx)[0].it, here(cx)[0].last_seq()));
        board.update(cx, |board, cx| board.mark_read(it, seq, cx));
        let next = |cx: &mut App| {
            let machine = &board.read(cx).machines[&HostId::LOCAL];
            machine.not_kept.get(&id).copied()
        };
        wait_until(cx, "it failed", |cx| next(cx).is_some());
        let first = cx.update(|cx| next(cx));

        // Read again for the attempt, and for this.
        say(&store, "invoice", MessageKind::Tell, "b", "Another one");
        wait_until(cx, "it is read again", |cx| {
            here(cx)[0].messages().len() == 2
        });
        assert_eq!(cx.update(|cx| next(cx)), first, "it was left alone");

        std::fs::remove_dir(&in_the_way).expect("removed");
        cx.executor().advance_clock(POLL);
        wait_until(cx, "it is tried again", |_| kept(&bots) == Some(seq));
    }

    #[gpui::test]
    fn what_was_read_is_written_down_in_order(cx: &mut TestAppContext) {
        let (bots, store, board) = board_of_this_machine(cx);
        for key in ["b", "c", "d"] {
            say(&store, "invoice", MessageKind::Tell, key, "Another one");
        }
        let here = |cx: &mut App| board.read(cx).bots(HostId::LOCAL).to_vec();
        wait_until(cx, "all are known", |cx| {
            here(cx)
                .first()
                .is_some_and(|bot| bot.messages().len() == 4)
        });
        let bot = cx.update(|cx| here(cx)[0].clone());
        let (it, seqs): (_, Vec<u64>) = (bot.it, bot.messages().iter().map(|m| m.seq).collect());
        board.update(cx, |board, cx| {
            for seq in &seqs[..3] {
                board.mark_read(it, *seq, cx);
                assert_eq!(board.bot(it).expect("there").read, *seq);
                assert!(board.machines[&HostId::LOCAL].keeping, "one at a time");
            }
        });
        wait_until(cx, "the last is kept", |cx| here(cx)[0].read_kept);
        assert_eq!(kept(&bots), Some(seqs[2]));

        // They have read further on another computer.
        let (dir, seq) = (bots.join("invoice"), seqs[1]);
        std::thread::spawn(move || keep_read_of(&*LocalHost::shared(), &dir, seq))
            .join()
            .expect("no panic")
            .expect("fine");
        assert_eq!(kept(&bots), Some(seqs[2]));
        board.update(cx, |board, cx| {
            board.mark_read(it, u64::MAX, cx);
            let read = board.bot(it).expect("there").read;
            assert_eq!(read, seqs[3], "no more than there is");
        });
    }

    #[test]
    fn what_is_known_is_of_the_directory_it_was_read_in() {
        let link: SharedHost = LocalHost::shared();
        let mut machine = Machine::new(Arc::downgrade(&link));
        machine.found("/a/bots".into());
        machine.bots = vec![shown(Vec::new())];
        machine.was_read = true;
        machine.dir = None;
        machine.found("/a/bots".into());
        assert!(machine.was_read && machine.bots.len() == 1);
        machine.found("/b/bots".into());
        assert!(!machine.was_read && machine.bots.is_empty());
        assert_eq!(machine.dir.as_deref(), Some(Path::new("/b/bots")));
    }

    /// All of the way to another machine but the network: its server says where
    /// the bots are, and their files are read and written by it.
    #[cfg(unix)]
    #[gpui::test]
    fn a_bot_on_another_machine_is_read_over_the_connection(cx: &mut TestAppContext) {
        use crate::ui::remote_connect::HostLinks;
        use tty7_core::daemon::control::ControlHello;
        use tty7_core::host::remote::RemoteHost;

        let (bots, store, board) = board_of_this_machine(cx);
        let connect = |cx: &mut TestAppContext| {
            let (server, client) = std::os::unix::net::UnixStream::pair().expect("a pair");
            std::thread::spawn(move || {
                let _ = tty7_core::host::server::serve(server, LocalHost::new());
            });
            let hello = ControlHello::host_rpc("token", "test");
            let far = RemoteHost::over_unix(client, "ssh-direct:me@box:22", &hello)
                .expect("the server answers");
            let id = far.id();
            cx.update(|cx| HostLinks::insert(cx, far, "/home/me".into()));
            id
        };
        let far = connect(cx);
        assert_ne!(far, HostId::LOCAL);
        let said = |cx: &mut App| {
            let bots = board.read(cx).bots(far);
            bots.first().map_or(0, |bot| bot.messages().len())
        };
        wait_until(cx, "it is read", |cx| said(cx) == 1);
        say(&store, "invoice", MessageKind::Ask, "b", "Stopped?");
        wait_until(cx, "so is what it says now", |cx| said(cx) == 2);
        let told = take_told();
        assert!(told.iter().any(|a| {
            a.body == "Stopped?" && board.read_with(cx, |b, _| b.host_of(a.bot) == Some(far))
        }));

        let bot = board.read_with(cx, |board, _| {
            assert!(board.is_connected(far));
            board.bots(far)[0].clone()
        });
        let (it, seq) = (bot.it, bot.last_seq());
        board.update(cx, |board, cx| board.mark_read(it, seq, cx));
        wait_until(cx, "what was read is kept there", |_| {
            kept(&bots) == Some(seq)
        });

        // Another connection: nothing is up to date until its server was asked.
        connect(cx);
        cx.update(|_| {});
        board.read_with(cx, |board, _| {
            assert!(!board.is_connected(far));
            assert_eq!(board.bots(far).len(), 1, "it is still shown");
        });
        say(&store, "invoice", MessageKind::Tell, "c", "Another one");
        wait_until(cx, "it is read over that one", |cx| said(cx) == 3);
        board.read_with(cx, |board, _| assert!(board.is_connected(far)));

        cx.update(|cx| HostLinks::remove(cx, far));
        wait_until(cx, "it is out of touch", |cx| {
            !board.read(cx).is_connected(far)
        });
        assert_eq!(cx.update(|cx| said(cx)), 3);
    }
}
