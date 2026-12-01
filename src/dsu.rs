// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A DSU client: the motion of a controller from a server of the cemuhook
//! protocol (DSU, "DualShock UDP"), for example a phone app or a driver
//! of a controller that SDL cannot read. The layouts are those of yuzu
//! (input_common/helpers/udp_protocol.h), which Cemu and Ryujinx also use.
//!
//! Each packet starts with a header: the magic "DSUC" from a client or
//! "DSUS" from a server, the protocol version 1001, the length of the rest
//! of the packet, its CRC-32 (computed with the CRC field set to 0), an ID
//! of the sender, and the type of the message. A server sends pad data
//! for a slot for about 5 seconds after each request, so the client sends
//! its request again every `REQUEST_PERIOD`.

use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::hid::{Input, Motion};
use crate::png::crc32;

/// The default port of DSU servers (yuzu udp_client.h; Cemu
/// DSUControllerProvider.h).
pub const DEFAULT_PORT: u16 = 26760;

/// The slots of a server.
pub const SLOTS: u8 = 4;

const CLIENT_MAGIC: &[u8; 4] = b"DSUC";
const SERVER_MAGIC: &[u8; 4] = b"DSUS";
const PROTOCOL_VERSION: u16 = 1001;
const HEADER_SIZE: usize = 16;
const TYPE_PAD_DATA: u32 = 0x0010_0002;
/// The size of a pad data message from a server.
const PAD_DATA_SIZE: usize = 100;
/// The request flag of one slot (yuzu RegisterFlags::PadID).
const BY_SLOT: u8 = 1;
/// The state of a connected slot (yuzu Response::State).
const CONNECTED: u8 = 2;

/// How often a client asks again for pad data: before the server stops
/// after 5 seconds, as yuzu asks every 3 seconds (udp_client.cpp).
const REQUEST_PERIOD: Duration = Duration::from_secs(3);

/// How long a client waits for a packet before it checks whether to stop.
const WAIT: Duration = Duration::from_millis(100);

/// How long the motion of a slot lasts without new pad data: then the
/// controller is at rest, so that a server that stops, for example a phone
/// app that closes while it turns, does not leave the controller turning.
const STALE: Duration = Duration::from_secs(1);

/// A slot of a DSU server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Source {
    pub server: SocketAddr,
    pub slot: u8,
}

/// A request for the pad data of `slot` from a client with the ID `id`.
fn request(slot: u8, id: u32) -> [u8; 28] {
    let mut packet = [0; 28];
    packet[..4].copy_from_slice(CLIENT_MAGIC);
    packet[4..6].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    // The type and the request: flags, slot and a MAC address of zeros.
    packet[6..8].copy_from_slice(&12_u16.to_le_bytes());
    packet[12..16].copy_from_slice(&id.to_le_bytes());
    packet[16..20].copy_from_slice(&TYPE_PAD_DATA.to_le_bytes());
    packet[20] = BY_SLOT;
    packet[21] = slot;
    let crc = crc32(&[&packet]);
    packet[8..12].copy_from_slice(&crc.to_le_bytes());
    packet
}

/// The pad data of a server packet.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PadData {
    slot: u8,
    connected: bool,
    counter: u32,
    /// The acceleration in g.
    acceleration: [f32; 3],
    /// The angular velocity in degrees per second: pitch, yaw and roll.
    gyroscope: [f32; 3],
}

/// The pad data of `packet`, if it is a pad data message of a server with
/// the right version, length and CRC (yuzu udp_protocol.cpp, Validate),
/// and finite motion: one NaN would stay in the orientation of hid.
fn pad_data(packet: &[u8]) -> Option<PadData> {
    let u16_at = |at: usize| u16::from_le_bytes([packet[at], packet[at + 1]]);
    let u32_at = |at: usize| u32::from_le_bytes(packet[at..at + 4].try_into().unwrap());
    let f32_at = |at: usize| f32::from_bits(u32_at(at));
    if packet.len() != PAD_DATA_SIZE
        || &packet[..4] != SERVER_MAGIC
        || u16_at(4) != PROTOCOL_VERSION
        || usize::from(u16_at(6)) != PAD_DATA_SIZE - HEADER_SIZE
        || u32_at(16) != TYPE_PAD_DATA
    {
        return None;
    }
    let mut zeroed = packet.to_vec();
    zeroed[8..12].fill(0);
    if crc32(&[&zeroed]) != u32_at(8) {
        return None;
    }
    let data = PadData {
        slot: packet[20],
        connected: packet[21] == CONNECTED,
        counter: u32_at(32),
        acceleration: [f32_at(76), f32_at(80), f32_at(84)],
        gyroscope: [f32_at(88), f32_at(92), f32_at(96)],
    };
    let mut values = data.acceleration.iter().chain(&data.gyroscope);
    values.all(|value| value.is_finite()).then_some(data)
}

