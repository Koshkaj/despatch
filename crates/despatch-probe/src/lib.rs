#![doc = "Reachability checks for Despatch servers, without authenticating."]
#![forbid(unsafe_code)]
#![allow(clippy::missing_errors_doc)]

use std::io::{ErrorKind, Read};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use despatch_application::{
    HostProbe, PingRequest, PortError, PortErrorKind, Reachability, ReachabilityRequest,
};
use rustix::net::{AddressFamily, RecvFlags, SendFlags, SocketType, ipproto, sockopt};

/// How long the probe waits for the server to volunteer its identification string.
///
/// An SSH server sends it unprompted the moment the connection is up, so a short wait either
/// catches it or tells us the port is running something else. The check never writes to the
/// socket, so a silent service is reported as open rather than being poked.
const BANNER_TIMEOUT: Duration = Duration::from_millis(1_200);
/// The identification string is capped by RFC 4253 at 255 bytes including its line ending.
const BANNER_LIMIT: usize = 255;

/// Checks a host by opening a TCP connection to it and reading what it says first.
#[derive(Clone, Copy, Debug, Default)]
pub struct TcpHostProbe;

impl HostProbe for TcpHostProbe {
    fn probe(&self, request: &ReachabilityRequest) -> Result<Reachability, PortError> {
        // Resolution failures are a fact about the host, not a failure of the check itself.
        let Ok(addresses) = (request.host.as_str(), request.port.get()).to_socket_addrs() else {
            return Ok(Reachability::Unresolved);
        };

        // A host with several addresses is reachable if any one of them answers, so every address
        // is tried and only the last verdict is kept.
        let mut outcome = Reachability::Unresolved;
        for address in addresses {
            match TcpStream::connect_timeout(&address, request.timeout) {
                Ok(stream) => {
                    return Ok(Reachability::Open {
                        service: read_service(&stream),
                    });
                }
                Err(error) => outcome = classify(&error),
            }
        }
        Ok(outcome)
    }

    fn ping(&self, request: &PingRequest) -> Result<Reachability, PortError> {
        let Ok(addresses) = (request.host.as_str(), 0).to_socket_addrs() else {
            return Ok(Reachability::Unresolved);
        };

        // As with a TCP check, any one address answering is enough. A socket that cannot be
        // opened at all is an error of the check, reported only if no address got a verdict.
        let mut outcome = None;
        let mut failure = None;
        for address in addresses {
            match echo(address.ip(), request.timeout) {
                Ok(true) => return Ok(Reachability::Open { service: None }),
                Ok(false) => outcome = Some(Reachability::TimedOut),
                Err(error) => failure = Some(error),
            }
        }
        match (outcome, failure) {
            (Some(outcome), _) => Ok(outcome),
            (None, Some(error)) => Err(PortError::new(
                PortErrorKind::Unavailable,
                format!("A ping could not be sent: {error}"),
            )),
            (None, None) => Ok(Reachability::Unresolved),
        }
    }
}

/// The payload carried by an echo request, so its reply can be told apart from anyone else's.
const ECHO_PAYLOAD: &[u8; 8] = b"despatch";
/// The sequence number of the one request a ping sends.
const ECHO_SEQUENCE: u16 = 1;

