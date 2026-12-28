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
//!   messages.json  what it said, and what it has taken of what the user said
//!   inbox/         what the user said and it has not taken yet, a file for each
//!   read.json      how far the user has read
//! ```
//!
//! No server is asked for any of it, so a bot can report while there is none,
//! and an app reads a remote machine's bots with the file requests that every
//! server knows. Each file has one side that writes it: the first two are the
//! bot's, by way of `tty7 bot`, and the others are the app's. A file is replaced
//! as a whole, so whoever reads it needs no lock.
//!
//! What the user says is a file of its own each time, so that no two computers
//! write the same one. The bot removes it once it has taken it.

use std::collections::hash_map::RandomState;
use std::fmt;
use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
use std::hash::{BuildHasher as _, Hasher as _};
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::core::config::write_atomic_durable;
use crate::core::newer;
use crate::core::regular_file;

/// The directory of all bots, under the config directory.
pub const BOTS_DIR: &str = "bots";
pub const BOT_FILE: &str = "bot.json";
pub const MESSAGES_FILE: &str = "messages.json";
pub const READ_FILE: &str = "read.json";
pub const INBOX_DIR: &str = "inbox";

/// The version of the files. One that adds anything to them raises it, since a
/// build from before would leave that out when it writes the file anew. So a
/// build does not write over a higher one, and reads from it what it knows.
pub const FILE_VERSION: u32 = 2;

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
pub const MAX_FACTS: usize = 12;
pub const MAX_FACT_LABEL_CHARS: usize = 40;
pub const MAX_FACT_VALUE_CHARS: usize = 200;
pub const MAX_ADVICE_BYTES: usize = 4 * 1024;
pub const MAX_REF_BYTES: usize = 200;
pub const MAX_RULES: usize = 50;
pub const MAX_RULE_CHARS: usize = 200;
pub const MAX_QUOTE_CHARS: usize = 500;

/// How much of what the user said waits for one bot at a time. One that does not
/// take any of it is not there to take more.
pub const MAX_WAITING: usize = 100;
/// How large a file in an inbox may be.
pub const MAX_INPUT_BYTES: u64 = 64 * 1024;

/// How many messages are kept, and how much of them, and as many again of what
/// the user said. Beyond either, or once one is older than [`KEEP_FOR`], the
/// oldest go. One that is open stays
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
    /// Whether it asks for what the user says. There is no way to say anything to
    /// one that does not.
    #[serde(default)]
    pub listens: bool,
    /// Whether it holds back for now, as the user has asked it to. `None` of one
    /// that cannot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
    /// What it goes by, for the user to look over.
    #[serde(
        default,
        deserialize_with = "newer::items",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub rules: Vec<Rule>,
}

/// Something the bot goes by because the user has said so.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    /// The bot's own name for it.
    pub key: String,
    pub text: String,
    /// The words of the user that it comes from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    /// When the user said them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<u64>,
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

/// A line of a message that says what is so, by its label.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fact {
    pub label: String,
    pub value: String,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub facts: Vec<Fact>,
    /// What the bot makes of them, set apart from what is so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice: Option<String>,
    /// The answers that the bot suggests.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// What made it say this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub because: Option<String>,
    /// What the message is about, as the bot tells one state of it from another.
    /// It comes back with the answer, so that the bot knows what the user had
    /// before them.
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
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
    /// What the bot has taken, in the order it did.
    #[serde(default, deserialize_with = "newer::items")]
    pub taken: Vec<Input>,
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
    #[serde(default)]
    taken: Vec<Input>,
}

/// Something the user has said to a bot, or done about it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Input {
    /// `inbox/<id>.json` is where it waits. No other one has it, on whatever
    /// computer the user was.
    #[serde(default)]
    pub id: String,
    /// By the clock of the computer that the user was at.
    pub at_ms: u64,
    /// The highest [`Message::seq`] that was there as the user said it, so that
    /// the two stay in order whatever the clocks of the two machines say.
    #[serde(default)]
    pub after: u64,
    /// When the bot has taken it, by the clock of its machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken_at_ms: Option<u64>,
    #[serde(flatten)]
    pub what: What,
}

