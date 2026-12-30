use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Which way the shared clipboard works, seen from this PC.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClipboardDirection {
    #[default]
    Both,
    /// What is copied here goes to the other PC, nothing comes back.
    Send,
    /// What is copied on the other PC comes here, nothing is sent.
    Receive,
}

impl ClipboardDirection {
    pub const fn sends(self) -> bool {
        matches!(self, Self::Both | Self::Send)
    }

    pub const fn receives(self) -> bool {
        matches!(self, Self::Both | Self::Receive)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Both => "both",
            Self::Send => "send",
            Self::Receive => "receive",
        }
    }
}

impl FromStr for ClipboardDirection {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "both" => Ok(Self::Both),
            "send" => Ok(Self::Send),
            "receive" => Ok(Self::Receive),
            other => Err(format!("unknown clipboard direction: {other}")),
        }
    }
}

/// Settings a user can change while the daemon runs. Missing fields in a saved file get their
/// default.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    pub clipboard_direction: ClipboardDirection,
    pub clipboard_text: bool,
    pub clipboard_images: bool,
    pub clipboard_files: bool,
    /// Play the sound of the other PC here.
    pub play_peer_sound: bool,
    /// Let programs on the other PC use the microphone of this one.
    pub send_microphone: bool,
    /// Let games on the other PC use the gamepads of this one.
    pub send_gamepad: bool,
    /// Connect to the last PC when Yest KVM starts.
    pub connect_on_start: bool,
    /// Connected PCs don't go to sleep while this one is used.
    pub keep_awake: bool,
    /// Use HEVC for apps shown on another PC when both PCs can.
    pub hevc: bool,
    /// Moves the mouse and keyboard to the other PC and back.
    pub switch_hotkey: Option<Hotkey>,
    /// Turns the cursor lock on and off.
    pub lock_hotkey: Option<Hotkey>,
    /// How large apps of the other PC look here, as a Windows display scale in percent. `None`
    /// is like everything else on the screen.
    pub app_size: Option<u32>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            clipboard_direction: ClipboardDirection::Both,
            clipboard_text: true,
            clipboard_images: true,
            clipboard_files: true,
            play_peer_sound: false,
            send_microphone: false,
            send_gamepad: false,
            connect_on_start: true,
            keep_awake: false,
            hevc: true,
            switch_hotkey: None,
            lock_hotkey: None,
            app_size: None,
        }
    }
}

impl Options {
    /// Names [`Options::set`] takes, as used on the command line.
    pub const NAMES: [&'static str; 13] = [
        "clipboard-direction",
        "clipboard-text",
        "clipboard-images",
        "clipboard-files",
        "peer-sound",
        "send-microphone",
        "send-gamepad",
        "connect-on-start",
        "keep-awake",
        "hevc",
        "switch-hotkey",
        "lock-hotkey",
        "app-size",
    ];

    /// Changes one option by name. The error is meant for the user.
    pub fn set(&mut self, name: &str, value: &str) -> Result<(), String> {
        let on_off = || match value.trim().to_ascii_lowercase().as_str() {
            "on" | "true" | "1" => Ok(true),
            "off" | "false" | "0" => Ok(false),
            _ => Err(format!("{name} is either on or off.")),
        };
        let hotkey = || match value.trim() {
            "" | "off" | "none" => Ok(None),
            keys => keys.parse().map(Some),
        };
        let percent = || match value.trim().trim_end_matches('%').parse() {
            _ if value.trim().eq_ignore_ascii_case("auto") => Ok(None),
            Ok(percent @ 100..=300) => Ok(Some(percent)),
            _ => Err(format!("{name} is auto or 100 to 300 percent.")),
        };
        let mut new = *self;
        match name {
            "clipboard-direction" => new.clipboard_direction = value.parse()?,
            "clipboard-text" => new.clipboard_text = on_off()?,
            "clipboard-images" => new.clipboard_images = on_off()?,
            "clipboard-files" => new.clipboard_files = on_off()?,
            "peer-sound" => new.play_peer_sound = on_off()?,
            "send-microphone" => new.send_microphone = on_off()?,
            "send-gamepad" => new.send_gamepad = on_off()?,
            "connect-on-start" => new.connect_on_start = on_off()?,
            "keep-awake" => new.keep_awake = on_off()?,
            "hevc" => new.hevc = on_off()?,
            "switch-hotkey" => new.switch_hotkey = hotkey()?,
            "lock-hotkey" => new.lock_hotkey = hotkey()?,
            "app-size" => new.app_size = percent()?,
            _ => return Err(format!("Unknown option \"{name}\".")),
        }
        if new.switch_hotkey.is_some() && new.switch_hotkey == new.lock_hotkey {
            return Err("Both shortcuts use the same keys.".into());
        }
        *self = new;
        Ok(())
    }

