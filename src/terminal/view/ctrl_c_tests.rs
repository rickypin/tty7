//! Off macOS Ctrl+C is two things: a copy while text is selected, the
//! program's interrupt otherwise. Every press has to be one or the other.
#![cfg(test)]

use super::*;
use crate::daemon::protocol::{ClientMsg, DaemonMsg};
use crate::daemon::transport::Stream;
use gpui::{MouseMoveEvent, MouseUpEvent, PlatformInput, TestAppContext, VisualTestContext, point};

/// The chord that copies a selection when it reaches the pane as a key.
const COPY: &str = if cfg!(target_os = "macos") {
    "cmd-c"
} else {
    "ctrl-c"
};

const KEPT: &str = "what the clipboard had";

/// A pane that has drawn `output`, with something on the clipboard already.
fn pane_showing(
    cx: &mut TestAppContext,
    output: &str,
) -> (gpui::WindowHandle<TerminalView>, Stream) {
    crate::core::config::pin_test_config_dir();
    cx.executor().allow_parking();
    let (client_side, mut daemon) = test_stream_pair();
    cx.update(|cx| {
        gpui_component::init(cx);
        cx.set_global(Config::default());
        cx.write_to_clipboard(ClipboardItem::new_string(KEPT.into()));
    });
    let window = cx.add_window(|window, cx| {
        let terminal = RemoteTerminal::from_stream(client_side, TermSize::new(80, 24))
            .expect("link-backed terminal");
        TerminalView::with_terminal(terminal, 1, window, cx)
    });
    print(cx, &window, &mut daemon, output);
    (window, daemon)
}

/// Output, waited for until the grid holds all of it.
fn print(
    cx: &mut TestAppContext,
    window: &gpui::WindowHandle<TerminalView>,
    daemon: &mut Stream,
    output: &str,
) {
    // Nothing else here sets the cursor's shape, and the reader gets to this
    // one after everything before it.
    let before = window
        .update(cx, |view, _, _| view.terminal.term.lock().cursor_style())
        .unwrap();
    let mark = match before.shape {
        alacritty_terminal::vte::ansi::CursorShape::Beam => "\x1b[2 q",
        _ => "\x1b[6 q",
    };
    DaemonMsg::Output(format!("{output}{mark}").into_bytes())
        .encode(daemon)
        .unwrap();
    for _ in 0..1000 {
        cx.run_until_parked();
        let now = window
            .update(cx, |view, _, _| view.terminal.term.lock().cursor_style())
            .unwrap();
        if now.shape != before.shape {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("the output never reached the grid");
}

/// Everything the pane has written since the last call. A mark of the test's
/// own closes the list, so an empty one is an answer and not a wait that ran
/// out.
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

fn press(cx: &mut TestAppContext, window: &gpui::WindowHandle<TerminalView>, chord: &str) {
    window
        .update(cx, |view, window, cx| {
            let ev = KeyDownEvent {
                keystroke: gpui::Keystroke::parse(chord).expect("a keystroke"),
                is_held: false,
                prefer_character_input: false,
            };
            view.on_key_down(&ev, window, cx);
        })
        .unwrap();
}

fn clipboard(cx: &mut TestAppContext) -> String {
    cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
        .unwrap_or_default()
}

/// A left click on a cell of the drawn grid, pressed and let go in one place.
fn click(
    cx: &mut TestAppContext,
    window: &gpui::WindowHandle<TerminalView>,
    (col, row): (usize, usize),
    shift: bool,
) {
    let (cell, line) = window
        .update(cx, |view, _, _| (view.cell_width, view.line_height))
        .unwrap();
    let position = point(
        px(GRID_PAD_X) + cell * (col as f32 + 0.25),
        px(GRID_PAD_Y) + line * (row as f32 + 0.5),
    );
    let modifiers = Modifiers {
        shift,
        ..Modifiers::none()
    };
    let mut vcx = VisualTestContext::from_window((*window).into(), cx);
    vcx.update(|window, _| window.refresh());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        for ev in [
            PlatformInput::MouseMove(MouseMoveEvent {
                position,
                pressed_button: None,
                modifiers,
            }),
            PlatformInput::MouseDown(MouseDownEvent {
                button: MouseButton::Left,
                position,
                modifiers,
                click_count: 1,
                first_mouse: false,
            }),
            PlatformInput::MouseUp(MouseUpEvent {
                button: MouseButton::Left,
                position,
                modifiers,
                click_count: 1,
            }),
        ] {
            window.dispatch_event(ev, cx);
        }
    });
    vcx.run_until_parked();
}

