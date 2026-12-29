//! Pure-Rust, zero-unsafe RFC 6455 WebSocket client supporting both `ws://`
//! (over [`std::net::TcpStream`]) and `wss://` (reusing `ureq`'s `rustls`
//! connector with zero extra dependencies).
//!
//! Supports text and binary frames, mandatory client-to-server masking with
//! OS CSPRNG keys (`getrandom`), fragmented message reassembly, automatic
//! `Ping` -> `Pong` replies, and clean `Close` handshakes.
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use ureq::Agent;
use ureq::config::Config;
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::time::{Duration as UreqDuration, Instant as UreqInstant};
use ureq::unversioned::transport::{
    ConnectionDetails, Connector, NextTimeout, RustlsConnector, TcpConnector, Transport,
    TransportAdapter,
};
use url::Url;

/// RFC 6455 §1.3 globally unique identifier concatenated with `Sec-WebSocket-Key`.
const WS_ACCEPT_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// Maximum HTTP upgrade response header block accepted (16 KiB).
const MAX_HANDSHAKE_BYTES: usize = 16 * 1024;
/// Maximum single frame or reassembled message payload accepted (16 MiB).
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Default socket connect / handshake timeout.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Errors returned by the RFC 6455 WebSocket client.
#[derive(Debug, thiserror::Error)]
pub enum WsError {
    #[error("invalid WebSocket URL: {0}")]
    InvalidUrl(String),
    #[error("WebSocket connection failed: {0}")]
    Connect(String),
    #[error("WebSocket handshake rejected with HTTP {status}")]
    UpgradeRejected { status: u16, body: String },
    #[error("WebSocket protocol error: {0}")]
    Protocol(String),
    #[error("WebSocket closed ({code}): {reason}")]
    Closed { code: u16, reason: String },
    #[error("WebSocket I/O error: {0}")]
    Io(#[from] io::Error),
}

/// RFC 6455 frame opcode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opcode {
    Continuation = 0x0,
    Text = 0x1,
    Binary = 0x2,
    Close = 0x8,
    Ping = 0x9,
    Pong = 0xA,
}

impl Opcode {
    fn from_u8(byte: u8) -> Result<Self, WsError> {
        match byte & 0x0F {
            0x0 => Ok(Self::Continuation),
            0x1 => Ok(Self::Text),
            0x2 => Ok(Self::Binary),
            0x8 => Ok(Self::Close),
            0x9 => Ok(Self::Ping),
            0xA => Ok(Self::Pong),
            other => Err(WsError::Protocol(format!(
                "unsupported WebSocket opcode 0x{other:x}"
            ))),
        }
    }

    fn is_control(self) -> bool {
        matches!(self, Self::Close | Self::Ping | Self::Pong)
    }
}

/// One decoded WebSocket message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WsMessage {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close { code: u16, reason: String },
}

/// Endpoint role (determines RFC 6455 masking direction).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WsRole {
    /// Client masks all outbound frames and expects unmasked inbound frames.
    Client,
    /// Server expects masked inbound frames and sends unmasked outbound frames.
    Server,
}

/// Underlying stream: plain TCP (`ws://`) or `rustls` TLS via `ureq` (`wss://`).
///
/// Plain TCP streams stay in non-blocking mode with `SO_RCVTIMEO` / `SO_SNDTIMEO`
/// cleared and implement deadlines in user space. On Windows Winsock, a timed-out
/// `SO_RCVTIMEO` read leaves the TCP socket in an indeterminate state and causes
/// subsequent I/O to fail with `WSAECONNABORTED (10053)`.
enum WsStream {
    Plain {
        stream: TcpStream,
        read_timeout: Option<Duration>,
        write_timeout: Option<Duration>,
    },
    Tls {
        adapter: TransportAdapter<Box<dyn Transport>>,
        read_timeout: Option<Duration>,
        write_timeout: Option<Duration>,
    },
}

