//! Links tty7 did not write and no pane printed: a GitHub check's, or one in
//! Markdown — of a file, an issue, a language server, an agent.
//!
//! The rule is the terminal's ([`link_url`]): a link to the web or to a mail
//! address opens, and any other target goes to whichever app has claimed its
//! scheme only once the user has seen all of it and agreed.
//!
//! The text view that draws Markdown opens a link itself and has nobody to ask,
//! so for it the rule is kept in the source it is given
//! ([`web_links_only`]): a link the rule would ask about leads to `#` instead,
//! and has its target written next to it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;

use gpui::{App, SharedString, Window};
use html5ever::tendril::TendrilSink as _;
use markdown::mdast::Node;
use markup5ever_rcdom::{NodeData, RcDom};

use crate::terminal::link_url::{self, web_target};
use crate::terminal::view::TerminalView;

/// The most of a target that is written next to its link, in bytes.
const TARGET_MAX: usize = 200;

/// Opens `url`, or asks about it first.
pub(crate) fn open(url: &str, window: &mut Window, cx: &mut App) {
    match web_target(url) {
        Some(url) => cx.open_url(&url),
        None => TerminalView::ask_to_open_url(url, window, cx),
    }
}

/// [`web_links_only`] for a view that asks on every frame.
pub(crate) fn web_links_only_cached(source: &str) -> SharedString {
    /// How much text is remembered, in bytes. Past it, all of it is dropped.
    const KEPT: usize = 32 << 20;
    thread_local! {
        static SEEN: RefCell<(HashMap<String, SharedString>, usize)> = RefCell::default();
    }
    SEEN.with_borrow_mut(|(seen, size)| {
        if let Some(shown) = seen.get(source) {
            return shown.clone();
        }
        let shown = SharedString::from(web_links_only(source));
        let more = source.len() + shown.len();
        if *size + more > KEPT {
            seen.clear();
            *size = 0;
        }
        *size += more;
        seen.insert(source.to_string(), shown.clone());
        shown
    })
}

/// `source` with every link in it, however it is written, either to the web or
/// a mail address or to `#`, which names nothing. One that led to an app or a
/// file has its target after it, as code, unless there are very many to it. The
/// rest of the text is untouched, unless there is no telling its links apart:
/// then all of it is code.
pub(crate) fn web_links_only(source: &str) -> String {
    rewrite(source).unwrap_or_else(|| as_code(source))
}

fn as_code(source: &str) -> String {
    let fence = "`".repeat(longest_run(source, '`').max(2) + 1);
    format!("{fence}\n{source}\n{fence}")
}

/// [`web_links_only`] for a view that may cut all but the first line of what it
/// is given, where that line can read as something else.
pub(crate) fn web_links_only_cut(source: &str) -> String {
    let shown = web_links_only(source);
    let first = shown.split('\n').next().unwrap_or_default();
    match web_links_only(first) == first {
        true => shown,
        false => as_code(source),
    }
}

/// `None` if there are links left that have to change.
fn rewrite(source: &str) -> Option<String> {
    let mut text = source.to_string();
    let mut room = 4 * source.len() + (64 << 10);
    // Once is enough unless the edits have made a link of what was none.
    for _ in 0..4 {
        let links = Links::in_source(&text, room)?;
        if links.edits.is_empty() {
            return Some(text);
        }
        room = links.room;
        text = links.apply()?;
    }
    None
}

/// The links of a Markdown source that have to change, and how.
struct Links<'a> {
    source: &'a str,
    /// What to write next to a link by reference, by the reference.
    targets: HashMap<String, String>,
    /// How much more may be written next to links by reference, in bytes. The
    /// source holds such a target once, however many links there are to it.
    room: usize,
    /// In the order of the source, and apart from each other.
    edits: Vec<(Range<usize>, String)>,
}

impl<'a> Links<'a> {
    /// `None` when there is no saying what the text view would make of it.
    fn in_source(source: &'a str, room: usize) -> Option<Self> {
        // As `gpui_component::text` parses it. The parser panics on a few
        // texts, and would take the window down from there.
        let parse = || markdown::to_mdast(source, &markdown::ParseOptions::gfm());
        let root = std::panic::catch_unwind(parse).ok()?.ok()?;
        let mut links = Self {
            source,
            targets: HashMap::new(),
            room,
            edits: Vec::new(),
        };
        links.read_definitions(&root);
        links.visit(&root, false)?;
        links.edits.sort_by_key(|(range, _)| range.start);
        Some(links)
    }

