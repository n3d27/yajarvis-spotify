//! Музыкальный провайдер ядра (RPC `music` и `volume`), свои быстрые фразы и настройки плагина.

use crate::keys::{self, Keys};
use crate::library::{self, Api, LIKED_ID};
use crate::login::{self, Login, OnChange};
use crate::music::{self, Control, Phrase, Req, View, Want};
use crate::pick::Kind;
use crate::relay;
use crate::soloist::{Op, Reach, Soloist, SpotState};
use crate::start::run_start;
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
/// Ядро убивает плагин без перезапуска, если тот хоть раз не ответил в срок (`state` — 3 с,
/// транспорт — 10 с, лайк — 30 с, запуск — 70 с). Наши потолки заметно ниже.
const STATE_BUDGET: Duration = Duration::from_millis(1500);
const TRANSPORT_BUDGET: Duration = Duration::from_secs(5);
const LIKE_BUDGET: Duration = Duration::from_secs(20);
const LIBRARY_BUDGET: Duration = Duration::from_secs(20);
/// Медиатека из кэша, если она не старше этого; кнопка «Обновить» кэш не берёт.
const LIBRARY_FRESH: Duration = Duration::from_secs(300);
/// Список «Дальше» в «Плеере»: сколько треков и как часто его обновлять.
const NEXT_SHOWN: usize = 20;
const NEXT_FRESH: Duration = Duration::from_secs(5);
const PLAY_BUDGET: Duration = Duration::from_secs(55);
/// Кэш состояния Soloist свежий столько; старше — обновляется в фоне.
const FRESH_FOR: Duration = Duration::from_millis(800);
/// Кэш старше этого перед командой обновляем, подождав не дольше `STATE_BUDGET`.
const STALE_AFTER: Duration = Duration::from_secs(5);
/// Сколько держать последнее состояние, пока Soloist отвечает пусто или молчит.
const HOLD_LAST: Duration = Duration::from_secs(15);
/// Ядро спрашивает `state` активного источника раз в секунду; дольше тишины — оно не следит за нами.
const CORE_FOLLOWS_FOR: Duration = Duration::from_secs(4);
/// После «стоп» столько ждём, пока пауза дойдёт до Soloist, прежде чем верить его «играет».
const STOP_GRACE: Duration = Duration::from_secs(3);
/// Запуск считается завершённым, когда Soloist заиграл его, но не дольше этого.
const STARTING_FOR: Duration = Duration::from_secs(8);
/// Сколько ждать запуска, который Soloist принял, но не подтвердил.
const LATE_STARTING_FOR: Duration = Duration::from_secs(120);
/// Громкость не выше этой доли от уровня музыки — ядро приглушило её под разговор (у ядра 0.22).
const DUCK_SHARE: f64 = 0.3;
/// `pause` в первые мгновения приглушения ставит само ядро: услышало «Джарвис». Позже — просит человек.
const DUCK_FRESH: Duration = Duration::from_millis(900);
/// Столько ждём приглушения, если `pause` пришла раньше него; заодно музыка успевает стихнуть.
const PAUSE_SETTLE: Duration = Duration::from_millis(250);
const DUCKED_NOT_PAUSED: &str = "Spotify приглушён, пауза не нужна.";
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
    /// Сколько ждать, пока Soloist заиграет.
    patience: Duration,
}

/// Что плагин помнит о себе сверх Soloist.
#[derive(Default)]
struct Flags {
    /// Когда ядро остановило источник. Сбрасывается любым запуском, а также если Soloist
    /// снова заиграл в обход Джарвиса (мост Алисы, телефон).
    stopped: Option<Instant>,
    starting: Option<Starting>,
    /// Последней была пауза (человека или ядра под разговор): смена трека должна включить музыку.
    paused: bool,
    /// Уровень музыки от ядра без приглушения и последняя присланная громкость.
    music_level: Option<f64>,
    level: Option<f64>,
    /// С какого момента музыка приглушена под разговор.
    ducked: Option<Instant>,
    /// Пауза принята, но ещё не отправлена Soloist: ждём, не приглушение ли это под разговор.
    pausing: bool,
    /// Оказалось приглушением: ядру надо один раз ответить отказом от паузы.
    declined: bool,
}

/// Последний опрос Soloist: ядру отвечаем из него, не дожидаясь Soloist.
#[derive(Clone, Default)]
struct Seen {
    sp: Option<SpotState>,
    /// Когда Soloist последний раз ответил по-настоящему (для `HOLD_LAST`).
    good: Option<Instant>,
    /// Soloist не отвечает или вышел из Spotify: готовая фраза.
    err: Option<String>,
    at: Option<Instant>,
}

