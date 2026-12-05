//! Display brightness, contrast and power: the laptop panel through the OS backlight,
//! external monitors over DDC/CI.
//!
//! DDC/CI is slow (tens of milliseconds a command, with mandatory gaps) and a
//! phone slider sends many values a second. Writes are coalesced: each request
//! records the latest wanted value, and whichever task gets the bus writes
//! only the newest one. Values superseded while waiting are never sent.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use switchboard_core::protocol::{Display, DisplayKind};

pub const VCP_BRIGHTNESS: u8 = 0x10;
pub const VCP_CONTRAST: u8 = 0x12;
const VCP_POWER: u8 = 0xD6;
const POWER_ON: u16 = 0x01;
/// DPMS off: the panel goes dark but keeps listening on DDC. Never send 0x05
/// (the power button): some monitors drop off the cable and cannot be woken.
const POWER_OFF: u16 = 0x04;
const RESCAN_EVERY: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Cache {
    list: Vec<Display>,
    scanned: Option<Instant>,
    /// Displays switched off here. A dark monitor may stop answering scans, and
    /// must stay listed so it can be switched back on.
    off: HashSet<String>,
}

#[derive(Clone, Default)]
pub struct Displays {
    cache: Arc<Mutex<Cache>>,
    /// Latest wanted value per (display, feature), taken by the writer.
    pending: Arc<Mutex<HashMap<(String, u8), u8>>>,
    /// Serialises access to the DDC buses.
    bus: Arc<Mutex<()>>,
}

impl Displays {
    /// Cached list; rescans in the background-friendly blocking pool when stale.
    pub async fn list(&self) -> Vec<Display> {
        let stale = self.cache.lock().unwrap().scanned.is_none_or(|t| t.elapsed() > RESCAN_EVERY);
        if stale {
            let me = self.clone();
            let found = tokio::task::spawn_blocking(move || {
                let _bus = me.bus.lock().unwrap();
                imp::scan()
            })
            .await
            .unwrap_or_default();
            let mut c = self.cache.lock().unwrap();
            c.list = keep_switched_off(found, &c.list, &c.off);
            c.scanned = Some(Instant::now());
        }
        // The backlight is cheap to read and changes from the keyboard too.
        // Read off the async threads: on Windows this is a WMI query.
        let cached = self.cache.lock().unwrap().list.clone();
        let mut list = cached.clone();
        tokio::task::spawn_blocking(move || {
            for d in list.iter_mut().filter(|d| d.kind == DisplayKind::Internal) {
                d.brightness = imp::backlight_percent(&d.id).or(d.brightness);
                d.power = imp::backlight_power(&d.id);
            }
            list
        })
        .await
        .unwrap_or(cached)
    }

    fn kind(&self, id: &str) -> Result<DisplayKind> {
        self.cache.lock().unwrap().list.iter().find(|d| d.id == id).map(|d| d.kind).ok_or_else(|| anyhow!("unknown display {id}"))
    }

    /// Switches one display off or back on.
    pub async fn set_power(&self, id: &str, on: bool) -> Result<()> {
        if self.kind(id)? == DisplayKind::Internal {
            imp::set_backlight_power(id, on).await?;
        } else {
            let (me, key) = (self.clone(), id.to_owned());
            tokio::task::spawn_blocking(move || {
                let _bus = me.bus.lock().unwrap();
                imp::set_monitor_power(&key, on)
            })
            .await??;
        }
        let mut c = self.cache.lock().unwrap();
        if on {
            c.off.remove(id);
        } else {
            c.off.insert(id.to_owned());
        }
        if let Some(d) = c.list.iter_mut().find(|d| d.id == id) {
            d.power = Some(on);
        }
        Ok(())
    }

    pub async fn set(&self, id: &str, vcp: u8, level: u8) -> Result<()> {
        let level = level.min(100);
        let kind = self.kind(id)?;

        if kind == DisplayKind::Internal {
            if vcp != VCP_BRIGHTNESS {
                return Err(anyhow!("the built-in display has no contrast control"));
            }
            imp::set_backlight(id, level).await?;
        } else {
            let key = (id.to_owned(), vcp);
            self.pending.lock().unwrap().insert(key.clone(), level);
            let me = self.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                let _bus = me.bus.lock().unwrap();
                // A newer request may already have written our value.
                let Some(v) = me.pending.lock().unwrap().remove(&key) else { return Ok(()) };
                imp::ddc_set(&key.0, key.1, v)
            })
            .await??;
        }

        let mut c = self.cache.lock().unwrap();
        if let Some(d) = c.list.iter_mut().find(|d| d.id == id) {
            match vcp {
                VCP_CONTRAST => d.contrast = Some(level),
                _ => d.brightness = Some(level),
            }
        }
        Ok(())
    }
}

