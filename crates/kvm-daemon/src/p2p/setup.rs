//! Finds a way to link two PCs directly over Wi-Fi. The PC where the link was turned on leads and
//! gives both the same kind of steps. The other one gets them through the session on the LAN, which
//! goes on until the new link has proven to work.

use kvm_proto::{ControlMessage, LinkAnswer, LinkStep, TransportSession};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

pub type Answer<'a> = Pin<Box<dyn Future<Output = LinkAnswer> + Send + 'a>>;

/// The Wi-Fi of one of the two PCs.
pub trait Radio: Send + Sync {
    fn run(&self, step: LinkStep) -> Answer<'_>;
}

/// A link that works.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Link {
    pub own: Ipv4Addr,
    pub peer: SocketAddrV4,
    /// Where the other PC reaches this one.
    pub own_port: u16,
    /// Whether this PC connects. The other one waits for it.
    pub dial: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Trouble {
    /// Turned off on the other PC.
    Cancelled,
    /// Linked, but neither PC gets through to the other one.
    Firewall,
    Failed(String),
}

const OLD_VERSION: &str = "Direct Wi-Fi needs the same version of Yest KVM on both PCs.";
const NOT_FOUND: &str = "The PCs did not find each other over direct Wi-Fi, which happens with \
     some cards while both are on Wi-Fi. If one PC is also on a cable, disconnect its Wi-Fi from \
     the network and try again.";

/// How long a PC may take for a step.
pub fn time_for(step: &LinkStep) -> Duration {
    Duration::from_secs(match step {
        LinkStep::Look | LinkStep::Switch { .. } => 3,
        LinkStep::OpenNetwork { .. } | LinkStep::BeFound { .. } => 10,
        LinkStep::JoinNetwork { .. } => 45,
        LinkStep::Find { .. } => 60,
        LinkStep::Reach { .. } => 6,
        LinkStep::Stop { .. } => 5,
    })
}

/// Runs `step` on this PC and gives up when it takes too long.
pub async fn run_in_time(radio: &dyn Radio, step: LinkStep) -> LinkAnswer {
    let limit = time_for(&step);
    tokio::time::timeout(limit, radio.run(step))
        .await
        .unwrap_or_else(|_| LinkAnswer::Failed("Windows took too long.".into()))
}

/// The Wi-Fi of the other PC.
pub struct RemoteRadio {
    session: Arc<dyn TransportSession>,
    next_id: AtomicU64,
    waiting: Mutex<HashMap<u64, oneshot::Sender<LinkAnswer>>>,
}

impl RemoteRadio {
    pub fn new(session: Arc<dyn TransportSession>) -> Self {
        Self {
            session,
            next_id: AtomicU64::new(1),
            waiting: Mutex::default(),
        }
    }

    /// An answer came in. One that nobody waits for any more is dropped.
    pub fn answered(&self, id: u64, answer: LinkAnswer) {
        let waiting = self.waiting.lock().expect("link steps").remove(&id);
        if let Some(waiting) = waiting {
            let _ = waiting.send(answer);
        }
    }

    /// Ends the wait for everything that is still out.
    pub fn give_up(&self) {
        self.waiting.lock().expect("link steps").clear();
    }
}