    fn apply(&self) -> Option<String> {
        let mut out = String::with_capacity(self.source.len() + 64);
        let mut at = 0;
        for (range, text) in &self.edits {
            out.push_str(self.source.get(at..range.start)?);
            out.push_str(text);
            at = range.end;
        }
        out.push_str(self.source.get(at..)?);
        Some(out)
    }

    fn read_definitions(&mut self, node: &Node) {
        if let Node::Definition(def) = node
            && let Some(target) = named_target(&def.url)
        {
            self.targets.entry(def.identifier.clone()).or_insert(target);
        }
        for child in node.children().into_iter().flatten() {
            self.read_definitions(child);
        }
    }

    fn visit(&mut self, node: &Node, in_table: bool) -> Option<()> {
        for child in node.children().into_iter().flatten() {
            self.visit(child, in_table || matches!(node, Node::Table(_)))?;
        }
        match node {
            Node::Link(link) => {
                if let Some(target) = Target::to_write(&link.url) {
                    self.link(node, target, in_table)?;
                }
            }
            Node::LinkReference(link) => {
                if let Some(target) = self.targets.get(&link.identifier) {
                    let end = range(node)?.end;
                    let beside = self.beside(target, end, in_table);
                    if let Some(room) = self.room.checked_sub(beside.len()) {
                        self.room = room;
                        self.edits.push((end..end, beside));
                    }
                }
            }
            Node::Definition(def) => {
                if let Some(target) = Target::to_write(&def.url) {
                    let range = range(node)?;
                    let label = label_len(self.source.get(range.clone())?)?;
                    let target = match target {
                        Target::Web(url) => format!(" <{url}>"),
                        Target::Nowhere(_) => " #".to_string(),
                    };
                    self.edits.push((range.start + label..range.end, target));
                }
            }
            Node::Html(html) if !leads_only_to_the_web(&html.value) => {
                let range = range(node)?;
                let tags = self.source.get(range.clone())?;
                let edit = web_hrefs_only(tags).unwrap_or_else(|| tags.replace('<', "&lt;"));
                self.edits.push((range, edit));
            }
            _ => {}
        }
        Some(())
    }

    fn link(&mut self, node: &Node, target: Target, in_table: bool) -> Option<()> {
        let range = range(node)?;
        if !self.source.get(range.clone())?.starts_with('[') {
            // `<scheme:…>`, or one the parser finds in plain text.
            let text = match target {
                Target::Web(url) => format!("<{url}>"),
                Target::Nowhere(target) => {
                    let before = self.source.get(..range.start)?;
                    let gap = if before.ends_with('`') { " " } else { "" };
                    let target = self.beside(&target.unwrap_or_default(), range.end, in_table);
                    format!("{gap}{}", target.trim_start())
                }
            };
            self.edits.push((range, text));
            return Some(());
        }
        let text_end = match node.children().and_then(|children| children.last()) {
            Some(last) => self::range(last)?.end,
            None => range.start + 1,
        };
        let text = match target {
            Target::Web(url) => format!("](<{url}>)"),
            Target::Nowhere(None) => "](#)".to_string(),
            Target::Nowhere(Some(target)) => {
                format!("](#){}", self.beside(&target, range.end, in_table))
            }
        };
        self.edits.push((text_end..range.end, text));
        Some(())
    }

    /// `target` as code, to go in the source at `at`.
    fn beside(&self, target: &str, at: usize, in_table: bool) -> String {
        let fence = "`".repeat(longest_run(target, '`') + 1);
        // A backtick of its own must not run into the fence, nor one after it.
        let pad = if target.contains('`') { " " } else { "" };
        let gap = match self.source.get(at..) {
            Some(rest) if rest.starts_with('`') => " ",
            _ => "",
        };
        let target = match in_table {
            true => target.replace('|', "\\|"),
            false => target.to_string(),
        };
        format!(" {fence}{pad}{target}{pad}{fence}{gap}")
    }
}