/// The motion of `data` in the units and axes of hid, as yuzu converts it
/// (udp_client.cpp, OnPadData): acceleration (x, -z, y), and angular
/// velocity (pitch, roll, -yaw) in rotations per second. DSU gives degrees
/// per second, so the client divides by 360; yuzu divides by 312 to
/// correct the scale of one driver, and Ryujinx multiplies by 0.0027.
fn motion(data: &PadData) -> Motion {
    let [x, y, z] = data.acceleration;
    let [pitch, yaw, roll] = data.gyroscope;
    Motion {
        acceleration: [x, -z, y],
        angular_velocity: [pitch, roll, -yaw].map(|degrees| degrees / 360.0),
    }
}

/// The threads that read DSU servers. They stop when it drops.
pub struct Client {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// Starts a thread for each of `players`, a player (0 for player 1) and
/// its DSU slot, which sets the motion of the first sensor of the player
/// in `input` from the pad data of the slot. A socket that cannot open is
/// an error. A server that does not answer leaves the controller at rest.
pub fn spawn(input: &Input, players: &[(usize, Source)]) -> Result<Client, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let mut client = Client {
        stop: Arc::clone(&stop),
        threads: Vec::new(),
    };
    for &(player, source) in players {
        let local: SocketAddr = match source.server {
            SocketAddr::V4(_) => (std::net::Ipv4Addr::UNSPECIFIED, 0).into(),
            SocketAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
        };
        let socket = UdpSocket::bind(local)
            .and_then(|socket| socket.connect(source.server).map(|()| socket))
            .and_then(|socket| socket.set_read_timeout(Some(WAIT)).map(|()| socket))
            .map_err(|error| format!("DSU server {}: {error}", source.server))?;
        let (input, stop) = (input.clone(), Arc::clone(&stop));
        let thread = thread::Builder::new()
            .name(format!("dsu {}", player + 1))
            .spawn(move || read(&socket, source.slot, player, &input, &stop))
            .map_err(|error| format!("no thread for DSU: {error}"))?;
        client.threads.push(thread);
    }
    Ok(client)
}

