use mdns_sd::{Receiver, ServiceDaemon, ServiceEvent, ServiceInfo};
use rand::Rng;
use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use super::adb::adb_mdns_services;
use super::error::CliError;

const SERVICE_TYPE_PAIRING: &str = "_adb-tls-pairing._tcp.local.";
const SERVICE_ID_PAIRING: &str = "_adb-tls-pairing._tcp";
const SERVICE_TYPE_CONNECT: &str = "_adb-tls-connect._tcp.local.";
const SERVICE_ID_CONNECT: &str = "_adb-tls-connect._tcp";
const PAIRING_TIMEOUT: Duration = Duration::from_secs(120);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const MDNS_POLL_INTERVAL: Duration = Duration::from_millis(600);
const RECEIVER_POLL_INTERVAL: Duration = Duration::from_millis(150);

pub struct PairService {
    pub service_name: String,
    pub password: String,
    mdns: Option<ServiceDaemon>,
    pairing_receiver: Option<Receiver<ServiceEvent>>,
}

pub struct DeviceInfo {
    pub address: Ipv4Addr,
    pub pairing_port: u16,
    pairing_addresses: HashSet<Ipv4Addr>,
}

fn random_number_string(length: usize) -> String {
    let mut rng = rand::rng();
    (0..length)
        .map(|_| rng.random_range(0..10).to_string())
        .collect()
}

fn random_alphanumeric_string(length: usize) -> String {
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::rng();
    (0..length)
        .map(|_| CHARS[rng.random_range(0..CHARS.len())] as char)
        .collect()
}

fn sort_addresses_preferred(addrs: &mut [Ipv4Addr]) {
    // Prefer regular private LAN addresses (e.g. 192.168.x.x / 10.x.x.x),
    // but keep all valid addresses as fallback (CGNAT, public networks, etc.).
    addrs.sort_by_key(|addr| {
        let score = if addr.is_loopback() || addr.is_unspecified() {
            30
        } else if addr.is_link_local() {
            20
        } else if addr.is_private() {
            0
        } else {
            10
        };
        (score, *addr)
    });
}

fn usable_ipv4_addresses(info: &ServiceInfo) -> Vec<Ipv4Addr> {
    let mut addresses: Vec<Ipv4Addr> = info
        .get_addresses_v4()
        .into_iter()
        .copied()
        .filter(|addr| !addr.is_loopback() && !addr.is_unspecified())
        .collect();
    sort_addresses_preferred(&mut addresses);
    addresses.dedup();
    addresses
}

fn instance_from_fullname(fullname: &str, service_type: &str) -> String {
    if let Some(prefix) = fullname.strip_suffix(service_type) {
        prefix.trim_end_matches('.').to_string()
    } else if let Some((prefix, _)) = fullname.split_once("._adb-tls-") {
        prefix.to_string()
    } else {
        fullname.to_string()
    }
}

fn service_instance_name(info: &ServiceInfo) -> String {
    instance_from_fullname(info.get_fullname(), info.get_type())
}

impl PairService {
    pub fn new() -> Result<Self, CliError> {
        let (mdns, pairing_receiver) = match ServiceDaemon::new() {
            Ok(mdns) => match mdns.browse(SERVICE_TYPE_PAIRING) {
                Ok(receiver) => (Some(mdns), Some(receiver)),
                Err(err) => {
                    crate::debug_println(&format!(
                        "mdns-sd browse failed: {err}. Falling back to ADB mDNS discovery."
                    ));
                    (Some(mdns), None)
                }
            },
            Err(err) => {
                crate::debug_println(&format!(
                    "mdns-sd initialization failed: {err}. Falling back to ADB mDNS discovery."
                ));
                (None, None)
            }
        };

        // Android uses the "studio-" prefix for the temporary pairing service instance
        // name requested through the QR code:
        // WIFI:T:ADB;S:studio-<10 random>;P:<10-digit password>;;
        let service_name = format!("studio-{}", random_alphanumeric_string(10));
        let password = random_number_string(10);

        crate::debug_println(&format!(
            "Created PairService: service_name={}, password={}",
            service_name, password
        ));

        Ok(Self {
            service_name,
            password,
            mdns,
            pairing_receiver,
        })
    }

    pub fn qrtext(&self) -> String {
        format!("WIFI:T:ADB;S:{};P:{};;", self.service_name, self.password)
    }

