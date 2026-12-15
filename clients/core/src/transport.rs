//! The WebSocket to the brain, and an in-memory pair for tests.
//!
//! Plain `ws://` to a brain on this machine (127.0.0.1, ::1 or localhost).
//! Fleet mode may reach a brain on another machine, only with a token and only
//! on tailnet addresses (100.64.0.0/10, fd7a:115c:a1e0::/48, which WireGuard
//! encrypts) unless `--allow-remote-brain` widens that; the token never goes
//! in the URL or an error message. `wss://` is a later step.

use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

use tungstenite::{Message, WebSocket};

use crate::protocol::SESSION_PATH;

#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Text(String),
    Binary(Vec<u8>),
    Closed,
}

pub trait Transport {
    fn send_text(&mut self, text: String) -> Result<(), String>;
    fn send_binary(&mut self, bytes: Vec<u8>) -> Result<(), String>;
    /// None when nothing arrived within `timeout`.
    fn recv(&mut self, timeout: Duration) -> Result<Option<Incoming>, String>;
}

/// The error a fleet client sees when the brain answers 401: no back-off,
/// the runner exits with code 3.
pub const AUTH_REJECTED: &str = "token rejected by the brain";

fn resolve(url: &str) -> Result<Vec<SocketAddr>, String> {
    let rest = url.strip_prefix("ws://").ok_or("only ws:// brain URLs are supported")?;
    let (authority, path) = rest.split_once('/').map(|(a, p)| (a, format!("/{p}"))).unwrap_or((rest, String::new()));
    if path != SESSION_PATH {
        return Err(format!("brain URL must end in {SESSION_PATH}"));
    }
    if authority.contains('@') {
        return Err("no credentials in the brain URL".into());
    }
    let addrs: Vec<SocketAddr> = authority.to_socket_addrs().map_err(|e| format!("bad brain address: {e}"))?.collect();
    if addrs.is_empty() {
        return Err("bad brain address".into());
    }
    Ok(addrs)
}

/// Parse `ws://HOST:PORT/v1/session` and refuse anything that is not loopback.
pub fn loopback_addr(url: &str) -> Result<SocketAddr, String> {
    let addrs = resolve(url)?;
    if !addrs.iter().all(|a| a.ip().is_loopback()) {
        return Err("the brain must be on this machine (loopback)".into());
    }
    Ok(addrs[0])
}

/// 100.64.0.0/10 or fd7a:115c:a1e0::/48 (Tailscale), IPv4-mapped included.
pub fn is_tailnet(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 100 && (o[1] & 0xC0) == 64
        }
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_tailnet(IpAddr::V4(v4)),
            None => {
                let s = v6.segments();
                s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
            }
        },
    }
}

/// Where a fleet client may connect. Loopback always; any other host only
/// with a token, and only when every resolved address is on the tailnet
/// unless `allow_any` (`--allow-remote-brain`), which still needs the token.
/// Error strings never contain the token.
pub fn remote_addr(url: &str, token: Option<&str>, allow_any: bool) -> Result<SocketAddr, String> {
    let addrs = resolve(url)?;
    if addrs.iter().all(|a| a.ip().is_loopback()) {
        return Ok(addrs[0]);
    }
    if token.is_none_or(str::is_empty) {
        return Err("a brain on another machine needs a fleet token (--token-file)".into());
    }
    if !allow_any && !addrs.iter().all(|a| is_tailnet(a.ip())) {
        return Err("the brain is not on a tailnet address (100.64.0.0/10, fd7a:115c:a1e0::/48); \
                    pass --allow-remote-brain to connect anyway"
            .into());
    }
    Ok(addrs[0])
}

pub struct WsTransport {
    ws: WebSocket<TcpStream>,
}

impl WsTransport {
    /// Fleet connection: `headers` are added to the upgrade request (Authorization,
    /// X-Freefall-Machine). The address rule is [`remote_addr`] with the token
    /// taken from the Authorization header.
    pub fn connect_with(url: &str, headers: &[(&str, String)], timeout: Duration) -> Result<Self, String> {
        Self::connect_checked(url, headers, timeout, false)
    }