type Gesture = fn(&mut TerminalView, &mut Context<TerminalView>);

fn drag(
    view: &mut TerminalView,
    from: (usize, usize),
    to: (usize, usize),
    cx: &mut Context<TerminalView>,
) {
    view.on_select_start(from.0, from.1, true, 1, false, cx);
    view.on_select_update(to.0, to.1, false, cx);
    view.on_select_end(cx);
}

fn clicks(view: &mut TerminalView, at: (usize, usize), n: usize, cx: &mut Context<TerminalView>) {
    for n in 1..=n {
        view.on_select_start(at.0, at.1, true, n, false, cx);
        view.on_select_end(cx);
    }
}

#[gpui::test]
fn ctrl_c_after_a_click_interrupts_the_program(cx: &mut TestAppContext) {
    let (window, mut daemon) = pane_showing(cx, "building\r\n");
    click(cx, &window, (2, 0), false);
    window
        .update(cx, |view, _, _| {
            assert!(
                view.terminal.term.lock().selection.is_some(),
                "the click reached the grid"
            );
        })
        .unwrap();

    press(cx, &window, "ctrl-c");
    assert_eq!(written(cx, &window, &mut daemon), [0x03]);
    assert_eq!(clipboard(cx), KEPT);
}

/// The same press at a prompt tty7's editor holds, where it drops the line.
#[gpui::test]
fn ctrl_c_after_a_click_drops_the_line_at_a_prompt(cx: &mut TestAppContext) {
    let (window, mut daemon) = pane_showing(cx, "built\r\n$ ");
    DaemonMsg::Prompt {
        active: true,
        at_prompt: true,
        last_exit: None,
    }
    .encode(&mut daemon)
    .unwrap();
    for _ in 0..1000 {
        cx.run_until_parked();
        if window.update(cx, |view, _, _| view.input_active()).unwrap() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    window
        .update(cx, |view, _, _| {
            assert!(view.input_active(), "the editor took the prompt");
            view.cmd.set("rm -r build");
        })
        .unwrap();

    click(cx, &window, (2, 0), false);
    press(cx, &window, "ctrl-c");
    assert_eq!(written(cx, &window, &mut daemon), [0x03]);
    window
        .update(cx, |view, _, _| assert_eq!(view.cmd.text(), ""))
        .unwrap();
}

/// A selection with no text in it, however it was made.
#[gpui::test]
fn ctrl_c_over_a_selection_without_text_interrupts(cx: &mut TestAppContext) {
    let gestures: [(&str, Gesture); 5] = [
        ("a drag back to where it began", |view, cx| {
            view.on_select_start(1, 0, true, 1, false, cx);
            view.on_select_update(6, 0, false, cx);
            view.on_select_update(1, 0, true, cx);
            view.on_select_end(cx);
        }),
        ("a Shift-click where the click was", |view, cx| {
            clicks(view, (1, 0), 1, cx);
            view.on_select_start(1, 0, true, 1, true, cx);
            view.on_select_end(cx);
        }),
        ("a drag past the end of the text", |view, cx| {
            drag(view, (30, 0), (40, 0), cx)
        }),
        ("a double click past the end of the text", |view, cx| {
            clicks(view, (30, 0), 2, cx)
        }),
        (
            "a drag over an indent, with trailing spaces trimmed",
            |view, cx| {
                cx.global_mut::<Config>().clipboard_trim_trailing_spaces = true;
                drag(view, (0, 1), (3, 1), cx);
            },
        ),
    ];
    for (what, gesture) in gestures {
        let (window, mut daemon) = pane_showing(cx, "hello world\r\n    indented\r\n");
        window.update(cx, |view, _, cx| gesture(view, cx)).unwrap();
        press(cx, &window, "ctrl-c");
        assert_eq!(written(cx, &window, &mut daemon), [0x03], "{what}");
        assert_eq!(clipboard(cx), KEPT, "{what}");
    }
}

#[gpui::test]
fn a_selection_with_text_is_copied_and_the_press_after_it_interrupts(cx: &mut TestAppContext) {
    let gestures: [(&str, Gesture, &str); 8] = [
        ("a drag", |view, cx| drag(view, (0, 0), (4, 0), cx), "hello"),
        (
            "a drag back past where it began",
            |view, cx| {
                view.on_select_start(4, 0, false, 1, false, cx);
                view.on_select_update(8, 0, false, cx);
                view.on_select_update(0, 0, true, cx);
                view.on_select_end(cx);
            },
            "hello",
        ),
        (
            "a double click",
            |view, cx| clicks(view, (7, 0), 2, cx),
            "world",
        ),
        (
            "a triple click",
            |view, cx| clicks(view, (7, 0), 3, cx),
            "hello world\n",
        ),
        (
            "a Shift-click after a click",
            |view, cx| {
                clicks(view, (0, 0), 1, cx);
                view.on_select_start(4, 0, false, 1, true, cx);
                view.on_select_end(cx);
            },
            "hello",
        ),
        (
            "an indent",
            |view, cx| drag(view, (0, 1), (3, 1), cx),
            "    ",
        ),
        (
            "a triple click on an empty line",
            |view, cx| clicks(view, (3, 5), 3, cx),
            "\n",
        ),
        (
            "Select All",
            |view, cx| {
                view.select_all(cx);
                let mut term = view.terminal.term.lock();
                let mut all = term.selection.take().unwrap();
                all.update(Point::new(Line(1), Column(11)), Side::Right);
                term.selection = Some(all);
            },
            "hello world\n    indented",
        ),
    ];
    for (what, gesture, text) in gestures {
        let (window, mut daemon) = pane_showing(cx, "hello world\r\n    indented\r\n");
        window.update(cx, |view, _, cx| gesture(view, cx)).unwrap();
        press(cx, &window, COPY);
        assert_eq!(clipboard(cx), text, "{what}");
        assert_eq!(written(cx, &window, &mut daemon), b"", "{what}");
        press(cx, &window, "ctrl-c");
        assert_eq!(written(cx, &window, &mut daemon), [0x03], "{what}");
    }
}

/// The selection is cells, and a program goes on writing to them.
#[gpui::test]
fn ctrl_c_copies_what_the_selected_cells_hold_by_then(cx: &mut TestAppContext) {
    for (output, copied) in [
        ("\rworld", Some("world")),
        ("\r     ", None),
        ("\r\x1b[K", None),
        ("\x1b[2J", None),
    ] {
        let (window, mut daemon) = pane_showing(cx, "hello");
        window
            .update(cx, |view, _, cx| drag(view, (0, 0), (4, 0), cx))
            .unwrap();
        print(cx, &window, &mut daemon, output);
        press(cx, &window, if copied.is_some() { COPY } else { "ctrl-c" });
        assert_eq!(clipboard(cx), copied.unwrap_or(KEPT), "{output:?}");
        let sent: &[u8] = if copied.is_some() { b"" } else { &[0x03] };
        assert_eq!(written(cx, &window, &mut daemon), sent, "{output:?}");
    }
}

/// The empty selection a click leaves is what a Shift-click extends, so it
/// has to outlive the button.
#[gpui::test]
fn a_shift_click_extends_from_the_click_before_it(cx: &mut TestAppContext) {
    let (window, _daemon) = pane_showing(cx, "hello world\r\n");
    click(cx, &window, (0, 0), false);
    click(cx, &window, (5, 0), true);
    press(cx, &window, COPY);
    assert_eq!(clipboard(cx), "hello");
}

#[gpui::test]
fn the_menu_offers_a_copy_only_of_a_drawn_selection(cx: &mut TestAppContext) {
    let (window, _daemon) = pane_showing(cx, "hello world\r\n");
    let offered = |cx: &mut TestAppContext, gesture: Gesture| {
        window
            .update(cx, |view, _, cx| {
                gesture(view, cx);
                view.sync_frame_facts(cx);
                view.any_selection()
            })
            .unwrap()
    };
    assert!(!offered(cx, |view, cx| clicks(view, (2, 0), 1, cx)));
    assert!(offered(cx, |view, cx| drag(view, (0, 0), (4, 0), cx)));
    assert!(offered(cx, |view, cx| clicks(view, (2, 0), 2, cx)));
}

/// Cmd is nothing to a program without the kitty protocol, so a Cmd+C with
/// nothing to copy has nowhere to go: at a prompt it would only scroll the pane
/// back down.
#[gpui::test]
fn cmd_c_after_a_click_stays_a_copy_of_nothing(cx: &mut TestAppContext) {
    let (window, _daemon) = pane_showing(cx, "hello world\r\n");
    window
        .update(cx, |view, window, cx| {
            clicks(view, (2, 0), 1, cx);
            let chord = gpui::Keystroke::parse("cmd-c").unwrap();
            assert!(matches!(
                view.handle_cmd_shortcut(&chord, window, cx),
                CmdKey::Consumed
            ));
        })
        .unwrap();
    assert_eq!(clipboard(cx), KEPT);
}

/// A program that speaks the kitty protocol can be told of the copy chords as
/// they are, and may have a selection of its own to copy.
#[gpui::test]
fn a_copy_chord_after_a_click_reaches_a_kitty_program(cx: &mut TestAppContext) {
    let (window, mut daemon) = pane_showing(cx, "\x1b[>1uhello world\r\n");
    cx.update(crate::ui::keymap::init);
    window
        .update(cx, |view, window, cx| {
            assert!(view.key_flags().kitty_active());
            window.activate_window();
            view.focus_handle.focus(window, cx);
        })
        .unwrap();
    let mut chord = |cx: &mut TestAppContext, chord: &str| {
        VisualTestContext::from_window(window.into(), cx).simulate_keystrokes(chord);
        written(cx, &window, &mut daemon)
    };
    for (keys, sent) in [
        ("cmd-c", &b"\x1b[99;9u"[..]),
        ("ctrl-shift-c", b"\x1b[99;6u"),
        ("ctrl-c", b"\x1b[99;5u"),
    ] {
        click(cx, &window, (2, 0), false);
        let selected = |view: &mut TerminalView, _: &mut Window, _: &mut Context<TerminalView>| {
            view.has_selection()
        };
        assert!(window.update(cx, selected).unwrap(), "the click selected");
        assert_eq!(
            chord(cx, keys).escape_ascii().to_string(),
            sent.escape_ascii().to_string(),
            "{keys}"
        );
        assert_eq!(clipboard(cx), KEPT, "{keys}");
    }

    // Text in the pane's own selection is still the pane's to copy.
    let copy = if cfg!(target_os = "macos") {
        "cmd-c"
    } else {
        "ctrl-shift-c"
    };
    window
        .update(cx, |view, _, cx| drag(view, (0, 0), (4, 0), cx))
        .unwrap();
    assert_eq!(chord(cx, copy), b"");
    assert_eq!(clipboard(cx), "hello");
}

/// On macOS the chord is the program's whatever is selected.
#[cfg(target_os = "macos")]
#[gpui::test]
fn ctrl_c_on_macos_never_copies(cx: &mut TestAppContext) {
    let (window, mut daemon) = pane_showing(cx, "hello world\r\n");
    window
        .update(cx, |view, _, cx| drag(view, (0, 0), (4, 0), cx))
        .unwrap();
    press(cx, &window, "ctrl-c");
    assert_eq!(written(cx, &window, &mut daemon), [0x03]);
    assert_eq!(clipboard(cx), KEPT);
}
