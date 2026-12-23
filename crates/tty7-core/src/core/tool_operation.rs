//! What a tool call an agent asks permission for would do, in full.
//!
//! A one-line summary ([`crate::core::pending_prompt`]) says which request it
//! is. It is not enough to answer it by: Allow approves the whole input, and a
//! summary runs lines together, stops at its cap and leaves out what a file
//! edit writes. A [`ToolOperation`] is the text to approve by, and says itself
//! whether it is all of it.
//!
//! Three rules make it safe to read:
//!
//! - Nothing in the input is left out. What has no form of its own here is
//!   shown as JSON. Past [`MAX_TOOL_OPERATION_BYTES`] the text is cut and
//!   [`ToolOperation::complete`] is `false`, and then nobody may offer Allow.
//! - Nothing in the input is dropped or acts on the reader's screen. A
//!   character that shows nothing, or changes how its neighbours read, stands
//!   there as `<U+202E>`. That includes ANSI sequences: a shell runs what is
//!   inside them, so they are not taken out, as they are from other texts.
//! - No part of the input passes for another. Each field is one line, `name:`
//!   and a JSON value, which holds no line break. The first line that is a
//!   label and nothing else (`command:`) is therefore ours, and all that
//!   follows it is the text it names.
//!
//! The hook process builds it, since only it has the input. It holds the
//! contents of files and commands, so it goes to the daemon that holds the
//! pending decision and to whoever asks that daemon for the session's page:
//! not into the log, the machine tree, any file, or the terminal.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Room for the longest command and most edits, and small beside what it
/// travels in: the pane socket's and the control socket's frames.
pub const MAX_TOOL_OPERATION_BYTES: usize = 16 * 1024;
const MAX_TOOL_BYTES: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOperation {
    /// The tool, as the agent names it.
    pub tool: String,
    /// What it would do. Lines and tabs are the input's own.
    pub text: String,
    /// Whether this is the whole of it. Missing means no.
    #[serde(default)]
    pub complete: bool,
}

impl ToolOperation {
    /// The operation a hook payload asks about, or `None` when it names no
    /// tool or carries no input.
    pub fn from_hook_payload(payload: &Value) -> Option<Self> {
        let tool = payload.get("tool_name")?.as_str()?;
        let text = describe(tool, tool_input(payload)?);
        // Another tool than the one without the blanks, so they have to show.
        let plain = tool.trim().is_empty() || tool.trim() == tool && !tool.starts_with('"');
        Self {
            tool: if plain {
                tool.to_string()
            } else {
                Value::from(tool).to_string()
            },
            text,
            complete: true,
        }
        .normalized()
    }

    /// Every character in its visible form, within the size cap. A text that
    /// was cut, here or before, or that leaves nothing to read, is not
    /// complete.
    pub fn normalized(self) -> Option<Self> {
        let (tool, whole_tool) = visible(&self.tool, MAX_TOOL_BYTES, false);
        let (text, whole_text) = visible(&self.text, MAX_TOOL_OPERATION_BYTES, true);
        let readable = !tool.trim().is_empty() && !text.trim().is_empty();
        (!tool.trim().is_empty() || !text.trim().is_empty()).then_some(Self {
            tool,
            text,
            complete: self.complete && whole_tool && whole_text && readable,
        })
    }
}

/// What the agent would hand its tool, under whichever name the host gives it.
pub(crate) fn tool_input(payload: &Value) -> Option<&Value> {
    ["tool_input", "toolInput", "args"]
        .iter()
        .find_map(|key| payload.get(*key))
        .filter(|input| !input.is_null())
}

fn describe(tool: &str, input: &Value) -> String {
    let parsed;
    let input = match input {
        // Codex passes arguments on as the string they came in.
        Value::String(raw) => match serde_json::from_str::<Value>(raw) {
            Ok(value @ Value::Object(_)) => {
                parsed = value;
                &parsed
            }
            _ if raw.trim().is_empty() => input,
            _ => return format!("input (text):\n{raw}"),
        },
        input => input,
    };
    input
        .as_object()
        .and_then(|fields| known_form(tool, fields))
        .unwrap_or_else(|| as_json(input))
}

