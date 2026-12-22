//! The device file, the APN override and the user's settings.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::{fs, io};

use serde::Deserialize;

use crate::data::{ENDPOINT_EMBEDDED, Endpoint};

pub const DEVICE_FILE: &str = "/etc/dmail/device.toml";
/// The device file a boot image carries in its tail, which the phone mounts
/// at the running kernel's modules folder.
const TAIL_DEVICE_FILE: &str = "dmail/device.toml";
pub const APN_FILE: &str = "/etc/dmail/apn.toml";
pub const STATE_DIR: &str = "/var/lib/dmail";
/// The folder in `STATE_DIR` with the person's messages, calls and MMS
/// parts: under the PIN's key where the phone encrypts its data, so closed
/// while the phone is locked (see `crate::locked`).
pub const STORE: &str = "store";

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Device {
    /// QMI: the data path. Absent on a SIT modem.
    #[serde(default)]
    pub data: DataConfig,
    /// MediaTek / AT modem backend. When set, dmail uses AT over a char device
    /// and a pre-created raw-IP netdev (e.g. ccmni0) instead of QMI over QRTR.
    pub at: Option<AtConfig>,
    /// A Samsung Shannon modem, driven over SIT instead of QMI.
    pub sit: Option<SitConfig>,
    /// VoLTE: what the modem is told about the phone. None: no VoLTE.
    pub ims: Option<ImsConfig>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AtConfig {
    /// Character device for AT commands, e.g. `/dev/ttyC0`.
    pub port: String,
    /// Raw-IP cellular network interface, e.g. `ccmni0`.
    pub interface: String,
    /// Optional sysfs directory whose `state` file reports `ready`.
    pub modem_sysfs: Option<String>,
    /// Without a saved choice the radio and mobile data stay off, until
    /// someone turns them on.
    #[serde(default)]
    pub ask_first: bool,
    /// A file that must exist for the radio to go on. Whoever watches over
    /// the radio makes it and removes it: dmail then turns the radio off.
    pub radio_gate: Option<String>,
    /// Commands before each `AT+CFUN=1`, each with a field its answer must
    /// have, or "" for any answer. One that fails keeps the radio off.
    #[serde(default)]
    pub before_radio: Vec<[String; 2]>,
    /// Seconds `AT+CFUN` may take, 1 to 300; 10 if not set. Some modems
    /// start their whole radio on `AT+CFUN=1`, far longer than other
    /// commands take.
    pub radio_timeout: Option<u16>,
    /// The APN of the initial attach, "" for the network's choice. Before
    /// each `AT+CFUN=1` dmail waits for the modem's calibration
    /// (`AT+EPOC`) and sets it (`AT+EIAAPN`), in the modem's RAM: MD6297
    /// refuses LTE without it and takes 2G.
    pub attach_apn: Option<String>,
    /// Leave what the modem keeps across restarts as it is: dmail sets no
    /// UE mode (`AT+CEMODE`), and when the SIM is ready no initial attach
    /// context (`AT+CGDCONT=0`) and no radio access technologies
    /// (`AT+ERAT`). MediaTek modems keep these in their NVRAM. A data
    /// session still sets its contexts as before.
    #[serde(default)]
    pub keep_modem_settings: bool,
    /// Leave the messages stored on the SIM where they are: dmail does not
    /// move them into its store, which deletes them on the SIM. Messages
    /// that come in are still delivered as they arrive.
    #[serde(default)]
    pub keep_sim_messages: bool,
    /// Believe the SIM only where it answers clearly. A PIN goes in only
    /// while the SIM asks for exactly its PIN and its tries left can be
    /// read, at most once until it answered again; a PUK never goes in.
    #[serde(default)]
    pub strict_sim: bool,
    /// Each start of the modem leaves the radio in airplane mode
    /// (`AT+CFUN=4`) and reads the SIM there, so its PIN can go in first.
    /// The radio goes on for the saved choice once the SIM is ready, and
    /// counts as on only once `AT+CFUN?` confirms it. A radio that does not
    /// go on stays off until it is asked for again.
    #[serde(default)]
    pub radio_after_pin: bool,
    /// false: the modem reports the registration without the cell's
    /// location area and identity (`AT+CREG=1` and the like, not `=2`).
    /// dmail does not use them; the access technology then comes from
    /// `AT+COPS?` alone. Not set: true.
    pub cell_ids: Option<bool>,
    /// false: no mobile data while the modem is roaming; a session ends when
    /// roaming starts, and comes back at home. SetData still saves the
    /// choice. Not set: true.
    pub roaming_data: Option<bool>,
    /// false: the phone has no voice path, so a call would connect without
    /// sound. Dial and Answer answer NotSupported, emergency calls included;
    /// Hangup still turns a call away. Not set: true.
    pub voice: Option<bool>,
    /// A program, by absolute path, that dmail runs at the start of each
    /// life of the modem, before it waits for `modem_sysfs`, and kills
    /// after 60 s. Exit 0: go on. Exit 3: there is no modem in this boot,
    /// dmail tries again after 10 minutes. Anything else: a failure.
    pub setup: Option<String>,
}

/// The phone as its stock Android names it, from the build's properties.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImsConfig {
    pub manufacturer: String,
    pub model: String,
    pub build: String,
    pub release: String,
    pub sdk: String,
    /// The device's code name, such as `oriole`: SIT modems tell their IMS
    /// stack.
    #[serde(default)]
    pub device: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataConfig {
    pub ipa_netdev: String,
    pub dpm: Dpm,
    pub qmap: String,
    pub dl_datagrams: u32,
    pub dl_datagram_size: u32,
    pub mtu_max: u32,
}

/// The data port's framing: QMAPv5 on IPA v4.5 and later, QMAPv4 (QMAP
/// with the MAPv4 checksum header and trailer) before that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Qmap {
    V4,
    V5,
}

