//! Opening the RTSPS control channel under a deadline.
//!
//! `tungstenite::connect` has no timeout on DNS, on the TCP connect, or on the TLS and WebSocket
//! handshake. A seat that accepts TCP and then says nothing kept a session start blocked for as
//! long as the kernel kept the connection, holding the engine and blocking stop. Here every
//! stage shares one deadline (`CONNECT_TIMEOUT`, 5 s): DNS runs on a helper thread the caller
//! stops waiting for, each resolved address gets at most 500 ms to connect, and the TLS and
//! WebSocket handshake runs on a non-blocking socket polled until the deadline. Redirects are
//! followed, at most 3, as `tungstenite::connect` did. A timeout comes back as an I/O `TimedOut`
//! error, which `connect_with_retry` treats as transient and names `nvst-connect-timeout`.
//! Ported from upstream OpenNOW 956fa8b5 (`signaling_io.rs`); see `docs/upstream-sync-2026-12-09.md`.

use std::io::{self, ErrorKind};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use tungstenite::handshake::client::Request;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::WebSocket;

pub(super) const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const ADDRESS_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
const POLL_INTERVAL: Duration = Duration::from_millis(5);
const MAX_REDIRECTS: usize = 3;

struct ResolveRequest {
    host: String,
    port: u16,
    result: mpsc::SyncSender<io::Result<Vec<SocketAddr>>>,
}

fn before(deadline: Instant) -> io::Result<()> {
    if Instant::now() >= deadline {
        return Err(io::Error::new(ErrorKind::TimedOut, "RTSPS connect deadline passed"));
    }
    Ok(())
}

/// Resolves on one shared helper thread so a hung resolver costs the caller only its deadline.
/// An IP literal never touches DNS. At most 8 addresses are kept.
fn resolve(host: &str, port: u16, deadline: Instant) -> io::Result<Vec<SocketAddr>> {
    before(deadline)?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    static RESOLVER: OnceLock<Option<mpsc::SyncSender<ResolveRequest>>> = OnceLock::new();
    let resolver = RESOLVER
        .get_or_init(|| {
            let (sender, receiver) = mpsc::sync_channel::<ResolveRequest>(1);
            thread::Builder::new()
                .name("opennow-rtsps-dns".to_owned())
                .spawn(move || {
                    while let Ok(request) = receiver.recv() {
                        let result = (request.host.as_str(), request.port)
                            .to_socket_addrs()
                            .map(|addresses| addresses.take(8).collect::<Vec<_>>());
                        let _ = request.result.try_send(result);
                    }
                })
                .ok()
                .map(|_| sender)
        })
        .as_ref()
        .ok_or_else(|| io::Error::other("could not start the RTSPS DNS thread"))?;
    let (sender, receiver) = mpsc::sync_channel(1);
    resolver
        .try_send(ResolveRequest { host: host.to_owned(), port, result: sender })
        .map_err(|_| io::Error::new(ErrorKind::WouldBlock, "RTSPS DNS thread is busy"))?;
    match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(Ok(addresses)) if !addresses.is_empty() => Ok(addresses),
        Ok(Err(error)) => Err(error),
        Ok(Ok(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(io::Error::new(ErrorKind::NotFound, "RTSPS host did not resolve"))
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            Err(io::Error::new(ErrorKind::TimedOut, "RTSPS DNS lookup timed out"))
        }
    }
}

fn connect_once(
    request: Request,
    deadline: Instant,
) -> Result<WebSocket<MaybeTlsStream<TcpStream>>, tungstenite::Error> {
    let host = request
        .uri()
        .host()
        .ok_or_else(|| io::Error::other("RTSPS URL has no host"))?
        .to_owned();
    let port = request.uri().port_u16().unwrap_or(if request.uri().scheme_str() == Some("ws") {
        80
    } else {
        443
    });
    let mut connected = None;
    let mut last_error = io::Error::from(ErrorKind::NotConnected);
    for address in resolve(&host, port, deadline)? {
        before(deadline)?;
        let budget = deadline.saturating_duration_since(Instant::now()).min(ADDRESS_CONNECT_TIMEOUT);
        match TcpStream::connect_timeout(&address, budget) {
            Ok(stream) => {
                connected = Some(stream);
                break;
            }
            Err(error) => last_error = error,
        }
    }
    let stream = connected.ok_or(last_error)?;
    stream.set_nodelay(true)?;
    stream.set_nonblocking(true)?;
    let mut handshake = tungstenite::client_tls_with_config(request, stream, None, None);
    let mut socket = loop {
        match handshake {
            Ok((socket, _)) => break socket,
            Err(tungstenite::HandshakeError::Interrupted(pending)) => {
                before(deadline)?;
                thread::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
                handshake = pending.handshake();
            }
            Err(tungstenite::HandshakeError::Failure(error)) => return Err(error),
        }
    };
    match socket.get_mut() {
        MaybeTlsStream::Plain(stream) => stream.set_nonblocking(false)?,
        MaybeTlsStream::Rustls(stream) => stream.get_mut().set_nonblocking(false)?,
        _ => {}
    }
    Ok(socket)
}

