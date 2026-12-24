//! What a URL on the grid may open, and how it reads when it is shown.
//!
//! Whatever reaches a pane can put a link there — a remote program, or a file
//! someone `cat`s — and an OSC 8 link shows one text while it opens another.
//! A URL handed to the desktop starts whichever app has claimed its scheme, so
//! what a click does depends on the scheme, and a target is shown with
//! nothing in it left unseen. `ui::links` holds links from elsewhere to it.

use tty7_core::core::tool_operation::visible;

use super::loopback::parse_loopback_url;
use super::search::drive_root;
use crate::ui::i18n::{L10nKey, t_fmt};

/// The longest target that is asked about, in bytes: more is not read before it
/// is agreed to. Whether the window has room for one is `prompt::shows_whole`'s
/// to say.
const MAX_ASKED: usize = 1000;

/// What decides whether a URL is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UrlKind {
    /// The browser's or the mail app's, which take links from anyone: it opens.
    /// A bare `localhost:3000/a` is one, as [`parse_loopback_url`] reads it.
    Web,
    /// `file:`. It names a file on one machine, which need not be this one.
    File,
    /// Any other scheme, or none: the user is asked first.
    Other,
}

impl UrlKind {
    pub fn of(url: &str) -> Self {
        // Openers and parsers skip blanks and controls in front of a scheme,
        // or inside it, so neither may hide which one it is.
        let scheme: String = url
            .split_once(':')
            .map_or("", |(scheme, _)| scheme)
            .chars()
            .filter(|c| !c.is_whitespace() && !c.is_control())
            .collect();
        // No URL has these in it as they are. An opener may end the URL there
        // and take the rest for something else.
        let well_formed = !url.contains(|c: char| c.is_whitespace() || c.is_control() || c == '"');
        match scheme.to_ascii_lowercase().as_str() {
            "file" => UrlKind::File,
            "http" | "https" | "ftp" | "mailto" if well_formed => UrlKind::Web,
            // What stands before its colon is a host, not a scheme.
            _ if well_formed && parse_loopback_url(url).is_some() => UrlKind::Web,
            _ => UrlKind::Other,
        }
    }
}

/// What to hand the desktop for `url` when it is a [`UrlKind::Web`] one: the
/// URL, or a bare loopback address with the scheme it was read as having.
pub(crate) fn web_target(url: &str) -> Option<String> {
    (UrlKind::of(url) == UrlKind::Web).then(|| match parse_loopback_url(url) {
        Some(loopback) => loopback.normalized(),
        None => url.to_string(),
    })
}

/// A `file:` URL, taken apart.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct FileUrl {
    host: Option<String>,
    /// The path, decoded. A Windows one starts at its drive letter: the slash
    /// a URL puts before that is not part of it.
    pub path: String,
    /// The URL as it was read, without its host: what the desktop is given for
    /// a file here, so that it cannot read another one out of it.
    pub url: String,
    /// Whether Windows takes it for a share, `//server/…`, on the machine the
    /// path names. The parser drops the slashes that say so.
    share: bool,
}

impl FileUrl {
    /// `None` for one that names no path tty7 can look up: not valid, not
    /// UTF-8, or with control characters in it.
    pub fn parse(raw: &str) -> Option<Self> {
        let mut url = url::Url::parse(raw).ok()?;
        if url.scheme() != "file" {
            return None;
        }
        let separator = |c: char| matches!(c, '/' | '\\');
        let slashes = raw
            .split_once(':')?
            .1
            .chars()
            .filter(|c| !c.is_control())
            .take_while(|&c| separator(c))
            .count();
        let path = percent_encoding::percent_decode_str(url.path())
            .decode_utf8()
            .ok()?;
        if path.contains(char::is_control) {
            return None;
        }
        // Two of them go before a host, and a third starts the path.
        let share = slashes > 3 || path.chars().nth(1).is_some_and(separator);
        let path = path
            .strip_prefix('/')
            .filter(|path| drive_root(path).is_some())
            .unwrap_or(&path)
            .to_string();
        let host = url.host_str().map(str::to_string);
        url.set_host(None).ok()?;
        Some(Self {
            host,
            path,
            url: url.into(),
            share,
        })
    }

    /// Whether it names a file on the machine called `machine`, which is a
    /// `windows` one or not.
    pub fn is_on(&self, machine: &str, windows: bool) -> bool {
        let here = self
            .host
            .as_deref()
            .is_none_or(|host| host.eq_ignore_ascii_case(machine));
        here && !(windows && self.share)
    }

    /// Whether it is written the Windows way: with a drive, or for the share
    /// Windows reaches a WSL distro's files by. In a WSL pane such a URL is
    /// meant for the Windows side.
    pub fn is_for_windows(&self) -> bool {
        drive_root(&self.path).is_some()
            || self
                .host
                .as_deref()
                .is_some_and(|host| matches!(host, "wsl$" | "wsl.localhost"))
    }
}

/// The whole of `url` as the question about it shows it, or `None` for one too
/// long to be shown whole.
pub(super) fn whole_target(url: &str) -> Option<String> {
    let (shown, whole) = visible(url, MAX_ASKED, false);
    whole.then_some(shown)
}

