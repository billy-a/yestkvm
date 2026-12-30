//! The Windows Firewall rule for this program. Windows asks about it once, the first time it
//! listens on the network. Whoever clicks that away gets a rule that blocks the other PCs and is
//! never asked again.

use std::path::Path;
use windows::Win32::NetworkManagement::WindowsFirewall::{
    INetFwPolicy2, INetFwRule, NET_FW_ACTION_ALLOW, NET_FW_ACTION_BLOCK, NET_FW_PROFILE_TYPE2,
    NET_FW_PROFILE2_DOMAIN, NET_FW_PROFILE2_PRIVATE, NET_FW_PROFILE2_PUBLIC, NET_FW_RULE_DIR_IN,
    NetFwPolicy2, NetFwRule,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    IDispatch,
};
use windows::Win32::System::Ole::IEnumVARIANT;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BSTR, Interface, Result};

const RULE_NAME: &str = "Yest KVM";
const DIRECT_RULE_NAME: &str = "Yest KVM (direct Wi-Fi)";
/// The addresses Windows gives out on a network it opens itself.
const DIRECT_NETWORK: &str = "192.168.137.0/24";
/// Networks the user trusts. A public one is never opened.
const TRUSTED: i32 = NET_FW_PROFILE2_PRIVATE.0 | NET_FW_PROFILE2_DOMAIN.0;
const PROFILES: [NET_FW_PROFILE_TYPE2; 3] = [
    NET_FW_PROFILE2_DOMAIN,
    NET_FW_PROFILE2_PRIVATE,
    NET_FW_PROFILE2_PUBLIC,
];

struct Com(bool);

impl Com {
    fn enter() -> Self {
        // SAFETY: Balanced on drop when it succeeded. Otherwise the thread already uses COM.
        Self(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Matches the successful call in `enter`.
            unsafe { CoUninitialize() };
        }
    }
}

/// What a rule for incoming connections to this program says.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Rule {
    allows: bool,
    /// `NET_FW_PROFILE2_*` bits.
    profiles: i32,
}

/// Whether other PCs are kept out on one of `networks` (`NET_FW_PROFILE2_*` bits). A rule that
/// blocks wins, and without any rule Windows blocks too.
fn is_blocked(rules: &[Rule], networks: i32) -> bool {
    PROFILES.into_iter().any(|p| {
        let mut here = rules.iter().filter(|r| r.profiles & p.0 != 0).peekable();
        networks & p.0 != 0 && (here.peek().is_none() || here.any(|r| !r.allows))
    })
}

fn policy() -> Result<INetFwPolicy2> {
    // SAFETY: Creates a documented in-process COM object.
    unsafe { CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER) }
}

/// Enabled rules for incoming connections to `exe`, without the one for direct links.
fn rules_for(policy: &INetFwPolicy2, exe: &Path) -> Result<Vec<INetFwRule>> {
    let mut rules = all_rules_for(policy, exe)?;
    rules.retain(|rule| !is_direct_rule(rule));
    Ok(rules)
}

fn is_direct_rule(rule: &INetFwRule) -> bool {
    // SAFETY: Plain property read.
    unsafe { rule.Name() }.is_ok_and(|name| name == DIRECT_RULE_NAME)
}

fn all_rules_for(policy: &INetFwPolicy2, exe: &Path) -> Result<Vec<INetFwRule>> {
    let exe = exe.to_string_lossy();
    let mut found = Vec::new();
    // SAFETY: Reads the rules through the enumerator the policy gives out.
    unsafe {
        let all: IEnumVARIANT = policy.Rules()?._NewEnum()?.cast()?;
        loop {
            let mut next = [VARIANT::default()];
            let mut got = 0;
            if all.Next(&mut next, &raw mut got).is_err() || got == 0 {
                return Ok(found);
            }
            let Ok(rule) = IDispatch::try_from(&next[0]).and_then(|d| d.cast::<INetFwRule>())
            else {
                continue;
            };
            let ours = rule
                .ApplicationName()
                .is_ok_and(|app| String::from_utf16_lossy(&app).eq_ignore_ascii_case(&exe));
            if ours && rule.Direction()? == NET_FW_RULE_DIR_IN && rule.Enabled()?.as_bool() {
                found.push(rule);
            }
        }
    }
}