#[derive(Default)]
struct Cache {
    seen: Mutex<Seen>,
    /// Опрос уже идёт.
    busy: AtomicBool,
}

/// Что включить: команды Soloist, ожидаемое перемешивание, подпись и uri.
struct Plan {
    ops: Vec<Op>,
    shuffle: Option<bool>,
    label: String,
    uri: String,
}

/// Медиатека, которую уже показывали панели.
#[derive(Default)]
struct Shelf {
    library: Option<(Instant, Value)>,
    /// Лайки, самые новые первыми: по ним панель рисует сердечки.
    liked: Option<(Instant, Vec<Value>)>,
    liked_ids: Vec<String>,
    /// Что играет дальше: для какого трека и когда узнали.
    next: Vec<Value>,
    next_for: Option<(String, Instant)>,
}

impl Shelf {
    fn set_liked(&mut self, tracks: Vec<Value>) {
        self.liked_ids = tracks.iter().filter_map(|t| t["ID"].as_str().map(String::from)).collect();
        self.liked = Some((Instant::now(), tracks));
    }

    /// Лайк поставили или сняли: список загрузим заново, а сердечко меняем сразу.
    fn mark(&mut self, uri: &str, on: bool) {
        self.liked_ids.retain(|u| u != uri);
        if on {
            self.liked_ids.insert(0, uri.to_string());
        }
        self.liked = None;
        self.library = None;
    }

    /// Название плейлиста или альбома, который панель включает по ссылке.
    fn title(&self, uri: &str) -> Option<String> {
        let (_, lib) = self.library.as_ref()?;
        let rows = ["playlists", "albums"].iter().filter_map(|k| lib[*k].as_array()).flatten();
        rows.filter(|r| r["ID"] == uri).find_map(|r| r["Title"].as_str().map(String::from))
    }
}

fn fresh<T: Clone>(slot: &Option<(Instant, T)>, refresh: bool) -> Option<T> {
    slot.as_ref().filter(|(at, _)| !refresh && at.elapsed() < LIBRARY_FRESH).map(|(_, v)| v.clone())
}

#[derive(Clone)]
struct Shared {
    ctx: Arc<Ctx>,
    flags: Arc<Mutex<Flags>>,
    cache: Arc<Cache>,
    shelf: Arc<Mutex<Shelf>>,
    /// Команды Soloist по очереди, в фоне: ответ ядру не ждёт их.
    queue: tokio::sync::mpsc::UnboundedSender<(Arc<Soloist>, Op)>,
    /// Когда ядро последний раз спрашивало `state`: так оно следит за активным источником.
    polled: Arc<Mutex<Option<Instant>>>,
    /// Что последним сказали ядру в `state`: активен ли Spotify (для журнала).
    reported_active: Arc<AtomicBool>,
    /// Звук Soloist идёт через плагин: `volume` ядра задаёт его громкость, как у YouTube.
    relay: Option<relay::Volume>,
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