    /// [`connect_with`](Self::connect_with), with `allow_any` from `--allow-remote-brain`.
    pub fn connect_checked(url: &str, headers: &[(&str, String)], timeout: Duration, allow_any: bool) -> Result<Self, String> {
        use tungstenite::client::IntoClientRequest;
        use tungstenite::http::HeaderValue;

        let token = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .and_then(|(_, v)| v.strip_prefix("Bearer "));
        let addr = remote_addr(url, token, allow_any)?;
        let mut request = url.into_client_request().map_err(|_| "bad brain URL".to_string())?;
        for (name, value) in headers {
            let v = HeaderValue::from_str(value).map_err(|_| format!("bad value for header {name}"))?;
            let n = tungstenite::http::HeaderName::from_bytes(name.as_bytes()).map_err(|_| format!("bad header {name}"))?;
            request.headers_mut().insert(n, v);
        }
        let stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("cannot reach the brain: {e}"))?;
        stream.set_nodelay(true).ok();
        stream.set_read_timeout(Some(timeout)).map_err(|e| e.to_string())?;
        match tungstenite::client::client(request, stream) {
            Ok((ws, _resp)) => Ok(WsTransport { ws }),
            Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(resp))) => {
                if resp.status().as_u16() == 401 {
                    Err(AUTH_REJECTED.to_string())
                } else {
                    Err(format!("handshake refused: HTTP {}", resp.status().as_u16()))
                }
            }
            // Never echo the request: it holds the token.
            Err(tungstenite::HandshakeError::Failure(e)) => Err(format!("handshake failed: {}", redact(&e.to_string(), token))),
            Err(tungstenite::HandshakeError::Interrupted(_)) => Err("handshake timed out".into()),
        }
    }

    pub fn connect(url: &str, timeout: Duration) -> Result<Self, String> {
        let addr = loopback_addr(url)?;
        let stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("cannot reach the brain: {e}"))?;
        stream.set_nodelay(true).ok();
        stream.set_read_timeout(Some(timeout)).map_err(|e| e.to_string())?;
        let (ws, _resp) = tungstenite::client::client(url, stream).map_err(|e| format!("handshake failed: {e}"))?;
        Ok(WsTransport { ws })
    }
}

impl Transport for WsTransport {
    fn send_text(&mut self, text: String) -> Result<(), String> {
        self.ws.send(Message::text(text)).map_err(|e| e.to_string())
    }
    fn send_binary(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        self.ws.send(Message::binary(bytes)).map_err(|e| e.to_string())
    }
    fn recv(&mut self, timeout: Duration) -> Result<Option<Incoming>, String> {
        self.ws.get_mut().set_read_timeout(Some(timeout.max(Duration::from_millis(1)))).map_err(|e| e.to_string())?;
        loop {
            return match self.ws.read() {
                Ok(Message::Text(t)) => Ok(Some(Incoming::Text(t.as_str().to_string()))),
                Ok(Message::Binary(b)) => Ok(Some(Incoming::Binary(b.to_vec()))),
                Ok(Message::Close(_)) => Ok(Some(Incoming::Closed)),
                Ok(_) => continue, // ping/pong: tungstenite answers on the next write
                Err(tungstenite::Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    Ok(None)
                }
                Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => Ok(Some(Incoming::Closed)),
                Err(e) => Err(e.to_string()),
            };
        }
    }
}

fn redact(text: &str, token: Option<&str>) -> String {
    match token {
        Some(t) if !t.is_empty() => text.replace(t, "<token>"),
        _ => text.to_string(),
    }
}

/// One end of an in-memory connection.
pub struct MemTransport {
    tx: Sender<Incoming>,
    rx: Receiver<Incoming>,
}

/// (client end, brain end).
pub fn mem_pair() -> (MemTransport, MemTransport) {
    let (a_tx, a_rx) = channel();
    let (b_tx, b_rx) = channel();
    (MemTransport { tx: a_tx, rx: b_rx }, MemTransport { tx: b_tx, rx: a_rx })
}