impl WsStream {
    fn plain(stream: TcpStream) -> Self {
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(None);
        let _ = stream.set_write_timeout(None);
        let _ = stream.set_nonblocking(true);
        Self::Plain {
            stream,
            read_timeout: None,
            write_timeout: None,
        }
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Plain { read_timeout, .. } => {
                *read_timeout = timeout;
                Ok(())
            }
            Self::Tls {
                adapter,
                read_timeout,
                write_timeout,
            } => {
                *read_timeout = timeout;
                apply_tls_timeouts(adapter, *read_timeout, *write_timeout);
                Ok(())
            }
        }
    }

    fn set_write_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Plain { write_timeout, .. } => {
                *write_timeout = timeout;
                Ok(())
            }
            Self::Tls {
                adapter,
                read_timeout,
                write_timeout,
            } => {
                *write_timeout = timeout;
                apply_tls_timeouts(adapter, *read_timeout, *write_timeout);
                Ok(())
            }
        }
    }

    fn shutdown(&mut self) {
        if let Self::Plain { stream, .. } = self {
            let _ = stream.flush();
            let _ = stream.shutdown(Shutdown::Write);
        }
    }
}

fn apply_tls_timeouts(
    adapter: &mut TransportAdapter<Box<dyn Transport>>,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
) {
    let next = NextTimeout {
        per_read: read_timeout.map(UreqDuration::from),
        per_write: write_timeout.map(UreqDuration::from),
        ..Default::default()
    };
    adapter.set_timeout(next);
}

impl Read for WsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain {
                stream,
                read_timeout,
                ..
            } => {
                let deadline = read_timeout.map(|t| Instant::now() + t);
                loop {
                    match stream.read(buf) {
                        Ok(n) => return Ok(n),
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            if let Some(dl) = deadline {
                                let now = Instant::now();
                                if now >= dl {
                                    return Err(io::Error::new(
                                        io::ErrorKind::TimedOut,
                                        "WebSocket read timed out",
                                    ));
                                }
                                std::thread::sleep((dl - now).min(Duration::from_millis(2)));
                            } else {
                                std::thread::sleep(Duration::from_millis(2));
                            }
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
            Self::Tls { adapter, .. } => adapter.read(buf),
        }
    }
}

