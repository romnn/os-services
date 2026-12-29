//! How long a picture takes from the first call that sends it until its last
//! packet arrived, for each way of giving its packets to the system.
//!
//! `send-trial BIND TO SECONDS [RECEIVER]`: `RECEIVER` is `answers` for one that
//! tells when it has all of a picture, as `wireguard/main.go` does, `nobody` when
//! the packets go nowhere and only the calls count, or else the name of the
//! network namespace of Linux that this program receives in.
//!
//! The ways take turns within each round, so that what else the computer does
//! meets all of them alike. The first one is there twice, for the noise.

use std::{
    error::Error,
    net::{SocketAddr, UdpSocket},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use quinn_udp::{Transmit, UdpSockRef, UdpSocketState};

/// The whole payload of a packet of the service with a full piece of a picture.
const PACKET: usize = 1_166;
/// The encryption and the rest of str0m's work for a packet, 0.4 µs.
const WORK: Duration = Duration::from_nanos(400);
/// What str0m lets out without a pause.
const BURST: usize = 54;

#[derive(Clone, Copy, PartialEq)]
enum Way {
    OneByOne,
    OneByOneAgain,
    #[cfg(target_os = "linux")]
    ManyMessages,
    Segments,
}

const WAYS: &[Way] = &[
    Way::OneByOne,
    #[cfg(target_os = "linux")]
    Way::ManyMessages,
    Way::Segments,
    Way::OneByOneAgain,
];

impl Way {
    fn name(self) -> &'static str {
        match self {
            Self::OneByOne => "one by one",
            Self::OneByOneAgain => "one by one, again",
            #[cfg(target_os = "linux")]
            Self::ManyMessages => "sendmmsg",
            Self::Segments => "segments",
        }
    }
}

/// A picture as the service has it: a buffer of its own for each packet.
fn work(packets: &[Vec<u8>], mut each: impl FnMut(&[u8])) {
    for packet in packets {
        let until = Instant::now() + WORK;
        while Instant::now() < until {}
        each(packet);
    }
}

struct Sender {
    socket: UdpSocket,
    state: UdpSocketState,
    to: SocketAddr,
    together: Vec<u8>,
    failed: usize,
}