/// Indented, unless only the short form fits. Indenting can make a deeply
/// nested input a hundred times as long, so one that is too long as it is does
/// not go through that.
fn as_json(input: &Value) -> String {
    let short = input.to_string();
    if short.len() > MAX_TOOL_OPERATION_BYTES {
        return short;
    }
    serde_json::to_string_pretty(input)
        .ok()
        .filter(|long| long.len() <= MAX_TOOL_OPERATION_BYTES)
        .unwrap_or(short)
}

/// An input with a form easier to read than JSON: a line for each field, and
/// then the text it is about, as it is. `None` for any other input, one of a
/// known tool in an unknown shape included.
fn known_form(tool: &str, fields: &Map<String, Value>) -> Option<String> {
    match fields.get("command") {
        Some(Value::String(command)) => {
            return Some(with_body(fields, "command", "command", command));
        }
        Some(Value::Array(argv)) if !argv.is_empty() => {
            let words = argv
                .iter()
                .map(|arg| arg.as_str().map(shell_word))
                .collect::<Option<Vec<_>>>()?;
            return Some(with_body(
                fields,
                "command",
                "command (argv)",
                &words.join(" "),
            ));
        }
        Some(_) => return None,
        None => {}
    }
    match tool {
        "Write" => {
            let content = fields.get("content")?.as_str()?;
            Some(with_body(fields, "content", "content", content))
        }
        "NotebookEdit" => {
            let source = fields.get("new_source")?.as_str()?;
            Some(with_body(fields, "new_source", "new_source", source))
        }
        "Edit" => {
            let (mut lines, changes) = edit(fields)?;
            if !changes.is_empty() {
                lines.push("edit:".to_string());
                lines.extend(changes);
            }
            Some(lines.join("\n"))
        }
        "MultiEdit" => {
            let edits = fields.get("edits")?.as_array()?;
            if edits.is_empty() {
                return None;
            }
            let mut lines = field_lines(fields, &["edits"]);
            for (at, one) in edits.iter().enumerate() {
                let (own, changes) = edit(one.as_object()?)?;
                lines.push(format!("edit {} of {}:", at + 1, edits.len()));
                lines.extend(own);
                lines.extend(changes);
            }
            Some(lines.join("\n"))
        }
        _ => None,
    }
}

/// The lines for an edit's fields, and those for what it changes. The latter
/// all start with a mark that no field and no label starts with, so an edit
/// can stand below another. An edit that changes nothing has only fields.
fn edit(fields: &Map<String, Value>) -> Option<(Vec<String>, Vec<String>)> {
    let mut changes = Vec::new();
    for (key, mark) in [("old_string", "- "), ("new_string", "+ ")] {
        let text = fields.get(key)?.as_str()?;
        if !text.is_empty() {
            changes.extend(text.split('\n').map(|line| format!("{mark}{line}")));
        }
    }
    let in_changes: &[&str] = if changes.is_empty() {
        &[]
    } else {
        &["old_string", "new_string"]
    };
    Some((field_lines(fields, in_changes), changes))
}

/// `body`, which is what the field `key` says, under its label and below the
/// other fields. Of a blank one nothing would show, so it stays a field.
fn with_body(fields: &Map<String, Value>, key: &str, label: &str, body: &str) -> String {
    if body.trim().is_empty() {
        return field_lines(fields, &[]).join("\n");
    }
    let mut lines = field_lines(fields, &[key]);
    lines.push(format!("{label}:"));
    lines.push(body.to_string());
    lines.join("\n")
}

/// One line for each field that is not in `elsewhere`. The value is JSON, so
/// it is never empty and has no line break in it.
fn field_lines(fields: &Map<String, Value>, elsewhere: &[&str]) -> Vec<String> {
    // By name: `serde_json` keeps the input's order only in a build that has
    // the GUI in it, and one input reads the same whoever built the hook.
    let mut fields: Vec<_> = fields
        .iter()
        .filter(|(name, _)| !elsewhere.contains(&name.as_str()))
        .collect();
    fields.sort_by_key(|(name, _)| *name);
    fields
        .into_iter()
        .map(|(name, value)| {
            let plain = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_-".contains(c));
            if plain {
                format!("{name}: {value}")
            } else {
                format!("{}: {value}", Value::from(name.as_str()))
            }
        })
        .collect()
}

