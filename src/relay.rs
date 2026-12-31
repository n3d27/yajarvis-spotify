//! Звук Soloist через ядро, как у YouTube и Яндекс Музыки. Soloist играет в ALSA loopback, плагин
//! забирает звук системным `arecord`, умножает сэмплы на громкость от ядра (под голосом Джарвиса она
//! ниже) и отдаёт ядру (`music.pcm`): эквалайзер, другие колонки и Bluetooth на его стороне.
//! Что ядро вернуло играть здесь, уходит системному `aplay` в общий микшер.
//!
//! Зачем: Soloist 64-битный со своей `libasound`, а `aplay` Джарвиса 32-битный. Их структуры
//! общей памяти `dmix` разные, поэтому напрямую они в один микшер не помещаются: кто первым
//! открыл звук, тот и владеет динамиком.
//! Loopback, а не FIFO: у loopback свой таймер, Soloist пишет в реальном темпе и никогда не ждёт
//! плагин. С FIFO главный поток Soloist минутами стоял в `write` и не отвечал на команды.

use base64::{Engine, engine::general_purpose::STANDARD as B64};
use jarvis_plugin_sdk::{Value, json};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

/// Вызов метода ядра: `music.pcm`, `music.state`. `Err` — ядро его не умеет или занято.
pub type Core = Arc<dyn Fn(&'static str, Value) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send>> + Send + Sync>;

/// Громкость в тишине, как у YouTube.
pub const NORMAL: f32 = 0.95;
/// 40 мс S16_LE 48 кГц стерео.
const CHUNK: usize = 7680;
/// ~21,3 мс S16_LE 48 кГц стерео (2 × 512 фреймов `aaudio-sink`, base64 = 5464 байта <= 30720).
const ANDROID_CHUNK: usize = 4096;
/// Один сэмпл обоих каналов: порции для ядра кратны ему.
const FRAME: usize = 4;
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);
/// Ядро ответило «играй сам»: снова спрашиваем через столько. За это время могли подключить колонку.
const ASK_AGAIN: Duration = Duration::from_millis(350);
/// Конфиг ALSA, которым Soloist направлен в loopback (см. README: звук вместе с голосом).
pub const SOLOIST_CONF: &str = "jarvis-alsa.conf";
/// Музыка идёт, а звука нет: столько не повторяем об этом в журнале.
const TELL_AGAIN: Duration = Duration::from_secs(60);
/// Звук был не позже этого — Soloist действительно играет через плагин.
const LIVE: Duration = Duration::from_secs(3);

const FORMAT: [&str; 8] = ["-t", "raw", "-f", "S16_LE", "-r", "48000", "-c", "2"];

fn tool(name: &str) -> String {
    let full = format!("/usr/bin/{name}");
    if Path::new(&full).exists() { full } else { name.to_string() }
}

/// Вывод в общий микшер. Устройство (`-D`) добавляется при запуске.
pub fn aplay_command() -> Vec<String> {
    let mut v = vec![tool("aplay"), "-q".into()];
    v.extend(FORMAT.iter().map(|s| s.to_string()));
    v
}

/// Вход: вторая сторона loopback, в первую играет Soloist.
pub fn capture_command() -> Vec<String> {
    let mut v = vec![tool("arecord"), "-q".into(), "-D".into(), "hw:Loopback,1,0".into()];
    v.extend(FORMAT.iter().map(|s| s.to_string()));
    // Порции по 40 мс вместо 125: приглушение и пауза слышны раньше.
    v.extend(["-F", "40000", "-B", "400000"].map(String::from));
    v
}

/// Так начинается файл, который положил плагин: такой он потом и убирает сам, а настроенный руками не трогает.
/// Не менять: по этим словам новая версия узнаёт файл прежней.
const OURS: &str = "# Создан плагином Spotify для YaJarvis";
const BLOCK_START: &str = "# Плагин Spotify для YaJarvis: звук через петлю ALSA.\n";
const BLOCK_END: &str = "# Конец вставки плагина Spotify.\n";
/// Так начинается запуск плеера в `start.sh`: у пакета и после починки `mended`. Вставка стоит прямо перед ним.
/// Раньше ставить нельзя: пакеты до 1.6.3 задают `APULSE_YIELD_PATH` ниже, а обновление Soloist дописывает
/// `SOLOIST_DMIX_FIX=1` перед самым запуском, и вставку перебивали.
const LAUNCH: [&str; 2] = ["LD_LIBRARY_PATH=", "nohup "];
/// Куда играет Soloist, когда его звук идёт через плагин.
const DEVICE: &str = "APULSE_PLAYBACK_DEVICE=jarvis_spotify";