/// A fresh scan, plus the displays switched off here that it missed or that
/// still claim to be on (switched off by the display server, not over DDC).
fn keep_switched_off(mut found: Vec<Display>, old: &[Display], off: &HashSet<String>) -> Vec<Display> {
    for d in old.iter().filter(|d| off.contains(&d.id)) {
        match found.iter_mut().find(|f| f.id == d.id) {
            Some(f) => f.power = Some(false),
            None => found.push(d.clone()),
        }
    }
    found
}

/// Monitor name from an EDID block: the 0xFC display descriptor, else the
/// three-letter manufacturer ID.
pub fn edid_name(edid: &[u8]) -> Option<String> {
    if edid.len() < 128 || edid[..8] != [0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0] {
        return None;
    }
    for off in [54, 72, 90, 108] {
        let d = &edid[off..off + 18];
        if d[..3] == [0, 0, 0] && d[3] == 0xFC {
            let name: String = d[5..].iter().take_while(|&&b| b != 0x0A).map(|&b| b as char).collect();
            let name = name.trim().to_owned();
            if !name.is_empty() {
                return Some(name);
            }
        }
    }
    let m = u16::from_be_bytes([edid[8], edid[9]]);
    let ch = |s: u16| (b'A' - 1 + (s & 0x1F) as u8) as char;
    Some(format!("{}{}{} monitor", ch(m >> 10), ch(m >> 5), ch(m)))
}