impl Write for WsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain {
                stream,
                write_timeout,
                ..
            } => {
                let deadline = write_timeout.map(|t| Instant::now() + t);
                loop {
                    match stream.write(buf) {
                        Ok(n) => return Ok(n),
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            if let Some(dl) = deadline {
                                let now = Instant::now();
                                if now >= dl {
                                    return Err(io::Error::new(
                                        io::ErrorKind::TimedOut,
                                        "WebSocket write timed out",
                                    ));
                                }
                                std::thread::sleep((dl - now).min(Duration::from_millis(2)));
                            } else {
                                std::thread::sleep(Duration::from_millis(2));
                            }
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
            Self::Tls { adapter, .. } => adapter.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain {
                stream,
                write_timeout,
                ..
            } => {
                let deadline = write_timeout.map(|t| Instant::now() + t);
                loop {
                    match stream.flush() {
                        Ok(()) => return Ok(()),
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            if let Some(dl) = deadline {
                                let now = Instant::now();
                                if now >= dl {
                                    return Err(io::Error::new(
                                        io::ErrorKind::TimedOut,
                                        "WebSocket flush timed out",
                                    ));
                                }
                                std::thread::sleep((dl - now).min(Duration::from_millis(2)));
                            } else {
                                std::thread::sleep(Duration::from_millis(2));
                            }
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
            Self::Tls { adapter, .. } => adapter.flush(),
        }
    }
}

/// Capturing connector appended after `TcpConnector -> RustlsConnector` so
/// `ureq` performs DNS resolution, TCP connect, and full `rustls` TLS
/// certificate verification, then hands us the live TLS transport before any
/// HTTP request is written.
struct CaptureTlsConnector {
    slot: Arc<Mutex<Option<Box<dyn Transport>>>>,
}

impl fmt::Debug for CaptureTlsConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CaptureTlsConnector")
    }
}

impl<In: Transport> Connector<In> for CaptureTlsConnector {
    type Out = ();

    fn connect(
        &self,
        _details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        if let Some(transport) = chained {
            let mut guard = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
            *guard = Some(Box::new(transport));
        }
        Err(ureq::Error::Io(io::Error::other("ws_tls_captured")))
    }
}

/// Active RFC 6455 WebSocket connection.
pub struct WsConnection {
    stream: WsStream,
    role: WsRole,
    read_buf: VecDeque<u8>,
    closed: bool,
}

impl WsConnection {
    /// Connect to a `ws://` or `wss://` endpoint with optional extra HTTP
    /// upgrade headers (for example `Authorization: Bearer ...`).
    pub fn connect(
        ws_url: &str,
        extra_headers: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<Self, WsError> {
        let parsed = Url::parse(ws_url)
            .map_err(|e| WsError::InvalidUrl(format!("cannot parse URL: {e}")))?;
        let secure = match parsed.scheme() {
            "ws" => false,
            "wss" => true,
            other => {
                return Err(WsError::InvalidUrl(format!(
                    "expected ws:// or wss:// scheme, got {other}"
                )));
            }
        };
        let host = parsed
            .host_str()
            .ok_or_else(|| WsError::InvalidUrl("missing host".into()))?;
        let default_port = if secure { 443 } else { 80 };
        let port = parsed.port().unwrap_or(default_port);

        let mut stream = if secure {
            connect_tls(host, port, timeout)?
        } else {
            connect_plain(host, port, timeout)?
        };
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;

        let key = generate_ws_key()?;
        let expected_accept = compute_accept_key(&key);

        let mut target = parsed.path().to_owned();
        if target.is_empty() {
            target.push('/');
        }
        if let Some(query) = parsed.query() {
            target.push('?');
            target.push_str(query);
        }

        let host_header = if port == default_port {
            host.to_owned()
        } else if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };

        let mut req = format!(
            "GET {target} HTTP/1.1\r\n\
             Host: {host_header}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\n\
             Sec-WebSocket-Version: 13\r\n"
        );
        for (name, value) in extra_headers {
            if name.contains('\r')
                || name.contains('\n')
                || value.contains('\r')
                || value.contains('\n')
            {
                return Err(WsError::InvalidUrl(
                    "upgrade header contains invalid line break".into(),
                ));
            }
            req.push_str(name);
            req.push_str(": ");
            req.push_str(value);
            req.push_str("\r\n");
        }
        req.push_str("\r\n");

        stream.write_all(req.as_bytes())?;
        stream.flush()?;

        let (header_bytes, leftover) = read_http_header_block(&mut stream)?;
        verify_upgrade_response(&header_bytes, &expected_accept, &leftover, &mut stream)?;

        let mut read_buf = VecDeque::with_capacity(leftover.len());
        read_buf.extend(leftover);

        Ok(Self {
            stream,
            role: WsRole::Client,
            read_buf,
            closed: false,
        })
    }

    /// Wrap an already-upgraded plain TCP stream (used by the in-process test
    /// relay server).
    pub fn from_accepted_stream(stream: TcpStream, role: WsRole, leftover: Vec<u8>) -> Self {
        let mut read_buf = VecDeque::with_capacity(leftover.len());
        read_buf.extend(leftover);
        Self {
            stream: WsStream::plain(stream),
            role,
            read_buf,
            closed: false,
        }
    }

    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) -> Result<(), WsError> {
        self.stream.set_read_timeout(timeout)?;
        Ok(())
    }

    pub fn set_write_timeout(&mut self, timeout: Option<Duration>) -> Result<(), WsError> {
        self.stream.set_write_timeout(timeout)?;
        Ok(())
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Send a UTF-8 text message.
    pub fn send_text(&mut self, text: &str) -> Result<(), WsError> {
        self.send_frame(Opcode::Text, text.as_bytes(), true)
    }

    /// Send a binary message.
    pub fn send_binary(&mut self, data: &[u8]) -> Result<(), WsError> {
        self.send_frame(Opcode::Binary, data, true)
    }

    /// Send a Ping control frame (payload at most 125 bytes per RFC 6455 §5.5).
    pub fn send_ping(&mut self, payload: &[u8]) -> Result<(), WsError> {
        if payload.len() > 125 {
            return Err(WsError::Protocol(
                "control frame payload exceeds 125 bytes".into(),
            ));
        }
        self.send_frame(Opcode::Ping, payload, true)
    }

    /// Send a Pong control frame.
    pub fn send_pong(&mut self, payload: &[u8]) -> Result<(), WsError> {
        if payload.len() > 125 {
            return Err(WsError::Protocol(
                "control frame payload exceeds 125 bytes".into(),
            ));
        }
        self.send_frame(Opcode::Pong, payload, true)
    }

    /// Send a Close control frame with a status code (e.g. `1000` normal) and
    /// optional UTF-8 reason.
    pub fn send_close(&mut self, code: u16, reason: &str) -> Result<(), WsError> {
        let mut payload = Vec::with_capacity(2 + reason.len().min(123));
        payload.extend_from_slice(&code.to_be_bytes());
        let mut end = reason.len().min(123);
        while end > 0 && !reason.is_char_boundary(end) {
            end -= 1;
        }
        payload.extend_from_slice(&reason.as_bytes()[..end]);
        let res = self.send_frame(Opcode::Close, &payload, true);
        self.closed = true;
        res
    }

    /// Shut down the underlying connection.
    pub fn close(mut self) {
        if !self.closed {
            let _ = self.send_close(1000, "normal closure");
        }
        self.stream.shutdown();
    }

    /// Read the next complete WebSocket message, reassembling fragmented data
    /// frames and automatically replying `Pong` to incoming `Ping` frames.
    pub fn read_message(&mut self) -> Result<WsMessage, WsError> {
        let mut fragmented_kind: Option<Opcode> = None;
        let mut assembled = Vec::new();

        loop {
            let (fin, opcode, payload) = self.read_raw_frame()?;
            if opcode.is_control() {
                if !fin {
                    return Err(WsError::Protocol(
                        "fragmented control frame is forbidden by RFC 6455".into(),
                    ));
                }
                if payload.len() > 125 {
                    return Err(WsError::Protocol(
                        "control frame payload exceeds 125 bytes".into(),
                    ));
                }
                match opcode {
                    Opcode::Ping => {
                        let _ = self.send_pong(&payload);
                        if fragmented_kind.is_none() {
                            return Ok(WsMessage::Ping(payload));
                        }
                    }
                    Opcode::Pong => {
                        if fragmented_kind.is_none() {
                            return Ok(WsMessage::Pong(payload));
                        }
                    }
                    Opcode::Close => {
                        let (code, reason) = decode_close_payload(&payload);
                        if !self.closed {
                            let _ = self.send_close(code, &reason);
                        }
                        self.closed = true;
                        return Ok(WsMessage::Close { code, reason });
                    }
                    _ => {}
                }
                continue;
            }

            match (fragmented_kind, opcode) {
                (None, Opcode::Text | Opcode::Binary) => {
                    if fin {
                        return finish_data_message(opcode, payload);
                    }
                    fragmented_kind = Some(opcode);
                    assembled = payload;
                }
                (Some(kind), Opcode::Continuation) => {
                    if assembled.len().saturating_add(payload.len()) > MAX_FRAME_BYTES {
                        return Err(WsError::Protocol(
                            "reassembled WebSocket message exceeds size limit".into(),
                        ));
                    }
                    assembled.extend_from_slice(&payload);
                    if fin {
                        return finish_data_message(kind, assembled);
                    }
                }
                (None, Opcode::Continuation) => {
                    return Err(WsError::Protocol(
                        "unexpected continuation frame without initial data frame".into(),
                    ));
                }
                (Some(_), Opcode::Text | Opcode::Binary) => {
                    return Err(WsError::Protocol(
                        "interleaved data frame during fragmented message".into(),
                    ));
                }
                _ => {}
            }
        }
    }

    /// Non-blocking / timeout-aware read: returns `Ok(None)` if the read
    /// timed out or would block with no frame start available.
    pub fn try_read_message(&mut self) -> Result<Option<WsMessage>, WsError> {
        match self.read_message() {
            Ok(msg) => Ok(Some(msg)),
            Err(WsError::Io(ref e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Ok(None)
            }
            Err(other) => Err(other),
        }
    }

    fn send_frame(&mut self, opcode: Opcode, payload: &[u8], fin: bool) -> Result<(), WsError> {
        if payload.len() > MAX_FRAME_BYTES {
            return Err(WsError::Protocol(
                "outbound WebSocket frame exceeds size limit".into(),
            ));
        }
        let mask_outbound = self.role == WsRole::Client;
        let mut header = Vec::with_capacity(14);
        let first_byte = (if fin { 0x80 } else { 0x00 }) | (opcode as u8);
        header.push(first_byte);

        let mask_bit = if mask_outbound { 0x80u8 } else { 0x00u8 };
        let len = payload.len();
        if len <= 125 {
            header.push(mask_bit | (len as u8));
        } else if len <= 65_535 {
            header.push(mask_bit | 126);
            header.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            header.push(mask_bit | 127);
            header.extend_from_slice(&(len as u64).to_be_bytes());
        }

        if mask_outbound {
            let mut mask_key = [0u8; 4];
            getrandom::fill(&mut mask_key)
                .map_err(|e| WsError::Protocol(format!("entropy unavailable for mask key: {e}")))?;
            header.extend_from_slice(&mask_key);
            let mut masked = payload.to_vec();
            apply_mask(&mut masked, mask_key);
            self.stream.write_all(&header)?;
            if !masked.is_empty() {
                self.stream.write_all(&masked)?;
            }
        } else {
            self.stream.write_all(&header)?;
            if !payload.is_empty() {
                self.stream.write_all(payload)?;
            }
        }
        self.stream.flush()?;
        Ok(())
    }

    fn read_raw_frame(&mut self) -> Result<(bool, Opcode, Vec<u8>), WsError> {
        // Never drain bytes from `self.read_buf` until the entire WebSocket
        // frame has arrived, so a `TimedOut` / `WouldBlock` poll never leaves
        // a partial frame mid-stream and desynchronizes subsequent reads.
        self.ensure_buffered(2)?;
        let b0 = self.read_buf[0];
        let b1 = self.read_buf[1];
        let fin = (b0 & 0x80) != 0;
        let rsv = b0 & 0x70;
        if rsv != 0 {
            return Err(WsError::Protocol(
                "non-zero reserved WebSocket frame bits without negotiated extension".into(),
            ));
        }
        let opcode = Opcode::from_u8(b0)?;
        let masked = (b1 & 0x80) != 0;
        match self.role {
            WsRole::Client if masked => {
                return Err(WsError::Protocol(
                    "server sent a masked WebSocket frame (forbidden by RFC 6455)".into(),
                ));
            }
            WsRole::Server if !masked => {
                return Err(WsError::Protocol(
                    "client sent an unmasked WebSocket frame (forbidden by RFC 6455)".into(),
                ));
            }
            _ => {}
        }

        let len_code = b1 & 0x7F;
        let (header_len, payload_len): (usize, usize) = match len_code {
            0..=125 => (2, usize::from(len_code)),
            126 => {
                self.ensure_buffered(4)?;
                let len16 = u16::from_be_bytes([self.read_buf[2], self.read_buf[3]]);
                (4, usize::from(len16))
            }
            _ => {
                self.ensure_buffered(10)?;
                let mut ext = [0u8; 8];
                for (i, byte) in ext.iter_mut().enumerate() {
                    *byte = self.read_buf[2 + i];
                }
                let len64 = u64::from_be_bytes(ext);
                if (len64 >> 63) != 0 {
                    return Err(WsError::Protocol(
                        "64-bit WebSocket frame length has most-significant bit set".into(),
                    ));
                }
                let len = usize::try_from(len64).map_err(|_| {
                    WsError::Protocol("WebSocket frame length exceeds platform usize".into())
                })?;
                (10, len)
            }
        };

        if payload_len > MAX_FRAME_BYTES {
            return Err(WsError::Protocol(format!(
                "inbound WebSocket frame ({payload_len} bytes) exceeds limit ({MAX_FRAME_BYTES})"
            )));
        }

        let mask_len = if masked { 4 } else { 0 };
        let total_len = header_len + mask_len + payload_len;
        self.ensure_buffered(total_len)?;

        // Complete frame is buffered — drain atomically.
        self.read_buf.drain(..header_len);
        let mask_key = if masked {
            let mut key = [0u8; 4];
            for byte in &mut key {
                if let Some(b) = self.read_buf.pop_front() {
                    *byte = b;
                }
            }
            Some(key)
        } else {
            None
        };

        let mut payload = vec![0u8; payload_len];
        for byte in &mut payload {
            if let Some(b) = self.read_buf.pop_front() {
                *byte = b;
            }
        }
        if let Some(key) = mask_key {
            apply_mask(&mut payload, key);
        }

        Ok((fin, opcode, payload))
    }

    fn ensure_buffered(&mut self, needed: usize) -> Result<(), WsError> {
        let mut scratch = [0u8; 4096];
        while self.read_buf.len() < needed {
            let n = self.stream.read(&mut scratch)?;
            if n == 0 {
                return Err(WsError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "WebSocket connection closed by peer",
                )));
            }
            self.read_buf.extend(&scratch[..n]);
        }
        Ok(())
    }
}

