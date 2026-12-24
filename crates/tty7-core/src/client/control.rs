use std::io;
use std::path::Path;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use crate::daemon::control::{
    AgentSessionDecision, AgentSessionDecisionAck, AgentSessionEventKind, AgentSessionId,
    AgentSessionInputAck, AgentSessionInputCapabilityAck, AgentSessionInputStatusReply,
    AgentSessionLogReply, AgentSessionReport, AgentSessionReportAck, ControlEvent, ControlHello,
    ControlHelloOk, ControlRequest, ControlResponse, EventSink, ReplyOk, ReportedBy,
    SessionOutcome, feature,
};
use crate::daemon::router::{RouteAction, RouteChannel, RouteHeader, RouteTarget, negotiate};
use crate::daemon::transport;

pub struct ControlClient {
    link: crate::daemon::control::ControlClient,
    events: Mutex<Receiver<ControlEvent>>,
}

impl ControlClient {
    pub fn connect(hello: &ControlHello) -> io::Result<ControlClient> {
        Self::over_stream(connect_local_control()?, hello)
    }

    pub fn connect_at(endpoint: &Path, hello: &ControlHello) -> io::Result<ControlClient> {
        Self::over_stream(transport::connect_endpoint_at(endpoint)?, hello)
    }

    pub fn routed(target: RouteTarget, hello: &ControlHello) -> io::Result<ControlClient> {
        Self::routed_over(transport::connect()?, target, hello)
    }

    pub fn routed_over(
        mut stream: transport::Stream,
        target: RouteTarget,
        hello: &ControlHello,
    ) -> io::Result<ControlClient> {
        let header = RouteHeader {
            target,
            server_command: None,
            channel: RouteChannel::Control,
            action: RouteAction::Forward,
        };
        negotiate(&mut stream, &header)?;
        Self::over_stream(stream, hello)
    }

    pub fn over_stream(
        stream: transport::Stream,
        hello: &ControlHello,
    ) -> io::Result<ControlClient> {
        let (push, events) = channel();
        let sink: EventSink = Box::new(move |event| {
            let _ = push.send(event);
        });
        #[cfg(unix)]
        let link = crate::daemon::control::ControlClient::over_unix(stream, hello, sink)?;
        #[cfg(windows)]
        let link = crate::daemon::control::ControlClient::over_tcp(stream, hello, sink)?;
        Ok(ControlClient {
            link,
            events: Mutex::new(events),
        })
    }

    pub fn hello(&self) -> &ControlHelloOk {
        self.link.hello()
    }

    pub fn is_connected(&self) -> bool {
        self.link.is_connected()
    }

    pub fn request(&self, req: ControlRequest) -> io::Result<ReplyOk> {
        self.link.call(req)
    }

    pub fn request_full(&self, req: ControlRequest, blob: &[u8]) -> io::Result<ControlResponse> {
        self.link.call_full(req, blob)
    }

    pub fn request_with_deadline(
        &self,
        req: ControlRequest,
        blob: &[u8],
        deadline: Duration,
    ) -> io::Result<ControlResponse> {
        self.link.call_with_deadline(req, blob, deadline)
    }

    pub fn has_feature(&self, name: &str) -> bool {
        self.link.hello().has_feature(name)
    }

    /// Whether the peer advertised virtual agent sessions. Old daemons omit
    /// the feature, and callers then hide the UI or skip reporting without
    /// sending any new request.
    pub fn supports_agent_sessions(&self) -> bool {
        self.has_feature(feature::AGENT_SESSIONS)
    }

    /// Whether the peer advertised the host text input channel. New clients
    /// must check this before sending any of the input requests; old daemons
    /// cannot decode them.
    pub fn supports_agent_session_input(&self) -> bool {
        self.supports_agent_sessions()
            && self.link.declared_feature(feature::AGENT_SESSION_INPUT)
            && self.has_feature(feature::AGENT_SESSION_INPUT)
    }