/// What was said on either side, in the order it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry<'a> {
    Bot(&'a Message),
    User(&'a Input),
}

/// `messages` are in the order of their `seq`.
pub fn conversation<'a>(
    messages: &'a [Message],
    inputs: impl IntoIterator<Item = &'a Input>,
) -> Vec<Entry<'a>> {
    let mut inputs: Vec<&Input> = inputs.into_iter().collect();
    inputs.sort_by_key(|input| (input.after, input.at_ms));
    let mut inputs = inputs.into_iter().peekable();
    let mut entries = Vec::with_capacity(messages.len() + inputs.len());
    for message in messages {
        while let Some(input) = inputs.next_if(|input| input.after < message.seq) {
            entries.push(Entry::User(input));
        }
        entries.push(Entry::Bot(message));
    }
    entries.extend(inputs.map(Entry::User));
    entries
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum What {
    /// In their own words, about nothing in particular.
    Say {
        text: String,
    },
    /// To a question. Either one of its options, word for word, or `text`.
    Answer {
        key: String,
        /// The [`Message::seq`] of the question, as the user saw it.
        seq: u64,
        /// The first line of it, to show: the bot can replace the question.
        #[serde(default)]
        asked: String,
        /// That of the question.
        #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
        reference: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        option: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// Hold back until told to go on.
    Pause,
    Resume,
    /// Do not go by this rule any more.
    Forget {
        rule: String,
        /// What it said, to show once it is gone.
        #[serde(default)]
        text: String,
    },
}

/// `inbox/<id>.json`
#[derive(Serialize, Deserialize)]
struct InputFile {
    version: u32,
    #[serde(flatten)]
    input: Input,
}

impl Input {
    pub fn new(what: What, after: u64, at_ms: u64) -> Input {
        // Two computers can write in the same millisecond.
        let random = RandomState::new().build_hasher().finish();
        Input {
            id: format!("{at_ms}-{random:016x}"),
            at_ms,
            after,
            taken_at_ms: None,
            what,
        }
    }

    pub fn file_name(&self) -> String {
        format!("{}.json", self.id)
    }

    /// Which input is in a file of this name, if any.
    pub fn id_of_file(name: &str) -> Option<&str> {
        name.strip_suffix(".json").filter(|id| is_input_id(id))
    }

    pub fn to_file(&self) -> io::Result<Vec<u8>> {
        let file = InputFile {
            version: FILE_VERSION,
            input: self.clone(),
        };
        Ok(serde_json::to_vec(&file)?)
    }

    /// The input `id`, from what is in its file.
    pub fn from_file(id: &str, bytes: &[u8]) -> io::Result<Input> {
        let file: InputFile = parse(bytes)?;
        Ok(Input {
            id: id.to_string(),
            taken_at_ms: None,
            ..file.input
        })
    }

    /// Whether it is an answer to `message` as it stands.
    pub fn answers(&self, message: &Message) -> bool {
        matches!(&self.what, What::Answer { key, seq, .. }
            if *seq == message.seq && message.key.as_ref() == Some(key))
    }
}

fn is_input_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// `text` as the user can say it to a bot. `Err` says how long it may be.
pub fn said_by_user(text: &str) -> io::Result<String> {
    block("this", text, MAX_TEXT_BYTES)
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
    pub facts: Vec<Fact>,
    pub advice: Option<String>,
    pub options: Vec<String>,
    pub because: Option<String>,
    pub reference: Option<String>,
}

/// What is new about the bot itself. What is `None` stays as it is, and an empty
/// text takes away what was there.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StateChange {
    pub name: Option<String>,
    pub url: Option<String>,
    pub next: Option<String>,
    pub stale_after: Option<Duration>,
    pub paused: Option<bool>,
    /// All of them.
    pub rules: Option<Vec<Rule>>,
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

    pub fn messages(&self, id: &BotId) -> io::Result<Messages> {
        let file: Option<Messages> = read(&self.dir_of(id).join(MESSAGES_FILE))?;
        Ok(file.unwrap_or_default())
    }

    /// What the user has said to the bot and it has not taken yet, the first
    /// first, and how many files there are besides that this build cannot read.
    pub fn waiting(&self, id: &BotId) -> io::Result<(Vec<Input>, usize)> {
        let inbox = self.dir_of(id).join(INBOX_DIR);
        let entries = match std::fs::read_dir(&inbox) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
            Err(e) => return Err(named(&inbox, e)),
        };
        let mut waiting = Vec::new();
        let mut unread = 0;
        for entry in entries {
            let name = entry?.file_name();
            let Some(input) = name.to_str().and_then(Input::id_of_file) else {
                continue;
            };
            match read_input(&inbox, input) {
                Ok(Some(input)) => waiting.push(input),
                // Another process of the bot has just taken it.
                Ok(None) => {}
                Err(e) if e.kind() == io::ErrorKind::InvalidData => unread += 1,
                Err(e) => return Err(e),
            }
        }
        if !waiting.is_empty() {
            // An app that was not told that its file has arrived writes it again,
            // and the bot may have taken it in between.
            let taken = self.messages(id)?.taken;
            waiting.retain(|input| {
                let again = taken.iter().any(|was| was.id == input.id);
                if again {
                    let _ = std::fs::remove_file(inbox.join(input.file_name()));
                }
                !again
            });
        }
        waiting.sort_by(|a, b| (a.at_ms, &a.id).cmp(&(b.at_ms, &b.id)));
        Ok((waiting, unread))
    }

    /// Notes that the bot asks for what the user says. That is no word from it,
    /// unless it is the first there is: a helper of it may go on asking when the
    /// bot itself is dead.
    pub fn listen(&self, id: &BotId, now_ms: u64) -> io::Result<()> {
        self.note_listening(id, now_ms, true)
    }

    /// [`Self::listen`] once more, for one that has been listening for a while. A
    /// bot that was forgotten since stays that, until it reports again.
    pub fn go_on_listening(&self, id: &BotId, now_ms: u64) -> io::Result<()> {
        self.note_listening(id, now_ms, false)
    }

    fn note_listening(&self, id: &BotId, now_ms: u64, first: bool) -> io::Result<()> {
        let inbox = self.dir_of(id).join(INBOX_DIR);
        let settled = |bot: Option<Bot>| match bot {
            Some(bot) => bot.listens && inbox.is_dir(),
            None => !first,
        };
        if settled(self.bot(id)?) {
            return Ok(());
        }
        let _turn = self.turn()?;
        // It may have been forgotten just now.
        if settled(self.bot(id)?) {
            return Ok(());
        }
        let mut bot = self.bot_to_change(id)?;
        private_dir(&inbox)?;
        bot.listens = true;
        let seen_at_ms = match bot.seen_at_ms {
            0 => now_ms,
            before => before,
        };
        self.seen(id, bot, seen_at_ms).map(|_| ())
    }

    /// The bot has taken these for good. `Ok` has how many of them it had not
    /// taken before.
    pub fn take(&self, id: &BotId, inputs: &[String], now_ms: u64) -> io::Result<usize> {
        let inbox = self.dir_of(id).join(INBOX_DIR);
        if let Some(input) = inputs.iter().find(|input| !is_input_id(input)) {
            return Err(refused(format!("'{input}' is not the id of an input")));
        }
        if !self.dir_of(id).try_exists()? {
            return Err(refused(format!("there is no bot '{id}'")));
        }
        let _turn = self.turn()?;
        let bot = self.bot_to_change(id)?;
        let mut file = self.messages_to_change(id)?;
        let mut new = Vec::new();
        for input in inputs {
            let known = |taken: &[Input]| taken.iter().any(|was| was.id == *input);
            if known(&file.taken) || known(&new) {
                continue;
            }
            match read_input(&inbox, input)? {
                Some(input) => new.push(Input {
                    taken_at_ms: Some(now_ms),
                    ..input
                }),
                None => {
                    return Err(refused(format!("{id} has no input '{input}'")));
                }
            }
        }
        let count = new.len();
        self.seen(id, bot, now_ms)?;
        if count > 0 {
            file.taken.extend(new);
            self.keep(id, file, None, now_ms)?;
        }
        // Last: until it is kept as taken, it has to wait there.
        for input in inputs {
            match std::fs::remove_file(inbox.join(format!("{input}.json"))) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(named(&inbox, e)),
                _ => {}
            }
        }
        Ok(count)
    }

    /// Files what the bot says. With the key of a message that is there already
    /// and is not done, that one is replaced: a bot that starts over and says the
    /// same thing again has said it once.
    pub fn say(&self, id: &BotId, said: Said, now_ms: u64) -> io::Result<(Message, Filed)> {
        let said = said.checked()?;
        let _turn = self.turn()?;
        let bot = self.bot_to_change(id)?;
        let mut file = self.messages_to_change(id)?;
        let messages = &mut file.messages;
        let there = said.key.as_deref().and_then(|key| {
            messages
                .iter()
                .rposition(|m| m.key.as_deref() == Some(key) && m.done_at_ms.is_none())
        });
        if let Some(m) = there.map(|i| &messages[i])
            && m.kind == said.kind
            && m.text == said.text
            && m.facts == said.facts
            && m.advice == said.advice
            && m.options == said.options
            && m.because == said.because
            && m.reference == said.reference
        {
            let m = m.clone();
            self.seen(id, bot, now_ms)?;
            return Ok((m, Filed::Unchanged));
        }
        // By the clock, so that a bot that was removed and comes back goes on
        // above what the user has read of it. Never by the clock alone: that one
        // can be set back.
        let seq = now_ms.max(file.last_seq + 1);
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
            facts: said.facts,
            advice: said.advice,
            options: said.options,
            because: said.because,
            reference: said.reference,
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
        file.last_seq = seq;
        self.keep(id, file, Some(message.id), now_ms)?;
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
        let mut file = self.messages_to_change(id)?;
        let Some(message) = file
            .messages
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
        self.keep(id, file, Some(message.id), now_ms)?;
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
        if change.paused.is_some() {
            bot.paused = change.paused;
        }
        if let Some(rules) = change.rules {
            bot.rules = rules;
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
            listens: false,
            paused: None,
            rules: Vec::new(),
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
        mut file: MessagesFile,
        about: Option<u64>,
        now_ms: u64,
    ) -> io::Result<()> {
        file.version = FILE_VERSION;
        prune_messages(&mut file.messages, about, now_ms)?;
        let taken_at = |input: &Input| input.taken_at_ms.unwrap_or(input.at_ms);
        // Without its answer, a question that is open still would be asked anew.
        let open: Vec<&Message> = file.messages.iter().filter(|m| m.is_open()).collect();
        let stays = |input: &Input| open.iter().any(|m| input.answers(m));
        prune(&mut file.taken, stays, taken_at, now_ms)?;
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

/// What is open stays, and so does the message with the id `about`: the caller
/// has just been told that it is kept.
fn prune_messages(messages: &mut Vec<Message>, about: Option<u64>, now_ms: u64) -> io::Result<()> {
    prune(
        messages,
        |m| m.is_open() || Some(m.id) == about,
        // One that was open for a year is not old as it ends.
        |m| m.at_ms.max(m.done_at_ms.unwrap_or(0)),
        now_ms,
    )
}

/// Leaves out what is too old or too much, by the time that `last` has for it,
/// except for what `stays`.
fn prune<T: Serialize>(
    items: &mut Vec<T>,
    stays: impl Fn(&T) -> bool,
    last: impl Fn(&T) -> u64,
    now_ms: u64,
) -> io::Result<()> {
    let keep_for = KEEP_FOR.as_millis() as u64;
    items.retain(|item| stays(item) || now_ms.saturating_sub(last(item)) <= keep_for);
    let mut count = items.len();
    let mut bytes = 0;
    let mut sizes = Vec::with_capacity(count);
    for item in items.iter() {
        let size = serde_json::to_vec(item)?.len() + 1;
        bytes += size;
        sizes.push(size);
    }
    let mut sizes = sizes.into_iter();
    items.retain(|item| {
        let size = sizes.next().unwrap_or_default();
        let fits = count <= MAX_MESSAGES && bytes <= MAX_MESSAGES_BYTES;
        if fits || stays(item) {
            return true;
        }
        count -= 1;
        bytes -= size;
        false
    });
    Ok(())
}

/// The input `id`, unless it was taken by now.
fn read_input(inbox: &Path, id: &str) -> io::Result<Option<Input>> {
    let path = inbox.join(format!("{id}.json"));
    let bytes = match regular_file::read(&path, MAX_INPUT_BYTES) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            use io::ErrorKind::{FileTooLarge, InvalidData, InvalidInput, IsADirectory};
            // No app of ours has written that.
            let kind = match e.kind() {
                FileTooLarge | InvalidInput | IsADirectory => InvalidData,
                kind => kind,
            };
            return Err(named(&path, io::Error::new(kind, e)));
        }
    };
    Input::from_file(id, &bytes)
        .map(Some)
        .map_err(|e| named(&path, e))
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
        if self.facts.len() > MAX_FACTS {
            return Err(refused(format!(
                "{} facts are too many: {MAX_FACTS} at most",
                self.facts.len()
            )));
        }
        let mut facts = Vec::with_capacity(self.facts.len());
        for fact in &self.facts {
            let fact = Fact {
                label: line("the label of a fact", &fact.label, MAX_FACT_LABEL_CHARS)?,
                value: line("a fact", &fact.value, MAX_FACT_VALUE_CHARS)?,
            };
            if fact.label.is_empty() || fact.value.is_empty() {
                return Err(refused("a fact is a label and a value, and one is empty"));
            }
            facts.push(fact);
        }
        let optional = |what: &str, text: Option<String>, max: usize| {
            text.map(|text| block(what, &text, max))
                .transpose()
                .map(|text| text.filter(|text| !text.is_empty()))
        };
        if let Some(reference) = &self.reference
            && (reference.is_empty()
                || reference.len() > MAX_REF_BYTES
                || reference.chars().any(char::is_control))
        {
            return Err(refused(format!(
                "a ref is 1 to {MAX_REF_BYTES} bytes on one line"
            )));
        }
        Ok(Said {
            kind: self.kind,
            key: self.key,
            text,
            facts,
            advice: optional("the advice", self.advice, MAX_ADVICE_BYTES)?,
            options,
            because: optional("the reason", self.because, MAX_BECAUSE_BYTES)?,
            reference: self.reference,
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
            paused: self.paused,
            rules: self.rules.map(checked_rules).transpose()?,
        })
    }
}

