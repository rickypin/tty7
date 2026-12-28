//! What standing bots have to say, kept on disk.
//!
//! A bot is a program of somebody else's: it runs by itself, under its own
//! supervisor, and calls `tty7 bot` when it has something to tell the user. tty7
//! is where the user reads it. It neither starts nor stops a bot, and knows
//! nothing of what it does.
//!
//! All of it is files, in a directory per bot under the config directory of the
//! machine that the bot runs on:
//!
//! ```text
//! <config dir>/bots/<bot>/
//!   bot.json       who it is, when it was last heard of, what it does next
//!   messages.json  what it said
//!   read.json      how far the user has read
//! ```
//!
//! No server is asked for any of it, so a bot can report while there is none,
//! and an app reads a remote machine's bots with the file requests that every
//! server knows. Each file has one side that writes it: the first two are the
//! bot's, by way of `tty7 bot`, and the third is the app's. A file is replaced as
//! a whole, so whoever reads it needs no lock.

use std::fmt;
use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::core::config::write_atomic_durable;
use crate::core::newer;

/// The directory of all bots, under the config directory.
pub const BOTS_DIR: &str = "bots";
pub const BOT_FILE: &str = "bot.json";
pub const MESSAGES_FILE: &str = "messages.json";
pub const READ_FILE: &str = "read.json";

/// The version of the files. One that adds anything to them raises it, since a
/// build from before would leave that out when it writes the file anew. So a
/// build does not write over a higher one, and reads from it what it knows.
pub const FILE_VERSION: u32 = 1;

/// How large a file of a bot may be for a reader to take it. What is written
/// stays well below, see [`MAX_MESSAGES_BYTES`].
pub const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

pub const MAX_ID_BYTES: usize = 48;
pub const MAX_NAME_CHARS: usize = 40;
pub const MAX_NEXT_CHARS: usize = 200;
pub const MAX_URL_BYTES: usize = 2048;
pub const MAX_KEY_BYTES: usize = 200;
pub const MAX_TEXT_BYTES: usize = 8 * 1024;
pub const MAX_BECAUSE_BYTES: usize = 4 * 1024;
pub const MAX_OPTIONS: usize = 6;
pub const MAX_OPTION_CHARS: usize = 40;

/// How many messages are kept, and how much of them. Beyond either, or once a
/// message is older than [`KEEP_FOR`], the oldest go. One that is open stays
/// whatever its age, so there is a limit to how many of those there can be. That
/// many long ones are a little more than [`MAX_MESSAGES_BYTES`].
pub const MAX_MESSAGES: usize = 500;
pub const MAX_MESSAGES_BYTES: usize = 1024 * 1024;
pub const MAX_OPEN: usize = 50;
pub const KEEP_FOR: Duration = Duration::from_secs(180 * 24 * 60 * 60);

/// A shorter one would call a bot lost over a slow disk.
pub const MIN_STALE_AFTER: Duration = Duration::from_secs(60);

/// How long a write waits for its turn. Whoever has it holds it for one write.
const LOCK_WAIT: Duration = Duration::from_secs(10);

/// Which bot: the name of its directory, and what it is called on the command
/// line. Lowercase, so that no two of them are one on a disk that does not tell
/// case.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BotId(String);

impl BotId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for BotId {
    type Err = String;

    fn from_str(raw: &str) -> Result<BotId, String> {
        let word = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
        let fits = raw.len() <= MAX_ID_BYTES
            && raw.starts_with(word)
            && raw.chars().all(|c| word(c) || c == '-' || c == '_');
        if !fits {
            return Err(format!(
                "'{raw}' cannot be the id of a bot: up to {MAX_ID_BYTES} lowercase letters, \
                 digits, '-' and '_', starting with a letter or a digit"
            ));
        }
        if is_device_name(raw) {
            return Err(format!(
                "'{raw}' cannot be the id of a bot: Windows has a device of that name"
            ));
        }
        Ok(BotId(raw.to_string()))
    }
}

/// Whether Windows takes this name for a device, in whatever directory it is.
fn is_device_name(name: &str) -> bool {
    matches!(name, "con" | "prn" | "aux" | "nul")
        || ["com", "lpt"].iter().any(|port| {
            name.strip_prefix(port)
                .is_some_and(|n| n.len() == 1 && n.starts_with(|c: char| c.is_ascii_digit()))
        })
}

/// `bot.json`
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bot {
    pub version: u32,
    /// What the user calls it. Empty until it said; its id stands in then.
    #[serde(default)]
    pub name: String,
    /// Where it can be seen in a browser.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// What it will do next, and when, in its own words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// How long it can go without a word before it counts as lost. Without it,
    /// nobody can tell a quiet bot from a dead one, and it never does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_after_secs: Option<u64>,
    /// When it was last heard of, by the clock of its machine.
    pub seen_at_ms: u64,
}

impl Bot {
    pub fn name_or<'a>(&'a self, id: &'a BotId) -> &'a str {
        match self.name.is_empty() {
            true => id.as_str(),
            false => &self.name,
        }
    }

    /// Whether it should have been heard of again by `now_ms`.
    pub fn is_overdue(&self, now_ms: u64) -> bool {
        self.stale_after_secs
            .is_some_and(|secs| now_ms.saturating_sub(self.seen_at_ms) > secs.saturating_mul(1000))
    }
}

