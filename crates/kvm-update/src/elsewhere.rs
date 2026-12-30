//! Only Windows has an installer, so elsewhere a newer version is never found.

use crate::{Release, Source};

#[derive(Debug)]
pub struct Installer;

impl Installer {
    pub fn start(&self) -> Result<(), String> {
        Err("Yest KVM can only update itself on Windows.".into())
    }
}

pub fn clean_up() {}

pub fn installed_here() -> bool {
    false
}

pub fn download(
    _source: &Source,
    _release: &Release,
    _progress: &mut dyn FnMut(usize, Option<usize>),
) -> Result<Installer, String> {
    Installer.start().map(|()| Installer)
}
