# dmail

Modem service for Phonewave phones. It talks QMI over QRTR to Qualcomm
modems and SIT to Samsung Shannon modems (the Pixel 6), and replaces
ModemManager on Phonewave devices.

Named after D-Mail: in Steins;Gate, the Phonewave sends text messages.

Status: on aston since 2026-10-21, as `dmail.service`: `Modem1`, `Data1` and
`Messages1` on the system bus, with reconnect and the data toggle, delivery
reports, archive, blocking, search and the SIM slot setting; `Voice1`; and
`Location1`, the modem's GNSS engine, since 2026-11-18. Denial's
shell and the Messages app (denial-apps) read it. `dmailctl` talks QMI
directly, for bring-up.

## Install

`make install` (PREFIX=/usr) installs `dmail`, `dmailctl`, the unit,
`modem-setup`, the bus policy, a sysusers file for the `dmail` group, and a
GeoClue drop-in that reads dmail's NMEA socket and leaves Wi-Fi location to
the user (off until `Location1.SetWifiLocation`). The unit starts it at
boot; the bus does not start it. The phone's boot image carries the device
file in its tail, from `devices/<codename>/boot/tail/dmail/device.toml`, and
`/etc/dmail/device.toml` overrides it. Without a device file dmail stays off
the bus and waits: apps see no modem. The phone's user is in `dmail`.
Processes started before the user joined the group have no access until they
restart: the Denial session, and the user manager (it lingers on aston).

## Decisions

Decided on 2026-10-21.

- One service for `aston` and `roadstr`. What differs per phone goes in
  `devices/<codename>/`.
- What a modem needs before it answers is `modem-setup`, the same on every
  phone (`packaging/modem-setup`). dmail runs it if present and stops if it
  fails. It starts rmtfs and tqftpserv (`../linux-msm`) where the device tree
  gives the modem rmtfs memory.
- Its own D-Bus API, `org.dmail.Modem1`. Not a copy of ModemManager's.
- It replaces ModemManager. The unit conflicts with `ModemManager.service`.
- denial-apps (Dialer, Messages) talk to dmail only. Denial's shell keeps its
  ModemManager code and uses whichever of the two is running.
- IMS and VoLTE are built in. No OpenIMSd, no postmarketOS code.
- Droidloom does no telephony.
- NetworkManager stays for Wi-Fi. dmail owns the modem, every data session on
  it, reconnect included, and the rmnet link: NetworkManager ignores rmnet
  links without ModemManager (tested on aston).
- Cellular DNS goes through systemd-resolved, set per link by dmail.
- New-SMS notifications come from a background service of the Messages app,
  as on Android. dmail never notifies.
- Delivery reports are off by default; a setting turns them on.
- Dual SIM: one SIM at a time, slot 1 by default, chosen once in a setting.
- Archive and the block list live in dmail's store, so every client sees
  them. A blocked sender's messages are kept in a hidden folder, not dropped.
- Rust, with its own QMI codec over QRTR sockets. No libqmi, no libqrtr.

## What it does

The modem firmware runs SIP and call audio. dmail starts the modem and
configures it.

| Job | QMI service |
|---|---|
| Identity, power | DMS |
| SIM, PIN | UIM |
| Registration, signal, operator | NAS |
| Data sessions: internet and IMS, over rmnet on IPA | WDS |
| SMS | WMS |
| Calls | Voice |
| Carrier profile for the SIM | PDC |
| VoLTE setup, IMS data requests, IMS registration | IMS Settings, IMSDCM, IMSA |

Getting the modem to answer is `modem-setup`.

## AT device file

MediaTek phones have an `[at]` section in their device file instead: dmail
talks AT to the modem and runs mobile data on its raw-IP interface. Only
`port` and `interface` are needed. Every other key is off when not set,
and a device file without them works as it always did.