/// What the bot wants of the user by a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    /// For the user to know. Nothing pops up for it.
    Tell,
    /// It needs an answer. Open until it is done.
    Ask,
    /// Something is broken. Open until it is done.
    Problem,
    /// Its answer to something the user said.
    Reply,
}

impl MessageKind {
    /// Whether a message of this kind stays open until the bot says that it is
    /// done.
    pub fn stays_open(self) -> bool {
        matches!(self, MessageKind::Ask | MessageKind::Problem)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            MessageKind::Tell => "tell",
            MessageKind::Ask => "ask",
            MessageKind::Problem => "problem",
            MessageKind::Reply => "reply",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// Which message, for as long as it is kept. No other one of this bot has
    /// had it.
    pub id: u64,
    /// Goes up with each message, and with each change to what one says. What
    /// the user has read is told by it, and the order they are shown in.
    pub seq: u64,
    /// When it was said, or last said differently.
    pub at_ms: u64,
    /// The bot's own name for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub kind: MessageKind,
    pub text: String,
    /// The answers that the bot suggests.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// What made it say this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub because: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_at_ms: Option<u64>,
    /// How it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

impl Message {
    pub fn is_open(&self) -> bool {
        self.kind.stays_open() && self.done_at_ms.is_none()
    }
}

/// `messages.json`, for a reader.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Messages {
    pub version: u32,
    /// In the order of their `seq`.
    #[serde(default, deserialize_with = "newer::items")]
    pub messages: Vec<Message>,
}

/// The same for the one who writes it, and so has to know all of it: what is
/// left out here is lost with the next message.
#[derive(Default, Serialize, Deserialize)]
struct MessagesFile {
    version: u32,
    /// The highest [`Message::seq`] there was. The message that had it may be
    /// gone.
    last_seq: u64,
    messages: Vec<Message>,
}

/// `read.json`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Read {
    pub version: u32,
    /// The highest [`Message::seq`] the user has seen.
    pub seq: u64,
}

