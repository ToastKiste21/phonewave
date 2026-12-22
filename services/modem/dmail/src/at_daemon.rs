//! MediaTek / AT modem backend for dmail.
//!
//! Speaks AT over a character device (e.g. `/dev/ttyC0` from `mtk_ccci`) and
//! brings up raw-IP mobile data on a pre-created netdev (e.g. `ccmni0` over
//! DPMAIF), publishing the exact same D-Bus interfaces as the QMI backend.

use std::cell::Cell;
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use async_channel::{Receiver, Sender};
use async_io::{Async, Timer};
use futures_lite::{StreamExt, future};

use crate::bus::{Call, Command, Error, LocationProps, ModemProps, now};
use crate::config::{self, AtConfig};
use crate::daemon::{self, Daemon};
use crate::netlink::{self, Netlink, RouteWatch};
use crate::sms::pdu;
use crate::{apn, resolved};

const MODEM_READY_WAIT: Duration = Duration::from_secs(30);
const AT_TIMEOUT: Duration = Duration::from_secs(8);
/// Empty reads, 50 ms apart, after which the port counts as gone.
const GONE_AFTER: u32 = 20;
/// Commands in a row without an answer after which dmail opens the port anew.
const SILENT_AFTER: u32 = 3;
const AT_ACTIVATE_TIMEOUT: Duration = Duration::from_secs(25);
const POLL_INTERVAL: Duration = Duration::from_secs(5);
const ROUTE_METRIC: u32 = 10000;
const FIRST_RETRY: Duration = Duration::from_secs(2);
const LAST_RETRY: Duration = Duration::from_secs(60);
/// SMS come as PDUs and at once. The modem may refuse these before the SIM is
/// open, so they go out again once it is.
const SMS_SETUP: [&str; 2] = ["AT+CMGF=0", "AT+CNMI=2,2,0,1,0"];
/// Registration reports with the cell's location and the access technology.
const REGISTRATION: [&str; 3] = ["AT+CREG=2", "AT+CEREG=2", "AT+C5GREG=2"];
/// Registration reports with the state alone: no cell identities.
const REGISTRATION_WITHOUT_CELLS: [&str; 3] = ["AT+CREG=1", "AT+CEREG=1", "AT+C5GREG=1"];
/// The UE mode of operation, which MediaTek modems keep in their NVRAM.
const UE_MODE: &str = "AT+CEMODE=2";
const RADIO_OFF: Duration = Duration::from_secs(2);
/// For `AT+CFUN`, unless the device file says otherwise.
const RADIO_TIMEOUT: Duration = Duration::from_secs(10);
/// Why Dial and Answer are refused without `voice`.
const NO_VOICE: &str = "no voice path on this phone";
/// Up to here for the SIM's answer to `AT+CPIN=`.
const PIN_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_MTU: u32 = 1416;

fn log(what: impl std::fmt::Display) {
    eprintln!("dmail(at): {what}");
}

#[derive(Debug)]
enum Urc {
    Line(String),
    SmsPdu(String),
    StatusReportPdu(String),
}

#[derive(Debug)]
enum AtResult {
    Ok(Vec<String>),
    Err(String),
    Prompt,
}

enum PendingKind {
    Final,
    PromptOrFinal,
}

struct PendingCmd {
    kind: PendingKind,
    lines: Vec<String>,
    reply: Sender<AtResult>,
}

struct AtClient {
    tx_fd: Async<OwnedFd>,
    cmd_tx: Sender<PendingCmd>,
    urc_rx: Receiver<Urc>,
    /// Commands in a row that got no answer.
    silent: Cell<u32>,
}