impl DataConfig {
    pub fn qmap(&self) -> Option<Qmap> {
        match self.qmap.as_str() {
            "v4" => Some(Qmap::V4),
            "v5" => Some(Qmap::V5),
            _ => None,
        }
    }
}

/// A SIT modem: its port and what the CP needs before it registers. See
/// DESIGN.md, SIT.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SitConfig {
    /// The WWAN port under /dev for logical SIM slot 0.
    pub port: String,
    /// The confpack as the CP sees it, over RFS.
    pub confpack: String,
    /// The confpack's carrier database as this side sees it.
    pub cfg_db: PathBuf,
    /// SET_NR_MODE: 1 keeps 5G to NSA.
    pub nr_mode: u8,
    /// SET_PREFERRED_NTW_TYPE, Android's network type numbers.
    pub preferred_network_type: u32,
    /// Extras by confpack entry name, such as `us_vzw`.
    #[serde(default)]
    pub carrier: BTreeMap<String, CarrierExtras>,
}

/// What a carrier needs beyond the defaults: sit/carriers.toml, which is
/// built in, explains each key.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CarrierExtras {
    pub ims_apn: Option<String>,
    pub ims_attach: Option<bool>,
    pub ims_user_agent: Option<String>,
    pub mms_apn: Option<String>,
    pub mmsc: Option<String>,
    pub mms_proxy: Option<String>,
    pub mms_append_transaction_id: Option<bool>,
    pub mms_notify_location: Option<bool>,
    pub mms_headers: Option<Vec<String>>,
}

/// The IMS APN that 459 of 518 carriers in stock's CarrierSettings use.
pub const IMS_APN: &str = "ims";

impl CarrierExtras {
    pub fn ims_apn(&self) -> &str {
        self.ims_apn.as_deref().unwrap_or(IMS_APN)
    }

    pub fn ims_attach(&self) -> bool {
        self.ims_attach.unwrap_or(false)
    }

    /// `over`'s keys where it has them, else these.
    fn merged(&self, over: &CarrierExtras) -> CarrierExtras {
        CarrierExtras {
            ims_apn: over.ims_apn.clone().or_else(|| self.ims_apn.clone()),
            ims_attach: over.ims_attach.or(self.ims_attach),
            ims_user_agent: over
                .ims_user_agent
                .clone()
                .or_else(|| self.ims_user_agent.clone()),
            mms_apn: over.mms_apn.clone().or_else(|| self.mms_apn.clone()),
            mmsc: over.mmsc.clone().or_else(|| self.mmsc.clone()),
            mms_proxy: over.mms_proxy.clone().or_else(|| self.mms_proxy.clone()),
            mms_append_transaction_id: over
                .mms_append_transaction_id
                .or(self.mms_append_transaction_id),
            mms_notify_location: over.mms_notify_location.or(self.mms_notify_location),
            mms_headers: over
                .mms_headers
                .clone()
                .or_else(|| self.mms_headers.clone()),
        }
    }
}