/// Asks `socket` for the pad data of `slot` every `REQUEST_PERIOD`, and
/// sets the motion of `player` from it, until `stop`. A packet with the
/// counter of the last one repeats it, so it is dropped, as yuzu drops it
/// (udp_client.cpp, OnPadData); a smaller counter is a server that started
/// again. Without new pad data for `STALE`, or when the slot is not
/// connected, the controller is at rest.
fn read(socket: &UdpSocket, slot: u8, player: usize, input: &Input, stop: &AtomicBool) {
    let id = std::process::id();
    let mut asked: Option<Instant> = None;
    let mut last = None;
    // The time of the last motion, while the controller moves with it.
    let mut moved: Option<Instant> = None;
    let mut packet = [0; PAD_DATA_SIZE + 1];
    while !stop.load(Ordering::Relaxed) {
        if asked.is_none_or(|time| time.elapsed() >= REQUEST_PERIOD) {
            // The server can start later: errors of a send are not errors
            // of the run.
            let _ = socket.send(&request(slot, id));
            asked = Some(Instant::now());
        }
        let data = socket
            .recv(&mut packet)
            .ok()
            .and_then(|size| pad_data(&packet[..size]));
        let data = data.filter(|data| data.slot == slot && last != Some(data.counter));
        match data {
            Some(data) if data.connected => {
                last = Some(data.counter);
                input.set_motion(player, 0, motion(&data));
                moved = Some(Instant::now());
            }
            Some(_) => {
                if moved.take().is_some() {
                    input.set_motion(player, 0, Motion::default());
                }
            }
            None => {
                if moved.is_some_and(|time| time.elapsed() >= STALE) {
                    moved = None;
                    input.set_motion(player, 0, Motion::default());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pad data packet of a server for `slot`.
    pub(crate) fn server_packet(
        slot: u8,
        counter: u32,
        acceleration: [f32; 3],
        gyroscope: [f32; 3],
    ) -> Vec<u8> {
        let mut packet = vec![0; PAD_DATA_SIZE];
        packet[..4].copy_from_slice(SERVER_MAGIC);
        packet[4..6].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
        packet[6..8].copy_from_slice(&84_u16.to_le_bytes());
        packet[16..20].copy_from_slice(&TYPE_PAD_DATA.to_le_bytes());
        packet[20] = slot;
        packet[21] = CONNECTED;
        packet[32..36].copy_from_slice(&counter.to_le_bytes());
        for (i, value) in acceleration.iter().chain(&gyroscope).enumerate() {
            packet[76 + 4 * i..80 + 4 * i].copy_from_slice(&value.to_le_bytes());
        }
        let crc = crc32(&[&packet]);
        packet[8..12].copy_from_slice(&crc.to_le_bytes());
        packet
    }

    /// The request for slot 2: "DSUC", version 1001 (0x3e9), length 12,
    /// the CRC, the ID, the type 0x100002, the flag of one slot, the slot,
    /// and a MAC address of zeros. Its CRC is the CRC of the packet with a
    /// CRC of 0.
    #[test]
    fn requests_ask_for_one_slot() {
        let packet = request(2, 0x1234_5678);
        assert_eq!(&packet[..8], b"DSUC\xe9\x03\x0c\x00");
        assert_eq!(
            &packet[12..24],
            b"\x78\x56\x34\x12\x02\x00\x10\x00\x01\x02\x00\x00"
        );
        assert_eq!(&packet[24..], [0; 4]);
        let mut zeroed = packet;
        zeroed[8..12].fill(0);
        assert_eq!(packet[8..12], crc32(&[&zeroed]).to_le_bytes());
    }

    /// A pad data packet gives its slot, counter and motion; a packet with
    /// a wrong CRC, magic or size gives nothing.
    #[test]
    fn server_packets_give_pad_data() {
        let packet = server_packet(1, 7, [0.0, -1.0, 0.0], [90.0, 180.0, -36.0]);
        let data = pad_data(&packet).unwrap();
        assert_eq!((data.slot, data.connected, data.counter), (1, true, 7));
        let motion = motion(&data);
        assert_eq!(motion.acceleration, [0.0, -0.0, -1.0]);
        assert_eq!(motion.angular_velocity, [0.25, -0.1, -0.5]);
        let mut bad = packet.clone();
        bad[50] ^= 1;
        assert_eq!(pad_data(&bad), None);
        let infinite = server_packet(1, 7, [0.0, f32::INFINITY, 0.0], [0.0; 3]);
        assert_eq!(pad_data(&infinite), None);
        let not_a_number = server_packet(1, 7, [0.0; 3], [f32::NAN, 0.0, 0.0]);
        assert_eq!(pad_data(&not_a_number), None);
        let mut client = packet.clone();
        client[..4].copy_from_slice(b"DSUC");
        assert_eq!(pad_data(&client), None);
        assert_eq!(pad_data(&packet[..99]), None);
    }

    /// The client asks a server for its slot, and the pad data of the slot
    /// set the motion of the player; pad data of another slot do not.
    #[test]
    fn the_client_reads_the_motion_of_its_slot() {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let input = Input::default();
        let source = Source {
            server: server.local_addr().unwrap(),
            slot: 3,
        };
        let client = spawn(&input, &[(1, source)]).unwrap();
        let mut buffer = [0; 64];
        let (size, from) = server.recv_from(&mut buffer).unwrap();
        assert_eq!(&buffer[..size], request(3, std::process::id()));
        let other = server_packet(0, 1, [1.0, 0.0, 0.0], [0.0; 3]);
        server.send_to(&other, from).unwrap();
        let packet = server_packet(3, 2, [0.0, -1.0, 0.0], [0.0, 0.0, 360.0]);
        server.send_to(&packet, from).unwrap();
        let expected = Motion {
            acceleration: [0.0, 0.0, -1.0],
            angular_velocity: [0.0, 1.0, 0.0],
        };
        wait_for(&input, expected);
        // The same counter repeats the packet; a smaller one is a server
        // that started again.
        let repeated = server_packet(3, 2, [1.0, 0.0, 0.0], [0.0; 3]);
        server.send_to(&repeated, from).unwrap();
        let again = server_packet(3, 1, [0.0, 0.0, 1.0], [0.0; 3]);
        server.send_to(&again, from).unwrap();
        let restarted = Motion {
            acceleration: [0.0, -1.0, 0.0],
            angular_velocity: [0.0; 3],
        };
        wait_for(&input, restarted);
        // Without pad data, the controller is at rest after a second.
        let start = Instant::now();
        wait_for(&input, Motion::default());
        assert!(start.elapsed() >= STALE - Duration::from_millis(100));
        drop(client);
    }

    /// Waits up to 5 seconds until player 2 of `input` has `motion`.
    fn wait_for(input: &Input, motion: Motion) {
        let start = Instant::now();
        while input.motion(1, 0) != motion {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "{:?}",
                input.motion(1, 0)
            );
            thread::sleep(Duration::from_millis(1));
        }
    }
}