/// Whether Windows Firewall keeps other PCs from reaching this program. `public` says that Windows
/// calls the network they are on public. Takes a moment, because it looks through every rule.
pub fn blocks_us(public: bool) -> Result<bool> {
    let _com = Com::enter();
    let exe = std::env::current_exe()?;
    let policy = policy()?;
    let wanted = if public {
        NET_FW_PROFILE2_PUBLIC.0
    } else {
        TRUSTED
    };
    // SAFETY: Plain property reads.
    unsafe {
        let in_use = policy.CurrentProfileTypes()? & wanted;
        let mut guarded = 0;
        for profile in PROFILES {
            if in_use & profile.0 != 0 && guards(&policy, profile)? {
                guarded |= profile.0;
            }
        }
        let mut rules = Vec::new();
        for rule in rules_for(&policy, &exe)? {
            rules.push(Rule {
                allows: rule.Action()? == NET_FW_ACTION_ALLOW,
                profiles: rule.Profiles()?,
            });
        }
        Ok(is_blocked(&rules, guarded))
    }
}

/// False when it is off, for example because another firewall has taken over.
fn guards(policy: &INetFwPolicy2, profile: NET_FW_PROFILE_TYPE2) -> Result<bool> {
    // SAFETY: Plain property reads.
    unsafe {
        Ok(policy.get_FirewallEnabled(profile)?.as_bool()
            && policy.get_DefaultInboundAction(profile)? == NET_FW_ACTION_BLOCK)
    }
}

/// Whether Windows Firewall keeps the other PC of a direct Wi-Fi link out. Windows calls the
/// network of the link public.
pub fn blocks_direct_link() -> Result<bool> {
    let _com = Com::enter();
    let exe = std::env::current_exe()?;
    let policy = policy()?;
    if !guards(&policy, NET_FW_PROFILE2_PUBLIC)? {
        return Ok(false);
    }
    let mut rules = Vec::new();
    // SAFETY: Plain property reads.
    unsafe {
        for rule in all_rules_for(&policy, &exe)? {
            rules.push(Rule {
                allows: rule.Action()? == NET_FW_ACTION_ALLOW,
                profiles: rule.Profiles()?,
            });
        }
    }
    Ok(is_blocked(&rules, NET_FW_PROFILE2_PUBLIC.0))
}

/// Lets the other PC of a direct Wi-Fi link reach this program. Asks for administrator rights.
pub fn allow_direct_link() -> std::result::Result<(), String> {
    let code = crate::elevated::run("drivers elevated firewall-direct")?;
    crate::elevated::read_exit_code(code).map(|_| ())
}

/// The half of [`allow_direct_link`] that runs as administrator. Other public networks stay
/// blocked: Windows blocks what no rule allows, and the new rule is for one network only.
pub fn allow_direct_link_elevated() -> Result<bool> {
    let _com = Com::enter();
    let exe = std::env::current_exe()?;
    let policy = policy()?;
    if !guards(&policy, NET_FW_PROFILE2_PUBLIC)? {
        return Ok(false);
    }
    let mut there = false;
    // SAFETY: Changes rules of this program only.
    unsafe {
        for rule in all_rules_for(&policy, &exe)? {
            if is_direct_rule(&rule) {
                there = true;
            } else if rule.Action()? == NET_FW_ACTION_BLOCK {
                // It would win against the new rule.
                match rule.Profiles()? & (TRUSTED | NET_FW_PROFILE2_PUBLIC.0) {
                    public if public == NET_FW_PROFILE2_PUBLIC.0 => {
                        rule.SetEnabled(false.into())?;
                    }
                    profiles if profiles & NET_FW_PROFILE2_PUBLIC.0 != 0 => {
                        rule.SetProfiles(profiles & !NET_FW_PROFILE2_PUBLIC.0)?;
                    }
                    _ => {}
                }
            }
        }
        if !there {
            let rule = direct_rule(&exe)?;
            policy.Rules()?.Add(&rule)?;
        }
    }
    Ok(false)
}

fn direct_rule(exe: &Path) -> Result<INetFwRule> {
    // SAFETY: Fills in a new rule, which does nothing until it is added.
    unsafe {
        let rule: INetFwRule = CoCreateInstance(&NetFwRule, None, CLSCTX_INPROC_SERVER)?;
        rule.SetName(&BSTR::from(DIRECT_RULE_NAME))?;
        rule.SetDescription(&BSTR::from(
            "Lets the other PC connect to Yest KVM over a direct Wi-Fi link between the two.",
        ))?;
        rule.SetApplicationName(&BSTR::from(exe.to_string_lossy().as_ref()))?;
        rule.SetDirection(NET_FW_RULE_DIR_IN)?;
        rule.SetAction(NET_FW_ACTION_ALLOW)?;
        rule.SetLocalAddresses(&BSTR::from(DIRECT_NETWORK))?;
        rule.SetRemoteAddresses(&BSTR::from(DIRECT_NETWORK))?;
        rule.SetProfiles(TRUSTED | NET_FW_PROFILE2_PUBLIC.0)?;
        rule.SetEnabled(true.into())?;
        Ok(rule)
    }
}

