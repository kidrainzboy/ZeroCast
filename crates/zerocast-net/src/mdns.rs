use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use zerocast_protocol::{MDNS_SERVICE_TYPE, PROTOCOL_VERSION};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use tokio::sync::watch;
use tracing::{debug, warn};

use crate::NetError;

/// Metadata for a ZeroCast Server discovered over mDNS-SD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredServer {
    pub service_fullname: String,
    pub server_name: String,
    pub addresses: Vec<IpAddr>,
    pub port: u16,
    pub cert_fp_prefix: String,
    pub monitors: u32,
    pub protocol_ver: u16,
    pub screen_sharing: bool,
    pub file_sync: bool,
}

/// Advertises this Server on `_zerocast._udp.local.` via mDNS-SD.
pub struct MdnsAdvertiser {
    daemon: Option<ServiceDaemon>,
    fullname: String,
    instance_name: String,
    quic_port: u16,
    cert_fp_prefix: String,
    monitor_count: u32,
}

impl MdnsAdvertiser {
    fn build_service_info(
        instance_name: &str,
        quic_port: u16,
        cert_fp_prefix: &str,
        monitor_count: u32,
        screen_sharing: bool,
        file_sync: bool,
    ) -> Result<ServiceInfo, NetError> {
        let host_fqdn = format!("{}.local.", sanitize_server_name(instance_name));
        let ver_str = PROTOCOL_VERSION.to_string();
        let port_str = quic_port.to_string();
        let monitors_str = monitor_count.to_string();
        let screen_str = if screen_sharing { "1" } else { "0" };
        let sync_str = if file_sync { "1" } else { "0" };

        let props = [
            ("ver", ver_str.as_str()),
            ("server", instance_name),
            ("port", port_str.as_str()),
            ("fp", cert_fp_prefix),
            ("monitors", monitors_str.as_str()),
            ("screen", screen_str),
            ("sync", sync_str),
        ];

        ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            instance_name,
            &host_fqdn,
            "",
            quic_port,
            &props[..],
        )
        .map_err(|e| NetError::Mdns(e.to_string()))
        .map(|s| s.enable_addr_auto())
    }

    pub fn register(
        instance_name: &str,
        quic_port: u16,
        cert_fp_prefix: &str,
        monitor_count: u32,
        screen_sharing: bool,
        file_sync: bool,
    ) -> Result<Self, NetError> {
        let daemon = ServiceDaemon::new().map_err(|e| NetError::Mdns(e.to_string()))?;
        let service_info = Self::build_service_info(
            instance_name,
            quic_port,
            cert_fp_prefix,
            monitor_count,
            screen_sharing,
            file_sync,
        )?;
        let fullname = service_info.get_fullname().to_string();
        daemon
            .register(service_info)
            .map_err(|e| NetError::Mdns(e.to_string()))?;

        debug!(
            %fullname,
            quic_port,
            %cert_fp_prefix,
            screen_sharing,
            file_sync,
            "mDNS advertiser registered"
        );
        Ok(Self {
            daemon: Some(daemon),
            fullname,
            instance_name: instance_name.to_string(),
            quic_port,
            cert_fp_prefix: cert_fp_prefix.to_string(),
            monitor_count,
        })
    }

    pub fn update_capabilities(&self, screen_sharing: bool, file_sync: bool) -> Result<(), NetError> {
        let Some(daemon) = self.daemon.as_ref() else {
            return Err(NetError::Mdns("mDNS advertiser is shut down".into()));
        };
        let service_info = Self::build_service_info(
            &self.instance_name,
            self.quic_port,
            &self.cert_fp_prefix,
            self.monitor_count,
            screen_sharing,
            file_sync,
        )?;
        daemon
            .register(service_info)
            .map_err(|e| NetError::Mdns(e.to_string()))?;
        debug!(
            fullname = %self.fullname,
            screen_sharing,
            file_sync,
            "updated mDNS advertiser capabilities"
        );
        Ok(())
    }

    pub fn fullname(&self) -> &str {
        &self.fullname
    }

    fn shutdown_inner(&mut self) {
        if let Some(daemon) = self.daemon.take() {
            if let Err(err) = daemon.unregister(&self.fullname) {
                warn!(?err, "failed to unregister mDNS service");
            }
            if let Err(err) = daemon.shutdown() {
                warn!(?err, "failed to shut down mDNS advertiser daemon");
            }
        }
    }

    pub fn shutdown(mut self) {
        self.shutdown_inner();
    }
}

