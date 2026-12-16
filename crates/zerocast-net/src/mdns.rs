use std::{collections::HashMap, net::IpAddr};

use zerocast_protocol::{MDNS_SERVICE_TYPE, PROTOCOL_VERSION};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use tokio::sync::watch;
use tracing::{debug, warn};

use crate::NetError;

/// Metadata for a ZeroCast Host discovered over mDNS-SD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredHost {
    pub service_fullname: String,
    pub host_name: String,
    pub addresses: Vec<IpAddr>,
    pub port: u16,
    pub cert_fp_prefix: String,
    pub monitors: u32,
    pub protocol_ver: u16,
}

/// Advertises this Host on `_zerocast._udp.local.` via mDNS-SD.
pub struct MdnsAdvertiser {
    daemon: ServiceDaemon,
    fullname: String,
}

impl MdnsAdvertiser {
    pub fn register(
        instance_name: &str,
        quic_port: u16,
        cert_fp_prefix: &str,
        monitor_count: u32,
    ) -> Result<Self, NetError> {
        let daemon = ServiceDaemon::new().map_err(|e| NetError::Mdns(e.to_string()))?;

        let host_fqdn = format!("{}.local.", sanitize_hostname(instance_name));
        let ver_str = PROTOCOL_VERSION.to_string();
        let port_str = quic_port.to_string();
        let monitors_str = monitor_count.to_string();

        let props = [
            ("ver", ver_str.as_str()),
            ("host", instance_name),
            ("port", port_str.as_str()),
            ("fp", cert_fp_prefix),
            ("monitors", monitors_str.as_str()),
        ];

        let service_info = ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            instance_name,
            &host_fqdn,
            "",
            quic_port,
            &props[..],
        )
        .map_err(|e| NetError::Mdns(e.to_string()))?
        .enable_addr_auto();

        let fullname = service_info.get_fullname().to_string();
        daemon
            .register(service_info)
            .map_err(|e| NetError::Mdns(e.to_string()))?;

        debug!(%fullname, quic_port, %cert_fp_prefix, "mDNS advertiser registered");
        Ok(Self { daemon, fullname })
    }

    pub fn fullname(&self) -> &str {
        &self.fullname
    }

    pub fn shutdown(self) {
        if let Err(err) = self.daemon.unregister(&self.fullname) {
            warn!(?err, "failed to unregister mDNS service");
        }
        if let Err(err) = self.daemon.shutdown() {
            warn!(?err, "failed to shut down mDNS advertiser daemon");
        }
    }
}

/// Continuously browses `_zerocast._udp.local.` and publishes snapshots to subscribers.
pub struct MdnsBrowser {
    daemon: ServiceDaemon,
    rx: watch::Receiver<Vec<DiscoveredHost>>,
    task: tokio::task::JoinHandle<()>,
}

impl MdnsBrowser {
    pub fn start() -> Result<Self, NetError> {
        let daemon = ServiceDaemon::new().map_err(|e| NetError::Mdns(e.to_string()))?;
        let receiver = daemon
            .browse(MDNS_SERVICE_TYPE)
            .map_err(|e| NetError::Mdns(e.to_string()))?;

        let (tx, rx) = watch::channel(Vec::new());

        let task = tokio::spawn(async move {
            let mut known: HashMap<String, DiscoveredHost> = HashMap::new();
            while let Ok(event) = receiver.recv_async().await {
                let changed = match event {
                    ServiceEvent::ServiceResolved(info) => {
                        let fullname = info.get_fullname().to_string();
                        let props = info.get_properties();
                        let host_name = props
                            .get_property_val_str("host")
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

                        let mut addresses: Vec<IpAddr> = info.get_addresses().iter().copied().collect();
                        addresses.sort_by_key(|ip| match ip {
                            IpAddr::V4(_) => 0,
                            IpAddr::V6(_) => 1,
                        });

                        known.insert(
                            fullname.clone(),
                            DiscoveredHost {
                                service_fullname: fullname,
                                host_name,
                                addresses,
                                port,
                                cert_fp_prefix,
                                monitors,
                                protocol_ver,
                            },
                        );
                        true
                    }
                    ServiceEvent::ServiceRemoved(_, fullname) => known.remove(&fullname).is_some(),
                    _ => false,
                };

                if changed {
                    let mut list: Vec<DiscoveredHost> = known.values().cloned().collect();
                    list.sort_by(|a, b| a.host_name.cmp(&b.host_name));
                    let _ = tx.send(list);
                }
            }
        });

        Ok(Self { daemon, rx, task })
    }

    pub fn subscribe(&self) -> watch::Receiver<Vec<DiscoveredHost>> {
        self.rx.clone()
    }

    pub fn snapshot(&self) -> Vec<DiscoveredHost> {
        self.rx.borrow().clone()
    }

    pub fn shutdown(self) {
        self.task.abort();
        let _ = self.daemon.stop_browse(MDNS_SERVICE_TYPE);
        let _ = self.daemon.shutdown();
    }
}

fn sanitize_hostname(raw: &str) -> String {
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
        "zerocast-host".to_string()
    } else {
        trimmed.to_string()
    }
}