fn checked_rules(rules: Vec<Rule>) -> io::Result<Vec<Rule>> {
    if rules.len() > MAX_RULES {
        return Err(refused(format!(
            "{} rules are too many: {MAX_RULES} at most",
            rules.len()
        )));
    }
    let mut checked: Vec<Rule> = Vec::with_capacity(rules.len());
    for rule in rules {
        check_key(&rule.key)?;
        if checked.iter().any(|other| other.key == rule.key) {
            return Err(refused(format!("the rule '{}' is there twice", rule.key)));
        }
        let text = line("a rule", &rule.text, MAX_RULE_CHARS)?;
        if text.is_empty() {
            return Err(refused(format!("the rule '{}' says nothing", rule.key)));
        }
        let quote = rule
            .quote
            .map(|quote| line("the quote of a rule", &quote, MAX_QUOTE_CHARS))
            .transpose()?
            .filter(|quote| !quote.is_empty());
        checked.push(Rule {
            key: rule.key,
            text,
            quote,
            at_ms: rule.at_ms,
        });
    }
    Ok(checked)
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
            facts: Vec::new(),
            advice: None,
            options: Vec::new(),
            because: None,
            reference: None,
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
        assert_eq!(again.messages(&id).expect("read").messages, [message]);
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
        let texts: Vec<_> = store.messages(&id).expect("read").messages;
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
        assert_eq!(store.messages(&id).expect("read").messages.len(), 2);

        store.done(&id, "mail", None, NOW + 4).expect("done");
        let open = store.messages(&id).expect("read").messages;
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
            ..StateChange::default()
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
        let kept = store.messages(&id).expect("read").messages;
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
        prune_messages(&mut many, Some(about), later).expect("pruned");
        assert_eq!(many.len(), MAX_MESSAGES);
        assert_eq!(many[0].text, "Still there?");
        assert_eq!(many[1].id, about, "the one that was just written");
        assert_eq!(many.last().expect("there").text, "509");

        for m in &mut many[1..] {
            m.text = "x".repeat(MAX_TEXT_BYTES);
        }
        let last = many.last().expect("there").seq;
        prune_messages(&mut many, Some(last), later).expect("pruned");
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
        let newer = r#"{"version": 3, "wings": 2, "messages": [
            {"id": 1, "seq": 1, "at_ms": 1, "kind": "tell", "text": "hello", "mood": "fine"},
            {"id": 2, "seq": 2, "at_ms": 1, "kind": "sing", "text": "la"}
        ]}"#;
        std::fs::write(&path, newer).expect("written");
        let read = store.messages(&id).expect("read").messages;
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
        std::fs::write(&bot, r#"{"version": 3, "seen_at_ms": 5}"#).expect("written");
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
            store.messages(&id).expect("read").messages;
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
        let kept = store.messages(&id).expect("read").messages;
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].outcome.as_deref(), Some("It is back"));

        let much_later = later + 2 * KEEP_FOR.as_millis() as u64;
        store.say(&id, tell("x"), much_later).expect("filed");
        assert_eq!(store.messages(&id).expect("read").messages.len(), 1);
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
        let kept = store.messages(&id).expect("read").messages;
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
        let messages = Store::new(dir.path()).messages(&id).expect("read").messages;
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
        assert!(store.messages(&id).expect("read").messages.is_empty());
    }

    /// What the app does, on whatever machine it is.
    fn put(store: &Store, id: &BotId, what: What, at_ms: u64) -> Input {
        let input = Input::new(what, 0, at_ms);
        let path = store.dir_of(id).join(INBOX_DIR).join(input.file_name());
        std::fs::write(path, input.to_file().expect("bytes")).expect("written");
        input
    }

    fn say(text: &str) -> What {
        What::Say { text: text.into() }
    }

    #[test]
    fn what_the_user_says_waits_until_the_bot_has_taken_it() {
        let (_dir, store, id) = store();
        store.listen(&id, NOW).expect("there from here on");
        let bot = store.bot(&id).expect("read").expect("there");
        assert!(bot.listens);
        assert_eq!(bot.seen_at_ms, NOW);
        assert_eq!(store.waiting(&id).expect("read"), (vec![], 0));

        let second = put(&store, &id, say("and this"), NOW + 2);
        let first = put(&store, &id, say("this"), NOW + 1);
        let inbox = store.dir_of(&id).join(INBOX_DIR);
        std::fs::write(inbox.join(".tty7-1.tmp"), "half of o").expect("written");
        let both = (vec![first.clone(), second.clone()], 0);
        assert_eq!(store.waiting(&id).expect("read"), both);
        assert_eq!(store.waiting(&id).expect("read"), both, "until it is taken");

        let take = |input: &Input| store.take(&id, std::slice::from_ref(&input.id), NOW + 9);
        assert_eq!(take(&first).expect("taken"), 1);
        assert_eq!(take(&first).expect("taken before"), 0);
        assert_eq!(store.waiting(&id).expect("read").0, [second.clone()]);
        let taken = store.messages(&id).expect("read").taken;
        let first = Input {
            taken_at_ms: Some(NOW + 9),
            ..first
        };
        assert_eq!(taken, std::slice::from_ref(&first));
        let bot = store.bot(&id).expect("read").expect("there");
        assert_eq!(bot.seen_at_ms, NOW + 9, "a sign of life");

        // The app was not told that the first one had arrived.
        std::fs::write(inbox.join(first.file_name()), first.to_file().unwrap()).unwrap();
        assert_eq!(store.waiting(&id).expect("read").0, [second.clone()]);
        assert!(!inbox.join(first.file_name()).exists());

        store.say(&id, tell("fine"), NOW + 10).expect("filed");
        let taken = store.messages(&id).expect("read").taken;
        assert_eq!(taken, [first], "it outlives what is said after it");
    }

    /// The user may have been at a computer whose clock is years off.
    #[test]
    fn what_was_taken_is_kept_by_the_clock_of_the_bot() {
        let (_dir, store, id) = store();
        store.listen(&id, NOW).expect("there");
        let input = put(&store, &id, say("this"), 5);
        for new in [1, 0] {
            let ids = std::slice::from_ref(&input.id);
            assert_eq!(store.take(&id, ids, NOW).expect("known"), new);
        }
        assert_eq!(store.messages(&id).expect("read").taken.len(), 1);
    }

    #[test]
    fn an_answer_comes_after_its_question_whatever_the_clocks_say() {
        let (_dir, store, id) = store();
        for text in ["one", "two", "three"] {
            store.say(&id, tell(text), NOW).expect("filed");
        }
        let messages = store.messages(&id).expect("read").messages;
        let inputs = [
            Input::new(say("to two, later"), messages[1].seq, 9),
            Input::new(say("to three"), messages[2].seq, 1),
            Input::new(say("to two"), messages[1].seq, 8),
            Input::new(say("before all"), 0, NOW * 2),
        ];
        let texts: Vec<&str> = conversation(&messages, &inputs)
            .iter()
            .map(|entry| match entry {
                Entry::Bot(message) => message.text.as_str(),
                Entry::User(Input {
                    what: What::Say { text },
                    ..
                }) => text,
                Entry::User(_) => unreachable!(),
            })
            .collect();
        assert_eq!(
            texts,
            [
                "before all",
                "one",
                "two",
                "to two",
                "to two, later",
                "three",
                "to three"
            ]
        );
    }

    #[test]
    fn an_input_that_nobody_gave_is_not_taken() {
        let (_dir, store, id) = store();
        assert!(is_refusal(&store.take(&id, &[], NOW).unwrap_err()));
        store.listen(&id, NOW).expect("there");
        let input = put(&store, &id, say("this"), NOW);
        for other in ["1-2", "../bot", "", "A"] {
            let both = [input.id.clone(), other.to_string()];
            let e = store.take(&id, &both, NOW).unwrap_err();
            assert!(is_refusal(&e), "{other}: {e}");
        }
        assert_eq!(store.waiting(&id).expect("read").0, [input], "nor half");
    }

    #[test]
    fn an_answer_is_kept_for_as_long_as_its_question_is_open() {
        let (_dir, store, id) = store();
        let ask = said(MessageKind::Ask, Some("k"), "Stopped?");
        let (question, _) = store.say(&id, ask, NOW).expect("filed");
        store.listen(&id, NOW).expect("there");
        let what = What::Answer {
            key: "k".into(),
            seq: question.seq,
            asked: question.text.clone(),
            reference: None,
            option: None,
            text: Some("Yes".into()),
        };
        let answer = put(&store, &id, what, NOW).id;
        let aside = put(&store, &id, What::Pause, NOW).id;
        let both = [answer.clone(), aside];
        store.take(&id, &both, NOW).expect("taken");
        let later = NOW + 2 * KEEP_FOR.as_millis() as u64;
        let tell = |text| said(MessageKind::Tell, None, text);
        store.say(&id, tell("a"), later).expect("filed");
        let taken = store.messages(&id).expect("read").taken;
        let ids: Vec<&str> = taken.iter().map(|input| input.id.as_str()).collect();
        assert_eq!(ids, [answer], "it would be asked again without");
        store.done(&id, "k", None, later).expect("done");
        store.say(&id, tell("b"), later).expect("filed");
        assert!(store.messages(&id).expect("read").taken.is_empty());
    }

    #[test]
    fn what_no_app_has_written_does_not_hold_up_an_inbox() {
        let (_dir, store, id) = store();
        store.listen(&id, NOW).expect("there");
        let inbox = store.dir_of(&id).join(INBOX_DIR);
        std::fs::create_dir(inbox.join("1-a.json")).expect("made");
        std::fs::write(inbox.join("2-a.json"), "{").expect("written");
        let long = vec![b' '; MAX_INPUT_BYTES as usize + 1];
        std::fs::write(inbox.join("3-a.json"), long).expect("written");
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let pipe = inbox.join("4-a.json");
            let pipe = std::ffi::CString::new(pipe.as_os_str().as_bytes()).expect("a path");
            // SAFETY: a string that ends with a zero, and outlives the call.
            assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        }
        let input = put(&store, &id, What::Pause, NOW);
        let (waiting, unread) = store.waiting(&id).expect("read");
        assert_eq!(waiting, [input]);
        assert_eq!(unread, if cfg!(unix) { 4 } else { 3 });

        std::fs::remove_dir_all(&inbox).expect("removed");
        store.go_on_listening(&id, NOW).expect("there");
        assert!(inbox.is_dir(), "the user can say something again");
        store.remove(&id).expect("removed");
        store.go_on_listening(&id, NOW).expect("not there");
        assert_eq!(store.bot(&id).expect("read"), None);
    }

    #[test]
    fn an_answer_is_to_the_question_as_it_was_seen() {
        let (_dir, store, id) = store();
        let ask = |text: &str| Said {
            reference: Some("v1".into()),
            ..said(MessageKind::Ask, Some("k"), text)
        };
        let (first, _) = store.say(&id, ask("Approve 5?"), NOW).expect("filed");
        store.listen(&id, NOW).expect("there");
        let what = What::Answer {
            key: "k".into(),
            seq: first.seq,
            asked: first.text.clone(),
            reference: first.reference.clone(),
            option: Some("Yes".into()),
            text: None,
        };
        let answer = put(&store, &id, what, NOW);
        let (waiting, _) = store.waiting(&id).expect("read");
        assert_eq!(waiting, [answer]);
        assert!(waiting[0].answers(&first));
        let (second, _) = store.say(&id, ask("Approve 6?"), NOW).expect("filed");
        assert!(!waiting[0].answers(&second), "that is not what they saw");
    }

    #[test]
    fn an_input_of_a_newer_build_is_left_and_counted() {
        let (_dir, store, id) = store();
        store.listen(&id, NOW).expect("there");
        let inbox = store.dir_of(&id).join(INBOX_DIR);
        let newer = r#"{"version": 9, "at_ms": 1, "kind": "sing"}"#;
        std::fs::write(inbox.join("1-a.json"), newer).expect("written");
        let more = r#"{"version": 9, "at_ms": 1, "kind": "say", "text": "la", "mood": 1}"#;
        std::fs::write(inbox.join("1-b.json"), more).expect("written");
        let (waiting, unread) = store.waiting(&id).expect("read");
        assert_eq!((waiting.len(), unread), (1, 1));
        assert!(inbox.join("1-a.json").exists());
    }

    #[test]
    fn a_card_has_facts_and_what_the_bot_makes_of_them() {
        let (_dir, store, id) = store();
        let fact = |label: &str, value: &str| Fact {
            label: label.into(),
            value: value.into(),
        };
        let card = |facts: Vec<Fact>| Said {
            facts,
            advice: Some("Fine by me.\n".into()),
            reference: Some("7c1f".into()),
            ..said(MessageKind::Ask, Some("k"), "Approve?")
        };
        let facts = vec![fact("Bills", " 6 "), fact("Total", "12.00")];
        let (message, _) = store.say(&id, card(facts.clone()), NOW).expect("filed");
        assert_eq!(message.facts[0].value, "6");
        assert_eq!(message.advice.as_deref(), Some("Fine by me."));
        let (_, filed) = store.say(&id, card(facts), NOW).expect("filed");
        assert_eq!(filed, Filed::Unchanged);
        let (_, filed) = store
            .say(&id, card(vec![fact("Bills", "7")]), NOW)
            .expect("filed");
        assert_eq!(filed, Filed::Changed);

        for facts in [
            vec![fact("", "6")],
            vec![fact("Bills", " ")],
            vec![fact("Bills", &"x".repeat(MAX_FACT_VALUE_CHARS + 1))],
            vec![fact("Bills", "6"); MAX_FACTS + 1],
        ] {
            assert!(is_refusal(&store.say(&id, card(facts), NOW).unwrap_err()));
        }
        let nameless = Said {
            reference: Some(String::new()),
            ..tell("x")
        };
        assert!(is_refusal(&store.say(&id, nameless, NOW).unwrap_err()));
    }

    #[test]
    fn rules_are_given_all_at_once() {
        let (_dir, store, id) = store();
        let rule = |key: &str, text: &str| Rule {
            key: key.into(),
            text: text.into(),
            quote: Some("Leave it".into()),
            at_ms: Some(NOW),
        };
        let rules = |rules: Vec<Rule>| StateChange {
            rules: Some(rules),
            paused: Some(false),
            ..StateChange::default()
        };
        let two = vec![rule("a", "Leave A"), rule("b", "Leave B")];
        let bot = store.state(&id, rules(two.clone()), NOW).expect("noted");
        assert_eq!((bot.rules, bot.paused), (two, Some(false)));
        let bot = store.state(&id, StateChange::default(), NOW).expect("ok");
        assert_eq!(bot.rules.len(), 2, "they stay until given anew");
        let bot = store.state(&id, rules(vec![]), NOW).expect("noted");
        assert!(bot.rules.is_empty());
        for bad in [
            vec![rule("a", "x"), rule("a", "y")],
            vec![rule("a", " ")],
            vec![rule("", "x")],
        ] {
            assert!(is_refusal(&store.state(&id, rules(bad), NOW).unwrap_err()));
        }
    }
}