impl Drop for MdnsAdvertiser {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

/// Continuously browses `_zerocast._udp.local.` and publishes snapshots to subscribers.
pub struct MdnsBrowser {
    daemon: Option<ServiceDaemon>,
    rx: watch::Receiver<Vec<DiscoveredServer>>,
    stop: Arc<AtomicBool>,
    task: Option<tokio::task::JoinHandle<()>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

fn process_mdns_event(
    event: ServiceEvent,
    known: &mut HashMap<String, DiscoveredServer>,
    tx: &watch::Sender<Vec<DiscoveredServer>>,
) -> bool {
    let changed = match event {
        ServiceEvent::ServiceResolved(info) => {
            let fullname = info.get_fullname().to_string();
            let props = info.get_properties();
            let server_name = props
                .get_property_val_str("server")
                .or_else(|| props.get_property_val_str("host"))
                .map(ToString::to_string)
                .unwrap_or_else(|| fullname.clone());
            let port = props
                .get_property_val_str("port")
                .and_then(|v| v.parse::<u16>().ok())
                .unwrap_or_else(|| info.get_port());
            let cert_fp_prefix = props
                .get_property_val_str("fp")
                .unwrap_or("")
                .to_string();
            let monitors = props
                .get_property_val_str("monitors")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(1);
            let protocol_ver = props
                .get_property_val_str("ver")
                .and_then(|v| v.parse::<u16>().ok())
                .unwrap_or(PROTOCOL_VERSION);
            let screen_sharing = props
                .get_property_val_str("screen")
                .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
                .unwrap_or(true);
            let file_sync = props
                .get_property_val_str("sync")
                .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
                .unwrap_or(true);

            let addresses = sort_and_filter_mdns_addresses(info.get_addresses().iter().copied());

            let entry = DiscoveredServer {
                service_fullname: fullname.clone(),
                server_name,
                addresses,
                port,
                cert_fp_prefix,
                monitors,
                protocol_ver,
                screen_sharing,
                file_sync,
            };
            if known.get(&fullname) == Some(&entry) {
                false
            } else {
                known.insert(fullname, entry);
                true
            }
        }
        ServiceEvent::ServiceRemoved(_, fullname) => known.remove(&fullname).is_some(),
        ServiceEvent::SearchStopped(_) => return false,
        _ => false,
    };

    if changed {
        let mut list: Vec<DiscoveredServer> = known.values().cloned().collect();
        list.sort_by(|a, b| a.server_name.cmp(&b.server_name));
        let _ = tx.send(list);
    }
    true
}

impl MdnsBrowser {
    pub fn start() -> Result<Self, NetError> {
        let daemon = ServiceDaemon::new().map_err(|e| NetError::Mdns(e.to_string()))?;
        let receiver = daemon
            .browse(MDNS_SERVICE_TYPE)
            .map_err(|e| NetError::Mdns(e.to_string()))?;

        let (tx, rx) = watch::channel(Vec::new());
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();

        let (task, worker) = if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let task = handle.spawn(async move {
                let mut known: HashMap<String, DiscoveredServer> = HashMap::new();
                while !stop_bg.load(Ordering::Acquire) {
                    let Ok(event) = receiver.recv_async().await else {
                        break;
                    };
                    if !process_mdns_event(event, &mut known, &tx) {
                        break;
                    }
                }
            });
            (Some(task), None)
        } else {
            let worker = std::thread::Builder::new()
                .name("zerocast-mdns-browser".into())
                .spawn(move || {
                    let mut known: HashMap<String, DiscoveredServer> = HashMap::new();
                    while !stop_bg.load(Ordering::Acquire) {
                        let Ok(event) = receiver.recv() else {
                            break;
                        };
                        if !process_mdns_event(event, &mut known, &tx) {
                            break;
                        }
                    }
                })
                .map_err(|e| NetError::Mdns(format!("failed to spawn mDNS browser thread: {e}")))?;
            (None, Some(worker))
        };