    async fn start(&self, plan: Plan) -> Result<Plan, String> {
        let c = &self.ctx;
        if let Some(r) = self.seen_fresh().await.err {
            return Err(r);
        }
        {
            let mut f = self.flags.lock().unwrap();
            f.stopped = None;
            f.paused = false;
            f.pausing = false;
            f.starting = Some(Starting { label: plan.label.clone(), uri: plan.uri.clone(), at: Instant::now(), patience: STARTING_FOR });
        }
        match run_start(c.soloist.clone(), plan.ops.clone(), plan.shuffle).await {
            Ok(()) => Ok(plan),
            // Soloist принял запуск, но завис: ждём его дольше, а ядро продолжает следить за Spotify.
            Err(e) if crate::soloist::is_late(&e) => {
                eprintln!("spotify-плагин: {e}; жду, пока заиграет «{}»", plan.label);
                if let Some(s) = self.flags.lock().unwrap().starting.as_mut() {
                    s.patience = LATE_STARTING_FOR;
                }
                Ok(plan)
            }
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

    /// Опросить Soloist и запомнить ответ. Параллельно идёт не больше одного опроса.
    async fn refresh(&self) {
        if self.cache.busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let c = &self.ctx;
        let reach = c.soloist.reach().await;
        let logged_out = matches!(reach, Reach::LoggedOut);
        let now = Instant::now();
        let mut seen = match reach {
            Reach::Up(sp) => Seen { sp: sp.filter(|s| !s.status.is_empty()), err: None, at: Some(now), good: None },
            other => Seen { sp: None, err: c.unreachable_reply(&other), at: Some(now), good: None },
        };
        let mut cached = self.cache.seen.lock().unwrap();
        if seen.sp.is_some() {
            seen.good = Some(now);
        } else if let (Some(last), Some(good)) = (cached.sp.clone(), cached.good)
            && good.elapsed() < HOLD_LAST
            && !logged_out
        {
            // Пустой ответ или молчание Soloist сразу после команды — не остановка: ядро 0.10.39
            // снимает источник по первому `active:false` и обратно его не подхватывает.
            seen.sp = Some(last);
            seen.err = None;
            seen.good = Some(good);
        }
        *cached = seen;
        drop(cached);
        self.cache.busy.store(false, Ordering::Release);
    }

    /// Состояние без ожидания: из кэша; несвежий кэш обновляется в фоне.
    fn seen(&self) -> Seen {
        let seen = self.cache.seen.lock().unwrap().clone();
        if seen.at.is_none_or(|t| t.elapsed() >= FRESH_FOR) {
            let me = self.clone();
            tokio::spawn(async move { me.refresh().await });
        }
        seen
    }

    /// Как `seen`, но пустой или старый кэш сначала обновляет, ожидая не дольше `STATE_BUDGET`.
    async fn seen_fresh(&self) -> Seen {
        self.seen_within(STALE_AFTER).await
    }

    /// Как `seen_fresh`, но кэш старше `age` считается старым.
    async fn seen_within(&self, age: Duration) -> Seen {
        let stale = self.cache.seen.lock().unwrap().at.is_none_or(|t| t.elapsed() >= age);
        if stale {
            let me = self.clone();
            let _ = tokio::time::timeout(STATE_BUDGET, tokio::spawn(async move { me.refresh().await })).await;
        }
        self.seen()
    }

    /// Поправить кэш сразу после команды, не дожидаясь опроса.
    fn assume(&self, status: &str) {
        if let Some(sp) = self.cache.seen.lock().unwrap().sp.as_mut() {
            sp.status = status.into();
        }
    }

    /// Команда Soloist в очередь. Ошибка — только если Soloist заведомо недоступен.
    async fn transport(&self, op: Op) -> Result<(), String> {
        if let Some(e) = self.seen_fresh().await.err {
            return Err(e);
        }
        match &op {
            Op::Pause => {
                self.assume("paused");
                let mut f = self.flags.lock().unwrap();
                f.paused = true;
                f.starting = None;
            }
            Op::Resume | Op::Play(_) => {
                self.assume("playing");
                self.flags.lock().unwrap().paused = false;
            }
            _ => {}
        }
        let _ = self.queue.send((self.ctx.soloist.clone(), op));
        Ok(())
    }

    /// Пауза. Со звуком через плагин динамик не занят, и под разговор ядру хватает приглушения:
    /// на такую `pause` отвечаем отказом, как встроенный YouTube, который ядро не останавливает.
    /// Ядро сначала приглушает музыку, потом шлёт `pause`, но порядок бывает и обратным.
    async fn pause(&self) -> Result<Done, String> {
        let playing = self.seen_fresh().await.sp.is_some_and(|sp| sp.status == "playing");
        let wait = {
            let mut f = self.flags.lock().unwrap();
            f.declined = false;
            if self.relay.is_none() || !playing || f.starting.is_some() {
                false
            } else if f.ducked.is_some_and(|t| t.elapsed() < DUCK_FRESH) {
                return Err(DUCKED_NOT_PAUSED.into());
            } else {
                f.pausing = f.ducked.is_none();
                f.pausing
            }
        };
        if !wait {
            return self.transport(Op::Pause).await.map(|()| Done::Value(json!(true)));
        }
        if let Some(vol) = &self.relay {
            vol.set(0.0);
        }
        let me = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(PAUSE_SETTLE).await;
            if !std::mem::take(&mut me.flags.lock().unwrap().pausing) {
                return;
            }
            if let Err(e) = me.transport(Op::Pause).await {
                eprintln!("spotify-плагин: пауза: {e}");
            }
            // Громкость вернём, когда Soloist уже замолчал: включить музыку могут и мимо ядра.
            tokio::time::sleep(STOP_GRACE).await;
            me.restore_level();
        });
        Ok(Done::Value(json!(true)))
    }

    /// Ждавшая пауза больше не нужна: музыку включили или сменили.
    fn cancel_pause(&self) {
        if std::mem::take(&mut self.flags.lock().unwrap().pausing) {
            self.restore_level();
        }
    }