fn finish_data_message(opcode: Opcode, payload: Vec<u8>) -> Result<WsMessage, WsError> {
    match opcode {
        Opcode::Text => {
            let text = String::from_utf8(payload)
                .map_err(|_| WsError::Protocol("WebSocket text frame is not valid UTF-8".into()))?;
            Ok(WsMessage::Text(text))
        }
        Opcode::Binary => Ok(WsMessage::Binary(payload)),
        _ => Err(WsError::Protocol(
            "invalid data opcode while finishing message".into(),
        )),
    }
}

fn decode_close_payload(payload: &[u8]) -> (u16, String) {
    if payload.len() >= 2 {
        let code = u16::from_be_bytes([payload[0], payload[1]]);
        let reason = String::from_utf8_lossy(&payload[2..]).into_owned();
        (code, reason)
    } else {
        (1005, String::new())
    }
}

fn apply_mask(data: &mut [u8], mask_key: [u8; 4]) {
    for (i, byte) in data.iter_mut().enumerate() {
        *byte ^= mask_key[i & 3];
    }
}

fn connect_plain(host: &str, port: u16, timeout: Duration) -> Result<WsStream, WsError> {
    let addrs: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|e| WsError::Connect(format!("could not resolve {host}:{port}: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err(WsError::Connect(format!(
            "no addresses resolved for {host}:{port}"
        )));
    }
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => {
                return Ok(WsStream::plain(stream));
            }
            Err(err) => last_err = Some(err),
        }
    }
    let detail = last_err
        .map(|e| e.to_string())
        .unwrap_or_else(|| "connection refused".into());
    Err(WsError::Connect(format!(
        "could not connect to {host}:{port}: {detail}"
    )))
}

