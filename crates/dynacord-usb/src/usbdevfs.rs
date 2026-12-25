//! Direct Linux `usbdevfs` USB discovery and asynchronous URB transport.
//!
//! Talks directly to `/dev/bus/usb/BBB/DDD` via Linux's frozen `<linux/usbdevice_fs.h>`
//! UAPI ioctls — zero `libusb` dependency, full Isochronous OUT/IN + Bulk IN/OUT +
//! Interrupt IN/OUT + EP0 Control support across every Linux distribution and architecture.

use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::ffi::{c_char, c_int, c_uint, c_void, CString};
use std::fs;
use std::io;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use dynacord_proto::control::{self, SetupPacket};
use dynacord_proto::descriptor::{ParsedDescriptors, ResolvedEndpoints};
use dynacord_proto::{BusSpeed, PID_DYNACORD, VID_DYNACORD};

use crate::virtual_usb;

// ---------------------------------------------------------------------------
// Linux <asm-generic/ioctl.h> & <linux/usbdevice_fs.h> UAPI definitions
// ---------------------------------------------------------------------------

const IOC_NRBITS: u32 = 8;
const IOC_TYPEBITS: u32 = 8;
const IOC_SIZEBITS: u32 = 14;
const IOC_NRSHIFT: u32 = 0;
const IOC_TYPESHIFT: u32 = IOC_NRSHIFT + IOC_NRBITS;
const IOC_SIZESHIFT: u32 = IOC_TYPESHIFT + IOC_TYPEBITS;
const IOC_DIRSHIFT: u32 = IOC_SIZESHIFT + IOC_SIZEBITS;

const IOC_NONE: u32 = 0;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> libc::c_ulong {
    (((dir) << IOC_DIRSHIFT)
        | ((ty as u32) << IOC_TYPESHIFT)
        | ((nr as u32) << IOC_NRSHIFT)
        | ((size as u32) << IOC_SIZESHIFT)) as libc::c_ulong
}

const fn io_nr(ty: u8, nr: u8) -> libc::c_ulong {
    ioc(IOC_NONE, ty, nr, 0)
}
const fn ior<T>(ty: u8, nr: u8) -> libc::c_ulong {
    ioc(IOC_READ, ty, nr, std::mem::size_of::<T>())
}
const fn iow<T>(ty: u8, nr: u8) -> libc::c_ulong {
    ioc(IOC_WRITE, ty, nr, std::mem::size_of::<T>())
}
const fn iowr<T>(ty: u8, nr: u8) -> libc::c_ulong {
    ioc(IOC_READ | IOC_WRITE, ty, nr, std::mem::size_of::<T>())
}

pub const USBDEVFS_MAGIC: u8 = b'U';

pub const USBDEVFS_URB_ISO_ASAP: c_uint = 0x02;
pub const USBDEVFS_URB_TYPE_ISO: u8 = 0;
pub const USBDEVFS_URB_TYPE_INTERRUPT: u8 = 1;
pub const USBDEVFS_URB_TYPE_BULK: u8 = 3;

pub const USBDEVFS_DISCONNECT_CLAIM_EXCEPT_DRIVER: c_uint = 0x02;
pub const USBDEVFS_MAXDRIVERNAME: usize = 255;

#[repr(C)]
pub struct UsbdevfsCtrlTransfer {
    pub b_request_type: u8,
    pub b_request: u8,
    pub w_value: u16,
    pub w_index: u16,
    pub w_length: u16,
    pub timeout: u32,
    pub data: *mut c_void,
}

#[repr(C)]
pub struct UsbdevfsSetInterface {
    pub interface: c_uint,
    pub altsetting: c_uint,
}