impl AtClient {
    fn open(ex: &async_executor::LocalExecutor<'static>, port: &str) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(port)?;
        let rx_fd: OwnedFd = file.into();
        let tx_raw = unsafe { libc::fcntl(rx_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if tx_raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let tx_fd = unsafe { std::os::fd::FromRawFd::from_raw_fd(tx_raw) };

        let rx_async = Async::new(rx_fd)?;
        let tx_async = Async::new(tx_fd)?;
        let (cmd_tx, cmd_rx) = async_channel::bounded::<PendingCmd>(4);
        let (urc_tx, urc_rx) = async_channel::unbounded::<Urc>();

        ex.spawn(reader_task(rx_async, cmd_rx, urc_tx)).detach();

        Ok(Self {
            tx_fd: tx_async,
            cmd_tx,
            urc_rx,
            silent: Cell::new(0),
        })
    }

    async fn write_all(&self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let n = self
                .tx_fd
                .write_with(|fd| {
                    let ret =
                        unsafe { libc::write(fd.as_raw_fd(), data.as_ptr().cast(), data.len()) };
                    if ret < 0 {
                        Err(io::Error::last_os_error())
                    } else {
                        Ok(ret as usize)
                    }
                })
                .await?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "short AT write"));
            }
            data = &data[n..];
        }
        Ok(())
    }

    /// Errors name a command without its parameters: a PIN or a number must
    /// not reach the journal or an app.
    async fn cmd_timeout(&self, cmd: &str, timeout: Duration) -> Result<Vec<String>, String> {
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        self.cmd_tx
            .send(PendingCmd {
                kind: PendingKind::Final,
                lines: Vec::new(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| "AT reader stopped".to_string())?;

        let wire = format!("{cmd}\r\n");
        self.write_all(wire.as_bytes())
            .await
            .map_err(|e| format!("write {}: {e}", bare(cmd)))?;

        let res = future::or(async { Some(reply_rx.recv().await) }, async {
            Timer::after(timeout).await;
            None
        })
        .await;
        let silent = self.silent.get() + 1;
        self.silent.set(if res.is_none() { silent } else { 0 });

        match res {
            Some(Ok(AtResult::Ok(lines))) => Ok(lines),
            Some(Ok(AtResult::Err(e))) => Err(e),
            Some(Ok(AtResult::Prompt)) => Err("unexpected prompt".into()),
            Some(Err(_)) => Err("AT reader closed".into()),
            None => Err(format!("timeout waiting for {}", bare(cmd))),
        }
    }

    async fn cmd(&self, cmd: &str) -> Result<Vec<String>, String> {
        self.cmd_timeout(cmd, AT_TIMEOUT).await
    }

    async fn send_sms_pdu(&self, tpdu_len: usize, pdu_hex: &str) -> Result<u8, String> {
        let (prompt_tx, prompt_rx) = async_channel::bounded(1);
        self.cmd_tx
            .send(PendingCmd {
                kind: PendingKind::PromptOrFinal,
                lines: Vec::new(),
                reply: prompt_tx,
            })
            .await
            .map_err(|_| "AT reader stopped".to_string())?;

        let wire = format!("AT+CMGS={tpdu_len}\r");
        self.write_all(wire.as_bytes())
            .await
            .map_err(|e| format!("write CMGS: {e}"))?;

        let got = future::or(async { Some(prompt_rx.recv().await) }, async {
            Timer::after(AT_TIMEOUT).await;
            None
        })
        .await;

        match got {
            Some(Ok(AtResult::Prompt)) => {}
            Some(Ok(AtResult::Err(e))) => return Err(e),
            Some(Ok(AtResult::Ok(_))) => return Err("CMGS completed without prompt".into()),
            Some(Err(_)) => return Err("AT reader closed".into()),
            None => return Err("timeout waiting for CMGS prompt".into()),
        }

        let (done_tx, done_rx) = async_channel::bounded(1);
        self.cmd_tx
            .send(PendingCmd {
                kind: PendingKind::Final,
                lines: Vec::new(),
                reply: done_tx,
            })
            .await
            .map_err(|_| "AT reader stopped".to_string())?;

        let mut body = pdu_hex.as_bytes().to_vec();
        body.push(0x1a); // Ctrl-Z
        self.write_all(&body)
            .await
            .map_err(|e| format!("write CMGS body: {e}"))?;

        let res = future::or(async { Some(done_rx.recv().await) }, async {
            Timer::after(AT_ACTIVATE_TIMEOUT).await;
            None
        })
        .await;

        match res {
            Some(Ok(AtResult::Ok(lines))) => {
                for l in &lines {
                    if let Some(rest) = l.strip_prefix("+CMGS:")
                        && let Some(first) = rest.split(',').next()
                        && let Ok(mr) = first.trim().parse::<u8>()
                    {
                        return Ok(mr);
                    }
                }
                Ok(0)
            }
            Some(Ok(AtResult::Err(e))) => Err(e),
            Some(Ok(AtResult::Prompt)) => Err("unexpected prompt".into()),
            Some(Err(_)) => Err("AT reader closed".into()),
            None => Err("timeout waiting for CMGS result".into()),
        }
    }
}

/// How long `AT+CFUN` may take: the device file's `radio_timeout`, else
/// 10 s.
fn radio_timeout(cfg: &AtConfig) -> Duration {
    cfg.radio_timeout
        .map_or(RADIO_TIMEOUT, |s| Duration::from_secs(s.into()))
}

fn gate_open(cfg: &AtConfig) -> bool {
    cfg.radio_gate
        .as_ref()
        .is_none_or(|p| Path::new(p).exists())
}

/// Whether one field of the answer is `want`, quoted or not.
fn has_field(lines: &[String], want: &str) -> bool {
    want.is_empty()
        || lines
            .iter()
            .any(|l| l.split([':', ',']).any(|f| parse_quoted(f) == want))
}

/// Whether the device file lets the radio go on: its gate is open and the
/// checks before `AT+CFUN=1` pass. Without either, always.
async fn radio_cleared(at: &AtClient, cfg: &AtConfig) -> Result<(), String> {
    if !gate_open(cfg) {
        return Err("the radio is not cleared for use".into());
    }
    for [cmd, want] in &cfg.before_radio {
        let lines = at
            .cmd(cmd)
            .await
            .map_err(|e| format!("radio stays off, {cmd}: {e}"))?;
        if !has_field(&lines, want) {
            return Err(format!("radio stays off, {cmd}: not {want}"));
        }
    }
    Ok(())
}

/// `AT+CFUN=1`, after the device file's attach APN where it has one.
async fn radio_up(at: &AtClient, cfg: &AtConfig) -> Result<(), String> {
    if let Some(apn) = &cfg.attach_apn {
        // MD6297 needs its calibration done and an initial attach APN, or it
        // refuses LTE and registers on 2G. Both live in the modem's RAM only.
        at.cmd_timeout("AT+EPOC", radio_timeout(cfg)).await?;
        at.cmd(&format!(r#"AT+EIAAPN="{apn}",0,"IP","IP",0,"","""#))
            .await?;
        if !gate_open(cfg) {
            return Err("the radio is no longer cleared for use".into());
        }
    }
    at.cmd_timeout("AT+CFUN=1", radio_timeout(cfg))
        .await
        .map(|_| ())
}

/// With `radio_after_pin`, at the start of a life, from `AT+CFUN?` and the
/// saved wish: whether the radio counts as on, and whether to send
/// `AT+CFUN=4`. A radio that is on stays on only if the user wants it;
/// anything but 1 or 4, an error included, becomes airplane mode. The radio
/// is never turned on here.
fn startup_radio(cfun: Option<&[String]>, wish: bool) -> (bool, bool) {
    let is = |want| cfun.is_some_and(|l| has_field(l, want));
    let on = wish && is("1");
    (on, !on && !is("4"))
}

/// The journal's line for a modem state.
fn state_line(p: &ModemProps, wish: bool, on: bool, sim: &str) -> String {
    let onoff = |b| if b { "on" } else { "off" };
    format!(
        "now {} ({}), radio wanted {} and {}, SIM {sim}, PIN tries {}",
        p.state,
        p.technology,
        onoff(wish),
        onoff(on),
        p.pin_retries
    )
}

/// The values of a `+ESIMS:` report, if it is only small numbers.
fn esims_values(line: &str) -> Option<&str> {
    let v = line.strip_prefix("+ESIMS:")?.trim();
    let small = v.len() <= 12
        && v.bytes()
            .all(|b| b.is_ascii_digit() || b == b',' || b == b' ');
    (!v.is_empty() && small).then_some(v)
}

/// A command without its parameters.
fn bare(cmd: &str) -> &str {
    if cmd.starts_with("ATD") {
        return "ATD";
    }
    cmd.split('=').next().unwrap_or(cmd)
}

enum ExpectPdu {
    None,
    Sms,
    StatusReport,
}

fn is_final_error(line: &str) -> bool {
    line == "ERROR"
        || line.starts_with("+CME ERROR:")
        || line.starts_with("+CMS ERROR:")
        || line == "NO CARRIER"
        || line == "BUSY"
        || line == "NO ANSWER"
}

fn is_always_urc(line: &str) -> bool {
    line.starts_with("+EIMSGEO:")
        || line.starts_with("+EWIFIRSSITHRCFG:")
        || line.starts_with("+EDMFAPP:")
        || line.starts_with("+EIND:")
        || line.starts_with("+EUSIM:")
        || line.starts_with("+ESIMIND:")
        || line.starts_with("+ESMLSTATUS:")
        || line.starts_with("+ESIMECC:")
        || line.starts_with("+ECAPABILITY:")
        || line.starts_with("+EGMSS:")
        || line.starts_with("+EPDN:")
        || line.starts_with("+EDRETRY:")
        || line.starts_with("+EIF:")
        || line.starts_with("+CGEV:")
        || line.starts_with("+ECPI:")
        || line.starts_with("+CLIP:")
        || line.starts_with("+CIREPI:")
        || line.starts_with("+CNEMS1:")
        || line.starts_with("+CNEMIU:")
        || line.starts_with("+EWIFIPDNACT:")
        || line.starts_with("+EDSBP:")
        || line.starts_with("+ESBPID:")
        || line.starts_with("+ETESTSIM:")
        || line.starts_with("+ECPIN:")
        || line.starts_with("+ESIMAPP:")
        || line.starts_with("+EPOK:")
        || line.starts_with("+ECEMODE:")
        || line == "RING"
}

async fn reader_task(rx_fd: Async<OwnedFd>, cmd_rx: Receiver<PendingCmd>, urc_tx: Sender<Urc>) {
    let mut pending: Option<PendingCmd> = None;
    let mut expect_pdu = ExpectPdu::None;
    let mut raw_buf = Vec::<u8>::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut zeros = 0;

    loop {
        if pending.is_none()
            && let Ok(cmd) = cmd_rx.try_recv()
        {
            pending = Some(cmd);
        }

        enum Step {
            Read(io::Result<usize>),
            Cmd(Result<PendingCmd, async_channel::RecvError>),
        }

        let step = if pending.is_none() {
            future::or(
                async {
                    Step::Read(
                        rx_fd
                            .read_with(|fd| {
                                let n = unsafe {
                                    libc::read(
                                        fd.as_raw_fd(),
                                        chunk.as_mut_ptr().cast(),
                                        chunk.len(),
                                    )
                                };
                                if n < 0 {
                                    Err(io::Error::last_os_error())
                                } else {
                                    Ok(n as usize)
                                }
                            })
                            .await,
                    )
                },
                async { Step::Cmd(cmd_rx.recv().await) },
            )
            .await
        } else {
            Step::Read(
                rx_fd
                    .read_with(|fd| {
                        let n = unsafe {
                            libc::read(fd.as_raw_fd(), chunk.as_mut_ptr().cast(), chunk.len())
                        };
                        if n < 0 {
                            Err(io::Error::last_os_error())
                        } else {
                            Ok(n as usize)
                        }
                    })
                    .await,
            )
        };

        match step {
            Step::Cmd(Ok(cmd)) => {
                pending = Some(cmd);
                continue;
            }
            Step::Cmd(Err(_)) => break,
            Step::Read(Ok(0)) => {
                // A tty that was hung up reads 0 for good. A wwan port whose
                // modem is gone fails with EIO instead.
                zeros += 1;
                if zeros == GONE_AFTER {
                    log("the AT port went away");
                    break;
                }
                Timer::after(Duration::from_millis(50)).await;
                continue;
            }
            Step::Read(Err(e)) => {
                log(format!("AT read error: {e}"));
                break;
            }
            Step::Read(Ok(n)) => {
                zeros = 0;
                raw_buf.extend_from_slice(&chunk[..n]);
            }
        }
        // Commands are queued before they are written: an answer that beat the
        // queue to this task belongs to the command still in there.
        if pending.is_none() {
            pending = cmd_rx.try_recv().ok();
        }

        // Check for CMGS `> ` prompt before full line termination
        if let Some(p) = &pending
            && matches!(p.kind, PendingKind::PromptOrFinal)
            && (raw_buf.ends_with(b"> ") || raw_buf.ends_with(b"\n>") || raw_buf == b">")
        {
            raw_buf.clear();
            let p = pending.take().unwrap();
            let _ = p.reply.try_send(AtResult::Prompt);
            continue;
        }

        while let Some(pos) = raw_buf.iter().position(|&b| b == b'\n' || b == b'\r') {
            let line_bytes: Vec<u8> = raw_buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line_bytes).trim().to_string();
            if line.is_empty() {
                continue;
            }

            // Pair second line of +CMT / +CDS with its header
            match expect_pdu {
                ExpectPdu::Sms => {
                    expect_pdu = ExpectPdu::None;
                    let _ = urc_tx.try_send(Urc::SmsPdu(line));
                    continue;
                }
                ExpectPdu::StatusReport => {
                    expect_pdu = ExpectPdu::None;
                    let _ = urc_tx.try_send(Urc::StatusReportPdu(line));
                    continue;
                }
                ExpectPdu::None => {}
            }

            if line.starts_with("+CMT:") {
                expect_pdu = ExpectPdu::Sms;
                continue;
            }
            if line.starts_with("+CDS:") {
                expect_pdu = ExpectPdu::StatusReport;
                continue;
            }

            if let Some(p) = pending.as_mut() {
                if line == "OK" {
                    let p = pending.take().unwrap();
                    let _ = p.reply.try_send(AtResult::Ok(p.lines));
                } else if is_final_error(&line) {
                    let p = pending.take().unwrap();
                    let _ = p.reply.try_send(AtResult::Err(line));
                } else if is_always_urc(&line) {
                    let _ = urc_tx.try_send(Urc::Line(line));
                } else {
                    p.lines.push(line);
                }
            } else {
                let _ = urc_tx.try_send(Urc::Line(line));
            }
        }
    }
}

/* ---------- AT response parsers ---------- */

/// With `strict_sim`: whether `+ESIMS:` says a SIM is in. Only an explicit
/// 0 means absent; a blank or partial answer is no card removal.
fn sim_present(lines: &[String]) -> Option<bool> {
    lines
        .iter()
        .find_map(|line| match line.strip_prefix("+ESIMS:")?.trim() {
            "0" => Some(false),
            "1" => Some(true),
            _ => None,
        })
}

fn parse_quoted(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

fn csq_to_percent(rssi: u32) -> u8 {
    if rssi == 99 || rssi > 31 {
        0
    } else {
        ((rssi * 100) / 31).min(100) as u8
    }
}

fn act_to_tech(act: u32) -> &'static str {
    match act {
        0 | 1 | 3 => "2g",
        2 | 4 | 5 | 6 => "3g",
        7 | 9 => "4g",
        10..=13 => "5g",
        _ => "none",
    }
}

/// Parses `+CREG:` / `+CEREG:` / `+C5GREG:` response -> `(stat, act)`.
fn parse_reg(lines: &[String], prefix: &str) -> Option<(u32, Option<u32>)> {
    for l in lines {
        if let Some(rest) = l.strip_prefix(prefix) {
            let parts: Vec<&str> = rest.split(',').map(str::trim).collect();
            if parts.len() >= 2
                && let Ok(stat) = parts[1].parse::<u32>()
            {
                let act = parts.get(4).and_then(|s| s.parse::<u32>().ok());
                return Some((stat, act));
            }
        }
    }
    None
}

/// Parses `+COPS: <mode>[,<format>,<oper>[,<AcT>]]`.
fn parse_cops(lines: &[String]) -> Option<(String, Option<u32>)> {
    for l in lines {
        if let Some(rest) = l.strip_prefix("+COPS:") {
            let parts: Vec<&str> = rest.split(',').map(str::trim).collect();
            if parts.len() >= 3 {
                let oper = parse_quoted(parts[2]);
                let act = parts.get(3).and_then(|s| s.parse::<u32>().ok());
                return Some((oper, act));
            }
        }
    }
    None
}

fn parse_csq(lines: &[String]) -> Option<u8> {
    for l in lines {
        if let Some(rest) = l.strip_prefix("+CSQ:")
            && let Some(first) = rest.split(',').next()
            && let Ok(rssi) = first.trim().parse::<u32>()
        {
            return Some(csq_to_percent(rssi));
        }
    }
    None
}

fn dbm_to_percent(dbm: i32, low: i32, high: i32) -> u8 {
    ((dbm - low) * 100 / (high - low)).clamp(0, 100) as u8
}

/// Parses 3GPP TS 27.007 `+CESQ: rxlev,ber,rscp,ecno,rsrq,rsrp[,ss_rsrq,ss_rsrp,ss_sinr]`.
/// Returns 0..=100 from LTE RSRP (-140..-98 dBm) or 5G NR SS-RSRP (-140..-98 dBm).
fn parse_cesq(lines: &[String]) -> Option<u8> {
    for l in lines {
        if let Some(rest) = l.strip_prefix("+CESQ:") {
            let parts: Vec<&str> = rest.split(',').map(str::trim).collect();
            // LTE RSRP: 0..=97 -> -140 + val dBm (255 = unknown)
            if let Some(rsrp) = parts.get(5).and_then(|s| s.parse::<u32>().ok())
                && rsrp <= 97
            {
                return Some(dbm_to_percent(-140 + rsrp as i32, -140, -98));
            }
            // 5G NR SS-RSRP: 0..=125 -> -156 + val dBm (255 = unknown). 126,
            // -31 dBm or more, is what MD6297 says where there is no 5G cell
            // at all; no phone reads that much.
            if let Some(ss_rsrp) = parts.get(7).and_then(|s| s.parse::<u32>().ok())
                && ss_rsrp <= 125
            {
                return Some(dbm_to_percent(-156 + ss_rsrp as i32, -140, -98));
            }
            // UMTS RSCP: 0..=96 -> -120 + val dBm (255 = unknown)
            if let Some(rscp) = parts.get(2).and_then(|s| s.parse::<u32>().ok())
                && rscp <= 96
            {
                return Some(dbm_to_percent(-120 + rscp as i32, -120, -75));
            }
        }
    }
    None
}

/// Parses MediaTek `+ERAT: <current_rat>,<gprs_status>,<rat_mode>,...` -> `rat_mode`.
fn parse_erat_mode(lines: &[String]) -> Option<u32> {
    for l in lines {
        if let Some(rest) = l.strip_prefix("+ERAT:") {
            let parts: Vec<&str> = rest.split(',').map(str::trim).collect();
            if let Some(mode) = parts.get(2).and_then(|s| s.parse::<u32>().ok()) {
                return Some(mode);
            }
        }
    }
    None
}

/// Parses MediaTek `+EIF: <eif_id>, ifup, <ip_type>, <ipv4>, ...` -> `(eif_id, ccmni_idx, ipv4)`.
/// MediaTek encodes `eif_id = trans_id * 100 + ccmni_idx` (e.g. 1001 -> ccmni1, 1100 -> ccmni0).
fn parse_eif_ifup(line: &str) -> Option<(u32, u32, Option<Ipv4Addr>)> {
    let rest = line.strip_prefix("+EIF:")?;
    let parts: Vec<&str> = rest.split(',').map(str::trim).collect();
    if parts.len() >= 2 && parts[1] == "ifup" {
        let eif_id = parts[0].parse::<u32>().ok()?;
        let ip = parts
            .get(3)
            .and_then(|s| parse_quoted(s).parse::<Ipv4Addr>().ok());
        return Some((eif_id, eif_id % 100, ip));
    }
    None
}

/// Parses MediaTek `+EIF: <eif_id>, ifdown, ...` -> `eif_id`.
fn parse_eif_ifdown(line: &str) -> Option<u32> {
    let rest = line.strip_prefix("+EIF:")?;
    let parts: Vec<&str> = rest.split(',').map(str::trim).collect();
    if parts.len() >= 2 && parts[1] == "ifdown" {
        return parts[0].parse::<u32>().ok();
    }
    None
}

/// Derives the netdev name for DPMAIF channel `idx` from the configured base
/// interface (e.g. `"ccmni0"` + `1` -> `"ccmni1"`).
fn iface_for_eif(base_iface: &str, idx: u32) -> String {
    let prefix = base_iface.trim_end_matches(|c: char| c.is_ascii_digit());
    if prefix.is_empty() {
        base_iface.to_string()
    } else {
        format!("{prefix}{idx}")
    }
}

/// Parses `AT+CMGL=4` PDU-mode listing -> `Vec<(storage_index, pdu_hex)>`.
fn parse_cmgl(lines: &[String]) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let mut pending_idx: Option<u32> = None;
    for l in lines {
        if let Some(rest) = l.strip_prefix("+CMGL:") {
            pending_idx = rest
                .split(',')
                .next()
                .and_then(|s| s.trim().parse::<u32>().ok());
        } else if let Some(idx) = pending_idx.take() {
            let trimmed = l.trim();
            if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
                out.push((idx, trimmed.to_string()));
            }
        }
    }
    out
}