/// What to write for a link's target, for one that cannot stay as it is.
enum Target {
    /// The same place, spelled so that a browser gets it.
    Web(String),
    /// `#`, and what to say about where the link was to go.
    Nowhere(Option<String>),
}

impl Target {
    fn to_write(url: &str) -> Option<Self> {
        match web_target(url) {
            Some(web) => (web != url).then_some(Self::Web(web)),
            None => (url != "#").then(|| Self::Nowhere(named_target(url))),
        }
    }
}

/// `url` as it is shown when it names something for the desktop to open: a
/// scheme, or a Windows drive. A place in the document, or a file next to it,
/// is only named relative to something the desktop does not know.
fn named_target(url: &str) -> Option<String> {
    let head = url.split(['/', '?', '#']).next()?;
    (head.contains(':') && web_target(url).is_none()).then(|| link_url::label(url, TARGET_MAX))
}

/// Whether every link the text view finds in `html` opens a web page, a mail
/// address or nothing.
///
/// The first parse's `href`s are judged whatever they are on. Once a tag may
/// begin in a text, the word may be nowhere else: a quote in that tag makes
/// attributes of what follows, names and values alike.
fn leads_only_to_the_web(html: &str) -> bool {
    let first = FirstParse::of(html);
    first.hrefs.iter().all(|href| opens_the_web_at_most(href))
        && !first.named_as_value
        && !(first.tag_in_text && first.words.contains("href"))
}

/// Whether the text view finds no image in `html`, whatever its address. Once a
/// tag may begin in a text or a value, its name may be nowhere.
pub(crate) fn has_no_image(html: &str) -> bool {
    let first = FirstParse::of(html);
    !first.image
        && !((first.tag_in_text || first.tag_in_value)
            && IMAGES.iter().any(|name| first.words.contains(name)))
}

/// How a tag for an image can be spelled.
const IMAGES: [&str; 2] = ["img", "image"];

/// What the text view's first parse of some HTML finds, as far as it says what
/// the second can.
///
/// The view parses HTML, writes out what it got and parses that, and what it
/// draws is from the second time. In the writing (`text/format/html5minify` in
/// gpui-component) an escape can be lost: a `<` in some elements' text or in a
/// value then begins a tag, and an entity made of an escaped `&` is one.
#[derive(Default)]
struct FirstParse {
    hrefs: Vec<String>,
    /// An attribute's name begins with `=`. After an attribute without a value
    /// it reads as one.
    named_as_value: bool,
    image: bool,
    /// There is a `<` in a text that is written out as it is.
    tag_in_text: bool,
    /// There is one in a value. It is written out as it is if the value needs
    /// no quotes.
    tag_in_value: bool,
    /// All names but those of the `hrefs`, all values and texts, in lower case,
    /// one after the other and without the blanks: those at the ends of a text
    /// are dropped, and comments between two.
    words: String,
}

impl FirstParse {
    fn of(html: &str) -> Self {
        /// The elements whose text is written out as it is.
        const BARE: [&str; 4] = ["pre", "textarea", "script", "style"];
        let dom = html5ever::parse_document(RcDom::default(), Default::default()).one(html);
        let (mut found, mut words) = (Self::default(), String::new());
        let mut nodes = vec![dom.document.clone()];
        while let Some(node) = nodes.pop() {
            let children = node.children.borrow();
            match &node.data {
                NodeData::Text { contents } => words.push_str(&contents.borrow()),
                NodeData::Element { name, attrs, .. } => {
                    words.push_str(&name.local);
                    found.image |= IMAGES.contains(&&*name.local);
                    found.tag_in_text |= BARE.contains(&&*name.local)
                        && children.iter().any(|child| match &child.data {
                            NodeData::Text { contents } => contents.borrow().contains('<'),
                            _ => false,
                        });
                    for attr in attrs.borrow().iter() {
                        found.tag_in_value |= attr.value.contains('<');
                        match &*attr.name.local {
                            "href" | "xlink:href" => found.hrefs.push(attr.value.to_string()),
                            name => {
                                found.named_as_value |= name.starts_with('=');
                                words.push_str(name);
                            }
                        }
                        words.push_str(&attr.value);
                    }
                }
                _ => {}
            }
            nodes.extend(children.iter().rev().cloned());
        }
        words.retain(|c| !c.is_ascii_whitespace());
        words.make_ascii_lowercase();
        found.words = words;
        found
    }
}