    /// Громкость, которую последней прислало ядро.
    fn restore_level(&self) {
        let level = self.flags.lock().unwrap().level;
        if let Some(vol) = &self.relay {
            vol.set(level.map_or(relay::NORMAL, |v| v as f32));
        }
    }

    /// Следующий или предыдущий трек. С паузы — ещё и включить: ядро 0.11 ставит паузу само, пока
    /// слушает «следующий», а после смены трека музыку уже не возвращает.
    async fn skip(&self, op: Op) -> Result<(), String> {
        self.cancel_pause();
        let paused = self.flags.lock().unwrap().paused
            || self.seen_fresh().await.sp.is_some_and(|sp| sp.status == "paused");
        self.transport(op).await?;
        if paused {
            self.flags.lock().unwrap().stopped = None;
            self.transport(Op::Resume).await?;
        }
        Ok(())
    }

    async fn like(&self, on: bool, id: &str) -> Result<(), String> {
        let c = &self.ctx;
        if !c.keys.has_user() {
            return Err(NO_KEYS.into());
        }
        let uri = if id.starts_with("spotify:track:") {
            id.to_string()
        } else {
            let seen = self.seen_fresh().await;
            if let Some(e) = seen.err {
                return Err(e);
            }
            match seen.sp {
                Some(sp) => sp.uri,
                None => return Err(NOTHING.into()),
            }
        };
        web::like(&c.keys, &uri, on, &c.store).await.map_err(|e| fail(&e))?;
        self.shelf.lock().unwrap().mark(&uri, on);
        Ok(())
    }

    /// Обновить в фоне список «Дальше», если сменился трек или прошло `NEXT_FRESH`.
    fn refresh_next(&self, uri: &str) {
        {
            let mut shelf = self.shelf.lock().unwrap();
            if shelf.next_for.as_ref().is_some_and(|(u, at)| u == uri && at.elapsed() < NEXT_FRESH) {
                return;
            }
            shelf.next_for = Some((uri.to_string(), Instant::now()));
        }
        let me = self.clone();
        tokio::spawn(async move {
            if let Some(list) = me.ctx.soloist.upcoming(NEXT_SHOWN).await {
                me.shelf.lock().unwrap().next = list.iter().map(music::track).collect();
            }
        });
    }

    /// Медиатека и треки для «Плеера» панели.
    async fn library(&self, refresh: bool) -> Result<Value, String> {
        let c = &self.ctx;
        if !c.keys.has_user() {
            return Ok(json!({"playlists": [], "error": library::RELOGIN}));
        }
        if let Some(v) = fresh(&self.shelf.lock().unwrap().library, refresh) {
            return Ok(v);
        }
        let base = web::Base::default();
        let v = Api { keys: &c.keys, base: &base, store: &c.store }.library().await.map_err(|e| fail(&e))?;
        self.shelf.lock().unwrap().library = Some((Instant::now(), v.clone()));
        Ok(v)
    }

    async fn items(&self, id: &str, refresh: bool) -> Result<Value, String> {
        let c = &self.ctx;
        if !c.keys.has_user() {
            return Err(NO_KEYS.into());
        }
        if id == LIKED_ID && let Some(v) = fresh(&self.shelf.lock().unwrap().liked, refresh) {
            return Ok(json!({"tracks": v}));
        }
        let base = web::Base::default();
        let list = Api { keys: &c.keys, base: &base, store: &c.store }.items(id).await.map_err(|e| fail(&e))?;
        if id == LIKED_ID {
            self.shelf.lock().unwrap().set_liked(list.clone());
        }
        Ok(json!({"tracks": list}))
    }

    fn view(&self, sp: Option<&SpotState>) -> View {
        let mut f = self.flags.lock().unwrap();
        // Запуск закончен, когда Soloist играет его (трек или контекст), или по времени.
        let done = f.starting.as_ref().is_some_and(|s| {
            s.at.elapsed() >= s.patience
                || sp.is_some_and(|sp| sp.status == "playing" && (sp.uri == s.uri || sp.context == s.uri))
        });
        if done {
            f.starting = None;
        }
        // Наша пауза уже дошла до Soloist; если он играет — его включил кто-то другой.
        if f.stopped.is_some_and(|at| at.elapsed() >= STOP_GRACE) && sp.is_some_and(|sp| sp.status == "playing") {
            f.stopped = None;
        }
        View {
            stopped: f.stopped.is_some(),
            pausing: f.pausing,
            starting: f.starting.as_ref().map(|s| if s.label.is_empty() { "Spotify".into() } else { format!("«{}»", s.label) }),
        }
    }

