//! Музыкальный провайдер ядра (RPC `music` и `volume`), свои быстрые фразы и настройки плагина.

use crate::keys::{self, Keys};
use crate::login::{self, Login, OnChange};
use crate::music::{self, Phrase, Req, View, Want};
use crate::pick::Kind;
use crate::soloist::{Op, Reach, Soloist, SpotState};
use crate::talk::{Mark, Talk, run_start};
use crate::web;
use jarvis_plugin_sdk::{Map, Plugin, Response, Value, json};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Ядро убивает плагин, не уложившийся в 2 с, и не перезапускает его: держим запас.
const COMMAND_BUDGET: Duration = Duration::from_millis(1500);
/// Проверка Soloist перед быстрым запуском внутри `COMMAND_BUDGET`.
const PLAY_REACH_BUDGET: Duration = Duration::from_millis(1100);
/// Ядро ждёт `state` и `snapshot` 3 с и опрашивает раз в секунду: отвечаем раньше, хоть из кэша.
const STATE_BUDGET: Duration = Duration::from_millis(2500);
/// Запуск считается завершённым, когда Soloist заиграл его, но не дольше этого.
const STARTING_FOR: Duration = Duration::from_secs(8);
const NO_KEYS: &str = "Spotify не ответил: нет ключей.";
const NOTHING: &str = "Spotify сейчас ничего не играет.";
const SOLOIST_DOWN: &str = "Spotify не отвечает: Soloist не запущен или не установлен.";
const LOGGED_OUT_PREFIX: &str = "Spotify на колонке не в сети: откройте Spotify на телефоне и выберите ";
const LOGGED_OUT_TAIL: &str = " — один раз, дальше колонка войдёт сама.";
const UNKNOWN: &str = "Spotify: неизвестная команда.";
/// Рабочий каталог плагина: здесь лежат `token.json` и `creds.json`.
const DATA_DIR: &str = ".";

/// Короткая причина для «Spotify не ответил: …».
fn short(e: &str) -> String {
    let line = e.lines().next().unwrap_or("").trim().trim_end_matches('.');
    let line: String = line.chars().take(80).collect();
    if line.is_empty() { "ошибка".into() } else { line }
}

fn fail(e: &str) -> String {
    format!("Spotify не ответил: {}.", short(e))
}

/// Всё, что зависит от настроек; при `configure` собирается заново.
struct Ctx {
    keys: Keys,
    soloist: Arc<Soloist>,
    store: PathBuf,
}

impl Ctx {
    /// `soloist` — уже созданный Soloist (если папка не менялась), чтобы не терять его состояние.
    fn build(settings: &Map<String, Value>, soloist: Option<Arc<Soloist>>) -> Ctx {
        let dir = keys::soloist_dir(settings);
        let (keys, _) = Keys::resolve_full(settings, Path::new(&dir), Path::new(DATA_DIR));
        let soloist = soloist.unwrap_or_else(|| Arc::new(Soloist::new(&dir)));
        Ctx { keys, soloist, store: Path::new(DATA_DIR).join(keys::TOKEN_FILE) }
    }

    /// Ответ, если Soloist не может играть: вышел из Spotify или не отвечает.
    fn unreachable_reply(&self, reach: &Reach) -> Option<String> {
        match reach {
            Reach::Up(_) => None,
            Reach::Down => Some(SOLOIST_DOWN.into()),
            Reach::LoggedOut => Some(self.logged_out_reply()),
        }
    }

    fn logged_out_reply(&self) -> String {
        let target = match self.soloist.device_name() {
            Some(n) => format!("устройство «{n}»"),
            None => "эту колонку в списке устройств".into(),
        };
        format!("{LOGGED_OUT_PREFIX}{target}{LOGGED_OUT_TAIL}")
    }

