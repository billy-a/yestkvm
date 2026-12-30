use crate::install::download_to;
use crate::signature::PrivateKey;
use crate::*;
use sha2::{Digest, Sha256};

/// A folder with a signed release, like the files on GitHub.
struct Published {
    folder: PathBuf,
    key: PrivateKey,
}

impl Published {
    fn new(name: &str, version: &str) -> Self {
        let folder =
            std::env::temp_dir().join(format!("yestkvm-update-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let this = Self {
            folder,
            key: PrivateKey::generate().unwrap(),
        };
        let setup = format!("yestkvm-{version}-windows-x86_64-setup.exe");
        this.write(&setup, b"installer");
        let hash: String = Sha256::digest(b"installer")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        this.publish(&format!(
            "{}  yestkvm-{version}-windows-x86_64.zip\n{hash}  {setup}\n",
            "0".repeat(64)
        ));
        this
    }

    fn write(&self, name: &str, data: &[u8]) {
        std::fs::write(self.folder.join(name), data).unwrap();
    }

    fn publish(&self, list: &str) {
        self.write(LIST, list.as_bytes());
        self.write(SIGNATURE, &self.key.sign(list.as_bytes()).unwrap());
    }

    fn source(&self) -> Source {
        Source::Folder(self.folder.clone())
    }

    fn check(&self, current: &str) -> Result<Option<Release>, String> {
        check_with(&self.source(), current, &self.key.public().unwrap())
    }

    fn download(&self, release: &Release) -> Result<Installer, String> {
        download_to(
            &self.source(),
            release,
            &self.folder.join("saved"),
            &mut |_, _| {},
        )
    }
}

impl Drop for Published {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

#[test]
fn only_a_newer_version_is_offered() {
    let published = Published::new("newer", "1.10.0");
    let offered = |current: &str| {
        published
            .check(current)
            .unwrap()
            .map(|r| r.version.to_string())
    };
    assert_eq!(offered("1.9.3").as_deref(), Some("1.10.0"));
    assert_eq!(offered("1.10.0-rc.2").as_deref(), Some("1.10.0"));
    assert_eq!(offered("1.10.0"), None);
    assert_eq!(offered("1.11.0-rc.1"), None);
    assert_eq!(offered("2.0.0"), None);
}

#[test]
fn a_list_that_was_changed_is_refused() {
    let published = Published::new("changed", "1.1.0");
    let list = std::fs::read_to_string(published.folder.join(LIST)).unwrap();
    published.write(LIST, list.replace("1.1.0", "1.2.0").as_bytes());
    let err = published.check("1.0.1").unwrap_err();
    assert!(err.contains("signature"), "{err}");
}

#[test]
fn a_list_signed_by_somebody_else_is_refused() {
    let published = Published::new("stranger", "1.1.0");
    let list = std::fs::read(published.folder.join(LIST)).unwrap();
    let stranger = PrivateKey::generate().unwrap();
    published.write(SIGNATURE, &stranger.sign(&list).unwrap());
    assert!(published.check("1.0.1").is_err());
    std::fs::remove_file(published.folder.join(SIGNATURE)).unwrap();
    assert!(published.check("1.0.1").is_err());
}

#[test]
fn releases_without_this_installer_are_not_offered() {
    let published = Published::new("msi", "1.1.0");
    published.publish(&format!(
        "{}  yestkvm-9.0.0-windows-x86_64.msi\n",
        "a".repeat(64)
    ));
    assert_eq!(published.check("1.0.1"), Ok(None));
}

#[test]
fn only_the_installer_from_the_list_is_kept() {
    let published = Published::new("installer", "1.1.0");
    let release = published.check("1.0.1").unwrap().unwrap();
    let installer = published.download(&release).unwrap();
    let saved = installer.path().to_path_buf();
    assert_eq!(std::fs::read(&saved).unwrap(), b"installer");
    assert!(
        std::fs::write(&saved, b"other").is_err(),
        "nobody can change it now"
    );
    assert!(std::fs::remove_file(&saved).is_err());
    drop(installer);

    published.write("yestkvm-1.1.0-windows-x86_64-setup.exe", b"virus");
    let err = published.download(&release).unwrap_err();
    assert!(err.contains("not the expected one"), "{err}");
    assert!(!saved.exists());
}

#[test]
fn lists_of_sha256sum_are_understood() {
    let hash = "0f".repeat(32);
    let line = |rest: &str| find_installer(&format!("{hash}{rest}"));
    let name = "yestkvm-1.1.0-windows-x86_64-setup.exe";
    let expected = Some(Release {
        version: Version::new(1, 1, 0),
        sha256: [0x0f; 32],
    });
    assert_eq!(line(&format!("  {name}\n")), expected);
    assert_eq!(line(&format!(" *{name}\r\n")), expected);
    assert_eq!(line("  yestkvm-x-windows-x86_64-setup.exe"), None);
    assert_eq!(find_installer(&format!("1234  {name}")), None);
    assert_eq!(find_installer(&format!("{}  {name}", "é".repeat(32))), None);
    assert_eq!(find_installer(""), None);
}

/// The release that is public now, over the internet.
#[test]
#[ignore = "needs the internet"]
fn the_public_release_can_be_read() {
    let list = Source::GitHub.latest(LIST).unwrap();
    println!("{}", String::from_utf8_lossy(&list));
    assert!(check(&Source::GitHub, "999.0.0").unwrap().is_none());

    // A file as large as the installer, through the servers that GitHub sends it from.
    let place = "download/v1.0.1";
    let list = Source::GitHub.read(LIST, place, &mut |_, _| {}).unwrap();
    let list = String::from_utf8(list).unwrap();
    let file = "yestkvm-1.0.1-windows-x86_64.zip";
    let hash = list.lines().find_map(|l| l.strip_suffix(file)).unwrap();
    let mut last = (0, None);
    let data = Source::GitHub.read(file, place, &mut |have, all| {
        assert!(have >= last.0);
        last = (have, all);
    });
    let data = data.unwrap();
    assert_eq!(last, (data.len(), Some(data.len())));
    assert_eq!(Some(Sha256::digest(&data).into()), parse_hash(hash.trim()));
}