impl Transport for MemTransport {
    fn send_text(&mut self, text: String) -> Result<(), String> {
        self.tx.send(Incoming::Text(text)).map_err(|_| "peer gone".into())
    }
    fn send_binary(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        self.tx.send(Incoming::Binary(bytes)).map_err(|_| "peer gone".into())
    }
    fn recv(&mut self, timeout: Duration) -> Result<Option<Incoming>, String> {
        match self.rx.recv_timeout(timeout) {
            Ok(m) => Ok(Some(m)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Ok(Some(Incoming::Closed)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_brains() {
        assert!(loopback_addr("ws://127.0.0.1:8765/v1/session").is_ok());
        assert!(loopback_addr("ws://[::1]:8765/v1/session").is_ok());
        assert!(loopback_addr("ws://10.0.0.2:8765/v1/session").is_err());
        assert!(loopback_addr("ws://8.8.8.8:80/v1/session").is_err());
        assert!(loopback_addr("wss://127.0.0.1:8765/v1/session").is_err());
        assert!(loopback_addr("ws://127.0.0.1:8765/other").is_err());
        let with_credentials = format!("ws://user{}127.0.0.1:8765/v1/session", '@');
        assert!(loopback_addr(&with_credentials).is_err());
    }

    const TOKEN: &str = "5ec7e75ec7e75ec7e75ec7e75ec7e75ec7e75ec7e75ec7e75ec7e75ec7e70000";

    #[test]
    fn remote_brains_need_a_token_and_the_tailnet() {
        let msi = "ws://100.92.190.20:8767/v1/session";
        assert_eq!(remote_addr(msi, Some(TOKEN), false).unwrap().to_string(), "100.92.190.20:8767");
        assert!(remote_addr("ws://[fd7a:115c:a1e0::5]:8767/v1/session", Some(TOKEN), false).is_ok());
        assert!(remote_addr(msi, None, false).is_err());
        assert!(remote_addr(msi, Some(""), false).is_err());
        assert!(remote_addr(msi, None, true).is_err(), "allow_any still needs the token");
        let lan = "ws://192.168.1.20:8767/v1/session";
        assert!(remote_addr(lan, Some(TOKEN), false).is_err());
        assert!(remote_addr(lan, Some(TOKEN), true).is_ok());
        assert!(remote_addr("ws://100.128.0.1:8767/v1/session", Some(TOKEN), false).is_err());
        assert!(remote_addr("ws://127.0.0.1:8765/v1/session", None, false).is_ok());
        let creds = format!("ws://monster:{TOKEN}{}100.92.190.20:8767/v1/session", '@');
        let errors = [
            remote_addr(&creds, Some(TOKEN), false).unwrap_err(),
            remote_addr(msi, None, false).unwrap_err(),
            remote_addr(lan, Some(TOKEN), false).unwrap_err(),
            remote_addr("wss://100.92.190.20:8767/v1/session", Some(TOKEN), false).unwrap_err(),
            remote_addr("ws://100.92.190.20:8767/other", Some(TOKEN), false).unwrap_err(),
        ];
        for e in errors {
            assert!(!e.contains(TOKEN), "{e}");
        }
        assert!(errors_contain_no_token_on_connect());
    }

    fn errors_contain_no_token_on_connect() -> bool {
        // A refused connection (nothing listens on port 9 of a tailnet address
        // inside the timeout) must not echo the token either.
        let headers = [("Authorization", format!("Bearer {TOKEN}")), ("X-Freefall-Machine", "monster".into())];
        match WsTransport::connect_with("ws://127.0.0.1:9/v1/session", &headers, Duration::from_millis(200)) {
            Ok(_) => true,
            Err(e) => !e.contains(TOKEN),
        }
    }

    #[test]
    fn tailnet_ranges() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(is_tailnet(ip("100.64.0.1")) && is_tailnet(ip("100.127.255.255")) && is_tailnet(ip("100.114.221.34")));
        assert!(!is_tailnet(ip("100.63.255.255")) && !is_tailnet(ip("100.128.0.0")) && !is_tailnet(ip("10.0.0.1")));
        assert!(is_tailnet(ip("fd7a:115c:a1e0::1")) && !is_tailnet(ip("fd7a:115c:a1e1::1")));
        assert!(is_tailnet(ip("::ffff:100.92.190.20")));
    }

    #[test]
    fn a_401_is_reported_as_token_rejected_without_the_token() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            s.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            req
        });
        let headers = [("Authorization", format!("Bearer {TOKEN}")), ("X-Freefall-Machine", "monster".into())];
        let url = format!("ws://127.0.0.1:{port}/v1/session");
        let err = WsTransport::connect_with(&url, &headers, Duration::from_secs(2)).err().unwrap();
        assert_eq!(err, AUTH_REJECTED);
        let req = server.join().unwrap().to_ascii_lowercase();
        assert!(req.contains(&format!("authorization: bearer {TOKEN}")), "{req}");
        assert!(req.contains("x-freefall-machine: monster"), "{req}");
    }
}
