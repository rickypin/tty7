//! What a program in a pane may put on the clipboard: `remote_clipboard_write`
//! is asked of a pane on another machine, and never of one on this computer.
#![cfg(test)]

use super::*;
use crate::core::session::{RemoteTarget, WorkspaceId};
use crate::daemon::protocol::{ClientMsg, DaemonMsg, NativeSshSpec, RemoteKind};
use crate::daemon::router::RouteHeader;
use crate::daemon::transport::Stream;
use crate::terminal::{PaneRoute, PaneWorkspace};
use alacritty_terminal::vte::Params;
use gpui::TestAppContext;
use tty7_core::core::clipboard::{ClipboardWrite, TEXT_PLAIN_MIME};
use tty7_core::core::osc52::Osc52Filter;

const KEPT: &str = "what the clipboard had";

fn spec(allowed: bool) -> Box<NativeSshSpec> {
    let mut spec: NativeSshSpec =
        serde_json::from_str(r#"{"host":"build-box","port":22,"user":"me","auth_mode":"auto"}"#)
            .unwrap();
    spec.remote_clipboard_write = allowed;
    Box::new(spec)
}

fn on_machine(
    target: RemoteTarget,
    spec: Result<Box<NativeSshSpec>, String>,
) -> Option<PaneWorkspace> {
    Some(PaneWorkspace {
        workspace: WorkspaceId::new(),
        target,
        spec,
        label: None,
        resize_echo: false,
        size_lease: false,
    })
}

fn over_ssh() -> RemoteTarget {
    RemoteTarget::direct("me", "build-box", 22)
}

/// A pane that is `set_up`, with something on the clipboard already.
fn pane(
    cx: &mut TestAppContext,
    set_up: impl FnOnce(&mut TerminalView, &mut Context<TerminalView>),
) -> (gpui::WindowHandle<TerminalView>, Stream) {
    crate::core::config::pin_test_config_dir();
    cx.executor().allow_parking();
    let (client_side, daemon) = test_stream_pair();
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
    window.update(cx, |view, _, cx| set_up(view, cx)).unwrap();
    (window, daemon)
}

/// The clipboard once a pane that is `set_up` has been sent `msgs`.
fn clipboard_after(
    cx: &mut TestAppContext,
    set_up: impl FnOnce(&mut TerminalView, &mut Context<TerminalView>),
    msgs: Vec<DaemonMsg>,
) -> String {
    let (_window, mut daemon) = pane(cx, set_up);
    clipboard_once_sent(cx, &mut daemon, msgs)
}

/// The clipboard once the pane has dealt with `msgs`. Whatever they are, they
/// get no answer.
fn clipboard_once_sent(
    cx: &mut TestAppContext,
    daemon: &mut Stream,
    msgs: Vec<DaemonMsg>,
) -> String {
    // The pane answers this one, in its turn, which is how it is known to have
    // dealt with everything before it.
    let question = DaemonMsg::Output(b"\x1b[14t".to_vec());
    for msg in msgs.into_iter().chain([question]) {
        msg.encode(daemon).unwrap();
    }
    daemon
        .set_read_timeout(Some(std::time::Duration::from_millis(20)))
        .unwrap();
    let mut said = Vec::new();
    for _ in 0..500 {
        cx.run_until_parked();
        if let Ok(ClientMsg::Input(bytes)) = ClientMsg::read(daemon) {
            said.extend(bytes);
        }
        if said.ends_with(b"t") {
            break;
        }
    }
    let said = String::from_utf8(said).unwrap();
    assert!(
        said.starts_with("\x1b[4;") && said.matches('\x1b').count() == 1,
        "only the question is answered: {said:?}"
    );
    cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
        .unwrap_or_default()
}

fn osc52(selection: &str) -> Vec<DaemonMsg> {
    let write = format!("\x1b]52;{selection};Y29waWVk\x07");
    vec![DaemonMsg::Output(write.into_bytes())]
}

fn assert_copies(
    cx: &mut TestAppContext,
    what: &str,
    copies: bool,
    set_up: impl Fn(&mut TerminalView, &mut Context<TerminalView>),
) {
    // A write that names no selection is one to the clipboard.
    for selection in ["c", ""] {
        assert_eq!(
            clipboard_after(cx, &set_up, osc52(selection)),
            if copies { "copied" } else { KEPT },
            "{what}, {selection:?}"
        );
    }
}

#[gpui::test]
fn a_program_on_this_computer_copies_text(cx: &mut TestAppContext) {
    assert_copies(cx, "a local pane", true, |_, _| {});
    let no_ssh = || Err("no SSH connection".to_string());
    assert_copies(cx, "WSL", true, |view, _| {
        let distro = "Ubuntu".into();
        view.set_workspace(on_machine(RemoteTarget::Wsl { distro }, no_ssh()));
    });
    assert_copies(cx, "another server on this computer", true, |view, _| {
        let target = RemoteTarget::LocalStdio {
            program: "tty7-server".into(),
            args: Vec::new(),
        };
        view.set_workspace(on_machine(target, no_ssh()));
    });
}

#[gpui::test]
fn text_from_an_ssh_pane_is_copied_only_where_its_host_may(cx: &mut TestAppContext) {
    for allowed in [true, false] {
        assert_copies(cx, "an SSH pane", allowed, |view, cx| {
            view.set_ssh_spec(spec(allowed), cx);
        });
    }
}

/// The spec is with the daemon, which has let the write through:
/// `an_ssh_pane_whose_host_may_not_write_the_clipboard_passes_no_osc52_on` in
/// `daemon::pane` is the other half.
#[gpui::test]
fn text_from_an_ssh_pane_attached_by_its_id_is_the_daemons_to_judge(cx: &mut TestAppContext) {
    let mut msgs = osc52("c");
    msgs.insert(
        0,
        DaemonMsg::RemoteContext(Some(RemoteContext {
            kind: RemoteKind::NativeSsh,
            argv: Vec::new(),
            target: "me@build-box".into(),
        })),
    );
    assert_eq!(clipboard_after(cx, |_, _| {}, msgs), "copied");
}

#[gpui::test]
fn text_from_a_remote_workspace_is_copied_only_where_its_host_may(cx: &mut TestAppContext) {
    for allowed in [true, false] {
        assert_copies(cx, "a remote workspace", allowed, |view, _| {
            view.set_workspace(on_machine(over_ssh(), Ok(spec(allowed))));
        });
    }
    assert_copies(cx, "a machine there is no way to", false, |view, _| {
        view.set_workspace(on_machine(over_ssh(), Err("deleted".into())));
    });
    assert_copies(cx, "an SSH pane inside one", false, |view, cx| {
        view.set_workspace(on_machine(over_ssh(), Ok(spec(true))));
        view.set_ssh_spec(spec(false), cx);
    });
}

/// Turned while a pane is open, the switch counts for it from the next link on,
/// as it does with the server at the other end.
#[gpui::test]
fn a_remote_workspace_pane_goes_by_the_switch_its_last_link_was_made_with(cx: &mut TestAppContext) {
    for allowed in [true, false] {
        let (window, _lost) = pane(cx, |view, _| {
            view.set_workspace(on_machine(over_ssh(), Ok(spec(!allowed))));
        });
        let (client_side, mut daemon) = test_stream_pair();
        let route = PaneRoute::Remote {
            header: Box::new(RouteHeader::ssh(*spec(allowed)).for_pane()),
            resize_echo: false,
            size_lease: false,
        };
        let size = TermSize::new(80, 24);
        window
            .update(cx, |view, _, cx| {
                view.adopt_relink(client_side, Vec::new(), &route, size, 8, 17, cx)
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            clipboard_once_sent(cx, &mut daemon, osc52("c")),
            if allowed { "copied" } else { KEPT }
        );
    }
}

/// `clipboard_once_sent` says it got no answer.
#[gpui::test]
fn a_program_that_asks_for_the_clipboard_is_told_nothing(cx: &mut TestAppContext) {
    for host in [None, Some(false), Some(true)] {
        for query in ["\x1b]52;c;?\x07", "\x1b]52;;?\x1b\\", "\x1b]52;p;?\x07"] {
            let kept = clipboard_after(
                cx,
                |view, _| view.ssh_spec = host.map(spec),
                vec![DaemonMsg::Output(query.into())],
            );
            assert_eq!(kept, KEPT);
        }
    }
}

/// Replayed, the write is one the program made long ago.
#[gpui::test]
fn text_copied_before_a_window_came_is_not_copied_again(cx: &mut TestAppContext) {
    let replay = vec![
        DaemonMsg::Snapshot(b"\x1b]52;c;Y29waWVk\x07".to_vec()),
        DaemonMsg::Output(b"$ ".to_vec()),
    ];
    assert_eq!(clipboard_after(cx, |_, _| {}, replay), KEPT);
}

fn frame(mime: &str, data: &[u8]) -> DaemonMsg {
    let write = ClipboardWrite {
        mime: mime.into(),
        data: data.to_vec(),
        id: None,
    };
    DaemonMsg::ClipboardWrite(write.encode_frame())
}

/// A server built from upstream takes the text out itself and sends it as it
/// sends an image. Unlike an image, the program is not told what came of it, and
/// the next one need not wait for it: the last one is what is copied.
#[gpui::test]
fn text_sent_as_a_frame_is_copied_only_where_its_host_may(cx: &mut TestAppContext) {
    for allowed in [true, false] {
        for (copies, kept) in [
            (&[&b"copied"[..]][..], "copied"),
            (&[b"copied", b"again", b"last"], "last"),
            (&[b"copied", b"\xff not text"], "copied"),
            (&[b"\xff not text"], KEPT),
        ] {
            let got = clipboard_after(
                cx,
                |view, _| view.set_workspace(on_machine(over_ssh(), Ok(spec(allowed)))),
                copies.iter().map(|c| frame(TEXT_PLAIN_MIME, c)).collect(),
            );
            assert_eq!(got, if allowed { kept } else { KEPT });
        }
    }
}

/// What the emulator behind the daemon's filter makes of a stream, in order.
/// `ESC \` is left out: it ends a string, which has been seen to by then, and it
/// is what the filter puts in the place of a write.
#[derive(Default)]
struct Seen(Vec<String>);

impl alacritty_terminal::vte::Perform for Seen {
    fn print(&mut self, c: char) {
        self.0.push(format!("print {c:?}"));
    }

    fn execute(&mut self, byte: u8) {
        self.0.push(format!("execute {byte:#x}"));
    }

    fn hook(&mut self, params: &Params, intermediates: &[u8], _: bool, action: char) {
        self.0
            .push(format!("hook {params:?} {intermediates:?} {action}"));
    }

    fn put(&mut self, byte: u8) {
        self.0.push(format!("put {byte:#x}"));
    }

    fn unhook(&mut self) {
        self.0.push("unhook".into());
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _: bool) {
        let is_write = params.len() > 1 && params[0] == b"52";
        self.0.push(match is_write {
            true => WRITE.into(),
            false => format!("osc {params:?}"),
        });
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], _: bool, action: char) {
        self.0
            .push(format!("csi {params:?} {intermediates:?} {action}"));
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _: bool, byte: u8) {
        if !intermediates.is_empty() || byte != b'\\' {
            self.0.push(format!("esc {intermediates:?} {byte:#x}"));
        }
    }
}

const WRITE: &str = "a write to the clipboard";

fn seen(stream: &[u8]) -> Vec<String> {
    let mut seen = Seen::default();
    alacritty_terminal::vte::Parser::new().advance(&mut seen, stream);
    seen.0
}

/// `pieces` in a row, one read each, through the daemon's filter. The emulator
/// makes the same of what comes out, without the writes. Says whether there
/// were any.
fn assert_only_writes_are_taken_out(pieces: &[&[u8]]) -> bool {
    let mut filter = Osc52Filter::default();
    let mut passed: Vec<u8> = pieces.iter().flat_map(|read| filter.feed(read)).collect();
    // What the filter held back for the read after the last one.
    passed.extend(filter.feed(b"\x1b\\"));
    let whole = [&pieces.concat()[..], b"\x1b\\"].concat();
    let mut expected = seen(&whole);
    let before = expected.len();
    expected.retain(|event| event != WRITE);
    assert_eq!(seen(&passed), expected, "{}", whole.escape_ascii());
    expected.len() < before
}

/// The filter has a reading of its own of what vte takes for an OSC 52. Where
/// the two part, a write gets past the switch or other output is lost.
#[test]
fn the_daemon_takes_out_exactly_what_the_emulator_would_copy() {
    const PIECES: [&[u8]; 17] = [
        b"\x1b",
        b"]",
        b"]52;",
        b"5",
        b"2",
        b";",
        b"c;eA==",
        b"\x07",
        b"\\",
        b"\x18",
        b"\n",
        b"\x7f",
        b"\x80",
        "\u{9d}é".as_bytes(),
        b"[",
        b"P",
        b" ",
    ];
    let mut writes = 0;
    // Every way to put five of them in a row behind an `ESC`.
    for n in 0..PIECES.len().pow(4) {
        let nth = |place: u32| PIECES[n / PIECES.len().pow(place) % PIECES.len()];
        let stream = [PIECES[0], nth(0), nth(1), nth(2), nth(3)];
        writes += usize::from(assert_only_writes_are_taken_out(&stream));
    }
    assert!(writes > 1000, "{writes}");
    // Every byte there is, at every place in a write.
    const WRITE_IN_FULL: &[u8] = b"\x1b]52;c;eA==\x07";
    for byte in 0..=u8::MAX {
        for at in 0..=WRITE_IN_FULL.len() {
            let (before, after) = WRITE_IN_FULL.split_at(at);
            assert_only_writes_are_taken_out(&[before, &[byte], after]);
        }
    }
    // And some of the longer ones.
    let mut random = 0x2545_f491_4f6c_dd1d_u64;
    for _ in 0..5000 {
        let stream: Vec<&[u8]> = (0..60)
            .map(|_| {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                // Half of them begin or end something.
                match (random >> 32) % 6 {
                    0 => PIECES[0],
                    1 => PIECES[2],
                    2 => PIECES[7],
                    _ => PIECES[(random >> 40) as usize % PIECES.len()],
                }
            })
            .collect();
        assert_only_writes_are_taken_out(&stream);
    }
}

/// One image waits for the window at a time, however many come: a frame that
/// cannot be read is not the one that waits, and does not make room for another.
#[test]
fn a_frame_that_cannot_be_read_makes_no_room_for_another_image() {
    crate::core::config::pin_test_config_dir();
    let (client_side, mut daemon) = test_stream_pair();
    let terminal = RemoteTerminal::from_stream(client_side, TermSize::new(80, 24)).unwrap();
    for msg in [
        frame("image/png", b"first"),
        DaemonMsg::ClipboardWrite(vec![0]),
        frame("image/png", b"second"),
        DaemonMsg::Output(b"read".to_vec()),
    ] {
        msg.encode(&mut daemon).unwrap();
    }
    let read = || terminal.term.lock().grid()[Line(0)][Column(3)].c == 'd';
    for _ in 0..1000 {
        if read() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(read());
    let waiting: Vec<_> = std::iter::from_fn(|| terminal.pop_clipboard_write())
        .map(|write| write.data)
        .collect();
    assert_eq!(waiting, [b"first".to_vec()]);
}
