//! A profile that has host keys checked gets a connection they were checked for,
//! whatever else is up to the same place.

use super::super::host_key_trust_tests::Home;
use super::super::workspace;
use super::closed_pane::in_line;
use super::*;
use crate::core::session::WorkspaceId;
use crate::daemon::protocol::{
    DaemonMsg, ForwardStatus, ManagedForward, SshForwardKind, SshForwardRule, WorkspaceOp,
    WorkspaceRequest,
};

/// Says yes to every host key without putting it on file, and keeps the ports
/// it was asked about.
fn trusting() -> (Arc<PromptBroker>, Arc<Mutex<Vec<u16>>>) {
    let asked = Arc::<Mutex<Vec<u16>>>::default();
    let back = Arc::<OnceLock<Weak<PromptBroker>>>::default();
    let broker = PromptBroker::new(Box::new({
        let (asked, back) = (Arc::clone(&asked), Arc::clone(&back));
        move |msg| {
            if let DaemonMsg::AuthPrompt { request_id, prompt } = msg {
                let AuthPromptKind::HostKeyUnknown { port, .. } = prompt else {
                    panic!("only new hosts here: {prompt:?}");
                };
                asked.lock().unwrap().push(port);
                back.get().and_then(Weak::upgrade).unwrap().deliver(
                    request_id,
                    AuthResponse::HostKeyDecision {
                        accept: true,
                        remember: false,
                    },
                );
            }
            true
        }
    }));
    let _ = back.set(Arc::downgrade(&broker));
    (broker, asked)
}

fn checking(host: &Host, check: bool) -> NativeSshSpec {
    let mut spec = host.spec();
    spec.verify_host_keys = check;
    spec
}

/// `target` through `bastion`, and whether the key of each is checked.
fn through(target: (&Host, bool), bastion: (&Host, bool)) -> NativeSshSpec {
    let mut spec = checking(target.0, target.1);
    spec.jump = Some(Box::new(checking(bastion.0, bastion.1)));
    spec
}

#[test]
fn a_profile_that_checks_dials_past_an_unchecked_connection_and_shares_its_own() {
    let _home = Home::new();
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let host = Host::start(Plan::default()).await;
        let (broker, asked) = trusting();
        let open = async |check| {
            dial_asking(mgr, &checking(&host, check), &broker)
                .await
                .expect("connect")
        };

        let unchecked = open(false).await;
        assert!(asked.lock().unwrap().is_empty());
        let checked = open(true).await;
        assert!(!Arc::ptr_eq(&unchecked, &checked));
        assert_eq!(*asked.lock().unwrap(), [host.port], "asked about its key");

        assert!(Arc::ptr_eq(&checked, &open(true).await));
        open(false).await;
        assert_eq!(host.seen.taken(), 2, "nobody else has to dial");
        assert_eq!(asked.lock().unwrap().len(), 1);

        let key = ConnectionKey::from_spec(&host.spec());
        let slot = mgr.conns.lock().unwrap()[&key].clone();
        let why_not = |check| slot.pool().unusable(&HostKeyChecks(vec![check]));
        assert_eq!(why_not(true), (1, 1), "were the checked one full");
        assert_eq!(why_not(false), (2, 0), "were both full");

        drop(unchecked);
        until("the unchecked one is closed", || host.seen.closed() == 1).await;
        assert!(Arc::ptr_eq(&checked, &open(false).await));
    });
}

#[test]
fn each_host_on_the_way_counts() {
    let _home = Home::new();
    for (target_first, bastion_first) in [(true, false), (false, true), (false, false)] {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let target = Host::start(Plan::default()).await;
            let bastion = Host::start(Plan::default()).await;
            let (broker, asked) = trusting();
            let first = through((&target, target_first), (&bastion, bastion_first));
            let _first = dial_asking(mgr, &first, &broker).await.expect("connect");
            asked.lock().unwrap().clear();

            let both = through((&target, true), (&bastion, true));
            let conn = dial_asking(mgr, &both, &broker).await.expect("connect");
            assert_eq!(
                *asked.lock().unwrap(),
                [bastion.port, target.port],
                "after {target_first} and {bastion_first}"
            );

            let again = dial_asking(mgr, &both, &broker).await.expect("connect");
            assert!(Arc::ptr_eq(&conn, &again));
            assert_eq!((bastion.seen.taken(), target.seen.taken()), (2, 2));
        });
    }
}