fn parse_cgpaddr(lines: &[String]) -> Option<Ipv4Addr> {
    for l in lines {
        if let Some(rest) = l.strip_prefix("+CGPADDR:") {
            for field in rest.split(',').skip(1) {
                let ip = parse_quoted(field);
                if let Ok(addr) = ip.parse::<Ipv4Addr>() {
                    return Some(addr);
                }
            }
        }
    }
    None
}

/// Parses `+CGCONTRDP: <cid>,<bearer>,<apn>,<ip>,<gw>,<dns1>,<dns2>,...,<mtu>`.
fn parse_cgcontrdp(lines: &[String]) -> (Vec<Ipv4Addr>, Option<u32>) {
    let mut dns = Vec::new();
    let mut mtu = None;
    for l in lines {
        if let Some(rest) = l.strip_prefix("+CGCONTRDP:") {
            let parts: Vec<&str> = rest.split(',').map(str::trim).collect();
            for idx in [5usize, 6usize] {
                if let Some(f) = parts.get(idx)
                    && let Ok(ip) = parse_quoted(f).parse::<Ipv4Addr>()
                    && !dns.contains(&ip)
                {
                    dns.push(ip);
                }
            }
            if let Some(f) = parts.get(11)
                && let Ok(m) = f.parse::<u32>()
                && (576..=3000).contains(&m)
            {
                mtu = Some(m);
            }
        }
    }
    (dns, mtu)
}

fn parse_cnum(lines: &[String]) -> Option<String> {
    for l in lines {
        if let Some(rest) = l.strip_prefix("+CNUM:") {
            let parts: Vec<&str> = rest.split(',').map(str::trim).collect();
            if let Some(num_field) = parts.get(1) {
                let mut num = parse_quoted(num_field);
                let num_type = parts
                    .get(2)
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(129);
                if !num.is_empty() {
                    if num_type == 145 && !num.starts_with('+') {
                        num.insert(0, '+');
                    }
                    return Some(num);
                }
            }
        }
    }
    None
}

/// The SIM as dmail acts on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SimSeen {
    Absent,
    Locked,
    Ready,
    /// No clear answer: busy, garbled, PIN2 and the like.
    Unclear,
}

impl SimSeen {
    fn name(self) -> &'static str {
        match self {
            SimSeen::Absent => "absent",
            SimSeen::Locked => "locked",
            SimSeen::Ready => "ready",
            SimSeen::Unclear => "unclear",
        }
    }
}

/// Once a SIM answered clearly in a life, it becomes absent, locked or
/// unclear only when the next read says the same. Ready counts at once, and
/// so does a read right after a PIN.
#[derive(Default)]
struct Damper {
    clear_once: bool,
    seen: Option<SimSeen>,
    doubt: Option<SimSeen>,
}

impl Damper {
    fn judge(&mut self, now: SimSeen, fresh: bool) -> bool {
        let take = fresh
            || !self.clear_once
            || now == SimSeen::Ready
            || self.seen == Some(now)
            || self.doubt == Some(now);
        if take {
            self.seen = Some(now);
            self.doubt = None;
            self.clear_once |= now != SimSeen::Unclear;
        } else {
            self.doubt = Some(now);
        }
        take
    }
}

/// What `AT+CPIN?` says, word for word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cpin {
    Ready,
    Pin,
    Puk,
    /// PIN2, PUK2, PH-SIM, PH-NET and the like.
    Other,
}

fn parse_cpin(lines: &[String]) -> Option<Cpin> {
    let v = lines.iter().find_map(|l| l.strip_prefix("+CPIN:"))?.trim();
    Some(match v {
        "READY" => Cpin::Ready,
        "SIM PIN" => Cpin::Pin,
        "SIM PUK" => Cpin::Puk,
        _ => Cpin::Other,
    })
}

/// The SIM's lock as published: `locked` with the PIN's tries left, or with
/// 0 for the PUK.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lock {
    Free,
    Pin(u32),
    Puk,
}

/// With `strict_sim`: the lock, where `AT+CPIN?` and the tries left say it
/// clearly. A PIN without a readable count, or with none left, is unclear.
fn lock_of(cpin: Option<Cpin>, tries: Option<u32>) -> Option<Lock> {
    match cpin? {
        Cpin::Ready => Some(Lock::Free),
        Cpin::Pin => tries.filter(|&n| n >= 1).map(Lock::Pin),
        Cpin::Puk => Some(Lock::Puk),
        Cpin::Other => None,
    }
}

enum PinFailure {
    /// The SIM says the PIN is wrong.
    Wrong,
    /// The modem refused the entry for another reason.
    Refused,
    /// No answer: whether the SIM took the PIN is unknown.
    Unknown,
}

fn pin_failure(e: &str) -> PinFailure {
    match e.strip_prefix("+CME ERROR:").map(str::trim) {
        Some("16" | "incorrect password") => PinFailure::Wrong,
        Some(_) => PinFailure::Refused,
        None if e == "ERROR" => PinFailure::Refused,
        None => PinFailure::Unknown,
    }
}

fn parse_epinc(lines: &[String]) -> Option<u32> {
    for l in lines {
        if let Some(rest) = l.strip_prefix("+EPINC:")
            && let Some(first) = rest.split(',').next()
            && let Ok(retries) = first.trim().parse::<u32>()
        {
            return Some(retries);
        }
    }
    None
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    let s = hex.trim();
    if s.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for i in (0..bytes.len()).step_by(2) {
        let pair = std::str::from_utf8(&bytes[i..i + 2]).ok()?;
        out.push(u8::from_str_radix(pair, 16).ok()?);
    }
    Some(out)
}

fn encode_hex(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len() * 2);
    for b in data {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02X}");
    }
    s
}

/// Friendly operator name from `serviceproviders.xml` when `AT+COPS?` returns numeric PLMN.
fn operator_name_from_plmn(plmn: &str) -> Option<String> {
    if plmn.len() < 5 || !plmn.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mcc: u16 = plmn[..3].parse().ok()?;
    let mnc: u16 = plmn[3..].parse().ok()?;
    let xml = fs::read_to_string(apn::PROVIDERS).ok()?;
    let options = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let doc = roxmltree::Document::parse_with_options(&xml, options).ok()?;
    for gsm in doc.descendants().filter(|n| n.has_tag_name("gsm")) {
        let matches = gsm
            .children()
            .filter(|n| n.has_tag_name("network-id"))
            .any(|id| {
                id.attribute("mcc").and_then(|v| v.parse::<u16>().ok()) == Some(mcc)
                    && id.attribute("mnc").and_then(|v| v.parse::<u16>().ok()) == Some(mnc)
            });
        if matches
            && let Some(name) = gsm
                .parent()
                .and_then(|p| p.children().find(|n| n.has_tag_name("name")))
                .and_then(|n| n.text())
        {
            return Some(name.to_string());
        }
    }
    None
}

/* ---------- Voice call tracking ---------- */

#[derive(Clone, Debug)]
struct TrackedCall {
    id: u8,
    number: String,
    incoming: bool,
    state: String,
    started: i64,
    connected: i64,
    declined: bool,
}

fn clcc_state_name(stat: u8) -> &'static str {
    match stat {
        0 => "active",
        1 => "held",
        2 => "dialing",
        3 => "alerting",
        4 => "incoming",
        5 => "waiting",
        _ => "ending",
    }
}

fn parse_clcc(lines: &[String]) -> Vec<(u8, bool, String, String)> {
    let mut out = Vec::new();
    for l in lines {
        if let Some(rest) = l.strip_prefix("+CLCC:") {
            let parts: Vec<&str> = rest.split(',').map(str::trim).collect();
            if parts.len() >= 4
                && let (Ok(id), Ok(dir), Ok(stat)) = (
                    parts[0].parse::<u8>(),
                    parts[1].parse::<u8>(),
                    parts[2].parse::<u8>(),
                )
            {
                let mut number = parts.get(5).map(|s| parse_quoted(s)).unwrap_or_default();
                let ntype = parts
                    .get(6)
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(129);
                if ntype == 145 && !number.is_empty() && !number.starts_with('+') {
                    number.insert(0, '+');
                }
                out.push((id, dir == 1, clcc_state_name(stat).to_string(), number));
            }
        }
    }
    out
}

fn to_bus_call(t: &TrackedCall) -> Call {
    (
        t.id,
        t.number.clone(),
        if t.incoming { "in" } else { "out" }.to_string(),
        t.state.clone(),
        t.connected,
    )
}

/* ---------- Data session state ---------- */

struct DataSession {
    iface: String,
    eif_id: Option<u32>,
    apn: String,
    address: Ipv4Addr,
    dns: Vec<Ipv4Addr>,
    mtu: u32,
    since: i64,
}

struct AtLife {
    cfg: AtConfig,
    at: AtClient,
    nl: Netlink,
    props: ModemProps,
    imsi: Option<String>,
    rat_configured: bool,
    /// With `radio_after_pin`: `AT+CFUN=1` confirmed in this life. The saved
    /// wish is `settings.radio_enabled`: the radio follows it once the SIM
    /// is ready.
    radio_on: bool,
    /// With `radio_after_pin`: why the radio did not go on for the wish.
    /// Until the user asks again, it stays off and `RadioPowered` is false.
    radio_error: Option<String>,
    /// With `radio_after_pin` and the radio off: the SIM was read since it
    /// last changed.
    sim_read: bool,
    /// With `strict_sim`: an `AT+CPIN=` whose outcome nobody knows, or tries
    /// left that could not be read: no PIN goes to the SIM until it answered
    /// both cleanly. Kept across lives: a modem that stopped answering
    /// starts a new one.
    pin_blocked: Rc<Cell<bool>>,
    /// The SIM's last answer was unclear, and the journal said so.
    sim_unclear: bool,
    /// With `strict_sim`: holds back a SIM that flickers.
    damper: Damper,
    /// What the SIM said last, for the journal.
    sim_said: &'static str,
    /// The last state line in the journal.
    told: String,
    pending_urcs: VecDeque<Urc>,
    session: Option<DataSession>,
    dns_default: Option<bool>,
    retry_delay: Duration,
    retry_at: Option<Instant>,
    calls: Vec<TrackedCall>,
}

enum End {
    Stop,
    Restart,
    /// `setup` says there is no modem in this boot.
    NoModem(String),
}

/// `setup`'s exit code for "no modem in this boot".
const NO_MODEM_EXIT: i32 = 3;
/// Then dmail tries again after this long, or when asked to restart.
const NO_MODEM_WAIT: Duration = Duration::from_secs(600);

/// While there is no modem: answers what it can, until the wait is over or
/// a restart is asked for (true), or dmail is told to stop (false).
async fn idle(d: &mut Daemon<'_>, wait: Duration) -> bool {
    enum Idle {
        Cmd(Command),
        Over,
        Stop,
    }
    let until = Instant::now() + wait;
    let no = || Error::NotReady("no modem in this boot".into());
    loop {
        let next = {
            let commands = &d.commands;
            let signals = &mut d.signals;
            future::or(
                future::or(
                    async { commands.recv().await.map_or(Idle::Stop, Idle::Cmd) },
                    async {
                        signals.next().await;
                        Idle::Stop
                    },
                ),
                async {
                    Timer::at(until).await;
                    Idle::Over
                },
            )
            .await
        };
        let cmd = match next {
            Idle::Cmd(cmd) => cmd,
            Idle::Over => return true,
            Idle::Stop => return false,
        };
        let failed = |d: &Daemon<'_>, radio: bool| {
            d.publish_modem(&ModemProps {
                state: if radio { "failed" } else { "off" }.into(),
                radio_powered: radio,
                ..ModemProps::starting(d.settings.sim_slot)
            });
        };
        match cmd {
            Command::UnlockPin(_, reply)
            | Command::Reconnect(reply)
            | Command::RestartRadio(reply)
            | Command::Answer(_, reply)
            | Command::Hangup(_, reply)
            | Command::SendDtmf(_, _, reply)
            | Command::Hold(_, _, reply)
            | Command::LocationStart(_, reply) => {
                let _ = reply.try_send(Err(no()));
            }
            Command::Dial(_, reply) => {
                let _ = reply.try_send(Err(no()));
            }
            Command::SetData(on, reply) => {
                d.settings.data_enabled = on;
                d.save(config::DATA_ENABLED, on.into());
                let _ = reply.try_send(Ok(()));
                d.publish_data(if on { "failed" } else { "off" });
            }
            Command::SetRadioPower(on, reply) => {
                d.settings.radio_enabled = on;
                d.save(config::RADIO_ENABLED, on.into());
                let _ = reply.try_send(Ok(()));
                failed(d, on);
            }
            Command::Restart(reply) => {
                let _ = reply.try_send(Ok(()));
                log("starting the modem over, as asked");
                return true;
            }
            Command::SetSimSlot(slot, reply) => {
                d.set_sim_slot(slot);
                let _ = reply.try_send(Ok(()));
                failed(d, d.settings.radio_enabled);
            }
            Command::SetDeliveryReports(on, reply) => d.set_delivery_reports(on, reply).await,
            Command::Send(id) => daemon::fail_send(&d.bus, &d.store, id).await,
            Command::LocationStop(name, reply) => {
                d.location.remove(&name);
                let _ = reply.try_send(Ok(()));
            }
            Command::NameLost(name) => {
                d.location.remove(&name);
            }
            Command::Unlocked => {}
        }
    }
}

