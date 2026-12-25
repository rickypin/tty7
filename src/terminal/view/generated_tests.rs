//! Tab at a word whose candidates a command has to be asked for: what it
//! prints is offered, and with nothing from it the line stays in the editor,
//! as it does when there was nothing to ask.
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

/// The Tab found nothing, and `line` is still the editor's to finish.
fn assert_line_stays(
    cx: &mut TestAppContext,
    window: &WindowHandle<TerminalView>,
    daemon: &mut Stream,
    line: &str,
) {
    window
        .update(cx, |view, _, _| {
            assert!(view.completion.is_none(), "{line}");
            assert!(view.input_active(), "{line}");
            assert_eq!(view.cmd.text(), line);
        })
        .unwrap();
    assert_eq!(sent(daemon), "", "{line}");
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
fn with_nothing_from_its_generators_the_line_stays_in_the_editor(cx: &mut TestAppContext) {
    let bare = package("");
    let (window, mut daemon) = pane_in(cx, bare.path());
    tab(cx, &window, "npm run ");
    until(cx, &window, "the menu to close", |view| {
        view.completion.is_none()
    });
    assert_line_stays(cx, &window, &mut daemon, "npm run ");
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
    // No menu to wait in, and no file's name in place of a package's.
    assert_line_stays(cx, &window, &mut daemon, "yarn why ");
}

/// A directory that does not answer is named, where the Tab would otherwise do
/// nothing and not say why.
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

/// The menu is there for as long as one of them may still have something, and
/// what the others had is no reason to give the line away.
#[gpui::test]
fn the_menu_waits_for_every_generator(cx: &mut TestAppContext) {
    let bare = tempfile::tempdir().unwrap();
    let (window, mut daemon) = pane_in(cx, bare.path());
    window
        .update(cx, |view, _, cx| {
            view.cmd.set("brew install ");
            let menu = CompletionSession::new(13, String::new(), Vec::new(), 2);
            let generation = view.open_completion(menu);
            view.completion_merge(generation, Vec::new(), cx);
            assert!(view.completion.is_some(), "one is still out");
            view.completion_merge(generation, Vec::new(), cx);
        })
        .unwrap();
    assert_line_stays(cx, &window, &mut daemon, "brew install ");
}
