use spotify_core::relay::{self, Volume};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn pcm(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

fn setup(tag: &str) -> (PathBuf, PathBuf, Vec<String>) {
    let dir = std::env::temp_dir().join(format!("relay-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fifo = dir.join("in.pcm");
    assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
    // «aplay»: дописывает свой вход в out.pcm.
    let out = dir.join("out.pcm");
    let script = dir.join("aplay.sh");
    std::fs::write(&script, format!("#!/bin/sh\ncat >> '{}'\n", out.display())).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (fifo, out, vec![script.display().to_string()])
}

/// Пишет в FIFO как Soloist: открыть, записать, закрыть.
async fn soloist_writes(fifo: &Path, data: Vec<u8>) {
    let fifo = fifo.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut f = std::fs::OpenOptions::new().write(true).open(&fifo).unwrap();
        f.write_all(&data).unwrap();
    })
    .await
    .unwrap();
}

async fn wait_len(out: &Path, n: usize) -> Vec<u8> {
    let t = Instant::now();
    loop {
        let got = std::fs::read(out).unwrap_or_default();
        if got.len() >= n || t.elapsed() > Duration::from_secs(5) {
            return got;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn relays_with_volume_and_survives_reopen() {
    let (fifo, out, aplay) = setup("main");
    assert!(relay::available(&fifo));
    assert!(!relay::available(&out));
    let volume = Volume::default();
    volume.set(0.5);
    let h = relay::spawn(fifo.clone(), volume.clone(), aplay);
    // Тише — сразу: весь звук на половине.
    soloist_writes(&fifo, pcm(&[1000, -2000, 3000, -4000])).await;
    let got = wait_len(&out, 8).await;
    assert_eq!(got, pcm(&[500, -1000, 1500, -2000]));
    // Soloist закрыл и открыл звук заново: ретранслятор снова на месте.
    volume.set(0.2);
    soloist_writes(&fifo, pcm(&[1000, 1000])).await;
    let got = wait_len(&out, 12).await;
    assert_eq!(&got[8..], &pcm(&[200, 200])[..]);
    h.abort();
}

#[tokio::test(flavor = "current_thread")]
async fn odd_byte_is_carried_to_the_next_read() {
    let (fifo, out, aplay) = setup("odd");
    let volume = Volume::default();
    volume.set(1.0);
    let h = relay::spawn(fifo.clone(), volume, aplay);
    let fifo2 = fifo.clone();
    tokio::task::spawn_blocking(move || {
        let mut f = std::fs::OpenOptions::new().write(true).open(&fifo2).unwrap();
        let data = pcm(&[1234, -1234]);
        f.write_all(&data[..3]).unwrap();
        f.flush().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        f.write_all(&data[3..]).unwrap();
    })
    .await
    .unwrap();
    assert_eq!(wait_len(&out, 4).await, pcm(&[1234, -1234]));
    h.abort();
}

/// Soloist встал на паузу дольше `IDLE`: aplay отпущен; новая музыка снова доходит.
#[tokio::test(flavor = "current_thread")]
async fn music_after_idle_pause_still_plays() {
    let (fifo, out, aplay) = setup("idle");
    let volume = Volume::default();
    volume.set(1.0);
    let h = relay::spawn(fifo.clone(), volume, aplay);
    let f = fifo.clone();
    // Soloist держит FIFO открытым всё время, как на колонке.
    let writer = std::thread::spawn(move || {
        let mut f = std::fs::OpenOptions::new().write(true).open(&f).unwrap();
        f.write_all(&pcm(&[1, 2])).unwrap();
        std::thread::sleep(relay::IDLE + Duration::from_millis(700));
        f.write_all(&pcm(&[3, 4])).unwrap();
        std::thread::sleep(Duration::from_millis(500));
    });
    tokio::time::sleep(relay::IDLE + Duration::from_millis(1500)).await;
    assert_eq!(wait_len(&out, 8).await, pcm(&[1, 2, 3, 4]));
    writer.join().unwrap();
    h.abort();
}
