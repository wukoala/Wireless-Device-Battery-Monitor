//! AJAZZ / AUSDOM / COMPX mice on their 2.4 GHz receivers (VID 363C).
//!
//! Two protocol families reply to the same vendor request [0x0B, 0x13, 0x00] on the vendor
//! collection at FFA0:0002 (usage page 0xFFA0, usage 0x0002):
//!
//!   * Old AJAZZ (e.g. AJ200P, AJ159, documented by OpenMouse mouse-protocol):
//!       reply  0A|0B 13 LEN 00 ... [battery@18]   0A/0B = report id, 13 = echo, 0 = ok,
//!                                                  payload byte 18 = level %
//!   * New COMPX / JUXING (G03 V2 / G04 AIR / G04 Pro / G04 Ultra, reverse-engineered from
//!     ausdomhub.com WebHID):
//!       reply  0C ?? C4 ?? ?? ...                  report 0x0C, sub-command 0xC4 = battery,
//!                                                  byte 3 = level %, bytes 4/5 = charging flags
//!
//! Newer COMPX receivers expose 64-byte reports; legacy AJAZZ receivers expose 128-byte
//! reports. The driver accepts any buffer size >= 6 so both match, and tries the new COMPX
//! parser first, falling back to the old AJAZZ parser if needed.
use crate::device::{DeviceKind, DeviceStatus, PollContext};
use crate::hid::{self, HidColl, HidDev};
use crate::util::{Deadline, hex4};

const VID: u16 = 0x363C;
/// Legacy AJAZZ receivers from the original BatteryHub driver + OpenMouse catalogue.
const AJAZZ_RECEIVERS: [u16; 14] = [
    0xED00, 0xED05, 0xED08, 0xED0A, 0xED0C, 0xED1C, 0xED1E, 0xED26, 0xFC08, 0xFC0A, 0xFC0C, 0xFC1C, 0xFC1E, 0xFC26,
];
/// New COMPX / JUXING receivers from ausdomhub.com WebHID filters.
const COMPX_PRODUCTS: [u16; 24] = [
    // JUXING family (older mice / G02 / G03 V1 variants)
    0xEA00, 0xEA01, 0xEA03, 0xFD01, 0xFD02, 0xFD05, 0xFD06, 0xFD07, 0xFD08, 0xFD09, 0xFD0A,
    0xFF92, 0xFF93, 0xFF94, 0xFF95, 0xFF98, 0xFF99, 0xFF9E, 0xFF9F,
    // COMPX family (G03 V2, G04 AIR, G04 Pro, G04 Ultra — 8K/3950 lineup;
    // FF9D = G04 Ultra 8K Dongle, verified live: 64-byte report, old AJAZZ reply format)
    0xFF9A, 0xFF9B, 0xFF9C, 0xFF9D, 0xFFFF,
];
const REQUEST: [u8; 3] = [0x0B, 0x13, 0x00];
const REPLY_MS: u64 = 800;

/// Old AJAZZ reply parser: `[0x0A|0x0B, 0x13, len, 0x00, ..., level@18, ..., 0x01, wireless@17]`.
fn parse_old(r: &[u8]) -> Option<(i32, bool)> {
    let ok = r.len() >= 21
        && matches!(r[0], 0x0A | 0x0B)
        && r[1] == 0x13
        && r[2] >= 18
        && r[3] == 0;
    let level = r.get(18).copied()?;
    if !ok || !(1..=100).contains(&level) {
        return None;
    }
    let wireless = r.get(17).copied() == Some(1);
    let charging = wireless && r.get(20).copied() != Some(1);
    Some((level as i32, charging))
}

/// New COMPX / ausdomhub reply parser: `[0x0C, ?, 0xC4, level, flag4, flag5, ...]`.
/// ausdomhub JS: `is_charge = !!(!e[4] && e[5])`.
fn parse_new(r: &[u8]) -> Option<(i32, bool)> {
    if r.len() < 6 || r[0] != 0x0C || r[2] != 0xC4 {
        return None;
    }
    let level = r[3];
    if !(1..=100).contains(&level) {
        return None;
    }
    let charging = r[4] == 0 && r[5] != 0;
    Some((level as i32, charging))
}

fn try_parse(r: &[u8]) -> Option<(i32, bool)> {
    parse_new(r).or_else(|| parse_old(r))
}

fn read(c: &HidColl) -> Option<(i32, bool)> {
    let d = HidDev::open(c)?;
    d.flush();
    if !d.write(&REQUEST) {
        return None;
    }
    let end = Deadline::in_ms(REPLY_MS);
    while !end.passed() {
        if let Some(v) = d.read(end.left_ms()).and_then(|r| try_parse(&r)) {
            return Some(v);
        }
    }
    None
}

fn debug(msg: &str) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("BH_DEBUG").is_some()) {
        // write to %TEMP%\bh2.log (same file taskbar.rs uses for dbg_log)
        let Ok(dir) = std::env::temp_dir().to_str() else { return };
        let path = format!("{}\\bh2.log", dir);
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "ajazz {msg}");
        }
    }
}