    /// Нужен ли доступ пользователя Web API для этого запроса.
    fn missing_keys(&self, want: Want) -> bool {
        match want {
            Want::Find(_) => !self.keys.can_search(),
            Want::Liked | Want::LikedShuffle => self.keys.liked_uri.is_empty() && !self.keys.has_user(),
            Want::Wave => !self.keys.has_user(),
        }
    }
}

/// Запуск в работе: что включаем, его uri и когда начали.
struct Starting {
    label: String,
    uri: String,
    at: Instant,
}

/// Что плагин помнит о себе сверх Soloist.
#[derive(Default)]
struct Flags {
    /// Ядро остановило источник; сбрасывается любым запуском.
    stopped: bool,
    starting: Option<Starting>,
    /// Последнее известное состояние: ответ ядру, если Soloist не уложился.
    last: Option<SpotState>,
}

/// Что включить: команды Soloist, ожидаемое перемешивание, подпись и uri.
struct Plan {
    ops: Vec<Op>,
    shuffle: Option<bool>,
    label: String,
    uri: String,
}

#[derive(Clone)]
struct Shared {
    ctx: Arc<Ctx>,
    talk: Arc<Talk>,
    flags: Arc<Mutex<Flags>>,
    /// Пауза на время разговора включена в настройках.
    pause_on_talk: Arc<AtomicBool>,
}

impl Shared {
    /// Найти, что играть. Ошибка — готовая фраза.
    async fn plan(&self, want: Want, query: &str) -> Result<Plan, String> {
        let c = &self.ctx;
        if c.missing_keys(want) {
            return Err(NO_KEYS.into());
        }
        let query = query.trim();
        let (uri, label, shuffle) = match want {
            Want::Find(kind) => match web::search(&c.keys, query, kind).await {
                Ok(Some(p)) => (p.uri, p.label, None),
                Ok(None) => return Err(format!("В Spotify не нашёл «{query}».")),
                Err(e) => return Err(fail(&e)),
            },
            Want::Liked | Want::LikedShuffle => match web::liked_uri(&c.keys, &c.store).await {
                Ok(u) => (u, "Любимое".to_string(), Some(want == Want::LikedShuffle)),
                Err(e) => return Err(fail(&e)),
            },
            Want::Wave => match web::wave_uri(&c.keys, &c.store).await {
                Ok(u) => (u, "Рекомендации".to_string(), None),
                Err(e) => return Err(fail(&e)),
            },
        };
        Ok(Plan::new(uri, label, shuffle))
    }

    /// Запуск. Во время разговора не играет сразу, а откладывает на его конец.
    async fn start(&self, plan: Plan) -> Result<Plan, String> {
        let c = &self.ctx;
        if let Some(r) = c.unreachable_reply(&c.soloist.reach().await) {
            return Err(r);
        }
        {
            let mut f = self.flags.lock().unwrap();
            f.stopped = false;
            f.starting = Some(Starting { label: plan.label.clone(), uri: plan.uri.clone(), at: Instant::now() });
        }
        if self.talk.defer_start(plan.ops.clone(), plan.shuffle) {
            self.flags.lock().unwrap().starting = None;
            return Ok(plan);
        }
        match run_start(c.soloist.clone(), plan.ops.clone(), plan.shuffle).await {
            Ok(()) => Ok(plan),
            Err(e) => {
                self.flags.lock().unwrap().starting = None;
                Err(fail(&e))
            }
        }
    }

    async fn play(&self, want: Want, query: &str) -> Result<Plan, String> {
        let plan = self.plan(want, query).await?;
        self.start(plan).await
    }

    /// Простая команда Soloist после проверки, что он может её выполнить.
    async fn transport(&self, op: Op) -> Result<(), String> {
        let c = &self.ctx;
        if let Some(r) = c.unreachable_reply(&c.soloist.reach().await) {
            return Err(r);
        }
        c.soloist.cmd(op).await.map_err(|e| fail(&e))
    }