/// `url` as the label for a hovered link shows it. One over `max` bytes is cut,
/// and the label says so and names the host, which a long user name in front of
/// it would otherwise push out of sight.
pub(crate) fn label(url: &str, max: usize) -> String {
    let (shown, whole) = visible(url, max, false);
    if whole {
        return shown;
    }
    let count = url.chars().count().to_string();
    let host = url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(|host| visible(host, max, false).0));
    // The target goes in last: it may have a `{…}` of its own.
    match host {
        Some(host) => t_fmt(
            L10nKey::LinkTargetCutWithHost,
            &[("count", &count), ("host", &host), ("target", &shown)],
        ),
        None => t_fmt(
            L10nKey::LinkTargetCut,
            &[("count", &count), ("target", &shown)],
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_and_mail_links_open_without_a_question() {
        for url in [
            "http://example.com",
            "HTTPS://example.com/%22",
            "https://例え.jp/",
            "ftp://example.com/pub",
            "mailto:me@example.com?subject=hi",
            "localhost:3000/app",
            "127.0.0.1:3000",
            "[::1]:3000/?q=1",
        ] {
            assert_eq!(UrlKind::of(url), UrlKind::Web, "{url}");
        }
        for url in [
            "vscode://file/a",
            "ssh://box",
            "x-man-page://ls",
            "javascript:void(0)",
            "httpsx://example.com",
            "C:\\a.txt",
            "/a/b",
            "example.com",
            "",
            "https://example.com/a b",
            "https://example.com/\u{85}",
            "https://example.com/\"",
            "localhost",
            "localhost:app",
            "localhost:3000/\"",
            "localhost.example.com:3000",
        ] {
            assert_eq!(UrlKind::of(url), UrlKind::Other, "{url}");
        }
    }

    #[test]
    fn a_file_url_is_one_however_it_is_written() {
        for url in [
            "file:///a",
            "FILE:/a",
            " file:///a",
            "fi\tle:///a",
            "\u{a0}file:///a b\"",
        ] {
            assert_eq!(UrlKind::of(url), UrlKind::File, "{url:?}");
        }
    }

    #[test]
    fn a_file_url_gives_up_its_path_and_its_machine() {
        let file = |url: &str| FileUrl::parse(url).unwrap();
        assert_eq!(file("file:///a%20b/c#L3").path, "/a b/c");
        assert_eq!(file("file:///C:/a.txt").path, "C:/a.txt");
        assert!(FileUrl::parse("file:///%FF").is_none());
        assert!(FileUrl::parse("file:///a%0Ab").is_none());
        assert!(FileUrl::parse("https://example.com/a").is_none());

        for url in ["file:///a", "file://localhost/a", "file://Mine/a"] {
            assert!(file(url).is_on("mine", false), "{url}");
            assert!(file(url).is_on("mine", true), "{url}");
            assert_eq!(file(url).url, "file:///a", "{url}");
        }
        assert!(!file("file://other/a").is_on("mine", false));
        // A share, whether the URL calls it a host or a path.
        for url in [
            "file:////other/a",
            "file:\\\\\\\\other\\a",
            "file:///%5C%5Cother%5Ca",
        ] {
            assert!(!file(url).is_on("mine", true), "{url}");
            assert!(file(url).is_on("mine", false), "{url}");
        }
    }

    #[test]
    fn a_file_url_from_wsl_for_the_windows_side_is_told_apart() {
        for (url, windows) in [
            ("file:///C:/Users/me/a.html", true),
            ("file://wsl.localhost/Ubuntu/home/me/a.html", true),
            ("file://wsl$/Ubuntu/home/me/a.html", true),
            ("file:///home/me/a.html", false),
            ("file://desktop/home/me/a.html", false),
        ] {
            assert_eq!(FileUrl::parse(url).unwrap().is_for_windows(), windows);
        }
    }

    #[test]
    fn only_a_web_link_has_a_web_target() {
        for (url, target) in [
            ("https://example.com/a", Some("https://example.com/a")),
            (
                "mailto:someone@example.com",
                Some("mailto:someone@example.com"),
            ),
            ("localhost:3000/a", Some("http://localhost:3000/a")),
            ("file:///etc/hosts", None),
            ("vscode://settings", None),
            ("https://example.com/\" --x", None),
            ("docs/setup.md", None),
            ("//host/share", None),
            ("#top", None),
            ("", None),
        ] {
            assert_eq!(web_target(url).as_deref(), target, "{url}");
        }
    }

    #[test]
    fn a_label_leaves_nothing_unseen_and_says_when_it_is_cut() {
        crate::ui::i18n::set_locale("en");
        assert_eq!(label("https://a.example/x", 60), "https://a.example/x");
        assert_eq!(
            label("https://a.example/\u{202e}x\u{7f}", 60),
            "https://a.example/<U+202E>x<U+007F>"
        );
        let hidden = format!("https://a.example{}@b.example/", "0".repeat(100));
        let cut = label(&hidden, 60);
        assert!(cut.starts_with("https://a.example00"), "{cut}");
        assert!(cut.contains('…'), "{cut}");
        assert!(cut.contains("b.example"), "{cut}");
        assert!(cut.contains("128"), "{cut}");
        let cut = label(&format!("mailto:{{count}}{}", "a".repeat(100)), 60);
        assert!(cut.starts_with("mailto:{count}aaa"), "{cut}");
        assert!(cut.contains("114"), "{cut}");
    }

    #[test]
    fn the_question_shows_all_of_a_target_or_there_is_none() {
        let url = format!("vscode://{}", "a".repeat(MAX_ASKED - 9));
        assert_eq!(whole_target(&url).as_deref(), Some(url.as_str()));
        assert_eq!(whole_target(&format!("{url}a")), None);
        // Counted as it is shown, not as it is written.
        assert_eq!(whole_target(&"\u{202e}".repeat(MAX_ASKED / 4)), None);
    }
}
