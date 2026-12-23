//! Звук Soloist через плагин, как у YouTube: Soloist играет в ALSA loopback, плагин забирает
//! звук 32-битным `arecord`, умножает сэмплы на громкость от ядра и отдаёт их системному
//! `aplay` в общий микшер.
//!
//! Зачем: Soloist 64-битный со своей `libasound`, а `aplay` Джарвиса 32-битный. Их структуры
//! общей памяти `dmix` разные, поэтому напрямую они в один микшер не помещаются: кто первым
//! открыл звук, тот и владеет динамиком. Через ретранслятор в микшер ходит только 32-битный `aplay`.
//! Loopback, а не FIFO: у loopback свой таймер, Soloist пишет в реальном темпе и никогда не ждёт
//! плагин. С FIFO главный поток Soloist минутами стоял в `write` и не отвечал на команды.

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Громкость в тишине, как у YouTube.
pub const NORMAL: f32 = 0.95;
/// 20 мс S16_LE 48 кГц стерео.
const CHUNK: usize = 3840;
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);
/// Конфиг ALSA, которым Soloist направлен в loopback (см. README: настройка Soloist).
pub const SOLOIST_CONF: &str = "jarvis-alsa.conf";

const FORMAT: [&str; 8] = ["-t", "raw", "-f", "S16_LE", "-r", "48000", "-c", "2"];

fn tool(name: &str) -> String {
    let full = format!("/usr/bin/{name}");
    if Path::new(&full).exists() { full } else { name.to_string() }
}

/// Вывод в общий микшер, как у YouTube.
pub fn aplay_command() -> Vec<String> {
    let mut v = vec![tool("aplay"), "-q".into(), "-D".into(), "default".into()];
    v.extend(FORMAT.iter().map(|s| s.to_string()));
    v
}

/// Вход: вторая сторона loopback, в первую играет Soloist.
pub fn capture_command() -> Vec<String> {
    let mut v = vec![tool("arecord"), "-q".into(), "-D".into(), "hw:Loopback,1,0".into()];
    v.extend(FORMAT.iter().map(|s| s.to_string()));
    v
}

/// Включён ли ретранслятор на этой колонке: Soloist настроен играть в loopback.
/// Саму петлю загружает start.sh Soloist, иногда позже плагина (после перезагрузки):
/// arecord до тех пор не открывается, и цикл в `spawn` пробует снова раз в секунду.
pub fn available(soloist_dir: &Path) -> bool {
    std::fs::read_to_string(soloist_dir.join(SOLOIST_CONF)).is_ok_and(|c| c.contains("Loopback"))
}

/// Целевая громкость, которую задаёт ядро через `volume`.
#[derive(Clone)]
pub struct Volume(Arc<AtomicU32>);

impl Default for Volume {
    fn default() -> Self {
        Volume(Arc::new(AtomicU32::new(NORMAL.to_bits())))
    }
}

impl Volume {
    pub fn set(&self, v: f32) {
        self.0.store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }
    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
}

/// Шаг громкости за кусок (20 мс): тише — плавно, но быстро (~0,2 с), громче — на 10% разницы.
pub fn next_gain(gain: f32, target: f32) -> f32 {
    if (target - gain).abs() < 0.005 {
        return target;
    }
    gain + (target - gain) * if target < gain { 0.35 } else { 0.1 }
}

/// Умножает сэмплы S16_LE на `gain`. Длина — чётная.
pub fn scale(buf: &mut [u8], gain: f32) {
    for b in buf.chunks_exact_mut(2) {
        let s = i16::from_le_bytes([b[0], b[1]]) as f32;
        let v = (s * gain).round().clamp(-32767.0, 32767.0) as i16;
        b.copy_from_slice(&v.to_le_bytes());
    }
}

/// Тишина дольше этого — Soloist на паузе: отпускаем aplay, как YouTube на паузе.
pub const IDLE: Duration = Duration::from_millis(1500);

/// Есть ли в куске звук (loopback без Soloist отдаёт нули).
pub fn audible(buf: &[u8]) -> bool {
    buf.iter().any(|&b| b != 0)
}