    async fn like(&self, on: bool, id: &str) -> Result<(), String> {
        let c = &self.ctx;
        if !c.keys.has_user() {
            return Err(NO_KEYS.into());
        }
        let uri = if id.starts_with("spotify:track:") {
            id.to_string()
        } else {
            let reach = c.soloist.reach().await;
            if let Some(r) = c.unreachable_reply(&reach) {
                return Err(r);
            }
            let Reach::Up(Some(SpotState { uri, .. })) = reach else {
                return Err(NOTHING.into());
            };
            uri
        };
        web::like(&c.keys, &uri, on, &c.store).await.map_err(|e| fail(&e))
    }

    /// Состояние Soloist для ядра, не дольше `STATE_BUDGET`; не успел — последнее известное.
    async fn now(&self) -> (Option<SpotState>, Option<String>) {
        let c = &self.ctx;
        match tokio::time::timeout(STATE_BUDGET, c.soloist.reach()).await {
            Ok(Reach::Up(sp)) => {
                let sp = sp.filter(|s| !s.status.is_empty());
                self.flags.lock().unwrap().last = sp.clone();
                (sp, None)
            }
            Ok(other) => {
                self.flags.lock().unwrap().last = None;
                (None, c.unreachable_reply(&other))
            }
            Err(_) => (self.flags.lock().unwrap().last.clone(), None),
        }
    }

    fn view(&self, sp: Option<&SpotState>) -> View {
        let mut f = self.flags.lock().unwrap();
        // Запуск закончен, когда Soloist играет его (трек или контекст), или по времени.
        let done = f.starting.as_ref().is_some_and(|s| {
            s.at.elapsed() >= STARTING_FOR
                || sp.is_some_and(|sp| sp.status == "playing" && (sp.uri == s.uri || sp.context == s.uri))
        });
        if done {
            f.starting = None;
        }
        View {
            held: self.talk.holds(),
            stopped: f.stopped,
            starting: f.starting.as_ref().map(|s| format!("«{}»", s.label)),
        }
    }

    async fn remote(&self) -> Value {
        let (sp, _) = self.now().await;
        music::remote(sp.as_ref(), &self.view(sp.as_ref()))
    }