async fn wait_modem_ready(sysfs: &str) -> Result<(), String> {
    let state_path = Path::new(sysfs).join("state");
    let deadline = Instant::now() + MODEM_READY_WAIT;
    loop {
        if let Ok(s) = fs::read_to_string(&state_path)
            && s.trim() == "ready"
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "modem did not reach ready at {}",
                state_path.display()
            ));
        }
        Timer::after(Duration::from_millis(250)).await;
    }
}

pub async fn run(mut d: Daemon<'_>) -> Result<(), String> {
    let cfg = d.device.at.clone().expect("at config present");
    d.bus
        .update_location(|p| *p = LocationProps::with_state("unavailable"));

    let mut crashes = VecDeque::new();
    let pin_blocked = Rc::new(Cell::new(false));
    loop {
        match life(&mut d, &cfg, pin_blocked.clone()).await {
            Ok(End::Stop) => return Ok(()),
            Ok(End::Restart) => {
                log("restarting modem backend as asked");
                crashes.clear();
            }
            Ok(End::NoModem(why)) => {
                log(format!(
                    "failed: no modem in this boot ({why}), next try in {} s",
                    NO_MODEM_WAIT.as_secs()
                ));
                d.bus.publish_modem(&ModemProps {
                    state: "failed".into(),
                    radio_powered: d.settings.radio_enabled,
                    ..ModemProps::starting(d.settings.sim_slot)
                });
                d.bus.update_data(|p| {
                    p.end_session();
                    p.state = "failed".into();
                });
                if !idle(&mut d, NO_MODEM_WAIT).await {
                    return Ok(());
                }
                crashes.clear();
            }
            Err(e) => {
                log(format!("failed: {e}"));
                let props = ModemProps {
                    state: "failed".into(),
                    ..ModemProps::starting(d.settings.sim_slot)
                };
                d.bus.publish_modem(&props);
                d.bus.update_data(|p| {
                    p.end_session();
                    p.state = "failed".into();
                });
                let now_i = Instant::now();
                crashes.push_back(now_i);
                crashes.retain(|&t| now_i.duration_since(t) < Duration::from_secs(600));
                let wait = if crashes.len() >= 3 {
                    Duration::from_secs(30)
                } else {
                    Duration::from_secs(3)
                };
                let stop = future::or(
                    async {
                        Timer::after(wait).await;
                        false
                    },
                    async {
                        d.signals.next().await;
                        true
                    },
                )
                .await;
                if stop {
                    return Ok(());
                }
            }
        }
    }
}

async fn life(
    d: &mut Daemon<'_>,
    cfg: &AtConfig,
    pin_blocked: Rc<Cell<bool>>,
) -> Result<End, String> {
    let mut props = ModemProps::starting(d.settings.sim_slot);
    d.bus.publish_modem(&props);
    d.bus.update_data(|p| {
        p.enabled = d.settings.data_enabled;
        p.end_session();
        p.state = if d.settings.data_enabled {
            "connecting"
        } else {
            "off"
        }
        .into();
    });

    if let Some(setup) = &cfg.setup {
        match daemon::run_setup_at(setup).await {
            Ok(()) => {}
            Err((Some(NO_MODEM_EXIT), _)) => {
                return Ok(End::NoModem(format!("{setup}: exit 3")));
            }
            Err((_, e)) => return Err(e),
        }
    }
    if let Some(sysfs) = &cfg.modem_sysfs {
        log(format!("waiting for modem ready ({sysfs})"));
        wait_modem_ready(sysfs).await?;
    }

    let at = AtClient::open(d.ex, &cfg.port).map_err(|e| format!("open {}: {e}", cfg.port))?;
    let nl = Netlink::new().map_err(|e| format!("netlink: {e}"))?;
    let mut routes = RouteWatch::new().ok();

    log(format!(
        "opened AT port {}, interface {}",
        cfg.port, cfg.interface
    ));

    // Basic AT initialization
    let reg = if cfg.cell_ids.unwrap_or(true) {
        REGISTRATION
    } else {
        REGISTRATION_WITHOUT_CELLS
    };
    for init in [
        "ATE0",
        "AT+CMEE=2",
        UE_MODE,
        reg[0],
        reg[1],
        reg[2],
        SMS_SETUP[0],
        SMS_SETUP[1],
        "AT+CLIP=1",
        "AT+COPS=3,0",
    ] {
        if init == UE_MODE && cfg.keep_modem_settings {
            continue;
        }
        if let Err(e) = at.cmd(init).await {
            log(format!("init {init}: {e}"));
        }
    }

    // With radio_after_pin, off is airplane mode (4), not the 0 a modem
    // starts with: MD6297 reads the SIM only after its first AT+CFUN. The
    // radio itself never goes on here: refresh_modem turns it on for the
    // saved wish once the SIM is ready, which with a PIN is after the user
    // entered it.
    let cfun = at.cmd("AT+CFUN?").await.ok();
    log(format!(
        "radio at the start: {}",
        cfun.as_deref()
            .and_then(|l| l.iter().find_map(|l| l.strip_prefix("+CFUN:")))
            .map_or("unreadable", str::trim)
    ));
    let mut radio_on = false;
    if cfg.radio_after_pin {
        let (on, airplane) = startup_radio(cfun.as_deref(), d.settings.radio_enabled);
        radio_on = on;
        if airplane {
            match at.cmd_timeout("AT+CFUN=4", radio_timeout(cfg)).await {
                Ok(_) => log("airplane mode (AT+CFUN=4)"),
                Err(e) => log(format!("AT+CFUN=4: {e}")),
            }
        }
    }
    // Else bring RF online (or off if airplane mode was saved). A radio the
    // device file does not clear stays off until it is asked for again.
    else if let Some(lines) = cfun {
        let is_on = lines.iter().any(|l| l.contains("+CFUN: 1"));
        if d.settings.radio_enabled && !is_on {
            match radio_cleared(&at, cfg).await {
                Err(e) => {
                    log(e);
                    d.settings.radio_enabled = false;
                }
                Ok(()) => {
                    if let Err(e) = radio_up(&at, cfg).await {
                        log(format!("AT+CFUN=1: {e}"));
                    }
                }
            }
        } else if !d.settings.radio_enabled && is_on {
            if let Err(e) = at.cmd_timeout("AT+CFUN=4", radio_timeout(cfg)).await {
                log(format!("AT+CFUN=4: {e}"));
            }
        }
    }

    props.radio_powered = d.settings.radio_enabled;
    props.state = if d.settings.radio_enabled || cfg.radio_after_pin {
        "starting"
    } else {
        "off"
    }
    .into();
    let mut st = AtLife {
        cfg: cfg.clone(),
        at,
        nl,
        props,
        imsi: None,
        rat_configured: false,
        radio_on,
        radio_error: None,
        sim_read: false,
        pin_blocked,
        sim_unclear: false,
        damper: Damper::default(),
        sim_said: "unread",
        told: String::new(),
        pending_urcs: VecDeque::new(),
        session: None,
        dns_default: None,
        retry_delay: FIRST_RETRY,
        retry_at: None,
        calls: Vec::new(),
    };

    st.refresh_modem(d).await;
    st.maybe_connect_data(d).await;
    // A point in time, not a pause after the last event: each client that
    // leaves the bus is an event, and would put the poll off for good.
    let mut poll_at = Instant::now() + POLL_INTERVAL;

    enum Ev {
        Urc(Urc),
        Cmd(Command),
        Routes,
        Tick,
        Gone,
        Stop,
    }

    loop {
        if let Some(urc) = st.pending_urcs.pop_front() {
            st.on_urc(d, urc).await;
            continue;
        }
        if st.at.silent.get() >= SILENT_AFTER {
            st.disconnect_data(d, "disconnected").await;
            return Err("the modem no longer answers".into());
        }

        let due = st.retry_at.map_or(poll_at, |t| t.min(poll_at));

        let ev = {
            let urc_rx = &st.at.urc_rx;
            let commands = &d.commands;
            let signals = &mut d.signals;
            let routes_ref = &mut routes;

            future::or(
                future::or(
                    async { urc_rx.recv().await.map_or(Ev::Gone, Ev::Urc) },
                    async { commands.recv().await.map_or(Ev::Stop, Ev::Cmd) },
                ),
                future::or(
                    async {
                        signals.next().await;
                        Ev::Stop
                    },
                    future::or(
                        async {
                            match routes_ref {
                                Some(r) => {
                                    let _ = r.changed().await;
                                    Ev::Routes
                                }
                                None => future::pending().await,
                            }
                        },
                        async {
                            Timer::at(due).await;
                            Ev::Tick
                        },
                    ),
                ),
            )
            .await
        };

        match ev {
            Ev::Stop => {
                st.disconnect_data(d, "off").await;
                return Ok(End::Stop);
            }
            Ev::Gone => {
                st.disconnect_data(d, "disconnected").await;
                return Err("the modem went away".into());
            }
            Ev::Routes => {
                st.sync_dns(d).await;
            }
            Ev::Tick => {
                poll_at = Instant::now() + POLL_INTERVAL;
                if st.radio(d) && !gate_open(&st.cfg) {
                    log("the radio is no longer cleared for use: turning it off");
                    if st.cfg.radio_after_pin {
                        st.radio_on = false;
                        st.radio_error = Some("the radio is not cleared for use".into());
                        st.sim_read = false;
                    } else {
                        d.settings.radio_enabled = false;
                    }
                    st.disconnect_data(d, "off").await;
                    if let Err(e) = st.at.cmd_timeout("AT+CFUN=4", radio_timeout(&st.cfg)).await {
                        log(format!("AT+CFUN=4: {e}"));
                    }
                }
                st.refresh_modem(d).await;
                if let Some(at_t) = st.retry_at
                    && Instant::now() >= at_t
                {
                    st.retry_at = None;
                }
                st.maybe_connect_data(d).await;
            }
            Ev::Urc(urc) => {
                st.on_urc(d, urc).await;
            }
            Ev::Cmd(cmd) => {
                if let Some(end) = st.on_command(d, cmd).await {
                    return Ok(end);
                }
            }
        }
    }
}

impl AtLife {
    async fn refresh_modem(&mut self, d: &Daemon<'_>) {
        self.refresh(d, false).await;
    }