/// Бесконечный цикл: держит `arecord` на loopback, при звуке открывает `aplay`, после тишины
/// отпускает его. Упавший `arecord` перезапускается.
pub fn spawn(capture: Vec<String>, volume: Volume, aplay: Vec<String>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if let Err(e) = run(&capture, &volume, &aplay).await {
                eprintln!("spotify-плагин: звук Spotify: {e}");
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
}

async fn run(capture: &[String], volume: &Volume, aplay: &[String]) -> std::io::Result<()> {
    let mut rec = tokio::process::Command::new(&capture[0])
        .args(&capture[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = rec.stdout.take().ok_or_else(|| std::io::Error::other("нет выхода arecord"))?;
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = input.read(&mut buf).await?;
        if n == 0 {
            return Err(std::io::Error::other("arecord завершился"));
        }
        // Тишину не играем: aplay без музыки в микшере не висит.
        if audible(&buf[..n]) && !session(&mut input, &mut buf, n, volume, aplay).await? {
            return Err(std::io::Error::other("arecord завершился"));
        }
    }
}

/// Одна сессия звука: от первого звука до тишины длиной `IDLE`.
/// `Ok(false)` — вход закончился.
async fn session(
    input: &mut tokio::process::ChildStdout,
    buf: &mut [u8],
    mut filled: usize,
    volume: &Volume,
    aplay: &[String],
) -> std::io::Result<bool> {
    let mut child = tokio::process::Command::new(&aplay[0])
        .args(&aplay[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut out = child.stdin.take().ok_or_else(|| std::io::Error::other("нет входа aplay"))?;
    let mut gain = volume.get();
    let mut heard = Instant::now();
    let result = async {
        loop {
            let even = filled & !1;
            if even > 0 {
                if audible(&buf[..even]) {
                    heard = Instant::now();
                } else if heard.elapsed() >= IDLE {
                    return Ok(true);
                }
                gain = next_gain(gain, volume.get());
                scale(&mut buf[..even], gain);
                tokio::time::timeout(WRITE_TIMEOUT, out.write_all(&buf[..even]))
                    .await
                    .map_err(|_| std::io::Error::other("ALSA не принимает звук"))??;
                buf.copy_within(even..filled, 0);
                filled -= even;
            }
            match tokio::time::timeout(IDLE, input.read(&mut buf[filled..])).await {
                Ok(Ok(0)) => return Ok(false),
                Ok(Ok(n)) => filled += n,
                Ok(Err(e)) => return Err(e),
                Err(_) => return Ok(true),
            }
        }
    }
    .await;
    // Конец входа: aplay доигрывает принятое и выходит сам.
    drop(out);
    if tokio::time::timeout(Duration::from_secs(1), child.wait()).await.is_err() {
        // Завис — SIGINT, по нему aplay корректно отцепляется от микшера.
        if let Some(pid) = child.id() {
            // SAFETY: обычный системный вызов, память не затрагивается.
            unsafe { libc::kill(pid as i32, libc::SIGINT) };
        }
        if tokio::time::timeout(Duration::from_secs(1), child.wait()).await.is_err() {
            let _ = child.kill().await;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn scale_multiplies_and_clamps() {
        let mut b = pcm(&[1000, -1000, 32767, -32768]);
        scale(&mut b, 0.5);
        assert_eq!(b, pcm(&[500, -500, 16384, -16384]));
        let mut b = pcm(&[30000]);
        scale(&mut b, 2.0);
        assert_eq!(b, pcm(&[32767]));
    }

    #[test]
    fn gain_fades_down_fast_and_rises_smoothly() {
        let mut g = 0.95;
        for _ in 0..10 {
            let next = next_gain(g, 0.18);
            assert!(next < g && next >= 0.18 && g - next < 0.3, "{g} -> {next}");
            g = next;
        }
        assert!((g - 0.18).abs() < 0.02, "за 0,2 с: {g}");
        let g = next_gain(0.18, 0.95);
        assert!((g - 0.257).abs() < 0.001, "{g}");
        let mut g = 0.18;
        for _ in 0..60 {
            g = next_gain(g, 0.95);
        }
        assert!((g - 0.95).abs() < 0.01, "{g}");
    }

    #[test]
    fn silence_is_not_audible() {
        assert!(!audible(&[0, 0, 0, 0]));
        assert!(audible(&[0, 0, 1, 0]));
    }

    #[test]
    fn volume_defaults_to_normal_and_clamps() {
        let v = Volume::default();
        assert_eq!(v.get(), NORMAL);
        v.set(1.7);
        assert_eq!(v.get(), 1.0);
        v.set(0.18);
        assert_eq!(v.get(), 0.18);
    }
}