    fn remote(&self) -> Value {
        let sp = self.seen().sp;
        let view = self.view(sp.as_ref());
        let mut state = music::remote(sp.as_ref(), &view);
        if view.pausing {
            // Ядро 0.11 на это поле переспрашивает, а не считает паузу состоявшейся.
            state["pcm_released"] = json!(false);
        }
        state
    }

    /// RPC `music`: `{value, state}` или `{error, state}`. Всегда укладывается в срок ядра.
    async fn music(&self, params: &Value) -> Value {
        let op = params.get("op").and_then(Value::as_str).unwrap_or("").to_string();
        if !matches!(op.as_str(), "state" | "snapshot") {
            eprintln!("spotify-плагин: ядро: {op}");
        }
        let out = self.music_inner(params).await;
        // Ядро снимает Spotify с активных, как только увидит active:false: запишем, когда это было.
        if let Some(active) = out.get("state").and_then(|s| s.get("active")).and_then(Value::as_bool)
            && self.reported_active.swap(active, Ordering::AcqRel) != active
        {
            eprintln!("spotify-плагин: ядру: {} (на «{op}»)", if active { "Spotify активен" } else { "Spotify не активен" });
        }
        out
    }

    async fn music_inner(&self, params: &Value) -> Value {
        let req = music::parse(params);
        let budget = match &req {
            Req::State | Req::Snapshot => STATE_BUDGET,
            Req::Like { .. } => LIKE_BUDGET,
            Req::Library { .. } | Req::Items { .. } | Req::Search { .. } => LIBRARY_BUDGET,
            Req::Play { .. } | Req::PlayId { .. } | Req::PlayLiked { .. } | Req::PlayPlaylist { .. } | Req::Related | Req::Enqueue { .. } => PLAY_BUDGET,
            _ => TRANSPORT_BUDGET,
        };
        let out = tokio::time::timeout(budget, self.op(req)).await.unwrap_or_else(|_| Err(fail("слишком долго")));
        match out {
            Ok(Done::Raw(v)) => v,
            Ok(Done::Value(value)) => json!({"value": value, "state": self.remote()}),
            Err(e) => json!({"error": e, "state": self.remote()}),
        }
    }