fn connect_tls(host: &str, port: u16, timeout: Duration) -> Result<WsStream, WsError> {
    let slot: Arc<Mutex<Option<Box<dyn Transport>>>> = Arc::new(Mutex::new(None));
    let capture = CaptureTlsConnector {
        slot: Arc::clone(&slot),
    };
    let connector =
        ().chain(TcpConnector::default())
            .chain(RustlsConnector::default())
            .chain(capture);

    let config = Config::builder()
        .timeout_connect(Some(timeout))
        .timeout_per_read(Some(timeout))
        .timeout_per_write(Some(timeout))
        .max_redirects(0)
        .build();
    let agent = Agent::with_parts(config, connector, DefaultResolver::default());

    let host_part = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let probe_url = format!("https://{host_part}:{port}/");
    let call_res = agent.get(&probe_url).call();

    let captured = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(transport) = captured {
        let mut adapter = TransportAdapter::new(transport, Arc::new(UreqInstant::now));
        apply_tls_timeouts(&mut adapter, Some(timeout), Some(timeout));
        return Ok(WsStream::Tls {
            adapter,
            read_timeout: Some(timeout),
            write_timeout: Some(timeout),
        });
    }

    match call_res {
        Err(err) => Err(WsError::Connect(format!(
            "TLS connection to {host}:{port} failed: {err}"
        ))),
        Ok(_) => Err(WsError::Connect(format!(
            "TLS transport capture did not trigger for {host}:{port}"
        ))),
    }
}

