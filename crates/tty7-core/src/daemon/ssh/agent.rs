//! The SSH agent of this computer, and lending it to a host.
//!
//! A pane whose profile forwards the agent asks its server for that, and the
//! server then opens a channel for each program over there that wants the
//! agent. Such a channel does not say which pane it is for. So it is the
//! connection that has the agent or does not, and it does for as long as one
//! of its panes forwards it.

use std::sync::Arc;
use std::time::Duration;

use russh::client::{ChannelOpenHandle, Msg};
use russh::keys::agent::client::AgentClient;
use russh::{Channel, ChannelMsg, ChannelOpenFailure, ChannelReadHalf};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

/// How many programs on a host can be connected to the agent at once. Each has
/// a connection to the agent here for as long as it likes.
pub(super) const MOST_AT_ONCE: usize = 32;

/// How much of what a program sends may wait for the agent to take it: two of
/// the longest messages OpenSSH's agent accepts. A program sends one, and then
/// waits for the answer.
pub(super) const MOST_WAITING: usize = 2 * (256 << 10);

#[cfg(unix)]
type Socket = tokio::net::UnixStream;
#[cfg(windows)]
type Socket = tokio::net::windows::named_pipe::NamedPipeClient;

/// The one agent there is here, for signing in and to forward.
pub(super) async fn connect() -> Result<AgentClient<Socket>, russh::keys::Error> {
    #[cfg(unix)]
    let connecting = AgentClient::connect_env();
    #[cfg(windows)]
    let connecting = async {
        let pipe = std::env::var("SSH_AUTH_SOCK")
            .unwrap_or_else(|_| r"\\.\pipe\openssh-ssh-agent".to_string());
        AgentClient::connect_named_pipe(&pipe).await
    };
    connecting.await
}

/// Whether the server at the other end of a connection can have the agent.
#[derive(Clone)]
pub struct AgentForwarding {
    /// How many panes on the connection forward it.
    panes: watch::Sender<usize>,
    room: Arc<Semaphore>,
    connect_within: Duration,
}

/// A pane that forwards the agent, until it is dropped.
pub struct Forwards(watch::Sender<usize>);

impl Drop for Forwards {
    fn drop(&mut self) {
        self.0.send_modify(|panes| *panes -= 1);
    }
}

impl AgentForwarding {
    pub(super) fn new(connect_within: Duration) -> Self {
        Self {
            panes: watch::channel(0).0,
            room: Arc::new(Semaphore::new(MOST_AT_ONCE)),
            connect_within,
        }
    }

    /// For a pane that is about to ask its server to forward the agent, or why
    /// it should not: there is none.
    pub(super) async fn start(&self) -> Result<Forwards, String> {
        self.connect().await?;
        self.panes.send_modify(|panes| *panes += 1);
        Ok(Forwards(self.panes.clone()))
    }

    async fn connect(&self) -> Result<AgentClient<Socket>, String> {
        match tokio::time::timeout(self.connect_within, connect()).await {
            Ok(connected) => connected.map_err(|e| e.to_string()),
            Err(_) => Err(format!(
                "the SSH agent did not take a connection within {:?}",
                self.connect_within
            )),
        }
    }

    /// Answers a server that opens a channel to the agent, and carries the
    /// channel to its end if it can have it.
    ///
    /// All of it on a task of its own. The connection stands still until this
    /// returns, and it is what the answer goes through.
    pub(super) fn serve(&self, host: String, channel: Channel<Msg>, reply: ChannelOpenHandle) {
        let forwarding = self.clone();
        tokio::spawn(async move {
            let (agent, _room) = match forwarding.agent_for_the_host().await {
                Ok(agent) => agent,
                Err(why) => {
                    log::warn!("{host} asked for the SSH agent and does not get it: {why}");
                    let no = ChannelOpenFailure::AdministrativelyProhibited;
                    return reply.reject(no).await;
                }
            };
            reply.accept().await;
            let (mut from_host, to_host) = channel.split();
            let mut panes = forwarding.panes.subscribe();
            let carried = carry(&mut from_host, to_host.make_writer(), agent.into_inner());
            tokio::select! {
                biased;
                _ = panes.wait_for(|panes| *panes == 0) => {}
                ended = carried => if let Err(why) = ended {
                    log::warn!("{host} is cut off from the SSH agent: {why}");
                }
            }
            // What follows waits in line on a connection that may itself be
            // waiting for somebody to take this.
            drop(from_host);
            let _ = to_host.eof().await;
            let _ = to_host.close().await;
        });
    }