fn percent(cur: u32, max: u32) -> u8 {
    if max == 0 { 0 } else { ((cur as f64 * 100.0 / max as f64).round() as u32).min(100) as u8 }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use ddc::{Ddc, Edid};
    use std::fs;

    fn backlight_dirs() -> Vec<std::path::PathBuf> {
        fs::read_dir("/sys/class/backlight").map(|r| r.flatten().map(|e| e.path()).collect()).unwrap_or_default()
    }

    fn read_u32(p: &std::path::Path) -> Option<u32> {
        fs::read_to_string(p).ok()?.trim().parse().ok()
    }

    pub fn backlight_percent(id: &str) -> Option<u8> {
        let dev = id.strip_prefix("backlight:")?;
        let base = std::path::Path::new("/sys/class/backlight").join(dev);
        Some(percent(read_u32(&base.join("brightness"))?, read_u32(&base.join("max_brightness"))?))
    }

    /// Writes go through logind, which lets the active session set the
    /// backlight without root or a udev rule.
    pub async fn set_backlight(id: &str, level: u8) -> Result<()> {
        let dev = id.strip_prefix("backlight:").ok_or_else(|| anyhow!("not a backlight"))?;
        let max = read_u32(&std::path::Path::new("/sys/class/backlight").join(dev).join("max_brightness"))
            .ok_or_else(|| anyhow!("backlight {dev} vanished"))?;
        // Never write zero: a black panel looks like a dead laptop.
        let raw = ((max as u64 * level as u64) / 100).max(1) as u32;
        write_backlight(dev, raw).await
    }

    /// The raw level the panel had before it was switched off.
    static BEFORE_OFF: std::sync::Mutex<Option<u32>> = std::sync::Mutex::new(None);

    pub fn backlight_power(id: &str) -> Option<bool> {
        let dev = id.strip_prefix("backlight:")?;
        Some(read_u32(&std::path::Path::new("/sys/class/backlight").join(dev).join("brightness"))? > 0)
    }

    /// The panel has no DDC; zero backlight is its "off".
    pub async fn set_backlight_power(id: &str, on: bool) -> Result<()> {
        let dev = id.strip_prefix("backlight:").ok_or_else(|| anyhow!("not a backlight"))?;
        let base = std::path::Path::new("/sys/class/backlight").join(dev);
        let now = read_u32(&base.join("brightness")).ok_or_else(|| anyhow!("backlight {dev} vanished"))?;
        let raw = if !on {
            if now > 0 {
                *BEFORE_OFF.lock().unwrap() = Some(now);
            }
            0
        } else if now > 0 {
            return Ok(());
        } else {
            // Switched off before a restart: half brightness.
            BEFORE_OFF.lock().unwrap().take().unwrap_or_else(|| read_u32(&base.join("max_brightness")).unwrap_or(2) / 2)
        };
        write_backlight(dev, raw).await
    }

    async fn write_backlight(dev: &str, raw: u32) -> Result<()> {
        let conn = zbus::Connection::system().await?;
        conn.call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1/session/auto",
            Some("org.freedesktop.login1.Session"),
            "SetBrightness",
            &("backlight", dev, raw),
        )
        .await?;
        Ok(())
    }

    /// DDC first. A monitor that refuses it has its output switched off by the
    /// X server instead.
    pub fn set_monitor_power(id: &str, on: bool) -> Result<()> {
        let bus = id.strip_prefix("ddc:").ok_or_else(|| anyhow!("not a DDC display"))?;
        // Undo our own X switch-off first: that monitor never took the DDC one.
        if on && xrandr::restore(id)? {
            return Ok(());
        }
        let mut ddc = open(bus)?;
        if on {
            return ddc.set_vcp_feature(VCP_POWER, POWER_ON).map_err(|e| anyhow!("DDC write failed: {e}"));
        }
        // Some monitors take the write without a complaint and stay lit, so ask
        // them afterwards. The first read after a write may fail, so try a few
        // times; one that never answers has gone dark.
        let wrote = ddc.set_vcp_feature(VCP_POWER, POWER_OFF);
        let mut seen = None;
        for _ in 0..4 {
            std::thread::sleep(Duration::from_millis(600));
            match ddc.get_vcp_feature(VCP_POWER) {
                Ok(v) => {
                    seen = Some(v.value());
                    break;
                }
                Err(e) => tracing::debug!("{id}: power read failed: {e}"),
            }
        }
        tracing::debug!("{id}: power write ok={}, reads back {seen:?}", wrote.is_ok());
        if wrote.is_ok() && seen != Some(POWER_ON) {
            return Ok(());
        }
        let mut edid = [0u8; 128];
        ddc.read_edid(0, &mut edid).map_err(|e| anyhow!("cannot read the monitor: {e}"))?;
        xrandr::switch_off(id, &edid)
    }

    fn open(bus: &str) -> Result<ddc_i2c::I2cDeviceDdc> {
        Ok(ddc_i2c::from_i2c_device(format!("/dev/{bus}"))?)
    }

    fn get_pct(ddc: &mut ddc_i2c::I2cDeviceDdc, vcp: u8) -> Option<u8> {
        let v = ddc.get_vcp_feature(vcp).ok()?;
        Some(percent(v.value() as u32, v.maximum() as u32))
    }

    pub fn scan() -> Vec<Display> {
        let mut out: Vec<Display> = backlight_dirs()
            .into_iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .take(1) // one panel; a second entry is the same panel through another driver
            .map(|dev| {
                let id = format!("backlight:{dev}");
                Display {
                    brightness: backlight_percent(&id),
                    id,
                    name: "Built-in display".into(),
                    kind: DisplayKind::Internal,
                    contrast: None,
                    power: None,
                }
            })
            .collect();

        let mut buses: Vec<String> = fs::read_dir("/dev")
            .map(|r| r.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("i2c-")).collect())
            .unwrap_or_default();
        buses.sort_by_key(|b| b[4..].parse::<u32>().unwrap_or(u32::MAX));

        for bus in buses {
            let Ok(mut ddc) = open(&bus) else { continue };
            let mut edid = [0u8; 128];
            if ddc.read_edid(0, &mut edid).is_err() {
                continue;
            }
            let Some(name) = edid_name(&edid) else { continue };
            // A monitor that answers VCP 0x10 speaks DDC/CI; the laptop panel's
            // bus has an EDID but no DDC and drops out here.
            let Some(brightness) = get_pct(&mut ddc, VCP_BRIGHTNESS) else { continue };
            let contrast = get_pct(&mut ddc, VCP_CONTRAST);
            // 1 is on; 2 to 5 are the standby and off states.
            let power = ddc.get_vcp_feature(VCP_POWER).ok().map(|v| v.value() == POWER_ON);
            out.push(Display { id: format!("ddc:{bus}"), name, kind: DisplayKind::External, brightness: Some(brightness), contrast, power });
        }
        out
    }

    pub fn ddc_set(id: &str, vcp: u8, level: u8) -> Result<()> {
        let bus = id.strip_prefix("ddc:").ok_or_else(|| anyhow!("not a DDC display"))?;
        let mut ddc = open(bus)?;
        let max = ddc.get_vcp_feature(vcp).map(|v| v.maximum()).unwrap_or(100).max(1);
        let raw = (max as u32 * level as u32 / 100) as u16;
        ddc.set_vcp_feature(vcp, raw).map_err(|e| anyhow!("DDC write failed: {e}"))
    }
}