    fn require_agent_sessions(&self) -> io::Result<()> {
        if self.supports_agent_sessions() {
            Ok(())
        } else {
            Err(crate::host::agent_sessions_unsupported())
        }
    }

    /// Whether the authenticated peer negotiated decision replies. Old
    /// daemons and peers without the additive feature never get the request.
    pub fn supports_agent_session_decisions(&self) -> bool {
        self.link.declared_feature(feature::AGENT_SESSION_DECISIONS)
            && self.has_feature(feature::AGENT_SESSION_DECISIONS)
    }

    fn require_agent_session_decisions(&self) -> io::Result<()> {
        if self.supports_agent_sessions() && self.supports_agent_session_decisions() {
            Ok(())
        } else {
            Err(crate::host::agent_sessions_unsupported())
        }
    }

    fn require_agent_session_input(&self) -> io::Result<()> {
        if self.supports_agent_session_input() {
            Ok(())
        } else {
            Err(crate::host::agent_session_input_unsupported())
        }
    }

    /// Send one lifecycle report (`Start`, `Event`, or `End`) to the daemon's
    /// virtual-session registry.
    pub fn agent_session_report(
        &self,
        report: AgentSessionReport,
    ) -> io::Result<AgentSessionReportAck> {
        self.require_agent_sessions()?;
        match self.request(ControlRequest::AgentSessionReport { report })? {
            ReplyOk::AgentSessionReport(ack) => Ok(ack),
            other => Err(wrong_agent_session_reply(
                "a report acknowledgement",
                &other,
            )),
        }
    }

    /// Convenience for a `Start` report. Rejects non-`Start` reports locally
    /// rather than sending them.
    pub fn agent_session_start(
        &self,
        report: AgentSessionReport,
    ) -> io::Result<AgentSessionReportAck> {
        if !matches!(report, AgentSessionReport::Start { .. }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "agent_session_start expects a Start report",
            ));
        }
        self.agent_session_report(report)
    }

    pub fn agent_session_event(
        &self,
        id: AgentSessionId,
        event: AgentSessionEventKind,
        reported_by: Option<ReportedBy>,
    ) -> io::Result<AgentSessionReportAck> {
        self.agent_session_report(AgentSessionReport::Event {
            id,
            event,
            reported_by,
        })
    }

    pub fn agent_session_end(
        &self,
        id: AgentSessionId,
        outcome: SessionOutcome,
        message: Option<String>,
        reported_by: Option<ReportedBy>,
    ) -> io::Result<AgentSessionReportAck> {
        self.agent_session_report(AgentSessionReport::End {
            id,
            outcome,
            message,
            reported_by,
        })
    }

    /// Read the owning daemon's in-memory ring for `id`. Never falls back to a
    /// cache: a forwarder answers this one hop or reports unsupported.
    pub fn agent_session_log(
        &self,
        id: AgentSessionId,
        limit: Option<u32>,
    ) -> io::Result<AgentSessionLogReply> {
        self.require_agent_sessions()?;
        match self.request(ControlRequest::AgentSessionLog { id, limit })? {
            ReplyOk::AgentSessionLog(reply) => Ok(reply),
            other => Err(wrong_agent_session_reply("a log reply", &other)),
        }
    }

    pub fn agent_session_dismiss(&self, id: AgentSessionId) -> io::Result<()> {
        self.require_agent_sessions()?;
        match self.request(ControlRequest::AgentSessionDismiss { id })? {
            ReplyOk::Unit => Ok(()),
            other => Err(wrong_agent_session_reply("an acknowledgement", &other)),
        }
    }

    pub fn agent_session_decision(
        &self,
        id: AgentSessionId,
        request_id: String,
        decision: AgentSessionDecision,
    ) -> io::Result<AgentSessionDecisionAck> {
        self.require_agent_session_decisions()?;
        match self.request(ControlRequest::AgentSessionDecision {
            id,
            request_id,
            decision,
        })? {
            ReplyOk::AgentSessionDecision(ack) => Ok(ack),
            other => Err(wrong_agent_session_reply(
                "a decision acknowledgement",
                &other,
            )),
        }
    }

    /// Report host readiness for the input channel. Refuses locally when the
    /// peer did not advertise the feature.
    pub fn agent_session_input_capability(
        &self,
        id: AgentSessionId,
        version: u32,
    ) -> io::Result<AgentSessionInputCapabilityAck> {
        self.require_agent_session_input()?;
        match self.request(ControlRequest::AgentSessionInputCapability { id, version })? {
            ReplyOk::AgentSessionInputCapability(ack) => Ok(ack),
            other => Err(wrong_agent_session_reply(
                "an input capability acknowledgement",
                &other,
            )),
        }
    }

    /// Queue raw user text on the peer daemon. The text is only in the request
    /// and the 0600 queue file; errors never echo it.
    pub fn agent_session_input(
        &self,
        id: AgentSessionId,
        text: impl Into<String>,
    ) -> io::Result<AgentSessionInputAck> {
        self.require_agent_session_input()?;
        match self.request(ControlRequest::AgentSessionInput {
            id,
            text: text.into(),
        })? {
            ReplyOk::AgentSessionInput(ack) => Ok(ack),
            other => Err(wrong_agent_session_reply(
                "an input acknowledgement",
                &other,
            )),
        }
    }

    pub fn agent_session_input_status(
        &self,
        id: AgentSessionId,
        message_id: impl Into<String>,
    ) -> io::Result<AgentSessionInputStatusReply> {
        self.require_agent_session_input()?;
        match self.request(ControlRequest::AgentSessionInputStatus {
            id,
            message_id: message_id.into(),
        })? {
            ReplyOk::AgentSessionInputStatus(reply) => Ok(reply),
            other => Err(wrong_agent_session_reply("an input status reply", &other)),
        }
    }

    pub fn next_event(&self, wait: Duration) -> Option<ControlEvent> {
        let events = self.events.lock().ok()?;
        events.recv_timeout(wait).ok()
    }

    pub fn events(&self) -> ControlEvents<'_> {
        ControlEvents { client: self }
    }

    pub fn close(&self) {
        self.link.close();
    }
}