const BUILT_IN_CARRIERS: &str = include_str!("sit/carriers.toml");

impl SitConfig {
    /// The extras for a confpack entry: the built-in table's, with the
    /// device file's on top. The defaults for an entry neither names.
    pub fn extras(&self, entry: Option<&str>) -> CarrierExtras {
        let Some(entry) = entry else {
            return CarrierExtras::default();
        };
        let built_in: BTreeMap<String, CarrierExtras> =
            toml::from_str(BUILT_IN_CARRIERS).expect("sit/carriers.toml");
        let base = built_in.get(entry).cloned().unwrap_or_default();
        match self.carrier.get(entry) {
            Some(over) => base.merged(over),
            None => base,
        }
    }
}

/// The hardware data port, as `qmicli --dpm-open-port` names its parts.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dpm {
    pub ep_type: String,
    pub iface: u32,
    pub rx: u32,
    pub tx: u32,
}

/// The device file: /etc's, which overrides, else the one the boot image's
/// tail carries. None: this phone's modem is not set up.
pub fn device_file() -> Option<PathBuf> {
    let etc = PathBuf::from(DEVICE_FILE);
    if etc.exists() {
        return Some(etc);
    }
    let release = fs::read_to_string("/proc/sys/kernel/osrelease").ok()?;
    let tail = Path::new("/usr/lib/modules")
        .join(release.trim())
        .join(TAIL_DEVICE_FILE);
    tail.exists().then_some(tail)
}

impl Device {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let device: Device =
            toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        if device.at.is_some() && device.sit.is_some() {
            return Err(format!(
                "{}: [at] and [sit] are two kinds of modem: name one",
                path.display()
            ));
        }
        if let Some(at) = &device.at {
            if at.port.is_empty() || at.interface.is_empty() {
                return Err(format!(
                    "{}: [at] requires non-empty port and interface",
                    path.display()
                ));
            }
            if at.setup.as_deref().is_some_and(|s| !s.starts_with('/')) {
                return Err(format!(
                    "{}: setup must be an absolute path",
                    path.display()
                ));
            }
            if at.attach_apn.as_deref().is_some_and(|a| !valid_at_apn(a)) {
                return Err(format!(
                    "{}: attach_apn cannot go into an AT command",
                    path.display()
                ));
            }
            if at.radio_timeout.is_some_and(|s| !(1..=300).contains(&s)) {
                return Err(format!(
                    "{}: radio_timeout is 1 to 300 seconds",
                    path.display()
                ));
            }
            return Ok(device);
        }
        if device.sit.is_some() {
            if !device.data.ipa_netdev.is_empty() {
                return Err(format!(
                    "{}: [sit] and [data] are two kinds of modem: name one",
                    path.display()
                ));
            }
            return Ok(device);
        }
        device.endpoint()?;
        if device.data.qmap().is_none() {
            return Err(format!("{}: qmap is \"v4\" or \"v5\"", path.display()));
        }
        Ok(device)
    }

    pub fn endpoint(&self) -> Result<Endpoint, String> {
        let kind = match self.data.dpm.ep_type.as_str() {
            "embedded" => ENDPOINT_EMBEDDED,
            other => return Err(format!("unknown data endpoint type {other:?}")),
        };
        Ok(Endpoint {
            kind,
            iface: self.data.dpm.iface,
        })
    }
}