/// One of the files, for a reader: whatever version it is of.
pub fn parse<T: DeserializeOwned>(bytes: &[u8]) -> io::Result<T> {
    serde_json::from_slice(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Something the bot has to say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Said {
    pub kind: MessageKind,
    pub key: Option<String>,
    pub text: String,
    pub options: Vec<String>,
    pub because: Option<String>,
}

/// What is new about the bot itself. What is `None` stays as it is, and an empty
/// text takes away what was there.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StateChange {
    pub name: Option<String>,
    pub url: Option<String>,
    pub next: Option<String>,
    pub stale_after: Option<Duration>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filed {
    New,
    Changed,
    /// It was there already, word for word.
    Unchanged,
}

impl Filed {
    pub fn as_str(self) -> &'static str {
        match self {
            Filed::New => "new",
            Filed::Changed => "changed",
            Filed::Unchanged => "unchanged",
        }
    }
}

/// The bots of one config directory, for the process that writes them.
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(config_dir: &Path) -> Store {
        Store {
            dir: config_dir.join(BOTS_DIR),
        }
    }

    pub fn dir_of(&self, id: &BotId) -> PathBuf {
        self.dir.join(id.as_str())
    }

    /// Every bot that has a `bot.json`, by id. One whose file cannot be read is
    /// in the list too, with the reason.
    pub fn bots(&self) -> io::Result<Vec<(BotId, io::Result<Bot>)>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut bots = Vec::new();
        for entry in entries {
            let entry = entry?;
            let Some(id) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
                continue;
            };
            if let Some(bot) = self.bot(&id).transpose() {
                bots.push((id, bot));
            }
        }
        bots.sort_by(|(a, _), (b, _)| a.cmp(b));
        Ok(bots)
    }

    pub fn bot(&self, id: &BotId) -> io::Result<Option<Bot>> {
        read(&self.dir_of(id).join(BOT_FILE))
    }

    pub fn messages(&self, id: &BotId) -> io::Result<Vec<Message>> {
        let file: Option<Messages> = read(&self.dir_of(id).join(MESSAGES_FILE))?;
        Ok(file.unwrap_or_default().messages)
    }

    /// Files what the bot says. With the key of a message that is there already
    /// and is not done, that one is replaced: a bot that starts over and says the
    /// same thing again has said it once.
    pub fn say(&self, id: &BotId, said: Said, now_ms: u64) -> io::Result<(Message, Filed)> {
        let said = said.checked()?;
        let _turn = self.turn()?;
        let bot = self.bot_to_change(id)?;
        let MessagesFile {
            last_seq,
            mut messages,
            ..
        } = self.messages_to_change(id)?;
        let there = said.key.as_deref().and_then(|key| {
            messages
                .iter()
                .rposition(|m| m.key.as_deref() == Some(key) && m.done_at_ms.is_none())
        });
        if let Some(m) = there.map(|i| &messages[i])
            && m.kind == said.kind
            && m.text == said.text
            && m.options == said.options
            && m.because == said.because
        {
            let m = m.clone();
            self.seen(id, bot, now_ms)?;
            return Ok((m, Filed::Unchanged));
        }
        // By the clock, so that a bot that was removed and comes back goes on
        // above what the user has read of it. Never by the clock alone: that one
        // can be set back.
        let seq = now_ms.max(last_seq + 1);
        let was = there.map(|i| messages.remove(i));
        let filed = match was {
            Some(_) => Filed::Changed,
            None => Filed::New,
        };
        let message = Message {
            id: was.map_or(seq, |m| m.id),
            seq,
            at_ms: now_ms,
            key: said.key,
            kind: said.kind,
            text: said.text,
            options: said.options,
            because: said.because,
            done_at_ms: None,
            outcome: None,
        };
        if message.is_open() && messages.iter().filter(|m| m.is_open()).count() >= MAX_OPEN {
            return Err(refused(format!(
                "{MAX_OPEN} messages of this bot are open already; end some of them with \
                 `tty7 bot done` first"
            )));
        }
        messages.push(message.clone());
        // First: the bot says it again after a call that failed, and without a
        // key that makes two of a message that was filed all the same.
        self.seen(id, bot, now_ms)?;
        self.keep(id, messages, seq, message.id, now_ms)?;
        Ok((message, filed))
    }

    /// Ends the message with this key, the last of them if the bot has used the
    /// key more than once.
    pub fn done(
        &self,
        id: &BotId,
        key: &str,
        outcome: Option<String>,
        now_ms: u64,
    ) -> io::Result<(Message, Filed)> {
        check_key(key)?;
        let outcome = outcome
            .map(|text| block("the outcome", &text, MAX_TEXT_BYTES))
            .transpose()?
            .filter(|text| !text.is_empty());
        let unknown = || {
            let why = format!("{id} has no message with the key '{key}'");
            Err(io::Error::new(io::ErrorKind::NotFound, Refused(why)))
        };
        if !self.dir_of(id).try_exists()? {
            return unknown();
        }
        let _turn = self.turn()?;
        let bot = self.bot_to_change(id)?;
        let MessagesFile {
            last_seq,
            mut messages,
            ..
        } = self.messages_to_change(id)?;
        let Some(message) = messages
            .iter_mut()
            .rev()
            .find(|m| m.key.as_deref() == Some(key))
        else {
            return unknown();
        };
        let news = outcome.is_some() && message.outcome != outcome;
        if message.done_at_ms.is_some() && !news {
            let message = message.clone();
            self.seen(id, bot, now_ms)?;
            return Ok((message, Filed::Unchanged));
        }
        message.done_at_ms.get_or_insert(now_ms);
        message.outcome = outcome;
        let message = message.clone();
        self.seen(id, bot, now_ms)?;
        self.keep(id, messages, last_seq, message.id, now_ms)?;
        Ok((message, Filed::Changed))
    }

    /// Notes that the bot was heard of, and what it says of itself.
    pub fn state(&self, id: &BotId, change: StateChange, now_ms: u64) -> io::Result<Bot> {
        let change = change.checked()?;
        let _turn = self.turn()?;
        let mut bot = self.bot_to_change(id)?;
        let given = |text: String| (!text.is_empty()).then_some(text);
        if let Some(name) = change.name {
            bot.name = name;
        }
        if let Some(url) = change.url {
            bot.url = given(url);
        }
        if let Some(next) = change.next {
            bot.next = given(next);
        }
        if let Some(limit) = change.stale_after {
            bot.stale_after_secs = (!limit.is_zero()).then_some(limit.as_secs());
        }
        self.seen(id, bot, now_ms)
    }

    /// Forgets a bot, with all that it said. `false` if there is none.
    pub fn remove(&self, id: &BotId) -> io::Result<bool> {
        if !self.dir_of(id).try_exists()? {
            return Ok(false);
        }
        let _turn = self.turn()?;
        match std::fs::remove_dir_all(self.dir_of(id)) {
            Ok(()) => sync_dir(&self.dir).map(|()| true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Looked at before anything is written, so that a call that fails over it
    /// has not filed half of what it was about.
    fn bot_to_change(&self, id: &BotId) -> io::Result<Bot> {
        let path = self.dir_of(id).join(BOT_FILE);
        let bot = read::<Bot>(&path)?.unwrap_or(Bot {
            version: FILE_VERSION,
            name: String::new(),
            url: None,
            next: None,
            stale_after_secs: None,
            seen_at_ms: 0,
        });
        not_newer(&path, bot.version)?;
        Ok(bot)
    }

    fn seen(&self, id: &BotId, mut bot: Bot, now_ms: u64) -> io::Result<Bot> {
        bot.version = FILE_VERSION;
        bot.seen_at_ms = now_ms;
        self.write(id, &self.dir_of(id).join(BOT_FILE), &bot)?;
        Ok(bot)
    }

    fn messages_to_change(&self, id: &BotId) -> io::Result<MessagesFile> {
        let path = self.dir_of(id).join(MESSAGES_FILE);
        let Some(file) = read::<Messages>(&path)? else {
            return Ok(MessagesFile::default());
        };
        not_newer(&path, file.version)?;
        Ok(read(&path)?.unwrap_or_default())
    }

    /// `about` is the message that this write is for, by its id.
    fn keep(
        &self,
        id: &BotId,
        mut messages: Vec<Message>,
        last_seq: u64,
        about: u64,
        now_ms: u64,
    ) -> io::Result<()> {
        prune(&mut messages, about, now_ms)?;
        let file = MessagesFile {
            version: FILE_VERSION,
            last_seq,
            messages,
        };
        self.write(id, &self.dir_of(id).join(MESSAGES_FILE), &file)
    }

    fn write(&self, id: &BotId, path: &Path, file: &impl Serialize) -> io::Result<()> {
        let dir = self.dir_of(id);
        private_dir(&dir)?;
        write_atomic_durable(path, &serde_json::to_vec(file)?)?;
        // The new name of the file is in the directory. Without this one a bot
        // that was told its message is kept could lose it with the power.
        sync_dir(&dir)
    }

    /// Waits for the turn to change anything here. It ends as what is returned is
    /// dropped, or with the process.
    fn turn(&self) -> io::Result<File> {
        private_dir(&self.dir)?;
        let mut open = OpenOptions::new();
        open.create(true).truncate(false).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            open.mode(0o600);
        }
        let lock = open.open(self.dir.join(".lock"))?;
        let until = Instant::now() + LOCK_WAIT;
        loop {
            match lock.try_lock() {
                Ok(()) => return Ok(lock),
                Err(TryLockError::WouldBlock) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "another `tty7 bot` has been writing to {} for {} seconds",
                            self.dir.display(),
                            LOCK_WAIT.as_secs()
                        ),
                    ));
                }
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
    }
}