    async fn op(&self, req: Req) -> Result<Done, String> {
        let out: Result<Value, String> = match req {
            Req::State => {
                *self.polled.lock().unwrap() = Some(Instant::now());
                // Первый опрос после запуска подождём: иначе ядро решит, что ничего не играет.
                if self.cache.seen.lock().unwrap().at.is_none() {
                    self.seen_fresh().await;
                }
                if std::mem::take(&mut self.flags.lock().unwrap().declined) {
                    return Err(DUCKED_NOT_PAUSED.into());
                }
                return Ok(Done::Raw(json!({"state": self.remote()})));
            }
            Req::Snapshot => {
                let seen = self.seen_fresh().await;
                let view = self.view(seen.sp.as_ref());
                if let Some(sp) = &seen.sp {
                    self.refresh_next(&sp.uri);
                }
                let mut v = {
                    let shelf = self.shelf.lock().unwrap();
                    let liked = self.ctx.keys.has_user().then_some(shelf.liked_ids.as_slice());
                    music::snapshot(seen.sp.as_ref(), &view, liked, &shelf.next)
                };
                if let Some(e) = seen.err {
                    v["error"] = json!(e);
                }
                return Ok(Done::Raw(json!({"value": v})));
            }
            Req::Library { refresh } => self.library(refresh).await,
            Req::Items { id, refresh } => self.items(&id, refresh).await,
            Req::Search { query } => {
                let found = library::search(&self.ctx.keys, &web::Base::default(), &query).await;
                found.map(|items| json!({"items": items})).map_err(|e| fail(&e))
            }
            Req::Suggest => Ok(json!({"suggestions": []})),
            Req::Play { query } if query.is_empty() => Err("Что включить в Spotify?".into()),
            Req::Play { query } if library::is_uri(&query) => {
                let title = self.shelf.lock().unwrap().title(&query).unwrap_or_default();
                self.start(Plan::new(query, title, None)).await.map(Plan::track)
            }
            Req::Play { query } => {
                let want = music::want_of(&query);
                let query = if matches!(want, Want::Find(_)) { query } else { String::new() };
                self.play(want, &query).await.map(Plan::track)
            }
            Req::PlayId { id, title } if id.starts_with("spotify:") => {
                self.start(Plan::new(id, title, None)).await.map(Plan::track)
            }
            Req::PlayId { .. } => Err(UNKNOWN.into()),
            Req::PlayLiked { shuffle } => {
                let want = if shuffle { Want::LikedShuffle } else { Want::Liked };
                self.play(want, "").await.map(Plan::track)
            }
            Req::PlayPlaylist { id, shuffle, .. } if id == LIKED_ID => {
                self.play(if shuffle { Want::LikedShuffle } else { Want::Liked }, "").await.map(Plan::track)
            }
            Req::PlayPlaylist { id, query, shuffle } => {
                let plan = if id.starts_with("spotify:") {
                    let title = self.shelf.lock().unwrap().title(&id).unwrap_or(query);
                    Ok(Plan::new(id, title, Some(shuffle)))
                } else {
                    self.plan(Want::Find(Kind::Playlist), &query).await.map(|p| p.with_shuffle(shuffle))
                };
                match plan {
                    Ok(p) => self.start(p).await.map(Plan::track),
                    Err(e) => Err(e),
                }
            }
            // Голосовое «следующий» ядро шлёт как `related`: пока Spotify играет — следующий трек.
            Req::Related if self.seen_fresh().await.sp.is_some_and(|s| matches!(s.status.as_str(), "playing" | "paused")) => {
                // Ядро делает из ответа на `related` фразу «Включил «…».»; готовая фраза идёт как есть.
                self.skip(Op::Next).await.map(|()| json!("Включил следующий трек."))
            }
            Req::Related => self.play(Want::Wave, "").await.map(Plan::track),
            Req::Enqueue { query, title } if library::is_uri(&query) => {
                let track = json!({"ID": query, "Title": title, "Url": music::link(&query)});
                self.transport(Op::Queue(query)).await.map(|()| track)
            }
            Req::Enqueue { query, .. } => match self.plan(Want::Find(Kind::Track), &query).await {
                Ok(p) => self.transport(Op::Queue(p.uri.clone())).await.map(|()| p.track()),
                Err(e) => Err(e),
            },
            Req::Pause => return self.pause().await,
            Req::Resume => {
                self.cancel_pause();
                self.flags.lock().unwrap().stopped = None;
                self.transport(Op::Resume).await.map(|()| json!(true))
            }
            Req::Stop => {
                {
                    let mut f = self.flags.lock().unwrap();
                    f.stopped = Some(Instant::now());
                    f.pausing = false;
                    f.starting = None;
                }
                // Источник уже сменился: молчащий Soloist — не ошибка.
                if let Err(e) = self.transport(Op::Pause).await {
                    eprintln!("spotify-плагин: stop: {e}");
                }
                Ok(json!(true))
            }
            Req::Next => self.skip(Op::Next).await.map(|()| json!(true)),
            Req::Prev => self.skip(Op::Prev).await.map(|()| json!(true)),
            Req::Seek { delta, abs } => {
                let pos = self.seen().sp.map_or(0, |s| s.pos_ms);
                match music::seek_target(pos, delta, abs) {
                    Some(ms) => self.transport(Op::Seek(ms)).await.map(|()| json!(true)),
                    None => Err(UNKNOWN.into()),
                }
            }
            Req::Repeat(on) => self.transport(Op::Repeat(on)).await.map(|()| json!(true)),
            Req::Like { on, id } => self.like(on, &id).await.map(|()| json!(true)),
            Req::Unknown(_) => Err(UNKNOWN.into()),
        };
        out.map(Done::Value)
    }

    /// RPC `volume`: громкость музыки от ядра (ползунок «Громкость музыки»). Действует, когда звук
    /// идёт через плагин. По резкому падению громкости узнаём, что начался разговор (см. `pause`).
    /// Громкость Soloist не трогаем: volsync.sh на колонке связывает её с громкостью Алисы.
    fn volume(&self, params: &Value) {
        let Some(v) = params.get("v").and_then(Value::as_f64) else { return };
        eprintln!("spotify-плагин: громкость от ядра {v}");
        {
            let mut f = self.flags.lock().unwrap();
            f.level = Some(v);
            if f.music_level.is_some_and(|m| v <= m * DUCK_SHARE) {
                f.ducked.get_or_insert_with(Instant::now);
                f.declined = std::mem::take(&mut f.pausing);
            } else {
                f.music_level = Some(v);
                f.ducked = None;
            }
            if f.pausing {
                return;
            }
        }
        self.restore_level();
    }

    /// Следит ли ядро за Spotify сейчас.
    fn core_follows(&self) -> bool {
        self.polled.lock().unwrap().is_some_and(|at| at.elapsed() < CORE_FOLLOWS_FOR)
    }