fn generate_ws_key() -> Result<String, WsError> {
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce)
        .map_err(|e| WsError::Protocol(format!("entropy unavailable for handshake key: {e}")))?;
    Ok(BASE64.encode(nonce))
}

/// Compute RFC 6455 §1.3 `Sec-WebSocket-Accept` from `Sec-WebSocket-Key`.
pub fn compute_accept_key(client_key: &str) -> String {
    let mut input = Vec::with_capacity(client_key.len() + WS_ACCEPT_GUID.len());
    input.extend_from_slice(client_key.trim().as_bytes());
    input.extend_from_slice(WS_ACCEPT_GUID.as_bytes());
    let digest = sha1(&input);
    BASE64.encode(digest)
}

fn read_http_header_block(stream: &mut WsStream) -> Result<(Vec<u8>, Vec<u8>), WsError> {
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(pos) = find_header_end(&buf) {
            let leftover = buf.split_off(pos + 4);
            return Ok((buf, leftover));
        }
        if buf.len() >= MAX_HANDSHAKE_BYTES {
            return Err(WsError::Protocol(
                "WebSocket handshake headers exceeded size limit".into(),
            ));
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(WsError::Protocol(
                "connection closed before WebSocket handshake completed".into(),
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn verify_upgrade_response(
    header_bytes: &[u8],
    expected_accept: &str,
    leftover: &[u8],
    stream: &mut WsStream,
) -> Result<(), WsError> {
    let text = std::str::from_utf8(header_bytes)
        .map_err(|_| WsError::Protocol("non-UTF-8 WebSocket handshake response".into()))?;
    let mut lines = text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| WsError::Protocol("empty WebSocket handshake response".into()))?;
    let mut parts = status_line.split_whitespace();
    let _http_ver = parts.next();
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| WsError::Protocol("malformed HTTP status line in WS handshake".into()))?;

    let mut upgrade_ok = false;
    let mut connection_ok = false;
    let mut accept_value: Option<String> = None;
    let mut content_length: usize = 0;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, val)) = line.split_once(':') {
            let key = name.trim().to_ascii_lowercase();
            let val = val.trim();
            match key.as_str() {
                "upgrade" => {
                    if val.eq_ignore_ascii_case("websocket") {
                        upgrade_ok = true;
                    }
                }
                "connection" => {
                    if val
                        .split(',')
                        .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
                    {
                        connection_ok = true;
                    }
                }
                "sec-websocket-accept" => {
                    accept_value = Some(val.to_owned());
                }
                "content-length" => {
                    content_length = val.parse().unwrap_or(0).min(64 * 1024);
                }
                _ => {}
            }
        }
    }

    if status != 101 {
        let mut body_bytes = leftover.to_vec();
        if content_length > body_bytes.len() {
            let mut rem = vec![0u8; content_length - body_bytes.len()];
            let _ = stream.read_exact(&mut rem);
            body_bytes.extend_from_slice(&rem);
        }
        let body = String::from_utf8_lossy(&body_bytes).into_owned();
        return Err(WsError::UpgradeRejected { status, body });
    }

    if !upgrade_ok {
        return Err(WsError::Protocol(
            "missing Upgrade: websocket header in 101 response".into(),
        ));
    }
    if !connection_ok {
        return Err(WsError::Protocol(
            "missing Connection: Upgrade header in 101 response".into(),
        ));
    }
    if accept_value.as_deref() != Some(expected_accept) {
        return Err(WsError::Protocol(
            "Sec-WebSocket-Accept header did not match expected key digest".into(),
        ));
    }
    Ok(())
}

