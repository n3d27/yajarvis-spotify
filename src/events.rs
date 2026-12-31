//! События Soloist по его WebSocket: о смене состояния узнаём сразу и без опроса.
//! `soloist ctl trace` не подходит: в канал он пишет с буфером, и событие приходит вместе со следующим.

use crate::soloist::{Op, SpotState, parse_state};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

const OPEN_WAIT: Duration = Duration::from_secs(5);
/// Обычно Soloist выполняет команду за 0,1–0,3 с.
const COMMAND_WAIT: Duration = Duration::from_secs(1);
/// Длиннее бывает только мусор: очередь занимает около 10 КБ.
const MAX_EVENT: usize = 1 << 20;

pub struct Events {
    stream: BufReader<TcpStream>,
}

impl Events {
    /// Подключиться. `None` — Soloist не запущен.
    pub async fn open(addr: &str) -> Option<Events> {
        tokio::time::timeout(OPEN_WAIT, Self::handshake(addr)).await.ok()?
    }

    async fn handshake(addr: &str) -> Option<Events> {
        let mut stream = BufReader::new(TcpStream::connect(addr).await.ok()?);
        // Ключ нужен только протоколу: соединение своё, внутри колонки.
        let hello = format!(
            "GET / HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: c3BvdGlmeS1wbHVnaW4tMQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(hello.as_bytes()).await.ok()?;
        let mut line = String::new();
        stream.read_line(&mut line).await.ok()?;
        if line.split(' ').nth(1) != Some("101") {
            return None;
        }
        while line != "\r\n" {
            line.clear();
            if stream.read_line(&mut line).await.ok()? == 0 {
                return None;
            }
        }
        Some(Events { stream })
    }

    /// Дождаться, когда Soloist заиграет. `None` — соединение закрылось.
    pub async fn playing(&mut self) -> Option<SpotState> {
        loop {
            let text = self.message().await?;
            if back_here(&text) {
                // Музыку вернули с другого устройства. Для Soloist она и так играла: состояние он сам не пришлёт.
                self.send("get_state").await?;
            }
            if let Some(sp) = parse(&text).filter(|sp| sp.status == "playing" && !sp.elsewhere) {
                return Some(sp);
            }
        }
    }

    async fn send(&mut self, command: &str) -> Option<()> {
        self.send_json(&json!({"type": "command", "command": command})).await
    }

    async fn send_json(&mut self, payload: &Value) -> Option<()> {
        let text = payload.to_string();
        let bytes = text.as_bytes();
        // Маска обязательна, нулевая данных не меняет.
        let mut frame = Vec::with_capacity(bytes.len() + 8);
        frame.push(0x81);
        if bytes.len() < 126 {
            frame.push(0x80 | bytes.len() as u8);
        } else if bytes.len() <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
        } else {
            return None;
        }
        frame.extend_from_slice(&[0, 0, 0, 0]);
        frame.extend_from_slice(bytes);
        self.stream.write_all(&frame).await.ok()
    }

    /// Одно сообщение целиком: длинные Soloist делит на части.
    async fn message(&mut self) -> Option<Vec<u8>> {
        let mut text = Vec::new();
        loop {
            let (first, second) = (self.stream.read_u8().await.ok()?, self.stream.read_u8().await.ok()?);
            let len = match second & 0x7f {
                126 => self.stream.read_u16().await.ok()? as usize,
                127 => usize::try_from(self.stream.read_u64().await.ok()?).ok()?,
                n => n as usize,
            };
            // Сервер кадры не маскирует.
            if second & 0x80 != 0 || text.len().saturating_add(len) > MAX_EVENT {
                return None;
            }
            let mut part = vec![0; len];
            self.stream.read_exact(&mut part).await.ok()?;
            match first & 0x0f {
                0x0..=0x2 => text.append(&mut part),
                0x8 => return None,
                0x9 => {
                    // Ответ на ping: маска обязательна, нулевая данных не меняет.
                    let mut pong = vec![0x8a, 0x80 | len as u8, 0, 0, 0, 0];
                    pong.append(&mut part);
                    self.stream.write_all(&pong).await.ok()?;
                    continue;
                }
                _ => continue,
            }
            if first & 0x80 != 0 {
                return Some(text);
            }
        }
    }
}