    /// The value of one option, written the way [`Options::set`] reads it.
    pub fn get(&self, name: &str) -> Option<String> {
        let on_off = |on| if on { "on" } else { "off" }.to_string();
        let hotkey = |key: Option<Hotkey>| key.map_or_else(|| "off".into(), String::from);
        Some(match name {
            "clipboard-direction" => self.clipboard_direction.as_str().into(),
            "clipboard-text" => on_off(self.clipboard_text),
            "clipboard-images" => on_off(self.clipboard_images),
            "clipboard-files" => on_off(self.clipboard_files),
            "peer-sound" => on_off(self.play_peer_sound),
            "send-microphone" => on_off(self.send_microphone),
            "send-gamepad" => on_off(self.send_gamepad),
            "connect-on-start" => on_off(self.connect_on_start),
            "keep-awake" => on_off(self.keep_awake),
            "hevc" => on_off(self.hevc),
            "switch-hotkey" => hotkey(self.switch_hotkey),
            "lock-hotkey" => hotkey(self.lock_hotkey),
            "app-size" => self
                .app_size
                .map_or_else(|| "auto".into(), |p| p.to_string()),
            _ => return None,
        })
    }
}

/// A key with the modifiers that must be held, written like `Ctrl+Alt+S`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Hotkey {
    mods: u8,
    vk: u16,
}

impl Hotkey {
    pub const CTRL: u8 = 1;
    pub const ALT: u8 = 2;
    pub const SHIFT: u8 = 4;
    pub const WIN: u8 = 8;

