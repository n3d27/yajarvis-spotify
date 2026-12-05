//! Звук Soloist через плагин, как у YouTube: Soloist пишет PCM в FIFO, плагин умножает сэмплы
//! на громкость от ядра и отдаёт их системному `aplay` в общий микшер.
//!
//! Зачем: Soloist 64-битный со своей `libasound`, а `aplay` Джарвиса 32-битный. Их структуры
//! общей памяти `dmix` разные, поэтому напрямую они в один микшер не помещаются: кто первым
//! открыл звук, тот и владеет динамиком. Через ретранслятор в микшер ходит только 32-битный `aplay`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// FIFO, в который пишет Soloist (см. README: настройка Soloist).
pub const FIFO: &str = "/tmp/jarvis-spotify.pcm";
/// Громкость в тишине, как у YouTube.
pub const NORMAL: f32 = 0.95;
/// 20 мс S16_LE 48 кГц стерео.
const CHUNK: usize = 3840;
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);

/// Формат, который задаёт конфиг ALSA Soloist.
pub fn aplay_command() -> Vec<String> {
    let aplay = if Path::new("/usr/bin/aplay").exists() { "/usr/bin/aplay" } else { "aplay" };
    [aplay, "-q", "-D", "default", "-t", "raw", "-f", "S16_LE", "-r", "48000", "-c", "2"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// Включён ли ретранслятор на этой колонке: Soloist настроен писать в FIFO.
pub fn available(fifo: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(fifo).is_ok_and(|m| m.file_type().is_fifo())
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

/// Как у YouTube: тише — сразу, громче — плавно, на 10% разницы за кусок.
pub fn next_gain(gain: f32, target: f32) -> f32 {
    if target < gain { target } else { gain + (target - gain) * 0.1 }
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

/// Бесконечный цикл: ждёт звук от Soloist и гонит его в `aplay`; после тишины отпускает `aplay`.
pub fn spawn(fifo: PathBuf, volume: Volume, aplay: Vec<String>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if let Err(e) = run(&fifo, &volume, &aplay).await {
                eprintln!("spotify-плагин: звук Spotify: {e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    })
}

/// FIFO открыт и на запись тоже: писатель есть всегда, конца файла не бывает, а Soloist может
/// закрывать и открывать звук сколько угодно. Неблокирующий режим — чтобы остановка плагина
/// не упиралась в поток, ждущий писателя.
async fn run(fifo: &Path, volume: &Volume, aplay: &[String]) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NONBLOCK).open(fifo)?;
    let mut input = tokio::net::unix::pipe::Receiver::from_file(file)?;
    let mut buf = vec![0u8; CHUNK];
    loop {
        // Ждём музыку сколько угодно; aplay без музыки в микшере не висит.
        let n = input.read(&mut buf).await?;
        if n > 0 {
            session(&mut input, &mut buf, n, volume, aplay).await?;
        }
    }
}

/// Одна сессия звука: от первых данных до тишины длиной `IDLE`.
async fn session(
    input: &mut tokio::net::unix::pipe::Receiver,
    buf: &mut [u8],
    mut filled: usize,
    volume: &Volume,
    aplay: &[String],
) -> std::io::Result<()> {
    let mut child = tokio::process::Command::new(&aplay[0])
        .args(&aplay[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut out = child.stdin.take().ok_or_else(|| std::io::Error::other("нет входа aplay"))?;
    let mut gain = volume.get();
    let result = async {
        loop {
            let even = filled & !1;
            if even > 0 {
                gain = next_gain(gain, volume.get());
                scale(&mut buf[..even], gain);
                tokio::time::timeout(WRITE_TIMEOUT, out.write_all(&buf[..even]))
                    .await
                    .map_err(|_| std::io::Error::other("ALSA не принимает звук"))??;
                buf.copy_within(even..filled, 0);
                filled -= even;
            }
            match tokio::time::timeout(IDLE, input.read(&mut buf[filled..])).await {
                Ok(Ok(n)) => filled += n,
                Ok(Err(e)) => return Err(e),
                Err(_) => return Ok(()),
            }
        }
    }
    .await;
    drop(out);
    // aplay корректно отцепляется от микшера по SIGINT.
    if let Some(pid) = child.id() {
        // SAFETY: обычный системный вызов, память не затрагивается.
        unsafe { libc::kill(pid as i32, libc::SIGINT) };
    }
    if tokio::time::timeout(Duration::from_secs(1), child.wait()).await.is_err() {
        let _ = child.kill().await;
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
    fn gain_drops_at_once_and_rises_smoothly() {
        assert_eq!(next_gain(0.95, 0.18), 0.18);
        let g = next_gain(0.18, 0.95);
        assert!((g - 0.257).abs() < 0.001, "{g}");
        let mut g = 0.18;
        for _ in 0..60 {
            g = next_gain(g, 0.95);
        }
        assert!((g - 0.95).abs() < 0.01, "{g}");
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
