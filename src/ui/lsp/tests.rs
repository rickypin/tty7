use std::collections::HashMap;

use lsp_types::{
    AnnotatedTextEdit, DocumentChangeOperation, DocumentChanges, OneOf,
    OptionalVersionedTextDocumentIdentifier, Position, Range, ResourceOp, TextDocumentEdit,
    TextEdit, WorkspaceEdit,
};

use tty7_core::core::path_spelling::local_spelling_buf;

use super::*;

/// A `file://` URI spelled out, not built from a path: these tests are
/// about grouping URIs, and `/a.rs` is not an absolute path on Windows.
fn uri(path: &str) -> Uri {
    format!("file://{path}").parse().unwrap()
}

fn edit(line: u32, text: &str) -> TextEdit {
    TextEdit {
        range: Range::new(Position::new(line, 0), Position::new(line, 1)),
        new_text: text.into(),
    }
}

#[cfg(unix)]
#[test]
fn file_uris_round_trip_including_spaces_and_non_ascii() {
    let path = Path::new("/tmp/a dir/ü.rs");
    let u = path_to_uri(path).unwrap();
    assert_eq!(u.as_str(), "file:///tmp/a%20dir/%C3%BC.rs");
    assert_eq!(uri_to_path(&u).as_deref(), Some(path));
    let web: Uri = "https://docs.rs/x".parse().unwrap();
    assert_eq!(uri_to_path(&web), None);
}

#[test]
fn a_workspace_edit_is_grouped_by_file_from_either_shape() {
    let mut changes = HashMap::new();
    changes.insert(uri("/b.rs"), vec![edit(1, "b")]);
    changes.insert(uri("/a.rs"), vec![edit(0, "a")]);
    let files = workspace_edit_files(WorkspaceEdit {
        changes: Some(changes),
        ..Default::default()
    })
    .unwrap();
    let names: Vec<&str> = files.iter().map(|(u, ..)| u.as_str()).collect();
    assert_eq!(names, ["file:///a.rs", "file:///b.rs"]);

    let doc_edit = |path: &str, edits: Vec<OneOf<TextEdit, AnnotatedTextEdit>>| TextDocumentEdit {
        text_document: OptionalVersionedTextDocumentIdentifier {
            uri: uri(path),
            version: None,
        },
        edits,
    };
    let operations = |ops| {
        workspace_edit_files(WorkspaceEdit {
            document_changes: Some(DocumentChanges::Operations(ops)),
            ..Default::default()
        })
    };
    let mut ops = vec![
        DocumentChangeOperation::Edit(doc_edit("/a.rs", vec![OneOf::Left(edit(0, "x"))])),
        DocumentChangeOperation::Edit(doc_edit(
            "/a.rs",
            vec![OneOf::Right(AnnotatedTextEdit {
                text_edit: edit(2, "y"),
                annotation_id: "rename".into(),
            })],
        )),
    ];
    let files = operations(ops.clone()).unwrap();
    assert_eq!(files.len(), 1, "edits to one file are merged");
    let versions = |a, b| {
        let mut ops = ops.clone();
        for (op, version) in ops.iter_mut().zip([a, b]) {
            let DocumentChangeOperation::Edit(edit) = op else {
                unreachable!()
            };
            edit.text_document.version = version;
        }
        operations(ops).map(|files| files[0].1)
    };
    assert!(matches!(versions(None, Some(2)), Ok(Some(2))));
    assert!(matches!(versions(Some(2), None), Ok(Some(2))));
    assert!(matches!(versions(Some(2), Some(2)), Ok(Some(2))));
    assert!(
        matches!(versions(Some(2), Some(1)), Err(Refusal::Mismatch(_))),
        "they are for two texts"
    );
    ops.insert(
        1,
        DocumentChangeOperation::Op(ResourceOp::Create(lsp_types::CreateFile {
            uri: uri("/new.rs"),
            options: None,
            annotation_id: None,
        })),
    );
    assert!(
        matches!(operations(ops), Err(Refusal::FileOperation)),
        "the edits that go with a new file are not made without it"
    );
    let texts: Vec<&str> = files[0].2.iter().map(|e| e.new_text.as_str()).collect();
    assert_eq!(texts, ["x", "y"]);
}

#[test]
fn a_rename_across_a_file_applies_every_occurrence() {
    // What a server sends for renaming `foo` to `renamed`, applied to a file
    // with no buffer open.
    let text = "fn foo() {}\nfn main() { foo(); /* 🎉 */ foo(); }\n";
    let at = |line, start, end| TextEdit {
        range: Range::new(Position::new(line, start), Position::new(line, end)),
        new_text: "renamed".into(),
    };
    let edits = vec![at(1, 12, 15), at(0, 3, 6), at(1, 28, 31)];
    assert_eq!(
        apply::edited(text, &edits, Encoding::Utf16, Some("foo")).as_deref(),
        Some("fn renamed() {}\nfn main() { renamed(); /* 🎉 */ renamed(); }\n")
    );
}