    /// RPC `music`: `{value, state}` или `{error, state}`.
    async fn music(&self, params: &Value) -> Value {
        let req = music::parse(params);
        let out: Result<Value, String> = match req {
            Req::State => return json!({"state": self.remote().await}),
            Req::Snapshot => {
                let (sp, err) = self.now().await;
                let mut v = music::snapshot(sp.as_ref(), &self.view(sp.as_ref()), self.ctx.keys.has_user());
                if let Some(e) = err {
                    v["error"] = json!(e);
                }
                return json!({"value": v});
            }
            Req::Play { query } if query.is_empty() => Err("Что включить в Spotify?".into()),
            Req::Play { query } => self.play(Want::Find(Kind::Any), &query).await.map(Plan::track),
            Req::PlayId { id } if id.starts_with("spotify:") => {
                self.start(Plan::new(id.clone(), id, None)).await.map(Plan::track)
            }
            Req::PlayId { .. } => Err(UNKNOWN.into()),
            Req::PlayLiked { shuffle } => {
                let want = if shuffle { Want::LikedShuffle } else { Want::Liked };
                self.play(want, "").await.map(Plan::track)
            }
            Req::PlayPlaylist { id, query, shuffle } => {
                let plan = if id.starts_with("spotify:") {
                    Ok(Plan::new(id, query, Some(shuffle)))
                } else {
                    self.plan(Want::Find(Kind::Playlist), &query).await.map(|p| p.with_shuffle(shuffle))
                };
                match plan {
                    Ok(p) => self.start(p).await.map(Plan::track),
                    Err(e) => Err(e),
                }
            }
            Req::Related => self.play(Want::Wave, "").await.map(Plan::track),
            Req::Enqueue { query } => match self.plan(Want::Find(Kind::Track), &query).await {
                Ok(p) => self.transport(Op::Queue(p.uri.clone())).await.map(|()| p.track()),
                Err(e) => Err(e),
            },
            Req::Pause => {
                self.talk.user_paused();
                self.transport(Op::Pause).await.map(|()| json!(true))
            }
            Req::Resume => {
                self.flags.lock().unwrap().stopped = false;
                if self.talk.defer_start(vec![Op::Resume], None) {
                    Ok(json!(true))
                } else {
                    self.transport(Op::Resume).await.map(|()| json!(true))
                }
            }
            Req::Stop => {
                self.talk.user_paused();
                {
                    let mut f = self.flags.lock().unwrap();
                    f.stopped = true;
                    f.starting = None;
                }
                // Источник уже сменился: молчащий Soloist — не ошибка.
                if let Err(e) = self.transport(Op::Pause).await {
                    eprintln!("spotify-плагин: stop: {e}");
                }
                Ok(json!(true))
            }
            Req::Next | Req::Prev => {
                let op = if req == Req::Next { Op::Next } else { Op::Prev };
                // Со стоящей паузы Soloist может начать играть сам: во время разговора ничего
                // не делаем сразу. Смена трека и (если пауза наша) возобновление — на его конец.
                let mut ops = vec![op.clone()];
                if self.talk.paused_by_us() {
                    ops.push(Op::Resume);
                }
                if self.talk.defer_start(ops, None) {
                    Ok(json!(true))
                } else {
                    self.transport(op).await.map(|()| json!(true))
                }
            }
            Req::Seek { delta, abs } => {
                let pos = self.now().await.0.map_or(0, |s| s.pos_ms);
                match music::seek_target(pos, delta, abs) {
                    Some(ms) => self.transport(Op::Seek(ms)).await.map(|()| json!(true)),
                    None => Err(UNKNOWN.into()),
                }
            }
            Req::Repeat(on) => self.transport(Op::Repeat(on)).await.map(|()| json!(true)),
            Req::Like { on, id } => self.like(on, &id).await.map(|()| json!(true)),
            Req::Unknown(_) => Err(UNKNOWN.into()),
        };
        let state = self.remote().await;
        match out {
            Ok(value) => json!({"value": value, "state": state}),
            Err(e) => json!({"error": e, "state": state}),
        }
    }

    /// RPC `volume`: ядро приглушает музыку на время разговора. Мы вместо этого ставим паузу.
    fn volume(&self, params: &Value) {
        if !self.pause_on_talk.load(Ordering::Relaxed) {
            return;
        }
        let Some(talking) = music::ducks(params) else { return };
        let mark = if talking { Mark::Start } else { Mark::End };
        self.talk.handle(mark, self.ctx.soloist.clone());
    }

