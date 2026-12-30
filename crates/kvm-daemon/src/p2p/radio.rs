//! Does the steps of [`super::setup`] with the Wi-Fi card of this PC.

use super::is_p2p_ip;
use super::setup::{Answer, Radio};
use kvm_proto::{LinkAnswer, LinkStep};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;
use tokio::net::TcpSocket;

/// The Wi-Fi of this PC, and what is open on it for a direct link.
pub struct WifiRadio {
    /// Where this PC listens for the other one.
    port: u16,
    #[cfg(target_os = "windows")]
    open: std::sync::Arc<card::Open>,
}

impl WifiRadio {
    pub fn new(port: u16) -> Self {
        Self {
            port,
            #[cfg(target_os = "windows")]
            open: std::sync::Arc::default(),
        }
    }

    #[cfg(not(target_os = "windows"))]
    async fn on_the_card(&self, _step: LinkStep) -> LinkAnswer {
        LinkAnswer::Failed(format!("Port {}: only Windows is supported.", self.port))
    }

    #[cfg(target_os = "windows")]
    async fn on_the_card(&self, step: LinkStep) -> LinkAnswer {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (open, port) = (std::sync::Arc::clone(&self.open), self.port);
        // Its own thread, because Windows can keep one waiting for long, and a runtime that shuts
        // down waits for its threads.
        let started = std::thread::Builder::new()
            .name("yestkvm-direct-wifi".into())
            .spawn(move || {
                let _mta = super::enter_thread_mta();
                let _ = tx.send(open.run(step, port));
            });
        match started {
            Ok(_) => rx
                .await
                .unwrap_or_else(|_| LinkAnswer::Failed("Windows did not answer.".into())),
            Err(err) => LinkAnswer::Failed(err.to_string()),
        }
    }
}

impl Radio for WifiRadio {
    fn run(&self, step: LinkStep) -> Answer<'_> {
        Box::pin(async move {
            match step {
                LinkStep::Reach { from, to } => reach(from, to).await,
                step => self.on_the_card(step).await,
            }
        })
    }
}

#[cfg(target_os = "windows")]
impl Drop for WifiRadio {
    fn drop(&mut self) {
        self.open.close();
    }
}