/// Sends one ICMP echo request to `ip` and reports whether its reply arrived within `timeout`.
///
/// The socket is an unprivileged ICMP datagram socket, which macOS and Linux both offer without
/// root, and it is connected to `ip` so the kernel hands it only that host's packets.
fn echo(ip: IpAddr, timeout: Duration) -> std::io::Result<bool> {
    let (family, protocol, request_type, reply_type) = match ip {
        IpAddr::V4(_) => (AddressFamily::INET, ipproto::ICMP, 8, 0),
        IpAddr::V6(_) => (AddressFamily::INET6, ipproto::ICMPV6, 128, 129),
    };
    let socket = rustix::net::socket(family, SocketType::DGRAM, Some(protocol))?;
    rustix::net::connect(&socket, &SocketAddr::new(ip, 0))?;

    let mut packet = [0_u8; 8 + ECHO_PAYLOAD.len()];
    packet[0] = request_type;
    packet[6..8].copy_from_slice(&ECHO_SEQUENCE.to_be_bytes());
    packet[8..].copy_from_slice(ECHO_PAYLOAD);
    // The kernel fills in the ICMPv6 checksum, which covers a pseudo-header only it knows. ICMPv4
    // carries its own, and a kernel that rewrites the identifier recomputes it anyway.
    if ip.is_ipv4() {
        let checksum = internet_checksum(&packet);
        packet[2..4].copy_from_slice(&checksum.to_be_bytes());
    }
    rustix::net::send(&socket, &packet, SendFlags::empty())?;

    let deadline = Instant::now() + timeout;
    let mut buffer = [0_u8; 512];
    loop {
        // Whole milliseconds: a remainder such as 1.9999996 s rounds up to a full million
        // microseconds, which macOS rejects as out of range. A zero timeout would mean "wait
        // forever" to the socket, so that ends the wait instead.
        let remaining = deadline.saturating_duration_since(Instant::now());
        let remaining =
            Duration::from_millis(u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX));
        if remaining.is_zero() {
            return Ok(false);
        }
        sockopt::set_socket_timeout(&socket, sockopt::Timeout::Recv, Some(remaining))?;
        let read = match rustix::net::recv(&socket, &mut buffer, RecvFlags::empty()) {
            Ok((_, read)) => read,
            Err(error) if error == rustix::io::Errno::AGAIN || error == rustix::io::Errno::INTR => {
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if is_echo_reply(&buffer[..read], reply_type) {
            return Ok(true);
        }
    }
}

/// Whether `datagram` is the reply to the request [`echo`] sent.
///
/// macOS hands an `ICMPv4` datagram socket the IP header too, and Linux does not. An ICMP message
/// can never begin with the nibble 4, so a datagram that does is an IPv4 header to step over.
fn is_echo_reply(datagram: &[u8], reply_type: u8) -> bool {
    let message = match datagram.first() {
        Some(first) if first >> 4 == 4 => datagram.get(usize::from(first & 0x0f) * 4..),
        _ => Some(datagram),
    };
    message.is_some_and(|message| {
        message.len() >= 8 + ECHO_PAYLOAD.len()
            && message[0] == reply_type
            && message[6..8] == ECHO_SEQUENCE.to_be_bytes()
            && &message[8..8 + ECHO_PAYLOAD.len()] == ECHO_PAYLOAD
    })
}

/// The RFC 1071 one's-complement checksum `ICMPv4` carries.
fn internet_checksum(bytes: &[u8]) -> u16 {
    let mut sum = bytes.chunks(2).fold(0_u32, |sum, pair| {
        let word = u16::from_be_bytes([pair[0], pair.get(1).copied().unwrap_or(0)]);
        sum + u32::from(word)
    });
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    // The loop above folded every carry back in, so the sum fits sixteen bits.
    !u16::try_from(sum).unwrap_or(u16::MAX)
}

/// Turns a connect failure into a verdict.
///
/// Anything that is not an outright refusal is reported as a timeout: from here, a filtered port,
/// an unroutable network, and a host that is simply off are indistinguishable, and claiming
/// otherwise would be guessing.
fn classify(error: &std::io::Error) -> Reachability {
    if error.kind() == ErrorKind::ConnectionRefused {
        Reachability::Refused
    } else {
        Reachability::TimedOut
    }
}

/// Reads the identification string the server sends first, if it sends one in time.
///
/// Nothing is written to the socket and the result is advisory: a `None` here means "did not
/// introduce itself", never "unreachable".
fn read_service(stream: &TcpStream) -> Option<String> {
    if stream.set_read_timeout(Some(BANNER_TIMEOUT)).is_err() {
        return None;
    }
    let mut buffer = [0_u8; BANNER_LIMIT];
    let mut stream = stream;
    let read = stream.read(&mut buffer).ok()?;
    let line = String::from_utf8_lossy(&buffer[..read]);
    let line = line.lines().next()?.trim();
    if line.is_empty() {
        None
    } else {
        Some(line.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::thread;
    use std::time::Duration;

    use despatch_application::{HostProbe, PingRequest, Reachability, ReachabilityRequest};
    use despatch_domain::SshPort;

    use super::{TcpHostProbe, internet_checksum, is_echo_reply};

    fn request(port: u16) -> ReachabilityRequest {
        ReachabilityRequest {
            host: "127.0.0.1".to_owned(),
            port: SshPort::new(port).expect("non-zero port"),
            timeout: Duration::from_secs(2),
        }
    }

    #[test]
    fn a_listening_port_reports_the_identification_string_it_sends() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .write_all(b"SSH-2.0-OpenSSH_9.6\r\n")
                .expect("write banner");
        });

        let outcome = TcpHostProbe.probe(&request(port)).expect("probe ran");
        server.join().expect("server thread");

        assert_eq!(
            outcome,
            Reachability::Open {
                service: Some("SSH-2.0-OpenSSH_9.6".to_owned())
            }
        );
    }

    #[test]
    fn a_silent_service_is_still_reachable() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            // Hold the connection open long enough for the banner read to time out.
            thread::sleep(Duration::from_millis(1_500));
            drop(stream);
        });

        let outcome = TcpHostProbe.probe(&request(port)).expect("probe ran");
        server.join().expect("server thread");

        assert_eq!(outcome, Reachability::Open { service: None });
    }

    #[test]
    fn a_closed_port_is_refused_rather_than_reported_as_an_error() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);

        assert_eq!(
            TcpHostProbe.probe(&request(port)).expect("probe ran"),
            Reachability::Refused
        );
    }

    #[test]
    fn a_hostname_that_does_not_resolve_is_reported_as_such() {
        let outcome = TcpHostProbe
            .probe(&ReachabilityRequest {
                host: "despatch.invalid".to_owned(),
                port: SshPort::DEFAULT,
                timeout: Duration::from_secs(1),
            })
            .expect("probe ran");

        assert_eq!(outcome, Reachability::Unresolved);
    }

    #[test]
    fn the_probe_never_writes_to_the_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(Duration::from_millis(600)))
                .expect("read timeout");
            let mut buffer = [0_u8; 64];
            let mut stream: &TcpStream = &stream;
            // Anything other than end-of-stream or a timeout means the probe sent something.
            match std::io::Read::read(&mut stream, &mut buffer) {
                Ok(0) | Err(_) => 0,
                Ok(read) => read,
            }
        });

        let _ = TcpHostProbe.probe(&request(port)).expect("probe ran");
        let written_by_probe = server.join().expect("server thread");

        assert_eq!(written_by_probe, 0, "a check must stay read-only");
    }

    #[test]
    fn the_loopback_address_answers_a_ping() {
        let outcome = TcpHostProbe
            .ping(&PingRequest {
                host: "127.0.0.1".to_owned(),
                timeout: Duration::from_secs(2),
            })
            .expect("the ping was sent");

        assert_eq!(outcome, Reachability::Open { service: None });
    }

    #[test]
    fn a_ping_to_a_hostname_that_does_not_resolve_is_reported_as_such() {
        let outcome = TcpHostProbe
            .ping(&PingRequest {
                host: "despatch.invalid".to_owned(),
                timeout: Duration::from_secs(1),
            })
            .expect("the check ran");

        assert_eq!(outcome, Reachability::Unresolved);
    }

    #[test]
    fn an_echo_reply_is_recognised_with_or_without_its_ip_header() {
        let mut reply = vec![0_u8, 0, 0, 0, 0, 0, 0, 1];
        reply.extend_from_slice(b"despatch");
        assert!(is_echo_reply(&reply, 0), "a bare ICMP message");

        let mut with_header = vec![0x45_u8];
        with_header.extend_from_slice(&[0; 19]);
        with_header.extend_from_slice(&reply);
        assert!(
            is_echo_reply(&with_header, 0),
            "behind a 20-byte IPv4 header"
        );

        let mut request = reply.clone();
        request[0] = 8;
        assert!(
            !is_echo_reply(&request, 0),
            "our own request is not a reply"
        );
        assert!(
            !is_echo_reply(&reply[..10], 0),
            "a truncated reply is not ours"
        );
    }

    #[test]
    fn the_checksum_matches_the_rfc_1071_example() {
        // RFC 1071 section 3: these bytes sum to 0xddf2, whose complement is 0x220d.
        assert_eq!(
            internet_checksum(&[0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7]),
            0x220d
        );
    }
}
