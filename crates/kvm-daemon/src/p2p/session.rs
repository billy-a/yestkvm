//! The direct link as a running session sees it: it leads or follows, and says when to leave the
//! LAN.

use super::setup::{Link, Radio, RemoteRadio, Trouble, link_up, run_in_time};
use kvm_proto::{ControlMessage, LinkAnswer, LinkStep, TransportSession};
use std::net::SocketAddrV4;
use std::sync::Arc;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// What the session has to do next.
#[derive(Debug, Eq, PartialEq)]
pub enum LinkEvent {
    /// The other PC sets up a link.
    Started,
    /// What is being tried.
    Progress(String),
    /// The other PC gave up.
    Over,
    Failed(Trouble),
    /// Both PCs are ready, go on over this link.
    Switch(Link),
}

pub struct LinkSession {
    radio: Arc<dyn Radio>,
    remote: Arc<RemoteRadio>,
    session: Arc<dyn TransportSession>,
    port: u16,
    /// Whether this PC leads when both start at the same moment.
    goes_first: bool,
    /// This session already runs over a direct link.
    linked: bool,
    lead: Option<JoinHandle<()>>,
    /// Set when the user here turned off what the other PC sets up.
    declined: watch::Sender<bool>,
    /// The link that works. The session switches to it, even when the LAN is gone first.
    ready: Arc<std::sync::Mutex<Option<Link>>>,
    tell: flume::Sender<LinkEvent>,
}

impl LinkSession {
    pub fn new(
        radio: Arc<dyn Radio>,
        session: Arc<dyn TransportSession>,
        port: u16,
        goes_first: bool,
        linked: bool,
    ) -> (Self, flume::Receiver<LinkEvent>) {
        let (tell, events) = flume::unbounded();
        let own = Self {
            radio,
            remote: Arc::new(RemoteRadio::new(Arc::clone(&session))),
            session,
            port,
            goes_first,
            linked,
            lead: None,
            declined: watch::Sender::new(false),
            ready: Arc::default(),
            tell,
        };
        (own, events)
    }

    /// The link to go on with when the session ends now.
    pub fn ready(&self) -> Option<Link> {
        *self.ready.lock().expect("direct link")
    }

    /// Sets up a link and leads.
    pub fn turn_on(&mut self) {
        self.stop_leading();
        let (radio, remote) = (Arc::clone(&self.radio), Arc::clone(&self.remote));
        let (tell, ready) = (self.tell.clone(), Arc::clone(&self.ready));
        self.lead = Some(tokio::spawn(async move {
            let progress = |text| {
                let _ = tell.send(LinkEvent::Progress(text));
            };
            let here = InTime(radio);
            let event = match link_up(&here, &*remote, progress).await {
                Ok(link) => {
                    *ready.lock().expect("direct link") = Some(link);
                    let switch = LinkStep::Switch {
                        own: *link.peer.ip(),
                        peer: SocketAddrV4::new(link.own, link.own_port),
                        dial: !link.dial,
                    };
                    // Also without an answer: the other PC may have left the LAN already.
                    let _ = remote.run(switch).await;
                    LinkEvent::Switch(link)
                }
                Err(trouble) => LinkEvent::Failed(trouble),
            };
            let _ = tell.send(event);
        }));
    }

    /// The user turned it off here.
    pub async fn turn_off(&mut self) {
        if self.stop_leading() {
            let step = LinkStep::Stop { finished: true };
            let _ = self
                .session
                .send_control(ControlMessage::DirectLinkStep { id: 0, step });
        } else {
            self.declined.send_replace(true);
        }
        run_in_time(&*self.radio, LinkStep::Stop { finished: true }).await;
    }

    fn stop_leading(&mut self) -> bool {
        *self.ready.lock().expect("direct link") = None;
        let lead = self.lead.take();
        if let Some(lead) = &lead {
            lead.abort();
            self.remote.give_up();
        }
        lead.is_some_and(|lead| !lead.is_finished())
    }

    /// Handles a message about the direct link from the other PC. Only the main session can have
    /// one, because there is one Wi-Fi for all.
    pub fn on_message(&mut self, message: ControlMessage, is_main: bool) {
        match message {
            ControlMessage::DirectLinkResult { id, answer } => self.remote.answered(id, answer),
            ControlMessage::DirectLinkStep { id, .. } if self.linked || !is_main => {
                let why = "its Wi-Fi already has a direct link or belongs to another PC.";
                let answer = LinkAnswer::Failed(why.into());
                let _ = self
                    .session
                    .send_control(ControlMessage::DirectLinkResult { id, answer });
            }
            ControlMessage::DirectLinkStep { id, step } => self.follow(id, step),
            // How versions before 1.1 asked for a link.
            ControlMessage::DirectLinkOffer { .. } => {
                let error = "Direct Wi-Fi needs the same version of Yest KVM on both PCs.";
                let _ = self.session.send_control(ControlMessage::DirectLinkAnswer {
                    accepted: false,
                    local_p2p_ip: None,
                    remote_p2p_ip: None,
                    error: Some(error.into()),
                });
            }
            _ => {}
        }
    }

    fn follow(&mut self, id: u64, step: LinkStep) {
        let leads = self.lead.as_ref().is_some_and(|lead| !lead.is_finished());
        if leads {
            // Both were turned on at the same moment. The other PC follows, or this one does.
            if self.goes_first || step != LinkStep::Look {
                return;
            }
            self.stop_leading();
        }
        let answer = move |session: &dyn TransportSession, answer| {
            let _ = session.send_control(ControlMessage::DirectLinkResult { id, answer });
        };
        match &step {
            LinkStep::Look => {
                self.declined.send_replace(false);
                let _ = self.tell.send(LinkEvent::Started);
            }
            LinkStep::Stop { finished: true } => {
                let _ = self.tell.send(LinkEvent::Over);
            }
            LinkStep::Switch { own, peer, dial } if !*self.declined.borrow() => {
                let link = Link {
                    own: *own,
                    peer: *peer,
                    own_port: self.port,
                    dial: *dial,
                };
                answer(&*self.session, LinkAnswer::Done);
                let _ = self.tell.send(LinkEvent::Switch(link));
                return;
            }
            _ => {}
        }
        let (radio, session) = (Arc::clone(&self.radio), Arc::clone(&self.session));
        let mut declined = self.declined.subscribe();
        tokio::spawn(async move {
            let end = if matches!(step, LinkStep::Stop { .. }) {
                run_in_time(&*radio, step).await
            } else {
                // Turning it off here answers at once, also when Windows is still busy.
                tokio::select! {
                    biased;
                    _ = declined.wait_for(|declined| *declined) => LinkAnswer::Cancelled,
                    end = run_in_time(&*radio, step) => end,
                }
            };
            if let LinkAnswer::Failed(why) = &end {
                tracing::warn!(why, "a step for the direct link failed");
            }
            answer(&*session, end);
        });
    }
}

impl Drop for LinkSession {
    fn drop(&mut self) {
        self.stop_leading();
    }
}

/// The Wi-Fi of this PC with a time limit for each step.
struct InTime(Arc<dyn Radio>);

impl Radio for InTime {
    fn run(&self, step: LinkStep) -> super::setup::Answer<'_> {
        Box::pin(run_in_time(&*self.0, step))
    }
}