/// Есть ли в прошивке петля ALSA. `root` пуст везде, кроме тестов.
fn has_loop(root: &str) -> bool {
    let module = std::fs::read_to_string(format!("{root}/proc/sys/kernel/osrelease"))
        .is_ok_and(|v| Path::new(&format!("{root}/lib/modules/{}/kernel/sound/drivers/snd-aloop.ko", v.trim())).is_file());
    module || Path::new(&format!("{root}/proc/asound/Loopback")).exists()
}

/// Станция Мини 1: рабочего `aplay` в прошивке нет, и ядро играет своим `mini1-pcm`. По этому же файлу её узнаёт
/// и само ядро. Звук из петли там играть нечем.
fn is_mini1(root: &str) -> bool {
    Path::new(&format!("{root}/data/opt/jarvisd/mini1-pcm")).is_file()
}

/// Пока Алиса думает и говорит, мост Soloist велит плееру закрыть звук и сам его приглушает. С петлёй динамик
/// общий: уступать нечего, а музыку уже приглушает ядро. Иначе она вставала, а плагин закрывал и открывал
/// динамик под голосом Алисы.
///
/// `SOLOIST_DMIX_FIX=1` пакет Soloist ставит на Станции Миди ради микшера Яндекса, а петлю с ней открыть нельзя:
/// «File descriptor in bad state».
const LOOP_ENV: [&str; 3] = ["APULSE_YIELD_PATH=/tmp/soloist.yield.disabled", "SOLOIST_DUCK_PATH=/tmp/soloist_duck.disabled", "SOLOIST_DMIX_FIX=0"];

/// Есть ли в окружении процесса такая строка `ИМЯ=значение`.
pub fn has_var(env: &[u8], var: &str) -> bool {
    env.split(|b| *b == 0).any(|v| v == var.as_bytes())
}

/// Запущен ли Soloist так, как нужно: `on` — играет в петлю. Видно по его окружению.
pub fn fits(env: &[u8], on: bool) -> bool {
    if on { has_var(env, DEVICE) && LOOP_ENV.iter().all(|v| has_var(env, v)) } else { !has_var(env, DEVICE) }
}

/// Вставка плагина в `start.sh`: что до неё, она сама и что после.
fn split_block(script: &str) -> Option<(&str, &str, &str)> {
    let start = script.find(BLOCK_START)?;
    let end = start + script[start..].find(BLOCK_END)? + BLOCK_END.len();
    Some((&script[..start], &script[start..end], &script[end..]))
}

/// Приводит файлы Soloist к настройке: приглушать музыку или ставить на паузу. Отвечает, должен ли он теперь играть в петлю;
/// `None` — решать не нам: петлю настроили руками, в прошивке её нет или `start.sh` незнакомый. На Мини 1 приглушать
/// нечем, там всегда пауза.
pub fn arrange(dir: &Path, root: &str, duck: bool) -> Option<bool> {
    let (conf, start) = (dir.join(SOLOIST_CONF), dir.join("start.sh"));
    let script = std::fs::read_to_string(&start).ok()?;
    let made = std::fs::read_to_string(&conf).ok();
    if !duck || is_mini1(root) {
        match made {
            None => {}
            Some(text) if text.starts_with(OURS) => std::fs::remove_file(&conf).ok()?,
            Some(_) => return None,
        }
        if let Some((before, _, after)) = split_block(&script) {
            crate::setup::replace_script(&start, &format!("{before}{after}")).ok()?;
        }
        return Some(false);
    }
    if !has_loop(root) {
        return None;
    }
    let plain = split_block(&script).map_or(script.clone(), |(before, _, after)| format!("{before}{after}"));
    // Петлю в `start.sh` вписали руками.
    if plain.contains(SOLOIST_CONF) {
        return None;
    }
    let at = plain.lines().position(|l| LAUNCH.iter().any(|start| l.starts_with(start)))?;
    let (before, after) = plain.split_at(plain.split_inclusive('\n').take(at).map(str::len).sum());
    let dir = dir.display().to_string();
    let dir = dir.trim_end_matches('/');
    let block = format!(
        "{BLOCK_START}if [ -f {dir}/{SOLOIST_CONF} ]; then\n    \
             [ -e {root}/proc/asound/Loopback ] || insmod /lib/modules/$(uname -r)/kernel/sound/drivers/snd-aloop.ko pcm_substreams=1 index=5 id=Loopback || true\n    \
             if [ -e {root}/proc/asound/Loopback ]; then\n        \
             export {DEVICE} ALSA_CONFIG_PATH=/usr/share/alsa/alsa.conf:{dir}/{SOLOIST_CONF}\n        \
             export {}\n    fi\nfi\n{BLOCK_END}",
        LOOP_ENV.join(" ")
    );
    let arranged = format!("{before}{block}{after}");
    if script != arranged {
        crate::setup::replace_script(&start, &arranged).ok()?;
    }
    if made.is_none() {
        std::fs::write(&conf, format!("{OURS}: приглушение музыки под голосом.\n{}", include_str!("../extras/soloist/jarvis-alsa.conf"))).ok()?;
    }
    Some(true)
}