    async fn agent_for_the_host(
        &self,
    ) -> Result<(AgentClient<Socket>, OwnedSemaphorePermit), String> {
        if *self.panes.borrow() == 0 {
            return Err("no pane on this connection forwards it".to_string());
        }
        let room = Arc::clone(&self.room)
            .try_acquire_owned()
            .map_err(|_| format!("{MOST_AT_ONCE} programs there are connected to it"))?;
        Ok((self.connect().await?, room))
    }
}

/// Passes requests on to the agent and its answers back, until one side has
/// hung up. An error says why the host is cut off before that.
///
/// What the host sends is always taken, whatever the agent does with it: russh
/// hands a connection's data to its channels one packet at a time, and one that
/// takes none holds up every pane on it.
///
/// A program that has sent its last request may still read the answer, so that
/// alone does not end this, and neither is the agent told: OpenSSH's would hang
/// up without an answer, and a named pipe has no way to say it. Once every
/// request is answered there is nothing left to wait for.
async fn carry(
    from_host: &mut ChannelReadHalf,
    mut to_host: impl AsyncWrite + Unpin,
    agent: impl AsyncRead + AsyncWrite + Unpin,
) -> Result<(), &'static str> {
    let (mut from_agent, mut to_agent) = tokio::io::split(agent);
    let mut buf = [0; 8 << 10];
    let (mut requests, mut answers) = (Vec::new(), Vec::new());
    let (mut asked, mut answered) = (Messages::default(), Messages::default());
    let mut no_more_requests = false;
    while !no_more_requests
        || !requests.is_empty()
        || !answers.is_empty()
        || answered.whole < asked.whole
    {
        tokio::select! {
            msg = from_host.wait() => match msg {
                Some(ChannelMsg::Data { data }) => {
                    if requests.len() + data.len() > MOST_WAITING {
                        return Err("the agent does not take what is sent to it");
                    }
                    asked.count(&data);
                    requests.extend_from_slice(&data);
                }
                Some(ChannelMsg::Eof) => no_more_requests = true,
                Some(ChannelMsg::Close) | None => return Ok(()),
                Some(_) => {}
            },
            taken = to_agent.write(&requests), if !requests.is_empty() => match taken {
                Ok(n @ 1..) => drop(requests.drain(..n)),
                _ => return Ok(()),
            },
            read = from_agent.read(&mut buf), if answers.is_empty() => match read {
                Ok(n @ 1..) => {
                    answered.count(&buf[..n]);
                    answers.extend_from_slice(&buf[..n]);
                }
                _ => return Ok(()),
            },
            taken = to_host.write(&answers), if !answers.is_empty() => match taken {
                Ok(n @ 1..) => drop(answers.drain(..n)),
                _ => return Ok(()),
            },
        }
    }
    Ok(())
}

/// Counts the messages that go by one way: each is its length, in four bytes,
/// and that many more.
#[derive(Default)]
struct Messages {
    whole: usize,
    length: Vec<u8>,
    /// How much of the message is to come, once its length is known.
    rest: usize,
}

impl Messages {
    fn count(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let is_length = self.rest == 0;
            let wanted = if is_length {
                4 - self.length.len()
            } else {
                self.rest
            };
            let (these, others) = bytes.split_at(wanted.min(bytes.len()));
            bytes = others;
            if is_length {
                self.length.extend_from_slice(these);
                let Ok(length) = <[u8; 4]>::try_from(self.length.as_slice()) else {
                    continue;
                };
                self.length.clear();
                self.rest = u32::from_be_bytes(length) as usize;
            } else {
                self.rest -= these.len();
            }
            self.whole += usize::from(self.rest == 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_counted_however_they_are_cut_up() {
        let bytes = [
            0, 0, 0, 1, 11, 0, 0, 0, 3, 1, 2, 3, 0, 0, 0, 0, 0, 0, 0, 2, 9,
        ];
        for cut in 1..=bytes.len() {
            let mut messages = Messages::default();
            bytes.chunks(cut).for_each(|part| messages.count(part));
            assert_eq!(
                messages.whole, 3,
                "in parts of {cut}: the last one is not over"
            );
            messages.count(&[9]);
            assert_eq!(messages.whole, 4, "in parts of {cut}");
        }
    }
}