/// Connects to the other PC over the new link and hangs up. The first tries can fail, because
/// Windows needs a moment for a new network.
async fn reach(from: Ipv4Addr, to: SocketAddrV4) -> LinkAnswer {
    if !is_p2p_ip(IpAddr::V4(*to.ip())) {
        return LinkAnswer::Failed(format!("{} is not on a direct link.", to.ip()));
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let connect = async {
            let socket = TcpSocket::new_v4()?;
            socket.bind(SocketAddr::new(from.into(), 0))?;
            socket.connect(to.into()).await
        };
        let why = match tokio::time::timeout(Duration::from_millis(1500), connect).await {
            Ok(Ok(_)) => return LinkAnswer::Done,
            Ok(Err(err)) => err.to_string(),
            Err(_) => "no answer".into(),
        };
        if tokio::time::Instant::now() >= deadline {
            return LinkAnswer::Failed(format!("{to}: {why}"));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[cfg(target_os = "windows")]
pub(super) mod card {
    use super::super::{pairing, wlan};
    use kvm_proto::{LinkAnswer, LinkStep};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard, Weak};
    use std::time::{Duration, Instant};
    use windows::Devices::WiFiDirect::{
        WiFiDirectAdvertisementListenStateDiscoverability as Discoverability,
        WiFiDirectAdvertisementPublisher as Publisher,
        WiFiDirectAdvertisementPublisherStatus as Status, WiFiDirectConfigurationMethod,
        WiFiDirectConnectionListener as Listener, WiFiDirectConnectionRequest as Request,
        WiFiDirectConnectionRequestedEventArgs, WiFiDirectDevice,
    };
    use windows::Foundation::TypedEventHandler;
    use windows::Security::Credentials::PasswordCredential;
    use windows::core::{HSTRING, Ref, Result as WinResult};

    /// How long this PC can be found in each way before it changes over.
    const SHOW_EACH: Duration = Duration::from_secs(12);
    const SHOW_FOR: Duration = Duration::from_secs(40);

    /// What the last step left open. Closing it brings the Wi-Fi back to how it was.
    #[derive(Default)]
    pub struct Open(Mutex<Parts>);

    #[derive(Default)]
    pub struct Parts {
        /// Set when the step these belong to is over.
        ended: Arc<AtomicBool>,
        publisher: Option<Publisher>,
        listener: Option<(Listener, i64)>,
        devices: Vec<WiFiDirectDevice>,
        joined: Option<wlan::Joined>,
    }

    /// What this PC shows on the air.
    #[derive(Clone, Copy, Debug)]
    enum Show<'a> {
        /// A network that others join with a password. A Wi-Fi Direct search does not see it.
        Network { name: &'a str, password: &'a str },
        /// A Wi-Fi Direct group. Some cards only find these.
        Group,
        /// A PC without a group. Other cards only find these.
        Waiting,
    }

    impl Open {
        fn parts(&self) -> MutexGuard<'_, Parts> {
            self.0.lock().expect("direct Wi-Fi parts")
        }

        pub fn run(self: &Arc<Self>, step: LinkStep, port: u16) -> LinkAnswer {
            let done = match step {
                LinkStep::Look => wlan::has_free_card().map(|free| LinkAnswer::Wifi {
                    free,
                    device_name: std::env::var("COMPUTERNAME").unwrap_or_default(),
                    port,
                }),
                LinkStep::OpenNetwork { name, password } => self
                    .open_network(&name, &password)
                    .map(|()| LinkAnswer::Done),
                LinkStep::JoinNetwork { name, password } => self.join(&name, &password),
                LinkStep::BeFound { pin } => self.be_found(pin).map(|()| LinkAnswer::Done),
                LinkStep::Find { device_name, pin } => self.find(&device_name, &pin),
                LinkStep::Stop { .. } => {
                    self.close();
                    Ok(LinkAnswer::Done)
                }
                LinkStep::Reach { .. } | LinkStep::Switch { .. } => {
                    Err("Not a step for the Wi-Fi card.".into())
                }
            };
            done.unwrap_or_else(LinkAnswer::Failed)
        }

        pub fn close(&self) {
            let parts = std::mem::take(&mut *self.parts());
            parts.ended.store(true, Ordering::Release);
            if let Some((listener, token)) = parts.listener {
                let _ = listener.RemoveConnectionRequested(token);
            }
            for device in parts.devices {
                let _ = device.Close();
            }
            if let Some(publisher) = parts.publisher {
                let _ = publisher.Stop();
            }
            if let Some(joined) = parts.joined {
                joined.leave();
            }
        }

        /// Closes what is open. The flag that comes back is set when that happens again.
        fn start_over(&self) -> Arc<AtomicBool> {
            self.close();
            Arc::clone(&self.parts().ended)
        }

        /// Changes the open parts, unless the step they are for is over.
        fn keep(&self, ended: &Arc<AtomicBool>, change: impl FnOnce(&mut Parts)) -> bool {
            let mut parts = self.parts();
            let current = Arc::ptr_eq(&parts.ended, ended);
            if current {
                change(&mut parts);
            }
            current
        }

        fn keep_device(&self, ended: &Arc<AtomicBool>, device: WiFiDirectDevice) {
            let spare = device.clone();
            if !self.keep(ended, |parts| parts.devices.push(device)) {
                let _ = spare.Close();
            }
        }

        fn open_network(self: &Arc<Self>, name: &str, password: &str) -> Result<(), String> {
            let ended = self.start_over();
            // Who knows the password still has to be let in.
            self.answer_requests(&ended, |request, _| {
                WiFiDirectDevice::FromIdAsync(&request.DeviceInformation()?.Id()?)?.join()
            })?;
            self.show(&ended, Show::Network { name, password })
        }

        fn join(&self, name: &str, password: &str) -> Result<LinkAnswer, String> {
            let ended = self.start_over();
            let joined = wlan::join(name, password, &ended)?;
            let (own, peer) = (joined.own, joined.host);
            let mut joined = Some(joined);
            if !self.keep(&ended, |parts| parts.joined = joined.take()) {
                if let Some(joined) = joined {
                    joined.leave();
                }
                return Err("Stopped.".into());
            }
            Ok(LinkAnswer::Linked { own, peer })
        }

        /// Changes between the two ways to be found until the other PC asks to connect.
        fn be_found(self: &Arc<Self>, pin: String) -> Result<(), String> {
            let ended = self.start_over();
            let asked = Arc::new(AtomicBool::new(false));
            let was_asked = Arc::clone(&asked);
            self.answer_requests(&ended, move |request, ended| {
                asked.store(true, Ordering::Release);
                pairing::accept(&request.DeviceInformation()?, &pin, ended)
            })?;
            self.show(&ended, Show::Group)?;
            let open = Arc::downgrade(self);
            let alternate = move || {
                let _mta = super::super::enter_thread_mta();
                let start = Instant::now();
                for show in [Show::Waiting, Show::Group].into_iter().cycle() {
                    let next = Instant::now() + SHOW_EACH;
                    while Instant::now() < next {
                        if ended.load(Ordering::Acquire) || was_asked.load(Ordering::Acquire) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    let Some(open) = open.upgrade() else { return };
                    if start.elapsed() > SHOW_FOR {
                        return;
                    }
                    if let Err(why) = open.show(&ended, show) {
                        tracing::warn!(?show, why, "can't be found this way");
                    }
                }
            };
            std::thread::Builder::new()
                .name("yestkvm-be-found".into())
                .spawn(alternate)
                .map_err(|e| e.to_string())?;
            Ok(())
        }

        fn find(&self, device_name: &str, pin: &str) -> Result<LinkAnswer, String> {
            let ended = self.start_over();
            let (device, own, peer) = pairing::find(device_name, pin, &ended)?;
            self.keep_device(&ended, device);
            Ok(LinkAnswer::Linked { own, peer })
        }

        /// Calls `accept` for every PC that wants to connect and keeps the connection.
        fn answer_requests(
            self: &Arc<Self>,
            ended: &Arc<AtomicBool>,
            accept: impl Fn(&Request, &AtomicBool) -> WinResult<WiFiDirectDevice>
            + Send
            + Sync
            + 'static,
        ) -> Result<(), String> {
            let accept = Arc::new(accept);
            let (open, flag): (Weak<Self>, _) = (Arc::downgrade(self), Arc::clone(ended));
            let subscribe = || {
                let listener = Listener::new()?;
                let token = listener.ConnectionRequested(&TypedEventHandler::new(
                    move |_: Ref<Listener>, args: Ref<WiFiDirectConnectionRequestedEventArgs>| {
                        let Some(args) = args.as_ref() else {
                            return Ok(());
                        };
                        let request = args.GetConnectionRequest()?;
                        let (accept, open, flag) =
                            (Arc::clone(&accept), open.clone(), Arc::clone(&flag));
                        std::thread::spawn(move || {
                            let _mta = super::super::enter_thread_mta();
                            match accept(&request, &flag) {
                                Ok(device) => {
                                    tracing::info!("a device connected over direct Wi-Fi");
                                    if let Some(open) = open.upgrade() {
                                        open.keep_device(&flag, device);
                                    }
                                }
                                Err(err) => {
                                    tracing::warn!(%err, "a direct Wi-Fi connection failed");
                                }
                            }
                        });
                        Ok(())
                    },
                ))?;
                WinResult::Ok((listener, token))
            };
            let listener = subscribe().map_err(|e| describe("listen for Wi-Fi Direct", &e))?;
            self.keep(ended, |parts| parts.listener = Some(listener));
            Ok(())
        }

        /// Changes what this PC shows on the air.
        fn show(&self, ended: &Arc<AtomicBool>, show: Show<'_>) -> Result<(), String> {
            let mut before = None;
            self.keep(ended, |parts| before = parts.publisher.take());
            if let Some(before) = before {
                let _ = before.Stop();
                std::thread::sleep(Duration::from_millis(300));
            }
            // Windows can refuse the first one shortly after another one was stopped.
            let publisher = start(show, ended).or_else(|why| {
                tracing::info!(why, "trying direct Wi-Fi once more");
                std::thread::sleep(Duration::from_millis(700));
                start(show, ended)
            })?;
            let spare = publisher.clone();
            if !self.keep(ended, |parts| parts.publisher = Some(publisher)) {
                let _ = spare.Stop();
                return Err("Stopped.".into());
            }
            Ok(())
        }
    }

    fn describe(what: &str, err: &windows::core::Error) -> String {
        format!("Windows could not {what} ({}).", err.message().trim())
    }

    fn start(show: Show<'_>, ended: &AtomicBool) -> Result<Publisher, String> {
        let publisher = prepare(show).map_err(|e| describe("set up direct Wi-Fi", &e))?;
        publisher
            .Start()
            .map_err(|e| describe("start direct Wi-Fi", &e))?;
        let deadline = Instant::now() + Duration::from_secs(3);
        let why = loop {
            if ended.load(Ordering::Acquire) {
                break "Stopped.";
            }
            match publisher.Status() {
                Ok(Status::Started) => return Ok(publisher),
                Ok(Status::Aborted) => {
                    break "Windows did not allow a second Wi-Fi network. Turn off Mobile hotspot if \
                           it is on.";
                }
                _ if Instant::now() >= deadline => break "Direct Wi-Fi did not start in time.",
                _ => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        let _ = publisher.Stop();
        Err(why.into())
    }

    fn prepare(show: Show<'_>) -> WinResult<Publisher> {
        let publisher = Publisher::new()?;
        let shown = publisher.Advertisement()?;
        shown.SetIsAutonomousGroupOwnerEnabled(!matches!(show, Show::Waiting))?;
        let legacy = shown.LegacySettings()?;
        if let Show::Network { name, password } = show {
            // Being found by a search would only take time away from the card's own network.
            shown.SetListenStateDiscoverability(Discoverability::None)?;
            legacy.SetIsEnabled(true)?;
            legacy.SetSsid(&HSTRING::from(name))?;
            let credential = PasswordCredential::new()?;
            credential.SetPassword(&HSTRING::from(password))?;
            legacy.SetPassphrase(&credential)?;
        } else {
            shown.SetListenStateDiscoverability(Discoverability::Intensive)?;
            legacy.SetIsEnabled(false)?;
            let methods = shown.SupportedConfigurationMethods()?;
            methods.Clear()?;
            for method in [
                WiFiDirectConfigurationMethod::PushButton,
                WiFiDirectConfigurationMethod::ProvidePin,
                WiFiDirectConfigurationMethod::DisplayPin,
            ] {
                methods.Append(method)?;
            }
        }
        Ok(publisher)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_addresses_of_a_direct_link_are_tried() {
        let from = Ipv4Addr::LOCALHOST;
        let elsewhere = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 80);
        assert!(matches!(
            reach(from, elsewhere).await,
            LinkAnswer::Failed(why) if why.contains("not on a direct link")
        ));
    }

    /// `cargo test -p kvm-daemon --lib -- --ignored --nocapture opens_a_network`
    #[tokio::test]
    #[ignore = "opens a Wi-Fi network on this PC for a few seconds"]
    async fn opens_a_network_and_closes_it() {
        let radio = WifiRadio::new(24800);
        println!("{:?}", radio.run(LinkStep::Look).await);
        for _ in 0..2 {
            let start = std::time::Instant::now();
            let open = LinkStep::OpenNetwork {
                name: "DIRECT-test-YestKVM".into(),
                password: "only-for-this-test".into(),
            };
            assert_eq!(radio.run(open).await, LinkAnswer::Done);
            println!("open after {:?}", start.elapsed());
            tokio::time::sleep(Duration::from_secs(2)).await;
            let stop = LinkStep::Stop { finished: true };
            assert_eq!(radio.run(stop).await, LinkAnswer::Done);
        }
    }
}
