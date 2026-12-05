//            DO WHAT THE FUCK YOU WANT TO PUBLIC LICENSE
//                    Version 2, December 2004
//
// Copyleft (ↄ) meh. <meh@schizofreni.co> | http://meh.schizofreni.co
//
// Everyone is permitted to copy and distribute verbatim or modified
// copies of this license document, and changing it is allowed as long
// as the name is changed.
//
//            DO WHAT THE FUCK YOU WANT TO PUBLIC LICENSE
//   TERMS AND CONDITIONS FOR COPYING, DISTRIBUTION AND MODIFICATION
//
//  0. You just DO WHAT THE FUCK YOU WANT TO.

use std::io::{Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::sys;

use crate::Layer;
use crate::configuration::Configuration;
use crate::device::AbstractDevice;
use crate::error::{Error, Result};
use crate::windows::AbstractDeviceExt;
use wintun_bindings::{Adapter, MAX_RING_CAPACITY, Session, load_from_path};

fn resolve_wintun_file(wintun_file: &Path) -> PathBuf {
    if wintun_file.is_absolute() {
        return wintun_file.to_path_buf();
    }

    if let Ok(current_dir) = std::env::current_dir() {
        for directory in current_dir.ancestors() {
            let candidate = directory.join(wintun_file);
            if candidate.is_file() {
                return candidate;
            }
        }
    }

    if let Ok(executable) = std::env::current_exe() {
        for directory in executable.ancestors() {
            let candidate = directory.join(wintun_file);
            if candidate.is_file() {
                return candidate;
            }
        }
    }

    wintun_file.to_path_buf()
}

fn network_tuple_for_family(
    adapter: &Adapter,
    ipv4: bool,
) -> Result<(IpAddr, IpAddr, Option<IpAddr>)> {
    let address = adapter
        .get_addresses()?
        .into_iter()
        .find(|address| address.is_ipv4() == ipv4)
        .ok_or(Error::InvalidConfig)?;
    let netmask = adapter.get_netmask_of_address(&address)?;
    let gateway = adapter
        .get_gateways()?
        .into_iter()
        .find(|gateway| gateway.is_ipv4() == ipv4);
    Ok((address, netmask, gateway))
}

fn preferred_ip(addresses: Vec<IpAddr>) -> Result<IpAddr> {
    addresses
        .iter()
        .find(|address| address.is_ipv4())
        .or_else(|| addresses.first())
        .copied()
        .ok_or(Error::InvalidConfig)
}

/// A TUN device using the wintun driver.
pub struct Device {
    pub(crate) tun: Tun,
}

impl Device {
    /// Create a new `Device` for the given `Configuration`.
    pub fn new(config: &Configuration) -> Result<Self> {
        let layer = config.layer.unwrap_or(Layer::L3);
        if layer == Layer::L3 {
            let wintun_file = resolve_wintun_file(Path::new(&config.platform_config.wintun_file));
            let wintun = unsafe { load_from_path(wintun_file)? };
            let tun_name = config.tun_name.as_deref().unwrap_or("wintun");
            let guid = config.platform_config.device_guid;
            let adapter = match Adapter::open(&wintun, tun_name) {
                Ok(a) => a,
                Err(e) => {
                    log::debug!("failed to open adapter: {e}");
                    Adapter::create(&wintun, tun_name, tun_name, guid)?
                }
            };
            // Wait for IP interfaces to become configurable on Wintun device.
            match (
                config.platform_config.wait_for_ipv4_interface,
                config.platform_config.wait_for_ipv6_interface,
                config.platform_config.wait_for_interface_timeout,
            ) {
                (false, false, _) => (),
                (ipv4, ipv6, timeout) => {
                    sys::wait_for_interfaces(
                        unsafe { adapter.get_luid().Value },
                        ipv4,
                        ipv6,
                        timeout,
                    )?;
                }
            }
            if let (Some(address), Some(mask)) = (config.address, config.netmask) {
                let gateway = config.destination;
                let luid_value = unsafe { adapter.get_luid().Value };
                match (address, mask) {
                    (IpAddr::V4(addr), IpAddr::V4(mask_v4)) => {
                        sys::set_unicast_address(luid_value, addr, mask_v4)?;
                        if let Some(IpAddr::V4(gw)) = gateway {
                            sys::set_default_route(luid_value, gw)?;
                        }
                    }
                    _ => {
                        adapter.set_network_addresses_tuple(address, mask, gateway)?;
                    }
                }
            }
            if let Some(metric) = config.metric {
                // SAFETY: LUID is always a u64
                let luid = unsafe { adapter.get_luid().Value };
                sys::set_interface_metric(luid, metric.into(), false)?;
                sys::set_interface_metric(luid, metric.into(), true)?;
            }
            if let Some(dns_servers) = &config.platform_config.dns_servers {
                adapter.set_dns_servers(dns_servers)?;
            }
            if let Some(mtu) = config.mtu {
                adapter.set_mtu(mtu as _)?;
            }
            let capacity = config.ring_capacity.unwrap_or(MAX_RING_CAPACITY);
            let session = adapter.start_session(capacity)?;
            let device = Device {
                tun: Tun { session },
            };

            // This is not needed because address/route configuration for this
            // code path is applied above via WinAPI/helper calls.
            // device.configure(config)?;

            Ok(device)
        } else if layer == Layer::L2 {
            todo!()
        } else {
            panic!("unknow layer {layer:?}");
        }
    }

    pub fn split(self) -> (Reader, Writer) {
        let tun = Arc::new(self.tun);
        (Reader(tun.clone()), Writer(tun))
    }

    /// Recv a packet from tun device
    pub fn recv(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.tun.recv(buf)
    }

    /// Send a packet to tun device
    pub fn send(&self, buf: &[u8]) -> std::io::Result<usize> {
        self.tun.send(buf)
    }
}

impl Read for Device {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.tun.read(buf)
    }
}