/// Выполнить команду сразу. `control.sh` ради неё запускает десяток процессов: это 0,4–0,9 с, а под
/// нагрузкой больше секунды. `None` — команда не для этого пути или не вышло: нужен `control.sh`.
/// Ответ на паузу значит, что динамик свободен: Soloist закрывает его вместе с событием `paused`.
pub async fn command(addr: &str, op: &Op) -> Option<()> {
    let (name, payload) = match op {
        Op::Pause => ("pause", json!({"type": "command", "command": "pause"})),
        Op::Resume => ("play", json!({"type": "command", "command": "play"})),
        Op::Next => ("skip_next", json!({"type": "command", "command": "skip_next"})),
        Op::Seek(ms) => ("seek", json!({"type": "command", "command": "seek", "position_ms": ms})),
        _ => return None,
    };
    let mut sent = false;
    match tokio::time::timeout(COMMAND_WAIT, dispatch(addr, name, &payload, &mut sent)).await {
        Ok(done) => done,
        // Ответ опоздал, но трек, скорее всего, уже сменился: повтор перескочил бы ещё один.
        Err(_) => (sent && *op == Op::Next).then_some(()),
    }
}

async fn dispatch(addr: &str, name: &str, payload: &Value, sent: &mut bool) -> Option<()> {
    let mut ws = Events::handshake(addr).await?;
    let (mut accepted, mut sounding) = (false, false);
    loop {
        let v: Value = serde_json::from_slice(&ws.message().await?).ok()?;
        match v["type"].as_str()? {
            kind @ ("playback_state" | "playback_changed") => {
                sounding = matches!(v["status"].as_str(), Some("playing" | "buffering"));
                // Первое состояние Soloist присылает сам. Играет другое устройство — его команда не для нас.
                if kind == "playback_state" && !*sent {
                    if v["is_active"] == false {
                        return None;
                    }
                    ws.send_json(payload).await?;
                    *sent = true;
                }
            }
            "command_result" => accepted |= v["command"] == name,
            "error" => return None,
            _ => {}
        }
        if accepted && !(name == "pause" && sounding) {
            return Some(());
        }
    }
}

/// Колонка снова стала активным устройством Spotify.
fn back_here(text: &[u8]) -> bool {
    text.len() < 1024
        && serde_json::from_slice::<Value>(text).is_ok_and(|v| v["type"] == "device_changed" && v["is_active"] == true)
}

/// Состояние целиком несёт только `playback_state`.
fn parse(text: &[u8]) -> Option<SpotState> {
    let text = std::str::from_utf8(text).ok()?;
    // Очередь приходит часто и весит в разы больше: её не разбираем.
    if !text.contains("\"playback_state\"") {
        return None;
    }
    let v: Value = serde_json::from_str(text).ok()?;
    if v["type"] == "playback_state" { parse_state(&v) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    async fn send_server_text(stream: &mut TcpStream, text: &str) {
        let bytes = text.as_bytes();
        let mut frame = vec![0x81, bytes.len() as u8];
        frame.extend_from_slice(bytes);
        stream.write_all(&frame).await.unwrap();
    }

    #[tokio::test]
    async fn direct_ws_seek_sends_position_ms_and_waits_for_command_result() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(sock);
            let mut line = String::new();
            loop {
                line.clear();
                reader.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            let mut sock = reader.into_inner();
            sock.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n")
                .await
                .unwrap();
            send_server_text(&mut sock, r#"{"type":"playback_state","status":"playing","is_active":true}"#).await;

            let mut hdr = [0u8; 2];
            sock.read_exact(&mut hdr).await.unwrap();
            assert_eq!(hdr[0], 0x81);
            assert_ne!(hdr[1] & 0x80, 0);
            let len = match hdr[1] & 0x7f {
                126 => {
                    let mut ext = [0u8; 2];
                    sock.read_exact(&mut ext).await.unwrap();
                    u16::from_be_bytes(ext) as usize
                }
                n => n as usize,
            };
            let mut mask = [0u8; 4];
            sock.read_exact(&mut mask).await.unwrap();
            let mut body = vec![0u8; len];
            sock.read_exact(&mut body).await.unwrap();
            for (i, b) in body.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
            let received: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(received, json!({"type": "command", "command": "seek", "position_ms": 42500}));
            send_server_text(&mut sock, r#"{"type":"command_result","command":"seek"}"#).await;
        });

        assert_eq!(command(&addr, &Op::Seek(42_500)).await, Some(()));
        server.await.unwrap();
    }
}