fn opens_the_web_at_most(href: &str) -> bool {
    let href = href.trim_matches(|c: char| c.is_ascii_whitespace());
    matches!(href, "" | "#")
        || !has_entity(href) && web_target(href).is_some_and(|target| target == href)
}

/// `html` with the `href`s of its tags pointed at `#`, except for those to the
/// web, or `None` if there are none. It only looks for the spelling: whether
/// that was all is for [`leads_only_to_the_web`] to say.
fn web_hrefs_only(html: &str) -> Option<String> {
    const NAME: &str = "href";
    let blank = |c: char| c.is_ascii_whitespace();
    let lower = html.to_ascii_lowercase();
    let mut out = String::new();
    let (mut copied, mut at, mut in_tag) = (0, 0, false);
    while let Some(found) = lower[at..].find(NAME) {
        let name = at + found;
        if let Some(i) = html[at..name].rfind(['<', '>']) {
            in_tag = html[at + i..].starts_with('<');
        }
        at = name + NAME.len();
        if !in_tag || !html[..name].ends_with(|c: char| blank(c) || "'\"/".contains(c)) {
            continue;
        }
        let Some(value) = html[at..].trim_start_matches(blank).strip_prefix('=') else {
            continue;
        };
        let value = value.trim_start_matches(blank);
        let start = html.len() - value.len();
        let (url, len) = match value.chars().next() {
            Some(quote @ ('"' | '\'')) => {
                // One that is never closed is in a tag that is not either.
                let Some((url, _)) = value[1..].split_once(quote) else {
                    continue;
                };
                (url, url.len() + 2)
            }
            _ => {
                let url = value
                    .split(|c: char| blank(c) || c == '>')
                    .next()
                    .unwrap_or_default();
                (url, url.len())
            }
        };
        at = start + len;
        if !opens_the_web_at_most(url) {
            out.push_str(&html[copied..start]);
            out.push_str("\"#\"");
            copied = at;
        }
    }
    (copied > 0).then(|| out + &html[copied..])
}

/// Whether an attribute's value has an entity in it other than `&amp;`: it may
/// stand for a character that keeps a target from being one to the web.
fn has_entity(value: &str) -> bool {
    value.replace("&amp;", "").split('&').skip(1).any(|rest| {
        let after = rest.trim_start_matches(|c: char| c.is_ascii_alphanumeric());
        let name = &rest[..rest.len() - after.len()];
        // These two need no semicolon.
        after.starts_with(';')
            || rest.starts_with('#')
            || ["quot", "nbsp"]
                .iter()
                .any(|bare| name.eq_ignore_ascii_case(bare))
    })
}

/// How far the `[label]:` of a definition reaches.
fn label_len(definition: &str) -> Option<usize> {
    let mut escaped = false;
    let end = definition.char_indices().skip(1).find(|&(_, c)| {
        let end = c == ']' && !escaped;
        escaped = c == '\\' && !escaped;
        end
    })?;
    definition[end.0..]
        .starts_with("]:")
        .then_some(end.0 + "]:".len())
}

fn range(node: &Node) -> Option<Range<usize>> {
    let position = node.position()?;
    Some(position.start.offset..position.end.offset)
}

