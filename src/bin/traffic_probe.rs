//! Diagnostic probe: compares the bytes an adapter receives with the bytes
//! WinDivert's network layer sees, per owning process, so a gap between Task
//! Manager and NetLadder can be traced to its layer. Run as administrator:
//! `traffic_probe [seconds] [report path] [process name]`.

#[cfg(not(windows))]
fn main() {
    eprintln!("traffic_probe runs on Windows only");
}

#[cfg(windows)]
fn main() {
    probe::main();
}

#[cfg(windows)]
mod probe {
    use std::collections::{HashMap, HashSet};
    use std::fmt::Write as _;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};
    use windivert::prelude::*;
    use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetExtendedTcpTable, GetExtendedUdpTable, GetIfTable2,
        GetPerTcpConnectionEStats, MIB_IF_TABLE2, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_LH,
        MIB_TCPROW_LH_0, MIB_TCPROW_OWNER_PID, MIB_UDP6ROW_OWNER_PID, MIB_UDPROW_OWNER_PID,
        SetPerTcpConnectionEStats, TCP_ESTATS_DATA_ROD_v0, TCP_ESTATS_DATA_RW_v0,
        TCP_TABLE_OWNER_PID_ALL, TcpConnectionEstatsData, UDP_TABLE_OWNER_PID,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};

    const TCP: u8 = 6;
    const UDP: u8 = 17;
    const TICK: Duration = Duration::from_millis(250);
    const LIST_LIMIT: usize = 60;

    type Owners = Arc<Mutex<HashMap<(u8, u16), u32>>>;
    type Watched = Arc<Mutex<HashSet<u32>>>;

    #[derive(Default, Clone, Copy)]
    struct Count {
        bytes: u64,
        packets: u64,
    }

    impl Count {
        fn add(&mut self, bytes: usize) {
            self.bytes += bytes as u64;
            self.packets += 1;
        }
    }

    #[derive(Hash, PartialEq, Eq, Clone, Copy, PartialOrd, Ord)]
    struct Class {
        outbound: bool,
        ipv6: bool,
        protocol: u8,
        fragment: bool,
        loopback: bool,
    }

    #[derive(Default, Clone, Copy)]
    struct ProcessBytes {
        inbound: u64,
        outbound: u64,
        inbound_loopback: u64,
        /// Inbound bytes NetLadder's own filter would divert:
        /// `inbound and !loopback and (tcp or udp)`.
        inbound_engine_filter: u64,
    }

    #[derive(Hash, PartialEq, Eq, Clone, Copy, PartialOrd, Ord)]
    struct Connection {
        protocol: u8,
        local_port: u16,
        remote: IpAddr,
        remote_port: u16,
        loopback: bool,
    }

    #[derive(Default)]
    struct NetworkTally {
        classes: HashMap<Class, Count>,
        interfaces: HashMap<u32, Count>,
        processes: HashMap<u32, ProcessBytes>,
        watched_connections: HashMap<Connection, (u64, u64)>,
        error: Option<String>,
    }

    struct FlowEvent {
        established: bool,
        pid: u32,
        protocol: u8,
        local: String,
        remote: String,
    }

    #[derive(Default)]
    struct FlowTally {
        events: Vec<FlowEvent>,
        established_by_pid: HashMap<u32, u64>,
        error: Option<String>,
    }

    struct Parsed {
        ipv6: bool,
        protocol: u8,
        fragment: bool,
        source: IpAddr,
        destination: IpAddr,
        ports: Option<(u16, u16)>,
    }

    fn parse(packet: &[u8]) -> Option<Parsed> {
        let version = packet.first()? >> 4;
        if version == 4 {
            if packet.len() < 20 {
                return None;
            }
            let header = usize::from(packet[0] & 0x0f) * 4;
            let flags = u16::from_be_bytes([packet[6], packet[7]]);
            let more_fragments = flags & 0x2000 != 0;
            let offset = flags & 0x1fff;
            let protocol = packet[9];
            let source = IpAddr::V4(Ipv4Addr::new(
                packet[12], packet[13], packet[14], packet[15],
            ));
            let destination = IpAddr::V4(Ipv4Addr::new(
                packet[16], packet[17], packet[18], packet[19],
            ));
            let ports = if offset == 0 {
                ports_at(packet, header)
            } else {
                None
            };
            Some(Parsed {
                ipv6: false,
                protocol,
                fragment: more_fragments || offset != 0,
                source,
                destination,
                ports: if protocol == TCP || protocol == UDP {
                    ports
                } else {
                    None
                },
            })
        } else if version == 6 {
            if packet.len() < 40 {
                return None;
            }
            let source = IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(&packet[8..24]).ok()?));
            let destination =
                IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(&packet[24..40]).ok()?));
            let mut next = packet[6];
            let mut at = 40usize;
            let mut fragment = false;
            let mut first_fragment = true;
            loop {
                match next {
                    0 | 43 | 60 => {
                        let length = usize::from(*packet.get(at + 1)?) * 8 + 8;
                        next = *packet.get(at)?;
                        at += length;
                    }
                    44 => {
                        fragment = true;
                        let offset =
                            u16::from_be_bytes([*packet.get(at + 2)?, *packet.get(at + 3)?]) >> 3;
                        first_fragment = offset == 0;
                        next = *packet.get(at)?;
                        at += 8;
                    }
                    51 => {
                        let length = (usize::from(*packet.get(at + 1)?) + 2) * 4;
                        next = *packet.get(at)?;
                        at += length;
                    }
                    _ => break,
                }
            }
            let ports = if first_fragment && (next == TCP || next == UDP) {
                ports_at(packet, at)
            } else {
                None
            };
            Some(Parsed {
                ipv6: true,
                protocol: next,
                fragment,
                source,
                destination,
                ports,
            })
        } else {
            None
        }
    }

    fn ports_at(packet: &[u8], at: usize) -> Option<(u16, u16)> {
        let bytes = packet.get(at..at + 4)?;
        Some((
            u16::from_be_bytes([bytes[0], bytes[1]]),
            u16::from_be_bytes([bytes[2], bytes[3]]),
        ))
    }

    fn sniff_network(
        stop: Arc<AtomicBool>,
        ready: Arc<AtomicBool>,
        owners: Owners,
        watched: Watched,
    ) -> NetworkTally {
        let mut tally = NetworkTally::default();
        let flags = WinDivertFlags::new().set_sniff().set_recv_only();
        let divert = match WinDivert::network("true", 30_000, flags) {
            Ok(divert) => divert,
            Err(error) => {
                tally.error = Some(format!("network-layer handle failed to open: {error}"));
                ready.store(true, Ordering::Release);
                return tally;
            }
        };
        let _ = divert.set_param(WinDivertParam::QueueLength, 16_384);
        let _ = divert.set_param(WinDivertParam::QueueSize, 33_554_432);
        let _ = divert.set_param(WinDivertParam::QueueTime, 16_000);
        ready.store(true, Ordering::Release);
        let mut buffer = vec![0u8; 65_535];
        while !stop.load(Ordering::Acquire) {
            let packet = match divert.recv_wait(&mut buffer, 200) {
                Ok(Some(packet)) => packet,
                Ok(None) => continue,
                Err(error) => {
                    tally.error = Some(format!("network-layer receive failed: {error}"));
                    break;
                }
            };
            let outbound = packet.address.outbound();
            let loopback = packet.address.loopback();
            let length = packet.data.len();
            let Some(parsed) = parse(&packet.data) else {
                tally
                    .classes
                    .entry(Class {
                        outbound,
                        ipv6: false,
                        protocol: 255,
                        fragment: false,
                        loopback,
                    })
                    .or_default()
                    .add(length);
                continue;
            };
            tally
                .classes
                .entry(Class {
                    outbound,
                    ipv6: parsed.ipv6,
                    protocol: parsed.protocol,
                    fragment: parsed.fragment,
                    loopback,
                })
                .or_default()
                .add(length);
            if !outbound {
                tally
                    .interfaces
                    .entry(packet.address.interface_index())
                    .or_default()
                    .add(length);
            }

            let Some((source_port, destination_port)) = parsed.ports else {
                continue;
            };
            let (local_port, remote, remote_port) = if outbound {
                (source_port, parsed.destination, destination_port)
            } else {
                (destination_port, parsed.source, source_port)
            };
            let pid = owners
                .lock()
                .unwrap()
                .get(&(parsed.protocol, local_port))
                .copied()
                .unwrap_or(0);
            let entry = tally.processes.entry(pid).or_default();
            if outbound {
                entry.outbound += length as u64;
            } else {
                entry.inbound += length as u64;
                if loopback {
                    entry.inbound_loopback += length as u64;
                } else {
                    entry.inbound_engine_filter += length as u64;
                }
            }
            if watched.lock().unwrap().contains(&pid) {
                let connection = tally
                    .watched_connections
                    .entry(Connection {
                        protocol: parsed.protocol,
                        local_port,
                        remote,
                        remote_port,
                        loopback,
                    })
                    .or_default();
                if outbound {
                    connection.1 += length as u64;
                } else {
                    connection.0 += length as u64;
                }
            }
        }
        tally
    }

    fn sniff_flows(stop: Arc<AtomicBool>, ready: Arc<AtomicBool>, watched: Watched) -> FlowTally {
        let mut tally = FlowTally::default();
        let divert = match WinDivert::flow("true", 30_000, WinDivertFlags::new()) {
            Ok(divert) => divert,
            Err(error) => {
                tally.error = Some(format!("flow-layer handle failed to open: {error}"));
                ready.store(true, Ordering::Release);
                return tally;
            }
        };
        ready.store(true, Ordering::Release);
        while !stop.load(Ordering::Acquire) {
            let packet = match divert.recv_wait(200) {
                Ok(Some(packet)) => packet,
                Ok(None) => continue,
                Err(error) => {
                    tally.error = Some(format!("flow-layer receive failed: {error}"));
                    break;
                }
            };
            let address = &packet.address;
            let established = matches!(address.event(), WinDivertEvent::FlowEstablished);
            let pid = address.process_id();
            if established {
                *tally.established_by_pid.entry(pid).or_default() += 1;
            }
            if watched.lock().unwrap().contains(&pid) {
                tally.events.push(FlowEvent {
                    established,
                    pid,
                    protocol: address.protocol(),
                    local: format!("{}:{}", address.local_address(), address.local_port()),
                    remote: format!("{}:{}", address.remote_address(), address.remote_port()),
                });
            }
        }
        tally
    }

    /// Reads an iphlpapi owner table (a row count followed by rows).
    fn read_table<T: Copy>(query: impl Fn(*mut core::ffi::c_void, *mut u32) -> u32) -> Vec<T> {
        let mut required = 0u32;
        if query(std::ptr::null_mut(), &mut required) != ERROR_INSUFFICIENT_BUFFER {
            return Vec::new();
        }
        for _ in 0..4 {
            let capacity = required as usize + required as usize / 4 + 4096;
            let mut storage = vec![0u64; capacity.div_ceil(8)];
            let mut size = capacity as u32;
            let status = query(storage.as_mut_ptr().cast(), &mut size);
            if status == ERROR_INSUFFICIENT_BUFFER {
                required = size;
                continue;
            }
            if status != 0 {
                return Vec::new();
            }
            let base = storage.as_ptr().cast::<u8>();
            // SAFETY: the API wrote a u32 count followed by that many rows of
            // type T into `storage`; the count is clamped to the buffer.
            unsafe {
                let count = (*base.cast::<u32>() as usize).min((capacity - 4) / size_of::<T>());
                let rows = base.add(4).cast::<T>();
                return (0..count)
                    .map(|index| rows.add(index).read_unaligned())
                    .collect();
            }
        }
        Vec::new()
    }

    fn tcp4_rows() -> Vec<MIB_TCPROW_OWNER_PID> {
        read_table(|buffer, size| unsafe {
            GetExtendedTcpTable(buffer, size, 0, AF_INET as u32, TCP_TABLE_OWNER_PID_ALL, 0)
        })
    }

    fn port(raw: u32) -> u16 {
        u16::from_be(raw as u16)
    }

    fn refresh_owners(owners: &Owners, tcp4: &[MIB_TCPROW_OWNER_PID]) {
        let mut map = HashMap::new();
        for row in tcp4 {
            if row.dwOwningPid != 0 {
                map.insert((TCP, port(row.dwLocalPort)), row.dwOwningPid);
            }
        }
        let tcp6: Vec<MIB_TCP6ROW_OWNER_PID> = read_table(|buffer, size| unsafe {
            GetExtendedTcpTable(buffer, size, 0, AF_INET6 as u32, TCP_TABLE_OWNER_PID_ALL, 0)
        });
        for row in tcp6 {
            if row.dwOwningPid != 0 {
                map.insert((TCP, port(row.dwLocalPort)), row.dwOwningPid);
            }
        }
        let udp4: Vec<MIB_UDPROW_OWNER_PID> = read_table(|buffer, size| unsafe {
            GetExtendedUdpTable(buffer, size, 0, AF_INET as u32, UDP_TABLE_OWNER_PID, 0)
        });
        for row in udp4 {
            map.insert((UDP, port(row.dwLocalPort)), row.dwOwningPid);
        }
        let udp6: Vec<MIB_UDP6ROW_OWNER_PID> = read_table(|buffer, size| unsafe {
            GetExtendedUdpTable(buffer, size, 0, AF_INET6 as u32, UDP_TABLE_OWNER_PID, 0)
        });
        for row in udp6 {
            map.insert((UDP, port(row.dwLocalPort)), row.dwOwningPid);
        }
        *owners.lock().unwrap() = map;
    }

    struct InterfaceSample {
        name: String,
        loopback: bool,
        inbound: u64,
        outbound: u64,
    }

    fn interfaces() -> HashMap<u32, InterfaceSample> {
        let mut result = HashMap::new();
        let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
        // SAFETY: GetIfTable2 allocates the table, freed by FreeMibTable.
        unsafe {
            if GetIfTable2(&mut table) != 0 || table.is_null() {
                return result;
            }
            let count = (*table).NumEntries as usize;
            let rows = std::ptr::addr_of!((*table).Table)
                .cast::<windows_sys::Win32::NetworkManagement::IpHelper::MIB_IF_ROW2>();
            for index in 0..count {
                let row = &*rows.add(index);
                let text = |wide: &[u16]| {
                    let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
                    String::from_utf16_lossy(&wide[..end])
                };
                result.insert(
                    row.InterfaceIndex,
                    InterfaceSample {
                        name: format!("{} ({})", text(&row.Alias), text(&row.Description)),
                        loopback: row.Type == 24,
                        inbound: row.InOctets,
                        outbound: row.OutOctets,
                    },
                );
            }
            FreeMibTable(table.cast());
        }
        result
    }

    #[derive(Default, Clone, Copy)]
    struct EStatsConnection {
        pid: u32,
        first_in: u64,
        first_out: u64,
        last_in: u64,
        last_out: u64,
    }

    type ConnectionKey = (u32, u32, u32, u32);

    fn estats_row(row: &MIB_TCPROW_OWNER_PID) -> MIB_TCPROW_LH {
        MIB_TCPROW_LH {
            Anonymous: MIB_TCPROW_LH_0 {
                dwState: row.dwState,
            },
            dwLocalAddr: row.dwLocalAddr,
            dwLocalPort: row.dwLocalPort,
            dwRemoteAddr: row.dwRemoteAddr,
            dwRemotePort: row.dwRemotePort,
        }
    }

    /// Enables extended data statistics on a connection; needs administrator.
    fn enable_estats(row: &MIB_TCPROW_LH) -> u32 {
        let rw = TCP_ESTATS_DATA_RW_v0 {
            EnableCollection: true,
        };
        // SAFETY: the pointers name live locals of the declared sizes.
        unsafe {
            SetPerTcpConnectionEStats(
                row,
                TcpConnectionEstatsData,
                std::ptr::addr_of!(rw).cast(),
                0,
                size_of::<TCP_ESTATS_DATA_RW_v0>() as u32,
                0,
            )
        }
    }

    fn read_estats(row: &MIB_TCPROW_LH) -> Option<TCP_ESTATS_DATA_ROD_v0> {
        let mut rod = TCP_ESTATS_DATA_ROD_v0::default();
        // SAFETY: the pointers name live locals of the declared sizes.
        let status = unsafe {
            GetPerTcpConnectionEStats(
                row,
                TcpConnectionEstatsData,
                std::ptr::null_mut(),
                0,
                0,
                std::ptr::null_mut(),
                0,
                0,
                std::ptr::addr_of_mut!(rod).cast(),
                0,
                size_of::<TCP_ESTATS_DATA_ROD_v0>() as u32,
            )
        };
        (status == 0).then_some(rod)
    }

    fn mbps(bytes: u64, seconds: f64) -> f64 {
        bytes as f64 * 8.0 / seconds / 1e6
    }

    fn protocol_name(protocol: u8) -> String {
        match protocol {
            TCP => "TCP".to_owned(),
            UDP => "UDP".to_owned(),
            1 => "ICMP".to_owned(),
            58 => "ICMPv6".to_owned(),
            255 => "unparsed".to_owned(),
            other => format!("proto{other}"),
        }
    }

    pub fn main() {
        let args: Vec<String> = std::env::args().collect();
        let seconds: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(20);
        let report_path = args
            .get(2)
            .cloned()
            .unwrap_or_else(|| "traffic_probe_report.txt".to_owned());
        let target = args
            .get(3)
            .cloned()
            .unwrap_or_else(|| "nxDownload.exe".to_owned())
            .to_lowercase();

        let mut system = System::new().expect("process list unavailable");
        let refresh_processes = |system: &mut System| {
            system.refresh_processes_specifics(
                ProcessesToUpdate::All,
                true,
                ProcessRefreshKind::nothing(),
            );
        };
        let target_pids = |system: &System| -> HashSet<u32> {
            system
                .processes()
                .iter()
                .filter(|(_, process)| process.name().to_string_lossy().to_lowercase() == target)
                .map(|(pid, _)| pid.as_u32())
                .collect()
        };
        refresh_processes(&mut system);

        let stop = Arc::new(AtomicBool::new(false));
        let owners: Owners = Arc::default();
        let watched: Watched = Arc::new(Mutex::new(target_pids(&system)));
        refresh_owners(&owners, &tcp4_rows());

        let network_ready = Arc::new(AtomicBool::new(false));
        let flow_ready = Arc::new(AtomicBool::new(false));
        let network = {
            let (stop, ready, owners, watched) = (
                stop.clone(),
                network_ready.clone(),
                owners.clone(),
                watched.clone(),
            );
            thread::spawn(move || sniff_network(stop, ready, owners, watched))
        };
        let flows = {
            let (stop, ready, watched) = (stop.clone(), flow_ready.clone(), watched.clone());
            thread::spawn(move || sniff_flows(stop, ready, watched))
        };
        while !network_ready.load(Ordering::Acquire) || !flow_ready.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(10));
        }

        println!("traffic_probe: measuring {seconds} s for {target} ...");
        let interfaces_before = interfaces();
        let started = Instant::now();
        let mut estats: HashMap<ConnectionKey, EStatsConnection> = HashMap::new();
        let mut estats_failure: Option<u32> = None;
        let mut last_process_refresh = Instant::now();
        while started.elapsed() < Duration::from_secs(seconds) {
            let tcp4 = tcp4_rows();
            refresh_owners(&owners, &tcp4);
            if last_process_refresh.elapsed() >= Duration::from_secs(1) {
                refresh_processes(&mut system);
                watched.lock().unwrap().extend(target_pids(&system));
                last_process_refresh = Instant::now();
            }
            let pids = watched.lock().unwrap().clone();
            for row in tcp4.iter().filter(|row| pids.contains(&row.dwOwningPid)) {
                // MIB_TCP_STATE_ESTAB
                if row.dwState != 5 {
                    continue;
                }
                let key = (
                    row.dwLocalAddr,
                    row.dwLocalPort,
                    row.dwRemoteAddr,
                    row.dwRemotePort,
                );
                let lh = estats_row(row);
                if let Some(entry) = estats.get_mut(&key) {
                    if let Some(rod) = read_estats(&lh) {
                        entry.last_in = rod.DataBytesIn;
                        entry.last_out = rod.DataBytesOut;
                    }
                    continue;
                }
                let status = enable_estats(&lh);
                if status != 0 {
                    estats_failure.get_or_insert(status);
                    continue;
                }
                let rod = read_estats(&lh).unwrap_or_default();
                estats.insert(
                    key,
                    EStatsConnection {
                        pid: row.dwOwningPid,
                        first_in: rod.DataBytesIn,
                        first_out: rod.DataBytesOut,
                        last_in: rod.DataBytesIn,
                        last_out: rod.DataBytesOut,
                    },
                );
            }
            thread::sleep(TICK);
        }
        let elapsed = started.elapsed().as_secs_f64();
        let interfaces_after = interfaces();
        stop.store(true, Ordering::Release);
        let network = network.join().unwrap_or_default();
        let flows = flows.join().unwrap_or_default();
        refresh_processes(&mut system);

        let report = write_report(Report {
            seconds: elapsed,
            target: &target,
            system: &system,
            watched: &watched.lock().unwrap(),
            interfaces_before: &interfaces_before,
            interfaces_after: &interfaces_after,
            network: &network,
            flows: &flows,
            estats: &estats,
            estats_failure,
        });
        match std::fs::write(&report_path, &report) {
            Ok(()) => println!("traffic_probe: report written to {report_path}"),
            Err(error) => {
                eprintln!("traffic_probe: cannot write {report_path}: {error}");
                print!("{report}");
            }
        }
    }

    struct Report<'a> {
        seconds: f64,
        target: &'a str,
        system: &'a System,
        watched: &'a HashSet<u32>,
        interfaces_before: &'a HashMap<u32, InterfaceSample>,
        interfaces_after: &'a HashMap<u32, InterfaceSample>,
        network: &'a NetworkTally,
        flows: &'a FlowTally,
        estats: &'a HashMap<ConnectionKey, EStatsConnection>,
        estats_failure: Option<u32>,
    }

    fn write_report(r: Report) -> String {
        let s = r.seconds;
        let mut out = String::new();
        let name = |pid: u32| -> String {
            r.system
                .process(sysinfo::Pid::from_u32(pid))
                .map(|p| p.name().to_string_lossy().into_owned())
                .unwrap_or_else(|| {
                    if pid == 0 {
                        "(no owner)".into()
                    } else {
                        "?".into()
                    }
                })
        };
        let _ = writeln!(out, "traffic_probe report: {s:.1} s, target {}", r.target);
        let mut watched: Vec<u32> = r.watched.iter().copied().collect();
        watched.sort_unstable();
        let _ = writeln!(out, "target PIDs: {watched:?}");
        for error in [&r.network.error, &r.flows.error].into_iter().flatten() {
            let _ = writeln!(out, "ERROR: {error}");
        }

        // Interfaces.
        let _ = writeln!(
            out,
            "\n[1] Interface octets (GetIfTable2), changed rows only"
        );
        let mut iface_in = 0u64;
        let mut iface_out = 0u64;
        let mut indices: Vec<&u32> = r.interfaces_after.keys().collect();
        indices.sort_unstable();
        for index in indices {
            let after = &r.interfaces_after[index];
            let Some(before) = r.interfaces_before.get(index) else {
                continue;
            };
            let inbound = after.inbound.wrapping_sub(before.inbound);
            let outbound = after.outbound.wrapping_sub(before.outbound);
            if inbound == 0 && outbound == 0 {
                continue;
            }
            if !after.loopback {
                iface_in += inbound;
                iface_out += outbound;
            }
            let _ = writeln!(
                out,
                "  if {index} {}: in {:.1} Mbps, out {:.1} Mbps{}",
                after.name,
                mbps(inbound, s),
                mbps(outbound, s),
                if after.loopback { " (loopback)" } else { "" }
            );
        }
        let _ = writeln!(
            out,
            "  non-loopback total: in {:.1} Mbps, out {:.1} Mbps",
            mbps(iface_in, s),
            mbps(iface_out, s)
        );

        // Network layer.
        let _ = writeln!(out, "\n[2] WinDivert network layer, sniff of all packets");
        let mut classes: Vec<(&Class, &Count)> = r.network.classes.iter().collect();
        classes.sort_by_key(|(class, _)| **class);
        let mut net_in = 0u64;
        let mut net_out = 0u64;
        let mut net_in_engine = 0u64;
        for (class, count) in &classes {
            if !class.loopback {
                if class.outbound {
                    net_out += count.bytes;
                } else {
                    net_in += count.bytes;
                    if class.protocol == TCP || class.protocol == UDP {
                        net_in_engine += count.bytes;
                    }
                }
            }
            let _ = writeln!(
                out,
                "  {} {} {}{}{}: {:.2} Mbps, {} packets",
                if class.outbound { "out" } else { "in " },
                if class.ipv6 { "IPv6" } else { "IPv4" },
                protocol_name(class.protocol),
                if class.fragment { " fragment" } else { "" },
                if class.loopback { " loopback" } else { "" },
                mbps(count.bytes, s),
                count.packets
            );
        }
        let _ = writeln!(
            out,
            "  non-loopback total: in {:.1} Mbps, out {:.1} Mbps; in matching NetLadder's filter {:.1} Mbps",
            mbps(net_in, s),
            mbps(net_out, s),
            mbps(net_in_engine, s)
        );
        let mut by_interface: Vec<(&u32, &Count)> = r.network.interfaces.iter().collect();
        by_interface.sort_unstable_by_key(|(index, _)| **index);
        for (index, count) in by_interface {
            let _ = writeln!(
                out,
                "  inbound on if {index}: {:.1} Mbps",
                mbps(count.bytes, s)
            );
        }

        // Processes.
        let _ = writeln!(
            out,
            "\n[3] Network-layer bytes by owning PID (local port owner)"
        );
        let mut processes: Vec<(&u32, &ProcessBytes)> = r.network.processes.iter().collect();
        processes.sort_by_key(|(_, bytes)| std::cmp::Reverse(bytes.inbound + bytes.outbound));
        for (pid, bytes) in processes.iter().take(12) {
            let _ = writeln!(
                out,
                "  {pid} {}: in {:.2} Mbps (loopback {:.2}, NetLadder filter {:.2}), out {:.2} Mbps{}",
                name(**pid),
                mbps(bytes.inbound, s),
                mbps(bytes.inbound_loopback, s),
                mbps(bytes.inbound_engine_filter, s),
                mbps(bytes.outbound, s),
                if r.watched.contains(pid) {
                    "  <== target"
                } else {
                    ""
                }
            );
        }
        let mut target = ProcessBytes::default();
        for (pid, bytes) in &r.network.processes {
            if r.watched.contains(pid) {
                target.inbound += bytes.inbound;
                target.outbound += bytes.outbound;
                target.inbound_loopback += bytes.inbound_loopback;
                target.inbound_engine_filter += bytes.inbound_engine_filter;
            }
        }
        let _ = writeln!(
            out,
            "  target total: in {:.2} Mbps (loopback {:.2}, NetLadder filter {:.2}), out {:.2} Mbps",
            mbps(target.inbound, s),
            mbps(target.inbound_loopback, s),
            mbps(target.inbound_engine_filter, s),
            mbps(target.outbound, s)
        );
        let mut connections: Vec<(&Connection, &(u64, u64))> =
            r.network.watched_connections.iter().collect();
        connections.sort_by_key(|(_, (i, o))| std::cmp::Reverse(i + o));
        let _ = writeln!(
            out,
            "  target connections ({}), busiest first:",
            connections.len()
        );
        for (c, (i, o)) in connections.iter().take(LIST_LIMIT) {
            let _ = writeln!(
                out,
                "    {} local :{} <-> {}:{}{}: in {:.2} Mbps, out {:.2} Mbps",
                protocol_name(c.protocol),
                c.local_port,
                c.remote,
                c.remote_port,
                if c.loopback { " loopback" } else { "" },
                mbps(*i, s),
                mbps(*o, s)
            );
        }

        // Flows.
        let _ = writeln!(out, "\n[4] WinDivert flow layer events of target PIDs");
        let opened: u64 = r
            .watched
            .iter()
            .filter_map(|pid| r.flows.established_by_pid.get(pid))
            .sum();
        let all: u64 = r.flows.established_by_pid.values().sum();
        let _ = writeln!(
            out,
            "  flows established: target {opened}, all processes {all}"
        );
        for event in r.flows.events.iter().take(LIST_LIMIT) {
            let _ = writeln!(
                out,
                "  {} pid {} {} {} -> {}",
                if event.established { "open " } else { "close" },
                event.pid,
                protocol_name(event.protocol),
                event.local,
                event.remote
            );
        }

        // EStats.
        let _ = writeln!(
            out,
            "\n[5] TCP EStats data bytes of target IPv4 connections"
        );
        if let Some(status) = r.estats_failure {
            let _ = writeln!(
                out,
                "  enabling collection failed on some rows (code {status})"
            );
        }
        let mut estats_in = 0u64;
        let mut estats_out = 0u64;
        let mut rows: Vec<(&ConnectionKey, &EStatsConnection)> = r.estats.iter().collect();
        rows.sort_by_key(|(_, c)| {
            std::cmp::Reverse(
                c.last_in.saturating_sub(c.first_in) + c.last_out.saturating_sub(c.first_out),
            )
        });
        for (key, c) in &rows {
            let inbound = c.last_in.saturating_sub(c.first_in);
            let outbound = c.last_out.saturating_sub(c.first_out);
            estats_in += inbound;
            estats_out += outbound;
            let _ = writeln!(
                out,
                "  pid {} :{} <-> {}:{}: data in {:.2} Mbps, out {:.2} Mbps",
                c.pid,
                port(key.1),
                Ipv4Addr::from(u32::from_be(key.2)),
                port(key.3),
                mbps(inbound, s),
                mbps(outbound, s)
            );
        }
        let _ = writeln!(
            out,
            "  target total ({} connections): data in {:.2} Mbps, out {:.2} Mbps",
            rows.len(),
            mbps(estats_in, s),
            mbps(estats_out, s)
        );

        // Verdicts.
        let _ = writeln!(out, "\n[6] Verdict");
        let share = |part: u64, whole: u64| {
            if whole == 0 {
                0.0
            } else {
                part as f64 * 100.0 / whole as f64
            }
        };
        let _ = writeln!(
            out,
            "  V1 interface in {:.1} Mbps vs network-layer in {:.1} Mbps ({:.0}%): {}",
            mbps(iface_in, s),
            mbps(net_in, s),
            share(net_in, iface_in),
            if share(net_in, iface_in) >= 85.0 {
                "inbound bytes reach the network layer (no machine-wide bypass)"
            } else {
                "inbound bytes are missing at the network layer (another driver or filter path)"
            }
        );
        let _ = writeln!(
            out,
            "  V2 target TCP data in by EStats {:.2} Mbps vs network-layer in on its ports {:.2} Mbps: {}",
            mbps(estats_in, s),
            mbps(target.inbound, s),
            if estats_in as f64 > target.inbound as f64 * 1.2 + 125_000.0 * s {
                "its data arrives without passing the network layer, or under another owner"
            } else {
                "the network layer sees the target's received data"
            }
        );
        let _ = writeln!(
            out,
            "  V3 target inbound on loopback: {:.0}% of its network-layer inbound",
            share(target.inbound_loopback, target.inbound)
        );
        let _ = writeln!(
            out,
            "  V4 target direction: in {:.2} Mbps, out {:.2} Mbps (Task Manager's process column sums both){}",
            mbps(target.inbound, s),
            mbps(target.outbound, s),
            if target.outbound > target.inbound {
                "; most of its traffic is upload, which NetLadder does not count"
            } else {
                ""
            }
        );
        let _ = writeln!(
            out,
            "  V5 NetLadder's row should read about {:.2} Mbps (inbound, non-loopback TCP/UDP owned by the target)",
            mbps(target.inbound_engine_filter, s)
        );
        out
    }
}