/// Lets other PCs reach this program on private networks. Asks for administrator rights.
pub fn allow_us() -> std::result::Result<(), String> {
    let code = crate::elevated::run("drivers elevated firewall")?;
    crate::elevated::read_exit_code(code).map(|_| ())
}

/// The half of [`allow_us`] that runs as administrator.
pub fn allow_us_elevated() -> Result<bool> {
    let _com = Com::enter();
    let exe = std::env::current_exe()?;
    let policy = policy()?;
    let mut allowed = 0;
    // SAFETY: Changes rules of this program only.
    unsafe {
        for rule in rules_for(&policy, &exe)? {
            if rule.Action()? == NET_FW_ACTION_ALLOW {
                allowed |= rule.Profiles()?;
            } else if rule.Profiles()? & NET_FW_PROFILE2_PUBLIC.0 == 0 {
                rule.SetEnabled(false.into())?;
            } else {
                // Public networks stay blocked.
                rule.SetProfiles(NET_FW_PROFILE2_PUBLIC.0)?;
            }
        }
        if allowed & TRUSTED != TRUSTED {
            let rule: INetFwRule = CoCreateInstance(&NetFwRule, None, CLSCTX_INPROC_SERVER)?;
            rule.SetName(&BSTR::from(RULE_NAME))?;
            rule.SetDescription(&BSTR::from(
                "Lets the other PCs on your desk connect to Yest KVM on private networks.",
            ))?;
            rule.SetApplicationName(&BSTR::from(exe.to_string_lossy().as_ref()))?;
            rule.SetDirection(NET_FW_RULE_DIR_IN)?;
            rule.SetAction(NET_FW_ACTION_ALLOW)?;
            rule.SetProfiles(TRUSTED)?;
            rule.SetEnabled(true.into())?;
            policy.Rules()?.Add(&rule)?;
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOMAIN: i32 = NET_FW_PROFILE2_DOMAIN.0;
    const PRIVATE: i32 = NET_FW_PROFILE2_PRIVATE.0;
    const PUBLIC: i32 = NET_FW_PROFILE2_PUBLIC.0;

    #[test]
    fn a_blocking_rule_wins_and_no_rule_blocks() {
        let allow = |profiles| Rule {
            allows: true,
            profiles,
        };
        let block = |profiles| Rule {
            allows: false,
            profiles,
        };
        assert!(is_blocked(&[], PRIVATE));
        assert!(!is_blocked(&[allow(PRIVATE)], PRIVATE));
        assert!(!is_blocked(&[allow(TRUSTED | PUBLIC)], DOMAIN));
        assert!(is_blocked(&[allow(PRIVATE), block(PRIVATE)], PRIVATE));
        assert!(is_blocked(&[allow(PUBLIC)], PRIVATE), "for another network");
        // Windows makes this when only private networks were ticked.
        let asked = [allow(PRIVATE), block(PUBLIC)];
        assert!(!is_blocked(&asked, PRIVATE));
        assert!(is_blocked(&asked, PUBLIC));
        assert!(!is_blocked(&[], 0), "no firewall");
    }

    #[test]
    fn the_rule_for_direct_links_is_for_that_network_only() {
        let _com = Com::enter();
        let rule = direct_rule("C:\\Apps\\yestkvm.exe".as_ref()).unwrap();
        // SAFETY: Plain property reads.
        unsafe {
            for network in [rule.LocalAddresses(), rule.RemoteAddresses()] {
                let network = String::from_utf16_lossy(&network.unwrap());
                assert!(network.starts_with("192.168.137.0/"), "{network}");
            }
            assert_eq!(rule.Action().unwrap(), NET_FW_ACTION_ALLOW);
        }
        assert!(is_direct_rule(&rule));
    }

    /// `cargo test -p kvm-drivers -- --ignored --nocapture lists_the_rules`
    #[test]
    #[ignore = "reads the firewall of this PC; set EXE to the program to look for"]
    fn lists_the_rules_of_a_program() {
        let _com = Com::enter();
        let exe = std::env::var("EXE").unwrap();
        let start = std::time::Instant::now();
        let rules = rules_for(&policy().unwrap(), exe.as_ref()).unwrap();
        for rule in &rules {
            // SAFETY: Plain property reads.
            unsafe {
                println!(
                    "allow={} profiles={}",
                    rule.Action().unwrap() == NET_FW_ACTION_ALLOW,
                    rule.Profiles().unwrap()
                );
            }
        }
        println!("{} rules in {:?}", rules.len(), start.elapsed());
        println!("this test is blocked: {:?}", blocks_us(false));
        println!("on a direct link: {:?}", blocks_direct_link());
    }
}