/// Включён ли ретранслятор на этой колонке: Soloist настроен играть в loopback.
/// Саму петлю загружает start.sh Soloist, иногда позже плагина (после перезагрузки):
/// arecord до тех пор не открывается, и цикл в `spawn` пробует снова раз в секунду.
pub fn available(soloist_dir: &Path) -> bool {
    std::fs::read_to_string(soloist_dir.join(SOLOIST_CONF)).is_ok_and(|c| c.contains("Loopback"))
}

/// Громкость, которую задаёт ядро через `volume`, когда последний раз был слышен звук, говорит ли Алиса,
/// подключён ли сейчас к общему микшеру наш вывод и счётчик сброса буфера при перемотке.
#[derive(Clone)]
pub struct Volume(
    Arc<AtomicU32>,
    Arc<Mutex<Option<Instant>>>,
    Arc<AtomicU32>,
    Arc<AtomicBool>,
    Arc<AtomicU64>,
    Arc<tokio::sync::Notify>,
);

/// Как ядро приглушает музыку под голосом (`music_gain` в YaJarvis): доля громкости и потолок.
const DUCK_RATIO: f32 = 0.22;
const DUCK_MAX: f32 = 0.18;

impl Default for Volume {
    fn default() -> Self {
        Volume(
            Arc::new(AtomicU32::new(NORMAL.to_bits())),
            Arc::default(),
            Arc::new(AtomicU32::new(f32::INFINITY.to_bits())),
            Arc::default(),
            Arc::default(),
            Arc::default(),
        )
    }
}

impl Volume {
    pub fn set(&self, v: f32) {
        self.0.store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }
    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed)).min(f32::from_bits(self.2.load(Ordering::Relaxed)))
    }
    /// Держать музыку тихой, что бы ни прислало ядро: говорит Алиса. `full` — обычная громкость музыки,
    /// `None` — Алиса замолчала. Если ядро приглушило и само, тише от этого не станет.
    pub fn hush(&self, full: Option<f32>) {
        let cap = full.map_or(f32::INFINITY, |v| (v * DUCK_RATIO).min(DUCK_MAX));
        self.2.store(cap.to_bits(), Ordering::Relaxed);
    }
    /// Немедленно сбросить старый буфер вывода (перемотка).
    pub fn flush(&self) {
        self.4.fetch_add(1, Ordering::Release);
        self.5.notify_waiters();
    }
    fn flush_seq(&self) -> u64 {
        self.4.load(Ordering::Acquire)
    }
    /// Soloist сейчас играет через плагин. Одного конфига мало: обновление Soloist переписывает
    /// `start.sh`, и он снова занимает динамик сам.
    pub fn live(&self) -> bool {
        self.1.lock().unwrap().is_some_and(|at| at.elapsed() < LIVE)
    }
    /// Наш `aplay` сейчас играет в общий микшер.
    pub fn on_mixer(&self) -> bool {
        self.3.load(Ordering::Relaxed)
    }
    /// Из петли шла музыка в этот миг или позже.
    fn heard_since(&self, at: Instant) -> bool {
        self.1.lock().unwrap().is_some_and(|heard| heard >= at)
    }
    fn heard(&self) {
        *self.1.lock().unwrap() = Some(Instant::now());
    }
}