| Key | Not set | What it does |
|---|---|---|
| `port` | required | The AT character device, e.g. `/dev/ttyC0` |
| `interface` | required | The raw-IP network interface, e.g. `ccmni0` |
| `modem_sysfs` | no wait | A sysfs directory whose `state` file says `ready` once the modem is up |
| `setup` | nothing runs | A program, by absolute path, run at the start of each life of the modem before dmail waits for it. 60 s, then it is killed. Exit 0: go on. Exit 3: no modem in this boot, State `failed` and a new try after 10 minutes. Anything else fails |
| `ask_first` | `false` | Without a saved choice the radio and mobile data stay off until someone turns them on |
| `radio_gate` | no gate | A file that must exist for the radio to go on. When it goes away, dmail turns the radio off |
| `before_radio` | `[]` | `[command, field]` pairs sent before each `AT+CFUN=1`. Each answer must have the field, or `""` for any answer, or the radio stays off |
| `radio_timeout` | `10` | Seconds `AT+CFUN` may take, 1 to 300 |
| `attach_apn` | not set | Before each `AT+CFUN=1`, wait for the modem's calibration (`AT+EPOC`) and set this initial attach APN (`AT+EIAAPN`), `""` for the network's choice |
| `keep_modem_settings` | `false` | Set no UE mode (`AT+CEMODE`), initial attach context (`AT+CGDCONT=0`) or access technologies (`AT+ERAT`): the modem keeps its own |
| `keep_sim_messages` | `false` | Leave the messages stored on the SIM there. New messages still arrive |
| `strict_sim` | `false` | Believe the SIM only where it answers clearly. A PIN goes in only while the SIM asks for exactly its PIN with a readable count, and once until the SIM answered again; a PUK never goes in. A SIM that seems to go away or lock for a single poll is held back until the next poll says the same |
| `radio_after_pin` | `false` | Start each life in airplane mode (`AT+CFUN=4`) and read the SIM there, so the PIN can go in first. The radio goes on for the saved choice once the SIM is ready, and counts as on once `AT+CFUN?` says so. If it does not go on, it stays off until asked again |
| `cell_ids` | `true` | `false`: registration reports without the cell's identity (`AT+CREG=1` and the like) |
| `roaming_data` | `true` | `false`: no mobile data while roaming. The data setting is still saved for home |
| `voice` | `true` | `false`: Dial and Answer answer NotSupported, emergency calls included, where calls would have no sound. Hangup still works |

A phone that needs all of them:

```toml
[at]
port = "/dev/wwan0at0"
interface = "ccmni0"
modem_sysfs = "/sys/bus/platform/devices/10209000.modem"
setup = "/usr/lib/example/modem-setup"
ask_first = true
radio_gate = "/run/example/radio-cleared"
before_radio = [["AT+ECAL?", "1"], ["AT+CPIN?", "READY"]]
radio_timeout = 60
attach_apn = ""
keep_modem_settings = true
keep_sim_messages = true
strict_sim = true
radio_after_pin = true
cell_ids = false
roaming_data = false
voice = false
```

The section refuses keys it does not know, so a dmail older than a key
refuses a device file that has it and leaves the modem alone. The keys after
`modem_sysfs` come from the bring-up of a MediaTek MT6833 phone (MD6297
modem). As they are here they have run only against a simulated AT modem,
not yet on a phone, and not on `ivan` or `pissarro`, whose device files set
none of them.

## Devices

| Device | State |
|---|---|
| `aston` | Proven by hand on devices23: both IMEIs, LTE, IPv4, SMS send and receive. rmtfs must serve the board response the modem asks for, from the phone's own private EFS copy, never this repo. With Iliad's VoLTE carrier profile the modem is voice-centric with VoLTE preferred; while IMS is not running, the network rejects packet service with cause 7 about a minute after each LTE attach. Data-centric with voice over 2G/3G, data stayed up: 12 of 12 HTTPS checks over 6 minutes on 4G (2026-10-21) |
| `roadstr` | Waits on the kernel: MPSS PAS, the rmtfs carve-out, Eliza IPA |

## MVP, on aston

SMS, mobile data with a toggle and the network type (2G to 5G), voice as
stubs. Design, approved on 2026-10-21: [DESIGN.md](DESIGN.md).

## Open

- Live checks for the MVP: see [DESIGN.md](DESIGN.md#open).
- IMSDCM message layouts: libqmi may not define them.
- Whether aston's and roadstr's firmware expose the IMS services, and whether
  the carrier offers VoLTE.

## Prior art

[`../qmi-tools`](../qmi-tools): the QMI clients used for aston's bring-up.