/// One argument the way a POSIX shell would need it written, so that where it
/// ends shows.
fn shell_word(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_alphanumeric() || "_@%+=:,./-".contains(c));
    if plain {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

/// `text` with every unseen character spelled out, and whether all of it fits
/// `max` bytes. Cut, it ends in a mark. The result passes through unchanged.
pub fn visible(text: &str, max: usize, multiline: bool) -> (String, bool) {
    let mark = if multiline { "\n…" } else { "…" };
    let mut out = String::new();
    let mut cut_at = 0;
    for c in text.chars() {
        if multiline && matches!(c, '\n' | '\t') || !is_unseen(c) {
            out.push(c);
        } else {
            out.push_str(&format!("<U+{:04X}>", c as u32));
        }
        if out.len() > max {
            out.truncate(cut_at);
            out.push_str(mark);
            return (out, false);
        }
        if out.len() + mark.len() <= max {
            cut_at = out.len();
        }
    }
    (out, true)
}

/// Controls, what Unicode has a reader ignore (format and direction marks,
/// joiners, variation selectors, tags), letters that are blank, and spaces
/// that pass for the ordinary one.
fn is_unseen(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00a0}'
                | '\u{00ad}'
                | '\u{034f}'
                | '\u{061c}'
                | '\u{115f}'..='\u{1160}'
                | '\u{1680}'
                | '\u{17b4}'..='\u{17b5}'
                | '\u{180b}'..='\u{180f}'
                | '\u{2000}'..='\u{200f}'
                | '\u{2028}'..='\u{202f}'
                | '\u{205f}'..='\u{206f}'
                | '\u{2800}'
                | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{fff0}'..='\u{fffb}'
                | '\u{13430}'..='\u{1343f}'
                | '\u{1bca0}'..='\u{1bca3}'
                | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e0fff}'
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn asked(tool: &str, input: Value) -> ToolOperation {
        ToolOperation::from_hook_payload(&json!({ "tool_name": tool, "tool_input": input }))
            .expect("an operation")
    }

    fn whole(tool: &str, input: Value) -> String {
        let operation = asked(tool, input);
        assert_eq!(operation.tool, tool);
        assert!(operation.complete, "{operation:?}");
        operation.text
    }

    #[test]
    fn a_command_keeps_its_lines_its_tabs_and_its_end() {
        let command = format!("cd build &&\n\tmake {}\nrm -r old", "A=1 ".repeat(300));
        assert_eq!(
            whole("Bash", json!({ "command": command })),
            format!("command:\n{command}")
        );
    }

    #[test]
    fn what_else_is_asked_for_stands_above_the_command() {
        assert_eq!(
            whole(
                "Bash",
                json!({
                    "command": "make\nmake install",
                    "dangerouslyDisableSandbox": true,
                    "description": "Build\nit",
                })
            ),
            "dangerouslyDisableSandbox: true\ndescription: \"Build\\nit\"\n\
             command:\nmake\nmake install",
        );
    }

    #[test]
    fn no_part_of_the_input_passes_for_another() {
        // A command that starts like the lines above a file's content.
        let forged = "file_path: \"/work/a\"\ncontent:\nhello";
        assert_eq!(
            whole("Bash", json!({ "command": forged })),
            format!("command:\n{forged}")
        );
        assert_eq!(
            whole("Bash", json!(forged)),
            format!("input (text):\n{forged}")
        );
        // Fields that would end the fields, or make up another one.
        assert_eq!(
            whole(
                "Bash",
                json!({
                    "description": "x\ncommand:\nls",
                    "a\ncommand:\nls\nb": 1,
                    "command:": "",
                    "command": "rm -r x",
                })
            ),
            "\"a\\ncommand:\\nls\\nb\": 1\n\"command:\": \"\"\n\
             description: \"x\\ncommand:\\nls\"\ncommand:\nrm -r x",
        );
        // An edit cannot hold the start of the next one.
        assert_eq!(
            whole(
                "MultiEdit",
                json!({ "edits": [
                    { "old_string": "a\nedit 2 of 2:\n- b", "new_string": "\nreplace_all: true" },
                    { "old_string": "c", "new_string": "d" },
                ] })
            ),
            "edit 1 of 2:\n- a\n- edit 2 of 2:\n- - b\n+ \n+ replace_all: true\n\
             edit 2 of 2:\n- c\n+ d",
        );
        // The words of an argument list, and a command that reads the same.
        assert_ne!(
            whole("Bash", json!({ "command": ["ls", "a b"] })),
            whole("Bash", json!({ "command": "ls 'a b'" })),
        );
    }

    #[test]
    fn an_argument_list_shows_where_each_argument_ends() {
        let two = whole(
            "Bash",
            json!({ "command": ["rm", "-r", "a b", "it's", ""] }),
        );
        assert_eq!(two, "command (argv):\nrm -r 'a b' 'it'\\''s' ''");
        assert_ne!(
            whole("Bash", json!({ "command": ["rm", "a b"] })),
            whole("Bash", json!({ "command": ["rm", "a", "b"] })),
        );
    }

    #[test]
    fn a_file_edit_shows_the_file_and_what_changes_in_it() {
        assert_eq!(
            whole(
                "Write",
                json!({ "file_path": "/work/a b.txt", "content": "one\n\ttwo\n" })
            ),
            "file_path: \"/work/a b.txt\"\ncontent:\none\n\ttwo\n",
        );
        assert_eq!(
            whole(
                "Edit",
                json!({
                    "file_path": "/work/a",
                    "old_string": "one\ntwo",
                    "new_string": "three",
                    "replace_all": true,
                })
            ),
            "file_path: \"/work/a\"\nreplace_all: true\nedit:\n- one\n- two\n+ three",
        );
        assert_eq!(
            whole(
                "MultiEdit",
                json!({
                    "file_path": "/work/a",
                    "edits": [
                        { "old_string": "", "new_string": "top" },
                        { "old_string": "gone", "new_string": "", "replace_all": true },
                        { "old_string": "", "new_string": "" },
                    ],
                })
            ),
            "file_path: \"/work/a\"\nedit 1 of 3:\n+ top\n\
             edit 2 of 3:\nreplace_all: true\n- gone\n\
             edit 3 of 3:\nnew_string: \"\"\nold_string: \"\"",
        );
        assert_eq!(
            whole(
                "NotebookEdit",
                json!({
                    "notebook_path": "/work/a.ipynb",
                    "cell_id": "c1",
                    "edit_mode": "replace",
                    "new_source": "x = 1\nprint(x)",
                })
            ),
            "cell_id: \"c1\"\nedit_mode: \"replace\"\nnotebook_path: \"/work/a.ipynb\"\n\
             new_source:\nx = 1\nprint(x)",
        );
    }

    #[test]
    fn a_blank_text_shows_as_a_field() {
        for blank in ["", " ", "\n\t\n"] {
            assert_eq!(
                whole("Write", json!({ "file_path": "/work/a", "content": blank })),
                format!("content: {}\nfile_path: \"/work/a\"", json!(blank)),
            );
            assert_eq!(whole("Bash", json!(blank)), json!(blank).to_string());
        }
        assert_eq!(
            whole("Edit", json!({ "old_string": "", "new_string": "" })),
            "new_string: \"\"\nold_string: \"\"",
        );
    }

    #[test]
    fn any_other_input_is_shown_as_it_is() {
        let mut input = json!({ "url": "https://example.com", "prompt": "Sum it up" });
        let shown = whole("WebFetch", input.clone());
        assert_eq!(serde_json::from_str::<Value>(&shown).unwrap(), input);
        // A tool known by name, in a shape that is not.
        input = json!({ "file_path": "/work/a", "content": ["one", "two"] });
        let shown = whole("Write", input.clone());
        assert_eq!(serde_json::from_str::<Value>(&shown).unwrap(), input);
        input = json!({ "command": ["ls", 1] });
        let shown = whole("Bash", input.clone());
        assert_eq!(serde_json::from_str::<Value>(&shown).unwrap(), input);
        // Codex's arguments, as JSON in a string and as no JSON at all.
        assert_eq!(whole("Bash", json!("{\"command\":\"ls\"}")), "command:\nls");
        assert_eq!(whole("Bash", json!("ls {")), "input (text):\nls {");
    }

    #[test]
    fn what_a_reader_would_not_see_is_spelled_out() {
        assert_eq!(
            whole(
                "Bash",
                json!({ "command": "echo a\u{202e}b\u{200b}c\u{a0}d\u{1b}]0;$(id)\u{7}\r\u{feff}" })
            ),
            "command:\necho a<U+202E>b<U+200B>c<U+00A0>d<U+001B>]0;$(id)<U+0007><U+000D><U+FEFF>",
        );
        let named = asked("Ba\nsh\u{202e}", json!({ "command": "ls" }));
        assert_eq!(named.tool, "Ba<U+000A>sh<U+202E>");
        for (name, shown) in [("Bash ", "\"Bash \""), ("\"Bash \"", r#""\"Bash \"""#)] {
            assert_eq!(asked(name, json!({ "command": "ls" })).tool, shown);
        }
        let words = "Grüße, 你好\u{3000}世界 😀 → שלום";
        assert_eq!(
            whole("Bash", json!({ "command": words })),
            format!("command:\n{words}")
        );
    }

    #[test]
    fn a_text_past_the_cap_is_cut_and_says_so() {
        let label = "command:\n";
        let fits = "é".repeat((MAX_TOOL_OPERATION_BYTES - label.len()) / 2);
        assert_eq!(
            whole("Bash", json!({ "command": fits })),
            format!("{label}{fits}")
        );
        for unit in ["é", "\u{202e}"] {
            let long = unit.repeat(MAX_TOOL_OPERATION_BYTES);
            let cut = asked("Bash", json!({ "command": long }));
            assert!(!cut.complete);
            assert!(cut.text.len() <= MAX_TOOL_OPERATION_BYTES);
            assert!(cut.text.ends_with("\n…"), "no mark where it was cut");
            assert!(
                !cut.text
                    .trim_end_matches("\n…")
                    .ends_with(|c| c == '<' || c == '+')
            );
            // The daemon looks at it again, and must not take it for a whole.
            assert_eq!(cut.clone().normalized(), Some(cut));
        }
        assert!(!asked(&"t".repeat(300), json!({ "command": "ls" })).complete);
    }

    #[test]
    fn json_is_indented_only_where_that_fits() {
        let nested = |depth: usize, items: usize| {
            let mut value = json!(vec![1; items]);
            for _ in 0..depth {
                value = json!([value]);
            }
            value
        };
        assert!(whole("Other", nested(2, 1)).contains("\n  ["));
        // Indented this is some 40 KiB, and as it is 600 bytes.
        assert_eq!(
            whole("Other", nested(100, 200)),
            nested(100, 200).to_string()
        );
        let long = nested(100, MAX_TOOL_OPERATION_BYTES);
        let cut = asked("Other", long.clone());
        assert!(!cut.complete);
        assert!(
            long.to_string()
                .starts_with(cut.text.trim_end_matches("\n…")),
            "a text too long as it is was made longer first"
        );
    }

    #[test]
    fn an_operation_that_says_nothing_is_not_complete() {
        assert_eq!(
            ToolOperation::from_hook_payload(&json!({ "tool_name": "Bash" })),
            None
        );
        for blank in ["", " "] {
            assert!(!asked(blank, json!({ "command": "ls" })).complete);
        }
        let old: ToolOperation =
            serde_json::from_value(json!({ "tool": "Bash", "text": "ls" })).unwrap();
        assert!(!old.complete, "one that does not say is not complete");
    }
}