fn find_vendor_collections(ctx: &PollContext, vid: u16, pid: u16) -> Vec<HidColl> {
    // First, grab *all* collections of this VID/PID pair so we can log their page/usage.
    let all: Vec<HidColl> = ctx.find(vid, pid, |_| true);
    if !all.is_empty() {
        debug(&format!("{:04X}:{:04X} has {} collections:", hex4(vid), hex4(pid), all.len()));
        for c in &all {
            debug(&format!(
                "  if{} page=0x{:04X} usage=0x{:04X} in={} out={} feat={}",
                c.iface(), hex4(c.page()), hex4(c.usage()),
                c.in_len(), c.out_len(), c.feat_len(),
            ));
        }
    } else {
        debug(&format!("{:04X}:{:04X} has NO collections at all", hex4(vid), hex4(pid)));
    }
    // Try FFA0:0002 first (traditional AJAZZ / ausdomhub), then FF02:0002 (COMPX).
    let mut out: Vec<HidColl> = all.iter()
        .filter(|c| {
            (c.page() == 0xFFA0 && c.usage() == 0x0002) ||
            (c.page() == 0xFF02 && c.usage() == 0x0002)
        })
        .filter(|c| c.out_len() >= 3 && c.in_len() >= 6)
        .cloned()
        .collect();
    if out.is_empty() {
        debug(&format!(
            "{:04X}:{:04X} no FFA0:0002 or FF02:0002 — fallback to any with out>=3 in>=6",
            hex4(vid), hex4(pid)
        ));
        out = all.into_iter().filter(|c| c.out_len() >= 3 && c.in_len() >= 6).collect();
    }
    out
}

fn poll_one(ctx: &mut PollContext, pid: u16, default_name: &str) {
    if ctx.is_claimed(VID, pid) {
        return;
    }
    let colls = find_vendor_collections(ctx, VID, pid);
    if colls.is_empty() {
        debug(&format!("poll_one 363C:{:04X} — no collections matched at all", hex4(pid)));
        return;
    }
    debug(&format!("poll_one 363C:{:04X} — {} candidates, trying read...", hex4(pid), colls.len()));
    let product = crate::report::clean_name(&hid::product_string(&colls[0]));
    let name = if product.is_empty() || product == "?" {
        default_name.to_string()
    } else {
        product
    };
    let base = DeviceStatus {
        key: format!("aj200p:{}", hex4(pid)),
        name,
        kind: DeviceKind::Mouse,
        via: "2.4 GHz receiver".into(),
        hw: Some((VID, pid)),
        grace_sec: 1800,
        ..Default::default()
    };
    let s = match colls.iter().find_map(read) {
        Some((percent, charging)) => {
            debug(&format!("363C:{:04X} — READ OK level={}% charging={}", hex4(pid), percent, charging));
            DeviceStatus { percent, charging, ..base }
        }
        None => {
            debug(&format!("363C:{:04X} — READ FAILED (no reply or parse mismatch)", hex4(pid)));
            DeviceStatus { connected: false, ..base }
        }
    };
    ctx.add(s, VID, pid);
}

pub fn poll(ctx: &mut PollContext) {
    for pid in AJAZZ_RECEIVERS.iter().copied() {
        poll_one(ctx, pid, "AJAZZ mouse");
    }
    for pid in COMPX_PRODUCTS.iter().copied() {
        poll_one(ctx, pid, "AUSDOM / AJAZZ mouse");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_format_charging_wireless() {
        let mut r = [0u8; 128];
        r[..4].copy_from_slice(&[0x0A, 0x13, 55, 0x00]);
        r[17] = 1; // wireless
        r[18] = 64;
        r[20] = 0; // charging
        assert_eq!(parse_old(&r), Some((64, true)));
    }

    #[test]
    fn old_format_on_battery() {
        let mut r = [0u8; 128];
        r[..4].copy_from_slice(&[0x0B, 0x13, 55, 0x00]);
        r[17] = 1;
        r[18] = 64;
        r[20] = 1; // on battery
        assert_eq!(parse_old(&r), Some((64, false)));
    }

    #[test]
    fn old_format_rejects_error_status() {
        let mut r = [0u8; 128];
        r[..4].copy_from_slice(&[0x0A, 0x13, 55, 0x01]);
        r[18] = 64;
        assert_eq!(parse_old(&r), None);
    }

    #[test]
    fn old_format_rejects_zero_level() {
        let mut r = [0u8; 128];
        r[..4].copy_from_slice(&[0x0A, 0x13, 55, 0x00]);
        r[18] = 0;
        assert_eq!(parse_old(&r), None);
    }

    #[test]
    fn new_format_ausdomhub_charging() {
        let mut r = [0u8; 64];
        r[..6].copy_from_slice(&[0x0C, 0x00, 0xC4, 77, 0x00, 0x01]);
        assert_eq!(parse_new(&r), Some((77, true)));
    }

    #[test]
    fn new_format_ausdomhub_on_battery() {
        let mut r = [0u8; 64];
        r[..6].copy_from_slice(&[0x0C, 0x00, 0xC4, 50, 0x00, 0x00]);
        assert_eq!(parse_new(&r), Some((50, false)));
    }

    #[test]
    fn new_format_rejects_wrong_subcommand() {
        let mut r = [0u8; 64];
        r[..6].copy_from_slice(&[0x0C, 0x00, 0xC1, 50, 0x00, 0x01]);
        assert_eq!(parse_new(&r), None);
    }

    #[test]
    fn parser_falls_back_old_when_new_mismatches() {
        let mut r = [0u8; 128];
        r[..4].copy_from_slice(&[0x0A, 0x13, 55, 0x00]);
        r[17] = 1;
        r[18] = 64;
        r[20] = 0;
        assert_eq!(try_parse(&r), Some((64, true)));
    }

    #[test]
    fn parser_prefers_new_when_both_match() {
        let mut r = [0u8; 64];
        r[..6].copy_from_slice(&[0x0C, 0x00, 0xC4, 33, 0x00, 0x01]);
        assert_eq!(try_parse(&r), Some((33, true)));
    }
}