/// Leaves out what is too old or too much. What is open stays, and so does the
/// message with the id `about`: the caller has just been told that it is kept.
fn prune(messages: &mut Vec<Message>, about: u64, now_ms: u64) -> io::Result<()> {
    let keep_for = KEEP_FOR.as_millis() as u64;
    let stays = |m: &Message| m.is_open() || m.id == about;
    messages.retain(|m| {
        // One that was open for a year is not old as it ends.
        let last = m.at_ms.max(m.done_at_ms.unwrap_or(0));
        stays(m) || now_ms.saturating_sub(last) <= keep_for
    });
    let mut count = messages.len();
    let mut bytes = 0;
    let mut sizes = Vec::with_capacity(count);
    for m in messages.iter() {
        let size = serde_json::to_vec(m)?.len() + 1;
        bytes += size;
        sizes.push(size);
    }
    let mut sizes = sizes.into_iter();
    messages.retain(|m| {
        let size = sizes.next().unwrap_or_default();
        let fits = count <= MAX_MESSAGES && bytes <= MAX_MESSAGES_BYTES;
        if fits || stays(m) {
            return true;
        }
        count -= 1;
        bytes -= size;
        false
    });
    Ok(())
}

impl Said {
    fn checked(self) -> io::Result<Said> {
        if !self.options.is_empty() && self.kind != MessageKind::Ask {
            return Err(refused(format!(
                "only a question has options, and this is a '{}'",
                self.kind.as_str()
            )));
        }
        if self.options.len() > MAX_OPTIONS {
            return Err(refused(format!(
                "{} options are too many: {MAX_OPTIONS} at most",
                self.options.len()
            )));
        }
        let mut options: Vec<String> = Vec::with_capacity(self.options.len());
        for option in &self.options {
            let option = line("an option", option, MAX_OPTION_CHARS)?;
            if option.is_empty() {
                return Err(refused("an option is empty"));
            }
            if options.contains(&option) {
                return Err(refused(format!("the option '{option}' is there twice")));
            }
            options.push(option);
        }
        let text = block("the text", &self.text, MAX_TEXT_BYTES)?;
        if text.is_empty() {
            return Err(refused("the text is empty"));
        }
        match &self.key {
            Some(key) => check_key(key)?,
            None if self.kind.stays_open() => {
                return Err(refused(format!(
                    "a message of the kind '{}' needs a key: it stays open until it is ended by \
                     its key",
                    self.kind.as_str()
                )));
            }
            None => {}
        }
        let because = self
            .because
            .map(|text| block("the reason", &text, MAX_BECAUSE_BYTES))
            .transpose()?
            .filter(|text| !text.is_empty());
        Ok(Said {
            kind: self.kind,
            key: self.key,
            text,
            options,
            because,
        })
    }
}

fn check_key(key: &str) -> io::Result<()> {
    match key.is_empty() || key.len() > MAX_KEY_BYTES || key.chars().any(char::is_control) {
        true => Err(refused(format!(
            "a key is 1 to {MAX_KEY_BYTES} bytes on one line"
        ))),
        false => Ok(()),
    }
}

impl StateChange {
    fn checked(self) -> io::Result<StateChange> {
        let line_of = |what: &str, text: Option<String>, max: usize| {
            text.map(|text| line(what, &text, max)).transpose()
        };
        let url = self.url.map(|url| url.trim().to_string());
        if let Some(url) = &url
            && !url.is_empty()
            && !is_web_address(url)
        {
            return Err(refused(format!(
                "'{url}' is not a web address: http:// or https://, up to {MAX_URL_BYTES} bytes"
            )));
        }
        if let Some(limit) = self.stale_after
            && !limit.is_zero()
            && limit < MIN_STALE_AFTER
        {
            return Err(refused(format!(
                "a bot cannot count as lost after less than {} seconds",
                MIN_STALE_AFTER.as_secs()
            )));
        }
        Ok(StateChange {
            name: line_of("the name", self.name, MAX_NAME_CHARS)?,
            next: line_of("what is next", self.next, MAX_NEXT_CHARS)?,
            url,
            stale_after: self.stale_after,
        })
    }
}