impl Radio for RemoteRadio {
    fn run(&self, step: LinkStep) -> Answer<'_> {
        Box::pin(async move {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let first = step == LinkStep::Look;
            // The other PC stops at the same limit, and its answer needs a moment to get here.
            let limit = time_for(&step) + Duration::from_secs(2);
            let (tx, rx) = oneshot::channel();
            self.waiting.lock().expect("link steps").insert(id, tx);
            let message = ControlMessage::DirectLinkStep { id, step };
            if self.session.send_control(message).is_err() {
                self.waiting.lock().expect("link steps").remove(&id);
                return LinkAnswer::Failed("The connection was lost.".into());
            }
            match tokio::time::timeout(limit, rx).await {
                Ok(Ok(answer)) => answer,
                Ok(Err(_)) => LinkAnswer::Failed("The connection was lost.".into()),
                Err(_) => {
                    self.waiting.lock().expect("link steps").remove(&id);
                    LinkAnswer::Failed(if first { OLD_VERSION } else { "No answer." }.into())
                }
            }
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Way {
    /// One PC opens a network and the other one, whose Wi-Fi is free, joins it like any other.
    Network { opened_here: bool },
    /// The PCs find each other with a Wi-Fi Direct search. Works while both are on Wi-Fi, but not
    /// with every pair of cards.
    Search { found_here: bool },
}

/// The ways to try, the surest one first.
fn ways(free_here: bool, free_there: bool) -> Vec<Way> {
    let mut ways = Vec::new();
    if free_there {
        ways.push(Way::Network { opened_here: true });
    }
    if free_here {
        ways.push(Way::Network { opened_here: false });
    }
    ways.extend([
        Way::Search { found_here: true },
        Way::Search { found_here: false },
    ]);
    ways
}

struct Side<'a> {
    radio: &'a dyn Radio,
    label: &'static str,
    free: bool,
    device_name: String,
    port: u16,
}

impl<'a> Side<'a> {
    async fn look(radio: &'a dyn Radio, label: &'static str) -> Result<Side<'a>, Trouble> {
        match radio.run(LinkStep::Look).await {
            LinkAnswer::Wifi {
                free,
                device_name,
                port,
            } => Ok(Side {
                radio,
                label,
                free,
                device_name,
                port,
            }),
            LinkAnswer::Failed(why) if why == OLD_VERSION => Err(Trouble::Failed(why)),
            LinkAnswer::Failed(why) => Err(Trouble::Failed(format!("{label}: {why}"))),
            LinkAnswer::Cancelled => Err(Trouble::Cancelled),
            LinkAnswer::Done | LinkAnswer::Linked { .. } => {
                Err(Trouble::Failed(OLD_VERSION.into()))
            }
        }
    }

    async fn run(&self, step: LinkStep) -> Result<Option<(Ipv4Addr, Ipv4Addr)>, Trouble> {
        match self.radio.run(step).await {
            LinkAnswer::Done | LinkAnswer::Wifi { .. } => Ok(None),
            LinkAnswer::Linked { own, peer } => Ok(Some((own, peer))),
            LinkAnswer::Failed(why) => Err(Trouble::Failed(format!("{}: {why}", self.label))),
            LinkAnswer::Cancelled => Err(Trouble::Cancelled),
        }
    }

    async fn stop(&self, finished: bool) {
        let _ = self.radio.run(LinkStep::Stop { finished }).await;
    }
}

/// Links the PCs, or says why it did not work. `tell` gets what is being tried.
pub async fn link_up(
    here: &dyn Radio,
    there: &dyn Radio,
    tell: impl Fn(String),
) -> Result<Link, Trouble> {
    let looks = tokio::join!(
        Side::look(here, "This PC"),
        Side::look(there, "The other PC")
    );
    let (here, there) = match looks {
        (Ok(here), Ok(there)) => (here, there),
        (Err(trouble), _) | (_, Err(trouble)) => {
            // An older version never started.
            if trouble != Trouble::Failed(OLD_VERSION.into()) {
                let _ = there.run(LinkStep::Stop { finished: true }).await;
            }
            return Err(trouble);
        }
    };
    let ways = ways(here.free, there.free);
    let mut first_trouble = None;
    for (n, way) in ways.iter().enumerate() {
        tell(format!(
            "Try {} of {}. The connection you have stays until the new one works.",
            n + 1,
            ways.len()
        ));
        let trouble = match try_way(*way, &here, &there).await {
            Ok(link) => {
                tracing::info!(?way, ?link, "direct Wi-Fi link works");
                return Ok(link);
            }
            Err(trouble) => trouble,
        };
        tracing::warn!(?way, ?trouble, "direct Wi-Fi did not work this way");
        // The firewall is in the way of every link.
        let last = n + 1 == ways.len() || !matches!(trouble, Trouble::Failed(_));
        tokio::join!(here.stop(last), there.stop(last));
        match (trouble, way) {
            // Joining a network says best what is wrong. A search only ever finds nothing.
            (Trouble::Failed(why), Way::Network { .. }) => {
                first_trouble.get_or_insert(why);
            }
            (Trouble::Failed(_), Way::Search { .. }) => {}
            (trouble, _) => return Err(trouble),
        }
    }
    Err(Trouble::Failed(
        first_trouble.unwrap_or_else(|| NOT_FOUND.into()),
    ))
}

async fn try_way(way: Way, here: &Side<'_>, there: &Side<'_>) -> Result<Link, Trouble> {
    let (waits, goes, waits_here) = match way {
        Way::Network { opened_here: true } | Way::Search { found_here: true } => {
            (here, there, true)
        }
        _ => (there, here, false),
    };
    let linked = match way {
        Way::Network { .. } => {
            let (name, password) = network_of(&waits.device_name);
            let open = LinkStep::OpenNetwork {
                name: name.clone(),
                password: password.clone(),
            };
            waits.run(open).await?;
            goes.run(LinkStep::JoinNetwork { name, password }).await?
        }
        Way::Search { .. } => {
            let pin = random_text(8, b"0123456789");
            waits.run(LinkStep::BeFound { pin: pin.clone() }).await?;
            let find = LinkStep::Find {
                device_name: waits.device_name.clone(),
                pin,
            };
            goes.run(find).await?
        }
    };
    let Some((guest, host)) = linked else {
        return Err(Trouble::Failed("The link has no address.".into()));
    };
    let (own, peer) = if waits_here {
        (host, guest)
    } else {
        (guest, host)
    };
    let mut link = Link {
        own,
        peer: SocketAddrV4::new(peer, there.port),
        own_port: here.port,
        dial: true,
    };
    // Windows treats the new network as a public one, so a firewall may be in the way on one side.
    let from_here = LinkStep::Reach {
        from: own,
        to: link.peer,
    };
    let from_there = LinkStep::Reach {
        from: peer,
        to: SocketAddrV4::new(own, here.port),
    };
    match here.run(from_here).await {
        Ok(_) => return Ok(link),
        Err(Trouble::Failed(why)) => tracing::info!(why, "no way in over the new link"),
        Err(trouble) => return Err(trouble),
    }
    match there.run(from_there).await {
        Ok(_) => {
            link.dial = false;
            Ok(link)
        }
        Err(Trouble::Failed(why)) => {
            tracing::info!(why, "no way in over the new link");
            Err(Trouble::Firewall)
        }
        Err(trouble) => Err(trouble),
    }
}

fn text_from(raw: &[u8], letters: &[u8]) -> String {
    raw.iter()
        .map(|b| char::from(letters[usize::from(*b) % letters.len()]))
        .collect()
}

fn random_text(len: usize, letters: &[u8]) -> String {
    let mut raw = vec![0u8; len];
    getrandom::fill(&mut raw).expect("random numbers from Windows");
    text_from(&raw, letters)
}

/// The name of the network that a PC opens, and a new password. The name stays the same, because
/// Windows remembers every network it was on by name.
fn network_of(device_name: &str) -> (String, String) {
    const LETTERS: &[u8] = b"abcdefghijkmnpqrstuvwxyz23456789";
    let hash = Sha256::digest(device_name.as_bytes());
    (
        format!("DIRECT-{}-YestKVM", text_from(&hash[..4], LETTERS)),
        random_text(24, LETTERS),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const HERE: Ipv4Addr = Ipv4Addr::new(192, 168, 137, 1);
    const THERE: Ipv4Addr = Ipv4Addr::new(192, 168, 137, 77);

    /// A PC whose answers are made up.
    struct FakePc {
        free: bool,
        own: Ipv4Addr,
        peer: Ipv4Addr,
        fails: fn(&LinkStep) -> bool,
        cancelled_at: fn(&LinkStep) -> bool,
        log: Arc<Mutex<Vec<String>>>,
        name: &'static str,
    }

    fn pcs(log: &Arc<Mutex<Vec<String>>>) -> (FakePc, FakePc) {
        let pc = |name, own, peer| FakePc {
            free: false,
            own,
            peer,
            fails: |_| false,
            cancelled_at: |_| false,
            log: Arc::clone(log),
            name,
        };
        (pc("A", HERE, THERE), pc("B", THERE, HERE))
    }

    impl Radio for FakePc {
        fn run(&self, step: LinkStep) -> Answer<'_> {
            let what = match &step {
                LinkStep::Look => "look",
                LinkStep::OpenNetwork { .. } => "open",
                LinkStep::JoinNetwork { .. } => "join",
                LinkStep::BeFound { .. } => "be found",
                LinkStep::Find { .. } => "find",
                LinkStep::Reach { .. } => "reach",
                LinkStep::Switch { .. } => "switch",
                LinkStep::Stop { finished: false } => "stop",
                LinkStep::Stop { finished: true } => "finish",
            };
            if step != LinkStep::Look {
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("{} {what}", self.name));
            }
            let answer = if (self.cancelled_at)(&step) {
                LinkAnswer::Cancelled
            } else if (self.fails)(&step) {
                LinkAnswer::Failed("no luck".into())
            } else {
                match step {
                    LinkStep::Look => LinkAnswer::Wifi {
                        free: self.free,
                        device_name: self.name.into(),
                        port: 24800,
                    },
                    LinkStep::JoinNetwork { .. } | LinkStep::Find { .. } => LinkAnswer::Linked {
                        own: self.own,
                        peer: self.peer,
                    },
                    _ => LinkAnswer::Done,
                }
            };
            Box::pin(async move { answer })
        }
    }