        Ok(Self {
            daemon: Some(daemon),
            rx,
            stop,
            task,
            worker,
        })
    }

    pub fn subscribe(&self) -> watch::Receiver<Vec<DiscoveredServer>> {
        self.rx.clone()
    }

    pub fn snapshot(&self) -> Vec<DiscoveredServer> {
        self.rx.borrow().clone()
    }

    fn shutdown_inner(&mut self, join_worker: bool) {
        self.stop.store(true, Ordering::Release);
        if let Some(daemon) = self.daemon.take() {
            let _ = daemon.stop_browse(MDNS_SERVICE_TYPE);
            let _ = daemon.shutdown();
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if join_worker && let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }

    pub fn shutdown(mut self) {
        self.shutdown_inner(true);
    }
}

impl Drop for MdnsBrowser {
    fn drop(&mut self) {
        self.shutdown_inner(false);
    }
}

fn mdns_ip_priority(ip: IpAddr) -> u8 {
    if ip.is_loopback() {
        return 7;
    }
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            if o[0] == 192 && o[1] == 168 {
                0
            } else if o[0] == 10 {
                1
            } else if o[0] == 172 && (16..=31).contains(&o[1]) {
                2
            } else if o[0] == 169 && o[1] == 254 {
                4
            } else {
                3
            }
        }
        IpAddr::V6(v6) => {
            if (v6.segments()[0] & 0xffc0) == 0xfe80 {
                6
            } else {
                5
            }
        }
    }
}

fn sort_and_filter_mdns_addresses(addrs: impl IntoIterator<Item = IpAddr>) -> Vec<IpAddr> {
    let mut filtered: Vec<IpAddr> = addrs
        .into_iter()
        .filter(|ip| !ip.is_unspecified() && !ip.is_multicast())
        .collect();
    if filtered.iter().any(|ip| !ip.is_loopback()) {
        filtered.retain(|ip| !ip.is_loopback());
    }
    filtered.sort_by_key(|&ip| (mdns_ip_priority(ip), ip));
    filtered.dedup();
    filtered
}

fn sanitize_server_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "zerocast-server".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn mdns_addresses_rank_deterministically_and_filter_loopback() {
        let lan_192 = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 25));
        let lan_10 = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));
        let lan_172 = IpAddr::V4(Ipv4Addr::new(172, 20, 1, 9));
        let cgnat = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 12));
        let apipa = IpAddr::V4(Ipv4Addr::new(169, 254, 8, 9));
        let v6_ula = IpAddr::V6(Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 1));
        let v6_ll = IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1));
        let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let unspec = IpAddr::V4(Ipv4Addr::UNSPECIFIED);

        let expected = vec![lan_192, lan_10, lan_172, cgnat, apipa, v6_ula, v6_ll];
        let perm1 = sort_and_filter_mdns_addresses([
            v6_ll, lo, apipa, unspec, cgnat, lan_172, v6_ula, lan_10, lan_192, lan_192,
        ]);
        let perm2 = sort_and_filter_mdns_addresses([
            lan_192, lan_10, cgnat, lan_172, v6_ula, apipa, v6_ll, lo,
        ]);
        assert_eq!(perm1, expected);
        assert_eq!(perm2, expected);

        assert_eq!(sort_and_filter_mdns_addresses([lo]), vec![lo]);
    }
}
