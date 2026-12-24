//! A pane's history is replaced under whatever is open on it, when a load
//! finishes or the shell moves to another machine. What was picked from the
//! old list stays what it was, or is let go of.
#![cfg(test)]

use super::*;
use crate::daemon::protocol::{ClientMsg, DaemonMsg, RemoteKind};
use crate::daemon::transport::Stream;
use crate::terminal::history::History;
use gpui::TestAppContext;

/// A pane at a prompt its editor holds.
fn pane(cx: &mut TestAppContext) -> (gpui::WindowHandle<TerminalView>, Stream) {
    crate::core::config::pin_test_config_dir();
    cx.executor().allow_parking();
    let (client_side, mut daemon) = test_stream_pair();
    cx.update(|cx| {
        gpui_component::init(cx);
        cx.set_global(Config::default());
    });
    let window = cx.add_window(|window, cx| {
        let terminal = RemoteTerminal::from_stream(client_side, TermSize::new(80, 24))
            .expect("link-backed terminal");
        TerminalView::with_terminal(terminal, 1, window, cx)
    });
    DaemonMsg::Prompt {
        active: true,
        at_prompt: true,
        last_exit: None,
    }
    .encode(&mut daemon)
    .unwrap();
    wait_for(cx, &window, "the editor to take the prompt", |view| {
        view.input_active()
    });
    (window, daemon)
}