/// What was done counts, not what the profile that did it had asked for: here
/// one that leaves the jump host unchecked, over a connection to it that was.
#[test]
fn a_way_that_was_checked_for_somebody_else_is_a_checked_one() {
    let _home = Home::new();
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let target = Host::start(Plan::default()).await;
        let bastion = Host::start(Plan::default()).await;
        let (broker, asked) = trusting();
        let hop = checking(&bastion, true);
        let _hop = dial_asking(mgr, &hop, &broker).await.expect("connect");
        let lax = through((&target, true), (&bastion, false));
        let conn = dial_asking(mgr, &lax, &broker).await.expect("connect");

        let strict = through((&target, true), (&bastion, true));
        let same = dial_asking(mgr, &strict, &broker).await.expect("connect");
        assert!(Arc::ptr_eq(&conn, &same));
        assert_eq!(*asked.lock().unwrap(), [bastion.port, target.port]);
    });
}

/// A forward or a file of a workspace goes over a connection that is up, and is
/// refused when there is none.
#[test]
fn a_workspace_that_checks_is_not_on_an_unchecked_connection() {
    let _home = Home::new();
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let host = Host::start(Plan::default()).await;
        let (broker, _) = trusting();
        let (lax, strict) = (checking(&host, false), checking(&host, true));
        let _unchecked = dial(mgr, &lax).await.expect("connect");
        assert!(mgr.existing_connection(&lax).is_some());
        assert!(mgr.existing_connection(&strict).is_none());

        let checked = dial_asking(mgr, &strict, &broker).await.expect("connect");
        let found = mgr.existing_connection(&strict).expect("it is up");
        assert!(Arc::ptr_eq(&found, &checked));
    });
}

/// Leaves what it is asked to the test, which gets the number of each question.
fn undecided() -> (Arc<PromptBroker>, tokio::sync::mpsc::UnboundedReceiver<u64>) {
    let (ask, asked) = tokio::sync::mpsc::unbounded_channel();
    let broker = PromptBroker::new(Box::new(move |msg| {
        if let DaemonMsg::AuthPrompt { request_id, .. } = msg {
            let _ = ask.send(request_id);
        }
        true
    }));
    (broker, asked)
}

/// The number of the next question. A dial has to come to one.
async fn question(asked: &mut tokio::sync::mpsc::UnboundedReceiver<u64>) -> u64 {
    let next = tokio::time::timeout(TOO_LONG, asked.recv()).await;
    next.expect("it is asked about").expect("the broker is up")
}

fn decide(accept: bool) -> AuthResponse {
    AuthResponse::HostKeyDecision {
        accept,
        remember: false,
    }
}

type Dialling = tokio::task::JoinHandle<Result<Arc<SshConnection>, String>>;

fn start_dial(
    mgr: &'static SshManager,
    spec: &NativeSshSpec,
    broker: &Arc<PromptBroker>,
) -> Dialling {
    let (spec, broker) = (spec.clone(), Arc::clone(broker));
    mgr.runtime
        .spawn(async move { dial_asking(mgr, &spec, &broker).await })
}

fn ask_for(workspace: WorkspaceId, spec: &NativeSshSpec, op: WorkspaceOp) -> DaemonMsg {
    workspace::handle(&WorkspaceRequest {
        workspace,
        spec: Box::new(spec.clone()),
        view_pane: 1,
        op,
    })
}

fn forwards(answer: DaemonMsg) -> Vec<ManagedForward> {
    match answer {
        DaemonMsg::ForwardList(list) => list,
        other => panic!("{other:?}"),
    }
}

/// Has `workspace` forward a port of the system's choosing back to `host`.
/// Returns its number and the port.
fn forward_a_port(workspace: WorkspaceId, spec: &NativeSshSpec, host: &Host) -> (u64, u16) {
    let rule = SshForwardRule {
        kind: SshForwardKind::Local,
        bind_host: "127.0.0.1".into(),
        bind_port: 0,
        target_host: "127.0.0.1".into(),
        target_port: host.port,
        description: None,
        enabled: true,
    };
    let list = forwards(ask_for(workspace, spec, WorkspaceOp::AddForward { rule }));
    let forward = list.last().expect("the one that was added");
    assert_eq!(forward.status, ForwardStatus::Listening);
    assert!(listens(forward.bind_port));
    (forward.id, forward.bind_port)
}