    /// «Лайк», «дальше», «что играет»… когда Soloist играет, а ядро об этом не знает
    /// (Spotify включили мостом Алисы или с телефона). Ответ несёт `state`: ядро снова следит за Spotify.
    async fn control(&self, c: Control) -> Option<Value> {
        if self.core_follows() {
            return None;
        }
        let sp = tokio::time::timeout(PLAY_REACH_BUDGET, self.seen_within(Duration::ZERO)).await.ok()?.sp?;
        let wanted = if c == Control::Resume { "paused" } else { "playing" };
        if sp.status != wanted {
            return None;
        }
        let state = music::remote(Some(&sp), &self.view(Some(&sp)));
        if state["active"] != true {
            return None;
        }
        let soloist = self.ctx.soloist.clone();
        let answer = match c {
            Control::Like(_) if !self.ctx.keys.has_user() => NO_KEYS.to_string(),
            Control::Like(on) => {
                let me = self.clone();
                tokio::spawn(async move {
                    if let Err(e) = me.like(on, "").await {
                        eprintln!("spotify-плагин: лайк: {e}");
                    }
                });
                if on { "Добавил в любимые." } else { "Убрал из любимых." }.to_string()
            }
            Control::What => state["status"].as_str().unwrap_or("").to_string(),
            Control::Pause => {
                self.flags.lock().unwrap().paused = true;
                let _ = self.queue.send((soloist, Op::Pause));
                "Пауза.".into()
            }
            Control::Resume => {
                self.flags.lock().unwrap().paused = false;
                let _ = self.queue.send((soloist, Op::Resume));
                "Продолжаю.".into()
            }
            Control::Next => {
                let _ = self.queue.send((soloist, Op::Next));
                "Переключаю.".into()
            }
            Control::Prev => {
                let _ = self.queue.send((soloist, Op::Prev));
                "Назад.".into()
            }
        };
        Some(json!({"handled": true, "answer": answer, "state": state}))
    }