fn longest_run(text: &str, of: char) -> usize {
    text.split(|c| c != of).map(str::len).max().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where the links of `source` lead, those in HTML included, as the text
    /// view would find them.
    fn destinations(source: &str) -> Vec<String> {
        fn visit(node: &Node, found: &mut Vec<String>) {
            match node {
                Node::Link(link) => found.push(link.url.clone()),
                Node::Definition(def) => found.push(def.url.clone()),
                Node::Html(html) => {
                    found.extend(html.value.to_ascii_lowercase().split("href=").skip(1).map(
                        |value| {
                            value
                                .trim_start()
                                .trim_start_matches(['"', '\''])
                                .split(['"', '\'', ' ', '\n', '>'])
                                .next()
                                .unwrap()
                                .to_string()
                        },
                    ))
                }
                _ => {}
            }
            for child in node.children().into_iter().flatten() {
                visit(child, found);
            }
        }
        let root = markdown::to_mdast(source, &markdown::ParseOptions::gfm()).unwrap();
        let mut found = Vec::new();
        visit(&root, &mut found);
        found
    }

    #[test]
    fn links_to_the_web_and_mail_are_left_as_they_are() {
        for source in [
            "[docs](https://example.com/a?b=c#d \"title\")",
            "[**bold** and `code`](http://example.com)",
            "<https://example.com/a>, https://example.com/b and www.example.com",
            "[mail](mailto:someone@example.com), someone@example.com",
            "[top](#) [a][r] [r]\n\n[r]: https://example.com 'title'",
            "<a href=\"https://example.com/?a=1&amp;b=2&c=3\">x</a> <A HREF='#'>y</A>",
            "![picture](picture.png) ![other](ssh://host/x.png)",
            "`[a](ssh://host)`\n\n```\n[a](ssh://host)\n<a href=\"ssh://host\">\n```\n",
            "\\[a](ssh:x) is text, and so is ssh://host/a",
            "| a | b |\n|---|---|\n| [x](https://example.com/) | y |\n",
            "",
        ] {
            assert_eq!(web_links_only(source), source);
        }
    }

    #[test]
    fn a_link_to_an_app_goes_nowhere_and_shows_its_target() {
        for (source, shown) in [
            ("[docs](ssh://host/a) rest", "[docs](#) `ssh://host/a` rest"),
            ("[**b**](ssh:x 'title').", "[**b**](#) `ssh:x`."),
            ("[](ssh:x)", "[](#) `ssh:x`"),
            ("[a b ]( <ssh:x y> )", "[a b ](#) `ssh:x y`"),
            ("[a\\]b](ssh:x)", "[a\\]b](#) `ssh:x`"),
            ("[a](s&#115;h:x)", "[a](#) `ssh:x`"),
            ("[`c`](ssh:a`b``c)`d`", "[`c`](#) ``` ssh:a`b``c ``` `d`"),
            ("[a](file:///etc/hosts)", "[a](#) `file:///etc/hosts`"),
            ("[a](C:\\\\x\\\\y.exe)", "[a](#) `C:\\x\\y.exe`"),
            ("see <ssh://host/a>!", "see `ssh://host/a`!"),
            ("`c`<ssh:x>`d`", "`c` `ssh:x` `d`"),
            ("[<b>x</b>](ssh:x)", "[<b>x</b>](#) `ssh:x`"),
            ("[a](<ssh:x>')", "[a](#) `` `ssh:x`' ``"),
            ("- one\n- [a](ssh:x)\n", "- one\n- [a](#) `ssh:x`\n"),
            (
                "| a |\n|---|\n| [x](ssh:a\\|b) |\n",
                "| a |\n|---|\n| [x](#) `ssh:a\\|b` |\n",
            ),
            (
                "[a][r], [r][], [R] and ![r]\n\n[r]: ssh:x 'title'\n\nend",
                "[a][r] `ssh:x`, [r][] `ssh:x`, [R] `ssh:x` and ![r]\n\n[r]: #\n\nend",
            ),
            ("[a\\]]\n\n[a\\]]:\n  ssh:x", "[a\\]] `ssh:x`\n\n[a\\]]: #"),
        ] {
            assert_eq!(web_links_only(source), shown, "for {source:?}");
        }
    }

    /// The parser panics on this one, as it would again in the text view.
    #[test]
    fn a_text_the_parser_dies_of_is_shown_as_its_source() {
        let source = "| a |\n|-|\n| \n> <";
        let read = || markdown::to_mdast(source, &markdown::ParseOptions::gfm()).is_ok();
        assert!(std::panic::catch_unwind(read).is_err());
        assert_eq!(web_links_only(source), format!("```\n{source}\n```"));
    }

    /// What they name is relative to something the desktop does not know.
    #[test]
    fn a_link_within_the_document_or_beside_it_goes_nowhere_quietly() {
        for (source, shown) in [
            ("[a](#heading)", "[a](#)"),
            ("[a](docs/setup.md#x:y)", "[a](#)"),
            ("[a](../run.sh) [b](/bin/sh)", "[a](#) [b](#)"),
            ("[a](\\\\\\\\host\\\\share)", "[a](#)"),
            ("[a](//host/share)", "[a](#)"),
            ("[a]()", "[a](#)"),
            ("[a]\n\n[a]: ./x.md\n", "[a]\n\n[a]: #\n"),
        ] {
            assert_eq!(web_links_only(source), shown, "for {source:?}");
        }
    }

    #[test]
    fn a_server_on_this_machine_is_a_web_link_without_its_scheme() {
        assert_eq!(
            web_links_only("[a](localhost:3000/x) <localhost:3000>\n\n[r]: 127.0.0.1:80"),
            "[a](<http://localhost:3000/x>) <http://localhost:3000>\n\n[r]: <http://127.0.0.1:80>",
        );
    }

    #[test]
    fn a_link_in_html_goes_to_the_web_or_nowhere() {
        for (source, shown) in [
            (
                "<a href=\"ssh://host\" title='t'>x</a> y",
                "<a href=\"#\" title='t'>x</a> y",
            ),
            (
                "<p><a HREF = ssh:x>x</a></p>",
                "<p><a HREF = \"#\">x</a></p>",
            ),
            ("<a href='docs/a.md'>x</a>", "<a href=\"#\">x</a>"),
            ("a <a href='ssh&#58;x'>x</a>", "a <a href=\"#\">x</a>"),
            ("a <a href='https://a/&quot'>x</a>", "a <a href=\"#\">x</a>"),
            // The rest of the HTML stays, whatever it looks like.
            (
                "<p>href=ssh:x <a href='https://a/?href=b' data-href=c>x</a><a href=ssh:x>y</a></p>",
                "<p>href=ssh:x <a href='https://a/?href=b' data-href=c>x</a><a href=\"#\">y</a></p>",
            ),
        ] {
            assert_eq!(web_links_only(source), shown, "for {source:?}");
        }
    }

    #[test]
    fn html_without_another_link_is_left_as_it_is() {
        for source in [
            "<p><a href=\"https://example.org/?href=abc\">x</a></p>",
            "<p><a href=\"https://example.org/?a=1&amp;href=ssh:x\">x</a></p>",
            "<p>Write href=foo, or &lt;a href=\"ssh:x\"&gt;.</p>",
            "<p data-href=\"ssh:x\" title=\"href=ssh:x\">x</p>",
            "<a name=\"top\"></a> <a id=x>y</a>",
            "<!-- <a href=\"ssh:x\">x</a> -->",
            "<pre>Vec&lt;T&gt; and\n<a href=\"https://a/\">x</a></pre>",
            "<pre>href=ssh:x</pre>",
            "<p><a href=\" https://a/ \">x</a></p>",
            "<table><tr><td>a > b</td></tr></table>",
        ] {
            assert_eq!(web_links_only(source), source);
        }
    }

    /// Where it cannot be told which link is meant, the tags are shown.
    #[test]
    fn html_that_cannot_be_put_right_is_shown_as_its_source() {
        for (source, shown) in [
            // In a quote, where the `>` of the second line is not in the tag.
            (
                "> <p><a href\n> ='ssh:x'>x</a></p>\n\n[y](https://a/)",
                "> &lt;p>&lt;a href\n> ='ssh:x'>x&lt;/a>&lt;/p>\n\n[y](https://a/)",
            ),
            // The tag begins in an escaped text.
            (
                "<pre>&lt;a href=ssh:x&gt;</pre>",
                "&lt;pre>&lt;a href=ssh:x&gt;&lt;/pre>",
            ),
            // What it holds is Markdown then.
            (
                "<p =x>\n[a](ssh:x)\n</p>",
                "&lt;p =x>\n[a](#) `ssh:x`\n&lt;/p>",
            ),
        ] {
            assert_eq!(web_links_only(source), shown, "for {source:?}");
        }
    }

    /// Clicked in the text view itself, which reads HTML in a way of its own.
    #[gpui::test]
    fn the_text_view_finds_no_other_link_in_html(cx: &mut gpui::TestAppContext) {
        use gpui::IntoElement as _;
        let view = |text: SharedString| {
            move |_: &mut Window, _: &mut App| {
                gpui_component::text::TextView::markdown("text", text.clone()).into_any_element()
            }
        };
        let sources = [
            "<p><a href=\"URL\">one two three</a></p>",
            "<p><svg><a xlink:href=\"URL\">one two three</a></svg></p>",
            // A tag begins in an attribute's value.
            "<p title=\"x&gt;&lt;a\" href=\"URL\">one two three</p>",
            "<p title=\"x&gt;&lt;svg&gt;&lt;a\" xlink:href=\"URL\">one two three</p>",
            // An attribute's name is read as a value.
            "<p><a href=\"\" =\"URL\">one two three</a></p>",
            // A tag begins in a text, and has the `href` from there,
            "<pre>&lt;a HREF=\"URL\"&gt;one two three&lt;/a&gt;</pre>",
            "<pre>&lt;a h<!-- -->r&#101;f=\"URL\"&gt;one two three&lt;/a&gt;</pre>",
            "<p><svg><style>&lt;/style&gt;&lt;/svg&gt;&lt;a h <!-- --> ref=\"URL\"&gt;one two three",
            // or after a quote, from the name of a tag, or an attribute's name
            // or value.
            "<pre>&lt;a title=\"</pre><b\"href=URL>one two three</b>",
            "<pre>&lt;a title=\"</pre><b \"href=URL>one two three</b>",
            "<pre>&lt;a title=\"</pre><b title=\"x href=URL y\">one two three</b>",
        ];
        // The double escape is one the view undoes twice.
        let escaped = "<p><a href=\"ssh&amp;#58;URL\">one two three</a></p>";
        for (i, source) in sources.iter().chain([&escaped]).enumerate() {
            let (url, name) = (format!("ssh:{i}"), i.to_string());
            let source = match source.contains("&amp;") {
                true => source.replace("URL", &name),
                false => source.replace("URL", &url),
            };
            let (opened, _) = clicks::everywhere(cx, view(web_links_only_cached(&source)));
            assert!(!opened.contains(&url), "{source}: {opened:?}");
            let (opened, _) = clicks::everywhere(cx, view(source.clone().into()));
            assert!(opened.contains(&url), "{source} is a link: {opened:?}");
        }
    }

    #[test]
    fn html_with_an_escape_and_no_image_is_no_image() {
        for html in [
            "<pre>let x: Vec&lt;u8&gt; = 1 &lt; 2;</pre>",
            "<details><summary>The image</summary>x &lt; y</details>",
            "<p align=\"center\" title=\"an image\">1 &lt; 2</p>",
            "<p title=\"a &lt; b\">x</p>",
            "</b>",
        ] {
            assert!(has_no_image(html), "{html}");
        }
        for html in [
            "<img>",
            "<p><IMAGE src=\"x.png\"></p>",
            "<svg><image/></svg>",
            "<a href=\"https://example.com/&gt;&lt;img/\" src=\"x.png\">x</a>",
        ] {
            assert!(!has_no_image(html), "{html}");
        }
    }

    /// The target is in the text once, and would be in what is shown as often
    /// as there are links to it.
    #[test]
    fn many_links_to_one_target_do_not_blow_the_text_up() {
        let target = format!("ssh:{}", "x".repeat(190));
        let source = format!("[r]: {target}\n\n{}", "[r] ".repeat(2_000));
        let shown = web_links_only(&source);
        let most = 5 * source.len() + (64 << 10);
        assert!(shown.len() <= most, "{} of {most}", shown.len());
        assert!(shown.starts_with(&format!("[r]: #\n\n[r] `{target}`")));
        assert_eq!(destinations(&shown), ["#"]);

        // Nor twice over, with a target that is one only after the first time.
        let later = source.replace("[r]", "[s]");
        let source = format!("{source}\n\n<p =x>\n# title\n{later}");
        let shown = web_links_only(&source);
        let most = 5 * source.len() + (65 << 10);
        assert!(shown.contains("\n[s]: #\n"), "it has become one");
        assert!(shown.len() <= most, "{} of {most}", shown.len());
        assert_eq!(destinations(&shown), ["#", "#"]);
    }

    /// Whatever the text, no link in what is shown leads to an app: put
    /// together from the pieces Markdown is read by, in every order.
    #[test]
    fn no_arrangement_of_links_leads_to_an_app() {
        let pieces = [
            "[",
            "]",
            "(",
            ")",
            "](ssh:x)",
            "[a](",
            "[a]: ssh:x",
            "<ssh:x>",
            "<a href=",
            "ssh:x",
            "'",
            "\"",
            ">",
            "`",
            "\\",
            "\n",
            "\n\n",
            "> ",
            "| a |\n|-|\n| ",
            "&#58;",
            "https://a/",
            "#",
            "!",
            "- ",
            "<",
        ];
        let mut wrong = Vec::new();
        const DEPTH: u32 = 3;
        for i in 0..pieces.len().pow(DEPTH) {
            let mut n = i;
            let mut source = String::new();
            for _ in 0..DEPTH {
                source.push_str(pieces[n % pieces.len()]);
                n /= pieces.len();
            }
            let shown = web_links_only(&source);
            if destinations(&shown)
                .iter()
                .any(|to| to != "#" && web_target(to).is_none())
            {
                wrong.push((source, shown));
            }
        }
        assert_eq!(wrong, Vec::<(String, String)>::new());
    }

    #[test]
    fn a_long_target_is_shown_shortened() {
        let shown = web_links_only(&format!("[a](ssh://host/{})", "x".repeat(5000)));
        assert!(shown.starts_with("[a](#) `ssh://host/xxx"));
        assert!(shown.len() < 2 * TARGET_MAX, "{shown}");
    }

    #[test]
    fn the_remembered_text_is_the_rewritten_one() {
        for _ in 0..2 {
            assert_eq!(web_links_only_cached("[a](ssh:x)"), "[a](#) `ssh:x`");
            assert_eq!(web_links_only_cached("[b](ssh:x)"), "[b](#) `ssh:x`");
        }
    }
}

