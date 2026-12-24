//! Finding an agent by its host ID, whatever address it has today.
//!
//! Two sources, neither of which is trusted: an address only decides where to
//! connect, and the TLS handshake then proves who answered.
//!
//! - **On the local network**, the viewer broadcasts a question and the agent
//!   answers from the address and port it serves on.
//! - **Everywhere else** (a VPN, another subnet), broadcasts do not arrive.
//!   Agents therefore report their own addresses in `Welcome`, and the viewer
//!   remembers them.
//!
//! ```text
//! question: "FLFIND01" | nonce (16) | tag (32), one per CA certificate
//! answer:   "FLHERE01" | nonce (16) | tag (32)
//! ```
//!
//! A tag is an HMAC keyed with the fleet CA certificate over the nonce and the
//! host ID. It keeps host IDs out of these packets and strangers from getting
//! answers, but it is not authentication: every member has that certificate.
//! A host that is not found this way is also tried under its ID as a DNS name,
//! which does put the ID on the network.
//!
//! An answer is never larger than its question, so agents cannot be used to
//! amplify traffic.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use ring::rand::SecureRandom;
use ring::{digest, hmac};
use tokio::net::UdpSocket;
use tokio::task::JoinSet;

use crate::fsutil;
use crate::tls::{self, TlsError};

const QUESTION: &[u8; 8] = b"FLFIND01";
const ANSWER: &[u8; 8] = b"FLHERE01";
const NONCE: usize = 16;
const TAG: usize = 32;
const HEAD: usize = 8 + NONCE;
/// CA certificates considered, for a fleet that is changing its CA.
const MAX_KEYS: usize = 4;
/// The question is repeated because broadcasts get lost, on Wi-Fi above all.
const ASK_EVERY: Duration = Duration::from_millis(200);
const ASK_FOR: Duration = Duration::from_millis(600);
/// Addresses an agent reports, and a viewer remembers, per host.
pub(crate) const MAX_ADDRESSES: usize = 8;

/// The fleet's keys for questions and answers, from its CA certificates.
#[derive(Clone)]
pub struct FleetKeys(Vec<hmac::Key>);

impl FleetKeys {
    pub fn load(ca_cert: &Path) -> Result<Self, TlsError> {
        Ok(Self(
            tls::load_certs(ca_cert)?
                .iter()
                .take(MAX_KEYS)
                .map(|c| {
                    let hash = digest::digest(&digest::SHA256, c);
                    hmac::Key::new(hmac::HMAC_SHA256, hash.as_ref())
                })
                .collect(),
        ))
    }
}

fn message(kind: &[u8; 8], nonce: &[u8], host_id: &str) -> Vec<u8> {
    [kind, nonce, host_id.as_bytes()].concat()
}

fn question(keys: &FleetKeys, nonce: &[u8; NONCE], host_id: &str) -> Vec<u8> {
    let mut out = [QUESTION.as_slice(), nonce].concat();
    for key in &keys.0 {
        out.extend_from_slice(hmac::sign(key, &message(QUESTION, nonce, host_id)).as_ref());
    }
    out
}

/// The answer to `packet`, if it asks for this host.
fn answer(keys: &FleetKeys, host_id: &str, packet: &[u8]) -> Option<Vec<u8>> {
    let (head, tags) = packet.split_at_checked(HEAD)?;
    let nonce = head.strip_prefix(QUESTION)?;
    if tags.len() > MAX_KEYS * TAG {
        return None;
    }
    let asked = message(QUESTION, nonce, host_id);
    let key = keys.0.iter().find(|key| {
        tags.as_chunks::<TAG>()
            .0
            .iter()
            .any(|tag| hmac::verify(key, &asked, tag).is_ok())
    })?;
    let tag = hmac::sign(key, &message(ANSWER, nonce, host_id));
    Some([ANSWER.as_slice(), nonce, tag.as_ref()].concat())
}

fn is_answer(keys: &FleetKeys, nonce: &[u8; NONCE], host_id: &str, packet: &[u8]) -> bool {
    let Some((head, tag)) = packet.split_at_checked(HEAD) else {
        return false;
    };
    head.strip_prefix(ANSWER) == Some(nonce.as_slice())
        && keys
            .0
            .iter()
            .any(|key| hmac::verify(key, &message(ANSWER, nonce, host_id), tag).is_ok())
}

