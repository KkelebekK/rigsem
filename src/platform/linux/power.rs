//! Power state for the `[power]` rules, read from sysfs and the system bus.
//!
//! - Battery and power source: `/sys/class/power_supply`. A supply of type `Battery` counts unless
//!   its `scope` is `Device` (a mouse, a keyboard, a game pad) or `present` is 0 (an empty bay).
//!   The machine is on AC power when a `Mains` or `USB` supply (not `Device`) has `online` 1;
//!   without one, a battery's `status` decides (`Discharging` is battery power). The charge is the
//!   energy (or charge) of all system batteries together, else the mean of their `capacity`.
//! - Low Power Mode: the active profile of power-profiles-daemon (`ActiveProfile` on the system
//!   bus, `org.freedesktop.UPower.PowerProfiles` or the older `net.hadess.PowerProfiles`, read with
//!   `busctl` like the systemd scope; a stopped daemon is not started) is `power-saver`. Without
//!   the daemon, the kernel's ACPI platform profile (`/sys/firmware/acpi/platform_profile`) is
//!   `low-power`.
//! - Thermal pressure: not read. Linux has no system-wide pressure level like the Mac's: the
//!   kernel reports temperatures and trip points per thermal zone (often only a critical trip),
//!   and firmware throttling (AMD SMU, Intel PROCHOT) is not reported as a state. Mapping
//!   temperatures to moderate/heavy/trapping would invent thresholds, so `defer_on_thermal` is
//!   ignored here and `rigsem doctor` says so.
//!
//! Every value that cannot be read is None (fail open: an unknown value never holds a job).

use super::read;
use crate::types::PowerState;
use std::path::Path;
use std::process::{Command, Stdio};

const POWER_SUPPLY: &str = "/sys/class/power_supply";
const PLATFORM_PROFILE: &str = "/sys/firmware/acpi/platform_profile";
/// power-profiles-daemon's bus names, the current one first (0.20 renamed it).
const DAEMONS: [(&str, &str); 2] = [
    ("org.freedesktop.UPower.PowerProfiles", "/org/freedesktop/UPower/PowerProfiles"),
    ("net.hadess.PowerProfiles", "/net/hadess/PowerProfiles"),
];

/// The power supplies sysfs lists, as rigsem reads them.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Supplies {
    /// True on battery power, false on AC power, None when it cannot be told.
    pub on_battery: Option<bool>,
    /// Charge of the system batteries together, 0-100.
    pub percent: Option<u8>,
    /// Names of the system batteries that count.
    pub batteries: Vec<String>,
    /// Names of the external supplies that are online.
    pub online: Vec<String>,
    /// Names of device batteries (mouse, keyboard), which never count.
    pub devices: Vec<String>,
}

struct Battery {
    status: String,
    capacity: Option<u64>,
    /// (now, full) in energy or charge units, whichever the driver gives.
    energy: Option<(u64, u64)>,
    charge: Option<(u64, u64)>,
}

/// Reads the supplies under `root` (`/sys/class/power_supply` outside tests).
pub(super) fn supplies_at(root: &Path) -> Supplies {
    let mut s = Supplies::default();
    let mut batteries = Vec::new();
    let mut externals = 0;
    let Ok(dir) = std::fs::read_dir(root) else { return s };
    let mut entries: Vec<_> = dir.flatten().map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let field = |f: &str| read(path.join(f)).map(|v| v.trim().to_string());
        let number = |f: &str| field(f).and_then(|v| v.parse::<u64>().ok());
        let device = field("scope").is_some_and(|v| v.eq_ignore_ascii_case("device"));
        match field("type").as_deref() {
            Some("Battery") if device => s.devices.push(name),
            Some("Battery") if number("present") != Some(0) => {
                let pair = |now: &str, full: &str| number(now).zip(number(full)).filter(|(_, f)| *f > 0);
                batteries.push(Battery {
                    status: field("status").unwrap_or_default(),
                    capacity: number("capacity").filter(|c| *c <= 100),
                    energy: pair("energy_now", "energy_full"),
                    charge: pair("charge_now", "charge_full"),
                });
                s.batteries.push(name);
            }
            Some("Mains" | "USB") if !device => {
                externals += 1;
                if number("online").is_some_and(|o| o > 0) {
                    s.online.push(name);
                }
            }
            _ => {}
        }
    }
    s.on_battery = if !s.online.is_empty() {
        Some(false)
    } else if batteries.iter().any(|b| b.status == "Discharging") {
        Some(true)
    } else if batteries.iter().any(|b| matches!(b.status.as_str(), "Charging" | "Full" | "Not charging")) {
        Some(false)
    } else if externals > 0 && !batteries.is_empty() {
        Some(true)
    } else {
        None
    };
    s.percent = combined_percent(&batteries);
    s
}