/// Every link of a view, found by clicking all over it.
#[cfg(test)]
pub(crate) mod clicks {
    use gpui::{
        AnyElement, App, Context, IntoElement, Modifiers, ParentElement as _, Render, Styled as _,
        TestAppContext, VisualTestContext, Window, div, point, px, size,
    };

    use crate::core::config::Config;
    use crate::ui::i18n::{L10nKey, t};

    type Build = Box<dyn Fn(&mut Window, &mut App) -> AnyElement>;

    struct Shown(Build);

    impl Render for Shown {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child((self.0)(window, cx))
        }
    }

    /// What the desktop was handed, and what the user was asked about first and
    /// declined, by clicks all over what `build` draws.
    pub(crate) fn everywhere(
        cx: &mut TestAppContext,
        build: impl Fn(&mut Window, &mut App) -> AnyElement + 'static,
    ) -> (Vec<String>, Vec<String>) {
        crate::core::config::pin_test_config_dir();
        cx.update(|cx| {
            if !cx.has_global::<Config>() {
                gpui_component::init(cx);
                cx.set_global(Config::default());
            }
            crate::ui::theme::apply_theme(None, cx);
        });
        let window = cx.add_window(|_, _| Shown(Box::new(build)));
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        // High enough for the question; what is clicked is the top left of it.
        vcx.simulate_resize(size(px(800.), px(800.)));
        vcx.run_until_parked();

        let (mut opened, mut asked) = (Vec::new(), Vec::new());
        for y in (4..200).step_by(8) {
            for x in (4..400).step_by(8) {
                let at = point(px(x as f32), px(y as f32));
                vcx.simulate_click(at, Modifiers::none());
                if let Some((_, target)) = vcx.pending_prompt() {
                    if !asked.contains(&target) {
                        asked.push(target);
                    }
                    vcx.simulate_prompt_answer(t(L10nKey::Cancel));
                    vcx.run_until_parked();
                }
                if let Some(url) = vcx.opened_url()
                    && !opened.contains(&url)
                {
                    opened.push(url);
                }
            }
        }
        (opened, asked)
    }
}