/// Drives a real language server through the whole client: spawn,
/// `initialize` behind the gate, `didOpen`, diagnostics arriving as an
/// event, a hover request, and a clean `shutdown`/`exit` with the process
/// reaped. clangd, because it ships with Xcode's command line tools and needs
/// no project to index; the file's type error is what it has to find.
///
/// `cargo test -p tty7 --bin tty7-app lsp_smoke -- --ignored`
#[test]
#[ignore = "needs clangd on PATH"]
fn lsp_smoke_a_real_server_publishes_diagnostics_and_shuts_down() {
    use std::time::Duration;

    let spec = servers::spec_for_language("c").unwrap();
    let Some((program, args)) =
        servers::resolve(spec, &std::env::var_os("PATH").unwrap_or_default())
    else {
        eprintln!("clangd not on PATH; skipping");
        return;
    };
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let file = root.join("main.c");
    let text = "int main(void) {\n    int x = \"not a number\";\n    return x;\n}\n";
    std::fs::write(&file, text).unwrap();

    let (client, events) = LspClient::spawn("clangd", &program, args, &root).unwrap();
    let within =
        |secs: u64, fut: std::pin::Pin<Box<dyn std::future::Future<Output = Option<Value>>>>| {
            smol::block_on(smol::future::or(fut, async move {
                smol::Timer::after(Duration::from_secs(secs)).await;
                None
            }))
        };

    let init = client.initialize(initialize_params(&root, spec));
    let result = within(30, Box::pin(async move { init.await.ok() })).expect("initialize answered");
    let init: lsp_types::InitializeResult = serde_json::from_value(result).unwrap();
    assert!(init.capabilities.hover_provider.is_some());
    client.notify_raw("initialized", json!({}));
    client.open_gate();

    let uri = path_to_uri(&file).unwrap();
    client.notify::<lsp_types::notification::DidOpenTextDocument>(
        lsp_types::DidOpenTextDocumentParams {
            text_document: lsp_types::TextDocumentItem::new(
                uri.clone(),
                "c".into(),
                0,
                text.into(),
            ),
        },
    );

    let events2 = events.clone();
    let published = within(
        60,
        Box::pin(async move {
            while let Ok(event) = events2.recv().await {
                match event {
                    ServerEvent::Notification { method, params }
                        if method == "textDocument/publishDiagnostics" =>
                    {
                        return Some(params);
                    }
                    _ => {}
                }
            }
            None
        }),
    )
    .expect("diagnostics published");
    let params: lsp_types::PublishDiagnosticsParams = serde_json::from_value(published).unwrap();
    assert_eq!(params.uri, uri);
    let (errors, _) = convert::count_problems(&params.diagnostics);
    assert!(errors >= 1, "{:?}", params.diagnostics);
    assert!(params.diagnostics.iter().any(|d| d.range.start.line == 1));

    let hover = client.request::<lsp_types::request::HoverRequest>(lsp_types::HoverParams {
        text_document_position_params: lsp_types::TextDocumentPositionParams::new(
            lsp_types::TextDocumentIdentifier::new(uri),
            Position::new(2, 11),
        ),
        work_done_progress_params: Default::default(),
    });
    let hovered = within(
        30,
        Box::pin(async move { hover.await.ok().map(|h| serde_json::to_value(h).unwrap()) }),
    );
    assert!(
        hovered.is_some_and(|h| !h.is_null()),
        "hover over `x` says something"
    );

    // The outline, the references to `x`, and signature help inside a call
    // all come back in shapes the editor reads.
    let doc_id = || lsp_types::TextDocumentIdentifier::new(path_to_uri(&file).unwrap());
    let symbols = client.request::<lsp_types::request::DocumentSymbolRequest>(
        lsp_types::DocumentSymbolParams {
            text_document: doc_id(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        },
    );
    let outline = within(
        30,
        Box::pin(async move {
            symbols
                .await
                .ok()
                .flatten()
                .map(|s| serde_json::to_value(s).unwrap())
        }),
    )
    .map(|v| {
        symbols::outline(
            serde_json::from_value(v).unwrap(),
            &gpui_component::Rope::from(text),
            Encoding::Utf16,
        )
    })
    .expect("an outline");
    assert!(
        outline.symbols.iter().any(|s| s.name == "main"),
        "{outline:?}"
    );

    let references = client.request::<lsp_types::request::References>(lsp_types::ReferenceParams {
        text_document_position: lsp_types::TextDocumentPositionParams::new(
            doc_id(),
            Position::new(2, 11),
        ),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
        context: lsp_types::ReferenceContext {
            include_declaration: true,
        },
    });
    let found = within(
        30,
        Box::pin(async move {
            references
                .await
                .ok()
                .flatten()
                .map(|r| serde_json::to_value(r).unwrap())
        }),
    )
    .expect("references");
    let found: Vec<lsp_types::Location> = serde_json::from_value(found).unwrap();
    assert!(
        found.len() >= 2,
        "the declaration and the use of x: {found:?}"
    );

    let shutdown = client.request_raw("shutdown", Value::Null);
    within(10, Box::pin(async move { shutdown.await.ok() }));
    client.notify_raw("exit", Value::Null);
    let mut exited = false;
    for _ in 0..50 {
        if client.reap_if_exited() {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    client.kill();
    assert!(exited, "clangd exits on `exit`");
}

/// A store with one running server on the far end of two pipes, and one
/// document owned by `owner`. Returns the path and what the server reads.
mod harness {
    use std::io::Read as _;

    use gpui::{AppContext as _, Entity, TestAppContext, WindowHandle};
    use gpui_component::input::InputState;

    use super::super::*;
    use crate::ui::lsp::rpc::FrameReader;

    pub(super) struct FakeServer {
        frames: FrameReader,
        from_client: std::io::PipeReader,
        to_client: std::io::PipeWriter,
    }

    impl FakeServer {
        pub(super) fn next(&mut self) -> Value {
            let mut chunk = [0u8; 4096];
            loop {
                if let Some(body) = self.frames.next_frame() {
                    return serde_json::from_slice(&body).unwrap();
                }
                let n = self.from_client.read(&mut chunk).unwrap();
                assert!(n > 0, "the client closed its end");
                self.frames.push(&chunk[..n]);
            }
        }

        /// Answers the request `asked`, one of [`Self::next`].
        pub(super) fn answer(&mut self, asked: &Value, result: Value) {
            self.respond(asked, Ok(result));
        }

        pub(super) fn respond(&mut self, asked: &Value, result: Result<Value, ResponseError>) {
            use std::io::Write as _;
            let answer = crate::ui::lsp::rpc::response(asked["id"].clone(), result);
            self.to_client
                .write_all(&crate::ui::lsp::rpc::encode(&answer))
                .unwrap();
        }
    }

    pub(super) struct Setup {
        pub(super) window: WindowHandle<InputState>,
        pub(super) owner: Entity<InputState>,
        pub(super) other: Entity<InputState>,
        pub(super) path: PathBuf,
        pub(super) server: FakeServer,
    }

    pub(super) fn setup(cx: &mut TestAppContext) -> Setup {
        cx.update(|cx| {
            gpui_component::init(cx);
            cx.set_global(crate::core::config::Config::default());
        });
        let window = cx.add_window(|window, cx| {
            InputState::new(window, cx)
                .code_editor("rust")
                .multi_line(true)
                .default_value("fn foo() {}\n")
        });
        let owner = window.root(cx).unwrap();
        let other = window
            .update(cx, |_, window, cx| {
                cx.new(|cx| {
                    InputState::new(window, cx)
                        .code_editor("rust")
                        .multi_line(true)
                        .default_value("fn foo() { /* the other window's edit */ }\n")
                })
            })
            .unwrap();
        let path = test_path("/tmp/tty7-lsp-test/src/lib.rs");
        let server = serve(&owner, window.into(), &path, cx);
        Setup {
            window,
            owner,
            other,
            path,
            server,
        }
    }

    pub(super) fn key() -> ServerKey {
        ServerKey {
            name: "rust-analyzer",
            root: test_path("/tmp/tty7-lsp-test"),
        }
    }

    pub(super) fn client(cx: &mut TestAppContext) -> Arc<LspClient> {
        cx.update(|cx| cx.global::<LspStore>().servers[&key()].client.clone())
            .unwrap()
    }

    /// What a request to the server that goes out now is measured against.
    pub(super) fn snapshot(cx: &mut TestAppContext) -> Baseline {
        let client = client(cx);
        cx.update(|cx| LspStore::snapshot(&client, cx))
    }

    /// Opens `owner`'s text as the document at `path` with a new server.
    pub(super) fn serve(
        owner: &Entity<InputState>,
        window: AnyWindowHandle,
        path: &Path,
        cx: &mut TestAppContext,
    ) -> FakeServer {
        let path = path.to_path_buf();
        let (client_reads, server_writes) = std::io::pipe().unwrap();
        let (server_reads, client_writes) = std::io::pipe().unwrap();
        let (client, _events) =
            LspClient::from_streams("fake", client_reads, client_writes).unwrap();
        client.open_gate();
        let key = key();
        cx.update(|cx| {
            LspStore::ensure(cx);
            let text = owner.read(cx).text().clone();
            let store = cx.global_mut::<LspStore>();
            store.servers.insert(
                key.clone(),
                Server {
                    spec: servers::spec_for_language("rust").unwrap(),
                    label: "fake".into(),
                    generation: 1,
                    phase: Phase::Running,
                    client: Some(client),
                    caps: Rc::new(lsp_types::ServerCapabilities::default()),
                    encoding: Encoding::Utf16,
                    crashes: Vec::new(),
                    idle_seq: 0,
                    command_asked: None,
                    _tasks: Vec::new(),
                },
            );
            store.docs.insert(
                path.clone(),
                Doc {
                    uri: path_to_uri(&path).unwrap(),
                    language_id: "rust",
                    server: key,
                    version: 0,
                    owner: owner.downgrade(),
                    owner_id: owner.entity_id(),
                    app_id: owner.entity_id(),
                    app: WeakEntity::new_invalid(),
                    window: Some(window),
                    sent: Some(text),
                    dirty: false,
                    change_seq: 0,
                    symbols_seq: 0,
                    diagnostics: Vec::new(),
                    problems: (0, 0),
                },
            );
        });
        FakeServer {
            frames: FrameReader::default(),
            from_client: server_reads,
            to_client: server_writes,
        }
    }
}

/// The popover on an underline draws its message as Markdown; the Problems list
/// shows it as it came.
#[gpui::test]
fn a_link_in_a_diagnostic_leads_to_the_web_or_nowhere(cx: &mut gpui::TestAppContext) {
    let s = harness::setup(cx);
    let message = "See [a](https://example.com) or [b](ssh:x).";
    cx.update(|cx| {
        let params = lsp_types::PublishDiagnosticsParams {
            uri: path_to_uri(&s.path).unwrap(),
            diagnostics: vec![lsp_types::Diagnostic {
                range: Range::new(Position::new(0, 3), Position::new(0, 6)),
                message: message.into(),
                ..Default::default()
            }],
            version: None,
        };
        LspStore::update(cx, |store, cx| {
            store.publish_diagnostics(params, Encoding::Utf16, cx)
        });
        // What the set holds is only told by its `Debug`.
        let drawn = format!("{:?}", s.owner.read(cx).diagnostics().unwrap());
        assert!(
            drawn.contains("\"See [a](https://example.com) or [b](#) `ssh:x`.\""),
            "{drawn}"
        );
        let (_, listed) = LspStore::diagnostics_snapshot(cx).remove(0);
        assert_eq!(listed[0].message, message);
    });
}

/// The same file open in a second window is a second buffer, maybe with
/// other text. Its requests are refused before anything is sent, so the
/// server's copy stays the owner's.
#[gpui::test]
fn a_buffer_that_does_not_own_the_document_never_syncs(cx: &mut gpui::TestAppContext) {
    let mut s = harness::setup(cx);
    cx.update(|cx| {
        let other_text = s.other.read(cx).text().clone();
        let refused = LspStore::context(
            &s.path,
            s.other.entity_id(),
            Freshen::Text(&other_text),
            None,
            cx,
        );
        assert!(refused.is_none(), "a non-owner gets no server");

        let owner_text = gpui_component::Rope::from("fn foo() { owner(); }\n");
        let allowed = LspStore::context(
            &s.path,
            s.owner.entity_id(),
            Freshen::Text(&owner_text),
            None,
            cx,
        );
        assert!(allowed.is_some());
    });
    // The first thing the server hears is the owner's change: the other
    // buffer's text never went out.
    let change = s.server.next();
    assert_eq!(change["method"], "textDocument/didChange");
    assert_eq!(
        change["params"]["contentChanges"][0]["text"],
        "fn foo() { owner(); }\n"
    );
}

#[test]
fn an_edit_is_stale_when_a_file_it_touches_changed_opened_or_closed() {
    let rope = gpui_component::Rope::from;
    let (a, b, c) = (
        PathBuf::from("/a"),
        PathBuf::from("/b"),
        PathBuf::from("/c"),
    );
    let baseline = HashMap::from([(a.clone(), rope("x")), (b.clone(), rope("y"))]);
    let targets = vec![a.clone(), c.clone()];
    // `a` unchanged, `c` on disk then and now.
    let now = HashMap::from([(a.clone(), rope("x")), (b.clone(), rope("typed"))]);
    assert_eq!(
        first_stale(&targets, &now, &baseline),
        None,
        "only targets count"
    );
    // `a` typed in.
    let now = HashMap::from([(a.clone(), rope("x!"))]);
    assert_eq!(first_stale(&targets, &now, &baseline), Some(a.clone()));
    // `c` opened since.
    let now = HashMap::from([(a.clone(), rope("x")), (c.clone(), rope("z"))]);
    assert_eq!(first_stale(&targets, &now, &baseline), Some(c.clone()));
    // `a` closed since.
    assert_eq!(first_stale(&targets, &HashMap::new(), &baseline), Some(a));
}

/// A rename or code action's edit, answered against a text the buffer has
/// since moved on from, is dropped whole; answered against the text it
/// still holds, it is applied.
#[gpui::test]
async fn a_workspace_edit_for_a_changed_buffer_is_not_applied(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let s = harness::setup(cx);
    let rename = |cx: &mut gpui::App, baseline| {
        let mut changes = HashMap::new();
        changes.insert(
            path_to_uri(&s.path).unwrap(),
            vec![TextEdit {
                range: Range::new(Position::new(0, 3), Position::new(0, 6)),
                new_text: "bar".into(),
            }],
        );
        let edit = WorkspaceEdit {
            changes: Some(changes),
            ..Default::default()
        };
        apply_workspace_edit(edit, Encoding::Utf16, baseline, cx)
    };

    let baseline = harness::snapshot(cx);
    // Typed in after the request went out.
    s.window
        .update(cx, |state, window, cx| {
            state.set_value("fn foo() { typed }\n", window, cx)
        })
        .unwrap();
    let outcome = cx.update(|cx| rename(cx, baseline)).await;
    assert!(matches!(outcome, Outcome::Refused(Refusal::Changed(p)) if p == s.path));
    assert_eq!(
        cx.update(|cx| s.owner.read(cx).text().to_string()),
        "fn foo() { typed }\n"
    );

    cx.update(|cx| LspStore::update(cx, |store, cx| store.flush_from_owner(&s.path, cx)));
    let baseline = harness::snapshot(cx);
    let outcome = cx.update(|cx| rename(cx, baseline)).await;
    assert!(matches!(outcome, Outcome::Applied), "{outcome:?}");
    assert_eq!(
        cx.update(|cx| s.owner.read(cx).text().to_string()),
        "fn bar() { typed }\n"
    );
}

/// Turning the setting back on asks every window for its open files again,
/// which is what starts their servers.
#[gpui::test]
fn turning_lsp_back_on_offers_every_window_again(cx: &mut gpui::TestAppContext) {
    use std::cell::Cell;
    cx.update(|cx| cx.set_global(crate::core::config::Config::default()));
    let asked = Rc::new(Cell::new(0));
    let window_gone = Rc::new(Cell::new(false));
    cx.update(|cx| {
        let asked = asked.clone();
        LspStore::register_window(
            EntityId::from(1u64),
            Rc::new(move |_| {
                asked.set(asked.get() + 1);
                true
            }),
            cx,
        );
        let gone = window_gone.clone();
        LspStore::register_window(
            EntityId::from(2u64),
            Rc::new(move |_| {
                gone.set(true);
                false
            }),
            cx,
        );
    });
    let set = |cx: &mut gpui::TestAppContext, on: bool| {
        cx.update(|cx| {
            cx.update_global::<crate::core::config::Config, _>(|c, _| c.editor_lsp = on)
        });
        cx.run_until_parked();
    };
    set(cx, false);
    assert_eq!(asked.get(), 0, "turning it off asks nobody");
    set(cx, true);
    assert_eq!(asked.get(), 1);
    assert!(window_gone.get());
    // A closed window is forgotten; one still open is asked on every turn-on.
    set(cx, false);
    set(cx, true);
    assert_eq!(asked.get(), 2);
    assert_eq!(cx.update(|cx| cx.global::<LspStore>().windows.len()), 1);
}

/// Edits that reach files with no buffer open. The attribute, which the
/// declaration of this file has already, is for the host boundary check: it
/// skips test modules by it.
#[cfg(test)]
mod closed_files {
    use std::time::Duration;

    use gpui::{AppContext as _, TestAppContext, VisualTestContext};
    use gpui_component::{Root, WindowExt as _};

    use super::*;

    /// A project with a server and one open file. Its window shows no
    /// notifications; `notices` does.
    struct Project {
        s: harness::Setup,
        dir: tempfile::TempDir,
        notices: AnyWindowHandle,
    }

    impl Project {
        fn new(cx: &mut TestAppContext) -> Self {
            cx.executor().allow_parking();
            let s = harness::setup(cx);
            let notices = cx.add_window(|window, cx| {
                let empty = cx.new(|_| gpui::Empty);
                Root::new(empty, window, cx)
            });
            Self {
                s,
                dir: tempfile::tempdir().unwrap(),
                notices: notices.into(),
            }
        }

        fn file(&self, name: &str, text: &str) -> PathBuf {
            let path = self.dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            path
        }

        fn open_text(&self, cx: &mut TestAppContext) -> String {
            cx.update(|cx| self.s.owner.read(cx).text().to_string())
        }

        fn noticed(&self, cx: &mut TestAppContext) -> usize {
            cx.update_window(self.notices, |_, window, cx| window.notifications(cx).len())
                .unwrap()
        }
    }

    /// Lets the files written so far count as older than a request made now.
    pub(super) fn age() {
        std::thread::sleep(Duration::from_millis(50));
    }

    /// `foo` at the fourth column of each file's first line becomes `bar`.
    fn renaming(paths: &[&Path]) -> WorkspaceEdit {
        let edit = TextEdit {
            range: Range::new(Position::new(0, 3), Position::new(0, 6)),
            new_text: "bar".into(),
        };
        let edits = |path: &&Path| TextDocumentEdit {
            text_document: OptionalVersionedTextDocumentIdentifier {
                uri: path_to_uri(path).unwrap(),
                version: None,
            },
            edits: vec![OneOf::Left(edit.clone())],
        };
        WorkspaceEdit {
            document_changes: Some(DocumentChanges::Edits(paths.iter().map(edits).collect())),
            ..Default::default()
        }
    }

    pub(super) fn rename(
        paths: &[&Path],
        baseline: Baseline,
        cx: &mut TestAppContext,
    ) -> Task<Outcome> {
        let baseline = Baseline {
            old_name: Some("foo".into()),
            ..baseline
        };
        cx.update(|cx| apply_workspace_edit(renaming(paths), Encoding::Utf16, baseline, cx))
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[gpui::test]
    async fn open_and_closed_files_are_edited_together(cx: &mut TestAppContext) {
        let p = Project::new(cx);
        let a = p.file("a.rs", "\u{feff}fn foo() {}\r\n");
        let b = p.file("b.rs", "fn foo() {}\n");
        age();
        let baseline = harness::snapshot(cx);
        let outcome = rename(&[&a, &p.s.path, &b], baseline, cx).await;
        assert!(matches!(outcome, Outcome::Applied), "{outcome:?}");
        assert_eq!(read(&a), "\u{feff}fn bar() {}\r\n");
        assert_eq!(read(&b), "fn bar() {}\n");
        assert_eq!(p.open_text(cx), "fn bar() {}\n");
    }

    /// A script stays executable, and the other names of a file see the change.
    #[cfg(unix)]
    #[gpui::test]
    async fn a_closed_file_is_written_as_the_editor_saves_one(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt as _;

        let p = Project::new(cx);
        let script = p.file("script", "fn foo() {}\n");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let shared = p.file("shared.rs", "fn foo() {}\n");
        let other_name = p.dir.path().join("other.rs");
        std::fs::hard_link(&shared, &other_name).unwrap();
        let real = p.file("real.rs", "fn foo() {}\n");
        let link = p.dir.path().join("link.rs");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        age();

        let baseline = harness::snapshot(cx);
        // The server knows one file by two names.
        let outcome = rename(&[&script, &shared, &link, &real], baseline, cx).await;
        assert!(matches!(outcome, Outcome::Applied), "{outcome:?}");
        let mode = std::fs::metadata(&script).unwrap().permissions().mode();
        assert_eq!(
            (read(&script).as_str(), mode & 0o777),
            ("fn bar() {}\n", 0o755)
        );
        assert_eq!(read(&other_name), "fn bar() {}\n");
        assert_eq!(read(&real), "fn bar() {}\n");
        assert_eq!(std::fs::read_link(&link).unwrap(), real);
    }

    /// One closed file is not as the server took it, or cannot be written, and
    /// neither the buffer nor the other closed files are touched.
    #[gpui::test]
    async fn one_file_that_does_not_fit_stops_the_whole_edit(cx: &mut TestAppContext) {
        let p = Project::new(cx);
        let good = p.file("good.rs", "fn foo() {}\n");
        let bad = p.file("bad.rs", "fn foo() {}\n");
        let files = [good.as_path(), &p.s.path, &bad];
        let real_bad = bad.canonicalize().unwrap();
        let untouched = |cx: &mut TestAppContext| {
            assert_eq!(read(&good), "fn foo() {}\n");
            assert_eq!(p.open_text(cx), "fn foo() {}\n");
        };

        // Written after the request went out, with the old name still in place.
        age();
        let baseline = harness::snapshot(cx);
        p.file("bad.rs", "fn foo() { agent }\n");
        let outcome = rename(&files, baseline, cx).await;
        assert!(
            matches!(&outcome, Outcome::Refused(Refusal::Changed(f)) if *f == real_bad),
            "{outcome:?}"
        );
        assert_eq!(read(&bad), "fn foo() { agent }\n");
        untouched(cx);

        // Written before, and the server had not noticed.
        p.file("bad.rs", "// agent\nfn foo() {}\n");
        age();
        let baseline = harness::snapshot(cx);
        let outcome = rename(&files, baseline, cx).await;
        assert!(
            matches!(&outcome, Outcome::Refused(Refusal::Mismatch(f)) if *f == real_bad),
            "{outcome:?}"
        );
        assert_eq!(read(&bad), "// agent\nfn foo() {}\n");
        untouched(cx);

        // Neither: it is protected.
        p.file("bad.rs", "fn foo() {}\n");
        let mut permissions = std::fs::metadata(&bad).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&bad, permissions).unwrap();
        age();
        let baseline = harness::snapshot(cx);
        let outcome = rename(&files, baseline, cx).await;
        assert!(
            matches!(&outcome, Outcome::Refused(Refusal::Io(f, _)) if *f == real_bad),
            "{outcome:?}"
        );
        assert_eq!(read(&bad), "fn foo() {}\n");
        untouched(cx);

        // Not text tty7 can put back as it was.
        let latin = p.dir.path().join("latin.rs");
        std::fs::write(&latin, b"fn foo() {} // caf\xe9\n").unwrap();
        age();
        let baseline = harness::snapshot(cx);
        let outcome = rename(&[&good, &latin], baseline, cx).await;
        assert!(
            matches!(&outcome, Outcome::Refused(Refusal::NotUtf8(_))),
            "{outcome:?}"
        );
        untouched(cx);
    }

    /// The buffers are looked at once more after the closed files were read.
    #[gpui::test]
    fn buffers_are_not_edited_if_one_changed_while_files_were_read(cx: &mut TestAppContext) {
        let p = Project::new(cx);
        let paths = [p.s.path.clone()];
        let baseline = harness::snapshot(cx);
        cx.update(|cx| {
            let texts = LspStore::texts_of(&paths, cx);
            let files = workspace_edit_files(renaming(&[&p.s.path])).unwrap();
            let open = apply::targets(files, &paths.iter().cloned().collect()).unwrap();
            let edit = |texts: &_, baseline: &_, cx: &mut App| {
                edit_buffers(&open, &paths, texts, baseline, Encoding::Utf16, cx)
            };
            let typed = HashMap::from([(paths[0].clone(), Rope::from("fn foo() {"))]);
            let not_told = Baseline {
                server: baseline.server.clone(),
                ..Baseline::nothing_known()
            };
            for (texts, baseline) in [(&typed, &baseline), (&texts, &not_told)] {
                let edited = edit(texts, baseline, cx);
                assert!(matches!(edited, Err(Refusal::Changed(_))), "{edited:?}");
                assert_eq!(p.s.owner.read(cx).text().to_string(), "fn foo() {}\n");
            }
            edit(&texts, &baseline, cx).unwrap();
            assert_eq!(p.s.owner.read(cx).text().to_string(), "fn bar() {}\n");
        });
    }

    #[test]
    fn a_write_that_fails_midway_says_which_files_were_changed() {
        let dir = tempfile::tempdir().unwrap();
        let planned = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, "old").unwrap();
            Planned {
                path,
                old: "old".into(),
                new: "new".into(),
            }
        };
        let as_it_was = || Planned {
            new: "old".into(),
            ..planned("same")
        };
        let all = || vec![planned("a"), planned("b"), as_it_was(), planned("c")];
        let path = |name: &str| dir.path().join(name);
        let open = vec![path("open")];

        assert!(matches!(write_planned(all(), Vec::new()), Outcome::Applied));
        assert_eq!(read(&path("c")), "new");

        let files = all();
        std::fs::write(path("b"), "agent").unwrap();
        let outcome = write_planned(files, open.clone());
        let Outcome::Partly {
            changed,
            unchanged,
            why: Refusal::Changed(why),
        } = outcome
        else {
            panic!("{outcome:?}");
        };
        assert_eq!(changed, [path("open"), path("a")]);
        assert_eq!(unchanged, [path("b"), path("c")]);
        assert_eq!(why, path("b"));
        assert_eq!(read(&path("a")), "new");
        assert_eq!(read(&path("b")), "agent");
        assert_eq!(read(&path("c")), "old");

        let files = all();
        std::fs::remove_file(path("a")).unwrap();
        let outcome = write_planned(files, Vec::new());
        assert!(
            matches!(&outcome, Outcome::Refused(Refusal::Io(f, _)) if *f == path("a")),
            "nothing had been changed: {outcome:?}"
        );
        assert!(!path("a").exists());
        assert_eq!(read(&path("b")), "old");
    }

    /// Runs what is pending, on this thread and the ones for files, until
    /// `done` has something.
    pub(super) fn wait<T>(
        cx: &mut TestAppContext,
        mut done: impl FnMut(&mut TestAppContext) -> Option<T>,
    ) -> T {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            cx.run_until_parked();
            if let Some(value) = done(cx) {
                return value;
            }
            assert!(Instant::now() < deadline, "it never came");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// The server asks for `edit` itself; what it is answered.
    fn applied(p: &mut Project, edit: WorkspaceEdit, cx: &mut TestAppContext) -> Value {
        ask(edit, cx);
        answered(p, cx)
    }

    fn ask(edit: WorkspaceEdit, cx: &mut TestAppContext) {
        let request = ServerEvent::Request {
            id: json!(7),
            method: "workspace/applyEdit".into(),
            params: json!({ "edit": edit }),
        };
        cx.update(|cx| {
            LspStore::update(cx, |store, cx| {
                store.handle_event(&harness::key(), 1, request, cx)
            })
        });
    }

    fn answered(p: &mut Project, cx: &mut TestAppContext) -> Value {
        let answered = std::thread::scope(|scope| {
            let server = &mut p.s.server;
            let answer = scope.spawn(move || {
                loop {
                    let message = server.next();
                    if message["id"] == 7 {
                        return message;
                    }
                }
            });
            wait(cx, |_| answer.is_finished().then_some(()));
            answer.join().unwrap()
        });
        cx.run_until_parked();
        answered["result"].clone()
    }

    #[gpui::test]
    fn a_server_is_told_whether_its_edit_was_made(cx: &mut TestAppContext) {
        crate::ui::i18n::set_locale("en");
        let mut p = Project::new(cx);
        let open = p.s.path.clone();
        let a = p.file("a.rs", "fn foo() {}\n");
        let b = p.file("b.rs", "fn foo() {}\n");
        age();
        let answer = applied(&mut p, renaming(&[&open, &a]), cx);
        assert_eq!(answer, json!({ "applied": true }));
        assert_eq!(read(&a), "fn bar() {}\n");
        assert_eq!(p.noticed(cx), 0);

        let c = p.file("c.rs", "fn\n");
        age();
        let answer = applied(&mut p, renaming(&[&b, &c]), cx);
        assert_eq!(answer["applied"], false);
        let why = answer["failureReason"].as_str().unwrap();
        assert!(why.contains("c.rs is not what"), "{why}");
        assert_eq!(read(&b), "fn foo() {}\n");
        assert_eq!(p.noticed(cx), 1, "and so is the user");
    }

    /// The text the server had when it worked out the edit is not the one it
    /// has been sent since.
    #[gpui::test]
    fn an_edit_for_an_older_version_of_an_open_file_is_not_made(cx: &mut TestAppContext) {
        let mut p = Project::new(cx);
        let open = p.s.path.clone();
        let text = Rope::from("fn foo() {}\n// typed\n");
        p.s.window
            .update(cx, |state, window, cx| {
                state.set_value(text.to_string(), window, cx)
            })
            .unwrap();
        cx.update(|cx| LspStore::update(cx, |store, _| store.flush_text(&open, &text)));

        let version = |version| {
            let mut edit = renaming(&[&open]);
            let Some(DocumentChanges::Edits(edits)) = &mut edit.document_changes else {
                unreachable!()
            };
            edits[0].text_document.version = Some(version);
            edit
        };
        assert_eq!(applied(&mut p, version(0), cx)["applied"], false);
        assert_eq!(p.open_text(cx), text.to_string());
        assert_eq!(applied(&mut p, version(1), cx)["applied"], true);
        assert_eq!(p.open_text(cx), "fn bar() {}\n// typed\n");
    }

    /// The same for an answer to a request, whether or not it says which
    /// version it is for.
    #[gpui::test]
    async fn an_answer_for_an_older_text_of_an_open_file_is_not_applied(cx: &mut TestAppContext) {
        let mut p = Project::new(cx);
        let open = p.file("open.rs", "fn foo() {}\n");
        let open = local_spelling_buf(open.canonicalize().unwrap());
        p.s.server = harness::serve(&p.s.owner, p.s.window.into(), &open, cx);
        age();
        let renamed = async |version, baseline, cx: &mut TestAppContext| {
            let mut edit = renaming(&[&open]);
            let Some(DocumentChanges::Edits(edits)) = &mut edit.document_changes else {
                unreachable!()
            };
            edits[0].text_document.version = version;
            cx.update(|cx| apply_workspace_edit(edit, Encoding::Utf16, baseline, cx))
                .await
        };

        // The request goes out before the last change has been sent.
        let text = Rope::from("fn foo() {}\n// typed\n");
        p.s.window
            .update(cx, |state, window, cx| {
                state.set_value(text.to_string(), window, cx)
            })
            .unwrap();
        let baseline = harness::snapshot(cx);
        cx.update(|cx| LspStore::update(cx, |store, _| store.flush_text(&open, &text)));
        let outcome = renamed(None, baseline, cx).await;
        assert!(
            matches!(&outcome, Outcome::Refused(Refusal::Changed(f)) if *f == open),
            "{outcome:?}"
        );
        assert_eq!(p.open_text(cx), text.to_string());

        let baseline = harness::snapshot(cx);
        let outcome = renamed(Some(0), baseline, cx).await;
        assert!(
            matches!(&outcome, Outcome::Refused(Refusal::Changed(f)) if *f == open),
            "{outcome:?}"
        );
        assert_eq!(p.open_text(cx), text.to_string());

        // gopls puts 0 for what it does not have open itself.
        cx.update(|cx| {
            let doc = cx.global_mut::<LspStore>().docs.get_mut(&open).unwrap();
            doc.server.name = "gopls";
        });
        let baseline = harness::snapshot(cx);
        let outcome = renamed(Some(0), baseline, cx).await;
        assert!(matches!(outcome, Outcome::Applied), "{outcome:?}");
        assert_eq!(p.open_text(cx), "fn bar() {}\n// typed\n");
    }

    /// It is not taken for a closed file then, with what is on disk in place of
    /// what the server was sent.
    #[gpui::test]
    fn an_edit_is_not_made_to_a_file_that_was_closed_since(cx: &mut TestAppContext) {
        let mut p = Project::new(cx);
        let path = p.file("open.rs", "fn foo() {}\n").canonicalize().unwrap();
        p.s.server = harness::serve(&p.s.owner, p.s.window.into(), &path, cx);
        age();
        ask(renaming(&[&path]), cx);
        cx.update(|cx| LspStore::update(cx, |store, cx| store.close_doc(&path, cx)));
        assert_eq!(answered(&mut p, cx)["applied"], false);
        assert_eq!(read(&path), "fn foo() {}\n");
    }

    #[test]
    fn edits_to_one_file_under_two_names_have_to_be_for_one_version() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file.rs");
        std::fs::write(&file, "fn foo() {}\n").unwrap();
        let again = dir
            .path()
            .join(".")
            .join("..")
            .join(dir.path().file_name().unwrap());
        let again = again.join("file.rs");
        let targets = |a, b| {
            let edits = |path: &Path| workspace_edit_files(renaming(&[path])).unwrap().remove(0).2;
            let one = (path_to_uri(&file).unwrap(), a, edits(&file));
            let other = (path_to_uri(&again).unwrap(), b, edits(&file));
            apply::targets(vec![one, other], &Default::default())
        };
        assert_eq!(targets(Some(1), None).unwrap().len(), 1);
        assert!(matches!(
            targets(Some(1), Some(2)),
            Err(Refusal::Mismatch(_))
        ));
    }

    /// typescript-language-server makes the file it moves code to, empty, and
    /// then asks for the code to be put there.
    #[gpui::test]
    fn an_edit_can_fill_a_file_the_server_just_made(cx: &mut TestAppContext) {
        let mut p = Project::new(cx);
        let made = p.file("made.ts", "");
        let mut edit = renaming(&[&made]);
        let Some(DocumentChanges::Edits(edits)) = &mut edit.document_changes else {
            unreachable!()
        };
        edits[0].edits = vec![OneOf::Left(TextEdit {
            range: Range::new(Position::new(0, 0), Position::new(0, 0)),
            new_text: "export {};\n".into(),
        })];
        assert_eq!(applied(&mut p, edit, cx), json!({ "applied": true }));
        assert_eq!(read(&made), "export {};\n");
    }

    /// Fills the menu of code actions with `action`, picks it after
    /// `meanwhile`, and says when it is done with.
    fn pick(
        p: &mut Project,
        action: Value,
        meanwhile: impl FnOnce(),
        cx: &mut TestAppContext,
    ) -> Rc<std::cell::Cell<bool>> {
        cx.update(|cx| {
            let store = cx.global_mut::<LspStore>();
            let server = store.servers.get_mut(&harness::key()).unwrap();
            server.caps = Rc::new(ServerCapabilities {
                code_action_provider: Some(lsp_types::CodeActionProviderCapability::Simple(true)),
                ..Default::default()
            });
            providers::install(&p.s.owner, &p.s.path, WeakEntity::new_invalid(), cx);
        });
        let owner = p.s.owner.clone();
        let provider = cx.update(|cx| owner.read(cx).lsp.code_action_providers[0].clone());
        let menu = cx
            .update_window(p.s.window.into(), |_, window, cx| {
                provider.code_actions(owner.clone(), 0..0, window, cx)
            })
            .unwrap();
        let asked = p.s.server.next();
        assert_eq!(asked["method"], "textDocument/codeAction");
        p.s.server.answer(&asked, json!([action]));
        let slot = Rc::new(std::cell::RefCell::new(None));
        let filled = slot.clone();
        cx.spawn(async move |_| *filled.borrow_mut() = Some(menu.await.unwrap()))
            .detach();
        let action = wait(cx, |_| slot.borrow_mut().take()).remove(0);

        meanwhile();
        let picked = cx
            .update_window(p.s.window.into(), |_, window, cx| {
                // As the menu does it: inside the buffer's own update.
                owner.update(cx, |_, cx| {
                    provider.perform_code_action(cx.entity(), action, true, window, cx)
                })
            })
            .unwrap();
        let done = Rc::new(std::cell::Cell::new(false));
        let flag = done.clone();
        cx.spawn(async move |_| {
            let _ = picked.await;
            flag.set(true);
        })
        .detach();
        done
    }

    /// An action is measured against the moment its menu was filled, however
    /// long that stays open.
    #[gpui::test]
    fn an_action_from_an_old_menu_leaves_a_file_changed_since(cx: &mut TestAppContext) {
        let mut p = Project::new(cx);
        let closed = p.file("closed.rs", "fn foo() {}\n");
        let agent = || std::fs::write(&closed, "fn foo() { agent }\n").unwrap();
        let fix = json!({ "title": "Fix", "edit": renaming(&[&closed]) });

        age();
        let done = pick(&mut p, fix.clone(), agent, cx);
        wait(cx, |_| done.get().then_some(()));
        assert_eq!(read(&closed), "fn foo() { agent }\n");
        assert_eq!(p.noticed(cx), 1);

        age();
        let done = pick(&mut p, fix, || {}, cx);
        wait(cx, |_| done.get().then_some(()));
        assert_eq!(read(&closed), "fn bar() { agent }\n");
        assert_eq!(p.noticed(cx), 1);
    }

    /// So is the edit a server asks for to carry out an action that is a
    /// command.
    #[gpui::test]
    fn a_command_from_an_old_menu_leaves_a_file_changed_since(cx: &mut TestAppContext) {
        let mut p = Project::new(cx);
        let closed = p.file("closed.rs", "fn foo() {}\n");
        let agent = || std::fs::write(&closed, "fn foo() { agent }\n").unwrap();
        let fix = json!({ "title": "Fix", "command": { "title": "Fix", "command": "fix" } });

        for (meanwhile, applies) in [(&agent as &dyn Fn(), false), (&|| {}, true)] {
            age();
            let done = pick(&mut p, fix.clone(), meanwhile, cx);
            cx.run_until_parked();
            let asked = p.s.server.next();
            assert_eq!(asked["method"], "workspace/executeCommand");
            // Long after the file was written.
            age();
            let answer = applied(&mut p, renaming(&[&closed]), cx);
            assert_eq!(answer["applied"], applies);
            p.s.server.answer(&asked, Value::Null);
            wait(cx, |_| done.get().then_some(()));
            assert_eq!(p.noticed(cx), 1);
        }
        assert_eq!(read(&closed), "fn bar() { agent }\n");
    }

    /// What the server asks for once it has answered the command is not
    /// measured against that menu any more.
    #[gpui::test]
    fn a_command_that_was_answered_is_over(cx: &mut TestAppContext) {
        let mut p = Project::new(cx);
        let closed = p.file("closed.rs", "fn fob() {}\n");
        let fix = json!({ "title": "Fix", "command": { "title": "Fix", "command": "fix" } });
        for result in [Ok(Value::Null), Err(ResponseError::method_not_found("fix"))] {
            let done = pick(&mut p, fix.clone(), || {}, cx);
            cx.run_until_parked();
            let asked = p.s.server.next();
            p.s.server.respond(&asked, result);
            wait(cx, |_| done.get().then_some(()));
            p.file("closed.rs", "fn foo() {}\n");
            age();
            let answer = applied(&mut p, renaming(&[&closed]), cx);
            assert_eq!(answer, json!({ "applied": true }));
            assert_eq!(read(&closed), "fn bar() {}\n");
        }

        // Another one has gone out by the time the first is answered.
        let done = pick(&mut p, fix, || {}, cx);
        cx.run_until_parked();
        let asked = p.s.server.next();
        let (client, newer) = (harness::client(cx), SystemTime::now());
        cx.update(|cx| LspStore::command_goes_out(&client, newer, cx));
        p.s.server.answer(&asked, Value::Null);
        wait(cx, |_| done.get().then_some(()));
        let server = |cx: &App| cx.global::<LspStore>().servers[&harness::key()].command_asked;
        assert_eq!(cx.update(|cx| server(cx)), Some(newer));
    }

    /// F2 in the real editor: the name that was under the cursor is what has to
    /// be found in the closed file.
    #[gpui::test]
    fn a_rename_from_the_editor_checks_for_the_old_name(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = crate::ui::app::test_window::harness_with_tabs(cx, 1);
        // The server is the test's own.
        vcx.update(|_, cx| {
            cx.global_mut::<crate::core::config::Config>().editor_lsp = false;
        });
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (open, closed) = (root.join("open.rs"), root.join("closed.rs"));
        std::fs::write(&open, "fn foo() {}\n").unwrap();
        std::fs::write(&closed, "fn fob() {}\n").unwrap();
        app.update_in(&mut vcx, |app, window, cx| {
            app.open_file_in_editor(&open, window, cx)
        });
        let file = wait(&mut vcx, |cx| {
            app.read_with(cx, |app, _| app.editor_local_files().pop())
        });
        let window = vcx.update(|window, _| window.window_handle());
        let mut server = harness::serve(&file.input, window, &open, &mut vcx);

        let mut rename = |vcx: &mut VisualTestContext| {
            age();
            app.update_in(vcx, |app, window, cx| {
                app.lsp_rename(file.id, 4, "bar".into(), window, cx)
            });
            let asked = server.next();
            assert_eq!(asked["method"], "textDocument/rename");
            server.answer(&asked, json!(renaming(&[&open, &closed])));
        };
        rename(&mut vcx);
        wait(&mut vcx, |cx| {
            let shown = cx.update_window(window, |_, window, cx| window.notifications(cx).len());
            (shown.unwrap() == 1).then_some(())
        });
        assert_eq!(read(&closed), "fn fob() {}\n");
        let text = |cx: &mut TestAppContext| cx.update(|cx| file.input.read(cx).text().to_string());
        assert_eq!(text(&mut vcx), "fn foo() {}\n");

        std::fs::write(&closed, "fn foo() {}\n").unwrap();
        rename(&mut vcx);
        wait(&mut vcx, |_| {
            (read(&closed) == "fn bar() {}\n").then_some(())
        });
        assert_eq!(text(&mut vcx), "fn bar() {}\n");

        // With its window closed before the answer, another one says so.
        std::fs::write(&closed, "fn fob() {}\n").unwrap();
        let other = vcx.cx.add_window(|window, cx| {
            let empty = cx.new(|_| gpui::Empty);
            Root::new(empty, window, cx)
        });
        app.update_in(&mut vcx, |app, window, cx| {
            app.lsp_rename(file.id, 4, "baz".into(), window, cx);
            window.remove_window();
        });
        let asked = loop {
            let asked = server.next();
            if asked["method"] == "textDocument/rename" {
                break asked;
            }
        };
        server.answer(&asked, json!(renaming(&[&closed])));
        wait(&mut vcx, |cx| {
            let shown =
                cx.update_window(other.into(), |_, window, cx| window.notifications(cx).len());
            (shown.unwrap() == 1).then_some(())
        });
        assert_eq!(read(&closed), "fn fob() {}\n");
    }
}

/// Whether a server is started at all: the real editor, real files, and in
/// place of each server a program that writes down where it runs. The attribute
/// repeats `test` for the host boundary check, as above.
#[cfg(all(test, unix))]
mod asking {
    use std::os::unix::fs::PermissionsExt as _;

    use gpui::{AppContext as _, Entity, Modifiers, TestAppContext, VisualTestContext};
    use gpui_component::WindowExt as _;

    use super::closed_files::{self, wait};
    use super::*;
    use crate::core::config::{Config, config_path};
    use crate::ui::app::Tty7App;

    const RUST: &str = "rust-analyzer";
    const TS: &str = "typescript-language-server";

    struct Bench {
        app: Entity<Tty7App>,
        vcx: VisualTestContext,
        dir: tempfile::TempDir,
        _streams: Vec<crate::daemon::transport::Stream>,
    }

    impl Bench {
        fn new(cx: &mut TestAppContext) -> Self {
            let (app, vcx, streams) = crate::ui::app::test_window::harness_with_tabs(cx, 1);
            let mut bench = Self {
                app,
                vcx,
                dir: tempfile::tempdir().unwrap(),
                _streams: streams,
            };
            for name in [RUST, TS] {
                // Answers `initialize`, the first request, once it is there: an
                // answer to what was not asked yet is dropped. From then on it
                // only listens, until its input closes. Its output has to stay
                // open for that long: closed, the server is taken for gone.
                let script = r#"#!/bin/sh
echo "NAME $PWD" >> "RUNS"
read -r request
body='{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}'
printf 'Content-Length: %s\r\n\r\n%s' "${#body}" "$body"
exec cat 3>&1 > /dev/null
"#;
                let script = script
                    .replace("NAME", name)
                    .replace("RUNS", bench.path("runs").to_str().unwrap());
                let program = bench.file(&format!("bin/{name}"), &script);
                std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            bench.look_in_bin();
            bench
        }

        fn look_in_bin(&mut self) {
            let bin = self.path("bin").into_os_string();
            self.vcx.update(|_, cx| {
                LspStore::update(cx, |store, _| store.search_path = Some(bin));
            });
        }

        /// As if tty7 had been quit and started again with the same files.
        fn start_over(&mut self) {
            self.vcx
                .update(|_, cx| drop(cx.remove_global::<LspStore>()));
            self.look_in_bin();
            self.app
                .update_in(&mut self.vcx, |app, _, cx| app.lsp_sync_buffers(cx));
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().canonicalize().unwrap().join(name)
        }

        fn file(&self, name: &str, text: &str) -> PathBuf {
            let path = self.path(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            path
        }

        /// Opens the file `name`, made here if there is none.
        fn open(&mut self, name: &str) -> PathBuf {
            let path = self.path(name);
            if !path.exists() {
                self.file(name, "");
            }
            self.app.update_in(&mut self.vcx, |app, window, cx| {
                app.open_file_in_editor(&path, window, cx)
            });
            self.wait_for(&path);
            path
        }

        fn wait_for(&mut self, path: &Path) {
            let app = self.app.clone();
            wait(&mut self.vcx, |cx| {
                let front = app.read_with(cx, |app, _| app.editor_active_local_file());
                front.is_some_and(|f| f.path == path).then_some(())
            });
        }

        /// What was started, whether or not it has got going: that happens in
        /// the same turn as the file opens, so nothing here means nothing comes.
        fn started(&mut self) -> Vec<(&'static str, PathBuf)> {
            self.vcx.run_until_parked();
            let mut started: Vec<_> = self.vcx.update(|_, cx| {
                let servers = &cx.global::<LspStore>().servers;
                servers.keys().map(|k| (k.name, k.root.clone())).collect()
            });
            started.sort();
            started
        }

        /// Waits until as many servers as `runs` say they run, and there.
        fn assert_runs(&mut self, runs: &[(&str, &str)]) {
            let file = self.path("runs");
            let read = || std::fs::read_to_string(&file).unwrap_or_default();
            wait(&mut self.vcx, |_| {
                (read().lines().count() >= runs.len()).then_some(())
            });
            let expected: String = runs
                .iter()
                .map(|(name, root)| format!("{name} {}\n", self.path(root).display()))
                .collect();
            assert_eq!(read(), expected);
        }

        fn shows(&mut self, what: &'static str) -> bool {
            self.vcx.run_until_parked();
            self.vcx.debug_bounds(what).is_some()
        }

        fn click(&mut self, what: &'static str) {
            self.vcx.run_until_parked();
            let at = self.vcx.debug_bounds(what).expect(what).center();
            self.vcx.simulate_click(at, Modifiers::default());
            self.vcx.run_until_parked();
        }

        /// The project the front file's strip asks about.
        fn asked(&mut self) -> Option<PathBuf> {
            let shown = self.shows("lsp-allow");
            assert_eq!(self.shows("lsp-deny"), shown);
            let held = self.app.update_in(&mut self.vcx, |app, _, cx| {
                let f = app.editor_active_local_file()?;
                LspStore::held(cx.entity_id(), &f.path, cx).cloned()
            });
            shown.then(|| held.expect("a question is about a file").project)
        }

        fn set_enabled(&mut self, on: bool) {
            self.vcx.update(|_, cx| {
                cx.update_global::<Config, _>(|c, _| c.editor_lsp = on);
            });
            self.vcx.run_until_parked();
        }
    }

    #[gpui::test]
    fn no_server_runs_in_a_project_until_it_is_allowed_there(cx: &mut TestAppContext) {
        let mut b = Bench::new(cx);
        b.file("repo/Cargo.toml", "[package]\n");
        let main = b.open("repo/src/main.rs");
        assert_eq!(b.started(), []);
        assert_eq!(b.asked(), Some(b.path("repo")));

        // Left alone, the question changes nothing about the editor.
        b.app.update_in(&mut b.vcx, |app, window, cx| {
            let input = app.editor_active_local_file().unwrap().input;
            input.update(cx, |state, cx| state.insert("fn main() {}\n", window, cx));
            app.editor_save_active(window, cx);
        });
        wait(&mut b.vcx, |_| {
            (std::fs::read_to_string(&main).unwrap() == "fn main() {}\n").then_some(())
        });
        b.open("repo/src/lib.rs");
        assert_eq!(b.started(), []);

        b.click("lsp-allow");
        assert_eq!(b.started(), [(RUST, b.path("repo"))]);
        assert_eq!(b.asked(), None);
        b.assert_runs(&[(RUST, "repo")]);

        // Another file of it, and another start of tty7.
        b.open("repo/src/other.rs");
        assert_eq!(b.asked(), None);
        b.start_over();
        assert_eq!(b.started(), [(RUST, b.path("repo"))]);
        assert_eq!(b.asked(), None);
        b.assert_runs(&[(RUST, "repo"); 2]);

        // A project next to it is another matter.
        b.file("repo2/Cargo.toml", "[package]\n");
        b.open("repo2/src/main.rs");
        assert_eq!(b.asked(), Some(b.path("repo2")));
        assert_eq!(b.started(), [(RUST, b.path("repo"))]);
        b.assert_runs(&[(RUST, "repo"); 2]);
    }

    #[gpui::test]
    fn a_project_that_was_refused_is_not_asked_about_again(cx: &mut TestAppContext) {
        let mut b = Bench::new(cx);
        b.file("repo/Cargo.toml", "[package]\n");
        b.open("repo/src/main.rs");
        b.click("lsp-deny");
        for _ in 0..2 {
            assert_eq!(b.asked(), None);
            assert_eq!(b.started(), []);
            b.open("repo/src/lib.rs");
            assert_eq!(b.asked(), None);
            assert_eq!(b.started(), []);
            b.start_over();
        }

        // The status bar says why there is no server, and is the way back.
        b.click("lsp-not-allowed");
        assert_eq!(b.asked(), Some(b.path("repo")));
        assert_eq!(b.started(), [], "asking is not allowing");
        b.click("lsp-allow");
        assert!(!b.shows("lsp-not-allowed"));
        assert_eq!(b.started(), [(RUST, b.path("repo"))]);
        b.assert_runs(&[(RUST, "repo")]);
    }

    /// The other ways a file comes to be open, and a server to be started.
    #[gpui::test]
    fn every_way_to_a_server_goes_by_the_answer(cx: &mut TestAppContext) {
        let mut b = Bench::new(cx);
        b.file("repo/Cargo.toml", "[package]\n");
        b.file("dep/Cargo.toml", "[package]\n");
        let dep = b.file("dep/src/lib.rs", "fn dep() {}\n");
        b.open("repo/src/main.rs");
        b.click("lsp-allow");
        let up = [(RUST, b.path("repo"))];
        assert_eq!(b.started(), up);

        // Another server in the same project, in a package of its own that is
        // part of the repository or only lies in it, and in a checkout that has
        // no project file and so is part of the project around it.
        b.file("repo/package.json", "{}");
        b.file("repo/.git/HEAD", "");
        b.file("repo/web/package.json", "{}");
        b.file("repo/sub/package.json", "{}");
        b.file("repo/sub/.git", "gitdir: elsewhere\n");
        b.file("repo/plain/.git", "gitdir: elsewhere\n");
        for (file, asked) in [
            ("repo/a.ts", None),
            ("repo/web/a.ts", None),
            ("repo/plain/a.ts", None),
            ("repo/sub/a.ts", Some("repo/sub")),
        ] {
            b.open(file);
            assert_eq!(b.asked(), asked.map(|project| b.path(project)), "{file}");
        }
        let up = [
            (RUST, b.path("repo")),
            (TS, b.path("repo")),
            (TS, b.path("repo/web")),
        ];
        assert_eq!(b.started(), up);

        // A definition in another project.
        b.app.update_in(&mut b.vcx, |app, window, cx| {
            app.lsp_open_location(
                dep.clone(),
                Position::new(0, 3),
                Encoding::Utf16,
                window,
                cx,
            )
        });
        b.wait_for(&dep);
        assert_eq!(b.asked(), Some(b.path("dep")));
        assert_eq!(b.started(), up);

        // The setting. Off, there is nothing to ask either.
        b.set_enabled(false);
        assert_eq!(b.asked(), None);
        wait(&mut b.vcx, |cx| {
            cx.executor().advance_clock(Duration::from_secs(1));
            let left = cx.update(|cx| cx.global::<LspStore>().servers.len());
            (left == 0).then_some(())
        });
        b.open("repo/sub/b.ts");
        assert_eq!(b.asked(), None);
        b.set_enabled(true);
        assert_eq!(b.asked(), Some(b.path("repo/sub")));
        assert_eq!(b.started(), up);

        // A crash, with the answer withdrawn by another tty7 in between.
        let crash = |b: &mut Bench| {
            let key = ServerKey {
                name: RUST,
                root: b.path("repo"),
            };
            let up = |cx: &mut TestAppContext| {
                cx.update(|cx| {
                    let server = &cx.global::<LspStore>().servers[&key];
                    (server.phase == Phase::Running)
                        .then(|| (server.generation, server.client.clone()))
                })
            };
            let (generation, client) = wait(&mut b.vcx, up);
            client.unwrap().kill();
            wait(&mut b.vcx, |cx| {
                cx.executor().advance_clock(Duration::from_millis(500));
                cx.update(|cx| {
                    let server = &cx.global::<LspStore>().servers[&key];
                    (server.generation != generation || server.phase == Phase::Dead)
                        .then_some(server.phase)
                })
            })
        };
        assert_ne!(crash(&mut b), Phase::Dead, "started again");
        lsp_projects::forget_all().unwrap();
        assert_eq!(crash(&mut b), Phase::Dead);
    }

    #[gpui::test]
    fn forgetting_the_answers_stops_the_servers_and_asks_again(cx: &mut TestAppContext) {
        let mut b = Bench::new(cx);
        b.file("repo/Cargo.toml", "[package]\n");
        b.file("other/Cargo.toml", "[package]\n");
        b.open("other/src/main.rs");
        b.click("lsp-deny");
        b.open("repo/src/main.rs");
        b.click("lsp-allow");
        b.assert_runs(&[(RUST, "repo")]);
        let client = b.vcx.update(|_, cx| {
            let servers = &cx.global::<LspStore>().servers;
            servers.values().next().unwrap().client.clone().unwrap()
        });

        b.app.update_in(&mut b.vcx, |app, window, cx| {
            app.forget_lsp_projects(window, cx)
        });
        assert_eq!(b.asked(), Some(b.path("repo")));
        wait(&mut b.vcx, |cx| {
            cx.executor().advance_clock(Duration::from_secs(1));
            client.has_exited().then_some(())
        });
        assert_eq!(b.started(), []);
        b.open("other/src/main.rs");
        assert_eq!(b.asked(), Some(b.path("other")));
        b.assert_runs(&[(RUST, "repo")]);
    }

    #[gpui::test]
    fn an_answer_that_cannot_be_kept_starts_nothing(cx: &mut TestAppContext) {
        let mut b = Bench::new(cx);
        let file = config_path("lsp-projects.json").unwrap();
        // Neither readable nor replaceable.
        std::fs::create_dir_all(file.join("in the way")).unwrap();
        b.file("repo/Cargo.toml", "[package]\n");
        b.open("repo/src/main.rs");
        b.click("lsp-allow");
        assert_eq!(b.started(), []);
        assert_eq!(b.asked(), Some(b.path("repo")), "still open");
        b.vcx.update(|window, cx| {
            assert_eq!(window.notifications(cx).len(), 1);
            // It lies over the buttons.
            window.clear_notifications(cx);
        });

        std::fs::remove_dir_all(&file).unwrap();
        std::fs::write(&file, "{ \"local\": { ").unwrap();
        b.start_over();
        assert_eq!(b.started(), []);
        assert_eq!(b.asked(), Some(b.path("repo")));
        b.click("lsp-allow");
        assert_eq!(b.started(), [(RUST, b.path("repo"))]);
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn the_question_names_the_whole_directory_and_what_is_unseen_in_it() {
        let long = format!("/w/{}/{}", "a".repeat(200), "b".repeat(200));
        assert_eq!(editor::shown_project(Path::new(&long)), long);
        assert_eq!(
            editor::shown_project(Path::new("/w/a\u{202e}b\nc")),
            "/w/a<U+202E>b<U+000A>c"
        );
    }

    /// A button let go of over another project than it was pressed for says
    /// nothing about either.
    #[gpui::test]
    fn an_answer_is_for_the_project_the_button_was_pressed_for(cx: &mut TestAppContext) {
        let mut b = Bench::new(cx);
        b.file("one/Cargo.toml", "[package]\n");
        b.file("two/Cargo.toml", "[package]\n");
        b.open("one/src/main.rs");
        b.open("two/src/main.rs");
        for button in ["lsp-allow", "lsp-deny"] {
            b.open("one/src/main.rs");
            assert_eq!(b.asked(), Some(b.path("one")));
            let at = b.vcx.debug_bounds(button).unwrap();
            let (left, none) = (gpui::MouseButton::Left, Modifiers::default());
            b.vcx.simulate_mouse_down(at.center(), left, none);
            b.open("two/src/main.rs");
            assert_eq!(b.asked(), Some(b.path("two")));
            assert_eq!(b.vcx.debug_bounds(button), Some(at), "under the pointer");
            b.vcx.simulate_mouse_up(at.center(), left, none);
            assert_eq!(b.asked(), Some(b.path("two")));
            b.open("one/src/main.rs");
            assert_eq!(b.asked(), Some(b.path("one")));
            assert_eq!(b.started(), []);
        }
    }

    /// A file that waits for an answer, or was refused, is as open as one that
    /// has its server: what another project's server changes in it is changed
    /// in its buffer, and not on disk behind it.
    #[gpui::test]
    async fn an_open_file_is_edited_in_its_buffer_whatever_the_answer(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let mut b = Bench::new(cx);
        b.file("repo/Cargo.toml", "[package]\n");
        b.open("repo/src/main.rs");
        b.click("lsp-allow");
        let client = b.vcx.update(|_, cx| {
            let servers = &cx.global::<LspStore>().servers;
            servers.values().next().unwrap().client.clone().unwrap()
        });
        let baseline = |b: &mut Bench| {
            closed_files::age();
            b.vcx.update(|_, cx| LspStore::snapshot(&client, cx))
        };
        let on_disk = |path: &Path| std::fs::read_to_string(path).unwrap();
        let old = "fn foo() {}\n";

        for (project, answer) in [
            ("unanswered", None),
            ("refused", Some("lsp-deny")),
            ("allowed", Some("lsp-allow")),
        ] {
            b.file(&format!("{project}/Cargo.toml"), "[package]\n");
            let name = format!("{project}/src/lib.rs");
            let path = b.file(&name, old);
            b.open(&name);
            if let Some(answer) = answer {
                b.click(answer);
            }
            let input = b.app.update_in(&mut b.vcx, |app, window, cx| {
                let input = app.editor_active_local_file().unwrap().input;
                input.update(cx, |state, cx| {
                    state.set_cursor_position(Position::new(0, 11), window, cx);
                    state.insert(" // mine", window, cx);
                });
                input
            });
            let asked = baseline(&mut b);
            let outcome = closed_files::rename(&[&path], asked, &mut b.vcx).await;
            assert!(
                matches!(outcome, Outcome::Applied),
                "{project}: {outcome:?}"
            );
            assert_eq!(on_disk(&path), old, "{project}");
            let text = input.read_with(&b.vcx, |state, _| state.text().to_string());
            assert_eq!(text, "fn bar() {} // mine\n", "{project}");
        }

        // Opened only after the server was asked.
        let path = b.file("unanswered/src/other.rs", old);
        let asked = baseline(&mut b);
        b.open("unanswered/src/other.rs");
        let outcome = closed_files::rename(&[&path], asked, &mut b.vcx).await;
        assert!(
            matches!(&outcome, Outcome::Refused(Refusal::Changed(f)) if *f == path),
            "{outcome:?}"
        );
        assert_eq!(on_disk(&path), old);
    }

    /// The question also goes from a window that nobody touched.
    #[gpui::test]
    fn an_answer_given_in_another_window_shows_in_this_one(cx: &mut TestAppContext) {
        let mut b = Bench::new(cx);
        b.file("repo/Cargo.toml", "[package]\n");
        b.open("repo/src/main.rs");
        let project = b.path("repo");
        assert_eq!(b.asked().as_ref(), Some(&project));
        b.vcx
            .cx
            .update(|cx| LspStore::answer(&project, Answer::Deny, cx))
            .unwrap();
        // Looked at before anything else runs, which could have the window
        // drawn again for a reason of its own.
        assert!(b.vcx.debug_bounds("lsp-allow").is_none());
        assert!(b.vcx.debug_bounds("lsp-not-allowed").is_some());
    }

    /// Two windows can wait for the same file's server, and one closing it is
    /// nothing to the other.
    #[gpui::test]
    fn a_question_is_its_windows_own(cx: &mut TestAppContext) {
        let mut b = Bench::new(cx);
        b.file("repo/Cargo.toml", "[package]\n");
        let path = b.open("repo/src/main.rs");
        let here = b.app.entity_id();
        let there = EntityId::from(1u64);
        let app = b.app.clone();
        let mut inputs = Vec::new();
        let input = b.app.read_with(&b.vcx, |app, _| {
            app.editor_active_local_file().unwrap().input
        });
        b.vcx.update(|_, cx| {
            let buffer = LspBuffer {
                input,
                path: path.clone(),
                language: "rust",
                app: app.downgrade(),
            };
            LspStore::sync_window(there, vec![buffer], cx);
            assert!(LspStore::held(there, &path, cx).is_some());
            LspStore::sync_window(here, Vec::new(), cx);
            assert!(LspStore::held(here, &path, cx).is_none());
            assert!(LspStore::held(there, &path, cx).is_some());
        });

        // An edit to it goes to the same window's buffer each time.
        b.vcx.update(|window, cx| {
            for n in 1u64..=8 {
                let text = n.to_string();
                let buffer = LspBuffer {
                    input: cx.new(|cx| InputState::new(window, cx).default_value(text)),
                    path: path.clone(),
                    language: "rust",
                    app: app.downgrade(),
                };
                inputs.push(buffer.input.clone());
                LspStore::sync_window(n.into(), vec![buffer], cx);
            }
            let texts = LspStore::texts_of(std::slice::from_ref(&path), cx);
            assert_eq!(texts[&path].to_string(), "1");
        });
    }
}

/// Which files count as open, with nothing but the editor to say so: the real
/// one and real files, no server to be found for any of them, and the test on
/// the far end of the one that changes them. The attribute repeats `test` for
/// the host boundary check, as above.
#[cfg(test)]
mod open_files {
    use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext};
    use tty7_core::host::HostId;

    use super::closed_files::{self, wait};
    use super::*;
    use crate::ui::app::Tty7App;
    use crate::ui::mute_host::MuteHost;

    const OLD: &str = "fn foo() {}\n";
    const NEW: &str = "fn bar() {}\n";

    struct Window {
        app: Entity<Tty7App>,
        vcx: VisualTestContext,
        _streams: Vec<crate::daemon::transport::Stream>,
    }

    impl Window {
        fn new(cx: &mut TestAppContext) -> Self {
            let (app, vcx, _streams) = crate::ui::app::test_window::harness_with_tabs(cx, 2);
            Self { app, vcx, _streams }
        }

        /// Opens the file at `path`, and gives the buffer.
        fn open(&mut self, path: &Path) -> Entity<InputState> {
            self.open_by(path, path)
        }

        /// The same by another path that leads there.
        fn open_by(&mut self, given: &Path, path: &Path) -> Entity<InputState> {
            self.app.update_in(&mut self.vcx, |app, window, cx| {
                app.open_file_in_editor(given, window, cx)
            });
            let app = self.app.clone();
            wait(&mut self.vcx, |cx| {
                let front = app.read_with(cx, |app, _| app.editor_active_local_file());
                front.filter(|f| f.path == path).map(|f| f.input)
            })
        }

        fn unsaved(&mut self) -> usize {
            self.app
                .read_with(&self.vcx, |app, _| app.editor_unsaved().len())
        }

        fn type_at(&mut self, input: &Entity<InputState>, at: Position, text: &str) {
            self.vcx.update(|window, cx| {
                input.update(cx, |state, cx| {
                    state.set_cursor_position(at, window, cx);
                    state.insert(text.to_string(), window, cx);
                })
            });
        }

        fn undo(&mut self, input: &Entity<InputState>) {
            self.vcx.update(|window, cx| {
                input.update(cx, |state, cx| state.focus(window, cx));
            });
            self.vcx.run_until_parked();
            self.vcx.update(|window, cx| {
                window.dispatch_action(Box::new(gpui_component::input::Undo), cx);
            });
            self.vcx.run_until_parked();
        }
    }

    struct Server {
        dir: tempfile::TempDir,
        _doc: Entity<InputState>,
        _far_end: harness::FakeServer,
    }

    impl Server {
        /// A server with a document of its own, which is none of these files.
        fn new(w: &mut Window) -> Self {
            let (doc, window) = w.vcx.update(|window, cx| {
                LspStore::update(cx, |store, _| store.search_path = Some("".into()));
                let doc = cx.new(|cx| InputState::new(window, cx));
                (doc, window.window_handle())
            });
            let path = test_path("/tmp/tty7-lsp-test/src/lib.rs");
            let far_end = harness::serve(&doc, window, &path, &mut w.vcx);
            Self {
                dir: tempfile::tempdir().unwrap(),
                _doc: doc,
                _far_end: far_end,
            }
        }

        fn file(&self, name: &str) -> PathBuf {
            let dir = self.dir.path().canonicalize().unwrap();
            let path = local_spelling_buf(dir).join(name);
            std::fs::write(&path, OLD).unwrap();
            path
        }

        /// Has it rename `foo` in each of `paths`, by what is on disk.
        async fn rename(&self, paths: &[&Path], w: &mut Window) -> Outcome {
            closed_files::age();
            let baseline = harness::snapshot(&mut w.vcx);
            closed_files::rename(paths, baseline, &mut w.vcx).await
        }
    }

    fn on_disk(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    fn text(input: &Entity<InputState>, w: &Window) -> String {
        input.read_with(&w.vcx, |state, _| state.text().to_string())
    }

    fn has_server(path: &Path, w: &mut Window) -> bool {
        w.vcx
            .update(|_, cx| cx.global::<LspStore>().docs.contains_key(path))
    }

    /// Has the file be a document of the server called `name` from now on.
    fn hand_to(name: &'static str, path: &Path, w: &mut Window) {
        w.vcx.update(|_, cx| {
            let doc = cx.global_mut::<LspStore>().docs.get_mut(path).unwrap();
            doc.server.name = name;
        })
    }

    /// `Cargo.toml` is in a language no server is for, and the one for the
    /// other is not installed.
    #[gpui::test]
    async fn an_open_file_without_a_server_is_edited_in_its_buffer(cx: &mut TestAppContext) {
        let mut w = Window::new(cx);
        let server = Server::new(&mut w);
        let closed = server.file("closed.rs");
        for name in ["Cargo.toml", "lib.rs"] {
            std::fs::write(&closed, OLD).unwrap();
            let path = server.file(name);
            let input = w.open(&path);
            assert!(!has_server(&path, &mut w), "{name}");

            let outcome = server.rename(&[&path, &closed], &mut w).await;
            assert!(matches!(outcome, Outcome::Applied), "{name}: {outcome:?}");
            assert_eq!(on_disk(&closed), NEW, "{name}: that one is not open");
            assert_eq!(on_disk(&path), OLD, "{name}");
            assert_eq!(text(&input, &w), NEW, "{name}");
            assert_eq!(w.unsaved(), 1, "{name}");

            w.undo(&input);
            assert_eq!(text(&input, &w), OLD, "{name}");
            assert_eq!(w.unsaved(), 0, "{name}");
        }
    }

    /// One that was found and allowed, and is gone before it has said a word.
    #[cfg(unix)]
    #[gpui::test]
    async fn an_open_file_whose_server_will_not_run_is_edited_in_its_buffer(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        let mut w = Window::new(cx);
        let server = Server::new(&mut w);
        let program = server.file("rust-analyzer");
        std::fs::write(&program, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let project = program.parent().unwrap().to_path_buf();
        let path = server.file("lib.rs");
        w.vcx.update(|_, cx| {
            let bin = project.clone().into_os_string();
            LspStore::update(cx, |store, _| store.search_path = Some(bin));
            LspStore::answer(&project, Answer::Allow, cx).unwrap();
        });
        let input = w.open(&path);
        wait(&mut w.vcx, |cx| {
            cx.update(|cx| {
                let store = cx.global::<LspStore>();
                let gave_up = store.missing.contains_key("rust-analyzer");
                (gave_up && !store.docs.contains_key(&path)).then_some(())
            })
        });

        let outcome = server.rename(&[&path], &mut w).await;
        assert!(matches!(outcome, Outcome::Applied), "{outcome:?}");
        assert_eq!(on_disk(&path), OLD);
        assert_eq!(text(&input, &w), NEW);
    }

    /// The second window to open it finds that the server knows it already, by
    /// the buffer of the first, which then closes it.
    #[gpui::test]
    async fn a_file_still_open_in_another_window_is_edited_there(cx: &mut TestAppContext) {
        let mut here = Window::new(cx);
        let server = Server::new(&mut here);
        let path = server.file("lib.rs");
        let first = here.open(&path);
        let window = here.vcx.update(|window, _| window.window_handle());
        let app_id = here.app.entity_id();
        let _far_end = harness::serve(&first, window, &path, &mut here.vcx);
        here.vcx.update(|_, cx| {
            let doc = cx.global_mut::<LspStore>().docs.get_mut(&path).unwrap();
            doc.app_id = app_id;
        });
        let mut there = Window::new(cx);
        let second = there.open(&path);
        assert!(has_server(&path, &mut here));
        here.app.update_in(&mut here.vcx, |app, window, cx| {
            app.editor_close_file(0, window, cx)
        });
        assert!(!has_server(&path, &mut here));

        let outcome = server.rename(&[&path], &mut here).await;
        assert!(matches!(outcome, Outcome::Applied), "{outcome:?}");
        assert_eq!(on_disk(&path), OLD);
        assert_eq!(text(&second, &there), NEW);
        assert_eq!((here.unsaved(), there.unsaved()), (0, 1));
    }

    /// An action that is worked out only once it is picked: the server can have
    /// been told what the buffer holds since the menu was filled, or that the
    /// file was closed.
    #[gpui::test]
    async fn an_edit_is_not_made_if_the_server_was_told_of_the_file_since(cx: &mut TestAppContext) {
        let mut w = Window::new(cx);
        let server = Server::new(&mut w);
        let path = server.file("lib.rs");
        let input = w.open(&path);
        w.type_at(&input, Position::new(0, 6), "d");
        let window = w.vcx.update(|window, _| window.window_handle());
        let _far_end = harness::serve(&input, window, &path, &mut w.vcx);
        closed_files::age();
        let (it, other) = (harness::key().name, "gopls");
        for (then, now) in [(other, it), (it, other)] {
            hand_to(then, &path, &mut w);
            let baseline = harness::snapshot(&mut w.vcx);
            hand_to(now, &path, &mut w);
            let outcome = closed_files::rename(&[&path], baseline, &mut w.vcx).await;
            assert!(
                matches!(&outcome, Outcome::Refused(Refusal::Changed(f)) if *f == path),
                "{then} to {now}: {outcome:?}"
            );
            assert_eq!(text(&input, &w), "fn food() {}\n");
        }
        assert_eq!(on_disk(&path), OLD);
    }

    /// Turning the servers off does not call back what one was asked for.
    #[gpui::test]
    async fn a_file_is_open_with_the_setting_off_too(cx: &mut TestAppContext) {
        let mut w = Window::new(cx);
        let server = Server::new(&mut w);
        let [before, since] = ["before.toml", "since.toml"].map(|name| server.file(name));
        let input = w.open(&before);
        closed_files::age();
        let [for_one, for_other] = [(); 2].map(|_| harness::snapshot(&mut w.vcx));
        w.vcx.update(|_, cx| {
            cx.update_global::<crate::core::config::Config, _>(|c, _| c.editor_lsp = false)
        });
        w.open(&since);

        let outcome = closed_files::rename(&[&since], for_one, &mut w.vcx).await;
        assert!(
            matches!(&outcome, Outcome::Refused(Refusal::Changed(f)) if *f == since),
            "{outcome:?}"
        );
        assert_eq!(on_disk(&since), OLD);
        let outcome = closed_files::rename(&[&before], for_other, &mut w.vcx).await;
        assert!(matches!(outcome, Outcome::Applied), "{outcome:?}");
        assert_eq!(
            (on_disk(&before), text(&input, &w)),
            (OLD.into(), NEW.into())
        );
    }

    /// The server goes by what is on disk, and says where in that. It does not
    /// matter that another one has been told what the buffer holds.
    #[gpui::test]
    async fn an_edit_finds_its_place_among_unsaved_changes_or_is_not_made(cx: &mut TestAppContext) {
        let mut w = Window::new(cx);
        let server = Server::new(&mut w);
        for name in ["Cargo.toml", "main.go"] {
            let path = server.file(name);
            let input = w.open(&path);
            let _far_end = (name == "main.go").then(|| {
                let window = w.vcx.update(|window, _| window.window_handle());
                let far_end = harness::serve(&input, window, &path, &mut w.vcx);
                hand_to("gopls", &path, &mut w);
                far_end
            });

            w.type_at(&input, Position::new(0, 0), "// mine\n");
            let outcome = server.rename(&[&path], &mut w).await;
            assert!(matches!(outcome, Outcome::Applied), "{name}: {outcome:?}");
            assert_eq!(text(&input, &w), "// mine\nfn bar() {}\n", "{name}");
            assert_eq!(on_disk(&path), OLD, "{name}");

            // With changes on both sides of it, there is no telling.
            w.type_at(&input, Position::new(1, 11), " // too");
            let typed = text(&input, &w);
            let closed = server.file("closed.rs");
            let outcome = server.rename(&[&closed, &path], &mut w).await;
            assert!(
                matches!(&outcome, Outcome::Refused(Refusal::Unsaved(f)) if *f == path),
                "{name}: {outcome:?}"
            );
            crate::ui::i18n::set_locale("en");
            let why = outcome.failure(path.parent().unwrap()).unwrap();
            assert!(why.starts_with(&format!("{name} is open")), "{why}");
            assert_eq!(text(&input, &w), typed, "{name}");
            assert_eq!(on_disk(&path), OLD, "{name}");
            assert_eq!(on_disk(&closed), OLD, "{name}");
        }
    }

    /// Both the editor and the server come to it through a symlink. The buffer
    /// has the real path.
    #[cfg(unix)]
    #[gpui::test]
    async fn an_open_file_is_the_same_by_another_path(cx: &mut TestAppContext) {
        let mut w = Window::new(cx);
        let server = Server::new(&mut w);
        let path = server.file("Cargo.toml");
        let link = path.with_file_name("link.toml");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let input = w.open_by(&link, &path);

        let outcome = server.rename(&[&link], &mut w).await;
        assert!(matches!(outcome, Outcome::Applied), "{outcome:?}");
        assert_eq!(on_disk(&path), OLD);
        assert_eq!(text(&input, &w), NEW);
        assert_eq!(w.unsaved(), 1);
    }

    /// Whichever way it is closed: by itself, with its tab, with its window.
    #[gpui::test]
    async fn a_file_that_was_closed_is_written_to_disk(cx: &mut TestAppContext) {
        let mut w = Window::new(cx);
        let server = Server::new(&mut w);
        let open = |w: &mut Window| {
            w.vcx.update(|_, cx| {
                let store = cx.global::<LspStore>();
                let mut open: Vec<_> = store.open.keys().map(|(_, path)| path.clone()).collect();
                open.sort();
                open
            })
        };
        let files = ["a.toml", "b.toml", "c.toml"].map(|name| server.file(name));
        let [a, b, c] = &files;
        for path in &files {
            w.open(path);
        }
        assert_eq!(open(&mut w), files);

        w.app.update_in(&mut w.vcx, |app, window, cx| {
            app.editor_close_file(0, window, cx)
        });
        assert_eq!(open(&mut w), [b.clone(), c.clone()]);
        let outcome = server.rename(&[a], &mut w).await;
        assert!(matches!(outcome, Outcome::Applied), "{outcome:?}");
        assert_eq!(on_disk(a), NEW);

        w.app
            .update_in(&mut w.vcx, |app, window, cx| app.close_tab(0, window, cx));
        wait(&mut w.vcx, |cx| {
            let none = cx.update(|cx| cx.global::<LspStore>().open.is_empty());
            none.then_some(())
        });

        let mut other = Window::new(cx);
        other.open(c);
        assert_eq!(open(&mut w), std::slice::from_ref(c));
        other.vcx.update(|window, _| window.remove_window());
        drop(other);
        wait(&mut w.vcx, |cx| {
            let none = cx.update(|cx| cx.global::<LspStore>().open.is_empty());
            none.then_some(())
        });
        let outcome = server.rename(&[b, c], &mut w).await;
        assert!(matches!(outcome, Outcome::Applied), "{outcome:?}");
        assert_eq!((on_disk(b), on_disk(c)), (NEW.into(), NEW.into()));
    }

    /// The same path on another machine is another file.
    #[gpui::test]
    async fn a_file_open_from_another_machine_is_not_the_one_here(cx: &mut TestAppContext) {
        let mut w = Window::new(cx);
        let server = Server::new(&mut w);
        let path = server.file("lib.rs");
        let elsewhere = MuteHost::new(HostId::from_connection_key("elsewhere"));
        w.app.update_in(&mut w.vcx, |app, window, cx| {
            app.editor_open_on_host(elsewhere, &path, window, cx)
        });
        let app = w.app.clone();
        wait(&mut w.vcx, |cx| {
            app.read_with(cx, |app, _| app.editor_active_location().map(|_| ()))
        });

        let outcome = server.rename(&[&path], &mut w).await;
        assert!(matches!(outcome, Outcome::Applied), "{outcome:?}");
        assert_eq!(on_disk(&path), NEW);
        assert_eq!(w.unsaved(), 0);
    }
}
