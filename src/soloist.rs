//! Управление локальным движком Soloist и разбор `soloist ctl now --json`.

use serde::Serialize;
use serde_json::Value;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

/// Порт, на котором слушает Soloist: он сам пишет его сюда. Обычно это 9090, но на Станции 3 порт занят прошивкой.
const PORT_FILE: &str = "data/ws.port";
const DEFAULT_PORT: u16 = 9090;
const NOW_TIMEOUT: Duration = Duration::from_secs(4);
const CALL_TIMEOUT: Duration = Duration::from_secs(8);
const ACTIVATE_PAUSE: Duration = Duration::from_millis(300);
const PREV_PAUSE: Duration = Duration::from_millis(300);
/// Spotify «prev» после 3 с проигрывания лишь перематывает трек в начало.
const TERM_GRACE: Duration = Duration::from_millis(300);
const PREV_REWIND_MS: u64 = 3000;

/// Файла нет или в нём мусор — значит, 9090.
fn addr_from(saved: Option<&str>) -> String {
    let port = saved.and_then(|s| s.trim().parse().ok()).filter(|p| *p != 0).unwrap_or(DEFAULT_PORT);
    format!("127.0.0.1:{port}")
}

#[derive(Clone, Default, Debug, PartialEq, Serialize)]
pub struct SpotState {
    pub status: String,
    pub uri: String,
    pub title: String,
    pub artists: String,
    pub album: String,
    pub album_uri: String,
    pub artist_uri: String,
    pub primary_artist: String,
    pub cover: String,
    pub pos_ms: u64,
    /// Когда позиция была такой, мс Unix. 0 — время трека не идёт.
    pub at_ms: u64,
    pub dur_ms: u64,
    pub context: String,
    pub shuffle: bool,
    /// `off`, `context` или `track`.
    pub repeat: String,
    /// Догружает трек или ждёт конца звука. `status` при этом `playing`.
    pub buffering: bool,
    /// Играет другое устройство (телефон, телевизор), а Soloist только показывает, что именно.
    pub elsewhere: bool,
}

/// Разбор `soloist ctl now --json`. Мусор и состояние без трека — `None`.
pub fn parse_now(json: &str) -> Option<SpotState> {
    parse_state(&serde_json::from_str(json.trim()).ok()?)
}

/// `queue --json`: у каждого элемента `upcoming` тот же `item`, что в `now`.
pub fn parse_upcoming(json: &str) -> Vec<SpotState> {
    let v: Value = serde_json::from_str(json.trim()).unwrap_or_default();
    v.get("upcoming").and_then(Value::as_array).into_iter().flatten().filter_map(parse_state).collect()
}