/// The charge of several batteries as one: summed energy (or charge) when every battery has it,
/// else the mean of their `capacity`.
fn combined_percent(batteries: &[Battery]) -> Option<u8> {
    if batteries.is_empty() {
        return None;
    }
    let sum = |pick: fn(&Battery) -> Option<(u64, u64)>| {
        batteries.iter().map(pick).collect::<Option<Vec<_>>>().map(|v| {
            let (now, full) = v.iter().fold((0u64, 0u64), |(n, f), (a, b)| (n + a, f + b));
            now as f64 / full as f64 * 100.0
        })
    };
    let pct = sum(|b| b.energy).or_else(|| sum(|b| b.charge)).or_else(|| {
        let caps = batteries.iter().map(|b| b.capacity).collect::<Option<Vec<_>>>()?;
        Some(caps.iter().sum::<u64>() as f64 / caps.len() as f64)
    })?;
    Some(pct.round().clamp(0.0, 100.0) as u8)
}

/// Where the active power profile came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProfileSource {
    /// power-profiles-daemon on the system bus.
    Daemon,
    /// The kernel's ACPI platform profile.
    Platform,
}

impl ProfileSource {
    pub fn name(self) -> &'static str {
        match self {
            ProfileSource::Daemon => "power-profiles-daemon",
            ProfileSource::Platform => "ACPI platform profile",
        }
    }
}

/// The active power profile and where it came from; None when neither source answers.
pub(super) fn active_profile() -> Option<(String, ProfileSource)> {
    profile_from(daemon_profile(), read(PLATFORM_PROFILE))
}

fn profile_from(daemon: Option<String>, platform: Option<String>) -> Option<(String, ProfileSource)> {
    daemon
        .map(|p| (p, ProfileSource::Daemon))
        .or_else(|| platform.map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).map(|p| (p, ProfileSource::Platform)))
}

/// Does this profile count as Low Power Mode?
pub(super) fn is_low_power(profile: &str, source: ProfileSource) -> bool {
    match source {
        ProfileSource::Daemon => profile == "power-saver",
        ProfileSource::Platform => profile == "low-power",
    }
}