    /// Свои быстрые фразы: отвечают сразу, работа идёт в фоне. `None` — не наша фраза.
    async fn command(&self, text: &str) -> Option<Value> {
        let text = normalize(text);
        if let Some(c) = music::control(&text) {
            return self.control(c).await;
        }
        match music::phrase(&text)? {
            Phrase::Shuffle(on) => {
                // Только пока играет Spotify: иначе «перемешай» не наше.
                if self.flags.lock().unwrap().stopped.is_some() {
                    return None;
                }
                let sp = tokio::time::timeout(PLAY_REACH_BUDGET, self.seen_within(Duration::ZERO)).await.ok()?.sp?;
                if sp.status != "playing" {
                    return None;
                }
                let _ = self.queue.send((self.ctx.soloist.clone(), Op::Shuffle(on)));
                let answer = if on { "Перемешал." } else { "Включил по порядку." };
                Some(json!({"handled": true, "answer": answer}))
            }
            Phrase::Play { want, query } => {
                if self.ctx.missing_keys(want) {
                    return Some(json!({"handled": true, "answer": NO_KEYS}));
                }
                // Играть нечем — говорим сразу, не обещая «Включаю». Не уложились в бюджет — null.
                let seen = tokio::time::timeout(PLAY_REACH_BUDGET, self.seen_fresh()).await.ok()?;
                if let Some(r) = seen.err {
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
                    f.stopped = None;
                    f.starting = Some(Starting { label, uri: String::new(), at: Instant::now(), patience: STARTING_FOR });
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

/// Результат операции: готовый ответ ядру или `value` к нему.
enum Done {
    Raw(Value),
    Value(Value),
}

/// Исполнитель очереди команд Soloist: по одной, по порядку, затем опрос состояния.
fn spawn_queue(cache: Arc<Cache>) -> tokio::sync::mpsc::UnboundedSender<(Arc<Soloist>, Op)> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Arc<Soloist>, Op)>();
    tokio::spawn(async move {
        while let Some((soloist, op)) = rx.recv().await {
            if let Err(e) = soloist.cmd(op).await {
                eprintln!("spotify-плагин: {e}");
            }
            if rx.is_empty() {
                // Свежее состояние после серии команд, мимо `busy`: опрос мог начаться до команды.
                let sp = soloist.now().await.filter(|s| !s.status.is_empty());
                let mut seen = cache.seen.lock().unwrap();
                // Пустой ответ сразу после команды — не остановка (см. `HOLD_LAST`): им не затираем.
                if seen.err.is_none() && sp.is_some() {
                    seen.sp = sp;
                    seen.at = Some(Instant::now());
                    seen.good = seen.at;
                }
            }
        }
    });
    tx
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

/// Ретранслятор, если он настроен: команды входа и выхода. Тесты подменяют их через env.
fn relay_setup(settings: &Map<String, Value>) -> Option<(Vec<String>, Vec<String>)> {
    let split = |cmd: String| cmd.split_whitespace().map(String::from).collect::<Vec<_>>();
    let aplay = std::env::var("JARVIS_SPOTIFY_APLAY").map(split).unwrap_or_else(|_| relay::aplay_command());
    match std::env::var("JARVIS_SPOTIFY_CAPTURE") {
        Ok(cmd) => Some((split(cmd), aplay)),
        Err(_) => relay::available(std::path::Path::new(&keys::soloist_dir(settings))).then(|| (relay::capture_command(), aplay)),
    }
}

pub struct SpotifyPlugin {
    state: Arc<Mutex<Shared>>,
    relay: Option<tokio::task::JoinHandle<()>>,
    login: Arc<Login>,
    server: Mutex<Option<tokio::task::JoinHandle<()>>>,
    names: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl SpotifyPlugin {
    pub fn new(settings: &Map<String, Value>) -> Self {
        let cache = Arc::new(Cache::default());
        let (relay_volume, relay_task) = match relay_setup(settings) {
            Some((capture, aplay)) => {
                let v = relay::Volume::default();
                eprintln!("spotify-плагин: звук Spotify через плагин");
                (Some(v.clone()), Some(relay::spawn(capture, v, aplay)))
            }
            None => (None, None),
        };
        let state = Arc::new(Mutex::new(Shared {
            ctx: Arc::new(Ctx::build(settings, None)),
            flags: Arc::new(Mutex::new(Flags::default())),
            cache: cache.clone(),
            shelf: Arc::new(Mutex::new(Shelf::default())),
            queue: spawn_queue(cache),
            relay: relay_volume,
            polled: Arc::new(Mutex::new(None)),
            reported_active: Arc::new(AtomicBool::new(false)),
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
        let p = SpotifyPlugin { state, relay: relay_task, login, server: Mutex::new(None), names: Mutex::new(None) };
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
            ctx
        };
        self.apply_login_page(flag(settings, "login_page", false));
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
    /// Короткий адрес для входа из карточки. Если страница входа выключена, порт открыт
    /// только на время входа и только для этого адреса.
    fn open_short_link(&self) {
        let ip = login::pick_lan_ip(&login::interfaces());
        let mut server = self.server.lock().unwrap();
        if server.as_ref().is_none_or(|h| h.is_finished()) {
            let addr = SocketAddr::from((Ipv4Addr::UNSPECIFIED, login::PORT));
            match login::bind(addr).and_then(|l| login::serve(self.login.clone(), l)) {
                Ok((_, h)) => {
                    let (stop, login) = (h.abort_handle(), self.login.clone());
                    tokio::spawn(async move {
                        // Закрываем, когда ссылка устарела, если страницу входа за это время не включили.
                        loop {
                            tokio::time::sleep(Duration::from_secs(60)).await;
                            if login.page_is_open() {
                                return;
                            }
                            if login.go_target(Instant::now()).is_none() {
                                stop.abort();
                                return;
                            }
                        }
                    });
                    self.login.set_page(false);
                    *server = Some(h);
                }
                Err(e) => {
                    eprintln!("spotify-плагин: короткий адрес входа не открылся: {e}");
                    self.login.set_short(None);
                    return;
                }
            }
        }
        self.login.set_short(ip.map(|ip| format!("http://{ip}:{}/go", login::PORT)));
    }

    fn apply_login_page(&self, want: bool) {
        self.login.set_page(want);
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
        let login = self.login.clone();
        if method == "panel.action" && params.get("action").and_then(Value::as_str) == Some("login") {
            self.open_short_link();
        }
        Box::pin(async move {
            match method.as_str() {
                // Кнопки карточки плагина в панели. Значения полей в журнал не пишем.
                "panel.action" => {
                    let get = |k: &str| params.get(k).and_then(Value::as_str).unwrap_or("");
                    let act = login.card_action(get("action"), get("step"), get("value"), Instant::now());
                    let late = json!({"message": "Spotify не ответил вовремя. Попробуйте ещё раз."});
                    Ok(tokio::time::timeout(LIBRARY_BUDGET, act).await.unwrap_or(late))
                }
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
        if let Some(h) = &self.relay {
            h.abort();
        }
        if let Some(h) = self.server.lock().unwrap().take() {
            h.abort();
        }
        if let Some(h) = self.names.lock().unwrap().take() {
            h.abort();
        }
    }
}
