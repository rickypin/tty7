//! `tty7 bot`: where a program that runs by itself leaves word for the user.
//!
//! Files on this machine, and nothing else: see [`tty7_core::core::bots`]. No
//! server is asked, so a bot gets its word in while there is none.

use std::io::{self, Read as _};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tty7_core::core::bots::{
    Bot, BotId, Filed, MAX_FILE_BYTES, Message, MessageKind, Said, StateChange, Store, is_refusal,
    refused,
};
use tty7_core::core::config;

use crate::cli::{BotCmd, BotDoneArgs, BotKindArg, BotReportArgs, BotStateArgs};
use crate::commands::{Outcome, report};
use crate::output::{status_age, table};

pub fn bot(cmd: BotCmd) -> Result<Outcome> {
    let dir = config::config_dir_path().context("there is no config directory to keep it in")?;
    let store = Store::new(&dir);
    let done = match cmd {
        BotCmd::Report(args) => say(&store, args),
        BotCmd::Done(args) => done(&store, args),
        BotCmd::State(args) => state(&store, args),
        BotCmd::Ls => ls(&store, now_ms()),
        BotCmd::Show { bot } => show(&store, &bot, now_ms()),
        BotCmd::Rm { bot } => rm(&store, &bot),
    };
    match done {
        // What a bot is to do about a failure turns on this: one that is in the
        // call itself will be there the next time as well.
        Err(e) if wrong_call(&e) => Ok(Outcome::Usage(format!("{e:#}"))),
        done => done,
    }
}

fn wrong_call(e: &anyhow::Error) -> bool {
    e.downcast_ref::<io::Error>().is_some_and(is_refusal)
}

fn wrong(why: impl Into<String>) -> anyhow::Error {
    refused(why).into()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// What `--stdin-json` takes, for each of the three. A field that is not known
/// is an error: a misspelled one would otherwise go missing without a word.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaidJson {
    text: String,
    #[serde(default = "tell")]
    kind: MessageKind,
    key: Option<String>,
    #[serde(default)]
    options: Vec<String>,
    because: Option<String>,
}