/// Шаг громкости за порцию: тише — плавно, но быстро (~0,2 с), громче — на 20% разницы.
pub fn next_gain(gain: f32, target: f32) -> f32 {
    if (target - gain).abs() < 0.005 {
        return target;
    }
    gain + (target - gain) * if target < gain { 0.6 } else { 0.2 }
}

/// Умножает сэмплы S16_LE на громкость, плавно меняя её внутри порции: без щелчков.
pub fn scale(buf: &mut [u8], from: f32, to: f32) {
    let frames = (buf.len() / FRAME).max(1) as f32;
    for (i, b) in buf.chunks_exact_mut(2).enumerate() {
        let gain = from + (to - from) * ((i / 2) as f32 + 1.0) / frames;
        let s = i16::from_le_bytes([b[0], b[1]]) as f32;
        let v = (s * gain).round().clamp(-32767.0, 32767.0) as i16;
        b.copy_from_slice(&v.to_le_bytes());
    }
}

/// Тишина дольше этого — Soloist на паузе: отпускаем вывод, как YouTube на паузе.
pub const IDLE: Duration = Duration::from_millis(1500);

/// Есть ли в куске звук (loopback без Soloist отдаёт нули).
pub fn audible(buf: &[u8]) -> bool {
    buf.iter().any(|&b| b != 0)
}

/// Что уже написано в журнал о неисправном звуке.
#[derive(Default)]
struct Told(String, Option<Instant>);

impl Told {
    /// Писать ли снова. Петлю поднимает `start.sh`, иногда минутой позже плагина: пока музыки нет, об одной и той же
    /// ошибке пишем один раз. А если музыка шла и до динамика не дошла, повторяем: журнал откроют, когда заметят тишину.
    fn news(&mut self, error: &str, music: bool, now: Instant) -> bool {
        let old = self.1.is_none_or(|at| now - at >= TELL_AGAIN);
        if self.0 == error && !(music && old) {
            return false;
        }
        *self = Told(error.to_string(), Some(now));
        true
    }
}

/// Куда плагин выводит возвращённый ядром PCM.
#[derive(Clone, Debug)]
pub enum OutputSink {
    Alsa(Vec<String>),
    Android(PathBuf),
}