/// Switching one output off through the X server, for monitors that refuse DDC
/// power. The previous mode and place are kept to put it back.
#[cfg(target_os = "linux")]
mod xrandr {
    use std::collections::HashMap;
    use std::process::Command;
    use std::sync::Mutex;

    use anyhow::{Result, anyhow, ensure};

    /// Display id to the `xrandr` arguments that put its output back.
    // shortcut: kept in memory, so after a daemon restart such an output comes back
    // from the system's display settings; store it if that happens in practice.
    static SAVED: Mutex<Option<HashMap<String, Vec<String>>>> = Mutex::new(None);

    /// The restore arguments for the active output whose EDID is `edid`, from
    /// `xrandr --verbose`.
    pub(super) fn restore_args(verbose: &str, edid: &[u8]) -> Option<Vec<String>> {
        let want: String = edid.iter().map(|b| format!("{b:02x}")).collect();
        // Output blocks start in the first column; everything under them is indented.
        let mut blocks: Vec<Vec<&str>> = Vec::new();
        for line in verbose.lines() {
            if !line.starts_with(char::is_whitespace) {
                blocks.push(vec![line]);
            } else if let Some(b) = blocks.last_mut() {
                b.push(line);
            }
        }
        blocks.iter().find_map(|b| {
            let mut head = b[0].split_whitespace();
            let name = head.next()?;
            if head.next()? != "connected" {
                return None;
            }
            let mut next = head.next()?;
            let primary = next == "primary";
            if primary {
                next = head.next()?;
            }
            // `WxH+X+Y (0xMODE) rotation`; an output that is already off has none.
            let mut geo = next.split('+').skip(1);
            let (x, y) = (geo.next()?, geo.next()?);
            let mode = head.next()?.strip_prefix('(')?.strip_suffix(')')?;
            let rotate = head.next().filter(|r| !r.starts_with('(')).unwrap_or("normal");
            let start = b.iter().position(|l| l.trim() == "EDID:")? + 1;
            let hex: String = b[start..].iter().map(|l| l.trim()).take_while(|l| l.bytes().all(|c| c.is_ascii_hexdigit())).collect();
            if !hex.starts_with(&want) {
                return None;
            }
            let pos = format!("{x}x{y}");
            let mut args: Vec<String> = ["--output", name, "--mode", mode, "--pos", &pos, "--rotate", rotate].map(String::from).into();
            if primary {
                args.push("--primary".into());
            }
            Some(args)
        })
    }

    fn run(args: &[String]) -> Result<()> {
        let st = Command::new("xrandr").args(args).status()?;
        ensure!(st.success(), "xrandr failed");
        Ok(())
    }

    pub fn switch_off(id: &str, edid: &[u8]) -> Result<()> {
        let refused = || anyhow!("this monitor does not accept being switched off");
        ensure!(std::env::var("XDG_SESSION_TYPE").as_deref() != Ok("wayland"), refused());
        let out = Command::new("xrandr").arg("--verbose").output().map_err(|_| refused())?;
        let args = restore_args(&String::from_utf8_lossy(&out.stdout), edid).ok_or_else(refused)?;
        run(&["--output".into(), args[1].clone(), "--off".into()])?;
        SAVED.lock().unwrap().get_or_insert_default().insert(id.to_owned(), args);
        Ok(())
    }