/// Whether this can be opened in a browser. Nothing else may be: a click on it
/// hands it to the system, which starts a program for most other schemes.
pub fn is_web_address(url: &str) -> bool {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    rest.is_some_and(|rest| !rest.is_empty())
        && url.len() <= MAX_URL_BYTES
        && !url.contains(|c: char| c.is_whitespace() || c.is_control())
}

/// One line of text as it is kept: what has more is run together.
fn line(what: &str, text: &str, max_chars: usize) -> io::Result<String> {
    let text = plain(text);
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.chars().count() {
        n if n > max_chars => Err(refused(format!(
            "{what} is {n} characters long: {max_chars} at most"
        ))),
        _ => Ok(text),
    }
}

/// Text as it is kept, over as many lines as it has.
fn block(what: &str, text: &str, max_bytes: usize) -> io::Result<String> {
    let text = plain(text);
    let text = text.trim_end().trim_start_matches('\n');
    match text.len() {
        n if n > max_bytes => Err(refused(format!(
            "{what} is {n} bytes long: {max_bytes} at most"
        ))),
        _ => Ok(text.to_string()),
    }
}

/// `text` without control characters, which have nothing to show. A bot that
/// passes on the output of a program may well have some, and losing the message
/// over them would be worse.
fn plain(text: &str) -> String {
    text.replace("\r\n", "\n")
        .chars()
        .map(|c| if c == '\r' { '\n' } else { c })
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

/// Why a call was not even tried. It would not be the next time either.
#[derive(Debug)]
struct Refused(String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

pub fn refused(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, Refused(why.into()))
}

/// Whether `e` is about what was asked for, and not about the disk. The kind
/// does not tell: a disk has errors of the same kinds.
pub fn is_refusal(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|why| why.is::<Refused>())
}

fn not_newer(path: &Path, version: u32) -> io::Result<()> {
    match version {
        ..=FILE_VERSION => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "{} was written by a newer tty7, and this one would lose part of it: update this \
                 one",
                path.display()
            ),
        )),
    }
}

fn read<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(named(path, e)),
    };
    parse(&bytes).map(Some).map_err(|e| named(path, e))
}