    pub fn wait_for_pairing(&mut self) -> Result<DeviceInfo, CliError> {
        crate::debug_println(&format!(
            "Browsing for mDNS service: {} (and polling 'adb mdns services')",
            SERVICE_TYPE_PAIRING
        ));
        // The device advertises _adb-tls-pairing._tcp after scanning the QR code.
        // The host must NOT advertise this service itself.
        let deadline = Instant::now() + PAIRING_TIMEOUT;
        let mut next_adb_poll = Instant::now();
        let mut adb_mdns_error_logged = false;

        let result = loop {
            if Instant::now() >= deadline {
                break Err(CliError::MdnsError(mdns_sd::Error::Msg(
                    "Timed out waiting for the device to pair. Make sure the phone scanned the QR code and is connected to the same network."
                        .to_string(),
                )));
            }

            if let Some(receiver) = self.pairing_receiver.as_ref() {
                match receiver.recv_timeout(RECEIVER_POLL_INTERVAL) {
                    Ok(ServiceEvent::ServiceResolved(info)) => {
                        let instance = service_instance_name(&info);
                        crate::debug_println(&format!(
                            "Resolved pairing service (mdns-sd): fullname={} instance={} addrs={:?} port={}",
                            info.get_fullname(),
                            instance,
                            info.get_addresses_v4(),
                            info.get_port()
                        ));
                        let port = info.get_port();
                        let addresses = usable_ipv4_addresses(&info);
                        if instance.eq_ignore_ascii_case(&self.service_name) && port != 0 {
                            if let Some(address) = addresses.first().copied() {
                                let pairing_addresses =
                                    addresses.into_iter().collect::<HashSet<_>>();
                                break Ok(DeviceInfo {
                                    address,
                                    pairing_port: port,
                                    pairing_addresses,
                                });
                            } else {
                                crate::debug_println(
                                    "Pairing service resolved without a usable IPv4 address; waiting for another response...",
                                );
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(flume::RecvTimeoutError::Timeout) => {}
                    Err(flume::RecvTimeoutError::Disconnected) => {
                        crate::debug_println(
                            "mdns-sd browse channel closed; continuing with ADB mDNS discovery only",
                        );
                        self.pairing_receiver = None;
                    }
                }
            } else {
                std::thread::sleep(RECEIVER_POLL_INTERVAL);
            }

            if Instant::now() >= next_adb_poll {
                next_adb_poll = Instant::now() + MDNS_POLL_INTERVAL;
                match adb_mdns_services() {
                    Ok(services) => {
                        if let Some(found) = services.into_iter().find(|service| {
                            service
                                .service_type
                                .eq_ignore_ascii_case(SERVICE_ID_PAIRING)
                                && service.instance.eq_ignore_ascii_case(&self.service_name)
                        }) {
                            crate::debug_println(&format!(
                                "Resolved pairing service (adb mdns): instance={} address={} port={}",
                                found.instance, found.address, found.port
                            ));
                            let mut pairing_addresses = HashSet::new();
                            pairing_addresses.insert(found.address);
                            break Ok(DeviceInfo {
                                address: found.address,
                                pairing_port: found.port,
                                pairing_addresses,
                            });
                        }
                    }
                    Err(err) => {
                        if !adb_mdns_error_logged {
                            crate::debug_println(&format!("ADB mDNS discovery unavailable: {err}"));
                            adb_mdns_error_logged = true;
                        }
                    }
                }
            }
        };

        if let Some(mdns) = &self.mdns {
            let _ = mdns.stop_browse(SERVICE_TYPE_PAIRING);
        }
        result
    }

    /// Browses for the device's _adb-tls-connect service and returns its address and port.
    pub fn wait_for_connect(
        &self,
        device: &DeviceInfo,
        guid: Option<&str>,
    ) -> Result<(Ipv4Addr, u16), CliError> {
        crate::debug_println(&format!(
            "Browsing for connect service: {} (and polling 'adb mdns services')",
            SERVICE_TYPE_CONNECT
        ));
        let connect_receiver = match &self.mdns {
            Some(mdns) => match mdns.browse(SERVICE_TYPE_CONNECT) {
                Ok(receiver) => Some(receiver),
                Err(err) => {
                    crate::debug_println(&format!(
                        "mdns-sd connect browse failed: {err}. Falling back to ADB mDNS discovery."
                    ));
                    None
                }
            },
            None => None,
        };
        let mut receiver_alive = connect_receiver.is_some();
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let mut next_adb_poll = Instant::now();
        let mut adb_mdns_error_logged = false;

        let result = loop {
            if Instant::now() >= deadline {
                break Err(CliError::MdnsError(mdns_sd::Error::Msg(
                    "Timed out waiting for the device's wireless debugging connection service. Make sure Wireless debugging is enabled on the phone and both devices are on the same network."
                        .to_string(),
                )));
            }

            if receiver_alive {
                if let Some(receiver) = connect_receiver.as_ref() {
                    match receiver.recv_timeout(RECEIVER_POLL_INTERVAL) {
                        Ok(ServiceEvent::ServiceResolved(info)) => {
                            let instance = service_instance_name(&info);
                            let addresses = usable_ipv4_addresses(&info);
                            let port = info.get_port();
                            crate::debug_println(&format!(
                                "Resolved connect service (mdns-sd): fullname={} instance={} addrs={:?} port={}",
                                info.get_fullname(),
                                instance,
                                info.get_addresses_v4(),
                                port
                            ));
                            let guid_matches =
                                guid.is_some_and(|guid| instance.eq_ignore_ascii_case(guid));
                            let ip_matches = addresses
                                .iter()
                                .any(|addr| device.pairing_addresses.contains(addr));
                            if port != 0 && (guid_matches || ip_matches) {
                                let address = addresses
                                    .iter()
                                    .copied()
                                    .find(|addr| *addr == device.address)
                                    .or_else(|| {
                                        addresses
                                            .iter()
                                            .copied()
                                            .find(|addr| device.pairing_addresses.contains(addr))
                                    })
                                    .or_else(|| addresses.first().copied());
                                if let Some(address) = address {
                                    break Ok((address, port));
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(flume::RecvTimeoutError::Timeout) => {}
                        Err(flume::RecvTimeoutError::Disconnected) => {
                            crate::debug_println(
                                "mdns-sd connect browse channel closed; continuing with ADB mDNS discovery only",
                            );
                            receiver_alive = false;
                        }
                    }
                }
            } else {
                std::thread::sleep(RECEIVER_POLL_INTERVAL);
            }

            if Instant::now() >= next_adb_poll {
                next_adb_poll = Instant::now() + MDNS_POLL_INTERVAL;
                match adb_mdns_services() {
                    Ok(services) => {
                        if let Some(found) = services.into_iter().find(|service| {
                            if !service
                                .service_type
                                .eq_ignore_ascii_case(SERVICE_ID_CONNECT)
                            {
                                return false;
                            }
                            let guid_matches = guid
                                .is_some_and(|guid| service.instance.eq_ignore_ascii_case(guid));
                            guid_matches || device.pairing_addresses.contains(&service.address)
                        }) {
                            crate::debug_println(&format!(
                                "Resolved connect service (adb mdns): instance={} address={} port={}",
                                found.instance, found.address, found.port
                            ));
                            break Ok((found.address, found.port));
                        }
                    }
                    Err(err) => {
                        if !adb_mdns_error_logged {
                            crate::debug_println(&format!("ADB mDNS discovery unavailable: {err}"));
                            adb_mdns_error_logged = true;
                        }
                    }
                }
            }
        };

        if let Some(mdns) = &self.mdns {
            let _ = mdns.stop_browse(SERVICE_TYPE_CONNECT);
        }
        result
    }
}

impl Drop for PairService {
    fn drop(&mut self) {
        if let Some(mdns) = &self.mdns {
            let _ = mdns.stop_browse(SERVICE_TYPE_PAIRING);
            let _ = mdns.stop_browse(SERVICE_TYPE_CONNECT);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_name_and_password_formats() {
        let name = format!("studio-{}", random_alphanumeric_string(10));
        assert_eq!(name.len(), 17);
        assert!(name.starts_with("studio-"));
        assert!(
            name["studio-".len()..]
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
        );

        let password = random_number_string(10);
        assert_eq!(password.len(), 10);
        assert!(password.chars().all(|ch| ch.is_ascii_digit()));
    }

    #[test]
    fn qr_text_matches_android_format() {
        let service = PairService {
            service_name: "studio-abc123def4".to_string(),
            password: "0123456789".to_string(),
            mdns: None,
            pairing_receiver: None,
        };
        assert_eq!(
            service.qrtext(),
            "WIFI:T:ADB;S:studio-abc123def4;P:0123456789;;"
        );
    }

    #[test]
    fn extracts_instance_names() {
        assert_eq!(
            instance_from_fullname(
                "studio-abc123def4._adb-tls-pairing._tcp.local.",
                "_adb-tls-pairing._tcp.local."
            ),
            "studio-abc123def4"
        );
        assert_eq!(
            instance_from_fullname(
                "adb-R5CT123-abcDEF._adb-tls-connect._tcp.local.",
                "_adb-tls-connect._tcp.local."
            ),
            "adb-R5CT123-abcDEF"
        );
    }
}