/// `apn = "name"` in the APN file, if there is one.
pub fn apn_override(path: &Path) -> Result<Option<String>, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Apn {
        apn: String,
    }
    match fs::read_to_string(path) {
        Ok(text) => toml::from_str::<Apn>(&text)
            .map(|a| Some(a.apn))
            .map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Whether an APN can go into an AT command as it is, between quotes: up to
/// 100 printable ASCII characters (3GPP TS 23.003), no quote and no
/// backslash. A quote or a backslash escape could end the APN's string
/// early and a line break the command, with more AT after it.
pub fn valid_at_apn(apn: &str) -> bool {
    apn.len() <= 100
        && apn
            .bytes()
            .all(|b| (b' '..=b'~').contains(&b) && b != b'"' && b != b'\\')
}

pub const DATA_ENABLED: &str = "data-enabled";
pub const RADIO_ENABLED: &str = "radio-enabled";
pub const DELIVERY_REPORTS: &str = "delivery-reports";
pub const SIM_SLOT: &str = "sim-slot";
pub const WIFI_LOCATION: &str = "wifi-location";
/// The SIM slots a phone can have, 1-based.
pub const SIM_SLOTS: std::ops::RangeInclusive<u8> = 1..=2;

/// What the user chose. Each setting is a number in a file of its own in the
/// state directory; a missing or unreadable file means the default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Mobile data: on by default, as on any phone.
    pub data_enabled: bool,
    /// Cellular radio: on by default; off in airplane mode.
    pub radio_enabled: bool,
    /// Off by default: every report is an SMS from the network.
    pub delivery_reports: bool,
    /// The slot whose SIM carries SMS and data.
    pub sim_slot: u8,
    /// Off by default: on, GeoClue sends the access points around the phone
    /// to an online service.
    pub wifi_location: bool,
}

impl Settings {
    pub fn load(dir: &Path) -> Self {
        let read = |name: &str| {
            fs::read_to_string(dir.join(name))
                .ok()
                .and_then(|s| s.trim().parse::<u8>().ok())
        };
        Self {
            data_enabled: read(DATA_ENABLED) != Some(0),
            radio_enabled: read(RADIO_ENABLED) != Some(0),
            delivery_reports: read(DELIVERY_REPORTS) == Some(1),
            sim_slot: read(SIM_SLOT)
                .filter(|s| SIM_SLOTS.contains(s))
                .unwrap_or(1),
            wifi_location: read(WIFI_LOCATION) == Some(1),
        }
    }

    /// The radio and mobile data off, unless their choice is saved.
    pub fn ask_first(mut self, dir: &Path) -> Self {
        self.radio_enabled &= dir.join(RADIO_ENABLED).exists();
        self.data_enabled &= dir.join(DATA_ENABLED).exists();
        self
    }
}