    /// Свои быстрые фразы: отвечают сразу, работа идёт в фоне. `None` — не наша фраза.
    async fn command(&self, text: &str) -> Option<Value> {
        match music::phrase(&normalize(text))? {
            Phrase::Shuffle(on) => {
                // Только пока играет Spotify: иначе «перемешай» не наше.
                if self.flags.lock().unwrap().stopped {
                    return None;
                }
                let reach = tokio::time::timeout(PLAY_REACH_BUDGET, self.ctx.soloist.reach()).await.ok()?;
                let Reach::Up(Some(sp)) = reach else { return None };
                if sp.status != "playing" && !self.talk.holds() {
                    return None;
                }
                let soloist = self.ctx.soloist.clone();
                tokio::spawn(async move {
                    if let Err(e) = soloist.cmd(Op::Shuffle(on)).await {
                        eprintln!("spotify-плагин: перемешивание не удалось: {e}");
                    }
                });
                let answer = if on { "Перемешал." } else { "Включил по порядку." };
                Some(json!({"handled": true, "answer": answer}))
            }
            Phrase::Play { want, query } => {
                if self.ctx.missing_keys(want) {
                    return Some(json!({"handled": true, "answer": NO_KEYS}));
                }
                // Играть нечем — говорим сразу, не обещая «Включаю». Не уложились в бюджет — null.
                let reach = tokio::time::timeout(PLAY_REACH_BUDGET, self.ctx.soloist.reach()).await.ok()?;
                if let Some(r) = self.ctx.unreachable_reply(&reach) {
                    return Some(json!({"handled": true, "answer": r}));
                }
                let (answer, label) = match want {
                    Want::Liked => ("Включаю любимое в Spotify.".to_string(), "Любимое".to_string()),
                    Want::LikedShuffle => ("Включаю любимое вперемешку в Spotify.".into(), "Любимое".into()),
                    Want::Wave => ("Включаю рекомендации в Spotify.".into(), "Рекомендации".into()),
                    Want::Find(_) => (format!("Ищу «{query}» в Spotify."), query.clone()),
                };
                {
                    let mut f = self.flags.lock().unwrap();
                    f.stopped = false;
                    f.starting = Some(Starting { label, uri: String::new(), at: Instant::now() });
                }
                let state = music::remote(None, &self.view(None));
                let me = self.clone();
                tokio::spawn(async move {
                    if let Err(e) = me.play(want, &query).await {
                        me.flags.lock().unwrap().starting = None;
                        eprintln!("spotify-плагин: запуск не удался: {e}");
                    }
                });
                Some(json!({"handled": true, "answer": answer, "state": state}))
            }
        }
    }
}

impl Plan {
    fn new(uri: String, label: String, shuffle: Option<bool>) -> Plan {
        let mut ops = Vec::new();
        if let Some(on) = shuffle {
            ops.push(Op::Shuffle(on));
        }
        ops.push(Op::Play(Some(uri.clone())));
        Plan { ops, shuffle, label, uri }
    }

    fn with_shuffle(self, on: bool) -> Plan {
        Plan::new(self.uri, self.label, Some(on))
    }

    /// `Track` для ядра.
    fn track(self) -> Value {
        json!({"ID": self.uri, "Title": self.label, "Url": music::link(&self.uri)})
    }
}

/// Как `command_text` ядра: нижний регистр, ё→е, без знаков, без «джарвис».
fn normalize(text: &str) -> String {
    let s = text.to_lowercase().replace('ё', "е");
    let cleaned: String = s.chars().map(|c| if c.is_alphanumeric() || c.is_whitespace() { c } else { ' ' }).collect();
    let n = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    n.strip_prefix("джарвис ").map(str::to_string).unwrap_or(n)
}

fn flag(settings: &Map<String, Value>, key: &str, default: bool) -> bool {
    settings.get(key).and_then(Value::as_bool).unwrap_or(default)
}