impl std::fmt::Debug for ControlClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.link.fmt(f)
    }
}

fn wrong_agent_session_reply(expected: &str, got: &ReplyOk) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("control peer answered with {got:?} where {expected} was required"),
    )
}

pub struct ControlEvents<'a> {
    client: &'a ControlClient,
}

impl Iterator for ControlEvents<'_> {
    type Item = ControlEvent;

    fn next(&mut self) -> Option<ControlEvent> {
        let events = self.client.events.lock().ok()?;
        events.recv().ok()
    }
}

/// The connection [`ControlClient::connect`] says its hello on.
pub fn connect_local_control() -> io::Result<transport::Stream> {
    #[cfg(unix)]
    {
        let path = crate::host::server::control_socket_path()?;
        transport::connect_endpoint_at(&path)
    }
    #[cfg(windows)]
    {
        crate::host::server::connect_control()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::stream_pair;
    use crate::daemon::control::{
        CONTROL_VERSION, ControlClientMsg, ControlReply, ControlServerMsg, feature,
    };
    use crate::daemon::protocol::{read_frame, write_frame};
    use crate::daemon::router::{ROUTE_KIND, RouteAck};
    use crate::host::{MTime, Meta};
    use std::io::{Read, Write};

    const EVENT_WAIT: Duration = Duration::from_secs(10);

    fn hello() -> ControlHello {
        ControlHello::host_rpc("unit-token", "unit-host")
    }

    fn hello_ok() -> crate::daemon::control::ControlHelloOk {
        crate::daemon::control::ControlHelloOk {
            control_version: CONTROL_VERSION,
            protocol_version: crate::daemon::protocol::PROTOCOL_VERSION,
            build: "unit".into(),
            separator: '/',
            home: "/home/unit".into(),
            features: vec![feature::CONTROL.into()],
            instance: "unit-instance".into(),
        }
    }

    fn meta() -> Meta {
        Meta {
            is_dir: false,
            is_symlink: false,
            len: 8,
            mtime: Some(MTime {
                secs: 1_769_000_000,
                nanos: 0,
            }),
            readonly: false,
        }
    }

    fn answer_hello(r: &mut impl Read, w: &mut impl Write) {
        match ControlClientMsg::read(r).expect("read the client hello") {
            ControlClientMsg::Hello(_) => {}
            other => panic!("expected HELLO first, got {other:?}"),
        }
        ControlServerMsg::HelloOk(hello_ok())
            .encode(w)
            .expect("answer HELLO_OK");
    }

    #[test]
    fn requests_events_and_blobs_flow_through_the_wrapper() {
        let (client_end, server_end) = stream_pair();
        let server = std::thread::spawn(move || {
            let mut r = server_end.try_clone().expect("clone server end");
            let mut w = server_end;
            answer_hello(&mut r, &mut w);

            match ControlClientMsg::read(&mut r).expect("read Ping") {
                ControlClientMsg::Request {
                    req_id,
                    req: ControlRequest::Ping,
                } => {
                    ControlServerMsg::Event(ControlEvent::LayoutResync)
                        .encode(&mut w)
                        .expect("push an event");
                    ControlServerMsg::Response {
                        req_id,
                        reply: ControlReply::Ok(ReplyOk::Pong),
                    }
                    .encode(&mut w)
                    .expect("answer Ping");
                }
                other => panic!("expected Ping, got {other:?}"),
            }

            match ControlClientMsg::read(&mut r).expect("read WriteFile") {
                ControlClientMsg::RequestBlob {
                    req_id,
                    req: ControlRequest::WriteFile { .. },
                    blob,
                } => {
                    assert_eq!(blob, b"payload", "the request blob rides the frame");
                    ControlServerMsg::Response {
                        req_id,
                        reply: ControlReply::Ok(ReplyOk::Unit),
                    }
                    .encode(&mut w)
                    .expect("answer WriteFile");
                }
                other => panic!("expected a WriteFile blob, got {other:?}"),
            }

            match ControlClientMsg::read(&mut r).expect("read ReadFile") {
                ControlClientMsg::Request {
                    req_id,
                    req: ControlRequest::ReadFile { .. },
                } => {
                    ControlServerMsg::ResponseBlob {
                        req_id,
                        reply: ControlReply::Ok(ReplyOk::FileMeta { meta: meta() }),
                        blob: b"contents".to_vec(),
                    }
                    .encode(&mut w)
                    .expect("answer ReadFile");
                }
                other => panic!("expected ReadFile, got {other:?}"),
            }
        });

        let client = ControlClient::over_stream(client_end, &hello()).expect("handshake");
        assert!(client.hello().has_feature(feature::CONTROL));

        assert!(matches!(
            client.request(ControlRequest::Ping).expect("ping"),
            ReplyOk::Pong
        ));
        assert!(matches!(
            client.next_event(EVENT_WAIT),
            Some(ControlEvent::LayoutResync)
        ));

        let wrote = client
            .request_full(
                ControlRequest::WriteFile {
                    path: "/tmp/x".into(),
                },
                b"payload",
            )
            .expect("write");
        assert!(matches!(wrote.reply, ReplyOk::Unit));

        let read = client
            .request_full(
                ControlRequest::ReadFile {
                    path: "/tmp/x".into(),
                    max_bytes: 1024,
                },
                &[],
            )
            .expect("read");
        assert!(matches!(read.reply, ReplyOk::FileMeta { .. }));
        assert_eq!(read.blob, b"contents", "the reply blob comes back intact");

        client.close();
        server.join().expect("server thread");
    }

    #[test]
    fn the_event_iterator_ends_when_the_link_goes_down() {
        let (client_end, server_end) = stream_pair();
        let server = std::thread::spawn(move || {
            let mut r = server_end.try_clone().expect("clone server end");
            let mut w = server_end;
            answer_hello(&mut r, &mut w);
            ControlServerMsg::Event(ControlEvent::PaneExited {
                pane_id: 3,
                code: Some(0),
            })
            .encode(&mut w)
            .expect("push an event");
        });

        let client = ControlClient::over_stream(client_end, &hello()).expect("handshake");
        server.join().expect("server thread");

        let mut events = client.events();
        assert!(matches!(
            events.next(),
            Some(ControlEvent::PaneExited {
                pane_id: 3,
                code: Some(0)
            })
        ));
        assert!(
            events.next().is_none(),
            "a dead link must end the iterator, not block it"
        );
    }

    #[test]
    fn routed_over_negotiates_before_the_handshake() {
        let (client_end, server_end) = stream_pair();
        let server = std::thread::spawn(move || {
            let mut r = server_end.try_clone().expect("clone server end");
            let mut w = server_end;

            let (kind, payload) = read_frame(&mut r).expect("read the route header");
            assert_eq!(kind, ROUTE_KIND, "the ROUTE frame must come first");
            let header = RouteHeader::decode(&payload).expect("decode the header");
            assert_eq!(header.channel, RouteChannel::Control);
            assert!(matches!(header.target, RouteTarget::Wsl { ref distro } if distro == "Ubuntu"));

            let ack = serde_json::to_vec(&RouteAck {
                ok: true,
                link: Some("unit".into()),
                action: Some(RouteAction::Forward),
                error: None,
            })
            .expect("encode the ack");
            write_frame(&mut w, ROUTE_KIND, &ack).expect("send the ack");

            answer_hello(&mut r, &mut w);
            match ControlClientMsg::read(&mut r).expect("read Ping") {
                ControlClientMsg::Request {
                    req_id,
                    req: ControlRequest::Ping,
                } => {
                    ControlServerMsg::Response {
                        req_id,
                        reply: ControlReply::Ok(ReplyOk::Pong),
                    }
                    .encode(&mut w)
                    .expect("answer Ping");
                }
                other => panic!("expected Ping, got {other:?}"),
            }
        });

        let client = ControlClient::routed_over(
            client_end,
            RouteTarget::Wsl {
                distro: "Ubuntu".into(),
            },
            &hello(),
        )
        .expect("routed handshake");
        assert!(matches!(
            client.request(ControlRequest::Ping).expect("ping"),
            ReplyOk::Pong
        ));

        client.close();
        server.join().expect("server thread");
    }

    #[test]
    fn a_refused_route_surfaces_the_servers_reason() {
        let (client_end, server_end) = stream_pair();
        let server = std::thread::spawn(move || {
            let mut r = server_end.try_clone().expect("clone server end");
            let mut w = server_end;
            let (kind, _) = read_frame(&mut r).expect("read the route header");
            assert_eq!(kind, ROUTE_KIND);
            let ack = serde_json::to_vec(&RouteAck {
                ok: false,
                link: None,
                action: None,
                error: Some("no such distro".into()),
            })
            .expect("encode the refusal");
            write_frame(&mut w, ROUTE_KIND, &ack).expect("send the refusal");
        });

        let err = ControlClient::routed_over(
            client_end,
            RouteTarget::Wsl {
                distro: "Nowhere".into(),
            },
            &hello(),
        )
        .expect_err("a refused route must not hand back a client");
        assert!(
            err.to_string().contains("no such distro"),
            "the refusal reason was lost: {err}"
        );
        server.join().expect("server thread");
    }

    fn sample_identity() -> crate::daemon::control::AgentSessionIdentity {
        crate::daemon::control::AgentSessionIdentity {
            parent: None,
            agent: "pi".into(),
            external_id: Some("ext-1".into()),
            external_sub_id: None,
            instance: None,
        }
    }

    #[test]
    fn agent_session_helpers_require_and_use_the_negotiated_feature() {
        use crate::daemon::control::{
            AgentSessionEventKind, AgentSessionLogEntry, AgentSessionLogReply, AgentSessionReport,
            AgentSessionReportAck, ReplyOk, SessionOutcome,
        };

        let (client_end, server_end) = stream_pair();
        let id = crate::daemon::control::AgentSessionId::new();
        let server = std::thread::spawn(move || {
            let mut r = server_end.try_clone().expect("clone server end");
            let mut w = server_end;
            match ControlClientMsg::read(&mut r).expect("read hello") {
                ControlClientMsg::Hello(hello) => assert!(
                    hello.features.iter().any(|f| f == feature::AGENT_SESSIONS),
                    "new clients announce the feature: {:?}",
                    hello.features
                ),
                other => panic!("expected Hello, got {other:?}"),
            }
            let mut ok = hello_ok();
            ok.features.push(feature::AGENT_SESSIONS.into());
            ControlServerMsg::HelloOk(ok).encode(&mut w).unwrap();

            // Start.
            match ControlClientMsg::read(&mut r).unwrap() {
                ControlClientMsg::Request {
                    req_id,
                    req:
                        ControlRequest::AgentSessionReport {
                            report: AgentSessionReport::Start { identity, .. },
                        },
                } => {
                    assert_eq!(identity.agent, "pi");
                    ControlServerMsg::Response {
                        req_id,
                        reply: ControlReply::Ok(ReplyOk::AgentSessionReport(
                            AgentSessionReportAck {
                                id,
                                revision: 1,
                                created: true,
                                applied: true,
                            },
                        )),
                    }
                    .encode(&mut w)
                    .unwrap();
                }
                other => panic!("expected Start report, got {other:?}"),
            }
            // Event.
            match ControlClientMsg::read(&mut r).unwrap() {
                ControlClientMsg::Request {
                    req_id,
                    req:
                        ControlRequest::AgentSessionReport {
                            report:
                                AgentSessionReport::Event {
                                    id: seen,
                                    event: AgentSessionEventKind::Prompt { text },
                                    ..
                                },
                        },
                } => {
                    assert_eq!(seen, id);
                    assert_eq!(text, "hello");
                    ControlServerMsg::Response {
                        req_id,
                        reply: ControlReply::Ok(ReplyOk::AgentSessionReport(
                            AgentSessionReportAck {
                                id,
                                revision: 2,
                                created: false,
                                applied: true,
                            },
                        )),
                    }
                    .encode(&mut w)
                    .unwrap();
                }
                other => panic!("expected Event report, got {other:?}"),
            }
            // End.
            match ControlClientMsg::read(&mut r).unwrap() {
                ControlClientMsg::Request {
                    req_id,
                    req:
                        ControlRequest::AgentSessionReport {
                            report:
                                AgentSessionReport::End {
                                    id: seen, outcome, ..
                                },
                        },
                } => {
                    assert_eq!(seen, id);
                    assert_eq!(outcome, SessionOutcome::Succeeded);
                    ControlServerMsg::Response {
                        req_id,
                        reply: ControlReply::Ok(ReplyOk::AgentSessionReport(
                            AgentSessionReportAck {
                                id,
                                revision: 3,
                                created: false,
                                applied: true,
                            },
                        )),
                    }
                    .encode(&mut w)
                    .unwrap();
                }
                other => panic!("expected End report, got {other:?}"),
            }
            // Log.
            match ControlClientMsg::read(&mut r).unwrap() {
                ControlClientMsg::Request {
                    req_id,
                    req: ControlRequest::AgentSessionLog { id: seen, limit },
                } => {
                    assert_eq!(seen, id);
                    assert_eq!(limit, Some(5));
                    ControlServerMsg::Response {
                        req_id,
                        reply: ControlReply::Ok(ReplyOk::AgentSessionLog(AgentSessionLogReply {
                            task: None,
                            operation: None,
                            id,
                            revision: 3,
                            entries: vec![AgentSessionLogEntry {
                                seq: 1,
                                at_ms: 42,
                                event: AgentSessionEventKind::Start,
                            }],
                            truncated: false,
                        })),
                    }
                    .encode(&mut w)
                    .unwrap();
                }
                other => panic!("expected Log request, got {other:?}"),
            }
            // Dismiss.
            match ControlClientMsg::read(&mut r).unwrap() {
                ControlClientMsg::Request {
                    req_id,
                    req: ControlRequest::AgentSessionDismiss { id: seen },
                } => {
                    assert_eq!(seen, id);
                    ControlServerMsg::Response {
                        req_id,
                        reply: ControlReply::Ok(ReplyOk::Unit),
                    }
                    .encode(&mut w)
                    .unwrap();
                }
                other => panic!("expected Dismiss request, got {other:?}"),
            }
        });

        let client = ControlClient::over_stream(client_end, &hello()).expect("handshake");
        assert!(client.supports_agent_sessions());

        // Rejecting a non-Start locally must not send anything.
        let bad = client
            .agent_session_start(AgentSessionReport::End {
                id,
                outcome: SessionOutcome::Unknown,
                message: None,
                reported_by: None,
            })
            .unwrap_err();
        assert_eq!(bad.kind(), std::io::ErrorKind::InvalidInput);

        let started = client
            .agent_session_start(AgentSessionReport::Start {
                id: None,
                identity: sample_identity(),
                title: None,
                cwd: None,
                project_root: None,
                group: None,
                workspace: None,
                resumable: false,
                capabilities: Default::default(),
                reported_by: Default::default(),
            })
            .unwrap();
        assert_eq!(
            (started.id, started.revision, started.created),
            (id, 1, true)
        );

        let updated = client
            .agent_session_event(
                id,
                AgentSessionEventKind::Prompt {
                    text: "hello".into(),
                },
                None,
            )
            .unwrap();
        assert_eq!(updated.revision, 2);

        let ended = client
            .agent_session_end(id, SessionOutcome::Succeeded, None, None)
            .unwrap();
        assert_eq!(ended.revision, 3);

        let log = client.agent_session_log(id, Some(5)).unwrap();
        assert_eq!(log.id, id);
        assert_eq!(log.entries.len(), 1);
        assert_eq!(log.entries[0].seq, 1);

        client.agent_session_dismiss(id).unwrap();
        client.close();
        server.join().unwrap();
    }

    #[test]
    fn old_daemon_without_the_feature_gets_no_new_request_and_link_stays_up() {
        let (client_end, server_end) = stream_pair();
        let server = std::thread::spawn(move || {
            let mut r = server_end.try_clone().expect("clone server end");
            let mut w = server_end;
            answer_hello(&mut r, &mut w);
            match ControlClientMsg::read(&mut r).expect("read Ping") {
                ControlClientMsg::Request {
                    req_id,
                    req: ControlRequest::Ping,
                } => {
                    ControlServerMsg::Response {
                        req_id,
                        reply: ControlReply::Ok(ReplyOk::Pong),
                    }
                    .encode(&mut w)
                    .unwrap();
                }
                other => panic!("new request reached an old daemon: {other:?}"),
            }
        });

        let client = ControlClient::over_stream(client_end, &hello()).expect("handshake");
        assert!(!client.supports_agent_sessions());
        let id = crate::daemon::control::AgentSessionId::new();
        for err in [
            client
                .agent_session_start(AgentSessionReport::Start {
                    id: None,
                    identity: sample_identity(),
                    title: None,
                    cwd: None,
                    project_root: None,
                    group: None,
                    workspace: None,
                    resumable: false,
                    capabilities: Default::default(),
                    reported_by: Default::default(),
                })
                .unwrap_err(),
            client.agent_session_log(id, None).unwrap_err(),
            client.agent_session_dismiss(id).unwrap_err(),
        ] {
            assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
            assert!(
                err.to_string()
                    .contains("server does not support virtual agent sessions"),
                "{err}"
            );
        }
        // The link still answers a request the old daemon knows.
        assert!(matches!(
            client.request(ControlRequest::Ping).unwrap(),
            ReplyOk::Pong
        ));
        client.close();
        server.join().unwrap();
    }
}