    /// Puts back an output switched off here; `false` when there is none.
    pub fn restore(id: &str) -> Result<bool> {
        let Some(args) = SAVED.lock().unwrap().as_ref().and_then(|m| m.get(id).cloned()) else { return Ok(false) };
        run(&args)?;
        if let Some(m) = SAVED.lock().unwrap().as_mut() {
            m.remove(id);
        }
        Ok(true)
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use ddc::Ddc;

    use serde::{Deserialize, Serialize};
    use wmi::{COMLibrary, WMIConnection};

    // The laptop panel is not a DDC/CI monitor; Windows exposes its backlight
    // through WMI in the root\wmi namespace.
    const INTERNAL: &str = "wmi:backlight";

    #[derive(Deserialize)]
    #[allow(non_snake_case)]
    struct WmiMonitorBrightness {
        CurrentBrightness: u8,
    }

    #[derive(Deserialize)]
    #[allow(non_snake_case)]
    struct WmiMonitorBrightnessMethods {
        __Path: String,
    }

    #[derive(Serialize)]
    #[allow(non_snake_case)]
    struct SetBrightness {
        Timeout: u32,
        Brightness: u8,
    }

    fn wmi() -> Result<WMIConnection> {
        Ok(WMIConnection::with_namespace_path("ROOT\\WMI", COMLibrary::new()?)?)
    }

    /// `None` on a desktop: the class has no active instance there.
    pub fn backlight_percent(id: &str) -> Option<u8> {
        if id != INTERNAL {
            return None;
        }
        let r: Vec<WmiMonitorBrightness> = wmi().ok()?.raw_query("SELECT CurrentBrightness FROM WmiMonitorBrightness WHERE Active = TRUE").ok()?;
        r.first().map(|b| b.CurrentBrightness.min(100))
    }

    pub async fn set_backlight(_: &str, level: u8) -> Result<()> {
        tokio::task::spawn_blocking(move || -> Result<()> {
            let con = wmi()?;
            let panels: Vec<WmiMonitorBrightnessMethods> = con.raw_query("SELECT __Path FROM WmiMonitorBrightnessMethods WHERE Active = TRUE")?;
            let panel = panels.first().ok_or_else(|| anyhow!("no laptop display found"))?;
            // Never write zero: a black panel looks like a dead laptop.
            con.exec_instance_method::<WmiMonitorBrightnessMethods, _, ()>("WmiSetBrightness", &panel.__Path, SetBrightness { Timeout: 0, Brightness: level.clamp(1, 100) })?;
            Ok(())
        })
        .await?
    }

    // shortcut: the panel has no off switch through WMI (zero is only its dimmest);
    // it stays unlisted for power until one is needed.
    pub fn backlight_power(_: &str) -> Option<bool> {
        None
    }

    pub async fn set_backlight_power(_: &str, _: bool) -> Result<()> {
        Err(anyhow!("the built-in display cannot be switched off here"))
    }

    pub fn set_monitor_power(id: &str, on: bool) -> Result<()> {
        let i: usize = id.strip_prefix("ddc:").and_then(|s| s.parse().ok()).ok_or_else(|| anyhow!("bad id"))?;
        let mut m = ddc_winapi::Monitor::enumerate()?.into_iter().nth(i).ok_or_else(|| anyhow!("monitor gone"))?;
        m.set_vcp_feature(VCP_POWER, if on { POWER_ON } else { POWER_OFF }).map_err(|e| anyhow!("DDC write failed: {e}"))
    }

    pub fn scan() -> Vec<Display> {
        let mut out = Vec::new();
        if let Some(b) = backlight_percent(INTERNAL) {
            out.push(Display { id: INTERNAL.into(), name: "Built-in display".into(), kind: DisplayKind::Internal, brightness: Some(b), contrast: None, power: None });
        }
        let Ok(mons) = ddc_winapi::Monitor::enumerate() else { return out };
        out.extend(mons.into_iter()
            .enumerate()
            .filter_map(|(i, mut m)| {
                let b = m.get_vcp_feature(VCP_BRIGHTNESS).ok()?;
                let c = m.get_vcp_feature(VCP_CONTRAST).ok();
                let power = m.get_vcp_feature(VCP_POWER).ok().map(|v| v.value() == POWER_ON);
                let desc = m.description();
                Some(Display {
                    id: format!("ddc:{i}"),
                    name: if desc.is_empty() { format!("Monitor {}", i + 1) } else { desc },
                    kind: DisplayKind::External,
                    brightness: Some(percent(b.value() as u32, b.maximum() as u32)),
                    contrast: c.map(|c| percent(c.value() as u32, c.maximum() as u32)),
                    power,
                })
            }));
        out
    }

    pub fn ddc_set(id: &str, vcp: u8, level: u8) -> Result<()> {
        let i: usize = id.strip_prefix("ddc:").and_then(|s| s.parse().ok()).ok_or_else(|| anyhow!("bad id"))?;
        let mut m = ddc_winapi::Monitor::enumerate()?.into_iter().nth(i).ok_or_else(|| anyhow!("monitor gone"))?;
        let max = m.get_vcp_feature(vcp).map(|v| v.maximum()).unwrap_or(100).max(1);
        m.set_vcp_feature(vcp, (max as u32 * level as u32 / 100) as u16).map_err(|e| anyhow!("DDC write failed: {e}"))
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod imp {
    use super::*;
    pub fn backlight_percent(_: &str) -> Option<u8> { None }
    pub async fn set_backlight(_: &str, _: u8) -> Result<()> { Err(anyhow!("unsupported")) }
    pub fn backlight_power(_: &str) -> Option<bool> { None }
    pub async fn set_backlight_power(_: &str, _: bool) -> Result<()> { Err(anyhow!("unsupported")) }
    pub fn set_monitor_power(_: &str, _: bool) -> Result<()> { Err(anyhow!("unsupported")) }
    pub fn scan() -> Vec<Display> { vec![] }
    pub fn ddc_set(_: &str, _: u8, _: u8) -> Result<()> { Err(anyhow!("unsupported")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edid_with(desc: Option<&str>) -> [u8; 128] {
        let mut e = [0u8; 128];
        e[..8].copy_from_slice(&[0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0]);
        // "ACR": A=1, C=3, R=18 -> 0b0_00001_00011_10010
        e[8..10].copy_from_slice(&0x0472u16.to_be_bytes());
        if let Some(n) = desc {
            e[54..59].copy_from_slice(&[0, 0, 0, 0xFC, 0]);
            for (i, b) in n.bytes().enumerate() {
                e[59 + i] = b;
            }
            e[59 + n.len()] = 0x0A;
        }
        e
    }

    #[test]
    fn edid_descriptor_name() {
        assert_eq!(edid_name(&edid_with(Some("EK240Y P6"))).as_deref(), Some("EK240Y P6"));
    }

    #[test]
    fn edid_manufacturer_fallback() {
        assert_eq!(edid_name(&edid_with(None)).as_deref(), Some("ACR monitor"));
    }

    #[test]
    fn edid_rejects_garbage() {
        assert_eq!(edid_name(&[1u8; 128]), None);
    }

    fn display(id: &str, power: Option<bool>) -> Display {
        Display { id: id.into(), name: id.into(), kind: DisplayKind::External, brightness: None, contrast: None, power }
    }

    #[test]
    fn switched_off_display_stays_listed() {
        let old = [display("ddc:a", Some(false)), display("ddc:b", Some(false)), display("ddc:gone", Some(true))];
        let off = HashSet::from(["ddc:a".to_owned(), "ddc:b".to_owned()]);
        let list = keep_switched_off(vec![display("ddc:b", Some(true))], &old, &off);
        assert_eq!(list, [display("ddc:b", Some(false)), display("ddc:a", Some(false))]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn xrandr_restore_arguments() {
        let verbose = "Screen 0: minimum 8 x 8\n\
            HDMI-0 connected 1080x1920+0+0 (0x1c1) left (normal left inverted right x axis y axis) 527mm x 296mm\n\
            \tEDID: \n\t\t00ffffffffffff00\n\t\t1111\n\tBorderDimensions: 4\n\
            DP-0 connected primary 2560x1440+1080+360 (0x1be) normal (normal left) 600mm x 330mm\n\
            \tEDID: \n\t\t00ffffffffffff00\n\t\t2222\n\
            DP-1 disconnected (normal left inverted right x axis y axis)\n";
        let edid = [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0, 0x22, 0x22];
        assert_eq!(
            super::xrandr::restore_args(verbose, &edid).unwrap(),
            ["--output", "DP-0", "--mode", "0x1be", "--pos", "1080x360", "--rotate", "normal", "--primary"],
        );
        let mut left = edid;
        left[8..].copy_from_slice(&[0x11, 0x11]);
        assert_eq!(super::xrandr::restore_args(verbose, &left).unwrap()[7], "left");
        assert_eq!(super::xrandr::restore_args(verbose, &[9u8; 10]), None);
    }

    #[test]
    fn percent_rounds() {
        assert_eq!(percent(60000, 120000), 50);
        assert_eq!(percent(1, 0), 0);
    }
}