fn named(path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

/// Makes `dir`, for the user alone, and what it is in. One that is there keeps
/// its mode.
fn private_dir(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let parent = dir.parent().filter(|parent| *parent != Path::new(""));
    if let Some(parent) = parent {
        private_dir(parent)?;
    }
    #[cfg(unix)]
    let made = {
        use std::os::unix::fs::DirBuilderExt as _;
        DirBuilder::new().mode(0o700).create(dir)
    };
    #[cfg(not(unix))]
    let made = DirBuilder::new().create(dir);
    match made {
        Ok(()) => sync_dir(parent.unwrap_or(Path::new("."))).inspect_err(|_| {
            // Or the next call would find it, and take it for kept.
            let _ = std::fs::remove_dir(dir);
        }),
        // Another bot was faster.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
        Err(e) => Err(e),
    }
}

/// Has the disk keep the names in `dir` as they are now, where there is a way to
/// ask for that: Windows has none, nor have some network file systems.
fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    match File::open(dir)?.sync_all() {
        Err(e)
            if !matches!(
                e.kind(),
                io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
            ) =>
        {
            return Err(e);
        }
        _ => {}
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 24 * 60 * 60 * 1000;
    const NOW: u64 = 1_800_000_000_000;

    fn store() -> (tempfile::TempDir, Store, BotId) {
        let dir = tempfile::tempdir().expect("a directory");
        let store = Store::new(dir.path());
        (dir, store, "invoice".parse().expect("an id"))
    }

    fn said(kind: MessageKind, key: Option<&str>, text: &str) -> Said {
        Said {
            kind,
            key: key.map(str::to_string),
            text: text.to_string(),
            options: Vec::new(),
            because: None,
        }
    }

    fn tell(text: &str) -> Said {
        said(MessageKind::Tell, None, text)
    }

    #[test]
    fn an_id_is_a_name_every_disk_takes() {
        for good in ["invoice", "a", "7", "my-bot_2", "console", "com", "com10"] {
            assert!(good.parse::<BotId>().is_ok(), "{good}");
        }
        let long = "a".repeat(MAX_ID_BYTES + 1);
        for bad in [
            "", "Invoice", "-a", "_a", ".", "..", "a/b", "a\\b", "a.b", "a b", "发票", "con",
            "nul", "com1", "lpt9", &long,
        ] {
            assert!(bad.parse::<BotId>().is_err(), "{bad}");
        }
    }

    #[test]
    fn what_was_said_is_there_for_the_next_process() {
        let (dir, store, id) = store();
        let ask = Said {
            options: vec!["Stopped".into(), " On its\nway ".into()],
            because: Some("the daily check\n".into()),
            ..said(MessageKind::Ask, Some("ask:7"), "Three are missing.\n")
        };
        let (message, filed) = store.say(&id, ask, NOW).expect("filed");
        assert_eq!(filed, Filed::New);
        assert_eq!(message.text, "Three are missing.");
        assert_eq!(message.options, ["Stopped", "On its way"]);
        assert_eq!(message.because.as_deref(), Some("the daily check"));

        let again = Store::new(dir.path());
        assert_eq!(again.messages(&id).expect("read"), [message]);
        let bots = again.bots().expect("listed");
        assert_eq!(bots.len(), 1);
        assert_eq!(bots[0].0, id);
        let bot = bots[0].1.as_ref().expect("readable");
        assert_eq!(bot.seen_at_ms, NOW, "a report is a sign of life");
        assert_eq!(bot.name_or(&id), "invoice");
    }

    #[test]
    fn saying_it_twice_with_one_key_is_saying_it_once() {
        let (_dir, store, id) = store();
        let ask = || said(MessageKind::Ask, Some("k"), "Missing?");
        let (first, _) = store.say(&id, ask(), NOW).expect("filed");
        store.say(&id, tell("something else"), NOW + 1).expect("ok");

        let (again, filed) = store.say(&id, ask(), NOW + 5).expect("filed");
        assert_eq!((&again, filed), (&first, Filed::Unchanged));
        let bot = store.bot(&id).expect("read").expect("there");
        assert_eq!(bot.seen_at_ms, NOW + 5, "still a sign of life");

        let changed = said(MessageKind::Ask, Some("k"), "Still missing?");
        let (changed, filed) = store.say(&id, changed, NOW + 6).expect("filed");
        assert_eq!(filed, Filed::Changed);
        assert_eq!(changed.id, first.id, "it is the same message");
        assert!(changed.seq > first.seq, "but there is something to read");
        let texts: Vec<_> = store.messages(&id).expect("read");
        let texts: Vec<_> = texts.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(texts, ["something else", "Still missing?"]);
    }

    #[test]
    fn a_key_is_free_again_once_its_message_is_done() {
        let (_dir, store, id) = store();
        let down = || said(MessageKind::Problem, Some("mail"), "No mail");
        let (first, _) = store.say(&id, down(), NOW).expect("filed");
        assert!(first.is_open());
        let (done, filed) = store
            .done(&id, "mail", Some("It is back".into()), NOW + 1)
            .expect("done");
        assert_eq!(filed, Filed::Changed);
        assert!(!done.is_open());
        assert_eq!(done.seq, first.seq, "an end is nothing new to read");
        assert_eq!(done.outcome.as_deref(), Some("It is back"));
        let (_, filed) = store
            .done(&id, "mail", Some("It is back".into()), NOW + 2)
            .expect("done");
        assert_eq!(filed, Filed::Unchanged);

        let (second, filed) = store.say(&id, down(), NOW + 3).expect("filed");
        assert_eq!(filed, Filed::New, "it broke a second time");
        assert_ne!(second.id, first.id);
        assert_eq!(store.messages(&id).expect("read").len(), 2);

        store.done(&id, "mail", None, NOW + 4).expect("done");
        let open = store.messages(&id).expect("read");
        assert!(open.iter().all(|m| !m.is_open()), "the later one was meant");
        let e = store.done(&id, "other", None, NOW).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(is_refusal(&e));
    }

    #[test]
    fn the_order_holds_when_the_clock_is_set_back() {
        let (_dir, store, id) = store();
        let (first, _) = store.say(&id, tell("one"), NOW).expect("filed");
        let (second, _) = store.say(&id, tell("two"), NOW).expect("filed");
        let (third, _) = store.say(&id, tell("three"), NOW - DAY).expect("filed");
        assert!(first.seq < second.seq && second.seq < third.seq);
        assert_eq!(third.at_ms, NOW - DAY);
        store.remove(&id).expect("removed");
        let (back, _) = store.say(&id, tell("back"), NOW + DAY).expect("filed");
        assert!(back.seq > third.seq, "above what was read of it before");
    }

    #[test]
    fn a_state_changes_what_it_names_and_nothing_else() {
        let (_dir, store, id) = store();
        let change = StateChange {
            name: Some("发票".into()),
            url: Some("http://localhost:8722/".into()),
            next: Some("Apple on the 30th".into()),
            stale_after: Some(Duration::from_secs(90 * 60)),
        };
        store.state(&id, change, NOW).expect("written");
        let bot = store
            .state(&id, StateChange::default(), NOW + 1000)
            .expect("written");
        assert_eq!(bot.name_or(&id), "发票");
        assert_eq!(bot.url.as_deref(), Some("http://localhost:8722/"));
        assert_eq!(bot.next.as_deref(), Some("Apple on the 30th"));
        assert_eq!(bot.seen_at_ms, NOW + 1000);
        assert!(!bot.is_overdue(NOW + 1000 + 90 * 60 * 1000));
        assert!(bot.is_overdue(NOW + 1001 + 90 * 60 * 1000));

        let gone = StateChange {
            next: Some(String::new()),
            stale_after: Some(Duration::ZERO),
            ..StateChange::default()
        };
        let bot = store.state(&id, gone, NOW).expect("written");
        assert_eq!(bot.next, None);
        assert!(!bot.is_overdue(NOW + 1000 * DAY));
        assert!(bot.url.is_some());
    }

    #[test]
    fn what_cannot_be_shown_is_refused_with_nothing_written() {
        let (_dir, store, id) = store();
        let options = |kind, options: &[&str]| Said {
            options: options.iter().map(|o| o.to_string()).collect(),
            ..said(kind, Some("k"), "text")
        };
        for bad in [
            tell(" \n\u{7}"),
            tell(&"a".repeat(MAX_TEXT_BYTES + 1)),
            said(MessageKind::Tell, Some(""), "text"),
            said(MessageKind::Tell, Some("a\nb"), "text"),
            // Nothing could ever end one of these.
            said(MessageKind::Ask, None, "text"),
            said(MessageKind::Problem, None, "text"),
            options(MessageKind::Tell, &["yes"]),
            options(MessageKind::Ask, &["yes", ""]),
            options(MessageKind::Ask, &["yes", "yes "]),
            options(MessageKind::Ask, &["1", "2", "3", "4", "5", "6", "7"]),
            options(MessageKind::Ask, &[&"长".repeat(MAX_OPTION_CHARS + 1)]),
        ] {
            let e = store.say(&id, bad.clone(), NOW).unwrap_err();
            assert!(is_refusal(&e), "{bad:?}: {e}");
        }
        assert!(is_refusal(&store.done(&id, "a\nb", None, NOW).unwrap_err()));
        for url in [
            "file:///etc/passwd",
            "javascript:x",
            "https://",
            "http://a b",
        ] {
            let change = StateChange {
                url: Some(url.into()),
                ..StateChange::default()
            };
            let e = store.state(&id, change, NOW).unwrap_err();
            assert!(is_refusal(&e), "{url}: {e}");
        }
        assert!(!store.remove(&id).expect("nothing to remove"));
        assert!(!store.dir.exists(), "not even a place for bots was made");
    }

    #[test]
    fn a_stray_control_character_does_not_cost_the_message() {
        let (_dir, store, id) = store();
        let (m, _) = store
            .say(&id, tell("one\r\ntwo\u{1b}[31m\tthree\0"), NOW)
            .expect("filed");
        assert_eq!(m.text, "one\ntwo[31m\tthree");
    }

    #[test]
    fn the_oldest_go_and_what_is_open_stays() {
        let (_dir, store, id) = store();
        let ask = said(MessageKind::Ask, Some("old"), "Still there?");
        store.say(&id, ask, NOW).expect("filed");
        store.say(&id, tell("old news"), NOW).expect("filed");
        let later = NOW + KEEP_FOR.as_millis() as u64 + 1;
        store.say(&id, tell("new"), later).expect("filed");
        let texts = |messages: &[Message]| -> Vec<String> {
            messages.iter().map(|m| m.text.clone()).collect()
        };
        let kept = store.messages(&id).expect("read");
        assert_eq!(texts(&kept), ["Still there?", "new"]);

        let mut many = kept;
        for n in 0..MAX_MESSAGES as u64 + 10 {
            let mut m = many[1].clone();
            m.seq += n + 1;
            m.id = m.seq;
            m.text = n.to_string();
            many.push(m);
        }
        let about = many[5].id;
        prune(&mut many, about, later).expect("pruned");
        assert_eq!(many.len(), MAX_MESSAGES);
        assert_eq!(many[0].text, "Still there?");
        assert_eq!(many[1].id, about, "the one that was just written");
        assert_eq!(many.last().expect("there").text, "509");

        for m in &mut many[1..] {
            m.text = "x".repeat(MAX_TEXT_BYTES);
        }
        let last = many.last().expect("there").seq;
        prune(&mut many, last, later).expect("pruned");
        let bytes = serde_json::to_vec(&many).expect("written").len();
        assert!(bytes <= MAX_MESSAGES_BYTES + 2, "{bytes}");
        assert!(many.len() > 100, "{} are left", many.len());
        assert_eq!(many[0].text, "Still there?");
        assert_eq!(many.last().expect("there").seq, last);
    }

    #[test]
    fn a_bot_cannot_leave_open_more_than_can_be_kept() {
        let (_dir, store, id) = store();
        let ask = |n: usize| said(MessageKind::Ask, Some(&n.to_string()), "?");
        for n in 0..MAX_OPEN {
            store.say(&id, ask(n), NOW).expect("filed");
        }
        assert!(store.say(&id, ask(MAX_OPEN), NOW).is_err());
        store.say(&id, tell("fine"), NOW).expect("filed");
        let other = said(MessageKind::Ask, Some("3"), "Something else?");
        store.say(&id, other, NOW).expect("no more than before");
        store.done(&id, "3", None, NOW).expect("done");
        store.say(&id, ask(MAX_OPEN), NOW).expect("there is room");
    }

    #[test]
    fn a_file_of_a_newer_build_is_read_and_not_written_over() {
        let (_dir, store, id) = store();
        store.say(&id, tell("one"), NOW).expect("filed");
        let path = store.dir_of(&id).join(MESSAGES_FILE);
        let newer = r#"{"version": 2, "wings": 2, "messages": [
            {"id": 1, "seq": 1, "at_ms": 1, "kind": "tell", "text": "hello", "mood": "fine"},
            {"id": 2, "seq": 2, "at_ms": 1, "kind": "sing", "text": "la"}
        ]}"#;
        std::fs::write(&path, newer).expect("written");
        let read = store.messages(&id).expect("read");
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].text, "hello");
        for e in [
            store.say(&id, tell("two"), NOW).map(drop).unwrap_err(),
            store.done(&id, "k", None, NOW).map(drop).unwrap_err(),
        ] {
            assert_eq!(e.kind(), io::ErrorKind::Unsupported, "{e}");
        }
        assert_eq!(std::fs::read_to_string(&path).expect("read"), newer);

        std::fs::remove_file(&path).expect("removed");
        let bot = store.dir_of(&id).join(BOT_FILE);
        std::fs::write(&bot, r#"{"version": 2, "seen_at_ms": 5}"#).expect("written");
        assert!(store.say(&id, tell("two"), NOW).is_err());
        assert!(!path.exists(), "nor was half of it filed");
    }

    #[test]
    fn a_damaged_file_is_not_taken_for_an_empty_one() {
        let (_dir, store, id) = store();
        store.say(&id, tell("one"), NOW).expect("filed");
        let path = store.dir_of(&id).join(MESSAGES_FILE);
        std::fs::write(&path, "{\"version\": 1, \"mess").expect("written");
        let e = store.say(&id, tell("two"), NOW).map(drop).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(e.to_string().contains(MESSAGES_FILE), "{e}");

        // Of these, a reader shows what it can.
        for damaged in [
            r#"{"version": 1, "last_seq": 2, "messages": [
                {"id": 1, "seq": 1, "at_ms": 1, "kind": "tell", "text": "hello"},
                {"id": 2, "seq": 2, "at_ms": 1, "kind": "ask", "text": 7}]}"#,
            r#"{"version": 1, "last_seq": 2}"#,
        ] {
            std::fs::write(&path, damaged).expect("written");
            store.messages(&id).expect("read");
            let e = store.say(&id, tell("two"), NOW).map(drop).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
            assert!(!is_refusal(&e), "it can be mended");
            let now = std::fs::read_to_string(&path).expect("read");
            assert_eq!(now, damaged);
        }
    }

    #[test]
    fn one_that_was_open_for_long_is_kept_as_it_ends() {
        let (_dir, store, id) = store();
        let down = said(MessageKind::Problem, Some("mail"), "No mail");
        store.say(&id, down, NOW).expect("filed");
        let later = NOW + 2 * KEEP_FOR.as_millis() as u64;
        let end = Some("It is back".to_string());
        store.done(&id, "mail", end, later).expect("done");
        store.say(&id, tell("fine"), later + DAY).expect("filed");
        let kept = store.messages(&id).expect("read");
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].outcome.as_deref(), Some("It is back"));

        let much_later = later + 2 * KEEP_FOR.as_millis() as u64;
        store.say(&id, tell("x"), much_later).expect("filed");
        assert_eq!(store.messages(&id).expect("read").len(), 1);
    }

    /// The user has read as far as a `seq`. Whatever comes after goes on above.
    #[test]
    fn a_seq_is_not_given_twice_though_the_clock_goes_back() {
        let (_dir, store, id) = store();
        store
            .say(&id, said(MessageKind::Ask, Some("k"), "a"), NOW)
            .expect("filed");
        let (highest, _) = store.say(&id, tell("b"), NOW).expect("filed");
        let later = NOW + 2 * KEEP_FOR.as_millis() as u64;
        store.done(&id, "k", None, later).expect("done");
        let kept = store.messages(&id).expect("read");
        assert_eq!(kept.len(), 1, "the one with the highest is gone");

        let (next, _) = store.say(&id, tell("c"), NOW).expect("filed");
        assert!(next.seq > highest.seq, "{} {}", next.seq, highest.seq);
    }

    #[test]
    fn many_at_once_lose_nothing() {
        let (dir, _, id) = store();
        std::thread::scope(|scope| {
            for t in 0..4 {
                let (dir, id) = (dir.path(), &id);
                scope.spawn(move || {
                    let store = Store::new(dir);
                    for n in 0..10 {
                        let text = format!("{t}/{n}");
                        store.say(id, tell(&text), NOW).expect("filed");
                    }
                });
            }
        });
        let messages = Store::new(dir.path()).messages(&id).expect("read");
        assert!(messages.is_sorted_by(|a, b| a.seq < b.seq));
        let mut texts: Vec<String> = messages.into_iter().map(|m| m.text).collect();
        texts.sort();
        let mut all: Vec<String> = (0..40).map(|i| format!("{}/{}", i / 10, i % 10)).collect();
        all.sort();
        assert_eq!(texts, all);
    }

    #[cfg(unix)]
    #[test]
    fn nobody_else_can_read_it() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_dir, store, id) = store();
        store.say(&id, tell("one"), NOW).expect("filed");
        let mode = |path: &Path| {
            let md = std::fs::metadata(path).expect("there");
            md.permissions().mode() & 0o777
        };
        let dir = store.dir_of(&id);
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(dir.parent().expect("a parent")), 0o700);
        for file in [BOT_FILE, MESSAGES_FILE] {
            assert_eq!(mode(&dir.join(file)), 0o600, "{file}");
        }
    }

    #[test]
    fn a_bot_that_was_removed_is_gone() {
        let (_dir, store, id) = store();
        assert!(!store.remove(&id).expect("nothing to remove"));
        store.say(&id, tell("one"), NOW).expect("filed");
        assert!(store.remove(&id).expect("removed"));
        assert!(store.bots().expect("listed").is_empty());
        assert!(store.messages(&id).expect("read").is_empty());
    }
}