pub(crate) fn parse_state(v: &Value) -> Option<SpotState> {
    let item = v.get("item")?;
    let runs = v.pointer("/position/speed").and_then(Value::as_f64).unwrap_or(0.0) != 0.0;
    let uri = item.get("uri")?.as_str()?.to_string();
    if uri.is_empty() {
        return None;
    }
    let deco = item.get("decorations");
    let name_of = |n: Option<&Value>| -> String {
        n.and_then(|d| d.pointer("/identity/name")).and_then(Value::as_str).unwrap_or("").to_string()
    };
    let artists = deco
        .and_then(|d| d.get("creators"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|c| name_of(c.pointer("/entity/decorations")))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let covers = deco.and_then(|d| d.pointer("/visual_identity/cover")).and_then(Value::as_array);
    let cover = covers
        .and_then(|a| {
            a.iter()
                .find(|c| c.get("size").and_then(Value::as_str) == Some("large"))
                .or_else(|| a.last())
        })
        .and_then(|c| c.get("url"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let status = match v.get("status").and_then(Value::as_str) {
        Some(s @ ("playing" | "paused")) => s.to_string(),
        // Догружает трек. Для ядра это всё ещё «играет»: иначе оно снимет Spotify с активных.
        Some("buffering") => "playing".into(),
        _ => String::new(),
    };
    Some(SpotState {
        status,
        uri,
        title: name_of(deco),
        artists,
        album_uri: item
            .pointer("/decorations/parent/entity/uri")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        artist_uri: item
            .pointer("/decorations/creators/0/entity/uri")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        primary_artist: name_of(item.pointer("/decorations/creators/0/entity/decorations")),
        album: name_of(deco.and_then(|d| d.pointer("/parent/entity/decorations"))),
        cover,
        pos_ms: v.pointer("/position/position_ms").and_then(Value::as_u64).unwrap_or(0),
        at_ms: v.pointer("/position/timestamp_ms").and_then(Value::as_u64).filter(|_| runs).unwrap_or(0),
        dur_ms: deco.and_then(|d| d.pointer("/playback/duration_ms")).and_then(Value::as_u64).unwrap_or(0),
        context: v.pointer("/context/uri").and_then(Value::as_str).unwrap_or("").to_string(),
        shuffle: v.pointer("/options/shuffle").and_then(Value::as_bool).unwrap_or(false),
        repeat: v.pointer("/options/repeat").and_then(Value::as_str).unwrap_or("off").to_string(),
        buffering: v.get("status").and_then(Value::as_str) == Some("buffering"),
        elsewhere: v.get("is_active").and_then(Value::as_bool) == Some(false),
    })
}

impl SpotState {
    /// Позиция сейчас. Ядро получает ответ прошлого опроса: без поправки время на часах отставало бы на секунду-две.
    pub fn pos_now(&self) -> u64 {
        self.pos_at(now_epoch_ms())
    }

    fn pos_at(&self, now_ms: u64) -> u64 {
        if self.at_ms == 0 || self.status != "playing" || self.buffering {
            return self.pos_ms;
        }
        let pos = self.pos_ms + now_ms.saturating_sub(self.at_ms);
        if self.dur_ms > 0 { pos.min(self.dur_ms.max(self.pos_ms)) } else { pos }
    }

    /// Повторяемый трек дошёл до конца. Если это надолго, он застрял: Soloist или ждёт на последних
    /// секундах (`buffering`), или считает время дальше, а сначала не начинает.
    /// Застрявшее давно не трогаем: музыка не должна заиграть сама спустя минуты.
    pub fn repeat_at_end(&self) -> bool {
        let (pos, dur) = (self.pos_ms, self.dur_ms);
        let at_end = (self.buffering && pos + 3500 >= dur) || pos >= dur;
        self.status == "playing" && !self.elsewhere && self.repeat == "track" && dur > 0 && at_end && pos < dur + 30_000
    }
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    Play(Option<String>),
    Pause,
    Resume,
    Next,
    Prev,
    Shuffle(bool),
    Seek(u64),
    /// Повтор текущего трека: вкл. — `track`, выкл. — `off`.
    Repeat(bool),
    /// Добавить в очередь.
    Queue(String),
}

/// Ответ Soloist на опрос состояния.
#[derive(Debug, PartialEq)]
pub enum Probe {
    /// Не запустился, завис или вернул ошибку.
    Down,
    /// Вышел из Spotify.
    LoggedOut,
    /// Отвечает, но трека нет.
    Idle,
    Active(SpotState),
}

/// Достижимость Soloist.
#[derive(Debug, PartialEq)]
pub enum Reach {
    /// Отвечает; состояние, если трек есть.
    Up(Option<SpotState>),
    /// Работает, но вышел из Spotify (`not logged in`, код 3).
    LoggedOut,
    /// Не запустился, завис или вернул другую ошибку.
    Down,
}

const LOGGED_OUT_CODE: i32 = 3;

/// Имя устройства из `<dir>/data/settings` (JSON или строки `ключ: значение` / `ключ=значение`).
fn device_name_from(text: &str) -> Option<String> {
    const KEYS: [&str; 4] = ["device_name", "devicename", "device-name", "name"];
    let clean = |s: &str| {
        let s = s.trim().trim_matches(|c| c == '"' || c == '\'' || c == ',').trim().to_string();
        (!s.is_empty()).then_some(s)
    };
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        for k in KEYS {
            if let Some(s) = v.get(k).and_then(Value::as_str).and_then(clean) {
                return Some(s);
            }
        }
    }
    for line in text.lines() {
        let Some((k, v)) = line.split_once(['=', ':']) else { continue };
        if KEYS.contains(&k.trim().trim_matches('"').to_lowercase().as_str()) {
            if let Some(s) = clean(v) {
                return Some(s);
            }
        }
    }
    None
}

/// Soloist завис и не ответил вовремя; команду он обычно выполняет позже.
pub const LATE: &str = "Soloist ответил с опозданием";

/// Ошибка значит «Soloist принял команду, но не успел подтвердить».
pub fn is_late(err: &str) -> bool {
    err.contains(LATE)
}

pub struct Soloist {
    dir: PathBuf,
}

/// glibc из комплекта Soloist при каждом запуске зовёт `rseq`. Ядро Linux на Станции его не знает и пишет
/// в системный журнал 25 строк: за две минуты опросов они вытесняли из него всё остальное.
fn without_rseq(cmd: &mut tokio::process::Command) {
    cmd.env("GLIBC_TUNABLES", "glibc.pthread.rseq=0");
}

impl Soloist {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Soloist { dir: dir.into() }
    }

    /// Адрес WebSocket. Спрашивать перед каждым подключением: после перезапуска порт может стать другим.
    pub fn ws_addr(&self) -> String {
        addr_from(std::fs::read_to_string(self.dir.join(PORT_FILE)).ok().as_deref())
    }

    fn control_sh(&self) -> PathBuf {
        self.dir.join("scripts/control.sh")
    }

    /// Запускает команду в своей группе процессов; по таймауту убивает всю группу
    /// (скрипт и его потомков) и дожидается завершения. `None` — не запустилась или не уложилась.
    async fn run(&self, cmd: tokio::process::Command, timeout: Duration) -> Option<(bool, Vec<u8>)> {
        let (st, out, _) = self.run_full(cmd, timeout).await?;
        Some((st.success(), out))
    }

    /// То же, что `run`, но с кодом выхода и stderr.
    async fn run_full(
        &self,
        mut cmd: tokio::process::Command,
        timeout: Duration,
    ) -> Option<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
        use tokio::io::AsyncReadExt;
        cmd.current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        let mut child = cmd.spawn().ok()?;
        let pid = child.id();
        let mut stdout = child.stdout.take()?;
        let mut stderr = child.stderr.take()?;
        let done = tokio::time::timeout(timeout, async {
            let (mut buf, mut err) = (Vec::new(), Vec::new());
            let (a, b) = tokio::join!(stdout.read_to_end(&mut buf), stderr.read_to_end(&mut err));
            a.ok()?;
            b.ok()?;
            let st = child.wait().await.ok()?;
            Some((st, buf, err))
        })
        .await;
        match done {
            Ok(r) => r,
            Err(_) => {
                if let Some(pid) = pid {
                    // Группа = pid ведущего процесса (process_group(0)). Сначала TERM: control.sh
                    // чистит свои временные файлы в trap, SIGKILL оставил бы selection.pending.
                    // SAFETY: обычный системный вызов, память не затрагивается.
                    unsafe { libc::kill(-(pid as i32), libc::SIGTERM) };
                    tokio::time::sleep(TERM_GRACE).await;
                    // SAFETY: то же; child ещё не прибран, pid не переиспользован.
                    unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
                }
                let _ = child.kill().await;
                None
            }
        }
    }

    fn ctl_cmd(&self, args: &[&str]) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(self.dir.join("bin/soloist"));
        cmd.args(["ctl", "-w", &self.ws_addr()]).args(args).env("LD_LIBRARY_PATH", self.dir.join("lib64"));
        without_rseq(&mut cmd);
        cmd
    }

    async fn ctl(&self, args: &[&str], timeout: Duration) -> Result<Vec<u8>, String> {
        let verb = args.first().copied().unwrap_or("");
        match self.run(self.ctl_cmd(args), timeout).await {
            Some((true, out)) => Ok(out),
            Some((false, _)) => Err(format!("Soloist {verb}: команда не удалась")),
            None => Err(format!("Soloist {verb}: не ответил")),
        }
    }

    async fn control(&self, args: &[&str]) -> Result<(), String> {
        let verb = args.first().copied().unwrap_or("");
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg(self.control_sh()).args(args);
        without_rseq(&mut cmd);
        match self.run_full(cmd, CALL_TIMEOUT).await {
            Some((st, _, _)) if st.success() => Ok(()),
            // request_state.sh: Soloist не ответил на ctl вовремя, но команду, как правило, принял.
            Some((st, _, _)) if st.code() == Some(124) => Err(format!("control.sh {verb}: {LATE}")),
            Some(_) => Err(format!("control.sh {verb}: команда не удалась")),
            None => Err(format!("control.sh {verb}: не ответил")),
        }
    }

    /// Номер процесса плеера, как его записал `start.sh`.
    pub fn pid(&self) -> Option<String> {
        std::fs::read_to_string(self.dir.join("data/soloist.pid")).ok()
    }

    /// Имя этой колонки как устройства Spotify, если его удалось найти в настройках Soloist.
    pub fn device_name(&self) -> Option<String> {
        device_name_from(&std::fs::read_to_string(self.dir.join("data/settings")).ok()?)
    }

    /// Опрос Soloist с различием «вышел из Spotify» и «не отвечает».
    pub async fn reach(&self) -> Reach {
        let Some((st, out, err)) = self.run_full(self.ctl_cmd(&["now", "--json"]), NOW_TIMEOUT).await else {
            return Reach::Down;
        };
        if st.success() {
            return Reach::Up(parse_now(&String::from_utf8_lossy(&out)));
        }
        let said = format!("{}{}", String::from_utf8_lossy(&out), String::from_utf8_lossy(&err)).to_lowercase();
        if said.contains("not logged in") || st.code() == Some(LOGGED_OUT_CODE) {
            Reach::LoggedOut
        } else {
            Reach::Down
        }
    }

    /// Текущее состояние; Soloist не запущен, завис или вернул мусор — `None`.
    pub async fn now(&self) -> Option<SpotState> {
        parse_now(&self.now_raw().await?)
    }

    /// Как `now`, но отличает «Soloist не отвечает» от «ничего не играет».
    pub async fn probe(&self) -> Probe {
        match self.reach().await {
            Reach::Down => Probe::Down,
            Reach::LoggedOut => Probe::LoggedOut,
            Reach::Up(s) => match s.filter(|s| !s.status.is_empty()) {
                Some(s) => Probe::Active(s),
                None => Probe::Idle,
            },
        }
    }

    /// Что сыграет дальше: сначала очередь человека, затем плейлист.
    pub async fn upcoming(&self, n: usize) -> Option<Vec<SpotState>> {
        let (ok, out) = self.run(self.ctl_cmd(&["queue", &n.to_string(), "--json"]), NOW_TIMEOUT).await?;
        ok.then(|| parse_upcoming(&String::from_utf8_lossy(&out)))
    }

    async fn now_raw(&self) -> Option<String> {
        let (ok, out) = self.run(self.ctl_cmd(&["now", "--json"]), NOW_TIMEOUT).await?;
        ok.then(|| String::from_utf8_lossy(&out).into_owned())
    }

    pub async fn cmd(&self, op: Op) -> Result<(), String> {
        if let Op::Seek(ms) = op {
            return self.ctl(&["seek", &ms.to_string()], CALL_TIMEOUT).await.map(|_| ());
        }
        if let Op::Queue(uri) = &op {
            return self.ctl(&["add-to-queue", uri], CALL_TIMEOUT).await.map(|_| ());
        }
        let mode = |on: bool| if on { "track" } else { "off" };
        if self.control_sh().is_file() {
            return match &op {
                Op::Play(Some(uri)) => self.control(&["play", uri]).await,
                Op::Play(None) | Op::Resume => self.control(&["play"]).await,
                Op::Pause => self.control(&["pause"]).await,
                Op::Next => self.control(&["next"]).await,
                Op::Prev => self.control(&["prev"]).await,
                Op::Shuffle(on) => self.control(&["shuffle", if *on { "on" } else { "off" }]).await,
                Op::Repeat(on) => self.control(&["repeat", mode(*on)]).await,
                Op::Seek(_) | Op::Queue(_) => unreachable!(),
            };
        }
        match &op {
            Op::Play(uri) => {
                self.ctl(&["activate"], CALL_TIMEOUT).await?;
                tokio::time::sleep(ACTIVATE_PAUSE).await;
                match uri {
                    Some(u) => self.ctl(&["play", u], CALL_TIMEOUT).await,
                    None => self.ctl(&["play"], CALL_TIMEOUT).await,
                }
            }
            Op::Resume => {
                self.ctl(&["activate"], CALL_TIMEOUT).await?;
                tokio::time::sleep(ACTIVATE_PAUSE).await;
                self.ctl(&["play"], CALL_TIMEOUT).await
            }
            Op::Pause => self.ctl(&["pause"], CALL_TIMEOUT).await,
            Op::Next => self.ctl(&["next"], CALL_TIMEOUT).await,
            Op::Prev => {
                // «Назад» всегда предыдущий трек: после 3 с первый prev лишь перематывает в начало.
                let raw = self.now_raw().await.unwrap_or_default();
                if parse_now(&raw).is_some_and(|s| s.pos_now() >= PREV_REWIND_MS) {
                    self.ctl(&["prev"], CALL_TIMEOUT).await?;
                    tokio::time::sleep(PREV_PAUSE).await;
                }
                self.ctl(&["prev"], CALL_TIMEOUT).await
            }
            Op::Shuffle(on) => self.ctl(&["shuffle", if *on { "on" } else { "off" }], CALL_TIMEOUT).await,
            Op::Repeat(on) => self.ctl(&["repeat", mode(*on)], CALL_TIMEOUT).await,
            Op::Seek(_) | Op::Queue(_) => unreachable!(),
        }
        .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn address_follows_the_port_soloist_was_started_on() {
        assert_eq!(addr_from(Some("9095\n")), "127.0.0.1:9095");
        for old_package_or_junk in [None, Some(""), Some("0"), Some("99999"), Some("9095; reboot")] {
            assert_eq!(addr_from(old_package_or_junk), "127.0.0.1:9090");
        }
    }

    #[test]
    fn parse_now_reads_track() {
        let s = parse_now(include_str!("../tests/fixtures/now_playing.json")).unwrap();
        assert_eq!(s.status, "paused");
        assert_eq!(s.title, "ONLY POSITIVE");
        assert_eq!(s.artists, "Endspiel, TumaniYO");
        assert_eq!(s.album, "CHAMPION SOUND");
        assert_eq!(s.cover, "https://i.scdn.co/image/large");
        assert_eq!(s.pos_ms, 62762);
        assert_eq!(s.dur_ms, 178614);
        assert!(s.shuffle);
    }
    #[test]
    fn position_goes_on_after_the_answer() {
        let at = |status: &str, speed: u32, later: u64| {
            let json = include_str!("../tests/fixtures/now_playing.json")
                .replacen("\"status\":\"paused\"", &format!("\"status\":\"{status}\""), 1)
                .replacen("\"speed\":0", &format!("\"speed\":{speed}"), 1);
            parse_now(&json).unwrap().pos_at(1_700_000_000_000 + later)
        };
        assert_eq!((at("playing", 1, 2000), at("playing", 0, 2000)), (64_762, 62_762));
        assert_eq!((at("paused", 1, 2000), at("buffering", 1, 2000)), (62_762, 62_762), "звук не идёт");
        assert_eq!(at("playing", 1, 600_000), 178_614, "не дальше конца трека");
    }
    #[test]
    fn device_name_formats() {
        assert_eq!(device_name_from("{\"device_name\":\"Мини 2\"}").as_deref(), Some("Мини 2"));
        assert_eq!(device_name_from("a: 1\ndevice_name = Кухня\n").as_deref(), Some("Кухня"));
        assert_eq!(device_name_from("x=1"), None);
    }
    #[test]
    fn buffering_is_still_playing() {
        let json = include_str!("../tests/fixtures/now_playing.json").replacen("\"status\":\"paused\"", "\"status\":\"buffering\"", 1);
        assert_eq!(parse_now(&json).unwrap().status, "playing");
    }
    #[test]
    fn repeated_track_at_its_end() {
        let at = |pos_ms, repeat: &str| SpotState { status: "playing".into(), repeat: repeat.into(), dur_ms: 290_844, pos_ms, ..Default::default() };
        assert!(!at(289_000, "track").repeat_at_end());
        assert!(SpotState { buffering: true, ..at(289_000, "track") }.repeat_at_end());
        assert!(!SpotState { buffering: true, ..at(150_000, "track") }.repeat_at_end(), "догружает середину");
        assert!(at(293_000, "track").repeat_at_end());
        assert!(!at(404_054, "track").repeat_at_end(), "остановилось давно");
        assert!(!at(293_000, "off").repeat_at_end());
        assert!(!SpotState { status: "paused".into(), ..at(293_000, "track") }.repeat_at_end());
        assert!(!SpotState { dur_ms: 0, ..at(3_000, "track") }.repeat_at_end());
    }
    #[test]
    fn parse_now_rejects_garbage() {
        assert!(parse_now("").is_none());
        assert!(parse_now("error: connection refused").is_none());
        assert!(parse_now("{\"type\":\"playback_state\"}").map_or(true, |s| s.uri.is_empty()));
    }
}