/// Pure-Rust FIPS 180-4 SHA-1 used exclusively for RFC 6455 §1.3
/// `Sec-WebSocket-Accept` handshake verification.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0x00);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (chunk, word) in out.chunks_exact_mut(4).zip(h) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn rfc6455_accept_key_matches_official_vector() {
        assert_eq!(
            compute_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn ws_handshake_frames_ping_pong_and_large_binary_roundtrip()
    -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;

        let server = std::thread::spawn(move || -> Result<(), WsError> {
            let (mut sock, _) = listener.accept()?;
            sock.set_read_timeout(Some(Duration::from_secs(5)))?;
            sock.set_write_timeout(Some(Duration::from_secs(5)))?;
            let mut req_buf = Vec::new();
            let mut tmp = [0u8; 1024];
            let leftover = loop {
                let n = sock.read(&mut tmp)?;
                req_buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = find_header_end(&req_buf) {
                    break req_buf.split_off(pos + 4);
                }
            };
            let req_text = String::from_utf8_lossy(&req_buf);
            let mut key = String::new();
            for line in req_text.split("\r\n") {
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("sec-websocket-key")
                {
                    key = v.trim().to_owned();
                }
            }
            let accept = compute_accept_key(&key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            sock.write_all(resp.as_bytes())?;
            sock.flush()?;

            let mut conn = WsConnection::from_accepted_stream(sock, WsRole::Server, leftover);
            // Echo text message
            let m1 = conn.read_message()?;
            if let WsMessage::Text(t) = m1 {
                conn.send_text(&format!("echo:{t}"))?;
            }
            // Send ping, expect pong back
            conn.send_ping(b"hi")?;
            let pong = conn.read_message()?;
            if pong != WsMessage::Pong(b"hi".to_vec()) {
                return Err(WsError::Protocol("expected pong".into()));
            }
            // Echo 70 KiB binary payload (tests 64-bit extended length framing)
            let m2 = conn.read_message()?;
            if let WsMessage::Binary(b) = m2 {
                conn.send_binary(&b)?;
            }
            // Expect close
            let _ = conn.read_message()?;
            Ok(())
        });

        let url = format!("ws://{addr}/v1/projects/acme/board/collab/ws");
        let mut client = WsConnection::connect(
            &url,
            &[("Authorization", "Bearer test-token")],
            Duration::from_secs(5),
        )?;

        client.send_text("hello collab")?;
        assert_eq!(
            client.read_message()?,
            WsMessage::Text("echo:hello collab".into())
        );

        // Server sent Ping; client auto-replies Pong and surfaces Ping.
        assert_eq!(client.read_message()?, WsMessage::Ping(b"hi".to_vec()));

        let large: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
        client.send_binary(&large)?;
        assert_eq!(client.read_message()?, WsMessage::Binary(large));

        client.send_close(1000, "done")?;
        let server_res = server
            .join()
            .map_err(|_| io::Error::other("server thread panicked"))?;
        server_res?;
        Ok(())
    }
}
