//! What reaches the shell when text the user did not type — a paste, a file's
//! name, a recalled command — goes from the pane to the prompt: nothing runs
//! before Enter, and Enter runs the line the editor showed.
#![cfg(test)]

use super::*;
use crate::daemon::protocol::{ClientMsg, DaemonMsg};
use crate::daemon::transport::Stream;
use gpui::TestAppContext;

/// A pane at a prompt its editor holds, with the shell's bracketed paste on or
/// off.
fn pane_at_prompt(
    cx: &mut TestAppContext,
    bracketed: bool,
) -> (gpui::WindowHandle<TerminalView>, Stream) {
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
    if bracketed {
        DaemonMsg::Output(b"\x1b[?2004h".to_vec())
            .encode(&mut daemon)
            .unwrap();
    }
    send_marks(&mut daemon, NEW_PROMPT, true);
    for _ in 0..1000 {
        cx.run_until_parked();
        let ready = window
            .update(cx, |view, _, _| {
                view.input_active() && view.bracketed_paste() == bracketed
            })
            .unwrap();
        if ready {
            return (window, daemon);
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("the editor never took the prompt");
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

fn key(spec: &str) -> gpui::Keystroke {
    gpui::Keystroke::parse(spec).expect("a keystroke")
}

type Send = fn(&mut TerminalView, &mut Context<TerminalView>);

/// The ways a line leaves the editor for the shell's own prompt with nobody
/// having pressed Enter.
const HANDOVERS: [(&str, Send); 4] = [
    ("Tab", |view, cx| view.handoff_tab_to_shell(false, cx)),
    ("an Alt chord", |view, cx| {
        view.handle_editor_key(&key("alt-q"), cx)
    }),
    ("a function key", |view, cx| {
        view.handle_editor_key(&key("f3"), cx)
    }),
    ("the prompt editor turned off", |view, cx| {
        view.set_prompt_editor(false, cx)
    }),
];

#[gpui::test]
fn a_pasted_line_break_shows_in_the_editor_and_is_no_enter(cx: &mut TestAppContext) {
    for (text, shown) in [
        ("echo one\r", "echo one"),
        ("echo one\r\n", "echo one"),
        ("echo one\n", "echo one"),
        ("echo one\recho two", "echo one\necho two"),
        ("echo one\r\necho two\r\n", "echo one\necho two"),
        // Tabs and text of any script are the paste's own.
        ("\tprintf '%s' 中文 é\u{301}", "\tprintf '%s' 中文 é\u{301}"),
    ] {
        for (how, hand_over) in HANDOVERS {
            let (window, mut daemon) = pane_at_prompt(cx, true);
            window
                .update(cx, |view, _, cx| {
                    view.paste(text.to_string(), cx);
                    assert_eq!(view.cmd.text(), shown);
                    assert_eq!(view.line_notice, None, "{text:?} lost nothing");
                    hand_over(view, cx);
                    assert_eq!(view.line_notice, None);
                })
                .unwrap();
            let out = written(cx, &window, &mut daemon);
            assert!(!out.contains(&b'\r'), "{text:?} by {how}: {out:?}");
            if shown.contains('\n') {
                // A line of the shell's own cannot hold it, so it stays.
                assert!(out.is_empty(), "{text:?} by {how}: {out:?}");
            } else {
                let framed = format!("\x1b[200~{shown}\x1b[201~");
                assert!(out.starts_with(framed.as_bytes()), "{how}: {out:?}");
            }
        }
    }
}

#[gpui::test]
fn a_typed_line_is_still_handed_over_as_typing(cx: &mut TestAppContext) {
    for line in ["git ch".to_string(), format!("echo {}", "长".repeat(300))] {
        let (window, mut daemon) = pane_at_prompt(cx, true);
        window
            .update(cx, |view, _, cx| {
                view.commit_text(&line, cx);
                view.handoff_tab_to_shell(false, cx);
            })
            .unwrap();
        let typed = format!("{line}\t");
        assert_eq!(written(cx, &window, &mut daemon), typed.as_bytes());
    }
}

/// Typed at the shell's prompt, the tab in it would complete the line instead.
#[gpui::test]
fn a_recalled_line_with_a_tab_is_handed_over_as_a_paste(cx: &mut TestAppContext) {
    let (window, mut daemon) = pane_at_prompt(cx, true);
    window
        .update(cx, |view, _, cx| {
            view.cmd.set("cut -d'\t' -f1");
            view.cmd.move_home();
            view.handoff_tab_to_shell(false, cx);
        })
        .unwrap();
    let left = "\x1b[D".repeat(13);
    assert_eq!(
        String::from_utf8(written(cx, &window, &mut daemon)).unwrap(),
        format!("\x1b[200~cut -d'\t' -f1\x1b[201~{left}\t")
    );
}

#[gpui::test]
fn a_paste_leaves_control_characters_out_and_says_so(cx: &mut TestAppContext) {
    let pasted = ": a\u{3} b\u{1b}[201~\u{0}\u{7f}\tc\u{9b}d\n";
    let (window, mut daemon) = pane_at_prompt(cx, true);
    window
        .update(cx, |view, _, cx| {
            view.paste(pasted.to_string(), cx);
            assert_eq!(view.cmd.text(), ": a b[201~\tcd");
            assert_eq!(
                view.line_notice.as_deref(),
                Some(t_fmt(L10nKey::AppControlCharactersLeftOut, &[("n", "5")]).as_str())
            );
            view.submit_command(cx);
        })
        .unwrap();
    assert_eq!(
        written(cx, &window, &mut daemon),
        b"\x1b[200~: a b[201~\tcd\x1b[201~\r",
        "what runs is what was shown"
    );

    // The same with the shell's own editor holding the line.
    window
        .update(cx, |view, _, cx| {
            view.line_notice = None;
            view.set_prompt_editor(false, cx);
            view.paste(pasted.to_string(), cx);
            assert!(view.line_notice.is_some());
        })
        .unwrap();
    assert_eq!(
        written(cx, &window, &mut daemon),
        b"\x1b[200~: a b[201~\tcd\n\x1b[201~"
    );
}

/// Without bracketed paste the breaks in a paste are Enter, so its lines run as
/// they arrive: with something taken out of them, not as they were copied.
#[gpui::test]
fn an_unframed_paste_of_lines_with_control_characters_is_not_sent(cx: &mut TestAppContext) {
    let (window, mut daemon) = pane_at_prompt(cx, false);
    window
        .update(cx, |view, _, cx| {
            view.set_prompt_editor(false, cx);
            view.paste("echo a\u{8}b\necho c\n".to_string(), cx);
            assert_eq!(
                view.line_notice.as_deref(),
                Some(t(L10nKey::AppControlCharacterNotTyped))
            );
        })
        .unwrap();
    assert_eq!(written(cx, &window, &mut daemon), b"");
    window
        .update(cx, |view, _, cx| {
            view.paste("echo a\u{8}b".to_string(), cx);
            view.paste("\necho c\n".to_string(), cx);
        })
        .unwrap();
    assert_eq!(
        written(cx, &window, &mut daemon),
        b"echo ab\recho c\r",
        "one line waits for Enter, and lines without any go as they always did"
    );
}

/// History and completion can put a control character on the line without a
/// paste. No way of sending it gets such a line to the shell as it stands.
#[gpui::test]
fn a_line_the_shell_would_take_apart_is_not_sent(cx: &mut TestAppContext) {
    let enter: Send = |view, cx| view.submit_command(cx);
    let ways = HANDOVERS.into_iter().chain([("Enter", enter)]);
    for (how, send) in ways {
        for bad in [
            "\u{3}", "\u{f}", "\u{1b}", "\r", "\u{0}", "\u{7f}", "\u{85}",
        ] {
            let (window, mut daemon) = pane_at_prompt(cx, true);
            let line = format!(": x{bad} echo y");
            window
                .update(cx, |view, _, cx| {
                    let recalled = view.history.len();
                    view.cmd.set(&line);
                    send(view, cx);
                    assert_eq!(view.cmd.text(), line, "{how} keeps the line");
                    assert_eq!(
                        view.line_notice.as_deref(),
                        Some(t(L10nKey::AppControlCharacterNotTyped)),
                        "{how} says why {bad:?} stays"
                    );
                    assert_eq!(view.history.len(), recalled);
                })
                .unwrap();
            assert_eq!(written(cx, &window, &mut daemon), b"", "{how}, {bad:?}");
        }
    }
}

/// A raw tab is a completion to the shell's line editor, which then runs
/// something other than the line that was shown.
#[gpui::test]
fn a_tab_goes_only_to_a_shell_that_takes_pastes(cx: &mut TestAppContext) {
    let (window, mut daemon) = pane_at_prompt(cx, false);
    window
        .update(cx, |view, _, cx| {
            view.paste("cat a\tb".to_string(), cx);
            view.submit_command(cx);
            assert_eq!(view.cmd.text(), "cat a\tb");
            assert!(view.line_notice.is_some());
        })
        .unwrap();
    assert_eq!(written(cx, &window, &mut daemon), b"");
    window
        .update(cx, |view, _, cx| {
            view.cmd.clear();
            view.paste("cat a b\ncat c".to_string(), cx);
            view.submit_command(cx);
        })
        .unwrap();
    assert_eq!(written(cx, &window, &mut daemon), b"cat a b\rcat c\r");
}

#[gpui::test]
fn the_next_key_puts_the_notice_away(cx: &mut TestAppContext) {
    let (window, _daemon) = pane_at_prompt(cx, true);
    window
        .update(cx, |view, window, cx| {
            view.paste("a\u{3}b".to_string(), cx);
            assert!(view.line_notice.is_some());
            view.on_key_down(
                &KeyDownEvent {
                    keystroke: key("left"),
                    is_held: false,
                    prefer_character_input: false,
                },
                window,
                cx,
            );
            assert_eq!(view.line_notice, None);
        })
        .unwrap();
}

/// Anyone can name a file, and a name with a character left out is some other
/// file's.
#[gpui::test]
fn a_file_name_with_a_control_character_is_not_pasted(cx: &mut TestAppContext) {
    for bracketed in [true, false] {
        let (window, mut daemon) = pane_at_prompt(cx, bracketed);
        window
            .update(cx, |view, _, cx| {
                for name in ["/a\u{3}b", "/a\tb", "/a\nb", "/a\rb"] {
                    view.line_notice = None;
                    view.paste_local_paths(vec!["/fine".into(), name.into()], cx);
                    assert_eq!(view.cmd.text(), "", "{name:?}");
                    assert_eq!(
                        view.line_notice.as_deref(),
                        Some(t(L10nKey::AppControlCharacterNotTyped))
                    );
                }
                view.paste_local_paths(vec!["/fine one".into(), "/中文".into()], cx);
                assert!(view.cmd.text().contains("/中文"));
            })
            .unwrap();
        assert_eq!(written(cx, &window, &mut daemon), b"");
    }
}

#[test]
fn a_control_character_shows_in_the_editor() {
    let shown = |text: &str| -> Vec<(String, usize)> {
        input_cells(&text.chars().collect::<Vec<char>>())
            .into_iter()
            .map(|c| (c.text, c.width))
            .collect()
    };
    let cell = |s: &str| (s.to_string(), 1);
    assert_eq!(
        shown("a\u{3}\r\u{7f}\u{85}b"),
        [
            cell("a"),
            cell("␃"),
            cell("␍"),
            cell("␡"),
            cell("\u{fffd}"),
            cell("b")
        ]
    );
}

/// The same, with a real shell reading what the pane writes. The one thing any
/// line here does when it runs is leave a file in the shell's scratch directory.
#[cfg(target_os = "linux")]
mod with_a_real_bash {
    use super::*;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    use std::time::{Duration, Instant};

    /// Feeds `input` to an interactive bash that has drawn its prompt, then has
    /// it make a file `done`, and names the files there once it has.
    fn files_after(input: &[u8]) -> Vec<String> {
        let home = tempfile::tempdir().unwrap();
        let (mut master, mut slave) = (0, 0);
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(opened, 0, "openpty");
        let mut pty = unsafe { std::fs::File::from_raw_fd(master) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave) };
        // The child must not hold the side this test talks through.
        unsafe { libc::fcntl(pty.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        let mut bash = std::process::Command::new("bash");
        bash.args(["--norc", "--noprofile", "-i"])
            .current_dir(home.path())
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", "/usr/bin:/bin")
            .env("TERM", "xterm-256color")
            .env("LC_ALL", "C.UTF-8")
            .env("PS1", "ready> ")
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave);
        unsafe {
            bash.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = bash.spawn().expect("bash");
        drop(bash);

        let (tx, rx) = std::sync::mpsc::channel();
        let mut output = pty.try_clone().unwrap();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = output.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut said = Vec::new();
        let prompt = b"\x1b[?2004hready> ";
        while !said.windows(prompt.len()).any(|w| w == prompt) {
            assert!(Instant::now() < deadline, "no prompt: {said:?}");
            if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(100)) {
                said.extend(chunk);
            }
        }
        pty.write_all(input).unwrap();
        // The line may still hold what was pasted; ^U clears it.
        pty.write_all(b"\x15touch done\r").unwrap();
        while !home.path().join("done").exists() {
            assert!(Instant::now() < deadline, "bash never got to the end");
            std::thread::sleep(Duration::from_millis(10));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        let mut files: Vec<String> = std::fs::read_dir(home.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|name| !name.starts_with('.'))
            .collect();
        files.sort();
        files
    }

    #[gpui::test]
    fn a_pasted_line_does_not_run_before_enter(cx: &mut TestAppContext) {
        for text in [
            "touch ran\r",
            "touch ran\r\n",
            "touch ran\rtrue",
            "touch ran\u{f}",
        ] {
            for (how, hand_over) in HANDOVERS {
                let (window, mut daemon) = pane_at_prompt(cx, true);
                window
                    .update(cx, |view, _, cx| {
                        view.paste(text.to_string(), cx);
                        hand_over(view, cx);
                    })
                    .unwrap();
                let out = written(cx, &window, &mut daemon);
                assert_eq!(files_after(&out), ["done"], "{text:?} by {how}: {out:?}");
            }
        }
        // Into a line the shell's own editor holds.
        let (window, mut daemon) = pane_at_prompt(cx, true);
        window
            .update(cx, |view, _, cx| {
                view.set_prompt_editor(false, cx);
                view.paste(": x\u{3} touch ran\n".to_string(), cx);
            })
            .unwrap();
        let out = written(cx, &window, &mut daemon);
        assert_eq!(files_after(&out), ["done"], "{out:?}");
    }

    #[gpui::test]
    fn enter_runs_the_line_that_was_shown(cx: &mut TestAppContext) {
        // As a comment it leaves nothing; what follows a character that breaks
        // the line off would.
        for bad in ["\u{3}", "\u{1c}", "\u{f}"] {
            let line = format!(": x{bad} touch ran");
            for pasted in [true, false] {
                let (window, mut daemon) = pane_at_prompt(cx, true);
                window
                    .update(cx, |view, _, cx| {
                        match pasted {
                            true => view.paste(line.clone(), cx),
                            false => view.cmd.set(&line),
                        }
                        view.submit_command(cx);
                    })
                    .unwrap();
                let out = written(cx, &window, &mut daemon);
                assert_eq!(files_after(&out), ["done"], "{line:?}: {out:?}");
            }
        }
        // And a line with nothing wrong with it runs whole, tab included.
        let (window, mut daemon) = pane_at_prompt(cx, true);
        window
            .update(cx, |view, _, cx| {
                view.paste("touch one\ttwo\r\ntouch 三\r\n".to_string(), cx);
                view.submit_command(cx);
            })
            .unwrap();
        let out = written(cx, &window, &mut daemon);
        assert_eq!(files_after(&out), ["done", "one", "two", "三"], "{out:?}");
    }
}

/// The line is in the shell's hands until the shell is done with it, so the
/// editor keeps out for as long as this is the same prompt, however the shell
/// marks it.
#[gpui::test]
fn a_prompt_that_has_the_line_is_the_shell_s_until_there_is_a_new_one(cx: &mut TestAppContext) {
    let drawn_again = ["\x1b]133;A\x07$ \x1b]133;B\x07"].as_slice();
    // The editor takes the prompt when the command ends, and the shell has
    // yet to draw it: a git prompt can take a while.
    let drawn_late = &["\x1b]133;V;0\x07\x1b]133;A\x07$ \x1b]133;B\x07"];
    let after_a_command = ["\x1b]133;C;ls\x07", "\x1b]133;D;0\x07"].as_slice();
    for (before, then) in [(&[][..], drawn_again), (after_a_command, drawn_late)] {
        let (window, mut daemon) = pane_at_prompt(cx, false);
        for marks in before {
            send_marks(&mut daemon, marks, marks.contains("133;D"));
        }
        settle(cx, &window, &mut daemon, 'x');
        window
            .update(cx, |view, _, cx| {
                assert!(view.input_active(), "{before:?}");
                view.cmd.set("git ch");
                view.handoff_tab_to_shell(false, cx);
            })
            .unwrap();
        for marks in then {
            send_marks(&mut daemon, marks, true);
        }
        settle(cx, &window, &mut daemon, 'y');
        let shell_s = window
            .update(cx, |view, _, _| !view.input_active())
            .unwrap();
        assert!(shell_s, "{before:?}, then {then:?}");

        // Enter on what is an empty line by now, say.
        send_marks(
            &mut daemon,
            "\r\n\x1b]133;V;0\x07\x1b]133;A\x07$ \x1b]133;B\x07",
            true,
        );
        settle(cx, &window, &mut daemon, 'z');
        let editor_s = window.update(cx, |view, _, _| view.input_active()).unwrap();
        assert!(editor_s, "{before:?}, then {then:?}");
    }
}

const NEW_PROMPT: &str = "\r\n\x1b]133;V;0\x07\x1b]133;A\x07$ \x1b]133;B\x07";

fn editor_has_the_line(cx: &mut TestAppContext, window: &gpui::WindowHandle<TerminalView>) -> bool {
    window.update(cx, |view, _, _| view.input_active()).unwrap()
}

/// The shell answers these with a prompt and no command. One that comes once
/// the next line is in the shell's hands is not the end of that line.
#[gpui::test]
fn the_answer_to_an_enter_before_the_line_does_not_take_it_back(cx: &mut TestAppContext) {
    let enter: Send = |view, cx| view.submit_command(cx);
    let comment: Send = |view, cx| {
        view.cmd.set("# later");
        view.submit_command(cx);
    };
    // To a shell without bracketed paste each line goes with an Enter.
    let two_comments: Send = |view, cx| {
        view.cmd.set("# later\n# today");
        view.submit_command(cx);
    };
    let interrupt: Send = |view, cx| view.handle_editor_key(&key("ctrl-c"), cx);
    for (what, keys, prompts) in [
        ("Enter on an empty line", &[enter][..], 1),
        ("Enter three times", &[enter, enter, enter], 3),
        ("a comment", &[comment], 1),
        ("two comments at once", &[two_comments], 2),
        ("Ctrl-C", &[interrupt], 1),
        ("Ctrl-C and Enter", &[interrupt, enter], 2),
    ] {
        // Of the prompts these are answered with, how many the pane has read
        // by the time the line goes to the shell.
        for early in 0..=prompts {
            let (window, mut daemon) = pane_at_prompt(cx, false);
            for press in keys {
                window.update(cx, |view, _, cx| press(view, cx)).unwrap();
            }
            for _ in 0..early {
                send_marks(&mut daemon, NEW_PROMPT, true);
            }
            settle(cx, &window, &mut daemon, 'x');
            window
                .update(cx, |view, _, cx| {
                    assert!(view.input_active(), "{what}, {early} answered");
                    view.cmd.set("git ch");
                    view.handoff_tab_to_shell(false, cx);
                })
                .unwrap();
            let mut answered = early;
            loop {
                assert!(
                    !editor_has_the_line(cx, &window),
                    "{what}, {early} answered, and {answered} by now"
                );
                if answered == prompts {
                    break;
                }
                answered += 1;
                send_marks(&mut daemon, NEW_PROMPT, true);
                let name = char::from_digit(answered as u32, 10).unwrap();
                settle(cx, &window, &mut daemon, name);
            }

            send_marks(&mut daemon, NEW_PROMPT, true);
            settle(cx, &window, &mut daemon, 'z');
            assert!(editor_has_the_line(cx, &window), "{what}, {early} answered");
        }
    }
}

/// An Enter that ran a command was answered by the command, and one that was
/// swallowed by it is not waited for at the next prompt.
#[gpui::test]
fn a_command_answers_every_enter_before_it(cx: &mut TestAppContext) {
    let (window, mut daemon) = pane_at_prompt(cx, false);
    window
        .update(cx, |view, _, cx| {
            view.cmd.set("read a b");
            view.submit_command(cx);
            view.submit_command(cx);
        })
        .unwrap();
    send_marks(&mut daemon, "\x1b]133;C;read a b\x07", false);
    send_marks(&mut daemon, "\x1b]133;D;0\x07", true);
    send_marks(&mut daemon, NEW_PROMPT, true);
    settle(cx, &window, &mut daemon, 'x');
    window
        .update(cx, |view, _, cx| {
            assert!(view.input_active());
            view.cmd.set("git ch");
            view.handoff_tab_to_shell(false, cx);
        })
        .unwrap();
    send_marks(&mut daemon, NEW_PROMPT, true);
    settle(cx, &window, &mut daemon, 'y');
    assert!(editor_has_the_line(cx, &window));
}

/// The link can drop anywhere in what the shell writes, and the next one
/// begins with a replay of it up to there.
#[gpui::test]
fn a_new_link_knows_which_prompt_the_line_was_given_to(cx: &mut TestAppContext) {
    let ran = "\x1b]133;C;ls\x07\r\n\x1b]133;D;0\x07";
    let drawn = format!("{NEW_PROMPT}{ran}{NEW_PROMPT}");
    let undrawn = format!("{NEW_PROMPT}{ran}");
    let half_a_mark = format!("{undrawn}\r\n\x1b]133;V");
    for (replay, rest) in [
        (drawn.as_str(), ""),
        (undrawn.as_str(), NEW_PROMPT),
        (half_a_mark.as_str(), ";0\x07\x1b]133;A\x07$ \x1b]133;B\x07"),
        // The daemon keeps only so much of it.
        ("", NEW_PROMPT),
    ] {
        let (window, _old) = pane_at_prompt(cx, false);
        let (client_side, mut daemon) = test_stream_pair();
        window
            .update(cx, |view, _, cx| {
                view.adopt_relink(
                    client_side,
                    Vec::new(),
                    &crate::terminal::PaneRoute::Local,
                    TermSize::new(80, 24),
                    8,
                    17,
                    cx,
                )
                .expect("the swap itself cannot fail");
            })
            .unwrap();
        DaemonMsg::Snapshot(replay.as_bytes().to_vec())
            .encode(&mut daemon)
            .unwrap();
        send_marks(&mut daemon, "", true);
        settle(cx, &window, &mut daemon, 'x');
        window
            .update(cx, |view, _, cx| {
                assert!(view.input_active(), "{replay:?}");
                view.cmd.set("git ch");
                view.handoff_tab_to_shell(false, cx);
            })
            .unwrap();
        send_marks(&mut daemon, rest, true);
        settle(cx, &window, &mut daemon, 'y');
        assert!(!editor_has_the_line(cx, &window), "{replay:?}");

        send_marks(&mut daemon, NEW_PROMPT, true);
        settle(cx, &window, &mut daemon, 'z');
        assert!(editor_has_the_line(cx, &window), "{replay:?}");
    }
}

/// `marks` as the shell writes them, and what the daemon makes of them.
fn send_marks(daemon: &mut Stream, marks: &str, at_prompt: bool) {
    DaemonMsg::Output(marks.as_bytes().to_vec())
        .encode(daemon)
        .unwrap();
    DaemonMsg::Prompt {
        active: true,
        at_prompt,
        last_exit: None,
    }
    .encode(daemon)
    .unwrap();
}

/// Waits until the pane has read everything sent so far: a working directory
/// of the test's own closes it.
fn settle(
    cx: &mut TestAppContext,
    window: &gpui::WindowHandle<TerminalView>,
    daemon: &mut Stream,
    name: char,
) {
    let last = std::path::PathBuf::from(format!("/{name}"));
    DaemonMsg::Cwd(last.clone()).encode(daemon).unwrap();
    for _ in 0..1000 {
        cx.run_until_parked();
        let read = window
            .update(cx, |view, _, _| view.cwd() == Some(last.clone()))
            .unwrap();
        if read {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("the pane has not read everything");
}
