//! Network interfaces from the IP Helper API (`GetIfTable2`).
//!
//! `sysinfo` drops every adapter whose interface GUID is shared with an NDIS
//! filter row, which on many machines hides the wired NIC and VPN adapters.
//! This module owns the Windows interface list instead: real (non-filter)
//! interfaces, link state from `OperStatus`, IPv4 addresses from
//! `GetUnicastIpAddressTable`, and per-interface rates from octet counters.
//! The full table is scanned every 30 s; between scans only the tracked rows
//! are re-read with `GetIfEntry2`.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use flanager_proto::types::NetStats;
use windows::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GetIfEntry2, GetIfTable2, GetUnicastIpAddressTable, MIB_IF_ROW2, MIB_IF_TABLE2,
    MIB_UNICASTIPADDRESS_TABLE,
};
use windows::Win32::Networking::WinSock::AF_INET;

use crate::util::{Clock, is_virtual_interface, rate};

const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
const OPER_UP: i32 = 1;
const OPER_NOT_PRESENT: i32 = 6;
/// `InterfaceAndOperStatusFlags` bits.
const FLAG_HARDWARE: u8 = 0x01;
const FLAG_FILTER: u8 = 0x02;

#[derive(Debug, Clone)]
struct Iface {
    luid: u64,
    name: String,
    hardware: bool,
    filter: bool,
    oper: i32,
    if_type: u32,
    rx_bps: u64,
    tx_bps: u64,
}

/// Full interface-table rescans (to discover new or removed interfaces) are
/// this far apart; in between only the tracked rows are re-read, which is
/// ~30x cheaper than `GetIfTable2` on a host with many filter/miniport rows.
const RESCAN_EVERY: Duration = Duration::from_secs(30);

#[derive(Default)]
pub struct NetState {
    clock: Clock,
    prev: HashMap<u64, (u64, u64)>,
    /// Interfaces that are listed or counted in totals.
    ifaces: Vec<Iface>,
    last_scan: Option<Instant>,
}

impl NetState {
    /// Update the tracked interfaces and their rates. Returns `false` when
    /// nothing could be read, in which case the baseline values stand.
    pub fn refresh(&mut self) -> bool {
        let due = self.last_scan.is_none_or(|t| t.elapsed() >= RESCAN_EVERY);
        let rows = if due { None } else { self.read_tracked() };
        let rows = match rows {
            Some(r) => r,
            None => match scan_table() {
                Some(r) => {
                    self.last_scan = Some(Instant::now());
                    r
                }
                None => return false,
            },
        };
        let elapsed = self.clock.tick();
        let mut prev = std::mem::take(&mut self.prev);
        self.ifaces.clear();
        for mut i in rows {
            let (rx, tx) = (i.rx_bps, i.tx_bps); // raw octet counters here
            if let (Some(secs), Some((pin, pout))) = (elapsed, prev.remove(&i.luid)) {
                i.rx_bps = rate(rx.saturating_sub(pin), secs);
                i.tx_bps = rate(tx.saturating_sub(pout), secs);
            } else {
                i.rx_bps = 0;
                i.tx_bps = 0;
            }
            self.prev.insert(i.luid, (rx, tx));
            self.ifaces.push(i);
        }
        true
    }

    /// Re-read each tracked interface; `None` when one disappeared (forcing
    /// a rescan).
    fn read_tracked(&self) -> Option<Vec<Iface>> {
        self.ifaces
            .iter()
            .map(|i| {
                let mut row = MIB_IF_ROW2::default();
                row.InterfaceLuid.Value = i.luid;
                // SAFETY: row with its LUID set, filled in place.
                unsafe { GetIfEntry2(&mut row) }.ok().ok()?;
                Some(iface_from_row(&row))
            })
            .collect()
    }

    /// Host totals: physical NICs only, so traffic mirrored on virtual
    /// switches, tunnels and filter layers is not counted twice.
    pub fn totals(&self) -> (u64, u64) {
        self.ifaces
            .iter()
            .filter(|i| counts_in_totals(i.hardware, i.filter, &i.name))
            .fold((0, 0), |(rx, tx), i| (rx + i.rx_bps, tx + i.tx_bps))
    }

