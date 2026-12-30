//! Looks for a newer version once a day, says so in the window and next to the clock, and installs
//! it when the user asks for it.

use crate::{SettingsWindow, UiCache, UpdateState, VERSION, prefs, set_settings_banner};
use kvm_update::{Release, Source};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The app and the network come first.
const FIRST: Duration = Duration::from_secs(30);
const EVERY: Duration = Duration::from_secs(24 * 60 * 60);
const AFTER_A_FAILURE: Duration = Duration::from_secs(60 * 60);

const WANTED: &str = "check_for_updates";
/// The version whose notice the user closed.
const HIDDEN: &str = "hidden_update";
/// The version that Windows already showed a notification for.
const ANNOUNCED: &str = "announced_update";

enum Ask {
    Check,
    Install,
}

/// A newer version, for the icon next to the clock.
pub struct News {
    pub version: String,
    /// Not shown before.
    pub is_new: bool,
}

/// Talks to the thread that does the work.
#[derive(Clone)]
pub struct Updates {
    asks: flume::Sender<Ask>,
    news: flume::Receiver<News>,
}

impl Updates {
    pub fn start(settings: slint::Weak<SettingsWindow>, cache: Arc<Mutex<UiCache>>) -> Self {
        let (asks, asked) = flume::unbounded();
        let (tell, news) = flume::unbounded();
        let worker = Worker {
            settings,
            cache,
            asked,
            tell,
            source: Source::from_environment(),
            found: None,
        };
        std::thread::Builder::new()
            .name("yestkvm-updates".into())
            .spawn(move || worker.run())
            .expect("spawn update thread");
        Self { asks, news }
    }

    pub fn check(&self) {
        let _ = self.asks.send(Ask::Check);
    }

    pub fn install(&self) {
        let _ = self.asks.send(Ask::Install);
    }

    pub fn news(&self) -> Option<News> {
        self.news.try_iter().last()
    }
}

/// Whether to look once a day.
pub fn wanted() -> bool {
    prefs::get(WANTED).is_none_or(|wanted| wanted != false)
}

pub fn set_wanted(wanted: bool) {
    save(WANTED, wanted);
}

/// Doesn't show the notice of `version` again.
pub fn hide(version: &str) {
    save(HIDDEN, version);
}

fn save(name: &str, value: impl Into<serde_json::Value>) {
    if let Err(err) = prefs::set(name, value) {
        tracing::warn!(%err, name, "could not save the setting");
    }
}

fn percent(have: usize, all: Option<usize>) -> i32 {
    match all {
        Some(all) if all > 0 => (have.saturating_mul(100) / all).min(100) as i32,
        _ => 0,
    }
}

struct Worker {
    settings: slint::Weak<SettingsWindow>,
    cache: Arc<Mutex<UiCache>>,
    asked: flume::Receiver<Ask>,
    tell: flume::Sender<News>,
    source: Source,
    found: Option<Release>,
}

impl Worker {
    fn run(mut self) {
        let mut next = Instant::now() + FIRST;
        loop {
            match self.asked.recv_deadline(next) {
                Ok(Ask::Install) => {
                    if self.install() {
                        return;
                    }
                }
                Ok(Ask::Check) => next = Instant::now() + self.check(true),
                Err(flume::RecvTimeoutError::Timeout) => {
                    kvm_update::clean_up();
                    next = Instant::now() + if wanted() { self.check(false) } else { EVERY };
                }
                Err(flume::RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// Returns how long to wait for the next one.
    fn check(&mut self, by_hand: bool) -> Duration {
        let _ = self
            .settings
            .upgrade_in_event_loop(|s| s.set_update_checking(true));
        let result = kvm_update::check(&self.source, VERSION);
        let _ = self
            .settings
            .upgrade_in_event_loop(|s| s.set_update_checking(false));
        let release = match result {
            Ok(release) => release,
            Err(err) => {
                tracing::info!(%err, "could not look for a newer version");
                if by_hand {
                    self.say(format!("Could not look for updates: {err}"), true);
                }
                return AFTER_A_FAILURE;
            }
        };
        if release.is_none() {
            tracing::info!(from = %self.source, "no newer version");
        }
        if release.is_none() && by_hand {
            self.say(format!("Yest KVM {VERSION} is the latest version."), false);
        }
        self.found = release;
        self.show("", 0, "");
        if let Some(release) = &self.found {
            let version = release.version.to_string();
            tracing::info!(version, "a newer version is available");
            let is = |name| prefs::get(name).is_some_and(|saved| saved == version.as_str());
            let hidden = is(HIDDEN) && !by_hand;
            let _ = self.settings.upgrade_in_event_loop(move |s| {
                s.set_update_hidden(hidden);
                if by_hand {
                    s.invoke_scroll_to_top();
                }
            });
            // Whoever asked is looking at the window.
            let is_new = !is(ANNOUNCED) && !by_hand;
            save(ANNOUNCED, version.as_str());
            let _ = self.tell.send(News { version, is_new });
        }
        EVERY
    }

    /// Whether the installer is running and Yest KVM quits.
    fn install(&self) -> bool {
        let Some(release) = &self.found else {
            return false;
        };
        self.show("downloading", 0, "");
        let mut shown = 0;
        let result = kvm_update::download(&self.source, release, &mut |have, all| {
            let now = percent(have, all);
            if now != shown {
                shown = now;
                self.show("downloading", now, "");
            }
        })
        .and_then(|installer| installer.start().map(|()| installer));
        match result {
            Ok(installer) => {
                tracing::info!(version = %release.version, "installing the newer version");
                self.show("installing", 100, "");
                // Nobody may change the file until this process has ended.
                std::mem::forget(installer);
                let _ = slint::quit_event_loop();
                true
            }
            Err(err) => {
                tracing::warn!(%err, "the update failed");
                self.show("", 0, &err);
                false
            }
        }
    }

    fn show(&self, step: &str, percent: i32, error: &str) {
        let state = UpdateState {
            version: self
                .found
                .as_ref()
                .map(|release| release.version.to_string())
                .unwrap_or_default()
                .into(),
            current: VERSION.into(),
            page: self
                .found
                .as_ref()
                .map(Release::page)
                .unwrap_or_default()
                .into(),
            step: step.into(),
            percent,
            error: error.into(),
        };
        let _ = self
            .settings
            .upgrade_in_event_loop(move |s| s.set_update(state));
    }

    fn say(&self, text: String, is_error: bool) {
        let result = text.clone();
        let _ = self
            .settings
            .upgrade_in_event_loop(move |s| s.set_update_result(result.into()));
        set_settings_banner(&self.settings, &self.cache, text, is_error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_stays_between_0_and_100() {
        assert_eq!(percent(0, Some(8_000_000)), 0);
        assert_eq!(percent(4_000_000, Some(8_000_000)), 50);
        assert_eq!(percent(8_000_001, Some(8_000_000)), 100);
        assert_eq!(percent(5, None), 0);
        assert_eq!(percent(5, Some(0)), 0);
    }
}