pub struct SpotifyPlugin {
    state: Arc<Mutex<Shared>>,
    login: Arc<Login>,
    server: Mutex<Option<tokio::task::JoinHandle<()>>>,
    names: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl SpotifyPlugin {
    pub fn new(settings: &Map<String, Value>) -> Self {
        let state = Arc::new(Mutex::new(Shared {
            ctx: Arc::new(Ctx::build(settings, None)),
            talk: Arc::new(Talk::default()),
            flags: Arc::new(Mutex::new(Flags::default())),
            pause_on_talk: Arc::new(AtomicBool::new(true)),
        }));
        // Страница входа сохранила или удалила данные: пересобрать ключи и сбросить кэши токенов.
        let st = state.clone();
        let on_change: OnChange = Box::new(move |settings| {
            let mut g = st.lock().unwrap();
            let ctx = Ctx::build(settings, Some(g.ctx.soloist.clone()));
            g.ctx = Arc::new(ctx);
            web::reset_tokens();
        });
        let login = Arc::new(Login::new(PathBuf::from(DATA_DIR), settings.clone(), web::Base::default(), on_change));
        let p = SpotifyPlugin { state, login, server: Mutex::new(None), names: Mutex::new(None) };
        p.apply(settings, true);
        p
    }

    fn shared(&self) -> Shared {
        self.state.lock().unwrap().clone()
    }

    /// Подставляет новые настройки.
    fn apply(&self, settings: &Map<String, Value>, announce: bool) {
        self.login.set_settings(settings.clone());
        // Ключи собираем под замком состояния: сохранение со страницы не затрётся старым снимком.
        let ctx = {
            let mut st = self.state.lock().unwrap();
            let ctx = Arc::new(Ctx::build(settings, None));
            if st.ctx.keys != ctx.keys {
                web::reset_tokens();
            }
            st.ctx = ctx.clone();
            st.pause_on_talk.store(flag(settings, "pause_on_talk", true), Ordering::Relaxed);
            ctx
        };
        self.apply_login_page(flag(settings, "login_page", true));
        if announce {
            let keys_ok = ctx.keys.can_search();
            let soloist = ctx.soloist.clone();
            // Опрос Soloist не должен задерживать init: сообщение придёт, когда он ответит.
            tokio::spawn(async move {
                let down = soloist.reach().await == Reach::Down;
                if down {
                    eprintln!("spotify-плагин: Soloist не отвечает");
                }
                if !keys_ok {
                    eprintln!("spotify-плагин: нет ключей");
                } else if !down {
                    eprintln!("spotify-плагин: готов");
                }
            });
        }
    }

    /// Включает или выключает страницу входа. Занятый порт не мешает плагину работать.
    fn apply_login_page(&self, want: bool) {
        let mut server = self.server.lock().unwrap();
        if !want {
            if let Some(h) = server.take() {
                h.abort();
            }
            if let Some(h) = self.names.lock().unwrap().take() {
                h.abort();
            }
            return;
        }
        if server.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }
        let addr = SocketAddr::from((Ipv4Addr::UNSPECIFIED, login::PORT));
        match login::bind(addr).and_then(|l| login::serve(self.login.clone(), l)) {
            Ok((_, h)) => {
                *server = Some(h);
                // Имя пользователя для страницы: в фоне, раз в 10 минут; `GET /` в Spotify не ходит.
                let lg = self.login.clone();
                let n = tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(Duration::from_secs(3)).await;
                        lg.refresh_name().await;
                        tokio::time::sleep(login::NAME_REFRESH).await;
                    }
                });
                if let Some(old) = self.names.lock().unwrap().replace(n) {
                    old.abort();
                }
                eprintln!("{}", login::startup_line(login::pick_lan_ip(&login::interfaces()), login::PORT));
            }
            Err(e) => eprintln!("spotify-плагин: страница входа не запустилась: {e}"),
        }
    }
}

impl Plugin for SpotifyPlugin {
    fn request(&self, method: &str, params: Value) -> Response<'_> {
        let method = method.to_string();
        let sh = self.shared();
        Box::pin(async move {
            match method.as_str() {
                "music" => Ok(sh.music(&params).await),
                "volume" => {
                    sh.volume(&params);
                    Ok(Value::Null)
                }
                "command" => {
                    let text = params.as_str().unwrap_or("");
                    let r = tokio::time::timeout(COMMAND_BUDGET, sh.command(text)).await.ok().flatten();
                    Ok(r.unwrap_or(Value::Null))
                }
                _ => Ok(Value::Null),
            }
        })
    }

    fn tools(&self) -> Vec<Value> {
        Vec::new()
    }

    fn configure(&self, settings: Map<String, Value>) {
        self.apply(&settings, false);
    }

    fn stop(&self) {
        if let Some(h) = self.server.lock().unwrap().take() {
            h.abort();
        }
        if let Some(h) = self.names.lock().unwrap().take() {
            h.abort();
        }
    }
}