/// Бесконечный цикл: держит `arecord` на loopback, при звуке открывает вывод, после тишины
/// отпускает его. Упавший `arecord` перезапускается.
pub fn spawn(capture: Vec<String>, volume: Volume, aplay: Vec<String>, core: Core) -> tokio::task::JoinHandle<()> {
    let sink = OutputSink::Alsa(aplay);
    tokio::spawn(async move {
        let mut told = Told::default();
        loop {
            let began = Instant::now();
            if let Err(e) = run(&capture, &volume, &sink, &core).await
                && told.news(&e.to_string(), volume.heard_since(began), Instant::now())
            {
                eprintln!("spotify-плагин: звук Spotify: {e}");
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
}

/// Открывает приватный Unix-сокет, в который `libasound_module_pcm_jarvis.so` шлёт PCM Soloist на Android.
pub fn bind_android(sock_path: &Path) -> std::io::Result<UnixListener> {
    if let Some(parent) = sock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::remove_file(sock_path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(sock_path)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Бесконечный цикл приёма PCM от Soloist через Unix-сокет на Android -> `music.pcm` -> `aaudio-sink`.
pub fn spawn_android(listener: UnixListener, volume: Volume, sink: PathBuf, core: Core) -> tokio::task::JoinHandle<()> {
    let sink = OutputSink::Android(sink);
    tokio::spawn(async move {
        run_android(listener, &volume, &sink, &core).await;
    })
}

async fn run_android(listener: UnixListener, volume: &Volume, sink: &OutputSink, core: &Core) {
    let mut told = Told::default();
    let mut pending: Option<UnixStream> = None;
    loop {
        let stream = match pending.take() {
            Some(s) => s,
            None => match listener.accept().await {
                Ok((s, _)) => s,
                Err(e) => {
                    if told.news(&e.to_string(), false, Instant::now()) {
                        eprintln!("spotify-плагин: звук Spotify: {e}");
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            },
        };
        pending = session_android(stream, &listener, volume, sink, core, &mut told).await;
    }
}

fn drain_nonblocking(stream: &UnixStream, scratch: &mut [u8]) -> bool {
    loop {
        match stream.try_read(scratch) {
            Ok(0) => return false,
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return true,
            Err(_) => return false,
        }
    }
}

async fn session_android(
    mut stream: UnixStream,
    listener: &UnixListener,
    volume: &Volume,
    sink: &OutputSink,
    core: &Core,
    told: &mut Told,
) -> Option<UnixStream> {
    let mut buf = vec![0u8; ANDROID_CHUNK];
    let mut drain = vec![0u8; 4096];
    let mut filled = 0usize;
    loop {
        // Ожидание первого ненулевого звука; новое соединение сразу вытесняет старое.
        let mut audible_ready = false;
        while !audible_ready {
            tokio::select! {
                accepted = listener.accept() => {
                    if let Ok((next, _)) = accepted {
                        return Some(next);
                    }
                }
                res = stream.read(&mut buf[filled..]) => {
                    match res {
                        Ok(0) | Err(_) => return None,
                        Ok(n) => filled += n,
                    }
                }
            }
            let whole = filled / FRAME * FRAME;
            if whole > 0 {
                if audible(&buf[..whole]) {
                    audible_ready = true;
                } else {
                    buf.copy_within(whole..filled, 0);
                    filled -= whole;
                }
            }
        }

        let mut out = Output::new(sink, core, volume);
        let mut gain = volume.get();
        let mut heard = Instant::now();
        let mut last_flush = volume.flush_seq();
        let began = Instant::now();
        loop {
            if volume.flush_seq() != last_flush {
                out.abort_now().await;
                if !drain_nonblocking(&stream, &mut drain) {
                    return None;
                }
                filled = 0;
                gain = volume.get();
                last_flush = volume.flush_seq();
                break;
            }
            let whole = filled / FRAME * FRAME;
            if whole > 0 {
                if audible(&buf[..whole]) {
                    heard = Instant::now();
                    volume.heard();
                } else if heard.elapsed() >= IDLE {
                    out.finish().await;
                    filled = 0;
                    break;
                }
                let next = next_gain(gain, volume.get());
                scale(&mut buf[..whole], gain, next);
                gain = next;
                if let Err(e) = out.play(&buf[..whole]).await {
                    if told.news(&e.to_string(), volume.heard_since(began), Instant::now()) {
                        eprintln!("spotify-плагин: звук Spotify: {e}");
                    }
                    out.abort_now().await;
                    filled = 0;
                    break;
                }
                buf.copy_within(whole..filled, 0);
                filled -= whole;
            }
            let notified = volume.5.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if volume.flush_seq() != last_flush {
                out.abort_now().await;
                if !drain_nonblocking(&stream, &mut drain) {
                    return None;
                }
                filled = 0;
                gain = volume.get();
                last_flush = volume.flush_seq();
                break;
            }
            tokio::select! {
                _ = &mut notified => {
                    out.abort_now().await;
                    if !drain_nonblocking(&stream, &mut drain) {
                        return None;
                    }
                    filled = 0;
                    gain = volume.get();
                    last_flush = volume.flush_seq();
                    break;
                }
                accepted = listener.accept() => {
                    if let Ok((next, _)) = accepted {
                        out.abort_now().await;
                        return Some(next);
                    }
                }
                read = tokio::time::timeout(IDLE, stream.read(&mut buf[filled..])) => {
                    match read {
                        Ok(Ok(0)) => {
                            if volume.flush_seq() != last_flush {
                                out.abort_now().await;
                            } else {
                                out.finish().await;
                            }
                            return None;
                        }
                        Ok(Ok(n)) => filled += n,
                        Ok(Err(_)) => {
                            out.abort_now().await;
                            return None;
                        }
                        Err(_) => {
                            out.finish().await;
                            filled = 0;
                            break;
                        }
                    }
                }
            }
        }
    }
}

async fn run(capture: &[String], volume: &Volume, sink: &OutputSink, core: &Core) -> std::io::Result<()> {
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
        // Тишину не играем: вывод без музыки не держим.
        if audible(&buf[..n]) && !session(&mut input, &mut buf, n, volume, Output::new(sink, core, volume)).await? {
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
    mut out: Output<'_>,
) -> std::io::Result<bool> {
    let mut gain = volume.get();
    let mut heard = Instant::now();
    let result = async {
        loop {
            let whole = filled / FRAME * FRAME;
            if whole > 0 {
                if audible(&buf[..whole]) {
                    heard = Instant::now();
                    volume.heard();
                } else if heard.elapsed() >= IDLE {
                    return Ok(true);
                }
                let next = next_gain(gain, volume.get());
                scale(&mut buf[..whole], gain, next);
                gain = next;
                out.play(&buf[..whole]).await?;
                buf.copy_within(whole..filled, 0);
                filled -= whole;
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
    out.finish().await;
    result
}

/// Куда уходит звук: ядру, а то, что оно вернуло, — системному `aplay` или `aaudio-sink`.
struct Output<'a> {
    sink: &'a OutputSink,
    core: &'a Core,
    volume: &'a Volume,
    first: bool,
    /// Ядро ведёт поток. None — играем сами и иногда спрашиваем снова.
    active: bool,
    /// Ядро само выводит звук с таймером (Bluetooth-микшер / мультирум): локальный вывод нужно закрыть.
    paced: bool,
    ask_at: Option<Instant>,
    /// Bluetooth-выход, который назвало ядро. None — динамик Станции.
    device: Option<String>,
    local: Option<Local>,
}

/// Системный `aplay`. Общий микшер Яндекса не чистит место убитого плеера: следующий звук виснет, и колонка
/// молчит. Поэтому `aplay` не убиваем и держим в своей группе процессов: ядро, перезапускаясь, убивает
/// плагин вместе с его группой. Без плагина `aplay` видит конец входа, доигрывает и выходит сам.
///
/// `PR_SET_PDEATHSIG` здесь вредит: сигнал приходит дважды, со смертью плагина и ядра следом за ним, а на
/// втором `aplay` умирает, не отцепившись.
struct Player(tokio::process::Child);

impl Player {
    fn start(command: &mut tokio::process::Command) -> std::io::Result<Self> {
        command.process_group(0).spawn().map(Self)
    }

    /// По SIGINT `aplay` корректно отцепляется от микшера.
    fn interrupt(&self) {
        if let Some(pid) = self.0.id() {
            // SAFETY: обычный системный вызов, память не затрагивается.
            unsafe { libc::kill(pid as i32, libc::SIGINT) };
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.interrupt();
    }
}

struct Local {
    child: Player,
    input: tokio::process::ChildStdin,
    device: Option<String>,
}

impl<'a> Output<'a> {
    fn new(sink: &'a OutputSink, core: &'a Core, volume: &'a Volume) -> Self {
        Self { sink, core, volume, first: true, active: false, paced: false, ask_at: Some(Instant::now()), device: None, local: None }
    }

    /// Спросить ядро, что играть здесь. None — всё, как есть.
    async fn route(&mut self, pcm: &[u8]) -> Option<Vec<u8>> {
        if !self.active && self.ask_at.is_none_or(|at| at > Instant::now()) {
            return None;
        }
        let params = json!({"first": self.first, "pcm": B64.encode(pcm)});
        let reply = (self.core)("music.pcm", params).await;
        self.first = false;
        let reply = match reply {
            Ok(reply) => reply,
            Err(e) => {
                // Без `music.pcm` в ядре больше не спрашиваем, а сбой бывает и разовым.
                self.ask_at = (!e.contains("недоступен")).then(|| Instant::now() + ASK_AGAIN);
                (self.active, self.paced, self.device) = (false, false, None);
                return None;
            }
        };
        self.device = reply["device"].as_str().filter(|s| !s.is_empty()).map(String::from);
        self.active = reply["active"].as_bool().unwrap_or(false);
        self.paced = reply["paced"].as_bool().unwrap_or(false);
        if !self.active {
            self.paced = false;
            self.ask_at = Some(Instant::now() + ASK_AGAIN);
            return None;
        }
        B64.decode(reply["pcm"].as_str()?).ok()
    }

    async fn play(&mut self, pcm: &[u8]) -> std::io::Result<()> {
        let routed = self.route(pcm).await;
        self.write(routed.as_deref().unwrap_or(pcm)).await
    }

    async fn write(&mut self, pcm: &[u8]) -> std::io::Result<()> {
        // Ядро играет само (`paced: true`): свой вывод освобождаем, иначе он держал бы колонку или динамик.
        // При пустом ответе с `paced: false` (пребуфер винила 0,55 с) `aaudio-sink` не закрываем.
        if (pcm.is_empty() && self.paced) || self.local.as_ref().is_some_and(|l| l.device != self.device) {
            self.close().await;
        }
        if pcm.is_empty() {
            return Ok(());
        }
        if self.local.is_none() {
            let mut cmd = match self.sink {
                OutputSink::Alsa(aplay) => {
                    let mut c = tokio::process::Command::new(&aplay[0]);
                    c.args(&aplay[1..]).args(["-D", self.device.as_deref().unwrap_or("default")]);
                    c
                }
                OutputSink::Android(path) => {
                    let mut c = tokio::process::Command::new(path);
                    c.args(["--rate", "48000", "--channels", "2", "--chunk", "512", "--buffer-bursts", "2"])
                        .env("PATH", "/system/bin:/vendor/bin")
                        .env("ANDROID_ROOT", "/system")
                        .env("ANDROID_DATA", "/data");
                    c
                }
            };
            let mut child = Player::start(cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()))?;
            let input = child.0.stdin.take().ok_or_else(|| std::io::Error::other("нет входа вывода звука"))?;
            self.local = Some(Local { child, input, device: self.device.clone() });
            self.volume.3.store(self.device.is_none(), Ordering::Relaxed);
        }
        let Some(local) = self.local.as_mut() else { return Ok(()) };
        tokio::time::timeout(WRITE_TIMEOUT, local.input.write_all(pcm))
            .await
            .map_err(|_| std::io::Error::other("вывод звука не принимает данные"))?
    }

    /// Немедленно оборвать текущий вывод без доигрывания хвоста (перемотка/сброс).
    async fn abort_now(&mut self) {
        self.first = true;
        self.active = false;
        self.paced = false;
        self.ask_at = Some(Instant::now());
        let Some(Local { mut child, input, .. }) = self.local.take() else { return };
        // SIGINT до закрытия входа: aaudio-sink ставит g_stop=1 и пропускает ожидание requestStop.
        child.interrupt();
        drop(input);
        if tokio::time::timeout(Duration::from_millis(300), child.0.wait()).await.is_err() {
            let _ = child.0.kill().await;
        }
        self.volume.3.store(false, Ordering::Relaxed);
    }

    /// Конец звука: ядро и `aplay` доигрывают принятое.
    async fn finish(mut self) {
        let until = Instant::now() + Duration::from_secs(2);
        while self.active && Instant::now() < until {
            let Some(tail) = self.route(&[]).await else { break };
            if self.write(&tail).await.is_err() {
                break;
            }
        }
        self.close().await;
    }

    async fn close(&mut self) {
        let Some(Local { mut child, input, .. }) = self.local.take() else { return };
        // Конец входа: aplay доигрывает принятое и выходит сам.
        drop(input);
        if tokio::time::timeout(Duration::from_secs(1), child.0.wait()).await.is_err() {
            child.interrupt();
            if tokio::time::timeout(Duration::from_secs(1), child.0.wait()).await.is_err() {
                let _ = child.0.kill().await;
            }
        }
        self.volume.3.store(false, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn broken_sound_is_told_once_until_music_is_lost_again() {
        let (mut told, t) = (Told::default(), Instant::now());
        let at = |s: u64| t + Duration::from_secs(s);
        assert!(told.news("нет петли", false, at(0)));
        assert!(!told.news("нет петли", false, at(500)), "музыки нет, петля ещё не поднялась");
        assert!(told.news("нет aplay", true, at(501)));
        assert!(!told.news("нет aplay", true, at(530)));
        assert!(told.news("нет aplay", true, at(561)), "музыку включили снова, и снова тишина");
    }

    #[test]
    fn scale_multiplies_clamps_and_fades_inside_the_chunk() {
        let mut b = pcm(&[1000, -1000, 32767, -32768]);
        scale(&mut b, 0.5, 0.5);
        assert_eq!(b, pcm(&[500, -500, 16384, -16384]));
        let mut b = pcm(&[30000, 30000]);
        scale(&mut b, 2.0, 2.0);
        assert_eq!(b, pcm(&[32767, 32767]));
        let mut b = pcm(&[1000, 1000, 1000, 1000]);
        scale(&mut b, 1.0, 0.0);
        assert_eq!(b, pcm(&[500, 500, 0, 0]));
    }

    #[test]
    fn gain_fades_down_fast_and_rises_smoothly() {
        let mut g = 0.95;
        for _ in 0..5 {
            let next = next_gain(g, 0.18);
            assert!(next < g && next >= 0.18, "{g} -> {next}");
            g = next;
        }
        assert!((g - 0.18).abs() < 0.02, "за 0,2 с: {g}");
        let mut g = 0.18;
        for _ in 0..30 {
            let next = next_gain(g, 0.95);
            assert!(next - g < 0.16);
            g = next;
        }
        assert!((g - 0.95).abs() < 0.01, "{g}");
    }

    #[test]
    fn volume_defaults_to_normal_clamps_and_knows_about_sound() {
        let v = Volume::default();
        assert_eq!((v.get(), v.live()), (NORMAL, false));
        v.set(1.7);
        assert_eq!(v.get(), 1.0);
        v.heard();
        assert!(v.live());
    }

    #[tokio::test]
    async fn android_relay_routes_music_pcm_keeps_sink_during_vinyl_prebuffer_and_flushes_on_seek() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("spotify-android-relay-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("pcm.sock");
        let log = dir.join("spawns.log");
        let out_file = dir.join("out.pcm");
        let fake_sink = dir.join("fake-sink");
        std::fs::write(
            &fake_sink,
            format!("#!/bin/sh\nexport PATH=/usr/bin:/bin\necho start >> {}\nexec cat >> {}\n", log.display(), out_file.display()),
        )
        .unwrap();
        std::fs::set_permissions(&fake_sink, std::fs::Permissions::from_mode(0o700)).unwrap();

        let calls = Arc::new(Mutex::new(Vec::<(bool, usize)>::new()));
        let calls_ref = calls.clone();
        let core: Core = Arc::new(move |method, params| {
            let calls_ref = calls_ref.clone();
            Box::pin(async move {
                assert_eq!(method, "music.pcm");
                let first = params["first"].as_bool().unwrap_or(false);
                let raw = params["pcm"].as_str().unwrap_or("").to_string();
                let n = {
                    let mut g = calls_ref.lock().unwrap();
                    g.push((first, raw.len()));
                    g.len()
                };
                if n == 2 {
                    // Эмуляция пребуфера винила: active=true, paced=false, пустой pcm.
                    return Ok(json!({"active": true, "paced": false, "pcm": ""}));
                }
                Ok(json!({"active": true, "paced": false, "pcm": raw}))
            })
        });

        let listener = bind_android(&sock).unwrap();
        let volume = Volume::default();
        volume.set(0.5);
        let task = spawn_android(listener, volume.clone(), fake_sink, core);

        let mut client = UnixStream::connect(&sock).await.unwrap();
        let sample = pcm(&[1000, -1000]).repeat(64); // 256 байт
        client.write_all(&sample).await.unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(volume.live());

        // Второй чанк получит пустой пребуфер винила, третий — обычный PCM.
        client.write_all(&sample).await.unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        client.write_all(&sample).await.unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;

        let spawns_before = std::fs::read_to_string(&log).unwrap_or_default().lines().count();
        assert_eq!(spawns_before, 1, "пребуфер винила не должен перезапускать sink");

        // Сброс при перемотке обрывает текущий sink и на следующем звуке снова шлёт first=true.
        volume.flush();
        tokio::time::sleep(Duration::from_millis(80)).await;
        client.write_all(&sample).await.unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;

        // Новое соединение (как из sink.c::stop_stream) также вытесняет старое и шлёт first=true.
        let mut client2 = UnixStream::connect(&sock).await.unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        client2.write_all(&sample).await.unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        drop(client);
        drop(client2);

        let recorded = calls.lock().unwrap().clone();
        assert!(recorded.len() >= 5, "recorded={recorded:?}");
        assert!(recorded[0].0, "первый вызов должен иметь first=true");
        assert!(!recorded[1].0 && !recorded[2].0, "recorded={recorded:?}");
        assert_eq!(recorded.iter().filter(|(first, _)| *first).count(), 3, "после flush и reconnect должен быть first=true: {recorded:?}");
        assert!(std::fs::read(&out_file).unwrap_or_default().len() > 0);

        task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