impl Write for Device {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.tun.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.tun.flush()
    }
}

impl AbstractDevice for Device {
    fn tun_index(&self) -> Result<i32> {
        Ok(self.tun.session.get_adapter().get_adapter_index()? as i32)
    }

    fn tun_name(&self) -> Result<String> {
        Ok(self.tun.session.get_adapter().get_name()?)
    }

    fn set_tun_name(&mut self, value: &str) -> Result<()> {
        Ok(self.tun.session.get_adapter().set_name(value)?)
    }

    fn enabled(&mut self, _value: bool) -> Result<()> {
        Ok(())
    }

    fn address(&self) -> Result<IpAddr> {
        preferred_ip(self.tun.session.get_adapter().get_addresses()?)
    }

    fn set_address(&mut self, value: IpAddr) -> Result<()> {
        let adapter = self.tun.session.get_adapter();
        if let IpAddr::V4(value) = value {
            return Ok(adapter.set_address(value)?);
        }
        let (_, netmask, gateway) = network_tuple_for_family(&adapter, false)?;
        Ok(adapter.set_network_addresses_tuple(value, netmask, gateway)?)
    }

    fn destination(&self) -> Result<IpAddr> {
        // It's just the default gateway in windows.
        preferred_ip(self.tun.session.get_adapter().get_gateways()?)
    }

    fn set_destination(&mut self, value: IpAddr) -> Result<()> {
        let adapter = self.tun.session.get_adapter();
        if let IpAddr::V4(value) = value {
            return Ok(adapter.set_gateway(Some(value))?);
        }
        let (address, netmask, _) = network_tuple_for_family(&adapter, false)?;
        Ok(adapter.set_network_addresses_tuple(address, netmask, Some(value))?)
    }

    fn broadcast(&self) -> Result<IpAddr> {
        Err(Error::NotImplemented)
    }

    fn set_broadcast(&mut self, value: IpAddr) -> Result<()> {
        if value.is_ipv6() {
            return Err(Error::NotImplemented);
        }
        log::debug!("set_broadcast {value} is not need");
        Ok(())
    }

    fn netmask(&self) -> Result<IpAddr> {
        let current_addr = self.address()?;
        self.tun
            .session
            .get_adapter()
            .get_netmask_of_address(&current_addr)
            .map_err(Error::WintunError)
    }

    fn set_netmask(&mut self, value: IpAddr) -> Result<()> {
        let adapter = self.tun.session.get_adapter();
        if let IpAddr::V4(value) = value {
            return Ok(adapter.set_netmask(value)?);
        }
        let (address, _, gateway) = network_tuple_for_family(&adapter, false)?;
        Ok(adapter.set_network_addresses_tuple(address, value, gateway)?)
    }

    fn mtu(&self) -> Result<u16> {
        let mtu = self.tun.session.get_adapter().get_mtu()?;
        Ok(mtu as u16)
    }

    fn set_mtu(&mut self, mtu: u16) -> Result<()> {
        self.tun.session.get_adapter().set_mtu(mtu as _)?;
        Ok(())
    }

    fn packet_information(&self) -> bool {
        // Note: wintun does not support packet information
        false
    }
}

impl AbstractDeviceExt for Device {
    fn tun_luid(&self) -> u64 {
        // SAFETY: LUID is always a u64
        unsafe { self.tun.session.get_adapter().get_luid().Value }
    }
}

pub struct Tun {
    session: Arc<Session>,
}

impl Tun {
    pub fn get_session(&self) -> Arc<Session> {
        self.session.clone()
    }
    fn read_by_ref(&self, mut buf: &mut [u8]) -> std::io::Result<usize> {
        use std::io::{Error, ErrorKind::ConnectionAborted};
        match self.session.receive_blocking() {
            Ok(pkt) => match std::io::copy(&mut pkt.bytes(), &mut buf) {
                Ok(n) => Ok(n as usize),
                Err(e) => Err(e),
            },
            Err(e) => Err(Error::new(ConnectionAborted, e)),
        }
    }
    fn write_by_ref(&self, mut buf: &[u8]) -> std::io::Result<usize> {
        use std::io::{Error, ErrorKind::OutOfMemory};
        let size = buf.len();
        match self.session.allocate_send_packet(size as u16) {
            Err(e) => Err(Error::new(OutOfMemory, e)),
            Ok(mut packet) => match std::io::copy(&mut buf, &mut packet.bytes_mut()) {
                Ok(s) => {
                    self.session.send_packet(packet);
                    Ok(s as usize)
                }
                Err(e) => Err(e),
            },
        }
    }

    /// Recv a packet from tun device
    pub fn recv(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.read_by_ref(buf)
    }

    /// Send a packet to tun device
    pub fn send(&self, buf: &[u8]) -> std::io::Result<usize> {
        self.write_by_ref(buf)
    }
}

impl Read for Tun {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.read_by_ref(buf)
    }
}

impl Write for Tun {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.write_by_ref(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// impl Drop for Tun {
//     fn drop(&mut self) {
//         // The session has implemented drop
//         if let Err(err) = self.session.shutdown() {
//             log::error!("failed to shutdown session: {:?}", err);
//         }
//     }
// }

#[repr(transparent)]
pub struct Reader(Arc<Tun>);

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read_by_ref(buf)
    }
}

#[repr(transparent)]
pub struct Writer(Arc<Tun>);

impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write_by_ref(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