fn listens(port: u16) -> bool {
    std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
}

/// A question can be up for as long as a person likes. Whoever has a connection
/// goes on with it meanwhile: its files, its forwards, the end of those, and
/// another pane on it.
#[test]
fn a_dial_that_waits_for_an_answer_is_in_nobodys_way() {
    let _home = Home::new();
    let mgr = SshManager::global();
    let files = RemoteFiles::new();
    files.file("/srv/notes", 0o644, (1000, 1000), "text");
    let host = mgr.runtime.block_on(Host::start(Plan {
        files: Some(files),
        ..Plan::default()
    }));
    let (lax, strict) = (checking(&host, false), checking(&host, true));
    let link = mgr.runtime.block_on(dial(mgr, &lax)).expect("connect");
    let (stopped, other) = (WorkspaceId::new(), WorkspaceId::new());
    let (_, port) = forward_a_port(stopped, &lax, &host);

    let (broker, mut asked) = undecided();
    let dialling = start_dial(mgr, &strict, &broker);
    let about_the_key = mgr.runtime.block_on(question(&mut asked));

    let (_, others) = forward_a_port(other, &lax, &host);
    let path = "/srv".to_string();
    match ask_for(other, &lax, WorkspaceOp::SftpList { path }) {
        DaemonMsg::SftpEntries(entries) => assert_eq!(entries[0].name, "notes"),
        other => panic!("{other:?}"),
    }
    let another = mgr.runtime.block_on(dial(mgr, &lax)).expect("connect");
    assert!(Arc::ptr_eq(&another, &link));
    assert!(forwards(ask_for(stopped, &lax, WorkspaceOp::TeardownForwards)).is_empty());
    assert!(!listens(port), "it goes on without its workspace");
    assert!(listens(others));

    assert!(!dialling.is_finished(), "nobody has answered yet");
    broker.deliver(about_the_key, decide(true));
    let checked = mgr.runtime.block_on(dialling).unwrap().expect("connect");
    assert!(!Arc::ptr_eq(&checked, &link));
    mgr.teardown_workspace_forwards(other);
}

/// The settings can have changed since, so that no connection will do for the
/// workspace. That is no reason to let its forwards go on.
#[test]
fn forwards_are_taken_away_without_a_connection_that_would_do() {
    let _home = Home::new();
    let mgr = SshManager::global();
    let host = mgr.runtime.block_on(Host::start(Plan::default()));
    let (lax, strict) = (checking(&host, false), checking(&host, true));
    let _link = mgr.runtime.block_on(dial(mgr, &lax)).expect("connect");
    let workspace = WorkspaceId::new();
    let (first, removed) = forward_a_port(workspace, &lax, &host);
    let (_, torn_down) = forward_a_port(workspace, &lax, &host);
    let refused = ask_for(workspace, &strict, WorkspaceOp::ListForwards);
    assert!(matches!(refused, DaemonMsg::Error(_)), "{refused:?}");

    let remove = WorkspaceOp::RemoveForward { forward_id: first };
    assert_eq!(forwards(ask_for(workspace, &strict, remove)).len(), 1);
    assert_eq!((listens(removed), listens(torn_down)), (false, true));
    let left = ask_for(workspace, &strict, WorkspaceOp::TeardownForwards);
    assert!(forwards(left).is_empty());
    assert!(!listens(torn_down));
}

/// Two panes of a profile that checks, beside a connection that will not do for
/// it: one dials, and the other gets what that made.
#[test]
fn two_that_check_at_once_are_asked_once() {
    let _home = Home::new();
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let host = Host::start(Plan::default()).await;
        let _unchecked = dial(mgr, &checking(&host, false)).await.expect("connect");
        let strict = checking(&host, true);
        let (broker, mut asked) = undecided();
        let first = start_dial(mgr, &strict, &broker);
        let about_the_key = question(&mut asked).await;
        let second = start_dial(mgr, &strict, &broker);
        in_line(mgr, &strict, 2).await;

        broker.deliver(about_the_key, decide(true));
        let first = first.await.unwrap().expect("connect");
        let second = second.await.unwrap().expect("connect");
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(host.seen.taken(), 2);
        assert!(asked.try_recv().is_err(), "it was asked again");
    });
}