#[repr(C)]
struct UsbdevfsIoctl {
    ifno: c_int,
    ioctl_code: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct UsbdevfsDisconnectClaim {
    interface: c_uint,
    flags: c_uint,
    driver: [c_char; USBDEVFS_MAXDRIVERNAME + 1],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct UsbdevfsIsoPacketDesc {
    pub length: c_uint,
    pub actual_length: c_uint,
    pub status: c_uint,
}

#[repr(C)]
pub struct UsbdevfsUrb {
    pub urb_type: u8,
    pub endpoint: u8,
    pub status: c_int,
    pub flags: c_uint,
    pub buffer: *mut c_void,
    pub buffer_length: c_int,
    pub actual_length: c_int,
    pub start_frame: c_int,
    pub number_of_packets: c_int,
    pub error_count: c_int,
    pub signr: c_uint,
    pub usercontext: *mut c_void,
    // Followed immediately in memory by `number_of_packets` `UsbdevfsIsoPacketDesc` elements.
}

pub const USBDEVFS_CONTROL: libc::c_ulong = iowr::<UsbdevfsCtrlTransfer>(USBDEVFS_MAGIC, 0);
pub const USBDEVFS_SETINTERFACE: libc::c_ulong = ior::<UsbdevfsSetInterface>(USBDEVFS_MAGIC, 4);
pub const USBDEVFS_SETCONFIGURATION: libc::c_ulong = ior::<c_uint>(USBDEVFS_MAGIC, 5);
pub const USBDEVFS_SUBMITURB: libc::c_ulong = ior::<UsbdevfsUrb>(USBDEVFS_MAGIC, 10);
pub const USBDEVFS_DISCARDURB: libc::c_ulong = io_nr(USBDEVFS_MAGIC, 11);
pub const USBDEVFS_REAPURB: libc::c_ulong = iow::<*mut c_void>(USBDEVFS_MAGIC, 12);
pub const USBDEVFS_REAPURBNDELAY: libc::c_ulong = iow::<*mut c_void>(USBDEVFS_MAGIC, 13);
pub const USBDEVFS_CLAIMINTERFACE: libc::c_ulong = ior::<c_uint>(USBDEVFS_MAGIC, 15);
pub const USBDEVFS_RELEASEINTERFACE: libc::c_ulong = ior::<c_uint>(USBDEVFS_MAGIC, 16);
pub const USBDEVFS_IOCTL: libc::c_ulong = iowr::<UsbdevfsIoctl>(USBDEVFS_MAGIC, 18);
pub const USBDEVFS_RESET: libc::c_ulong = io_nr(USBDEVFS_MAGIC, 20);
pub const USBDEVFS_CLEAR_HALT: libc::c_ulong = ior::<c_uint>(USBDEVFS_MAGIC, 21);
pub const USBDEVFS_DISCONNECT: libc::c_ulong = io_nr(USBDEVFS_MAGIC, 22);
pub const USBDEVFS_DISCONNECT_CLAIM: libc::c_ulong =
    ior::<UsbdevfsDisconnectClaim>(USBDEVFS_MAGIC, 27);
pub const USBDEVFS_GET_SPEED: libc::c_ulong = io_nr(USBDEVFS_MAGIC, 31);

// Linux <linux/usb/ch9.h> enum usb_device_speed
const USB_SPEED_FULL: c_int = 2;
pub const USB_SPEED_HIGH: c_int = 3;

/// `ioctl` on a USB device node, or the same request answered by a [`virtual_usb`] console.
///
/// # Safety
/// `arg` must be valid for `req`.
unsafe fn usb_ioctl<T>(fd: RawFd, req: libc::c_ulong, arg: *mut T) -> c_int {
    if let Some(console) = virtual_usb::lookup(fd) {
        return console.ioctl(req, arg as *mut c_void).unwrap_or_else(|e| {
            *libc::__errno_location() = e.raw_os_error().unwrap_or(libc::EIO);
            -1
        });
    }
    libc::ioctl(fd, req as _, arg)
}

/// The packet descriptors that follow a URB in memory.
///
/// # Safety
/// `urb` must have been allocated by [`AsyncUrb::new`].
pub unsafe fn iso_desc_ptr(urb: *mut UsbdevfsUrb) -> *mut UsbdevfsIsoPacketDesc {
    (urb as *mut u8).add(std::mem::size_of::<UsbdevfsUrb>()) as *mut UsbdevfsIsoPacketDesc
}

// ---------------------------------------------------------------------------
// Sysfs discovery
// ---------------------------------------------------------------------------

/// Metadata for a discovered Dynacord USB device (`0562:03eb`).
#[derive(Debug, Clone)]
pub struct DiscoveredDevice {
    pub sysfs_path: PathBuf,
    pub dev_node: PathBuf,
    pub bus_num: u32,
    pub dev_num: u32,
    pub speed_mbps: String,
    pub speed: BusSpeed,
    pub manufacturer: String,
    pub product: String,
    pub serial: String,
    pub bcd_device: String,
    pub current_config: Option<u8>,
    pub raw_descriptors: Vec<u8>,
}

fn read_sysfs_trimmed(dir: &Path, file: &str) -> Option<String> {
    fs::read_to_string(dir.join(file))
        .ok()
        .map(|s| s.trim().to_string())
}

/// Every USB device of the manufacturer, for people who own another model.
pub fn list_vendor_devices() -> Vec<String> {
    let Ok(dir) = fs::read_dir("/sys/bus/usb/devices") else {
        return Vec::new();
    };
    let vendor = format!("{VID_DYNACORD:04x}");
    dir.flatten()
        .map(|e| e.path())
        .filter(|p| read_sysfs_trimmed(p, "idVendor").as_deref() == Some(vendor.as_str()))
        .map(|p| {
            let get = |name| read_sysfs_trimmed(&p, name).unwrap_or_default();
            format!(
                "{vendor}:{} {} {} (version {}, {} Mbps)",
                get("idProduct"),
                get("manufacturer"),
                get("product"),
                get("bcdDevice"),
                get("speed")
            )
        })
        .collect()
}

/// Newer consoles (CMS 600-3 with HW:03) follow the USB audio standard.
fn is_class_compliant(descriptors: &[u8]) -> bool {
    const INTERFACE: u8 = 4;
    const CLASS_AUDIO: u8 = 1;
    let mut rest = descriptors;
    while rest.len() >= 2 && rest[0] >= 2 && rest.len() >= rest[0] as usize {
        let (d, next) = rest.split_at(rest[0] as usize);
        if d[1] == INTERFACE && d.len() >= 9 && d[2] == 0 {
            return d[5] == CLASS_AUDIO;
        }
        rest = next;
    }
    false
}

/// Scan `/sys/bus/usb/devices` for connected Dynacord `0562:03eb` interfaces.
pub fn find_dynacord_devices() -> io::Result<Vec<DiscoveredDevice>> {
    if let Some(console) = virtual_usb::installed() {
        return Ok(console
            .is_plugged()
            .then(|| console.discovered())
            .into_iter()
            .collect());
    }
    let mut found = Vec::new();
    let root = Path::new("/sys/bus/usb/devices");
    if !root.exists() {
        return Ok(found);
    }

    for entry in fs::read_dir(root)? {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let path = entry.path();
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            // Skip USB interface entries like "1-2:1.0"
            if name.contains(':') {
                continue;
            }
        }
        let vid_str = match read_sysfs_trimmed(&path, "idVendor") {
            Some(v) => v,
            None => continue,
        };
        let pid_str = match read_sysfs_trimmed(&path, "idProduct") {
            Some(p) => p,
            None => continue,
        };
        let vid = u16::from_str_radix(&vid_str, 16).unwrap_or(0);
        let pid = u16::from_str_radix(&pid_str, 16).unwrap_or(0);
        if vid != VID_DYNACORD || pid != PID_DYNACORD {
            continue;
        }

        let bus_num: u32 = read_sysfs_trimmed(&path, "busnum")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let dev_num: u32 = read_sysfs_trimmed(&path, "devnum")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if bus_num == 0 || dev_num == 0 {
            continue;
        }

        let speed_mbps = read_sysfs_trimmed(&path, "speed").unwrap_or_else(|| "480".to_string());
        let speed = match speed_mbps.as_str() {
            "12" | "1.5" => BusSpeed::FullSpeed,
            _ => BusSpeed::HighSpeed,
        };

        let raw_descriptors = fs::read(path.join("descriptors")).unwrap_or_default();
        let current_config =
            read_sysfs_trimmed(&path, "bConfigurationValue").and_then(|s| s.parse::<u8>().ok());

        found.push(DiscoveredDevice {
            sysfs_path: path.clone(),
            dev_node: PathBuf::from(format!("/dev/bus/usb/{bus_num:03}/{dev_num:03}")),
            bus_num,
            dev_num,
            speed_mbps,
            speed,
            manufacturer: read_sysfs_trimmed(&path, "manufacturer").unwrap_or_default(),
            product: read_sysfs_trimmed(&path, "product").unwrap_or_default(),
            serial: read_sysfs_trimmed(&path, "serial").unwrap_or_default(),
            bcd_device: read_sysfs_trimmed(&path, "bcdDevice").unwrap_or_default(),
            current_config,
            raw_descriptors,
        });
    }

    found.sort_by_key(|d| (d.bus_num, d.dev_num));
    Ok(found)
}

// ---------------------------------------------------------------------------
// Open UsbDevice handle
// ---------------------------------------------------------------------------

/// Open handle to `/dev/bus/usb/BBB/DDD` with automatic interface release on Drop.
pub struct UsbDevice {
    fd: RawFd,
    claimed_interfaces: Vec<u8>,
    pub info: DiscoveredDevice,
    pub parsed: ParsedDescriptors,
    pub endpoints: ResolvedEndpoints,
}

impl UsbDevice {
    /// Open the discovered Dynacord device, read descriptors, verify speed, and resolve endpoints.
    pub fn open(mut info: DiscoveredDevice) -> io::Result<Self> {
        if is_class_compliant(&info.raw_descriptors) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Linux supports this mixer directly. Remove dynacord-usb and connect the mixer again",
            ));
        }
        let c_path = CString::new(info.dev_node.to_string_lossy().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid USB device path"))?;

        let fd = match virtual_usb::open(&info.dev_node) {
            Some(res) => res?,
            None => unsafe { libc::open(c_path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) },
        };
        if fd < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::PermissionDenied {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "no permission to open {}. Switch the mixer off, connect USB, switch it on. If that does not help, the udev rule is missing: install the package again, or packaging/60-dynacord-usb.rules",
                        info.dev_node.display()
                    ),
                ));
            }
            return Err(err);
        }

        // Cross-check operating speed via USBDEVFS_GET_SPEED (kernel >= 4.13)
        let kspeed = unsafe { usb_ioctl(fd, USBDEVFS_GET_SPEED, ptr::null_mut::<c_void>()) };
        if kspeed == USB_SPEED_FULL {
            info.speed = BusSpeed::FullSpeed;
        } else if kspeed >= USB_SPEED_HIGH {
            info.speed = BusSpeed::HighSpeed;
        }

        // If sysfs descriptors were empty, read directly from the usbdevfs fd
        if info.raw_descriptors.is_empty() {
            let mut buf = vec![0u8; 4096];
            let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
            if n > 0 {
                buf.truncate(n as usize);
                info.raw_descriptors = buf;
            }
        }

        let parsed = ParsedDescriptors::parse_raw(&info.raw_descriptors).map_err(|e| {
            unsafe { libc::close(fd) };
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Failed to parse USB descriptors: {e:?}"),
            )
        })?;

        let endpoints = parsed.resolve(info.speed).map_err(|e| {
            unsafe { libc::close(fd) };
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Failed to resolve Dynacord endpoints at {:?}: {e:?}",
                    info.speed
                ),
            )
        })?;

        Ok(Self {
            fd,
            claimed_interfaces: Vec::new(),
            info,
            parsed,
            endpoints,
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd
    }

    /// Make sure Configuration index 0 is active, as `PGKernelDevice::selectConfiguration` does.
    ///
    /// Linux normally selected it at enumeration already. If the kernel picked another one, its
    /// drivers must be unbound first: `USBDEVFS_SETCONFIGURATION` fails with `EBUSY` while any
    /// interface is claimed, so this has to run before `disconnect_and_claim`.
    pub fn set_configuration(&mut self, config_val: u8) -> io::Result<()> {
        if self.info.current_config == Some(config_val) {
            return Ok(());
        }
        for ifno in 0..32 {
            let mut cmd = UsbdevfsIoctl {
                ifno,
                ioctl_code: USBDEVFS_DISCONNECT as c_int,
                data: ptr::null_mut(),
            };
            unsafe { usb_ioctl(self.fd, USBDEVFS_IOCTL, &mut cmd) };
        }
        let mut cfg: c_uint = config_val as c_uint;
        let rc = unsafe { usb_ioctl(self.fd, USBDEVFS_SETCONFIGURATION, &mut cfg) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        self.info.current_config = Some(config_val);
        thread::sleep(Duration::from_millis(control::DELAY_POST_SET_CONFIG_MS));
        Ok(())
    }

    /// Atomically detach any non-`usbfs` kernel driver (such as `snd-usb-audio`) and claim `ifno`.
    pub fn disconnect_and_claim(&mut self, ifno: u8) -> io::Result<()> {
        if self.claimed_interfaces.contains(&ifno) {
            return Ok(());
        }

        let mut dc = UsbdevfsDisconnectClaim {
            interface: ifno as c_uint,
            flags: USBDEVFS_DISCONNECT_CLAIM_EXCEPT_DRIVER,
            driver: [0; USBDEVFS_MAXDRIVERNAME + 1],
        };
        for (i, b) in b"usbfs".iter().enumerate() {
            dc.driver[i] = *b as c_char;
        }

        let rc = unsafe { usb_ioctl(self.fd, USBDEVFS_DISCONNECT_CLAIM, &mut dc) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            // Fallback for very old kernels without USBDEVFS_DISCONNECT_CLAIM
            if err.raw_os_error() == Some(libc::ENOTTY) {
                let mut cmd = UsbdevfsIoctl {
                    ifno: ifno as c_int,
                    ioctl_code: USBDEVFS_DISCONNECT as c_int,
                    data: ptr::null_mut(),
                };
                unsafe {
                    usb_ioctl(self.fd, USBDEVFS_IOCTL, &mut cmd);
                }
                let mut iface: c_uint = ifno as c_uint;
                let rc2 = unsafe { usb_ioctl(self.fd, USBDEVFS_CLAIMINTERFACE, &mut iface) };
                if rc2 < 0 {
                    return Err(io::Error::last_os_error());
                }
            } else {
                return Err(err);
            }
        }

        self.claimed_interfaces.push(ifno);
        Ok(())
    }

    /// Select an alternate setting on a claimed interface.
    pub fn set_interface(&self, ifno: u8, alt: u8) -> io::Result<()> {
        let mut si = UsbdevfsSetInterface {
            interface: ifno as c_uint,
            altsetting: alt as c_uint,
        };
        let rc = unsafe { usb_ioctl(self.fd, USBDEVFS_SETINTERFACE, &mut si) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Claim the audio/MIDI interfaces. Fails with `AddrInUse` if another program has them.
    pub fn claim_all(&mut self) -> io::Result<()> {
        let eps = self.endpoints;
        self.set_configuration(eps.configuration_value)?;
        for ifno in [eps.out_interface, eps.in_interface] {
            self.disconnect_and_claim(ifno).map_err(|e| {
                if e.raw_os_error() != Some(libc::EBUSY) {
                    return e;
                }
                io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "another program is using the mixer, usually the background service. \
                     Stop it first: systemctl --user stop dynacord-usb",
                )
            })?;
        }
        Ok(())
    }

    /// Claim and activate the resolved audio/MIDI interfaces & alt settings.
    pub fn configure_and_claim_all(&mut self) -> io::Result<()> {
        let eps = self.endpoints;
        self.claim_all()?;
        self.set_interface(eps.out_interface, eps.out_alt_setting)?;
        if eps.in_interface != eps.out_interface || eps.in_alt_setting != eps.out_alt_setting {
            self.set_interface(eps.in_interface, eps.in_alt_setting)?;
        }
        // The Windows driver waits 50 ms after activating the alternate settings before its first
        // vendor request (fn_800050a50).
        thread::sleep(Duration::from_millis(control::DELAY_POST_SET_CONFIG_MS));
        Ok(())
    }

    /// Bring the device from "interfaces active" to "ready for URBs", in the exact order used by
    /// the Windows driver (`fn_8000440e0`, then `fn_800039c50` / `fn_8000244d0`):
    ///
    /// 1. select the internal clock (`0x49` bit 1) and let it settle for 40 ms;
    /// 2. set the sample rate on the IN and OUT endpoints;
    /// 3. *then* arm the bulk capture engine (`0x49` bits 4 and 5), USB 2.0 only;
    /// 4. reset the bulk IN pipe.
    ///
    /// The order of 2 and 3 matters to the vendor driver, which sends every sample-rate request
    /// before arming. The in-tree Linux driver for the sibling TASCAM US-144MKII does the same.
    pub fn prepare_streaming(&self, rate: dynacord_proto::SampleRate) -> io::Result<()> {
        self.init_internal_clock()?;
        self.set_sample_rate(rate)
            .map_err(|e| match e.raw_os_error() {
                Some(libc::EPIPE) => io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("the console does not accept {} Hz", rate.as_u32()),
                ),
                _ => e,
            })?;
        let in_ep = self.endpoints.audio_in.address;
        if let Ok(hz) = self.get_endpoint_sample_rate(in_ep) {
            if hz != rate.as_u32() {
                let text = format!(
                    "the console runs at {hz} Hz instead of {} Hz",
                    rate.as_u32()
                );
                if rate != dynacord_proto::SampleRate::Hz48000 {
                    return Err(io::Error::new(io::ErrorKind::Unsupported, text));
                }
                eprintln!("[dynacord-usb] Warning: {text}");
            }
        }
        if self.endpoints.speed == BusSpeed::HighSpeed {
            self.arm_dma_audio_in(self.endpoints.speed.channels())?;
            let _ = self.clear_halt(in_ep);
        }
        Ok(())
    }

    /// Reset alt settings back to 0 (zero-bandwidth) cleanly when stopping streaming.
    pub fn set_idle_alt_settings(&self) {
        let eps = self.endpoints;
        let _ = self.set_interface(eps.out_interface, 0);
        if eps.in_interface != eps.out_interface {
            let _ = self.set_interface(eps.in_interface, 0);
        }
    }

    /// Clear endpoint halt / toggle (`USB::resetPipe` equivalent).
    pub fn clear_halt(&self, ep_addr: u8) -> io::Result<()> {
        let mut ep: c_uint = ep_addr as c_uint;
        let rc = unsafe { usb_ioctl(self.fd, USBDEVFS_CLEAR_HALT, &mut ep) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Perform a USB port reset (`fn_80005a2b0` equivalent).
    pub fn reset_device(&self) -> io::Result<()> {
        let rc = unsafe { usb_ioctl(self.fd, USBDEVFS_RESET, ptr::null_mut::<c_void>()) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Raw single-attempt EP0 control transfer.
    fn control_once(
        &self,
        setup: SetupPacket,
        data: &mut [u8],
        timeout_ms: u32,
    ) -> io::Result<usize> {
        let mut ctrl = UsbdevfsCtrlTransfer {
            b_request_type: setup.bm_request_type,
            b_request: setup.b_request,
            w_value: setup.w_value,
            w_index: setup.w_index,
            w_length: setup.w_length,
            timeout: timeout_ms,
            data: if data.is_empty() {
                ptr::null_mut()
            } else {
                data.as_mut_ptr() as *mut c_void
            },
        };
        let rc = unsafe { usb_ioctl(self.fd, USBDEVFS_CONTROL, &mut ctrl) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(rc as usize)
        }
    }

    /// Execute an EP0 control transfer with Ploytec retry & `GET_STATUS` recovery
    /// matching `PGKernelDevice::deviceRequest` (`fn_800051750`).
    ///
    /// **Caller invariant:** Because `isPloytecDevice` is true for `0562:03eb`, callers
    /// must ensure audio/MIDI streaming URBs are stopped/suspended before calling EP0
    /// (except `soft_reset`).
    pub fn control_transfer(
        &self,
        setup: SetupPacket,
        data: &mut [u8],
        timeout_ms: u32,
        max_retries: usize,
    ) -> io::Result<usize> {
        let attempts = max_retries.max(1);
        let mut last_err = None;
        for attempt in 0..attempts {
            match self.control_once(setup, data, timeout_ms) {
                Ok(n) => return Ok(n),
                Err(e) => {
                    let errno = e.raw_os_error().unwrap_or(0);
                    last_err = Some(e);
                    if errno == libc::ENODEV {
                        break;
                    }
                    if attempt + 1 < attempts {
                        // Issue standard GET_STATUS before retry (fn_800051750 STALL/CRC recovery)
                        let mut status_buf = [0u8; 2];
                        let _ =
                            self.control_once(control::get_device_status(), &mut status_buf, 250);
                        thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| io::Error::other("EP0 transfer failed")))
    }

    /// Read `PTAJRQ_INPUT_SELECT_REQ` (`0x49`).
    pub fn read_input_select(&self) -> io::Result<u8> {
        let mut buf = [0u8; 1];
        self.control_transfer(
            control::get_input_select(),
            &mut buf,
            control::DEFAULT_EP0_TIMEOUT_MS,
            control::DEFAULT_EP0_MAX_RETRIES,
        )?;
        Ok(buf[0])
    }

    /// Write `PTAJRQ_INPUT_SELECT_REQ` (`0x49`).
    pub fn write_input_select(&self, value: u8) -> io::Result<()> {
        self.control_transfer(
            control::set_input_select(value),
            &mut [],
            control::DEFAULT_EP0_TIMEOUT_MS,
            control::DEFAULT_EP0_MAX_RETRIES,
        )?;
        Ok(())
    }

    /// Set Internal Clock (Bit 1 of `0x49`) + sleep 40 ms (`updateAjInputSelector`).
    pub fn init_internal_clock(&self) -> io::Result<u8> {
        let cur = self.read_input_select()?;
        let next = control::apply_internal_clock(cur);
        self.write_input_select(next)?;
        thread::sleep(Duration::from_millis(control::DELAY_POST_INPUT_SELECT_MS));
        Ok(next)
    }

    /// Arm USB 2.0 Bulk/DMA Audio IN engine (Bits 4 & 5 of `0x49`, `fn_800022f40`).
    pub fn arm_dma_audio_in(&self, in_channels: usize) -> io::Result<u8> {
        let cur = self.read_input_select()?;
        let next = control::apply_dma_in_arm(cur, in_channels);
        self.write_input_select(next)?;
        Ok(next)
    }

    /// Set UAC1 endpoint sample rate on BOTH Audio IN and Audio OUT endpoints.
    pub fn set_sample_rate(&self, rate: dynacord_proto::SampleRate) -> io::Result<()> {
        let (setup_in, mut pay_in) =
            control::set_endpoint_sample_rate(self.endpoints.audio_in.address, rate);
        self.control_transfer(
            setup_in,
            &mut pay_in,
            control::DEFAULT_EP0_TIMEOUT_MS,
            control::DEFAULT_EP0_MAX_RETRIES,
        )?;

        let (setup_out, mut pay_out) =
            control::set_endpoint_sample_rate(self.endpoints.audio_out.address, rate);
        self.control_transfer(
            setup_out,
            &mut pay_out,
            control::DEFAULT_EP0_TIMEOUT_MS,
            control::DEFAULT_EP0_MAX_RETRIES,
        )?;
        Ok(())
    }

    /// Read UAC1 endpoint sample rate (with Ploytec 16-bit truncation quirk repair).
    pub fn get_endpoint_sample_rate(&self, ep_addr: u8) -> io::Result<u32> {
        let mut buf = [0u8; 3];
        self.control_transfer(
            control::get_endpoint_sample_rate(ep_addr),
            &mut buf,
            control::DEFAULT_EP0_TIMEOUT_MS,
            2,
        )?;
        Ok(control::decode_uac1_sample_rate(buf))
    }

    /// Query Ploytec firmware version (`bRequest = 0x56`, `CPLDynacordUSB.exe`).
    pub fn get_firmware_version(&self) -> io::Result<([u8; 8], Option<control::FirmwareVersion>)> {
        let mut buf = [0u8; 8];
        let n = self.control_transfer(
            control::get_firmware_version(),
            &mut buf,
            control::DEFAULT_EP0_TIMEOUT_MS,
            2,
        )?;
        Ok((buf, control::FirmwareVersion::parse(&buf[..n])))
    }

    /// Issue vendor software reset (`bRequest = 0x72 ('r')`).
    pub fn soft_reset(&self) -> io::Result<()> {
        self.control_once(control::soft_reset(), &mut [], 500)?;
        Ok(())
    }
}

impl Drop for UsbDevice {
    fn drop(&mut self) {
        for &ifno in &self.claimed_interfaces {
            let mut iface: c_uint = ifno as c_uint;
            unsafe {
                usb_ioctl(self.fd, USBDEVFS_RELEASEINTERFACE, &mut iface);
            }
        }
        virtual_usb::close(self.fd);
        unsafe {
            libc::close(self.fd);
        }
    }
}

// ---------------------------------------------------------------------------
// Heap-pinned asynchronous URB container
// ---------------------------------------------------------------------------

/// Tagged URB identity encoded in `usbdevfs_urb.usercontext`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrbKind {
    AudioIn = 1,
    AudioOut = 2,
    FeedbackIn = 3,
    MidiIn = 4,
    MidiOut = 5,
}

impl UrbKind {
    pub fn encode(self, index: usize) -> *mut c_void {
        (((self as usize) << 16) | (index & 0xFFFF)) as *mut c_void
    }

    pub fn decode(ctx: *mut c_void) -> Option<(Self, usize)> {
        let raw = ctx as usize;
        let idx = raw & 0xFFFF;
        let kind = match raw >> 16 {
            1 => UrbKind::AudioIn,
            2 => UrbKind::AudioOut,
            3 => UrbKind::FeedbackIn,
            4 => UrbKind::MidiIn,
            5 => UrbKind::MidiOut,
            _ => return None,
        };
        Some((kind, idx))
    }
}

/// Heap-allocated, address-stable `usbdevfs_urb` + trailing `iso_frame_desc` array + data buffer.
pub struct AsyncUrb {
    ptr: *mut UsbdevfsUrb,
    layout: Layout,
    max_iso_packets: usize,
    pub buffer: Vec<u8>,
    pub in_flight: bool,
    pub kind: UrbKind,
    #[allow(dead_code)]
    pub index: usize,
}

impl AsyncUrb {
    pub fn new(
        kind: UrbKind,
        index: usize,
        urb_type: u8,
        endpoint: u8,
        buffer_capacity: usize,
        max_iso_packets: usize,
    ) -> Self {
        let header_size = std::mem::size_of::<UsbdevfsUrb>();
        let iso_size = max_iso_packets * std::mem::size_of::<UsbdevfsIsoPacketDesc>();
        let total_size = header_size + iso_size;
        let align =
            std::mem::align_of::<UsbdevfsUrb>().max(std::mem::align_of::<UsbdevfsIsoPacketDesc>());
        let layout = Layout::from_size_align(total_size, align).expect("valid URB layout");

        let ptr = unsafe { alloc_zeroed(layout) as *mut UsbdevfsUrb };
        assert!(!ptr.is_null(), "OOM allocating usbdevfs_urb");

        let mut buffer = vec![0u8; buffer_capacity];
        unsafe {
            (*ptr).urb_type = urb_type;
            (*ptr).endpoint = endpoint;
            (*ptr).flags = if urb_type == USBDEVFS_URB_TYPE_ISO {
                USBDEVFS_URB_ISO_ASAP
            } else {
                0
            };
            (*ptr).buffer = buffer.as_mut_ptr() as *mut c_void;
            (*ptr).buffer_length = buffer_capacity as c_int;
            (*ptr).number_of_packets = max_iso_packets as c_int;
            (*ptr).usercontext = kind.encode(index);
        }

        Self {
            ptr,
            layout,
            max_iso_packets,
            buffer,
            in_flight: false,
            kind,
            index,
        }
    }

    pub fn urb_mut(&mut self) -> &mut UsbdevfsUrb {
        unsafe { &mut *self.ptr }
    }

    pub fn urb_ref(&self) -> &UsbdevfsUrb {
        unsafe { &*self.ptr }
    }

    pub fn iso_descs(&self) -> &[UsbdevfsIsoPacketDesc] {
        if self.max_iso_packets == 0 {
            return &[];
        }
        unsafe {
            let base = (self.ptr as *const u8).add(std::mem::size_of::<UsbdevfsUrb>())
                as *const UsbdevfsIsoPacketDesc;
            std::slice::from_raw_parts(base, self.max_iso_packets)
        }
    }

    pub fn iso_descs_mut(&mut self) -> &mut [UsbdevfsIsoPacketDesc] {
        if self.max_iso_packets == 0 {
            return &mut [];
        }
        unsafe {
            let base = (self.ptr as *mut u8).add(std::mem::size_of::<UsbdevfsUrb>())
                as *mut UsbdevfsIsoPacketDesc;
            std::slice::from_raw_parts_mut(base, self.max_iso_packets)
        }
    }

    /// Submit this URB to the Linux kernel via `USBDEVFS_SUBMITURB`.
    pub fn submit(
        &mut self,
        fd: RawFd,
        transfer_len: usize,
        num_iso_packets: usize,
    ) -> io::Result<()> {
        debug_assert!(!self.in_flight);
        debug_assert!(transfer_len <= self.buffer.len());
        debug_assert!(num_iso_packets <= self.max_iso_packets);

        let buf_ptr = self.buffer.as_mut_ptr() as *mut c_void;
        let u = self.urb_mut();
        u.status = 0;
        u.actual_length = 0;
        u.error_count = 0;
        u.buffer = buf_ptr;
        u.buffer_length = transfer_len as c_int;
        u.number_of_packets = num_iso_packets as c_int;

        let rc = unsafe { usb_ioctl(fd, USBDEVFS_SUBMITURB, self.ptr) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            self.in_flight = true;
            Ok(())
        }
    }

    /// Request kernel cancellation of an in-flight URB via `USBDEVFS_DISCARDURB`.
    pub fn discard(&self, fd: RawFd) {
        if self.in_flight {
            unsafe {
                usb_ioctl(fd, USBDEVFS_DISCARDURB, self.ptr);
            }
        }
    }
}

impl Drop for AsyncUrb {
    fn drop(&mut self) {
        debug_assert!(
            !self.in_flight,
            "AsyncUrb dropped while still in flight — must discard and reap first!"
        );
        unsafe {
            dealloc(self.ptr as *mut u8, self.layout);
        }
    }
}

/// Poll the usbdevfs fd for completed URBs (`POLLOUT`) or disconnect (`POLLERR`/`POLLHUP`).
pub fn poll_usb(fd: RawFd, timeout: Duration) -> io::Result<i16> {
    if let Some(console) = virtual_usb::lookup(fd) {
        return Ok(console.poll(timeout));
    }
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    let ts = libc::timespec {
        tv_sec: timeout.as_secs() as _,
        tv_nsec: timeout.subsec_nanos() as _,
    };
    let rc = unsafe { libc::ppoll(&mut pfd, 1, &ts, ptr::null()) };
    if rc < 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EINTR) {
            return Ok(0);
        }
        return Err(e);
    }
    Ok(pfd.revents)
}

/// Non-blocking reap of one completed URB via `USBDEVFS_REAPURBNDELAY`.
/// Returns `Ok(None)` on `EAGAIN` (no more completed URBs right now).
pub fn reap_urb_nonblocking(fd: RawFd) -> io::Result<Option<(UrbKind, usize)>> {
    let mut urb_ptr: *mut UsbdevfsUrb = ptr::null_mut();
    let rc = unsafe { usb_ioctl(fd, USBDEVFS_REAPURBNDELAY, &mut urb_ptr) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EAGAIN) {
            return Ok(None);
        }
        return Err(err);
    }
    if urb_ptr.is_null() {
        return Ok(None);
    }
    let ctx = unsafe { (*urb_ptr).usercontext };
    Ok(UrbKind::decode(ctx))
}

/// Discard all in-flight URBs in the provided slices and reap them until drained
/// (or until `timeout_ms` elapses on unplug).
pub fn cancel_and_drain_urblist(fd: RawFd, pools: &mut [&mut [AsyncUrb]], timeout_ms: u64) {
    for pool in pools.iter() {
        for urb in pool.iter() {
            urb.discard(fd);
        }
    }

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let mut remaining = 0usize;
        for pool in pools.iter() {
            remaining += pool.iter().filter(|u| u.in_flight).count();
        }
        if remaining == 0 {
            break;
        }
        if Instant::now() >= deadline {
            // Mark remaining false so Drop doesn't panic on abrupt unplug
            for pool in pools.iter_mut() {
                for urb in pool.iter_mut() {
                    urb.in_flight = false;
                }
            }
            break;
        }
        let _ = poll_usb(fd, Duration::from_millis(5));
        while let Ok(Some((kind, idx))) = reap_urb_nonblocking(fd) {
            for pool in pools.iter_mut() {
                if let Some(u) = pool.get_mut(idx) {
                    if u.kind == kind {
                        u.in_flight = false;
                    }
                }
            }
        }
    }
}

/// Best-effort realtime scheduling (`SCHED_FIFO`) for the USB I/O thread.
/// Silently falls back to normal priority if unprivileged (never fails!).
/// Threads that this one starts later, for example PipeWire's, begin with normal priority.
pub fn try_enable_realtime_priority(priority: i32) -> bool {
    unsafe {
        let param = libc::sched_param {
            sched_priority: priority,
        };
        let policy = libc::SCHED_FIFO | libc::SCHED_RESET_ON_FORK;
        libc::pthread_setschedparam(libc::pthread_self(), policy, &param) == 0
    }
}

/// Blocking reap helper (unused in main poll loop, kept for completeness).
#[allow(dead_code)]
pub fn reap_urb_blocking(fd: RawFd) -> io::Result<Option<(UrbKind, usize)>> {
    let mut urb_ptr: *mut UsbdevfsUrb = ptr::null_mut();
    let rc = unsafe { usb_ioctl(fd, USBDEVFS_REAPURB, &mut urb_ptr) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    if urb_ptr.is_null() {
        return Ok(None);
    }
    let ctx = unsafe { (*urb_ptr).usercontext };
    Ok(UrbKind::decode(ctx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_class_compliant_console_is_left_to_linux() {
        let mut d = virtual_usb::REAL_DESCRIPTORS.to_vec();
        assert!(!is_class_compliant(&d));
        let i = d.windows(3).position(|w| w == [9, 4, 0]).unwrap();
        d[i + 5] = 1;
        assert!(is_class_compliant(&d));
        assert!(!is_class_compliant(&d[..i + 3]), "cut off");
    }

    #[test]
    #[cfg(target_arch = "x86_64")]
    fn test_usbdevfs_ioctl_numbers_match_linux_headers() {
        assert_eq!(std::mem::size_of::<UsbdevfsCtrlTransfer>(), 24);
        assert_eq!(std::mem::size_of::<UsbdevfsUrb>(), 56);
        assert_eq!(std::mem::size_of::<UsbdevfsIsoPacketDesc>(), 12);
        assert_eq!(USBDEVFS_CONTROL, 0xc0185500);
        assert_eq!(USBDEVFS_SETINTERFACE, 0x80085504);
        assert_eq!(USBDEVFS_SETCONFIGURATION, 0x80045505);
        assert_eq!(USBDEVFS_SUBMITURB, 0x8038550a);
        assert_eq!(USBDEVFS_DISCARDURB, 0x550b);
        assert_eq!(USBDEVFS_REAPURB, 0x4008550c);
        assert_eq!(USBDEVFS_REAPURBNDELAY, 0x4008550d);
        assert_eq!(USBDEVFS_CLAIMINTERFACE, 0x8004550f);
        assert_eq!(USBDEVFS_RELEASEINTERFACE, 0x80045510);
        assert_eq!(USBDEVFS_IOCTL, 0xc0105512);
        assert_eq!(USBDEVFS_RESET, 0x5514);
        assert_eq!(USBDEVFS_CLEAR_HALT, 0x80045515);
        assert_eq!(USBDEVFS_DISCONNECT, 0x5516);
        assert_eq!(USBDEVFS_GET_SPEED, 0x551f);
    }

    #[test]
    fn test_urb_tag_roundtrip() {
        for (kind, idx) in [
            (UrbKind::AudioIn, 0),
            (UrbKind::AudioOut, 3),
            (UrbKind::FeedbackIn, 8),
            (UrbKind::MidiIn, 4),
            (UrbKind::MidiOut, 0),
        ] {
            let ctx = kind.encode(idx);
            assert_eq!(UrbKind::decode(ctx), Some((kind, idx)));
        }
    }

    #[test]
    fn test_async_urb_alloc_and_iso_descs() {
        let mut urb = AsyncUrb::new(UrbKind::AudioOut, 2, USBDEVFS_URB_TYPE_ISO, 0x05, 4096, 40);
        assert_eq!(urb.iso_descs().len(), 40);
        urb.iso_descs_mut()[39].length = 72;
        assert_eq!(urb.iso_descs()[39].length, 72);
        assert_eq!(urb.urb_ref().endpoint, 0x05);
        assert_eq!(urb.urb_ref().flags, USBDEVFS_URB_ISO_ASAP);
    }
}