    /// Interfaces for the detail view, sorted by name.
    pub fn list(&self) -> Vec<NetStats> {
        let addrs = ipv4_by_luid();
        let mut out: Vec<NetStats> = self
            .ifaces
            .iter()
            .filter_map(|i| {
                let mut ipv4 = addrs.get(&i.luid).cloned().unwrap_or_default();
                // Windows keeps APIPA placeholders on adapters that are down.
                if i.oper != OPER_UP {
                    ipv4.retain(|a| !is_link_local(a));
                }
                show_interface(
                    i.filter,
                    i.hardware,
                    i.oper,
                    i.if_type,
                    !ipv4.is_empty(),
                    &i.name,
                )
                .then(|| NetStats {
                    name: i.name.clone(),
                    ipv4,
                    rx_bps: i.rx_bps,
                    tx_bps: i.tx_bps,
                    link_up: i.oper == OPER_UP,
                })
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out.dedup_by(|a, b| a.name == b.name);
        out
    }
}

/// Raw row; `rx_bps`/`tx_bps` hold the octet counters until rates are set.
fn iface_from_row(r: &MIB_IF_ROW2) -> Iface {
    let flags = r.InterfaceAndOperStatusFlags._bitfield;
    Iface {
        // SAFETY: the LUID union is plain data.
        luid: unsafe { r.InterfaceLuid.Value },
        name: wide_cstr(&r.Alias),
        hardware: flags & FLAG_HARDWARE != 0,
        filter: flags & FLAG_FILTER != 0,
        oper: r.OperStatus.0,
        if_type: r.Type,
        rx_bps: r.InOctets,
        tx_bps: r.OutOctets,
    }
}

/// Full `GetIfTable2` scan, keeping interfaces that are listed or counted.
fn scan_table() -> Option<Vec<Iface>> {
    let addrs = ipv4_by_luid();
    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    // SAFETY: out-pointer; the table is freed with FreeMibTable below.
    if unsafe { GetIfTable2(&mut table) }.is_err() || table.is_null() {
        return None;
    }
    let mut out = Vec::new();
    // SAFETY: GetIfTable2 returned a table with `NumEntries` rows.
    unsafe {
        let n = (*table).NumEntries as usize;
        for r in std::slice::from_raw_parts((*table).Table.as_ptr(), n) {
            let i = iface_from_row(r);
            let has_ipv4 = addrs
                .get(&i.luid)
                .is_some_and(|a| a.iter().any(|x| !is_link_local(x)));
            // Interfaces that gain an address later (a VPN connecting) are
            // picked up by the next rescan.
            let listable =
                show_interface(i.filter, i.hardware, i.oper, i.if_type, has_ipv4, &i.name);
            if listable || counts_in_totals(i.hardware, i.filter, &i.name) {
                out.push(i);
            }
        }
        FreeMibTable(table.cast());
    }
    Some(out)
}

/// NDIS lightweight-filter and QoS rows that sometimes lack the filter flag,
/// e.g. `Ethernet-WFP Native MAC Layer LightWeight Filter-0000`.
pub fn looks_like_filter(alias: &str) -> bool {
    let a = alias.to_ascii_lowercase();
    if a.contains("lightweight filter")
        || a.contains("packet scheduler")
        || a.contains("filter driver")
    {
        return true;
    }
    // "<adapter>-<filter name>-0000"
    match alias.rsplit_once('-') {
        Some((head, tail)) => {
            tail.len() == 4 && tail.bytes().all(|b| b.is_ascii_digit()) && head.contains('-')
        }
        None => false,
    }
}

/// Which interfaces the detail view lists: real NICs (even when unplugged, so
/// a dead link is visible) and any other interface that carries an IPv4
/// address (VPNs, Hyper-V/WSL switches). Filter layers, loopback, absent
/// devices and address-less miniports are hidden.
pub fn show_interface(
    filter: bool,
    hardware: bool,
    oper: i32,
    if_type: u32,
    has_ipv4: bool,
    alias: &str,
) -> bool {
    if filter || looks_like_filter(alias) || oper == OPER_NOT_PRESENT {
        return false;
    }
    if if_type == IF_TYPE_SOFTWARE_LOOPBACK {
        return false;
    }
    hardware || has_ipv4
}

pub fn counts_in_totals(hardware: bool, filter: bool, alias: &str) -> bool {
    hardware && !filter && !looks_like_filter(alias) && !is_virtual_interface(alias)
}

fn ipv4_by_luid() -> HashMap<u64, Vec<String>> {
    let mut out: HashMap<u64, Vec<String>> = HashMap::new();
    let mut table: *mut MIB_UNICASTIPADDRESS_TABLE = std::ptr::null_mut();
    // SAFETY: out-pointer, freed below; IPv4 rows hold SOCKADDR_IN.
    unsafe {
        if GetUnicastIpAddressTable(AF_INET, &mut table).is_err() || table.is_null() {
            return out;
        }
        let n = (*table).NumEntries as usize;
        let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), n);
        for r in rows {
            if r.Address.si_family != AF_INET {
                continue;
            }
            let raw = r.Address.Ipv4.sin_addr.S_un.S_addr;
            let ip = Ipv4Addr::from(raw.to_ne_bytes());
            out.entry(r.InterfaceLuid.Value)
                .or_default()
                .push(ip.to_string());
        }
        FreeMibTable(table.cast());
    }
    out
}

