//! Reading what a newer build wrote.
//!
//! The machine tree, a handoff's record of the panes and the messages between
//! a window and a server all cross between builds, in both directions: a
//! server is handed over to an older build, a window is older than the server
//! it is on. A newer build has agents and statuses this one has never heard
//! of. One of those is taken as nothing, where it stands; read strictly it
//! fails all that is written around it, which is every pane of a handoff, or
//! the whole tree.
//!
//! What is left out is not kept anywhere: a tree read this way is without it
//! the next time it is written. That goes as well for a file that was damaged
//! and is still JSON, a number where a name belongs, say. It cannot be told
//! from what a newer build writes, so the rest of that file is used, and not
//! the backup, which may still have had the part.

use std::cell::Cell;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

thread_local! {
    /// Whether this thread is in [`for_good`].
    static FOR_GOOD: Cell<bool> = const { Cell::new(false) };
}

/// `read`, which reads what is not there to be read again. Each thing left out
/// of it is a warning in the log. A message is not worth one: the next may be
/// the same, and nothing is lost by it.
///
/// The warning says why, and leaves out the rest of what it was: in that can be
/// the command line of an agent, with a token in it.
pub fn for_good<T>(read: impl FnOnce() -> T) -> T {
    FOR_GOOD.set(true);
    let done = read();
    FOR_GOOD.set(false);
    done
}

/// `value`, unless this build cannot read it.
pub fn read<T: DeserializeOwned>(value: Value) -> Option<T> {
    match T::deserialize(&value) {
        Ok(read) => Some(read),
        Err(e) if FOR_GOOD.get() => {
            let why: String = e.to_string().chars().take(200).collect();
            log::warn!("left out for good what this build cannot read: {why}");
            None
        }
        Err(e) => {
            log::debug!("left out what this build cannot read: {e}");
            None
        }
    }
}

/// An optional field, which reads as none if this build cannot read it.
pub fn or_none<'de, D, T>(from: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    Ok(Option::<Value>::deserialize(from)?.and_then(read))
}

/// A field that reads as its default if this build cannot read it.
pub fn or_default<'de, D, T>(from: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    Ok(read(Value::deserialize(from)?).unwrap_or_default())
}

/// A list, without the items this build cannot read.
pub fn items<'de, D, T>(from: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let items = Vec::<Value>::deserialize(from)?;
    Ok(items.into_iter().filter_map(read).collect())
}