/// power-profiles-daemon's `ActiveProfile`. `--auto-start=no`: a daemon that is not running is not
/// started by asking it.
fn daemon_profile() -> Option<String> {
    let busctl = super::process::resolve_program("busctl")?;
    DAEMONS.iter().find_map(|(name, path)| {
        let out = Command::new(&busctl)
            .args(["--system", "--timeout=1", "--auto-start=no", "get-property", name, path, name, "ActiveProfile"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        parse_string_property(&String::from_utf8_lossy(&out.stdout))
    })
}

/// busctl prints a string property as `s "power-saver"`.
fn parse_string_property(text: &str) -> Option<String> {
    let value = text.trim().strip_prefix("s ")?.trim().strip_prefix('"')?.strip_suffix('"')?;
    (!value.is_empty()).then(|| value.to_string())
}

/// The whole power state. Reads only what a rule needs, so a rule that is off costs nothing.
/// The thermal level is never read on Linux (see the module comment).
pub fn read_state(want_battery: bool, want_low_power: bool) -> PowerState {
    let supplies = if want_battery { supplies_at(Path::new(POWER_SUPPLY)) } else { Supplies::default() };
    PowerState {
        thermal_level: None,
        on_battery: supplies.on_battery,
        battery_percent: supplies.percent,
        low_power_mode: if want_low_power { active_profile().map(|(p, s)| is_low_power(&p, s)) } else { None },
    }
}

/// Reads the real system batteries, for doctor.
pub(super) fn supplies() -> Supplies {
    supplies_at(Path::new(POWER_SUPPLY))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A fake `/sys/class/power_supply`, removed on drop.
    struct Root(PathBuf);

    impl Root {
        fn new(name: &str) -> Root {
            let dir = std::env::temp_dir().join(format!("rigsem-psu-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Root(dir)
        }

        fn supply(&self, name: &str, fields: &[(&str, &str)]) -> &Self {
            let d = self.0.join(name);
            std::fs::create_dir_all(&d).unwrap();
            for (f, v) in fields {
                std::fs::write(d.join(f), format!("{v}\n")).unwrap();
            }
            self
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const MOUSE: &[(&str, &str)] =
        &[("type", "Battery"), ("scope", "Device"), ("online", "0"), ("status", "Discharging"), ("capacity", "5")];

    #[test]
    fn laptop_on_ac_with_a_mouse_battery() {
        // This machine's layout: ACAD online, BAT1 full, a Logitech mouse battery at 5 %.
        let r = Root::new("ac");
        r.supply("ACAD", &[("type", "Mains"), ("online", "1")])
            .supply("BAT1", &[("type", "Battery"), ("status", "Full"), ("capacity", "100"), ("present", "1")])
            .supply("hidpp_battery_0", MOUSE);
        let s = supplies_at(&r.0);
        assert_eq!(s.on_battery, Some(false));
        assert_eq!(s.percent, Some(100));
        assert_eq!(s.batteries, ["BAT1"]);
        assert_eq!(s.online, ["ACAD"]);
        assert_eq!(s.devices, ["hidpp_battery_0"]);
    }

    #[test]
    fn laptop_on_battery() {
        let r = Root::new("bat");
        r.supply("ACAD", &[("type", "Mains"), ("online", "0")])
            .supply("BAT1", &[("type", "Battery"), ("status", "Discharging"), ("capacity", "18")])
            .supply("hidpp_battery_0", MOUSE);
        let s = supplies_at(&r.0);
        assert_eq!((s.on_battery, s.percent), (Some(true), Some(18)));
        // No Mains entry at all: the battery's status decides.
        let r = Root::new("bat-nomains");
        r.supply("BAT0", &[("type", "Battery"), ("status", "Discharging"), ("capacity", "40")]);
        assert_eq!(supplies_at(&r.0).on_battery, Some(true));
        // Mains offline and the status unknown: still battery power.
        let r = Root::new("bat-unknown");
        r.supply("AC", &[("type", "Mains"), ("online", "0")])
            .supply("BAT0", &[("type", "Battery"), ("status", "Unknown"), ("capacity", "40")]);
        assert_eq!(supplies_at(&r.0).on_battery, Some(true));
    }

    #[test]
    fn usb_c_charger_counts_as_ac() {
        let r = Root::new("usbc");
        r.supply("ucsi-source-psy-USBC000:001", &[("type", "USB"), ("online", "1")])
            .supply("BAT0", &[("type", "Battery"), ("status", "Not charging"), ("capacity", "80")]);
        assert_eq!(supplies_at(&r.0).on_battery, Some(false));
        // Not charging with no external supply listed: plugged in (charge limit reached).
        let r = Root::new("notcharging");
        r.supply("BAT0", &[("type", "Battery"), ("status", "Not charging"), ("capacity", "80")]);
        assert_eq!(supplies_at(&r.0).on_battery, Some(false));
    }

    #[test]
    fn two_batteries_combine_by_energy() {
        let r = Root::new("two");
        r.supply(
            "BAT0",
            &[("type", "Battery"), ("status", "Discharging"), ("energy_now", "10000000"), ("energy_full", "20000000")],
        )
        .supply(
            "BAT1",
            &[("type", "Battery"), ("status", "Discharging"), ("energy_now", "30000000"), ("energy_full", "60000000")],
        )
        .supply("BAT2", &[("type", "Battery"), ("present", "0"), ("capacity", "0")]);
        let s = supplies_at(&r.0);
        // 40 of 80 Wh; the empty bay does not count.
        assert_eq!(s.percent, Some(50));
        assert_eq!(s.batteries, ["BAT0", "BAT1"]);
        // Without energy or charge on every battery, the mean of the capacities.
        let r = Root::new("two-cap");
        r.supply("BAT0", &[("type", "Battery"), ("capacity", "30"), ("charge_now", "1"), ("charge_full", "2")])
            .supply("BAT1", &[("type", "Battery"), ("capacity", "61")]);
        assert_eq!(supplies_at(&r.0).percent, Some(46));
    }

    #[test]
    fn desktop_without_a_battery_reports_nothing() {
        let r = Root::new("desktop");
        r.supply("hidpp_battery_0", MOUSE);
        let s = supplies_at(&r.0);
        assert_eq!((s.on_battery, s.percent), (None, None));
        assert!(s.batteries.is_empty());
        // No power_supply directory at all (a container).
        assert_eq!(supplies_at(&r.0.join("missing")), Supplies::default());
    }

    #[test]
    fn low_power_profiles() {
        assert_eq!(parse_string_property("s \"power-saver\"\n").as_deref(), Some("power-saver"));
        assert_eq!(parse_string_property("s \"\""), None);
        assert_eq!(parse_string_property("b true"), None);
        let daemon = |p: &str| profile_from(Some(p.into()), Some("performance\n".into()));
        // The daemon wins over the platform profile.
        assert_eq!(daemon("power-saver"), Some(("power-saver".into(), ProfileSource::Daemon)));
        let (p, s) = daemon("power-saver").unwrap();
        assert!(is_low_power(&p, s));
        let (p, s) = daemon("balanced").unwrap();
        assert!(!is_low_power(&p, s));
        // Without the daemon, the platform profile.
        let (p, s) = profile_from(None, Some("low-power\n".into())).unwrap();
        assert_eq!(s, ProfileSource::Platform);
        assert!(is_low_power(&p, s));
        let (p, s) = profile_from(None, Some("quiet\n".into())).unwrap();
        assert!(!is_low_power(&p, s));
        assert_eq!(profile_from(None, None), None);
        assert_eq!(profile_from(None, Some("\n".into())), None);
    }

    #[test]
    fn rules_that_are_off_read_nothing() {
        assert_eq!(read_state(false, false), PowerState::default());
        let on = read_state(true, true);
        assert_eq!(on.thermal_level, None);
        if let Some(p) = on.battery_percent {
            assert!(p <= 100, "{on:?}");
        }
    }
}