/// The first is turned down, or its pane is closed while it is asked. The next
/// in line does not get the connection that is there, and asks for itself.
#[test]
fn the_next_in_line_dials_for_itself_when_the_first_did_not_get_through() {
    let _home = Home::new();
    for closed in [false, true] {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let host = Host::start(Plan::default()).await;
            let lax = checking(&host, false);
            let unchecked = dial(mgr, &lax).await.expect("connect");
            let strict = checking(&host, true);
            let (broker, mut asked) = undecided();
            let first = start_dial(mgr, &strict, &broker);
            let about_the_key = question(&mut asked).await;
            let (trusts, asked_next) = trusting();
            let next = start_dial(mgr, &strict, &trusts);
            in_line(mgr, &strict, 2).await;
            assert!(asked_next.lock().unwrap().is_empty());

            if closed {
                first.abort();
                assert!(first.await.is_err_and(|e| e.is_cancelled()));
            } else {
                broker.deliver(about_the_key, decide(false));
                failure(first.await.unwrap());
            }
            let next = next.await.unwrap().expect("connect");
            assert_eq!(asked_next.lock().unwrap()[..], [host.port]);
            assert!(!Arc::ptr_eq(&next, &unchecked));
            let found = mgr.existing_connection(&strict).expect("it is filed");
            assert!(Arc::ptr_eq(&found, &next));
            assert!(every_host_is_free(mgr));
        });
    }
}

/// The target the CLI and the phone make of the link in the list. They have no
/// profile to go by, only its name.
fn listed(mgr: &SshManager, host: &Host) -> NativeSshSpec {
    let [link] = &mgr.routes()[..] else {
        panic!("one machine, one link");
    };
    let target = link.target().expect("a target");
    let crate::daemon::router::RouteTarget::Ssh(mut spec) = target else {
        panic!("over ssh");
    };
    spec.algorithms = host.spec().algorithms;
    *spec
}

/// However the link was made: it is the one that was named. That is so for as
/// long as it is up, also with a checked one beside it: a caller has several
/// channels open that way, and what it learns over one it acts on over another.
#[test]
fn a_link_from_the_list_is_routed_over_as_it_is() {
    let _home = Home::new();
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let host = Host::start(Plan::default()).await;
        let (broker, asked) = trusting();
        let mut spec = checking(&host, false);
        spec.user = "me".into();
        let unchecked = dial(mgr, &spec).await.expect("connect");
        let conn = dial(mgr, &listed(mgr, &host)).await.expect("the link");
        assert!(Arc::ptr_eq(&conn, &unchecked));

        spec.verify_host_keys = true;
        let _checked = dial_asking(mgr, &spec, &broker).await.expect("connect");
        let conn = dial(mgr, &listed(mgr, &host)).await.expect("the link");
        assert!(Arc::ptr_eq(&conn, &unchecked));
        assert_eq!(host.seen.taken(), 2);
        assert_eq!(asked.lock().unwrap().len(), 1);
    });
}

/// The CLI keeps the target for as long as it runs. A link that is gone by the
/// time it is used is made again with the check, also if it had been without.
#[test]
fn a_link_from_the_list_that_is_gone_is_not_dialled_unchecked() {
    let _home = Home::new();
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let host = Host::start(Plan::default()).await;
        let (broker, asked) = trusting();
        let mut spec = checking(&host, false);
        spec.user = "me".into();
        let unchecked = dial(mgr, &spec).await.expect("connect");
        let target = listed(mgr, &host);
        drop(unchecked);

        let conn = dial_asking(mgr, &target, &broker).await.expect("connect");
        assert_eq!(asked.lock().unwrap()[..], [host.port]);
        assert_eq!(*conn.host_keys(), HostKeyChecks(vec![true]));
    });
}

/// It says which program to start on the host, and may not have been the host.
#[test]
fn what_an_unchecked_host_says_of_its_shell_is_not_used_on_a_checked_one() {
    let _home = Home::new();
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let host = Host::start(Plan::default()).await;
        let (broker, _) = trusting();
        let unchecked = dial(mgr, &host.spec()).await.expect("connect");
        let strict = checking(&host, true);
        let checked = dial_asking(mgr, &strict, &broker).await.expect("connect");
        for (conn, questions) in [
            (&unchecked, 1),
            (&checked, 2),
            (&unchecked, 2),
            (&checked, 2),
        ] {
            mgr.remote_bootstrap(conn, None).await;
            assert_eq!(host.seen.count("exec"), questions);
        }
    });
}