fn wait_for(
    cx: &mut TestAppContext,
    window: &gpui::WindowHandle<TerminalView>,
    what: &str,
    ready: fn(&TerminalView) -> bool,
) {
    for _ in 0..1000 {
        cx.run_until_parked();
        if window.update(cx, |view, _, _| ready(view)).unwrap() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("waited in vain for {what}");
}

/// The pane's shell is on `target` from here on. Nothing the view has started
/// is let run meanwhile, a history load above all.
fn reach(
    cx: &mut TestAppContext,
    window: &gpui::WindowHandle<TerminalView>,
    daemon: &mut Stream,
    target: &str,
) {
    DaemonMsg::RemoteContext(Some(RemoteContext {
        kind: RemoteKind::Ssh,
        argv: vec!["ssh".into(), target.into()],
        target: target.into(),
    }))
    .encode(daemon)
    .unwrap();
    for _ in 0..1000 {
        let there = window
            .update(cx, |view, _, _| view.remote_context().is_some())
            .unwrap();
        if there {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("the pane never heard where its shell is");
}

/// Everything the pane has written so far. A mark of the test's own closes the
/// list, so an empty one is an answer and not a wait that ran out.
fn written(
    cx: &mut TestAppContext,
    window: &gpui::WindowHandle<TerminalView>,
    daemon: &mut Stream,
) -> Vec<u8> {
    const MARK: &[u8] = b"\0end of what the pane wrote\0";
    window
        .update(cx, |view, _, _| view.terminal.write(MARK.to_vec()))
        .unwrap();
    let mut out = Vec::new();
    while !out.ends_with(MARK) {
        if let ClientMsg::Input(bytes) = ClientMsg::read(daemon).expect("the pane's link") {
            out.extend_from_slice(&bytes);
        }
    }
    out.truncate(out.len() - MARK.len());
    out
}

fn press(view: &mut TerminalView, chord: &str, cx: &mut Context<TerminalView>) {
    let ks = gpui::Keystroke::parse(chord).expect("a keystroke");
    view.handle_editor_key(&ks, cx);
}

fn list(entries: &[&str]) -> History {
    History {
        entries: entries.iter().map(|e| e.to_string()).collect(),
        counts: Default::default(),
        cwds: Default::default(),
        meta: Default::default(),
    }
}

/// What the pane holds before the load: `entries`, all worth the same.
fn seed(view: &mut TerminalView, entries: &[&str]) {
    view.history = list(entries).entries;
    view.rerank_history(None);
}

fn rows(view: &TerminalView) -> Vec<&str> {
    let menu = view.reverse_search.as_ref().expect("the menu is open");
    menu.matches()
        .iter()
        .map(|m| view.history[m.index].as_str())
        .collect()
}

fn selected(view: &TerminalView) -> Option<&str> {
    view.reverse_search
        .as_ref()
        .expect("the menu is open")
        .selected_line(&view.history)
}

/// Older than anything the pane had, among it a command that matches better
/// and one that matches as well.
const LOADED: [&str; 5] = [
    "rm -rf ./target",
    "git",
    "git push --force",
    "git status",
    "ls",
];

#[gpui::test]
fn the_menu_keeps_its_command_when_a_load_finishes(cx: &mut TestAppContext) {
    let accept: [(&str, &[u8]); 2] = [("enter", b""), ("cmd-enter", b"git status\r")];
    for (chord, sent) in accept {
        let (window, mut daemon) = pane(cx);
        window
            .update(cx, |view, _, cx| {
                seed(view, &["git status", "git diff", "make"]);
                press(view, "ctrl-r", cx);
                view.commit_text("git", cx);
                press(view, "down", cx);
                assert_eq!(rows(view), ["git diff", "git status"]);
                assert_eq!(selected(view), Some("git status"));

                view.install_loaded_history(list(&LOADED));
                assert_eq!(selected(view), Some("git status"));
                let mut listed = rows(view);
                listed.sort();
                assert_eq!(
                    listed,
                    ["git", "git diff", "git push --force", "git status"],
                    "the query goes over what came in as well"
                );

                press(view, chord, cx);
                assert!(view.reverse_search.is_none());
                let left = if chord == "enter" { "git status" } else { "" };
                assert_eq!(view.cmd.text(), left);
            })
            .unwrap();
        assert_eq!(written(cx, &window, &mut daemon), sent, "{chord}");
    }
}

/// In the app Cmd+Enter is a binding, and its action does not go through the
/// menu's own key handling.
#[gpui::test]
fn the_run_action_runs_the_command_picked_before_a_load(cx: &mut TestAppContext) {
    let (window, mut daemon) = pane(cx);
    window
        .update(cx, |view, _, cx| {
            seed(view, &["git status", "git diff", "make"]);
            press(view, "ctrl-r", cx);
            press(view, "down", cx);
            assert_eq!(selected(view), Some("git diff"));
            view.install_loaded_history(list(&LOADED));
            view.run_reverse_search_selection(cx);
        })
        .unwrap();
    assert_eq!(written(cx, &window, &mut daemon), b"git diff\r");
}

/// Nor is the command it opened on given up for a better match that came in.
#[gpui::test]
fn the_menu_stays_on_the_first_command_when_a_better_one_loads(cx: &mut TestAppContext) {
    let (window, mut daemon) = pane(cx);
    window
        .update(cx, |view, _, cx| {
            seed(view, &["make", "git status"]);
            press(view, "ctrl-r", cx);
            view.commit_text("gst", cx);
            assert_eq!(rows(view), ["git status"]);
            view.install_loaded_history(list(&["gst", "ls"]));
            assert_eq!(rows(view), ["gst", "git status"]);
            assert_eq!(selected(view), Some("git status"));
            press(view, "cmd-enter", cx);
        })
        .unwrap();
    assert_eq!(written(cx, &window, &mut daemon), b"git status\r");
}

/// The whole way: a shell gets to another machine, and Ctrl+R is there before
/// that machine's history is.
#[gpui::test]
fn a_menu_opened_ahead_of_the_first_load_fills_in(cx: &mut TestAppContext) {
    // Ahead of `pane`, which does it too: the entries are written first.
    crate::core::config::pin_test_config_dir();
    let far = crate::terminal::history::Scope::remote("reload-box");
    let often = std::iter::repeat_n("deploy staging", 20);
    for (ts, cmd) in (1..).zip(often.chain(["uptime", "deploy prod"])) {
        crate::terminal::history::append(&far, cmd, None, ts, Some(0));
    }
    // By how often as well, which the pane works out from the load.
    let listed: [(&str, &[&str]); 2] = [
        ("", &["deploy staging", "deploy prod", "uptime"]),
        ("dep", &["deploy staging", "deploy prod"]),
    ];
    for (query, listed) in listed {
        let (window, mut daemon) = pane(cx);
        reach(cx, &window, &mut daemon, "reload-box");
        window
            .update(cx, |view, _, cx| {
                view.follow_history_scope(cx);
                press(view, "ctrl-r", cx);
                view.commit_text(query, cx);
                assert_eq!(rows(view), [""; 0], "nothing is loaded yet");
            })
            .unwrap();
        wait_for(cx, &window, "the load", |view| view.history_ready);
        window
            .update(cx, |view, _, _| {
                assert_eq!(rows(view), listed, "{query:?}");
                assert_eq!(selected(view), Some("deploy staging"), "{query:?}");
            })
            .unwrap();
    }
}

/// Alt+. walks back through the last words one press at a time, taking back
/// the one before.
#[gpui::test]
fn a_last_word_walk_goes_on_from_its_entry_after_a_load(cx: &mut TestAppContext) {
    let (window, _daemon) = pane(cx);
    window
        .update(cx, |view, _, cx| {
            seed(view, &["cat one", "cat two", "cat three"]);
            view.commit_text("vi ", cx);
            press(view, "alt-.", cx);
            press(view, "alt-.", cx);
            assert_eq!(view.cmd.text(), "vi two");
            view.install_loaded_history(list(&["ls four", "ls five", "cat one", "cat two"]));
            assert_eq!(
                view.history,
                ["ls four", "ls five", "cat one", "cat two", "cat three"]
            );
            press(view, "alt-.", cx);
            assert_eq!(view.cmd.text(), "vi one");
            press(view, "alt-.", cx);
            assert_eq!(view.cmd.text(), "vi five");
        })
        .unwrap();
}

/// Another machine's list has nothing to do with the entry a walk was at, and
/// can be shorter.
#[gpui::test]
fn a_last_word_walk_ends_with_its_machine(cx: &mut TestAppContext) {
    let (window, mut daemon) = pane(cx);
    reach(cx, &window, &mut daemon, "walk-box");
    window
        .update(cx, |view, _, cx| {
            seed(view, &["cat one", "cat two", "cat three"]);
            view.commit_text("vi ", cx);
            press(view, "alt-.", cx);
            view.follow_history_scope(cx);
            assert!(view.history.is_empty(), "nothing is loaded yet");
            press(view, "alt-.", cx);
            assert_eq!(view.cmd.text(), "vi three");
        })
        .unwrap();
}

/// A command that begins with a space stays off the disk, as the shells have it,
/// and the pane it ran in can still bring it back.
#[gpui::test]
fn a_command_that_begins_with_a_space_stays_in_its_pane(cx: &mut TestAppContext) {
    let (window, _daemon) = pane(cx);
    window
        .update(cx, |view, _, cx| {
            for line in [" export TOKEN=kept-out", "echo written-down"] {
                view.cmd.set(line);
                view.submit_command(cx);
            }
            view.flush_pending_history();
            view.history_prev(cx);
            assert_eq!(view.cmd.text(), "echo written-down");
            view.history_prev(cx);
            assert_eq!(view.cmd.text(), " export TOKEN=kept-out");
        })
        .unwrap();

    let file = crate::core::config::config_path("history").expect("a config dir resolves");
    let written = std::fs::read_to_string(file).expect("the other command was recorded");
    assert!(written.contains("echo written-down"), "{written:?}");
    assert!(!written.contains("kept-out"), "{written:?}");
}

/// A list as it comes off the disk: every command with the time it last ran.
fn dated(entries: &[(&str, u64)]) -> History {
    let mut dated = list(&entries.iter().map(|(line, _)| *line).collect::<Vec<_>>());
    for (line, ts) in entries {
        dated.meta.insert(
            line.to_string(),
            crate::terminal::history::EntryMeta {
                ts: Some(*ts),
                exit: Some(0),
            },
        );
    }
    dated
}

/// What no file holds is still not the last thing that was run.
#[gpui::test]
fn a_command_that_is_not_written_down_keeps_its_place_in_a_load(cx: &mut TestAppContext) {
    let (window, _daemon) = pane(cx);
    window
        .update(cx, |view, _, _| {
            view.install_loaded_history(dated(&[
                (" first", 5),
                ("ls", 10),
                (" secret", 20),
                ("make", 30),
                (" last", 50),
            ]));
            view.install_loaded_history(dated(&[("ls", 10), ("make", 30), ("git push", 40)]));
            assert_eq!(
                view.history,
                [" first", "ls", " secret", "make", "git push", " last"]
            );
        })
        .unwrap();
}

/// A file from before still has the command, and the pane has run it since.
#[gpui::test]
fn a_later_run_is_not_undone_by_a_load(cx: &mut TestAppContext) {
    let (window, _daemon) = pane(cx);
    window
        .update(cx, |view, _, cx| {
            view.install_loaded_history(dated(&[(" deploy", 10), ("ls", 20)]));
            view.cmd.set(" deploy");
            view.submit_command(cx);
            view.history_meta.get_mut(" deploy").unwrap().exit = Some(1);

            view.install_loaded_history(dated(&[(" deploy", 10), ("ls", 20)]));
            assert_eq!(view.history, ["ls", " deploy"]);
            assert_eq!(
                view.history_meta.get(" deploy").and_then(|m| m.exit),
                Some(1)
            );
        })
        .unwrap();
}

/// The far end's shell keeps no times and drops its oldest commands. What it
/// dropped is not the latest, nor does it hold up what is.
#[gpui::test]
fn a_command_the_shell_has_dropped_stays_the_oldest(cx: &mut TestAppContext) {
    let (window, _daemon) = pane(cx);
    window
        .update(cx, |view, _, _| {
            let mut first = dated(&[("oldest", 0), ("old", 0), (" secret", 20)]);
            let mut second = dated(&[("old", 0), ("make", 30)]);
            for untimed in [&mut first, &mut second] {
                untimed.meta.retain(|_, meta| meta.ts != Some(0));
            }
            view.install_loaded_history(first);
            view.install_loaded_history(second);
            assert_eq!(view.history, ["old", "oldest", " secret", "make"]);
        })
        .unwrap();
}

/// The far end's clock is ahead, and so is all it has.
#[gpui::test]
fn what_runs_during_a_load_is_the_latest_by_any_clock(cx: &mut TestAppContext) {
    let (window, _daemon) = pane(cx);
    window
        .update(cx, |view, _, _| {
            view.install_loaded_history(dated(&[(" before", 90), ("echo mine", 100)]));
            view.history_load_began = Some(100);
            view.install_loaded_history(dated(&[("ls", 80), ("make", 150)]));
            assert_eq!(view.history, ["ls", " before", "make", "echo mine"]);
        })
        .unwrap();
}