/// Agent side: answer questions about `host_id` on `socket`, which must have
/// the port of the agent's TCP listener. Never returns.
pub async fn serve(socket: UdpSocket, keys: FleetKeys, host_id: String) {
    let mut buf = [0u8; HEAD + MAX_KEYS * TAG + 1];
    loop {
        match socket.recv_from(&mut buf).await {
            Ok((n, from)) => {
                if let Some(reply) = answer(&keys, &host_id, &buf[..n]) {
                    let _ = socket.send_to(&reply, from).await;
                }
            }
            // Windows reports an unreachable earlier recipient or an oversized
            // packet here. Neither ends the socket, but do not spin on errors.
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
}

/// The broadcast address of a network, unless it is a point-to-point link.
fn broadcast(ip: Ipv4Addr, netmask: Ipv4Addr) -> Option<Ipv4Addr> {
    let host_bits = !u32::from(netmask);
    (host_bits > 1).then(|| Ipv4Addr::from(u32::from(ip) | host_bits))
}

/// Own address and broadcast address of every network this machine is on.
fn networks() -> Vec<(Ipv4Addr, Ipv4Addr)> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .iter()
        .filter_map(|i| match &i.addr {
            if_addrs::IfAddr::V4(a) if usable(IpAddr::V4(a.ip)) => {
                Some((a.ip, broadcast(a.ip, a.netmask)?))
            }
            _ => None,
        })
        .collect()
}

/// Ask every local network for `host_id` and return the first answer's
/// address. `ports` are the ports agents may serve on.
async fn ask(
    keys: &FleetKeys,
    host_id: &str,
    ports: &[u16],
    networks: Vec<(Ipv4Addr, Ipv4Addr)>,
) -> Option<SocketAddr> {
    let mut nonce = [0u8; NONCE];
    ring::rand::SystemRandom::new().fill(&mut nonce).ok()?;
    let packet = question(keys, &nonce, host_id);
    let mut asking = JoinSet::new();
    for (own, broadcast) in networks {
        // One socket per network: otherwise the system picks a single one.
        let Ok(socket) = UdpSocket::bind((own, 0)).await else {
            continue;
        };
        if socket.set_broadcast(true).is_err() {
            continue;
        }
        let (keys, host_id, packet) = (keys.clone(), host_id.to_owned(), packet.clone());
        let ports = ports.to_vec();
        asking.spawn(async move {
            let mut buf = [0u8; HEAD + TAG + 1];
            let mut again = tokio::time::interval(ASK_EVERY);
            loop {
                tokio::select! {
                    _ = again.tick() => for port in &ports {
                        let _ = socket.send_to(&packet, (broadcast, *port)).await;
                    },
                    r = socket.recv_from(&mut buf) => match r {
                        Ok((n, from)) if is_answer(&keys, &nonce, &host_id, &buf[..n]) => {
                            return from;
                        }
                        Ok(_) => {}
                        Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                    },
                }
            }
        });
    }
    // Dropping the set ends the other questions.
    tokio::time::timeout(ASK_FOR, asking.join_next())
        .await
        .ok()??
        .ok()
}

/// Whether another machine could reach this address.
fn usable(ip: IpAddr) -> bool {
    !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_multicast()
        && match ip {
            IpAddr::V4(ip) => !ip.is_link_local() && !ip.is_broadcast(),
            IpAddr::V6(ip) => !ip.is_unicast_link_local(),
        }
}

/// Bridges for containers and guests on this machine. Many hosts have the
/// same addresses there, and nobody outside can reach them.
fn is_bridge(name: &str) -> bool {
    [
        "docker",
        "br-",
        "veth",
        "virbr",
        "cni",
        "flannel",
        "podman",
        // Windows' own. Other `vEthernet` adapters may be the way to the LAN.
        "vEthernet (WSL",
        "vEthernet (Default Switch",
    ]
    .iter()
    .any(|p| name.starts_with(p))
}

/// Whether a listener on `listen` accepts connections to every IPv4 address of
/// this machine. Windows keeps IPv6 listeners to IPv6.
pub fn serves_all_ipv4(listen: SocketAddr) -> bool {
    listen.ip().is_unspecified() && (listen.is_ipv4() || !cfg!(windows))
}

/// The addresses at which an agent listening on `listen` can be reached.
/// May block for a moment.
pub fn own_addresses(listen: SocketAddr) -> Vec<String> {
    let ips = if listen.ip().is_unspecified() {
        if_addrs::get_if_addrs()
            .unwrap_or_default()
            .iter()
            .filter(|i| !is_bridge(&i.name))
            .map(|i| i.ip())
            .filter(|ip| {
                if ip.is_ipv4() {
                    serves_all_ipv4(listen)
                } else {
                    listen.is_ipv6()
                }
            })
            .collect()
    } else {
        vec![listen.ip()]
    };
    let mut ips: Vec<IpAddr> = ips.into_iter().filter(|ip| usable(*ip)).collect();
    // IPv6 hosts collect temporary addresses; these must not push out others.
    ips.sort_by_key(IpAddr::is_ipv6);
    ips.truncate(MAX_ADDRESSES);
    ips.iter()
        .map(|ip| SocketAddr::new(*ip, listen.port()).to_string())
        .collect()
}

/// Viewer side: what is needed to find hosts of one fleet.
pub struct Finder {
    keys: FleetKeys,
    /// Where addresses reported by agents are remembered.
    memory: Option<PathBuf>,
    writing: std::sync::Mutex<()>,
}

/// Host ID to addresses, as stored on disk.
type Memory = BTreeMap<String, Vec<String>>;

impl Finder {
    /// `memory` is a file only this user can write, or `None` to forget.
    pub fn new(ca_cert: &Path, memory: Option<PathBuf>) -> Result<Self, TlsError> {
        Ok(Self {
            keys: FleetKeys::load(ca_cert)?,
            memory,
            writing: Default::default(),
        })
    }

    /// The default file for remembered addresses.
    pub fn default_memory() -> Option<PathBuf> {
        Some(crate::config::cache_dir()?.join("addresses.toml"))
    }

    /// Ask the local networks where `host_id` is.
    pub async fn ask(&self, host_id: &str, ports: &[u16]) -> Option<SocketAddr> {
        let networks = tokio::task::spawn_blocking(networks).await.ok()?;
        ask(&self.keys, host_id, ports, networks).await
    }

    fn read(&self) -> Memory {
        self.memory
            .as_deref()
            .and_then(|p| fsutil::read_text(p, fsutil::MAX_SMALL_FILE).ok())
            .and_then(|text| toml::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Addresses the host reported when it was last connected.
    pub fn remembered(&self, host_id: &str) -> Vec<String> {
        clean(&self.read().remove(host_id).unwrap_or_default())
    }

    /// Remember the addresses an authenticated agent reported.
    pub fn remember(&self, host_id: &str, reported: &[String]) {
        let (Some(path), addresses) = (&self.memory, clean(reported)) else {
            return;
        };
        if addresses.is_empty() {
            return;
        }
        let _one_at_a_time = self.writing.lock().unwrap_or_else(|e| e.into_inner());
        let mut all = self.read();
        if all.get(host_id) == Some(&addresses) {
            return;
        }
        all.insert(host_id.to_owned(), addresses);
        let written = toml::to_string(&all)
            .map_err(std::io::Error::other)
            .and_then(|text| {
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                let new = path.with_extension(format!("{}.new", std::process::id()));
                std::fs::write(&new, text)?;
                std::fs::rename(&new, path).inspect_err(|_| drop(std::fs::remove_file(&new)))
            });
        // Only costs the shortcut next time.
        drop(written);
    }
}

/// Keep what can be an address of another machine.
fn clean(addresses: &[String]) -> Vec<String> {
    addresses
        .iter()
        .filter_map(|a| a.parse::<SocketAddr>().ok())
        .filter(|a| a.port() != 0 && usable(a.ip()))
        .take(MAX_ADDRESSES)
        .map(|a| a.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(certs: &[&[u8]]) -> FleetKeys {
        FleetKeys(
            certs
                .iter()
                .map(|c| hmac::Key::new(hmac::HMAC_SHA256, c))
                .collect(),
        )
    }

    #[test]
    fn only_the_asked_host_of_the_same_fleet_answers() {
        let nonce = [7u8; NONCE];
        let fleet = keys(&[b"ca"]);
        let q = question(&fleet, &nonce, "box");
        let a = answer(&fleet, "box", &q).unwrap();
        assert!(is_answer(&fleet, &nonce, "box", &a));
        assert!(a.len() <= q.len(), "must not amplify");
        assert!(!q.windows(3).any(|w| w == b"box"), "the name is not sent");

        assert!(answer(&fleet, "other", &q).is_none());
        assert!(answer(&keys(&[b"another ca"]), "box", &q).is_none());
        assert!(!is_answer(&fleet, &[8u8; NONCE], "box", &a), "replayed");
        assert!(!is_answer(&fleet, &nonce, "other", &a));
        assert!(!is_answer(&fleet, &nonce, "box", &q), "echoed question");

        // While the CA changes, one side may know both certificates.
        let both = keys(&[b"new ca", b"ca"]);
        assert!(answer(&both, "box", &q).is_some());
        let q = question(&both, &nonce, "box");
        let a = answer(&fleet, "box", &q).unwrap();
        assert!(is_answer(&both, &nonce, "box", &a));
    }

    #[test]
    fn malformed_packets_are_ignored() {
        let fleet = keys(&[b"ca"]);
        let good = question(&fleet, &[7u8; NONCE], "box");
        for n in 0..good.len() {
            assert!(answer(&fleet, "box", &good[..n]).is_none(), "{n}");
        }
        let a = answer(&fleet, "box", &good).unwrap();
        for n in 0..a.len() {
            assert!(!is_answer(&fleet, &[7u8; NONCE], "box", &a[..n]), "{n}");
        }
        let long = [good.as_slice(), &[0u8; MAX_KEYS * TAG]].concat();
        assert!(answer(&fleet, "box", &long).is_none());
    }

    #[tokio::test]
    async fn asks_until_the_agent_answers() {
        let fleet = keys(&[b"ca"]);
        let agent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = agent.local_addr().unwrap();
        // A closed port first: Windows then reports an error on the socket.
        let ports = [1, addr.port()];
        let here = vec![(Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST)];
        let started = std::time::Instant::now();
        assert_eq!(ask(&fleet, "box", &ports, here.clone()).await, None);
        assert!(started.elapsed() < ASK_FOR * 3);
        tokio::spawn(serve(agent, fleet.clone(), "box".into()));
        assert_eq!(ask(&fleet, "box", &ports, here.clone()).await, Some(addr));
        assert_eq!(ask(&fleet, "other", &ports, here).await, None);
    }

    #[test]
    fn reported_addresses_are_checked_and_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("addresses.toml");
        let finder = || Finder {
            keys: keys(&[b"ca"]),
            memory: Some(path.clone()),
            writing: Default::default(),
        };
        let list = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let f = finder();
        assert!(f.remembered("box").is_empty());
        f.remember(
            "box",
            &list(&[
                "192.0.2.15:9420",
                "127.0.0.1:9420",
                "169.254.1.1:9420",
                "evil.example:9420",
                "100.64.0.15:0",
                "100.64.0.15:9420",
            ]),
        );
        f.remember("b.example", &list(&["198.51.100.7:9421"]));
        // A host that reports nothing keeps what is known.
        f.remember("box", &[]);
        let f = finder();
        assert_eq!(f.remembered("box"), ["192.0.2.15:9420", "100.64.0.15:9420"]);
        assert_eq!(f.remembered("b.example"), ["198.51.100.7:9421"]);
        std::fs::write(&path, "not toml [").unwrap();
        assert!(f.remembered("box").is_empty());
        f.remember("box", &list(&["192.0.2.16:9420"]));
        assert_eq!(f.remembered("box"), ["192.0.2.16:9420"]);
    }

    #[test]
    fn own_addresses_match_the_listener() {
        let at = |s: &str| own_addresses(s.parse().unwrap());
        assert_eq!(at("192.0.2.15:9420"), ["192.0.2.15:9420"]);
        assert!(at("127.0.0.1:9420").is_empty());
        for a in at("0.0.0.0:9421") {
            let a: SocketAddr = a.parse().unwrap();
            assert!(a.is_ipv4() && usable(a.ip()) && a.port() == 9421, "{a}");
        }
        assert!(is_bridge("vEthernet (WSL (Hyper-V firewall))"));
        assert!(!is_bridge("vEthernet (External)") && !is_bridge("Ethernet"));
        let any_v4 = |a: &String| a.parse::<SocketAddr>().unwrap().is_ipv4();
        if cfg!(windows) {
            assert!(!at("[::]:9421").iter().any(any_v4), "IPv6 only");
        }
    }
}