    const MOD_NAMES: [(u8, &'static str); 4] = [
        (Self::CTRL, "Ctrl"),
        (Self::ALT, "Alt"),
        (Self::SHIFT, "Shift"),
        (Self::WIN, "Win"),
    ];

    const NAMED_KEYS: [(u16, &'static str); 15] = [
        (0x13, "Pause"),
        (0x20, "Space"),
        (0x21, "PageUp"),
        (0x22, "PageDown"),
        (0x23, "End"),
        (0x24, "Home"),
        (0x25, "Left"),
        (0x26, "Up"),
        (0x27, "Right"),
        (0x28, "Down"),
        (0x2D, "Insert"),
        (0xC0, "`"),
        (0xBC, ","),
        (0xBE, "."),
        (0xBF, "/"),
    ];

    /// Both values in one integer that is never 0, so a keyboard hook can read it without a lock.
    pub const fn packed(self) -> u32 {
        (self.mods as u32) << 16 | self.vk as u32
    }

    /// Modifier bit of a Win32 virtual key, 0 for any other key.
    pub const fn modifier_bit(vk: u32) -> u8 {
        match vk {
            0x11 | 0xA2 | 0xA3 => Self::CTRL,
            0x12 | 0xA4 | 0xA5 => Self::ALT,
            0x10 | 0xA0 | 0xA1 => Self::SHIFT,
            0x5B | 0x5C => Self::WIN,
            _ => 0,
        }
    }

    fn key_code(name: &str) -> Option<u16> {
        let mut chars = name.chars();
        if let (Some(c), None) = (chars.next(), chars.next())
            && c.is_ascii_alphanumeric()
        {
            return Some(c.to_ascii_uppercase() as u16);
        }
        if let Some(n) = name
            .strip_prefix(['F', 'f'])
            .and_then(|n| n.parse::<u16>().ok())
        {
            return (1..=24).contains(&n).then_some(0x6F + n);
        }
        Self::NAMED_KEYS
            .iter()
            .find(|(_, n)| n.eq_ignore_ascii_case(name))
            .map(|(vk, _)| *vk)
    }

    fn key_name(vk: u16) -> String {
        match vk {
            0x30..=0x39 | 0x41..=0x5A => char::from(vk as u8).to_string(),
            0x70..=0x87 => format!("F{}", vk - 0x6F),
            _ => Self::NAMED_KEYS
                .iter()
                .find(|(k, _)| *k == vk)
                .map_or_else(|| format!("0x{vk:02X}"), |(_, n)| (*n).to_string()),
        }
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (bit, name) in Self::MOD_NAMES {
            if self.mods & bit != 0 {
                write!(f, "{name}+")?;
            }
        }
        f.write_str(&Self::key_name(self.vk))
    }
}

impl From<Hotkey> for String {
    fn from(key: Hotkey) -> Self {
        key.to_string()
    }
}

impl TryFrom<String> for Hotkey {
    type Error = String;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl FromStr for Hotkey {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut mods = 0;
        let mut key = None;
        for part in s.split('+').map(str::trim) {
            let bit = match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => Self::CTRL,
                "alt" => Self::ALT,
                "shift" => Self::SHIFT,
                "win" | "windows" => Self::WIN,
                _ => 0,
            };
            if bit != 0 {
                mods |= bit;
                continue;
            }
            let vk = Self::key_code(part).ok_or_else(|| format!("Unknown key \"{part}\"."))?;
            if key.replace(vk).is_some() {
                return Err("Use one key plus Ctrl, Alt, Shift or Win.".into());
            }
        }
        let vk = key.ok_or("Add a key, for example Ctrl+Alt+S.")?;
        let types_text = !matches!(vk, 0x13 | 0x70..=0x87);
        if types_text && mods & !Self::SHIFT == 0 {
            return Err("Add Ctrl, Alt or Win so the key still works for typing.".into());
        }
        Ok(Self { mods, vk })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkeys_read_back_as_written() {
        for text in [
            "Ctrl+Alt+S",
            "Pause",
            "Ctrl+Shift+F12",
            "Win+`",
            "Ctrl+Alt+Right",
        ] {
            assert_eq!(text.parse::<Hotkey>().unwrap().to_string(), text);
        }
        let key: Hotkey = " alt + CTRL + s ".parse().unwrap();
        assert_eq!(key.to_string(), "Ctrl+Alt+S");
        assert_eq!(key.packed(), 0x0003_0053);
    }

    #[test]
    fn hotkeys_that_would_break_typing_are_refused() {
        for text in [
            "",
            "S",
            "Shift+S",
            "Ctrl+Alt",
            "Ctrl+A+B",
            "Ctrl+Nope",
            "F25",
        ] {
            assert!(text.parse::<Hotkey>().is_err(), "{text}");
        }
    }

    #[test]
    fn every_option_can_be_changed_by_name_and_read_back() {
        let mut options = Options::default();
        for name in Options::NAMES {
            let value = match name {
                "clipboard-direction" => "receive",
                "switch-hotkey" => "Ctrl+Alt+S",
                "lock-hotkey" => "Pause",
                "app-size" => "175",
                "peer-sound" | "send-microphone" | "send-gamepad" | "keep-awake" => "on",
                _ => "off",
            };
            assert_ne!(options.get(name).as_deref(), Some(value), "{name}");
            options.set(name, value).unwrap();
            assert_eq!(options.get(name).as_deref(), Some(value), "{name}");
        }
        let before = options;
        assert!(options.set("lock-hotkey", "ctrl+alt+s").is_err());
        assert!(options.set("clipboard-files", "maybe").is_err());
        assert!(options.set("nope", "on").is_err());
        assert!(options.set("app-size", "50").is_err());
        assert_eq!(options, before);
        options.set("switch-hotkey", "").unwrap();
        assert_eq!(options.switch_hotkey, None);
        options.set("app-size", "125%").unwrap();
        assert_eq!(options.app_size, Some(125));
        options.set("app-size", "Auto").unwrap();
        assert_eq!(options.app_size, None);
    }

    #[test]
    fn options_from_an_older_file_keep_the_defaults() {
        let read: Options =
            serde_json::from_str(r#"{"clipboard_direction":"send","switch_hotkey":"Pause"}"#)
                .unwrap();
        assert_eq!(
            read,
            Options {
                clipboard_direction: ClipboardDirection::Send,
                switch_hotkey: Some("Pause".parse().unwrap()),
                ..Options::default()
            }
        );
        let text = serde_json::to_string(&read).unwrap();
        assert_eq!(serde_json::from_str::<Options>(&text).unwrap(), read);
    }
}