impl Sender {
    fn send(&mut self, way: Way, packets: &[Vec<u8>]) {
        match way {
            Way::OneByOne | Way::OneByOneAgain => work(packets, |packet| {
                self.failed += usize::from(self.socket.send_to(packet, self.to).is_err());
            }),
            #[cfg(target_os = "linux")]
            Way::ManyMessages => {
                let mut ready = Vec::with_capacity(packets.len());
                work(packets, |packet| ready.push(packet.as_ptr()));
                self.failed += many_messages(&self.socket, self.to, packets);
            }
            Way::Segments => {
                self.together.clear();
                let together = &mut self.together;
                work(packets, |packet| together.extend(packet));
                let most = self.state.max_gso_segments().min(BURST);
                for contents in self.together.chunks(PACKET * most) {
                    let transmit = Transmit {
                        destination: self.to,
                        ecn: None,
                        contents,
                        segment_size: (contents.len() > PACKET).then_some(PACKET),
                        src_ip: None,
                    };
                    let socket = UdpSockRef::from(&self.socket);
                    self.failed += usize::from(self.state.try_send(socket, &transmit).is_err());
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn many_messages(socket: &UdpSocket, to: SocketAddr, packets: &[Vec<u8>]) -> usize {
    use std::os::fd::AsRawFd;
    let to = socket2::SockAddr::from(to);
    let mut parts: Vec<libc::iovec> = packets
        .iter()
        .map(|packet| libc::iovec {
            iov_base: packet.as_ptr().cast_mut().cast(),
            iov_len: packet.len(),
        })
        .collect();
    let mut messages: Vec<libc::mmsghdr> = parts
        .iter_mut()
        .map(|part| {
            // SAFETY: All zeros is an empty message.
            let mut message: libc::mmsghdr = unsafe { std::mem::zeroed() };
            message.msg_hdr.msg_name = to.as_ptr().cast_mut().cast();
            message.msg_hdr.msg_namelen = to.len();
            message.msg_hdr.msg_iov = part;
            message.msg_hdr.msg_iovlen = 1;
            message
        })
        .collect();
    let mut sent = 0;
    while sent < messages.len() {
        let left = &mut messages[sent..];
        // SAFETY: The messages and all that they point to live until the call returns.
        let count =
            unsafe { libc::sendmmsg(socket.as_raw_fd(), left.as_mut_ptr(), left.len() as u32, 0) };
        if count <= 0 {
            return left.len();
        }
        sent += count as usize;
    }
    0
}

/// What the receiver saw of a picture.
struct Seen {
    last: Instant,
    missing: usize,
}

/// Counts the packets of each picture, which starts with its number.
fn receive(
    socket: &UdpSocket,
    expected: &mpsc::Receiver<(u32, usize)>,
    seen: &mpsc::Sender<Seen>,
) -> Result<(), Box<dyn Error>> {
    let mut buffer = [0; 2_000];
    while let Ok((number, packets)) = expected.recv() {
        let (mut last, mut count) = (Instant::now(), 0);
        while count < packets {
            let Ok(length) = socket.recv(&mut buffer) else {
                break;
            };
            if length >= 4 && buffer[..4] == number.to_le_bytes() {
                last = Instant::now();
                count += 1;
            }
        }
        seen.send(Seen {
            last,
            missing: packets - count,
        })?;
    }
    Ok(())
}

/// The time that all processors worked, of the whole computer, in seconds.
#[cfg(not(windows))]
fn worked() -> f64 {
    let Ok(all) = std::fs::read_to_string("/proc/stat") else {
        return 0.0;
    };
    let first = all.lines().next().unwrap_or_default();
    let ticks: Vec<f64> = first
        .split_whitespace()
        .skip(1)
        .flat_map(str::parse)
        .collect();
    // All but idle and iowait, in hundredths of a second.
    let all: f64 = ticks.iter().take(8).sum();
    (all - ticks.iter().skip(3).take(2).sum::<f64>()) / 100.0
}

/// The time that this thread worked, and the end of the tunnel that sends, which
/// is the process in `WIREGUARD`, in seconds.
#[cfg(target_os = "linux")]
fn sender_worked() -> f64 {
    let mut own = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `own` is valid to write to.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut own) };
    let own = own.tv_sec as f64 + own.tv_nsec as f64 / 1e9;
    let Ok(tunnel) = std::env::var("WIREGUARD") else {
        return own;
    };
    let threads = std::fs::read_dir(format!("/proc/{tunnel}/task"));
    let threads = threads.into_iter().flatten().flatten();
    let times = threads.filter_map(|thread| {
        let all = std::fs::read_to_string(thread.path().join("schedstat")).ok()?;
        all.split_whitespace().next()?.parse::<f64>().ok()
    });
    own + times.sum::<f64>() / 1e9
}

#[cfg(not(target_os = "linux"))]
fn sender_worked() -> f64 {
    0.0
}

/// The time that all processors worked, of the whole computer, in seconds.
#[cfg(windows)]
fn worked() -> f64 {
    use windows_sys::Win32::{Foundation::FILETIME, System::Threading::GetSystemTimes};
    let none = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut idle, mut kernel, mut user) = (none, none, none);
    // SAFETY: The three are valid to write to.
    unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
    let seconds = |time: FILETIME| {
        (f64::from(time.dwHighDateTime) * 4_294_967_296.0 + f64::from(time.dwLowDateTime)) / 1e7
    };
    // The time of the kernel contains the idle one.
    seconds(kernel) + seconds(user) - seconds(idle)
}

fn middle(values: &mut [f64], share: f64) -> f64 {
    values.sort_by(f64::total_cmp);
    let at = ((values.len() as f64 * share) as usize).min(values.len().saturating_sub(1));
    values.get(at).copied().unwrap_or(f64::NAN)
}

#[cfg(target_os = "linux")]
fn enter(network: &str) -> Result<(), Box<dyn Error>> {
    use std::os::fd::AsRawFd;
    let network = std::fs::File::open(format!("/run/netns/{network}"))?;
    // SAFETY: The descriptor is open, and only this thread changes its network.
    if unsafe { libc::setns(network.as_raw_fd(), libc::CLONE_NEWNET) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn enter(_: &str) -> Result<(), Box<dyn Error>> {
    Err("only on Linux".into())
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [bind, to, seconds, rest @ ..] = &args[..] else {
        return Err("send-trial BIND TO SECONDS [NETWORK]".into());
    };
    let (to, seconds): (SocketAddr, f64) = (to.parse()?, seconds.parse()?);
    let socket = UdpSocket::bind(bind)?;
    let there = rest.first().map_or("nobody", String::as_str);
    let (answers, nobody) = (there == "answers", there == "nobody");
    let (expect, expected) = mpsc::channel();
    let (tell, seen) = mpsc::channel();
    let (ready, is_ready) = mpsc::channel();
    let own = socket.try_clone()?;
    let network = there.to_owned();
    let receiver = thread::spawn(move || {
        let open = || -> Result<UdpSocket, Box<dyn Error>> {
            let socket = if answers || nobody {
                own
            } else {
                enter(&network)?;
                UdpSocket::bind(to)?
            };
            socket2::SockRef::from(&socket).set_recv_buffer_size(4 << 20)?;
            socket.set_read_timeout(Some(Duration::from_millis(100)))?;
            Ok(socket)
        };
        match open() {
            Ok(socket) => {
                let _ = ready.send(Ok(()));
                receive(&socket, &expected, &tell).map_err(|error| error.to_string())
            }
            Err(error) => {
                let _ = ready.send(Err(error.to_string()));
                Ok(())
            }
        }
    });
    is_ready.recv()??;

    socket2::SockRef::from(&socket).set_send_buffer_size(4 << 20)?;
    let state = UdpSocketState::new(UdpSockRef::from(&socket))?;
    // That made the socket one that never waits, and the receiver can have it too.
    socket.set_nonblocking(false)?;
    println!("segments in a call at most: {}", state.max_gso_segments());
    let mut sender = Sender {
        socket,
        state,
        to,
        together: Vec::new(),
        failed: 0,
    };
    let mut number = 0_u32;
    for (name, count, together) in [
        ("a picture of 60 kB, 54 packets", 54, 1),
        (
            "a keyframe of 1.1 MB, 985 packets, without the pacer",
            985,
            1,
        ),
        ("50 Mbit/s, 104 kB a picture, for the processor", 93, 12),
    ] {
        let mut arrived: Vec<Vec<f64>> = vec![Vec::new(); WAYS.len()];
        let mut called = arrived.clone();
        let mut sooner = arrived.clone();
        let mut processors = vec![0.0; WAYS.len()];
        let mut senders = processors.clone();
        let mut turns = vec![0; WAYS.len()];
        let mut missing = vec![0; WAYS.len()];
        let end = Instant::now() + Duration::from_secs_f64(seconds / 3.0);
        let mut round = 0;
        while Instant::now() < end {
            let mut times = vec![f64::NAN; WAYS.len()];
            for turn in 0..WAYS.len() {
                let index = (turn + round) % WAYS.len();
                let (before, sender_before) = (worked(), sender_worked());
                for _ in 0..together {
                    number += 1;
                    let mut packets = vec![vec![0x55; PACKET]; count];
                    for packet in &mut packets {
                        packet[..4].copy_from_slice(&number.to_le_bytes());
                        packet[4..8].copy_from_slice(&(count as u32).to_le_bytes());
                    }
                    let expected = match (answers, nobody) {
                        (_, true) => 0,
                        (true, _) => 1,
                        _ => count,
                    };
                    expect.send((number, expected))?;
                    // The receiver waits by now.
                    thread::sleep(Duration::from_millis(2));
                    let started = Instant::now();
                    if together == 1 {
                        sender.send(WAYS[index], &packets);
                    } else {
                        // As the pacer lets them out.
                        for burst in packets.chunks(BURST) {
                            sender.send(WAYS[index], burst);
                            thread::sleep(Duration::from_millis(3));
                        }
                    }
                    called[index].push(started.elapsed().as_secs_f64() * 1e6);
                    let seen = seen.recv()?;
                    missing[index] += seen.missing;
                    if seen.missing == 0 {
                        times[index] = (seen.last - started).as_secs_f64() * 1e6;
                        arrived[index].push(times[index]);
                    }
                    turns[index] += 1;
                }
                processors[index] += worked() - before;
                senders[index] += sender_worked() - sender_before;
            }
            for index in 0..WAYS.len() {
                if !(times[index] - times[0]).is_nan() {
                    sooner[index].push(times[0] - times[index]);
                }
            }
            round += 1;
        }
        println!("\n{name}, {round} rounds");
        println!(
            "{:<20}{:>12}{:>12}{:>14}{:>12}{:>14}{:>14}{:>9}",
            "", "calls µs", "arrived", "slowest 10%", "sooner by", "computer", "sender", "lost"
        );
        for (index, way) in WAYS.iter().enumerate() {
            println!(
                "{:<20}{:>12.0}{:>12.0}{:>14.0}{:>12.0}{:>11.0} µs{:>11.0} µs{:>9}",
                way.name(),
                middle(&mut called[index], 0.5),
                middle(&mut arrived[index], 0.5),
                middle(&mut arrived[index], 0.9),
                middle(&mut sooner[index], 0.5),
                processors[index] / f64::from(turns[index]) * 1e6,
                senders[index] / f64::from(turns[index]) * 1e6,
                missing[index],
            );
        }
    }
    println!(
        "\ncalls that failed: {}, segments in a call at most: {}",
        sender.failed,
        sender.state.max_gso_segments()
    );
    drop(expect);
    receiver.join().map_err(|_| "the receiver failed")??;
    Ok(())
}