    /// Reads the modem and publishes what it says. `fresh`: right after a
    /// PIN, when what the SIM says counts at once.
    async fn refresh(&mut self, d: &Daemon<'_>, fresh: bool) {
        let wish = d.settings.radio_enabled;
        self.props.radio_powered = wish && self.radio_error.is_none();
        if self.cfg.radio_after_pin && !self.radio_on && !self.sim_read {
            // The SIM answers in airplane mode too: its PIN can go in first.
            let Some(seen) = self.read_sim_lock(fresh).await else {
                return;
            };
            self.sim_read = seen != SimSeen::Unclear;
            self.props.state = match seen {
                SimSeen::Absent => "no-sim",
                SimSeen::Locked => "locked",
                SimSeen::Ready | SimSeen::Unclear if !wish => "off",
                SimSeen::Ready if self.radio_error.is_some() => "off",
                SimSeen::Ready => "searching",
                SimSeen::Unclear => "starting",
            }
            .into();
            if seen == SimSeen::Absent {
                self.props.pin_retries = 0;
            }
            if self.props.state == "searching" {
                // The SIM is ready and the user wants the radio: once.
                self.publish(d);
                let _ = self.turn_radio_on().await;
                self.props.radio_powered = wish && self.radio_error.is_none();
                if self.radio_error.is_some() {
                    self.props.state = "off".into();
                }
            }
        }
        if !self.radio(d) {
            if !self.cfg.radio_after_pin {
                self.props.state = "off".into();
            }
            self.props.technology = "none".into();
            self.props.signal = 0;
            self.props.operator.clear();
            self.props.roaming = false;
            self.props.attached = false;
            self.publish(d);
            return;
        }
        // 1. SIM presence & PIN state
        let Some(seen) = self.read_sim_lock(fresh).await else {
            return;
        };
        if seen == SimSeen::Unclear {
            if !self.sim_unclear {
                log("the SIM's answer is unclear: checking again on the next poll");
                self.sim_unclear = true;
            }
            self.props.state = "searching".into();
            self.props.attached = false;
            self.publish(d);
            return;
        }
        self.sim_unclear = false;
        if seen == SimSeen::Absent {
            self.props.state = "no-sim".into();
            self.props.technology = "none".into();
            self.props.signal = 0;
            self.props.operator.clear();
            self.props.roaming = false;
            self.props.attached = false;
            self.props.pin_retries = 0;
            self.props.number.clear();
            self.imsi = None;
            self.rat_configured = false;
            self.publish(d);
            if self.session.is_some() {
                self.disconnect_data(d, "disconnected").await;
            }
            return;
        }

        if seen == SimSeen::Locked {
            self.props.state = "locked".into();
            self.props.attached = false;
            // A clear lock, so no flicker: the session cannot go on.
            if self.cfg.strict_sim && self.session.is_some() {
                self.disconnect_data(d, "disconnected").await;
            }
            self.publish(d);
            return;
        }

        // Read IMSI, own number, and drain any stored SMS once after SIM ready
        if self.imsi.is_none() {
            if let Ok(lines) = self.at.cmd("AT+CIMI").await
                && let Some(imsi) = lines
                    .iter()
                    .find(|l| l.len() >= 14 && l.bytes().all(|b| b.is_ascii_digit()))
            {
                log("SIM ready");
                self.imsi = Some(imsi.clone());
            }
            if let Ok(lines) = self.at.cmd("AT+CNUM").await
                && let Some(num) = parse_cnum(&lines)
            {
                self.props.number = num;
            }
            for setup in SMS_SETUP {
                if let Err(e) = self.at.cmd(setup).await {
                    log(format!("{setup}: {e}"));
                }
            }
            if !self.cfg.keep_sim_messages {
                self.drain_stored_sms(d).await;
            }
        }

        // Configure initial EPS attach APN and enable 5G/4G/3G/2G RAT mode
        // once, where the modem's own settings may change.
        if !self.cfg.keep_modem_settings && self.imsi.is_some() && !self.rat_configured {
            self.rat_configured = true;
            let apn_name = self.pick_apn();
            if !apn_name.is_empty() {
                let _ = self
                    .at
                    .cmd(&format!(r#"AT+CGDCONT=0,"IP","{apn_name}""#))
                    .await;
            }
            let current_mode = self
                .at
                .cmd("AT+ERAT?")
                .await
                .ok()
                .and_then(|l| parse_erat_mode(&l));
            if current_mode != Some(22) {
                if self.at.cmd("AT+ERAT=22").await.is_ok() {
                    log("enabled 5G/4G/3G/2G RAT mode (AT+ERAT=22)");
                } else if self.at.cmd("AT+ERAT=6").await.is_ok() {
                    log("enabled 4G/3G/2G RAT mode (AT+ERAT=6)");
                }
            }
        }

        // 2. Registration status (5G -> 4G -> 2G/3G)
        let reg_5g = self
            .at
            .cmd("AT+C5GREG?")
            .await
            .ok()
            .and_then(|l| parse_reg(&l, "+C5GREG:"));
        let reg_4g = self
            .at
            .cmd("AT+CEREG?")
            .await
            .ok()
            .and_then(|l| parse_reg(&l, "+CEREG:"));
        let reg_cs = self
            .at
            .cmd("AT+CREG?")
            .await
            .ok()
            .and_then(|l| parse_reg(&l, "+CREG:"));

        let is_reg = |r: Option<(u32, Option<u32>)>| matches!(r, Some((1 | 5, _)));
        let (registered, roaming, reg_act) = if is_reg(reg_5g) {
            let (s, a) = reg_5g.unwrap();
            (true, s == 5, a.or(Some(12)))
        } else if is_reg(reg_4g) {
            let (s, a) = reg_4g.unwrap();
            (true, s == 5, a.or(Some(7)))
        } else if is_reg(reg_cs) {
            let (s, a) = reg_cs.unwrap();
            (true, s == 5, a)
        } else {
            (false, false, None)
        };

        self.props.state = if registered {
            "registered"
        } else {
            "searching"
        }
        .into();
        self.props.roaming = roaming;
        self.props.attached = is_reg(reg_5g) || is_reg(reg_4g) || is_reg(reg_cs);

        // 3. Operator & technology
        if let Ok(lines) = self.at.cmd("AT+COPS?").await
            && let Some((oper, act)) = parse_cops(&lines)
        {
            self.props.operator = operator_name_from_plmn(&oper).unwrap_or(oper);
            if let Some(a) = act.or(reg_act) {
                self.props.technology = act_to_tech(a).into();
            }
        } else if let Some(a) = reg_act {
            self.props.technology = act_to_tech(a).into();
        } else if !registered {
            self.props.technology = "none".into();
        }

        // 4. Signal strength (prefer +CESQ RSRP/SS-RSRP on 4G/5G, fall back to +CSQ)
        let cesq_sig = self
            .at
            .cmd("AT+CESQ")
            .await
            .ok()
            .and_then(|l| parse_cesq(&l));
        if let Some(sig) = cesq_sig {
            self.props.signal = sig;
        } else if let Ok(lines) = self.at.cmd("AT+CSQ").await
            && let Some(sig) = parse_csq(&lines)
        {
            self.props.signal = sig;
        }

        self.publish(d);
    }

    /// Publishes Modem1 and logs each change of what tells the SIM and radio
    /// story: state, technology, the radio's wish and power, what the SIM
    /// said and the tries left. Never an identity, number, cell or APN.
    fn publish(&mut self, d: &Daemon<'_>) {
        let line = state_line(
            &self.props,
            d.settings.radio_enabled,
            self.radio(d),
            self.sim_said,
        );
        if line != self.told {
            log(&line);
            self.told = line;
        }
        d.bus.publish_modem(&self.props);
    }

    /// Whether the radio is on: with `radio_after_pin` what `AT+CFUN=1`
    /// confirmed, else the saved wish, as dmail always took it.
    fn radio(&self, d: &Daemon<'_>) -> bool {
        if self.cfg.radio_after_pin {
            self.radio_on
        } else {
            d.settings.radio_enabled
        }
    }

    /// With `radio_after_pin`: `AT+CFUN=1` for the user's wish, confirmed
    /// with `AT+CFUN?`. When that fails, back to airplane mode and no new try
    /// until the user asks: a modem that refuses must not be asked every few
    /// seconds.
    async fn turn_radio_on(&mut self) -> Result<(), String> {
        let r = async {
            radio_cleared(&self.at, &self.cfg).await?;
            radio_up(&self.at, &self.cfg).await?;
            if !has_field(&self.at.cmd("AT+CFUN?").await?, "1") {
                return Err("the modem did not confirm its radio on".to_string());
            }
            Ok(())
        }
        .await;
        match r {
            Ok(()) => {
                log("radio on (AT+CFUN=1 confirmed)");
                self.radio_on = true;
                self.radio_error = None;
                self.sim_read = false;
                Ok(())
            }
            Err(e) => {
                log(format!("radio stays off until asked again: {e}"));
                if let Err(e) = self
                    .at
                    .cmd_timeout("AT+CFUN=4", radio_timeout(&self.cfg))
                    .await
                {
                    log(format!("AT+CFUN=4: {e}"));
                }
                self.radio_on = false;
                self.radio_error = Some(e.clone());
                Err(e)
            }
        }
    }

    /// Whether a SIM is in, from `AT+ESIMS?`. Without `strict_sim` as dmail
    /// always read it: an answer without a 1 is no SIM, an error is a SIM.
    /// With it None where the modem cannot tell.
    async fn read_sim(&mut self) -> Option<bool> {
        let lines = self.at.cmd("AT+ESIMS?").await;
        if self.cfg.strict_sim {
            return lines.ok().and_then(|l| sim_present(&l));
        }
        Some(match lines {
            Ok(lines) => lines
                .iter()
                .find_map(|l| {
                    l.strip_prefix("+ESIMS:")
                        .and_then(|r| r.trim().parse::<u32>().ok())
                })
                .is_some_and(|v| v == 1),
            Err(_) => true,
        })
    }

    /// The SIM's presence and lock. With `strict_sim` damped: None when this
    /// read is a change that waits for the next one to say the same. Nothing
    /// is published or changed then, and the SIM is read again on the next
    /// poll.
    async fn read_sim_lock(&mut self, fresh: bool) -> Option<SimSeen> {
        let retries = self.props.pin_retries;
        let sim = self.read_sim().await;
        let lock = if sim == Some(true) {
            self.read_lock().await
        } else {
            None
        };
        let seen = match (sim, lock) {
            (Some(false), _) => SimSeen::Absent,
            (_, Some(Lock::Pin(_) | Lock::Puk)) => SimSeen::Locked,
            (_, Some(Lock::Free)) => SimSeen::Ready,
            _ => SimSeen::Unclear,
        };
        self.sim_said = seen.name();
        if self.cfg.strict_sim && !self.damper.judge(seen, fresh) {
            self.props.pin_retries = retries;
            self.sim_read = false;
            log(format!(
                "SIM {} once, waiting for the next read to say the same",
                seen.name()
            ));
            return None;
        }
        Some(seen)
    }

    /// Whether the SIM waits for its PIN, with the tries left, or its PUK,
    /// and sets the tries left that Modem1 shows.
    ///
    /// Without `strict_sim`, any PIN or PUK prompt is locked and anything
    /// else, an error included, is open. With it, only what the SIM says
    /// clearly counts; None is unclear: the modem cannot tell yet, the SIM
    /// asks for something else (PIN2, PUK2, a SIM or network lock), or it
    /// asks for its PIN with no readable count, as a stale count is never
    /// published.
    async fn read_lock(&mut self) -> Option<Lock> {
        if !self.cfg.strict_sim {
            let lines = self.at.cmd("AT+CPIN?").await.ok();
            let line = lines
                .as_ref()
                .and_then(|ls| ls.iter().find(|l| l.starts_with("+CPIN:")));
            let puk = line.is_some_and(|l| l.contains("SIM PUK"));
            if !line.is_some_and(|l| l.contains("SIM PIN") || puk) {
                self.props.pin_retries = 0;
                return Some(Lock::Free);
            }
            if let Ok(ep) = self.at.cmd("AT+EPINC?").await
                && let Some(r) = parse_epinc(&ep)
            {
                self.props.pin_retries = r;
            }
            return Some(if puk {
                Lock::Puk
            } else {
                Lock::Pin(self.props.pin_retries)
            });
        }
        let cpin = self
            .at
            .cmd("AT+CPIN?")
            .await
            .ok()
            .and_then(|l| parse_cpin(&l));
        let tries = match cpin {
            Some(Cpin::Pin) => self
                .at
                .cmd("AT+EPINC?")
                .await
                .ok()
                .and_then(|l| parse_epinc(&l)),
            _ => None,
        };
        let lock = lock_of(cpin, tries);
        match lock {
            Some(Lock::Free | Lock::Puk) => self.props.pin_retries = 0,
            Some(Lock::Pin(n)) => self.props.pin_retries = n,
            None => {}
        }
        if lock.is_some() {
            self.pin_blocked.set(false);
        }
        lock
    }

    /// With `strict_sim`: one `AT+CPIN=` with the PIN the user typed, only
    /// while the SIM asks for exactly its PIN and has tries left. Never
    /// repeated, stored or logged; a PUK never goes in.
    async fn unlock_pin(&mut self, pin: &str) -> Result<(), Error> {
        if self.pin_blocked.get() {
            return Err(Error::NotReady(
                "the SIM has not answered clearly since the last PIN".into(),
            ));
        }
        let cpin = self.at.cmd("AT+CPIN?").await.ok();
        match cpin.and_then(|l| parse_cpin(&l)) {
            Some(Cpin::Pin) => {}
            Some(Cpin::Puk) => {
                return Err(Error::NotSupported(
                    "the SIM asks for its PUK, which dmail does not enter".into(),
                ));
            }
            Some(Cpin::Ready) => return Err(Error::NotReady("the SIM is not locked".into())),
            _ => {
                return Err(Error::NotReady(
                    "the SIM does not ask for its PIN now".into(),
                ));
            }
        }
        let epinc = self.at.cmd("AT+EPINC?").await.ok();
        match epinc.and_then(|l| parse_epinc(&l)) {
            Some(n @ 1..) => self.props.pin_retries = n,
            _ => {
                return Err(Error::NotReady(
                    "the SIM's tries left cannot be read".into(),
                ));
            }
        }
        let res = self
            .at
            .cmd_timeout(&format!(r#"AT+CPIN="{pin}""#), PIN_TIMEOUT)
            .await;
        match res {
            Ok(_) => {
                log("PIN accepted");
                Ok(())
            }
            Err(e) => match pin_failure(&e) {
                PinFailure::Wrong => {
                    log("PIN refused as wrong");
                    Err(Error::WrongPin("wrong PIN".into()))
                }
                PinFailure::Refused => {
                    log(format!("PIN entry refused: {e}"));
                    Err(Error::Failed(format!("the SIM refused the PIN entry: {e}")))
                }
                PinFailure::Unknown => {
                    self.pin_blocked.set(true);
                    log(format!(
                        "PIN entry without outcome ({e}): no PIN until the SIM answers"
                    ));
                    Err(Error::Failed("the SIM did not answer the PIN entry".into()))
                }
            },
        }
    }

    async fn drain_stored_sms(&self, d: &Daemon<'_>) {
        let Ok(lines) = self.at.cmd("AT+CMGL=4").await else {
            return;
        };
        let stored = parse_cmgl(&lines);
        for (idx, hex) in stored {
            log(format!("draining stored SIM SMS index {idx}"));
            // The SIM's copy goes once the store has the message, not before.
            if self.handle_incoming_pdu(d, &hex, false).await {
                let _ = self.at.cmd(&format!("AT+CMGD={idx}")).await;
            }
        }
    }

    /// The APN for mobile data: the APN file, else the provider database by
    /// the IMSI, else none. It goes into AT+CGDCONT as it is, so a name that
    /// could break the command counts as none from there.
    fn pick_apn(&self) -> String {
        if let Ok(Some(ov)) = config::apn_override(Path::new(config::APN_FILE)) {
            if config::valid_at_apn(&ov) {
                return ov;
            }
            log("APN file: the name cannot go into an AT command, ignored");
        }
        if let Some(imsi) = &self.imsi
            && imsi.len() >= 5
            && let Ok(mcc) = imsi[..3].parse::<u16>()
        {
            // Try 2-digit MNC first, then 3-digit MNC
            if let Ok(mnc2) = imsi[3..5].parse::<u16>()
                && let Some(found) = apn::lookup(mcc, mnc2, None)
                && config::valid_at_apn(&found)
            {
                return found;
            }
            if imsi.len() >= 6
                && let Ok(mnc3) = imsi[3..6].parse::<u16>()
                && let Some(found) = apn::lookup(mcc, mnc3, None)
                && config::valid_at_apn(&found)
            {
                return found;
            }
        }
        String::new()
    }

    async fn maybe_connect_data(&mut self, d: &Daemon<'_>) {
        let roaming_off = self.props.roaming && !self.cfg.roaming_data.unwrap_or(true);
        if !d.settings.data_enabled || !self.radio(d) || roaming_off {
            if self.session.is_some() {
                if roaming_off {
                    log("roaming: mobile data off, as the device file asks");
                }
                self.disconnect_data(d, "off").await;
            }
            return;
        }
        if self.session.is_some() || self.retry_at.is_some() {
            return;
        }
        if self.props.state != "registered" {
            return;
        }

        // Nothing to activate for where the driver has no data path.
        if netlink::index(&self.cfg.interface).is_err() {
            let reason = format!("no {}: the data path is off", self.cfg.interface);
            return self.schedule_retry(d, &reason);
        }

        let apn_name = self.pick_apn();
        log("starting mobile data");
        d.bus.update_data(|p| {
            p.state = "connecting".into();
            p.apn = apn_name.clone();
            p.retry_at = 0;
        });

        match self.activate_pdp(&apn_name).await {
            Ok(sess) => {
                if let Err(e) = self.configure_interface(d, &sess).await {
                    log(format!("interface setup failed: {e}"));
                    let _ = self.at.cmd("AT+CGACT=0,1").await;
                    self.schedule_retry(d, &e);
                    return;
                }
                log(format!("data connected on {} mtu={}", sess.iface, sess.mtu));
                self.retry_delay = FIRST_RETRY;
                self.retry_at = None;
                d.bus.update_data(|p| {
                    p.state = "connected".into();
                    p.interface = sess.iface.clone();
                    p.apn = sess.apn.clone();
                    p.address = sess.address.to_string();
                    p.dns = sess.dns.iter().map(ToString::to_string).collect();
                    p.mtu = sess.mtu;
                    p.since = sess.since;
                    p.retry_at = 0;
                });
                self.session = Some(sess);
                self.sync_dns(d).await;
            }
            Err(e) => {
                log(format!("PDP activation failed: {e}"));
                self.schedule_retry(d, &e);
            }
        }
    }

    async fn activate_pdp(&mut self, apn_name: &str) -> Result<DataSession, String> {
        // Deactivate any leftover PDP context on cid 1 (e.g. after a dmail restart)
        // before reconfiguring CGDCONT, otherwise MOLY returns +CME ERROR: 5847.
        // When cid 1 was actually active, wait briefly for MD1's async LHIF/EIF
        // teardown to finish before reactivating, or the new bearer has no RX path.
        if self.at.cmd("AT+CGACT=0,1").await.is_ok() {
            Timer::after(Duration::from_millis(800)).await;
        }
        // Drain any stale +EIF URCs queued before this activation while preserving
        // non-EIF URCs (such as incoming SMS or calls) for the main event loop.
        while let Ok(urc) = self.at.urc_rx.try_recv() {
            let is_stale_eif = matches!(&urc, Urc::Line(l) if l.starts_with("+EIF:"));
            if !is_stale_eif {
                self.pending_urcs.push_back(urc);
            }
        }
        let _ = self
            .at
            .cmd(&format!(r#"AT+CGDCONT=0,"IP","{apn_name}""#))
            .await;
        self.at
            .cmd(&format!(r#"AT+CGDCONT=1,"IP","{apn_name}""#))
            .await?;

        self.at
            .cmd_timeout("AT+CGACT=1,1", AT_ACTIVATE_TIMEOUT)
            .await?;

        // MediaTek MOLY announces which ccmni<N> channel received the bearer via
        // `+EIF: <trans*100 + N>, ifup, 1, <ip>, 0` either just before or shortly
        // after AT+CGACT=1,1 completes. Wait up to 600 ms to capture it.
        let mut chosen_eif: Option<(u32, u32)> = None;
        let deadline = Instant::now() + Duration::from_millis(600);
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let next = future::or(async { Some(self.at.urc_rx.recv().await) }, async {
                Timer::after(rem).await;
                None
            })
            .await;
            match next {
                Some(Ok(Urc::Line(line))) => {
                    if let Some((eif_id, idx, _ip)) = parse_eif_ifup(&line) {
                        chosen_eif = Some((eif_id, idx));
                        break;
                    }
                    if !line.starts_with("+EIF:") {
                        self.pending_urcs.push_back(Urc::Line(line));
                    }
                }
                Some(Ok(other)) => self.pending_urcs.push_back(other),
                _ => break,
            }
        }

        let addr_lines = self.at.cmd("AT+CGPADDR=1").await?;
        let address =
            parse_cgpaddr(&addr_lines).ok_or_else(|| "no IPv4 address in +CGPADDR".to_string())?;

        let (dns, mtu) = match self.at.cmd("AT+CGCONTRDP=1").await {
            Ok(lines) => parse_cgcontrdp(&lines),
            Err(_) => (Vec::new(), None),
        };

        let (iface, eif_id) = match chosen_eif {
            Some((id, idx)) => {
                let name = iface_for_eif(&self.cfg.interface, idx);
                log(format!("+EIF {id} mapped bearer to {name}"));
                (name, Some(id))
            }
            None => (self.cfg.interface.clone(), None),
        };

        Ok(DataSession {
            iface,
            eif_id,
            apn: apn_name.to_string(),
            address,
            dns,
            mtu: mtu.unwrap_or(DEFAULT_MTU),
            since: now(),
        })
    }

    async fn configure_interface(
        &mut self,
        d: &Daemon<'_>,
        sess: &DataSession,
    ) -> Result<(), String> {
        let _ = self.nl.no_ipv6_addresses(&sess.iface);
        self.nl
            .set_up(&sess.iface, Some(sess.mtu))
            .map_err(|e| format!("link up {}: {e}", sess.iface))?;
        self.nl
            .add_address(&sess.iface, sess.address, 32)
            .map_err(|e| format!("add addr {}: {e}", sess.iface))?;
        self.nl
            .add_default_route(&sess.iface, ROUTE_METRIC)
            .map_err(|e| format!("add default route {}: {e}", sess.iface))?;

        if let Ok(idx) = netlink::index(&sess.iface) {
            self.dns_default = None;
            let dns: Vec<IpAddr> = sess.dns.iter().copied().map(IpAddr::V4).collect();
            if let Err(e) = resolved::set_link(d.bus.connection(), idx, &dns).await {
                log(format!("resolved set_link: {e}"));
            }
        }
        Ok(())
    }

    async fn disconnect_data(&mut self, d: &Daemon<'_>, new_state: &str) {
        if let Some(sess) = self.session.take() {
            if let Ok(idx) = netlink::index(&sess.iface) {
                let _ = resolved::set_default_route(d.bus.connection(), idx, false).await;
                let _ = resolved::set_link(d.bus.connection(), idx, &[]).await;
            }
            let _ = self.nl.del_address(&sess.iface, sess.address, 32);
            let _ = self.nl.set_down(&sess.iface);
            let _ = self.at.cmd("AT+CGACT=0,1").await;
            self.dns_default = None;
        }
        d.bus.update_data(|p| {
            p.end_session();
            p.state = new_state.into();
            p.retry_at = 0;
        });
    }

    fn schedule_retry(&mut self, d: &Daemon<'_>, reason: &str) {
        let delay = self.retry_delay;
        self.retry_delay = (self.retry_delay * 2).min(LAST_RETRY);
        self.retry_at = Some(Instant::now() + delay);
        let at_unix = now() + delay.as_secs() as i64;
        d.bus.update_data(|p| {
            p.end_session();
            p.state = "disconnected".into();
            p.drops = p.drops.saturating_add(1);
            p.retry_at = at_unix;
            p.last_failure = (reason.to_string(), now());
        });
    }

    async fn sync_dns(&mut self, d: &Daemon<'_>) {
        let Some(sess) = &self.session else {
            return;
        };
        let Ok(index) = netlink::index(&sess.iface) else {
            return;
        };
        let routes = match self.nl.default_routes() {
            Ok(r) => r,
            Err(e) => return log(format!("reading routes: {e}")),
        };
        let ours = routes.iter().find(|&&(oif, _)| oif == index);
        let best = ours.is_some_and(|&(_, metric)| {
            routes
                .iter()
                .all(|&(oif, other)| oif == index || other > metric)
        });
        if self.dns_default == Some(best) {
            return;
        }
        match resolved::set_default_route(d.bus.connection(), index, best).await {
            Ok(()) => {
                log(format!(
                    "cellular DNS: {}",
                    if best { "every lookup" } else { "no lookups" }
                ));
                self.dns_default = Some(best);
            }
            Err(e) => log(format!("cellular DNS: {e}")),
        }
    }

    async fn on_urc(&mut self, d: &Daemon<'_>, urc: Urc) {
        match urc {
            Urc::SmsPdu(hex) | Urc::StatusReportPdu(hex) => {
                self.handle_incoming_pdu(d, &hex, true).await;
            }
            Urc::Line(line) => {
                if line == "RING" || line.starts_with("+CLIP:") || line.starts_with("+ECPI:") {
                    self.refresh_calls(d).await;
                } else if line.starts_with("+CGEV: NW PDN DEACT")
                    || parse_eif_ifdown(&line).is_some()
                {
                    if let Some(sess) = &self.session {
                        // Ignore stale ifdown for a different EIF transaction ID
                        if let Some(down_id) = parse_eif_ifdown(&line)
                            && let Some(cur_id) = sess.eif_id
                            && down_id != cur_id
                        {
                            return;
                        }
                        // Confirm cid 1 is actually deactivated (ignore stale ifdown
                        // queued by our own AT+CGACT=0,1 during activation).
                        let still_active = self
                            .at
                            .cmd("AT+CGACT?")
                            .await
                            .ok()
                            .is_some_and(|ls| ls.iter().any(|l| l.trim() == "+CGACT: 1,1"));
                        if !still_active {
                            log("the network deactivated the data bearer");
                            self.disconnect_data(d, "disconnected").await;
                            if d.settings.data_enabled {
                                self.schedule_retry(d, "network deactivated PDP");
                            }
                        }
                    }
                } else if line.starts_with("+CREG:")
                    || line.starts_with("+CEREG:")
                    || line.starts_with("+C5GREG:")
                    || line.starts_with("+EUSIM:")
                    || line.starts_with("+ESIMIND:")
                    || (self.cfg.strict_sim && line.starts_with("+ESIMS:"))
                {
                    if line.starts_with("+ESIMS:") {
                        log(format!(
                            "SIM report {}",
                            esims_values(&line).unwrap_or("(odd)")
                        ));
                    }
                    self.sim_read = false;
                    self.refresh_modem(d).await;
                    self.maybe_connect_data(d).await;
                }
            }
        }
    }

    /// Whether the store took the message.
    async fn handle_incoming_pdu(&self, d: &Daemon<'_>, hex: &str, need_cnma: bool) -> bool {
        let Some(raw) = decode_hex(hex) else {
            log("incoming SMS: invalid hex PDU");
            if need_cnma {
                let _ = self.at.cmd("AT+CNMA").await;
            }
            return false;
        };
        let tpdu = match pdu::skip_smsc(&raw) {
            Ok(t) => t,
            Err(e) => {
                log(format!("incoming SMS skip_smsc: {e}"));
                if need_cnma {
                    let _ = self.at.cmd("AT+CNMA").await;
                }
                return false;
            }
        };
        let mut kept = true;
        match pdu::decode(tpdu) {
            Ok(pdu::Tpdu::Deliver(m)) => {
                let ts = now();
                let done = {
                    let mut store = d.store.lock().unwrap();
                    store.receive(tpdu, &m, ts).and_then(|done| {
                        let stale = store.flush_stale_parts(ts)?;
                        Ok(done.into_iter().chain(stale).collect::<Vec<_>>())
                    })
                };
                match done {
                    Ok(messages) => {
                        for (id, peer) in messages {
                            log(format!("SMS received id={id}"));
                            d.bus.message_received(id, &peer);
                        }
                    }
                    Err(e) => {
                        log(format!("storing SMS: {e}"));
                        kept = false;
                    }
                }
            }
            Ok(pdu::Tpdu::StatusReport(r)) => {
                if let Some(outcome) = r.outcome() {
                    let settled =
                        d.store
                            .lock()
                            .unwrap()
                            .report(&r.recipient, r.reference, outcome);
                    if let Ok(Some((id, state))) = settled {
                        d.bus.message_changed(id, &state);
                    }
                }
            }
            Ok(pdu::Tpdu::PortData(p)) => {
                crate::daemon::port_data(&mut d.store.lock().unwrap(), tpdu, &p, now())
            }
            Err(e) => {
                log(format!("undecodable SMS PDU: {e}"));
                kept = false;
            }
        }
        // Phase 2+ (+CSMS: 1) requires RP-ACK after +CMT / +CDS so the network
        // does not redeliver the message.
        if need_cnma {
            let _ = self.at.cmd("AT+CNMA").await;
        }
        kept
    }

    async fn send_sms(&self, d: &Daemon<'_>, id: u64) {
        let report = d.settings.delivery_reports;
        let msg = d.store.lock().unwrap().outgoing(id);
        let parts = match msg {
            Ok(Some((peer, text))) => {
                pdu::encode_submit(&peer, &text, (now() & 0xff) as u8, report)
                    .map_err(|e| e.to_string())
            }
            Ok(None) => return,
            Err(e) => Err(e.to_string()),
        };

        let sent = match parts {
            Ok(parts) => {
                let mut res = Ok(());
                for part in &parts {
                    // pdu::encode_submit already starts with 0x00 (use SIM SMSC);
                    // AT+CMGS length is the TPDU length excluding the 1-byte SMSC header.
                    let tpdu_len = part.len().saturating_sub(1);
                    let hex = encode_hex(part);
                    match self.at.send_sms_pdu(tpdu_len, &hex).await {
                        Ok(mr) => {
                            if report
                                && let Err(e) = d.store.lock().unwrap().await_report(id, mr.into())
                            {
                                log(format!("SMS {id} await_report: {e}"));
                            }
                        }
                        Err(e) => {
                            res = Err(e);
                            break;
                        }
                    }
                }
                res
            }
            Err(e) => Err(e),
        };

        let state = match sent {
            Ok(()) => "sent",
            Err(e) => {
                log(format!("SMS {id} failed: {e}"));
                "failed"
            }
        };
        let _ = d.store.lock().unwrap().set_state(id, state);
        d.bus.message_changed(id, state);
    }

    async fn refresh_calls(&mut self, d: &Daemon<'_>) {
        let Ok(lines) = self.at.cmd("AT+CLCC").await else {
            return;
        };
        let listed = parse_clcc(&lines);
        let mut kept = Vec::new();
        let mut ended = Vec::new();

        for (id, incoming, state, mut number) in listed {
            let was = self.calls.iter().find(|t| t.id == id);
            if number.is_empty() {
                number = was.map(|t| t.number.clone()).unwrap_or_default();
            }
            let mut connected = was.map_or(0, |t| t.connected);
            if connected == 0 && state == "active" {
                connected = now();
            }
            kept.push(TrackedCall {
                id,
                number,
                incoming,
                state,
                started: was.map_or_else(now, |t| t.started),
                connected,
                declined: was.is_some_and(|t| t.declined),
            });
        }

        for old in &self.calls {
            if kept.iter().all(|k| k.id != old.id) {
                ended.push(old.clone());
            }
        }

        self.calls = kept;
        d.bus
            .publish_calls(self.calls.iter().map(to_bus_call).collect());

        for t in &ended {
            d.bus.call_ended(&to_bus_call(t));
            let outcome = match (t.incoming, t.connected != 0, t.declined) {
                (_, true, _) => "answered",
                (true, false, true) => "declined",
                (true, false, false) => "missed",
                (false, false, _) => "unanswered",
            };
            let times = (t.started, t.connected, now());
            if let Ok(Some(log_id)) = d
                .store
                .lock()
                .unwrap()
                .log_call(&t.number, t.incoming, outcome, times)
            {
                d.bus.call_logged(log_id);
            }
        }
    }

    async fn on_command(&mut self, d: &mut Daemon<'_>, cmd: Command) -> Option<End> {
        match cmd {
            Command::UnlockPin(pin, reply) if self.cfg.strict_sim => {
                self.sim_read = false;
                let r = self.unlock_pin(&pin).await;
                let ok = r.is_ok();
                let _ = reply.try_send(r);
                if ok {
                    Timer::after(Duration::from_millis(800)).await;
                    // The prompt goes away at once, whatever the SIM says.
                    self.props.state = "starting".into();
                    self.publish(d);
                } else {
                    // The tries left come from the SIM, never from counting.
                    let epinc = self.at.cmd("AT+EPINC?").await.ok();
                    match epinc.and_then(|l| parse_epinc(&l)) {
                        Some(n) => self.props.pin_retries = n,
                        None => self.pin_blocked.set(true),
                    }
                }
                self.refresh(d, true).await;
                self.maybe_connect_data(d).await;
            }
            Command::UnlockPin(pin, reply) => {
                self.sim_read = false;
                let res = self
                    .at
                    .cmd_timeout(&format!(r#"AT+CPIN="{pin}""#), Duration::from_secs(10))
                    .await;
                match res {
                    Ok(_) => {
                        let _ = reply.try_send(Ok(()));
                        Timer::after(Duration::from_millis(800)).await;
                        self.refresh_modem(d).await;
                        self.maybe_connect_data(d).await;
                    }
                    Err(e) => {
                        self.refresh_modem(d).await;
                        let _ = reply.try_send(Err(Error::WrongPin(e)));
                    }
                }
            }
            Command::SetData(on, reply) => {
                d.settings.data_enabled = on;
                let _ = config::save(&d.state_dir, config::DATA_ENABLED, u8::from(on));
                d.bus.update_data(|p| p.enabled = on);
                let _ = reply.try_send(Ok(()));
                if on {
                    self.retry_delay = FIRST_RETRY;
                    self.retry_at = None;
                    self.maybe_connect_data(d).await;
                } else {
                    self.retry_at = None;
                    self.disconnect_data(d, "off").await;
                }
            }
            Command::Reconnect(reply) => {
                let _ = reply.try_send(Ok(()));
                self.disconnect_data(d, "connecting").await;
                Timer::after(Duration::from_millis(800)).await;
                self.retry_delay = FIRST_RETRY;
                self.retry_at = None;
                self.maybe_connect_data(d).await;
            }
            Command::SetRadioPower(powered, reply) if self.cfg.radio_after_pin => {
                // The wish is saved either way. On, the radio follows it now
                // if the SIM is ready, else once it is (after the PIN).
                self.sim_read = false;
                self.radio_error = None;
                d.settings.radio_enabled = powered;
                let _ = config::save(&d.state_dir, config::RADIO_ENABLED, powered.into());
                if !powered {
                    self.retry_at = None;
                    self.disconnect_data(d, "off").await;
                    let r = self
                        .at
                        .cmd_timeout("AT+CFUN=4", radio_timeout(&self.cfg))
                        .await
                        .map(|_| ())
                        .map_err(Error::Failed);
                    match &r {
                        Ok(()) => log("airplane mode as asked (AT+CFUN=4)"),
                        Err(e) => log(format!("AT+CFUN=4: {e}")),
                    }
                    self.radio_on = false;
                    self.refresh_modem(d).await;
                    let _ = reply.try_send(r);
                } else {
                    self.refresh_modem(d).await;
                    let r = match &self.radio_error {
                        Some(e) => Err(Error::Failed(e.clone())),
                        None => Ok(()),
                    };
                    let _ = reply.try_send(r);
                    self.maybe_connect_data(d).await;
                }
            }
            Command::SetRadioPower(powered, reply) => {
                if powered && let Err(e) = radio_cleared(&self.at, &self.cfg).await {
                    log(&e);
                    let _ = reply.try_send(Err(Error::Failed(e)));
                    return None;
                }
                d.settings.radio_enabled = powered;
                let _ = config::save(&d.state_dir, config::RADIO_ENABLED, powered.into());
                self.props.radio_powered = powered;
                if !powered {
                    self.retry_at = None;
                    self.disconnect_data(d, "off").await;
                    let r = self
                        .at
                        .cmd_timeout("AT+CFUN=4", radio_timeout(&self.cfg))
                        .await
                        .map(|_| ())
                        .map_err(Error::Failed);
                    match &r {
                        Ok(()) => log("airplane mode as asked (AT+CFUN=4)"),
                        Err(e) => log(format!("AT+CFUN=4: {e}")),
                    }
                    self.refresh_modem(d).await;
                    let _ = reply.try_send(r);
                } else {
                    let r = radio_up(&self.at, &self.cfg).await.map_err(Error::Failed);
                    let _ = reply.try_send(r);
                    self.refresh_modem(d).await;
                    self.maybe_connect_data(d).await;
                }
            }
            Command::RestartRadio(reply) if self.cfg.radio_after_pin => {
                if !self.radio_on {
                    let _ = reply.try_send(Err(Error::NotReady("the radio is off".into())));
                    return None;
                }
                if !self.calls.is_empty() {
                    let _ = reply.try_send(Err(Error::Failed("call in progress".into())));
                    return None;
                }
                self.disconnect_data(d, "disconnected").await;
                let _ = self
                    .at
                    .cmd_timeout("AT+CFUN=4", radio_timeout(&self.cfg))
                    .await;
                self.radio_on = false;
                Timer::after(RADIO_OFF).await;
                let r = self.turn_radio_on().await;
                let _ = reply.try_send(r.map_err(Error::Failed));
                self.refresh_modem(d).await;
                self.maybe_connect_data(d).await;
            }
            Command::RestartRadio(reply) => {
                if !d.settings.radio_enabled {
                    let _ = reply.try_send(Err(Error::NotReady("the radio is off".into())));
                    return None;
                }
                if !self.calls.is_empty() {
                    let _ = reply.try_send(Err(Error::Failed("call in progress".into())));
                    return None;
                }
                self.disconnect_data(d, "disconnected").await;
                let _ = self.at.cmd("AT+CFUN=0").await;
                Timer::after(RADIO_OFF).await;
                let r = match radio_cleared(&self.at, &self.cfg).await {
                    Ok(()) => radio_up(&self.at, &self.cfg).await,
                    Err(e) => {
                        log(&e);
                        d.settings.radio_enabled = false;
                        Err(e)
                    }
                };
                let _ = reply.try_send(r.map_err(Error::Failed));
                self.refresh_modem(d).await;
                self.maybe_connect_data(d).await;
            }
            Command::Restart(reply) => {
                if !self.calls.is_empty() {
                    let _ = reply.try_send(Err(Error::Failed("call in progress".into())));
                    return None;
                }
                self.disconnect_data(d, "disconnected").await;
                let _ = reply.try_send(Ok(()));
                return Some(End::Restart);
            }
            Command::SetSimSlot(slot, reply) => {
                d.settings.sim_slot = slot;
                let _ = config::save(&d.state_dir, config::SIM_SLOT, slot);
                self.props.sim_slot = slot;
                self.publish(d);
                let _ = reply.try_send(Ok(()));
            }
            Command::SetDeliveryReports(on, reply) => {
                d.settings.delivery_reports = on;
                let _ = config::save(&d.state_dir, config::DELIVERY_REPORTS, u8::from(on));
                d.bus.publish_delivery_reports(on);
                let _ = reply.try_send(Ok(()));
            }
            Command::Send(id) => {
                self.send_sms(d, id).await;
            }
            // Without a voice path a call would connect without sound, an
            // emergency call too. Hangup stays, to turn a call away.
            Command::Dial(_, reply) if !self.cfg.voice.unwrap_or(true) => {
                let _ = reply.try_send(Err(Error::NotSupported(NO_VOICE.into())));
            }
            Command::Answer(_, reply) if !self.cfg.voice.unwrap_or(true) => {
                let _ = reply.try_send(Err(Error::NotSupported(NO_VOICE.into())));
            }
            Command::Dial(number, reply) => match self.at.cmd(&format!("ATD{number};")).await {
                Ok(_) => {
                    self.refresh_calls(d).await;
                    let id = self.calls.last().map_or(1, |c| c.id);
                    let _ = reply.try_send(Ok(id));
                }
                Err(e) => {
                    let _ = reply.try_send(Err(Error::Failed(e)));
                }
            },
            Command::Answer(_id, reply) => {
                let r = self.at.cmd("ATA").await.map(|_| ()).map_err(Error::Failed);
                let _ = reply.try_send(r);
                self.refresh_calls(d).await;
            }
            Command::Hangup(id, reply) => {
                if let Some(c) = self.calls.iter_mut().find(|c| c.id == id)
                    && c.incoming
                    && c.connected == 0
                {
                    c.declined = true;
                }
                let r = self
                    .at
                    .cmd("AT+CHUP")
                    .await
                    .or(self.at.cmd("ATH").await)
                    .map(|_| ())
                    .map_err(Error::Failed);
                let _ = reply.try_send(r);
                self.refresh_calls(d).await;
            }
            Command::Hold(_, _, reply) => {
                let _ = reply.try_send(Err(Error::NotSupported(
                    "this modem's calls are not held yet".into(),
                )));
            }
            Command::SendDtmf(_id, digits, reply) => {
                let mut res = Ok(());
                for ch in digits.chars() {
                    if let Err(e) = self.at.cmd(&format!(r#"AT+VTS="{ch}""#)).await {
                        res = Err(Error::Failed(e));
                        break;
                    }
                }
                let _ = reply.try_send(res);
            }
            Command::LocationStart(_, reply) => {
                let _ = reply.try_send(Err(Error::NotSupported("modem has no GNSS engine".into())));
            }
            Command::LocationStop(_, reply) => {
                let _ = reply.try_send(Ok(()));
            }
            Command::NameLost(_) | Command::Unlocked => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mtk_responses() {
        let lines = vec![r#"+CGPADDR: 1,"10.78.11.147","""#.to_string()];
        assert_eq!(parse_cgpaddr(&lines), Some(Ipv4Addr::new(10, 78, 11, 147)));

        let rdp = vec![
            r#"+CGCONTRDP: 1,5,"iliad","","","83.158.240.241","83.158.240.240","","",0,,1416,,,,,,,,,,,,0"#
                .to_string(),
        ];
        let (dns, mtu) = parse_cgcontrdp(&rdp);
        assert_eq!(
            dns,
            vec![
                Ipv4Addr::new(83, 158, 240, 241),
                Ipv4Addr::new(83, 158, 240, 240)
            ]
        );
        assert_eq!(mtu, Some(1416));

        let cnum = vec![r#"+CNUM: "My Number","393518513652",145,0,4"#.to_string()];
        assert_eq!(parse_cnum(&cnum).as_deref(), Some("+393518513652"));

        let reg = vec![r#"+CEREG: 3,1,"EB28","02E40D56",2,0,0"#.to_string()];
        assert_eq!(parse_reg(&reg, "+CEREG:"), Some((1, Some(2))));

        // +CESQ: LTE RSRP = 25 (-115 dBm -> 59%)
        let cesq_lte = vec!["+CESQ: 99,99,255,255,11,25,59,40,54".to_string()];
        assert_eq!(parse_cesq(&cesq_lte), Some(59));
        // +CESQ: 5G SA NR SS-RSRP = 56 (-100 dBm -> 95%)
        let cesq_nr = vec!["+CESQ: 99,99,255,255,255,255,80,56,40".to_string()];
        assert_eq!(parse_cesq(&cesq_nr), Some(95));
        // +CESQ: unknown (2G fallback to +CSQ)
        let cesq_none = vec!["+CESQ: 20,0,255,255,255,255,255,255,255".to_string()];
        assert_eq!(parse_cesq(&cesq_none), None);
        // +CESQ: no cell, with MD6297's 126 in the 5G field
        let cesq_off = vec!["+CESQ: 99,99,255,255,255,255,255,126,255".to_string()];
        assert_eq!(parse_cesq(&cesq_off), None);

        // +ERAT
        let erat = vec!["+ERAT: 13,0,22,0,0".to_string()];
        assert_eq!(parse_erat_mode(&erat), Some(22));

        // +EIF dynamic ccmniN mapping
        assert_eq!(
            parse_eif_ifup("+EIF: 1001, ifup, 1, 10.93.200.165, 0"),
            Some((1001, 1, Some(Ipv4Addr::new(10, 93, 200, 165))))
        );
        assert_eq!(
            parse_eif_ifup("+EIF: 1100, ifup, 1, 10.93.200.165, 0"),
            Some((1100, 0, Some(Ipv4Addr::new(10, 93, 200, 165))))
        );
        assert_eq!(parse_eif_ifdown("+EIF: 1001, ifdown, 0"), Some(1001));
        assert_eq!(iface_for_eif("ccmni0", 1), "ccmni1");
        assert_eq!(iface_for_eif("ccmni0", 0), "ccmni0");

        // +CMGL stored SMS parsing
        let cmgl = vec![
            "+CMGL: 3,0,,24".to_string(),
            "07919353090000F0040B919353811563F200006221501200004005C8329BFD06".to_string(),
        ];
        let stored = parse_cmgl(&cmgl);
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].0, 3);

        // pdu::encode_submit already starts with 0x00 (empty SMSC)
        let parts = pdu::encode_submit("+393518513652", "test", 1, false).unwrap();
        assert_eq!(parts[0][0], 0x00);
        assert!(parts[0].len() > 1);
    }

    #[test]
    fn registration_without_cell_information() {
        for prefix in ["+CREG:", "+CEREG:", "+C5GREG:"] {
            let reg = |v: &str| parse_reg(&[format!("{prefix} {v}")], prefix);
            assert_eq!(reg("1,1"), Some((1, None)));
            assert_eq!(reg("1,5"), Some((5, None)));
            assert_eq!(reg("1,0"), Some((0, None)));
        }
    }

    #[test]
    fn logs_states_without_identities() {
        let mut p = ModemProps::starting(1);
        p.state = "locked".into();
        p.pin_retries = 3;
        p.operator = "Test Network".into();
        p.number = "+15555550100".into();
        let line = state_line(&p, true, false, "locked");
        assert_eq!(
            line,
            "now locked (none), radio wanted on and off, SIM locked, PIN tries 3"
        );
        assert!(!line.contains("Test") && !line.contains("555"));
        assert_eq!(esims_values("+ESIMS: 0,10"), Some("0,10"));
        assert_eq!(esims_values("+ESIMS: 1"), Some("1"));
        assert_eq!(esims_values("+ESIMS: \"8949\""), None);
        assert_eq!(esims_values("+ESIMS: 1,2,3,4,5,6,7,8,9"), None);
    }

    #[test]
    fn radio_at_the_start_of_a_life() {
        let l = |v: &str| vec![format!("+CFUN: {v}")];
        // The modem comes up with 0: airplane mode, never the radio.
        assert_eq!(startup_radio(Some(&l("0")), true), (false, true));
        assert_eq!(startup_radio(Some(&l("0")), false), (false, true));
        assert_eq!(startup_radio(Some(&l("4")), true), (false, false));
        // A later life finds the radio on: it stays on only for the wish.
        assert_eq!(startup_radio(Some(&l("1")), true), (true, false));
        assert_eq!(startup_radio(Some(&l("1")), false), (false, true));
        assert_eq!(startup_radio(None, true), (false, true));
        assert_eq!(
            startup_radio(Some(&["+CFUN: 7".into()]), true),
            (false, true)
        );
    }

    #[test]
    fn checks_a_whole_field() {
        let lines = vec![r#"+EGMC: "drdi_combine_idx", 31"#.to_string()];
        assert!(has_field(&lines, "31") && has_field(&[], ""));
        assert!(!has_field(&lines, "3") && !has_field(&lines, "131"));
        assert!(has_field(&["+CPIN: READY".into()], "READY"));
    }

    #[test]
    fn opens_the_radio_gate() {
        let dir = tempfile::tempdir().unwrap();
        let gate = dir.path().join("radio-cleared");
        let cfg = AtConfig {
            radio_gate: Some(gate.to_string_lossy().into_owned()),
            ..AtConfig::default()
        };
        assert!(!gate_open(&cfg) && gate_open(&AtConfig::default()));
        fs::write(&gate, "").unwrap();
        assert!(gate_open(&cfg));
    }

    #[test]
    fn reads_sim_presence_strictly() {
        assert_eq!(sim_present(&[]), None);
        assert_eq!(sim_present(&["+ESIMS: ".into()]), None);
        assert_eq!(sim_present(&["+ESIMS: 2".into()]), None);
        assert_eq!(sim_present(&["+ESIMS: 0".into()]), Some(false));
        assert_eq!(sim_present(&["OK".into(), "+ESIMS: 1".into()]), Some(true));
    }

    #[test]
    fn damps_a_flickering_sim() {
        use SimSeen::*;
        let mut d = Damper::default();
        // Before the first clear answer everything counts.
        assert!(d.judge(Unclear, false) && d.judge(Locked, false));
        assert!(d.judge(Locked, false));
        // One odd read is held, the next good one wins.
        assert!(!d.judge(Unclear, false));
        assert!(d.judge(Locked, false));
        assert!(!d.judge(Absent, false));
        assert!(d.judge(Ready, false));
        assert!(!d.judge(Absent, false));
        assert!(!d.judge(Unclear, false));
        assert!(!d.judge(Absent, false));
        // Two in a row count.
        assert!(d.judge(Absent, false));
        assert!(d.judge(Absent, false));
        assert!(d.judge(Ready, false));
        assert!(!d.judge(Locked, false));
        assert!(d.judge(Locked, false));
        // Right after a PIN, at once.
        assert!(d.judge(Ready, true));
        assert!(d.judge(Unclear, true));
        assert!(!d.judge(Absent, false));
        assert!(d.judge(Unclear, false));
        assert!(!d.judge(Locked, false));
    }

    #[test]
    fn reads_the_sim_lock_exactly() {
        let l = |v: &str| vec![format!("+CPIN: {v}")];
        assert_eq!(parse_cpin(&l("READY")), Some(Cpin::Ready));
        assert_eq!(parse_cpin(&l("SIM PIN")), Some(Cpin::Pin));
        assert_eq!(parse_cpin(&l("SIM PUK")), Some(Cpin::Puk));
        for other in ["SIM PIN2", "SIM PUK2", "PH-SIM PIN", "PH-NET PIN", ""] {
            assert_eq!(parse_cpin(&l(other)), Some(Cpin::Other), "{other}");
        }
        assert_eq!(parse_cpin(&["OK".into()]), None);
        assert_eq!(lock_of(Some(Cpin::Pin), Some(3)), Some(Lock::Pin(3)));
        // A PIN without a count, or with none left, is unclear: no stale
        // number goes out, and no PIN goes in.
        assert_eq!(lock_of(Some(Cpin::Pin), None), None);
        assert_eq!(lock_of(Some(Cpin::Pin), Some(0)), None);
        assert_eq!(lock_of(Some(Cpin::Puk), None), Some(Lock::Puk));
        assert_eq!(lock_of(Some(Cpin::Ready), None), Some(Lock::Free));
        assert_eq!(lock_of(Some(Cpin::Other), Some(3)), None);
        assert_eq!(lock_of(None, Some(3)), None);
        assert_eq!(parse_epinc(&["+EPINC: 2, 3, 10, 10".into()]), Some(2));
        assert_eq!(parse_epinc(&["+EPINC: x".into()]), None);
    }

    #[test]
    fn sorts_pin_failures() {
        let wrong = |e| matches!(pin_failure(e), PinFailure::Wrong);
        let refused = |e| matches!(pin_failure(e), PinFailure::Refused);
        let unknown = |e| matches!(pin_failure(e), PinFailure::Unknown);
        assert!(wrong("+CME ERROR: incorrect password") && wrong("+CME ERROR: 16"));
        assert!(refused("+CME ERROR: SIM busy") && refused("+CME ERROR: 12"));
        assert!(refused("ERROR"));
        assert!(unknown("timeout waiting for AT+CPIN") && unknown("AT reader closed"));
        assert!(unknown("write AT+CPIN: broken pipe"));
    }

    #[test]
    fn names_commands_without_their_parameters() {
        assert_eq!(bare(r#"AT+CPIN="1234""#), "AT+CPIN");
        assert_eq!(bare("ATD0123456789;"), "ATD");
        assert_eq!(
            bare(r#"AT+CGDCONT=1,"IP","internet.example""#),
            "AT+CGDCONT"
        );
        assert_eq!(bare("AT+CPIN?"), "AT+CPIN?");
    }
}
