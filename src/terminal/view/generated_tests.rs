//! Tab at a word whose candidates a command has to be asked for: what it
//! prints is offered, and with nothing from it the shell gets the Tab, as it
//! does when there was nothing to ask.
#![cfg(all(test, unix))]

use super::*;
use crate::daemon::protocol::{ClientMsg, DaemonMsg};
use crate::daemon::transport::Stream;
use crate::terminal::local_fs::dead::Mount;
use gpui::{TestAppContext, WindowHandle};
use std::path::Path;
use std::time::Duration;

/// A pane at its prompt in `cwd`.
fn pane_in(cx: &mut TestAppContext, cwd: &Path) -> (WindowHandle<TerminalView>, Stream) {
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
    for msg in [
        DaemonMsg::Cwd(cwd.to_path_buf()),
        DaemonMsg::Prompt {
            active: true,
            at_prompt: true,
            last_exit: None,
        },
    ] {
        msg.encode(&mut daemon).unwrap();
    }
    until(cx, &window, "the pane to be at its prompt", |view| {
        view.input_active() && view.local_cwd().as_deref() == Some(cwd)
    });
    (window, daemon)
}

fn until(
    cx: &mut TestAppContext,
    window: &WindowHandle<TerminalView>,
    what: &str,
    so: impl Fn(&TerminalView) -> bool,
) {
    for _ in 0..4000 {
        cx.run_until_parked();
        if window.update(cx, |view, _, _| so(view)).unwrap() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("waited too long for {what}");
}

fn tab(cx: &mut TestAppContext, window: &WindowHandle<TerminalView>, line: &str) {
    window
        .update(cx, |view, _, cx| {
            view.cmd.set(line);
            view.tab_pressed(true, cx);
        })
        .unwrap();
}

/// What the pane has sent to its shell by now.
fn sent(daemon: &mut Stream) -> String {
    daemon
        .set_read_timeout(Some(Duration::from_millis(150)))
        .unwrap();
    let mut out = Vec::new();
    while let Ok(msg) = ClientMsg::read(daemon) {
        if let ClientMsg::Input(bytes) = msg {
            out.extend_from_slice(&bytes);
        }
    }
    String::from_utf8(out).unwrap()
}

/// A package of its own: `npm run` looks for one in the directories above,
/// too.
fn package(scripts: &str) -> tempfile::TempDir {
    let package = tempfile::tempdir().unwrap();
    let json = format!(r#"{{"scripts": {{{scripts}}}}}"#);
    std::fs::write(package.path().join("package.json"), json).unwrap();
    package
}

#[gpui::test]
fn a_package_s_scripts_come_into_the_menu(cx: &mut TestAppContext) {
    let package = package(r#""build": "tsc", "test": "jest""#);
    let (window, mut daemon) = pane_in(cx, package.path());
    tab(cx, &window, "npm run ");
    until(cx, &window, "the scripts", |view| {
        let menu = view.completion.as_ref().expect("the menu stays open");
        menu.pending_generators == 0
    });
    let offered = window
        .update(cx, |view, _, _| {
            let menu = view.completion.as_ref().unwrap();
            menu.all.iter().map(|c| c.text.clone()).collect::<Vec<_>>()
        })
        .unwrap();
    assert_eq!(offered, ["test", "build"]);
    assert_eq!(sent(&mut daemon), "");
}

#[gpui::test]
fn with_nothing_from_its_generators_the_tab_goes_to_the_shell(cx: &mut TestAppContext) {
    let bare = package("");
    let (window, mut daemon) = pane_in(cx, bare.path());
    tab(cx, &window, "npm run ");
    until(cx, &window, "the menu to close", |view| {
        view.completion.is_none()
    });
    assert_eq!(sent(&mut daemon), "npm run \t");
}

/// The answer may be a second away, and the line is the user's meanwhile.
#[gpui::test]
fn a_line_that_has_moved_on_is_not_taken_to_the_shell(cx: &mut TestAppContext) {
    let bare = package("");
    let (window, mut daemon) = pane_in(cx, bare.path());
    tab(cx, &window, "npm run ");
    window
        .update(cx, |view, _, _| view.cmd.set("npm run build"))
        .unwrap();
    until(cx, &window, "the menu to close", |view| {
        view.completion.is_none()
    });
    let line = window.update(cx, |view, _, _| view.cmd.text()).unwrap();
    assert_eq!(line, "npm run build");
    assert_eq!(sent(&mut daemon), "");
}

/// `yarn why` has a generator whose output tty7 can do nothing with.
#[gpui::test]
fn a_generator_that_is_not_run_does_not_hold_the_tab(cx: &mut TestAppContext) {
    let bare = tempfile::tempdir().unwrap();
    std::fs::write(bare.path().join("notes.md"), b"").unwrap();
    let (window, mut daemon) = pane_in(cx, bare.path());
    tab(cx, &window, "yarn why ");
    let waits = window
        .update(cx, |view, _, _| view.completion.is_some())
        .unwrap();
    assert!(!waits, "there is nothing to wait for");
    assert_eq!(sent(&mut daemon), "yarn why \t");
}

/// Nor does it take the line to a shell that would hang.
#[gpui::test]
fn without_a_generator_to_run_the_directory_has_to_answer_too(cx: &mut TestAppContext) {
    let bare = tempfile::tempdir().unwrap();
    let (window, mut daemon) = pane_in(cx, bare.path());
    let mount = Mount::at(bare.path(), Duration::ZERO);
    // The first Tab finds out, and the second is told.
    for _ in 0..2 {
        tab(cx, &window, "yarn why ");
        until(cx, &window, "the notice", |view| {
            view.remote_completion_notice.is_some()
        });
        let line = window
            .update(cx, |view, _, _| {
                view.remote_completion_notice = None;
                view.cmd.text()
            })
            .unwrap();
        assert_eq!(line, "yarn why ");
    }
    assert_eq!(mount.asked(), 1);
    assert_eq!(sent(&mut daemon), "");
}

/// One that does not come back may be stuck in the directory, whenever the
/// others are done.
#[gpui::test]
fn every_generator_has_to_answer_before_the_shell_gets_the_tab(cx: &mut TestAppContext) {
    let nothing = || Some(Vec::new());
    for (answers, left) in [
        ([nothing(), nothing()], ""),
        ([None, nothing()], "brew install "),
        ([nothing(), None], "brew install "),
    ] {
        let bare = tempfile::tempdir().unwrap();
        let (window, mut daemon) = pane_in(cx, bare.path());
        let what = format!("{answers:?}");
        let line = window
            .update(cx, |view, _, cx| {
                view.cmd.set("brew install ");
                let tab = TabPress {
                    line: view.cmd.text(),
                    cursor: view.cmd.cursor(),
                    forward: true,
                    prompt: view.terminal.prompt_cycle(),
                    dirs: view.tab_dirs(),
                };
                let menu = CompletionSession::new(13, String::new(), Vec::new(), 2);
                let generation = view.open_completion(menu);
                for answer in answers {
                    view.generator_came_back(generation, answer, tab.clone(), cx);
                }
                assert!(view.completion.is_none(), "{what}");
                view.cmd.text()
            })
            .unwrap();
        assert_eq!(line, left, "{what}");
        assert_eq!(sent(&mut daemon).is_empty(), !left.is_empty(), "{what}");
    }
}