/// Saves one setting, replacing its file whole.
pub fn save(dir: &Path, name: &str, value: u8) -> io::Result<()> {
    let tmp = dir.join(format!("{name}.new"));
    fs::write(&tmp, format!("{value}\n"))?;
    fs::rename(tmp, dir.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_design_example() {
        let text = r#"
[data]
ipa_netdev = "rmnet_ipa0"
dpm = { ep_type = "embedded", iface = 1, rx = 2, tx = 24 }
qmap = "v5"
dl_datagrams = 16
dl_datagram_size = 8192
mtu_max = 1492
"#;
        let device: Device = toml::from_str(text).unwrap();
        assert_eq!(device.data.dpm.tx, 24);
        assert_eq!(device.endpoint().unwrap().kind, ENDPOINT_EMBEDDED);
    }

    #[test]
    fn qmap_versions() {
        let data = |qmap: &str| DataConfig {
            qmap: qmap.into(),
            ..DataConfig::default()
        };
        assert_eq!(data("v4").qmap(), Some(Qmap::V4));
        assert_eq!(data("v5").qmap(), Some(Qmap::V5));
        assert_eq!(data("v3").qmap(), None);
        assert_eq!(data("").qmap(), None);
        // Each version its own checksum offload, both with deaggregation.
        let v4 = crate::netlink::rmnet_flags(Qmap::V4);
        let v5 = crate::netlink::rmnet_flags(Qmap::V5);
        assert_eq!(v4, 0b0000_1101);
        assert_eq!(v5, 0b0011_0001);
    }

    #[test]
    fn reads_a_sit_device() {
        let text = r#"
[sit]
port = "wwan0sit0"
confpack = "/mnt/vendor/modem_img/images/default/confpack"
cfg_db = "/run/stock-firmware/modem/images/default/confpack/cfg.db"
nr_mode = 1
preferred_network_type = 9

[sit.carrier.us_vzw]
ims_apn = "VZWIMS"
"#;
        let path = std::env::temp_dir().join(format!("dmail-sit-{}.toml", std::process::id()));
        fs::write(&path, text).unwrap();
        let device = Device::load(&path).unwrap();
        let sit = device.sit.unwrap();
        assert_eq!(sit.preferred_network_type, 9);
        assert_eq!(sit.carrier["us_vzw"].ims_apn.as_deref(), Some("VZWIMS"));
        assert!(sit.extras(Some("us_vzw")).ims_attach());
        fs::write(&path, format!("{text}\n[data]\nipa_netdev = \"x\"\n")).unwrap();
        assert!(Device::load(&path).is_err());
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn carrier_extras() {
        let mut sit = SitConfig::default();
        let vzw = sit.extras(Some("us_vzw"));
        assert_eq!((vzw.ims_apn(), vzw.ims_attach()), ("VZWIMS", true));
        assert_eq!(
            vzw.ims_user_agent.as_deref(),
            Some("#MANUFACTURE#---#MODEL#---#BUILD#")
        );
        let tmo = sit.extras(Some("us_tmo"));
        assert_eq!((tmo.ims_apn(), tmo.ims_attach()), ("ims", false));
        assert_eq!(sit.extras(Some("us_att")), CarrierExtras::default());
        assert_eq!(sit.extras(None).ims_apn(), "ims");
        sit.carrier.insert(
            "us_vzw".into(),
            CarrierExtras {
                ims_apn: Some("IMS".into()),
                ..Default::default()
            },
        );
        let vzw = sit.extras(Some("us_vzw"));
        assert_eq!((vzw.ims_apn(), vzw.ims_attach()), ("IMS", true));
    }

    /// An AT device file from before the keys that change what dmail does:
    /// each key is off, so such a phone runs as it did.
    #[test]
    fn an_at_device_file_without_the_new_keys() {
        let path = std::env::temp_dir().join(format!("dmail-at-old-{}.toml", std::process::id()));
        let text = "[at]\nport = \"/dev/ttyC0\"\ninterface = \"ccmni0\"\n\
                    modem_sysfs = \"/sys/bus/platform/devices/10209000.modem\"\n";
        fs::write(&path, text).unwrap();
        let at = Device::load(&path).unwrap().at.unwrap();
        fs::remove_file(&path).unwrap();
        assert!(!at.ask_first);
        assert!(at.radio_gate.is_none() && at.before_radio.is_empty());
        assert_eq!(at.radio_timeout, None);
        assert_eq!(at.attach_apn, None);
        assert!(!at.keep_modem_settings && !at.keep_sim_messages);
        assert!(!at.strict_sim && !at.radio_after_pin);
        assert_eq!(at.setup, None);
        assert_eq!(at.cell_ids, None);
        assert_eq!((at.roaming_data, at.voice), (None, None));
    }

    #[test]
    fn reads_the_at_policy_keys() {
        let path =
            std::env::temp_dir().join(format!("dmail-at-policy-{}.toml", std::process::id()));
        let at = "[at]\nport = \"/dev/wwan0at0\"\ninterface = \"ccmni0\"\n";
        fs::write(
            &path,
            format!("{at}cell_ids = false\nroaming_data = false\nvoice = false\n"),
        )
        .unwrap();
        let at = Device::load(&path).unwrap().at.unwrap();
        assert_eq!((at.cell_ids, at.roaming_data), (Some(false), Some(false)));
        assert_eq!(at.voice, Some(false));
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn checks_the_setup_program() {
        let path = std::env::temp_dir().join(format!("dmail-at-setup-{}.toml", std::process::id()));
        let at = "[at]\nport = \"/dev/wwan0at0\"\ninterface = \"ccmni0\"\n";
        fs::write(
            &path,
            format!("{at}setup = \"/usr/lib/example/modem-setup\"\n"),
        )
        .unwrap();
        let device = Device::load(&path).unwrap();
        assert_eq!(
            device.at.unwrap().setup.as_deref(),
            Some("/usr/lib/example/modem-setup")
        );
        fs::write(&path, format!("{at}setup = \"modem-setup\"\n")).unwrap();
        assert!(Device::load(&path).is_err());
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn checks_the_attach_apn() {
        let path = std::env::temp_dir().join(format!("dmail-at-apn-{}.toml", std::process::id()));
        let at = "[at]\nport = \"/dev/wwan0at0\"\ninterface = \"ccmni0\"\n";
        for (text, apn) in [("\"\"", ""), ("\"internet.example\"", "internet.example")] {
            fs::write(&path, format!("{at}attach_apn = {text}\n")).unwrap();
            let device = Device::load(&path).unwrap();
            assert_eq!(device.at.unwrap().attach_apn.as_deref(), Some(apn));
        }
        fs::write(&path, format!("{at}attach_apn = \"a\\\",1\"\n")).unwrap();
        assert!(Device::load(&path).is_err());
        fs::write(&path, format!("{at}attach_apm = \"\"\n")).unwrap();
        assert!(Device::load(&path).is_err());
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn checks_the_radio_timeout() {
        let path = std::env::temp_dir().join(format!("dmail-at-cfun-{}.toml", std::process::id()));
        let at = "[at]\nport = \"/dev/wwan0at0\"\ninterface = \"ccmni0\"\n";
        fs::write(&path, format!("{at}radio_timeout = 60\n")).unwrap();
        let device = Device::load(&path).unwrap();
        assert_eq!(device.at.unwrap().radio_timeout, Some(60));
        for bad in ["0", "301", "-1", "\"60\""] {
            fs::write(&path, format!("{at}radio_timeout = {bad}\n")).unwrap();
            assert!(Device::load(&path).is_err(), "{bad}");
        }
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn asks_first() {
        let text = r#"
[at]
port = "/dev/wwan0at0"
interface = "ccmni0"
ask_first = true
radio_gate = "/run/example/radio-cleared"
before_radio = [["AT+ECAL?", "1"], ["AT+CPIN?", "READY"]]
"#;
        let at = toml::from_str::<Device>(text).unwrap().at.unwrap();
        assert!(at.ask_first);
        assert_eq!(at.radio_gate.as_deref(), Some("/run/example/radio-cleared"));
        assert_eq!(at.before_radio[1], ["AT+CPIN?".to_string(), "READY".into()]);
        let dir = tempfile::tempdir().unwrap();
        let saved = || Settings::load(dir.path()).ask_first(dir.path());
        assert!(!saved().radio_enabled && !saved().data_enabled);
        save(dir.path(), RADIO_ENABLED, 1).unwrap();
        assert!(saved().radio_enabled && !saved().data_enabled);
        save(dir.path(), RADIO_ENABLED, 0).unwrap();
        assert!(!saved().radio_enabled);
        // Without ask_first, nothing saved still means on.
        let fresh = tempfile::tempdir().unwrap();
        assert!(Settings::load(fresh.path()).radio_enabled);
    }

    #[test]
    fn apns_that_fit_an_at_command() {
        for good in ["", "internet", "internet.example", "a-b.c_d", "ims "] {
            assert!(valid_at_apn(good), "{good:?}");
        }
        for bad in [
            "a\"b",
            "x\",\"IP\",\"y",
            "a\r\nAT+CFUN=0",
            "a\\22b",
            "\u{e9}",
            &"x".repeat(101),
        ] {
            assert!(!valid_at_apn(bad), "{bad:?}");
        }
    }

    #[test]
    fn settings_default_and_round_trip() {
        let dir = std::env::temp_dir().join(format!("dmail-settings-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let defaults = Settings {
            data_enabled: true,
            radio_enabled: true,
            delivery_reports: false,
            sim_slot: 1,
            wifi_location: false,
        };
        assert_eq!(Settings::load(&dir), defaults);
        save(&dir, DATA_ENABLED, 0).unwrap();
        save(&dir, RADIO_ENABLED, 0).unwrap();
        save(&dir, DELIVERY_REPORTS, 1).unwrap();
        save(&dir, SIM_SLOT, 2).unwrap();
        save(&dir, WIFI_LOCATION, 1).unwrap();
        let saved = Settings::load(&dir);
        assert_eq!(
            (
                saved.data_enabled,
                saved.radio_enabled,
                saved.delivery_reports,
                saved.sim_slot,
                saved.wifi_location
            ),
            (false, false, true, 2, true)
        );
        save(&dir, SIM_SLOT, 9).unwrap();
        assert_eq!(Settings::load(&dir).sim_slot, 1);
        fs::remove_dir_all(&dir).unwrap();
    }
}
