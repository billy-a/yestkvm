//! Installs and removes the drivers that make a microphone or gamepad of another PC visible to
//! programs on this one. Yest KVM ships none of them: they are downloaded from their makers when
//! the user asks, checked against a known hash, and installed after one administrator prompt.

#[cfg(target_os = "windows")]
pub mod device;
#[cfg(target_os = "windows")]
mod download;
#[cfg(target_os = "windows")]
pub mod elevated;
#[cfg(target_os = "windows")]
pub mod firewall;
#[cfg(target_os = "windows")]
mod gamepad;
#[cfg(target_os = "windows")]
mod microphone;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Driver {
    /// VB-CABLE, for the microphone of another PC.
    Microphone,
    /// ViGEmBus, for the gamepads of another PC.
    Gamepad,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum DriverState {
    #[default]
    NotInstalled,
    Installed,
    /// It is there, but programs can't use it until Windows restarts.
    NeedsRestart,
}

impl Driver {
    pub const ALL: [Self; 2] = [Self::Microphone, Self::Gamepad];

    /// Name on the command line.
    pub fn name(self) -> &'static str {
        match self {
            Self::Microphone => "microphone",
            Self::Gamepad => "gamepad",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|d| d.name() == name)
    }

    pub fn product(self) -> &'static str {
        match self {
            Self::Microphone => "VB-CABLE",
            Self::Gamepad => "ViGEmBus",
        }
    }

    pub fn state(self) -> DriverState {
        #[cfg(target_os = "windows")]
        match self {
            Self::Microphone => microphone::state(),
            Self::Gamepad => gamepad::state(),
        }
        #[cfg(not(target_os = "windows"))]
        DriverState::NotInstalled
    }

    /// Downloads and installs it. Takes a while and shows one administrator prompt.
    pub fn install(self) -> Result<String, String> {
        #[cfg(target_os = "windows")]
        {
            if self.state() != DriverState::NotInstalled {
                return Ok(self.outcome());
            }
            match self {
                Self::Microphone => microphone::install()?,
                Self::Gamepad => gamepad::install()?,
            }
            match self.state() {
                DriverState::NotInstalled => Err(format!(
                    "Windows does not show {} after the installation. Restart Windows and look again.",
                    self.product()
                )),
                _ => Ok(self.outcome()),
            }
        }
        #[cfg(not(target_os = "windows"))]
        Err("Drivers can only be installed on Windows.".into())
    }

    #[cfg(target_os = "windows")]
    fn outcome(self) -> String {
        match self.state() {
            DriverState::NeedsRestart => {
                format!(
                    "{} is installed. Restart Windows to use it.",
                    self.product()
                )
            }
            _ => format!("{} is installed.", self.product()),
        }
    }

    /// Shows one administrator prompt.
    pub fn uninstall(self) -> Result<String, String> {
        #[cfg(target_os = "windows")]
        {
            let restart = match self {
                Self::Microphone => microphone::uninstall()?,
                Self::Gamepad => gamepad::uninstall()?,
            };
            Ok(if restart {
                format!("{} was removed. Restart Windows to finish.", self.product())
            } else {
                format!("{} was removed.", self.product())
            })
        }
        #[cfg(not(target_os = "windows"))]
        Err("Drivers can only be removed on Windows.".into())
    }
}

/// Reads `https://host/path`. `progress` gets the bytes that are there and how many it will be, if
/// the server says so.
pub fn download(
    host: &str,
    path: &str,
    progress: &mut dyn FnMut(usize, Option<usize>),
) -> Result<Vec<u8>, String> {
    #[cfg(target_os = "windows")]
    {
        download::get(host, path, progress).map_err(|e| e.message())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (host, path, progress);
        Err("Only Windows is supported.".into())
    }
}

/// Whether Windows Firewall keeps other PCs from connecting to this one. `public` says that Windows
/// calls the network they are on public.
pub fn firewall_blocks_us(public: bool) -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    {
        firewall::blocks_us(public).map_err(|e| e.message())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = public;
        Err("Only Windows is supported.".into())
    }
}

/// Lets other PCs connect to this one on private networks. Asks for administrator rights and
/// waits for the answer.
pub fn allow_through_firewall() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        firewall::allow_us()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("Only Windows is supported.".into())
    }
}

/// Makes sure Windows Firewall lets in the other PC of a direct Wi-Fi link. Asks for administrator
/// rights when a rule is missing, and waits for the answer.
pub fn allow_direct_link() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        if firewall::blocks_direct_link().map_err(|e| e.message())? {
            firewall::allow_direct_link()?;
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("Only Windows is supported.".into())
    }
}

/// The part of [`Driver::install`], [`Driver::uninstall`], [`allow_through_firewall`] and
/// [`allow_direct_link`] that needs administrator rights.
/// Returns the exit code of the process it runs in.
pub fn run_elevated_part(args: &[String]) -> i32 {
    #[cfg(target_os = "windows")]
    {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let result = match args[..] {
            ["install", "microphone", file] => microphone::install_elevated(file.as_ref()),
            ["install", "gamepad", file] => gamepad::install_elevated(file.as_ref()),
            ["uninstall", "microphone"] => microphone::uninstall_elevated(),
            ["uninstall", "gamepad"] => gamepad::uninstall_elevated(),
            ["firewall"] => firewall::allow_us_elevated(),
            ["firewall-direct"] => firewall::allow_direct_link_elevated(),
            _ => return 2,
        };
        elevated::exit_code(result)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = args;
        2
    }
}
