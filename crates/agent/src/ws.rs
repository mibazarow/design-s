//! A tiny blocking WebSocket client for Chrome DevTools Protocol on `ws://127.0.0.1`.
//!
//! CDP is local and clear-text, so a full WebSocket library (with TLS and async) would be more
//! machinery than the job needs. This speaks the client side of RFC 6455: the HTTP upgrade, masked
//! text frames, ping/pong and fragments.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use base64::Engine as _;

pub struct WebSocket {
    stream: TcpStream,
}

impl WebSocket {
    pub fn connect(url: &str) -> Result<Self, String> {
        let parsed = url::Url::parse(url).map_err(|e| format!("bad CDP URL: {e}"))?;
        if parsed.scheme() != "ws" {
            return Err(format!("CDP URL must be ws://, got {}", parsed.scheme()));
        }
        let host = parsed.host_str().ok_or("CDP URL has no host")?;
        let port = parsed.port_or_known_default().ok_or("CDP URL has no port")?;
        let mut stream = TcpStream::connect((host, port)).map_err(|e| format!("CDP connect: {e}"))?;
        stream.set_read_timeout(Some(Duration::from_secs(30))).ok();
        stream.set_write_timeout(Some(Duration::from_secs(30))).ok();
        let key = base64::engine::general_purpose::STANDARD.encode(handshake_key());
        let path = if parsed.path().is_empty() { "/" } else { parsed.path() };
        let path = match parsed.query() {
            Some(query) => format!("{path}?{query}"),
            None => path.to_string(),
        };
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\nOrigin: http://127.0.0.1\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).map_err(|e| format!("CDP upgrade write: {e}"))?;
        let mut header = Vec::new();
        let mut byte = [0u8; 1];
        while !header.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).map_err(|e| format!("CDP upgrade read: {e}"))?;
            header.push(byte[0]);
            if header.len() > 16 * 1024 {
                return Err("CDP upgrade header is too long".into());
            }
        }
        let text = String::from_utf8_lossy(&header);
        if !text.starts_with("HTTP/1.1 101") {
            return Err(format!("CDP upgrade refused: {}", text.lines().next().unwrap_or_default()));
        }
        Ok(Self { stream })
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send_frame(0x1, text.as_bytes())
    }

    pub fn read_text(&mut self) -> Result<String, String> {
        let mut message = Vec::new();
        loop {
            let (fin, opcode, payload) = self.read_frame()?;
            match opcode {
                0x1 | 0x0 => {
                    message.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(message).map_err(|_| "CDP sent invalid UTF-8".into());
                    }
                }
                0x8 => return Err("CDP closed the socket".into()),
                0x9 => self.send_frame(0xA, &payload)?,
                0xA => {}
                _ => {}
            }
        }
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | opcode);
        let mask = [0x5a, 0xa5, 0x3c, 0xc3];
        match payload.len() {
            n @ 0..=125 => frame.push(0x80 | n as u8),
            n @ 126..=65_535 => {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                frame.push(0x80 | 127);
                frame.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        self.stream.write_all(&frame).map_err(|e| format!("CDP send: {e}"))
    }

    fn read_frame(&mut self) -> Result<(bool, u8, Vec<u8>), String> {
        let mut head = [0u8; 2];
        self.stream.read_exact(&mut head).map_err(|e| format!("CDP read: {e}"))?;
        let fin = head[0] & 0x80 != 0;
        let opcode = head[0] & 0x0f;
        let masked = head[1] & 0x80 != 0;
        let mut len = u64::from(head[1] & 0x7f);
        if len == 126 {
            let mut extended = [0u8; 2];
            self.stream.read_exact(&mut extended).map_err(|e| format!("CDP length: {e}"))?;
            len = u64::from(u16::from_be_bytes(extended));
        } else if len == 127 {
            let mut extended = [0u8; 8];
            self.stream.read_exact(&mut extended).map_err(|e| format!("CDP length: {e}"))?;
            len = u64::from_be_bytes(extended);
        }
        if len > 64 * 1024 * 1024 {
            return Err(format!("CDP frame is too large: {len} bytes"));
        }
        let mut mask = [0u8; 4];
        if masked {
            self.stream.read_exact(&mut mask).map_err(|e| format!("CDP mask: {e}"))?;
        }
        let mut payload = vec![0u8; len as usize];
        self.stream.read_exact(&mut payload).map_err(|e| format!("CDP payload: {e}"))?;
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
        }
        Ok((fin, opcode, payload))
    }
}

fn handshake_key() -> [u8; 16] {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let mut key = [0u8; 16];
    key[..8].copy_from_slice(&nanos.to_le_bytes()[..8]);
    key[8..12].copy_from_slice(&std::process::id().to_le_bytes());
    key[12..].copy_from_slice(&(nanos as u32).to_le_bytes());
    key
}