/// Opens the RTSPS WebSocket within `CONNECT_TIMEOUT`, following up to 3 redirects. The returned
/// socket is blocking again; the caller sets its read timeouts.
pub(super) fn connect(
    mut request: Request,
) -> Result<WebSocket<MaybeTlsStream<TcpStream>>, tungstenite::Error> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    for _ in 0..=MAX_REDIRECTS {
        match connect_once(request.clone(), deadline) {
            Err(tungstenite::Error::Http(response)) if response.status().is_redirection() => {
                let Some(location) = response.headers().get("Location") else {
                    return Err(tungstenite::Error::Http(response));
                };
                *request.uri_mut() = location
                    .to_str()
                    .map_err(|_| io::Error::other("redirect Location is not text"))?
                    .parse()
                    .map_err(|_| io::Error::other("redirect Location is not a URL"))?;
            }
            result => return result,
        }
    }
    Err(io::Error::other("too many RTSPS redirects").into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tungstenite::client::IntoClientRequest;

    fn request(address: SocketAddr, scheme: &str) -> Request {
        format!("{scheme}://{address}/nvst").into_client_request().unwrap()
    }

    fn assert_timed_out(result: Result<WebSocket<MaybeTlsStream<TcpStream>>, tungstenite::Error>, started: Instant) {
        match result {
            Err(tungstenite::Error::Io(error)) => assert_eq!(error.kind(), ErrorKind::TimedOut, "{error}"),
            Err(other) => panic!("expected a timeout, got {other}"),
            Ok(_) => panic!("expected a timeout, got a socket"),
        }
        let took = started.elapsed();
        assert!(took >= CONNECT_TIMEOUT - Duration::from_millis(50), "{took:?}");
        assert!(took < CONNECT_TIMEOUT + Duration::from_secs(2), "{took:?}");
    }

    #[test]
    fn a_peer_that_accepts_tcp_and_never_answers_tls_times_out_while_it_stays_open() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (release, held) = mpsc::channel::<()>();
        let peer = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = held.recv();
            drop(stream);
        });
        let started = Instant::now();
        assert_timed_out(connect(request(address, "wss")), started);
        release.send(()).unwrap();
        peer.join().unwrap();
    }

    #[test]
    fn a_peer_that_never_answers_the_websocket_upgrade_times_out() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (release, held) = mpsc::channel::<()>();
        let peer = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = std::io::Read::read(&mut stream, &mut [0; 4096]);
            let _ = held.recv();
        });
        let started = Instant::now();
        assert_timed_out(connect(request(address, "ws")), started);
        release.send(()).unwrap();
        peer.join().unwrap();
    }

    #[test]
    fn a_closed_port_fails_fast_and_a_websocket_peer_connects_in_blocking_mode() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = closed.local_addr().unwrap();
        drop(closed);
        let started = Instant::now();
        assert!(connect(request(address, "ws")).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let peer = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            socket.send(tungstenite::Message::Text("hello".into())).unwrap();
        });
        let mut socket = connect(request(address, "ws")).unwrap();
        assert_eq!(socket.read().unwrap(), tungstenite::Message::Text("hello".into()));
        peer.join().unwrap();
    }

    #[test]
    fn redirects_are_followed() {
        let target = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let target_address = target.local_addr().unwrap();
        let redirector = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let redirect_address = redirector.local_addr().unwrap();
        let peers = thread::spawn(move || {
            let (mut stream, _) = redirector.accept().unwrap();
            let _ = std::io::Read::read(&mut stream, &mut [0; 4096]);
            let reply = format!(
                "HTTP/1.1 302 Found\r\nLocation: ws://{target_address}/nvst\r\nContent-Length: 0\r\n\r\n"
            );
            std::io::Write::write_all(&mut stream, reply.as_bytes()).unwrap();
            let (stream, _) = target.accept().unwrap();
            tungstenite::accept(stream).unwrap();
        });
        assert!(connect(request(redirect_address, "ws")).is_ok());
        peers.join().unwrap();
    }
}