    fn seen(log: &Arc<Mutex<Vec<String>>>) -> String {
        log.lock().unwrap().join(", ")
    }

    #[tokio::test]
    async fn the_pc_with_free_wifi_joins_the_network_of_the_other() {
        let log = Arc::default();
        let (a, mut b) = pcs(&log);
        b.free = true;
        let link = link_up(&a, &b, |_| ()).await.unwrap();
        assert_eq!(seen(&log), "A open, B join, A reach");
        assert_eq!((link.own, *link.peer.ip(), link.dial), (HERE, THERE, true));

        let log = Arc::default();
        let (mut a, b) = pcs(&log);
        a.free = true;
        let link = link_up(&a, &b, |_| ()).await.unwrap();
        assert_eq!(seen(&log), "B open, A join, A reach");
        assert_eq!((link.own, *link.peer.ip()), (HERE, THERE));
    }

    #[tokio::test]
    async fn a_wifi_in_use_is_never_asked_to_join() {
        let log = Arc::default();
        let (mut a, mut b) = pcs(&log);
        a.fails = |step| matches!(step, LinkStep::Find { .. });
        b.fails = a.fails;
        let tries = Mutex::new(Vec::new());
        let end = link_up(&a, &b, |text| tries.lock().unwrap().push(text)).await;
        assert_eq!(end, Err(Trouble::Failed(NOT_FOUND.into())));
        assert_eq!(
            seen(&log),
            "A be found, B find, A stop, B stop, B be found, A find, A finish, B finish"
        );
        assert_eq!(tries.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn the_next_way_is_tried_and_the_first_trouble_is_shown() {
        let log = Arc::default();
        let (mut a, mut b) = pcs(&log);
        (a.free, b.free) = (true, true);
        a.fails = |step| {
            matches!(
                step,
                LinkStep::OpenNetwork { .. } | LinkStep::JoinNetwork { .. }
            )
        };
        assert!(link_up(&a, &b, |_| ()).await.is_ok());
        assert_eq!(
            seen(&log),
            "A open, A stop, B stop, B open, A join, A stop, B stop, A be found, B find, A reach"
        );

        a.fails = |step| *step != LinkStep::Look;
        b.fails = a.fails;
        let Err(Trouble::Failed(why)) = link_up(&a, &b, |_| ()).await else {
            panic!("nothing works here");
        };
        assert_eq!(why, "This PC: no luck");
    }

    #[tokio::test]
    async fn the_side_that_gets_through_the_firewall_connects() {
        let log = Arc::default();
        let (mut a, mut b) = pcs(&log);
        b.free = true;
        a.fails = |step| matches!(step, LinkStep::Reach { .. });
        let link = link_up(&a, &b, |_| ()).await.unwrap();
        assert!(!link.dial);
        assert_eq!(seen(&log), "A open, B join, A reach, B reach");

        b.fails = a.fails;
        let end = link_up(&a, &b, |_| ()).await;
        assert_eq!(end, Err(Trouble::Firewall));
        assert!(seen(&log).ends_with("A reach, B reach, A finish, B finish"));
    }

    #[tokio::test]
    async fn turning_it_off_on_the_other_pc_ends_all_tries() {
        let log = Arc::default();
        let (a, mut b) = pcs(&log);
        b.free = true;
        b.cancelled_at = |step| matches!(step, LinkStep::JoinNetwork { .. });
        assert_eq!(link_up(&a, &b, |_| ()).await, Err(Trouble::Cancelled));
        assert_eq!(seen(&log), "A open, B join, A finish, B finish");
    }

    #[tokio::test]
    async fn the_other_pc_hears_when_it_can_not_even_start() {
        for off_here in [true, false] {
            let log = Arc::default();
            let (mut a, mut b) = pcs(&log);
            let off = if off_here { &mut a } else { &mut b };
            off.fails = |step| *step == LinkStep::Look;
            let Err(Trouble::Failed(why)) = link_up(&a, &b, |_| ()).await else {
                panic!("the Wi-Fi is off");
            };
            let pc = if off_here { "This PC" } else { "The other PC" };
            assert_eq!(why, format!("{pc}: no luck"));
            assert_eq!(seen(&log), "B finish");
        }
    }

    #[test]
    fn a_pc_keeps_its_network_name_but_not_the_password() {
        let (name, password) = network_of("BIL-TUF");
        assert!(name.len() <= 32 && (8..=63).contains(&password.len()));
        assert!(password.chars().all(|c| c.is_ascii_alphanumeric()));
        let (again, other) = network_of("BIL-TUF");
        assert_eq!(name, again);
        assert_ne!(password, other);
        assert_ne!(name, network_of("USER-PC").0);
    }

    /// Takes messages and answers none of them.
    struct Silent;

    impl TransportSession for Silent {
        fn peer_id(&self) -> kvm_core::PeerId {
            kvm_core::PeerId::from_bytes([1; 32])
        }
        fn send_fast_datagram(
            &self,
            _: kvm_proto::FastDatagram,
        ) -> Result<(), kvm_proto::TransportError> {
            Ok(())
        }
        fn send_control(&self, _: ControlMessage) -> Result<(), kvm_proto::TransportError> {
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_older_version_on_the_other_pc_is_named() {
        let log = Arc::default();
        let (a, _) = pcs(&log);
        let remote = RemoteRadio::new(Arc::new(Silent));
        let end = link_up(&a, &remote, |_| ()).await;
        assert_eq!(end, Err(Trouble::Failed(OLD_VERSION.into())));
        assert_eq!(seen(&log), "", "nothing was opened");
        assert!(remote.waiting.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_lost_connection_ends_the_wait() {
        let remote = Arc::new(RemoteRadio::new(Arc::new(Silent)));
        let waiting = Arc::clone(&remote);
        let step = tokio::spawn(async move { waiting.run(LinkStep::Look).await });
        while remote.waiting.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        remote.answered(99, LinkAnswer::Done);
        remote.give_up();
        assert!(matches!(step.await.unwrap(), LinkAnswer::Failed(_)));
    }
}