fn is_link_local(addr: &str) -> bool {
    addr.starts_with("169.254.")
}

fn wide_cstr(w: &[u16]) -> String {
    let len = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..len])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_rows_are_recognized() {
        assert!(looks_like_filter(
            "Ethernet-WFP Native MAC Layer LightWeight Filter-0000"
        ));
        assert!(looks_like_filter("Wi-Fi-QoS Packet Scheduler-0000"));
        assert!(looks_like_filter("Wi-Fi-Native WiFi Filter Driver-0000"));
        assert!(looks_like_filter(
            "Ethernet-Npcap Packet Driver (NPCAP)-0000"
        ));
        assert!(!looks_like_filter("Wi-Fi"));
        assert!(!looks_like_filter("Ethernet 2"));
        assert!(!looks_like_filter("vEthernet (WSL (Hyper-V firewall))"));
        assert!(!looks_like_filter("Tailscale"));
    }

    #[test]
    fn interface_selection() {
        // Unplugged physical NIC: listed (link down).
        assert!(show_interface(false, true, 2, 6, false, "Ethernet"));
        // VPN with an address: listed.
        assert!(show_interface(false, false, OPER_UP, 53, true, "Tailscale"));
        // WAN miniport without addresses: hidden.
        assert!(!show_interface(
            false,
            false,
            OPER_UP,
            23,
            false,
            "Local Area Connection* 9"
        ));
        // Filter row and absent device: hidden.
        assert!(!show_interface(
            true,
            true,
            OPER_UP,
            6,
            false,
            "Ethernet-WFP 802.3 MAC Layer LightWeight Filter-0000"
        ));
        assert!(!show_interface(
            false,
            false,
            OPER_NOT_PRESENT,
            131,
            false,
            "Teredo Tunneling Pseudo-Interface"
        ));
        // Loopback: hidden even though it has 127.0.0.1.
        assert!(!show_interface(
            false,
            false,
            OPER_UP,
            IF_TYPE_SOFTWARE_LOOPBACK,
            true,
            "Loopback Pseudo-Interface 1"
        ));
    }

    #[test]
    fn totals_only_physical() {
        assert!(counts_in_totals(true, false, "Wi-Fi"));
        assert!(!counts_in_totals(false, false, "Tailscale"));
        assert!(!counts_in_totals(
            true,
            true,
            "Wi-Fi-WFP Native MAC Layer LightWeight Filter-0000"
        ));
        assert!(!counts_in_totals(false, false, "vEthernet (WSL)"));
    }

    #[test]
    fn live_table() {
        let mut n = NetState::default();
        assert!(n.refresh());
        assert!(!n.ifaces.is_empty());
        // Second refresh goes through GetIfEntry2 and keeps the same rows.
        let before: Vec<u64> = n.ifaces.iter().map(|i| i.luid).collect();
        assert!(n.refresh());
        let after: Vec<u64> = n.ifaces.iter().map(|i| i.luid).collect();
        assert_eq!(before, after);
    }
}