fn tell() -> MessageKind {
    MessageKind::Tell
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DoneJson {
    key: String,
    outcome: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StateJson {
    next: Option<String>,
    name: Option<String>,
    url: Option<String>,
    stale_after: Option<String>,
}

fn from_stdin<T: DeserializeOwned>() -> Result<T> {
    let mut bytes = Vec::new();
    io::stdin()
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .context("reading stdin")?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(wrong(format!("stdin is over {MAX_FILE_BYTES} bytes")));
    }
    // An array would be taken for the values of the fields, in their order here.
    if !bytes.trim_ascii_start().starts_with(b"{") {
        return Err(wrong("stdin is not a JSON object"));
    }
    serde_json::from_slice(&bytes).map_err(|e| wrong(format!("stdin is not what it takes: {e}")))
}

fn say(store: &Store, args: BotReportArgs) -> Result<Outcome> {
    let said = match args.stdin_json {
        true => {
            let said: SaidJson = from_stdin()?;
            Said {
                kind: said.kind,
                key: said.key,
                text: said.text,
                options: said.options,
                because: said.because,
            }
        }
        false => Said {
            kind: match args.kind {
                BotKindArg::Tell => MessageKind::Tell,
                BotKindArg::Ask => MessageKind::Ask,
                BotKindArg::Problem => MessageKind::Problem,
                BotKindArg::Reply => MessageKind::Reply,
            },
            key: args.key,
            text: args.text.unwrap_or_default(),
            options: args.options,
            because: args.because,
        },
    };
    let (message, filed) = store.say(&args.bot, said, now_ms())?;
    filed_report(&args.bot, &message, filed)
}

fn done(store: &Store, args: BotDoneArgs) -> Result<Outcome> {
    let (key, outcome) = match args.stdin_json {
        true => {
            let done: DoneJson = from_stdin()?;
            (done.key, done.outcome)
        }
        false => (args.key.unwrap_or_default(), args.outcome),
    };
    let (message, filed) = store.done(&args.bot, &key, outcome, now_ms())?;
    filed_report(&args.bot, &message, filed)
}

/// Nothing for a person to read: a bot calls this all day, and what it prints
/// ends up in its log.
fn filed_report(bot: &BotId, message: &Message, filed: Filed) -> Result<Outcome> {
    report(
        "",
        json!({ "bot": bot.as_str(), "id": message.id, "key": message.key, "filed": filed.as_str() }),
    )
}

fn state(store: &Store, args: BotStateArgs) -> Result<Outcome> {
    let given = match args.stdin_json {
        true => from_stdin()?,
        false => StateJson {
            next: args.next,
            name: args.name,
            url: args.url,
            stale_after: args.stale_after,
        },
    };
    let change = StateChange {
        next: given.next,
        name: given.name,
        url: given.url,
        stale_after: given.stale_after.as_deref().map(duration).transpose()?,
    };
    let bot = store.state(&args.bot, change, now_ms())?;
    report("", bot_json(&args.bot, &bot))
}

/// `90m`, `26h`, `2d`, `600s`, and `0` for none.
fn duration(raw: &str) -> Result<Duration> {
    let given = raw.trim();
    let digits = given.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit = match &given[digits.len()..] {
        "s" => Some(1),
        "m" => Some(60),
        "h" => Some(60 * 60),
        "d" => Some(24 * 60 * 60),
        "" if given == "0" => Some(1),
        _ => None,
    };
    unit.zip(digits.parse::<u64>().ok())
        .and_then(|(unit, n)| n.checked_mul(unit))
        .map(Duration::from_secs)
        .ok_or_else(|| wrong(format!("'{raw}' is not a time: 90m, 26h or 2d, or 0")))
}

fn ls(store: &Store, now_ms: u64) -> Result<Outcome> {
    let mut rows = Vec::new();
    let mut listed = Vec::new();
    for (id, bot) in store.bots()? {
        let read = bot.and_then(|bot| Ok((bot, store.messages(&id)?)));
        match read {
            Ok((bot, messages)) => {
                let open = messages.iter().filter(|m| m.is_open()).count();
                rows.push(vec![
                    id.to_string(),
                    bot.name_or(&id).to_string(),
                    heard(&bot, now_ms),
                    open.to_string(),
                    bot.next.clone().unwrap_or_else(|| "-".to_string()),
                ]);
                let mut json = bot_json(&id, &bot);
                json["overdue"] = json!(bot.is_overdue(now_ms));
                json["open"] = json!(open);
                listed.push(json);
            }
            // One damaged file does not hide the others.
            Err(e) => {
                rows.push(vec![id.to_string(), format!("unreadable: {e}")]);
                listed.push(json!({ "bot": id.as_str(), "error": e.to_string() }));
            }
        }
    }
    let human = match rows.is_empty() {
        true => "no bots on this machine — a bot gets here by its first `tty7 bot report`\n".into(),
        false => table(&["BOT", "NAME", "HEARD", "OPEN", "NEXT"], &rows),
    };
    report(human, json!({ "bots": listed }))
}

fn heard(bot: &Bot, now_ms: u64) -> String {
    let age = status_age(now_ms.saturating_sub(bot.seen_at_ms) / 1000);
    match bot.is_overdue(now_ms) {
        true => format!("{age} ago (overdue)"),
        false => format!("{age} ago"),
    }
}

fn show(store: &Store, id: &BotId, now_ms: u64) -> Result<Outcome> {
    let Some(bot) = store.bot(id)? else {
        return Err(no_such_bot(id));
    };
    let messages = store.messages(id)?;
    let mut human = format!(
        "{} ({id}), heard {}\n",
        bot.name_or(id),
        heard(&bot, now_ms)
    );
    for (what, value) in [("next", &bot.next), ("url", &bot.url)] {
        if let Some(value) = value {
            human.push_str(&format!("{what}: {value}\n"));
        }
    }
    for m in &messages {
        human.push('\n');
        human.push_str(&message_human(m, now_ms));
    }
    let mut json = bot_json(id, &bot);
    json["overdue"] = json!(bot.is_overdue(now_ms));
    json["messages"] = serde_json::to_value(&messages)?;
    report(human, json)
}

fn message_human(m: &Message, now_ms: u64) -> String {
    let age = status_age(now_ms.saturating_sub(m.at_ms) / 1000);
    let mut head = format!("[{}] {age} ago", m.kind.as_str());
    if m.is_open() {
        head.push_str(", open");
    }
    if let Some(key) = &m.key {
        head.push_str(&format!(", key {key}"));
    }
    let mut lines = vec![head];
    let mut more = |text: String| lines.extend(text.lines().map(|line| format!("  {line}")));
    more(m.text.clone());
    if !m.options.is_empty() {
        more(format!("options: {}", m.options.join(" / ")));
    }
    if let Some(because) = &m.because {
        more(format!("because: {because}"));
    }
    if m.done_at_ms.is_some() {
        more(format!("done: {}", m.outcome.as_deref().unwrap_or("-")));
    }
    lines.push(String::new());
    lines.join("\n")
}

fn rm(store: &Store, id: &BotId) -> Result<Outcome> {
    match store.remove(id)? {
        true => report("", json!({ "bot": id.as_str(), "removed": true })),
        false => Err(no_such_bot(id)),
    }
}

fn no_such_bot(id: &BotId) -> anyhow::Error {
    wrong(format!(
        "no bot '{id}' on this machine — `tty7 bot ls` lists them"
    ))
}

fn bot_json(id: &BotId, bot: &Bot) -> Value {
    json!({
        "bot": id.as_str(),
        "name": bot.name_or(id),
        "url": bot.url,
        "next": bot.next,
        "stale_after_secs": bot.stale_after_secs,
        "seen_at_ms": bot.seen_at_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_has_a_unit() {
        for (raw, secs) in [("90m", 5400), ("26h", 93600), (" 2d ", 172800), ("0", 0)] {
            assert_eq!(duration(raw).expect(raw).as_secs(), secs, "{raw}");
        }
        for raw in [
            "",
            "90",
            "m",
            "1.5h",
            "-1h",
            "1w",
            "h1",
            "99999999999999999d",
        ] {
            assert!(wrong_call(&duration(raw).unwrap_err()), "{raw}");
        }
    }

    #[test]
    fn a_message_reads_as_a_block_of_its_own() {
        let m = Message {
            id: 1,
            seq: 1,
            at_ms: 0,
            key: Some("ask:7".into()),
            kind: MessageKind::Ask,
            text: "Three are missing.\nStopped?".into(),
            options: vec!["Yes".into(), "No".into()],
            because: Some("the daily check".into()),
            done_at_ms: None,
            outcome: None,
        };
        assert_eq!(
            message_human(&m, 120_000),
            "[ask] 2m ago, open, key ask:7\n  Three are missing.\n  Stopped?\n  \
             options: Yes / No\n  because: the daily check\n"
        );
    }
}
