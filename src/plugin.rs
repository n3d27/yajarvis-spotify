//! Музыкальный провайдер ядра (RPC `music` и `volume`), свои быстрые фразы и настройки плагина.

use crate::keys::{self, Keys};
use crate::library::{self, Api, LIKED_ID};
use crate::login::{self, Login, OnChange, Player};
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
/// Как часто мастер входа проверяет, появился ли Soloist.
const PLAYER_WATCH: Duration = Duration::from_secs(4);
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
/// То же, пока Spotify молчит: ядро спрашивает `state` каждую секунду, даже когда музыки нет, а каждый
/// опрос Soloist — запуск программы.
const QUIET_FRESH_FOR: Duration = Duration::from_secs(4);
/// Команде человека кэш молчащего Spotify не старше этого: его могли включить с телефона.
const QUIET_STALE_AFTER: Duration = Duration::from_millis(1500);
/// Сколько держать последнее состояние, пока Soloist отвечает пусто или молчит.
const HOLD_LAST: Duration = Duration::from_secs(15);
/// Ядро спрашивает `state` активного источника раз в секунду; дольше тишины — оно не следит за нами.
const CORE_FOLLOWS_FOR: Duration = Duration::from_secs(4);
/// Как часто проверяем, не потеряло ли ядро Spotify, который снова играет.
const REMIND_EVERY: Duration = Duration::from_secs(2);
/// После «стоп» столько ждём, пока пауза дойдёт до Soloist, прежде чем верить его «играет».
const STOP_GRACE: Duration = Duration::from_secs(3);
/// Дольше этого не держим голос Джарвиса: ядро ждёт паузу 1,4 с, а без подтверждения потом не вернёт музыку.
const RELEASE_WAIT: Duration = Duration::from_secs(1);
/// Ядро отдаёт одну и ту же фразу и плагину, и модели: просьбы ближе этого друг к другу — одна просьба.
const SAME_REQUEST: Duration = Duration::from_secs(5);
const NO_LIKES: &str = "В любимых треках Spotify пока пусто.";
const WHICH_PLAYLIST: &str = "Какой плейлист включить в Spotify? Назовите его.";
/// Запуск считается завершённым, когда Soloist заиграл его, но не дольше этого.
const STARTING_FOR: Duration = Duration::from_secs(8);
/// Сколько ждать запуска, который Soloist принял, но не подтвердил.
const LATE_STARTING_FOR: Duration = Duration::from_secs(120);
/// Ядро ждёт инструмент 15 с и потом убивает плагин.
const TOOL_BUDGET: Duration = Duration::from_secs(12);
/// Дольше свои плейлисты перед запуском не ждём: ищем во всём Spotify.
const OWN_BUDGET: Duration = Duration::from_secs(6);
/// Столько ждём их, когда искать больше негде: «мой плейлист», «включи музыку».
const ONLY_OWN_BUDGET: Duration = Duration::from_secs(15);
const PLAYLISTS_TOOL: &str = "spotify_playlists";
const SHUFFLE_TOOL: &str = "spotify_shuffle";
/// Застрявший повтор перезапускаем не чаще: Soloist нужно время на перемотку.
const RESTART_EVERY: Duration = Duration::from_secs(5);
/// Дольше этого повторяемый трек не стоит в конце сам: он застрял.
const STUCK_AFTER: Duration = Duration::from_millis(1500);
const NO_KEYS: &str = "Сначала войдите в Spotify: в панели откройте Настройки, Плагины, Spotify.";
const NOTHING: &str = "Spotify сейчас ничего не играет.";
const SOLOIST_DOWN: &str = "Spotify не играет: на колонке не найден плеер Soloist. Что делать, написано в настройках плагина Spotify.";
const LOGGED_OUT_PREFIX: &str = "Spotify на колонке не в сети: откройте Spotify на телефоне и выберите ";
const LOGGED_OUT_TAIL: &str = " — один раз, дальше колонка войдёт сама.";
const QUEUE_LIST: &str = "Spotify не умеет ставить в очередь альбом или плейлист целиком. Добавьте треки по одному.";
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
            Want::Music => [Want::Wave, Want::Liked, Want::Find(Kind::Any)].into_iter().all(|w| self.missing_keys(w)),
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
    /// С какого времени повторяемый трек стоит в конце.
    at_end: Option<Instant>,
    /// Когда перезапускали застрявший повтор.
    restarted: Option<Instant>,
    /// Номер последней просьбы, которая решает, что играть. Поиск по фразе, пока он шёл, могла обогнать другая.
    asked: u64,
    /// Когда ядро последний раз просило что-то включить.
    core_asked: Option<Instant>,
    /// Что и когда плагин включил сам, по фразе.
    by_phrase: Option<(String, Instant)>,
}

/// Пауза в работе: с её отправки до опроса после неё. Всё это время музыка для ядра на паузе.
struct Pausing {
    at: Instant,
    /// Soloist выполнил паузу и отпустил динамик.
    released: bool,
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
    /// Ответ с ошибкой («войдите в Spotify», сбой сети) не запоминаем: в следующий раз спросим снова.
    fn set_library(&mut self, v: Value) {
        self.library = v["error"].as_str().unwrap_or("").is_empty().then(|| (Instant::now(), v));
    }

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
    pausing: Arc<Mutex<Option<Pausing>>>,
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
        if want == Want::Find(Kind::Playlist) && let Some((uri, title)) = self.own_playlist(query).await {
            return Ok(Plan::new(uri, title, None));
        }
        let (uri, label, shuffle) = match want {
            Want::Find(kind) => match web::search(&c.keys, query, kind).await {
                Ok(Some(p)) => (p.uri, p.label, None),
                Ok(None) => match self.named_artist(kind, query).await {
                    Some(p) => (p.uri, p.label, None),
                    None => return Err(format!("В Spotify не нашёл «{query}».")),
                },
                Err(e) => return Err(fail(&e)),
            },
            Want::Liked | Want::LikedShuffle => {
                // Пустое «Любимое» Soloist принимает, но играть ему нечего: человек услышал бы тишину.
                let empty = async { c.keys.liked_uri.is_empty() && web::liked_total(&c.keys, &c.store).await == Ok(0) };
                match tokio::join!(web::liked_uri(&c.keys, &c.store), empty) {
                    (_, true) => return Err(NO_LIKES.into()),
                    (Ok(u), _) => (u, "Любимое".to_string(), Some(want == Want::LikedShuffle)),
                    (Err(e), _) => return Err(fail(&e)),
                }
            }
            Want::Wave => match web::wave_uri(&c.keys, &c.store).await {
                Ok(u) => (u, "Рекомендации".to_string(), None),
                Err(e) => return Err(fail(&e)),
            },
            Want::Music => return self.any_music().await,
        };
        Ok(Plan::new(uri, label, shuffle))
    }

    /// Просто музыка: рекомендации по любимым трекам, без них — самый большой плейлист хозяина вперемешку.
    /// Без входа в аккаунт — любимое из настроек, а нет и его — что найдётся.
    async fn any_music(&self) -> Result<Plan, String> {
        let c = &self.ctx;
        let mut last = NO_KEYS.to_string();
        for (want, query) in [(Want::Wave, ""), (Want::LikedShuffle, ""), (Want::Find(Kind::Any), "музыка")] {
            if !c.missing_keys(want) {
                match Box::pin(self.plan(want, query)).await {
                    Ok(plan) => return Ok(plan),
                    Err(e) => last = e,
                }
            }
            if want == Want::Wave && let Some((uri, title)) = self.biggest_playlist().await {
                return Ok(Plan::new(uri, title, Some(true)));
            }
        }
        Err(last)
    }

    async fn biggest_playlist(&self) -> Option<(String, String)> {
        let library = self.library_within(ONLY_OWN_BUDGET).await?;
        let size = |p: &&Value| p["Count"].as_str().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
        let p = library["playlists"].as_array()?.iter().filter(|p| size(p) > 0).max_by_key(size)?;
        Some((p["ID"].as_str()?.to_string(), p["Title"].as_str()?.to_string()))
    }

    /// «Группа Алиса» в общем поиске не нашлась: ищем среди исполнителей, без слова «группа».
    async fn named_artist(&self, kind: Kind, query: &str) -> Option<crate::pick::Pick> {
        let name = crate::pick::artist_name(query).filter(|_| kind == Kind::Any)?;
        web::search(&self.ctx.keys, &name, Kind::Artist).await.ok()?
    }

    /// Плейлист из медиатеки хозяина: он важнее чужого с тем же названием.
    async fn own_playlist(&self, query: &str) -> Option<(String, String)> {
        let wait = if crate::pick::own_words(query).is_empty() { ONLY_OWN_BUDGET } else { OWN_BUDGET };
        let library = self.library_within(wait).await?;
        let found = crate::pick::own(query, library["playlists"].as_array()?)?;
        Some((found["ID"].as_str()?.to_string(), found["Title"].as_str()?.to_string()))
    }

    /// Медиатека не дольше срока. Не успели — берём прежнюю, а запрос доходит до конца и пригодится потом.
    async fn library_within(&self, wait: Duration) -> Option<Value> {
        let me = self.clone();
        let asked = tokio::spawn(async move { me.library(false).await });
        match tokio::time::timeout(wait, asked).await {
            Ok(Ok(Ok(v))) => Some(v),
            _ => self.shelf.lock().unwrap().library.as_ref().map(|(_, v)| v.clone()),
        }
    }

    async fn start(&self, plan: Plan) -> Result<Plan, String> {
        let c = &self.ctx;
        let seen = self.seen_fresh().await;
        if let Some(r) = seen.err {
            return Err(r);
        }
        // Повтор был для прошлого трека: в новом плейлисте он крутил бы первую песню.
        if seen.sp.is_some_and(|sp| sp.repeat == "track") {
            let _ = self.queue.send((c.soloist.clone(), Op::Repeat(false)));
        }
        {
            let mut f = self.flags.lock().unwrap();
            f.stopped = None;
            f.paused = false;
            f.starting = Some(Starting { label: plan.label.clone(), uri: plan.uri.clone(), at: Instant::now(), patience: STARTING_FOR });
        }
        *self.pausing.lock().unwrap() = None;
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
        self.start_once(plan).await
    }

    /// Запуск по просьбе ядра. То же самое только что включила фраза — не начинаем заново.
    async fn start_once(&self, plan: Plan) -> Result<Plan, String> {
        {
            let f = self.flags.lock().unwrap();
            let same = f.by_phrase.as_ref().is_some_and(|(uri, at)| *uri == plan.uri && at.elapsed() < SAME_REQUEST);
            if same && plan.shuffle != Some(true) && !f.paused && f.stopped.is_none() {
                return Ok(plan);
            }
        }
        self.start(plan).await
    }

    /// Запуск по фразе. Пока искали, попросили другое или остановили музыку — уже не нужно.
    async fn play_by_phrase(&self, want: Want, query: &str, asked: u64) -> Result<(), String> {
        let plan = self.plan(want, query).await;
        {
            let mut f = self.flags.lock().unwrap();
            if f.asked != asked {
                eprintln!("spotify-плагин: фразу опередила другая просьба, не включаю");
                return Ok(());
            }
            match &plan {
                Ok(p) => f.by_phrase = Some((p.uri.clone(), Instant::now())),
                Err(_) => f.starting = None,
            }
        }
        let started = self.start(plan?).await.map(|_| ());
        if started.is_err() {
            self.flags.lock().unwrap().by_phrase = None;
        }
        started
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
        if let Some(sp) = &seen.sp {
            seen.good = Some(now);
            self.mind_repeat(sp.repeat_at_end());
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

    /// Сторож Soloist видит застрявший повтор, но его перезапуск не срабатывает: перематываем сами.
    fn mind_repeat(&self, at_end: bool) {
        let mut f = self.flags.lock().unwrap();
        if !at_end {
            f.at_end = None;
            return;
        }
        let stuck = f.at_end.get_or_insert_with(Instant::now).elapsed() >= STUCK_AFTER;
        if stuck && f.restarted.is_none_or(|at| at.elapsed() >= RESTART_EVERY) {
            f.restarted = Some(Instant::now());
            eprintln!("spotify-плагин: повтор застрял в конце трека, включаю сначала");
            let _ = self.queue.send((self.ctx.soloist.clone(), Op::Seek(0)));
        }
    }

    /// Spotify молчит, и ничего не меняется: опрашивать его часто незачем. Звук через плагин слышно сразу.
    fn quiet(&self, sp: Option<&SpotState>) -> bool {
        sp.is_none_or(|sp| sp.status != "playing")
            && self.flags.lock().unwrap().starting.is_none()
            && self.pausing.lock().unwrap().is_none()
            && !self.relay.as_ref().is_some_and(relay::Volume::live)
    }

    /// Состояние без ожидания: из кэша; несвежий кэш обновляется в фоне.
    fn seen(&self) -> Seen {
        let mut seen = self.cache.seen.lock().unwrap().clone();
        // Опрос, попавший до паузы, ещё видит «играет»: ядро решило бы, что паузы не было.
        if self.pausing.lock().unwrap().is_some()
            && let Some(sp) = seen.sp.as_mut()
        {
            sp.status = "paused".into();
        }
        let fresh_for = if self.quiet(seen.sp.as_ref()) { QUIET_FRESH_FOR } else { FRESH_FOR };
        if seen.at.is_none_or(|t| t.elapsed() >= fresh_for) {
            let me = self.clone();
            tokio::spawn(async move { me.refresh().await });
        }
        seen
    }

    /// Как `seen`, но пустой или старый кэш сначала обновляет, ожидая не дольше `STATE_BUDGET`.
    async fn seen_fresh(&self) -> Seen {
        let sp = self.cache.seen.lock().unwrap().sp.clone();
        self.seen_within(if self.quiet(sp.as_ref()) { QUIET_STALE_AFTER } else { STALE_AFTER }).await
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
                if self.seen().sp.is_some_and(|sp| sp.status == "playing") {
                    *self.pausing.lock().unwrap() = Some(Pausing { at: Instant::now(), released: false });
                }
                self.assume("paused");
                let mut f = self.flags.lock().unwrap();
                f.paused = true;
                f.starting = None;
            }
            Op::Resume | Op::Play(_) => {
                *self.pausing.lock().unwrap() = None;
                self.assume("playing");
                self.flags.lock().unwrap().paused = false;
            }
            _ => {}
        }
        let _ = self.queue.send((self.ctx.soloist.clone(), op));
        Ok(())
    }

    /// Следующий или предыдущий трек. С паузы — ещё и включить: ядро 0.11 ставит паузу само, пока
    /// слушает «следующий», а после смены трека музыку уже не возвращает.
    async fn skip(&self, op: Op) -> Result<(), String> {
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
        self.shelf.lock().unwrap().set_library(v.clone());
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
            starting: f.starting.as_ref().map(|s| if s.label.is_empty() { "Spotify".into() } else { format!("«{}»", s.label) }),
        }
    }

    fn remote(&self) -> Value {
        let sp = self.seen().sp;
        let view = self.view(sp.as_ref());
        let mut state = music::remote(sp.as_ref(), &view);
        if self.relay.as_ref().is_some_and(relay::Volume::live) {
            // Динамик не занят: под голосом Джарвиса ядру хватает `volume`, пауза не нужна.
            state["mixed"] = json!(true);
        } else if self.pausing.lock().unwrap().as_ref().is_some_and(|p| !p.released && p.at.elapsed() < RELEASE_WAIT) {
            // Голос Джарвиса и Soloist не делят динамик: ядро переспросит и заговорит, когда он свободен.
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
        let plays = matches!(req, Req::Play { .. } | Req::PlayId { .. } | Req::PlayLiked { .. } | Req::PlayPlaylist { .. });
        if plays || matches!(req, Req::Stop) {
            let mut f = self.flags.lock().unwrap();
            f.asked += 1;
            f.core_asked = plays.then(Instant::now);
        }
        let out = tokio::time::timeout(budget, self.op(req)).await.unwrap_or_else(|_| Err(fail("слишком долго")));
        if plays && out.is_err() {
            self.flags.lock().unwrap().core_asked = None;
        }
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
                return Ok(Done::Raw(json!({"state": self.remote()})));
            }
            Req::Snapshot => {
                // Открытая панель спрашивает каждые две секунды: ей хватает того же опроса, что и ядру.
                let seen = self.seen_within(STALE_AFTER).await;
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
            Req::Play { query } if music::playlist_name(&query).is_some() => {
                let name = music::playlist_name(&query).unwrap_or_default();
                // Плейлист может так и называться — «Мой плейлист».
                match self.own_playlist(&query).await {
                    Some((uri, title)) => self.start_once(Plan::new(uri, title, None)).await.map(Plan::track),
                    None if name.is_empty() => Err(WHICH_PLAYLIST.into()),
                    None => self.play(Want::Find(Kind::Playlist), &name).await.map(Plan::track),
                }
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
                    Ok(p) => self.start_once(p).await.map(Plan::track),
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
            Req::QueueList => Err(QUEUE_LIST.into()),
            Req::Pause => self.transport(Op::Pause).await.map(|()| json!(true)),
            Req::Resume => {
                self.flags.lock().unwrap().stopped = None;
                self.transport(Op::Resume).await.map(|()| json!(true))
            }
            Req::Stop => {
                {
                    let mut f = self.flags.lock().unwrap();
                    f.stopped = Some(Instant::now());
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

    /// Перемешать то, что играет, или вернуть порядок. `None` — Spotify не играет, просьба не наша.
    async fn shuffle(&self, on: bool) -> Option<&'static str> {
        // Пауза не помеха: ядро само ставит её, пока слушает команду.
        let paused = {
            let f = self.flags.lock().unwrap();
            if f.stopped.is_some() {
                return None;
            }
            f.paused
        };
        let sp = tokio::time::timeout(PLAY_REACH_BUDGET, self.seen_within(Duration::ZERO)).await.ok()?.sp?;
        if sp.status != "playing" && !(paused && sp.status == "paused") {
            return None;
        }
        let _ = self.queue.send((self.ctx.soloist.clone(), Op::Shuffle(on)));
        // На повторе одного трека до перемешанного списка дело не дойдёт.
        if on && sp.repeat == "track" {
            let _ = self.queue.send((self.ctx.soloist.clone(), Op::Repeat(false)));
        }
        let mut shelf = self.shelf.lock().unwrap();
        shelf.next.clear();
        shelf.next_for = None;
        Some(if on { "Перемешал." } else { "Включил по порядку." })
    }

    /// Свои быстрые фразы: отвечают сразу, работа идёт в фоне. `None` — не наша фраза.
    async fn command(&self, text: &str) -> Option<Value> {
        let text = normalize(text);
        if let Some(c) = music::control(&text) {
            return self.control(c).await;
        }
        match music::phrase(&text)? {
            Phrase::Shuffle(on) => {
                let answer = self.shuffle(on).await?;
                Some(json!({"handled": true, "answer": answer}))
            }
            Phrase::Play { want, query } => {
                // Модель слышит ту же фразу и уже включила музыку сама: второй раз не нужно.
                if self.flags.lock().unwrap().core_asked.is_some_and(|at| at.elapsed() < SAME_REQUEST) {
                    return None;
                }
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
                    Want::Music => ("Включаю музыку в Spotify.".into(), "Музыка".into()),
                    Want::Find(_) => (format!("Ищу «{query}» в Spotify."), query.clone()),
                };
                let asked = {
                    let mut f = self.flags.lock().unwrap();
                    f.stopped = None;
                    f.starting = Some(Starting { label, uri: String::new(), at: Instant::now(), patience: STARTING_FOR });
                    f.asked += 1;
                    f.asked
                };
                let state = music::remote(None, &self.view(None));
                let me = self.clone();
                tokio::spawn(async move {
                    if let Err(e) = me.play_by_phrase(want, &query, asked).await {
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
fn spawn_queue(cache: Arc<Cache>, pausing: Arc<Mutex<Option<Pausing>>>) -> tokio::sync::mpsc::UnboundedSender<(Arc<Soloist>, Op)> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Arc<Soloist>, Op)>();
    tokio::spawn(async move {
        while let Some((soloist, op)) = rx.recv().await {
            let pause = matches!(op, Op::Pause);
            match soloist.cmd(op).await {
                Ok(()) if pause => {
                    if let Some(p) = pausing.lock().unwrap().as_mut() {
                        p.released = true;
                        // Опрос мог успеть записать «играет», а ответ после паузы бывает пустым.
                        if let Some(sp) = cache.seen.lock().unwrap().sp.as_mut() {
                            sp.status = "paused".into();
                        }
                    }
                }
                Ok(()) => {}
                Err(e) => eprintln!("spotify-плагин: {e}"),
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
            if pause {
                *pausing.lock().unwrap() = None;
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

/// Страница входа сохранила или удалила ключи: пересобрать их, забыть токены и медиатеку.
fn keys_changed(state: &Mutex<Shared>, settings: &Map<String, Value>) {
    let mut g = state.lock().unwrap();
    let ctx = Ctx::build(settings, Some(g.ctx.soloist.clone()));
    g.ctx = Arc::new(ctx);
    // Новая полка, а не очистка старой: в старую ещё могут дописать начатые до входа запросы.
    g.shelf = Arc::default();
    web::reset_tokens();
}

/// Ядро снимает Spotify с активных по первому «не играет», например в долгой паузе между треками, и само
/// о нём больше не спрашивает. Слышим, что он снова играет, — сообщаем.
fn spawn_watch(state: Arc<Mutex<Shared>>, core: relay::Core) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(REMIND_EVERY).await;
            let sh = state.lock().unwrap().clone();
            if sh.core_follows() || !sh.relay.as_ref().is_some_and(relay::Volume::live) {
                continue;
            }
            sh.seen_within(Duration::ZERO).await;
            let st = sh.remote();
            if st["playing"] == true && core("music.state", st).await.is_ok() {
                eprintln!("spotify-плагин: ядру: Spotify снова играет");
            }
        }
    })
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
    watch: Option<tokio::task::JoinHandle<()>>,
    login: Arc<Login>,
    server: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl SpotifyPlugin {
    pub fn new(settings: &Map<String, Value>, core: relay::Core) -> Self {
        let cache = Arc::new(Cache::default());
        let (volume, relay) = match relay_setup(settings) {
            Some((capture, aplay)) => {
                let volume = relay::Volume::default();
                eprintln!("spotify-плагин: звук Spotify идёт через ядро");
                (Some(volume.clone()), Some(relay::spawn(capture, volume, aplay, core.clone())))
            }
            None => (None, None),
        };
        let pausing = Arc::new(Mutex::new(None));
        let state = Arc::new(Mutex::new(Shared {
            ctx: Arc::new(Ctx::build(settings, None)),
            flags: Arc::new(Mutex::new(Flags::default())),
            cache: cache.clone(),
            shelf: Arc::new(Mutex::new(Shelf::default())),
            queue: spawn_queue(cache, pausing.clone()),
            pausing,
            polled: Arc::new(Mutex::new(None)),
            reported_active: Arc::new(AtomicBool::new(false)),
            relay: volume,
        }));
        // Страница входа сохранила или удалила данные: пересобрать ключи и сбросить кэши токенов.
        let st = state.clone();
        let on_change: OnChange = Box::new(move |settings| keys_changed(&st, settings));
        let login = Arc::new(Login::new(PathBuf::from(DATA_DIR), settings.clone(), web::Base::default(), on_change));
        let watch = relay.is_some().then(|| spawn_watch(state.clone(), core));
        let p = SpotifyPlugin { state, relay, watch, login, server: Mutex::new(None) };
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

    /// Открывает мастер и возвращает его адрес. Закрывается он сам, через час без обращений.
    fn open_login(&self) -> Option<String> {
        self.login.touch();
        let mut server = self.server.lock().unwrap();
        if server.as_ref().is_none_or(|h| h.is_finished()) {
            let addr = SocketAddr::from((Ipv4Addr::UNSPECIFIED, login::PORT));
            let handle = match login::bind(addr).and_then(|l| login::serve(self.login.clone(), l)) {
                Ok((_, h)) => h,
                Err(e) => {
                    eprintln!("spotify-плагин: страница входа не открылась: {e}");
                    return None;
                }
            };
            let (stop, login, state) = (handle.abort_handle(), self.login.clone(), self.state.clone());
            tokio::spawn(async move {
                login.refresh_name().await;
                // Пока мастер открыт, следим за Soloist: человек ставит его прямо сейчас.
                while !login.idle() {
                    let soloist = state.lock().unwrap().ctx.soloist.clone();
                    login.set_player(match soloist.reach().await {
                        Reach::Up(_) => Player::Ready,
                        Reach::Down => Player::Missing,
                        Reach::LoggedOut => Player::LoggedOut,
                    });
                    tokio::time::sleep(PLAYER_WATCH).await;
                }
                stop.abort();
            });
            *server = Some(handle);
        }
        let host = login::pick_lan_ip(&login::interfaces()).map_or("<ip колонки>".to_string(), |ip| ip.to_string());
        Some(format!("http://{host}:{}", login::PORT))
    }
}

impl Plugin for SpotifyPlugin {
    fn request(&self, method: &str, params: Value) -> Response<'_> {
        let method = method.to_string();
        let sh = self.shared();
        let login = self.login.clone();
        let action = params.get("action").and_then(Value::as_str).unwrap_or("").to_string();
        let url = if method == "panel.action" && action == "login" { self.open_login() } else { None };
        Box::pin(async move {
            match method.as_str() {
                // Кнопки карточки плагина в панели.
                "panel.action" => {
                    if action == "status" {
                        login.set_player(match sh.ctx.soloist.reach().await {
                            Reach::Up(_) => Player::Ready,
                            Reach::Down => Player::Missing,
                            Reach::LoggedOut => Player::LoggedOut,
                        });
                    }
                    let act = tokio::time::timeout(LIBRARY_BUDGET, login.card_action(&action, url.as_deref())).await;
                    Ok(json!({"message": act.unwrap_or("Spotify не ответил вовремя. Попробуйте ещё раз.".into())}))
                }
                "music" => Ok(sh.music(&params).await),
                // Громкость музыки: ползунок в панели и приглушение под голосом.
                "volume" => {
                    if let (Some(relay), Some(v)) = (&sh.relay, params["v"].as_f64()) {
                        relay.set(v as f32);
                    }
                    Ok(Value::Null)
                }
                "tool" if params["name"] == PLAYLISTS_TOOL => {
                    eprintln!("spotify-плагин: ядро: {PLAYLISTS_TOOL}");
                    match tokio::time::timeout(TOOL_BUDGET, sh.library(false)).await {
                        Ok(library) => library.map(|v| json!(library::told(&v))),
                        Err(_) => Err(fail("слишком долго")),
                    }
                }
                "tool" if params["name"] == SHUFFLE_TOOL => {
                    let on = params["arguments"]["on"].as_bool().unwrap_or(true);
                    eprintln!("spotify-плагин: ядро: {SHUFFLE_TOOL} {on}");
                    Ok(json!(sh.shuffle(on).await.unwrap_or(NOTHING)))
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
        vec![json!({
            "type": "function",
            "name": PLAYLISTS_TOOL,
            "description": "Плейлисты хозяина в Spotify: названия и число треков. Вызывай, когда спрашивают, какие у него плейлисты в Spotify, \
                или просят включить свой плейлист, а точное название неясно. Вслух называй несколько, а не весь список. \
                Чтобы включить, вызови play_music: query «плейлист <название из списка>», source «spotify».",
            "parameters": {"type": "object", "properties": {}}
        }), json!({
            "type": "function",
            "name": SHUFFLE_TOOL,
            "description": "Перемешать то, что сейчас играет в Spotify, или вернуть обычный порядок. Вызывай на «перемешай», «включи перемешивание», \
                «в случайном порядке», «играй по порядку». Это не повтор: «включи повтор» в music_control повторяет один трек. \
                Чтобы включить другой плейлист сразу вперемешку, добавь «вперемешку» в query у play_music.",
            "parameters": {
                "type": "object",
                "properties": {"on": {"type": "boolean", "description": "true — перемешать, false — по порядку"}},
                "required": ["on"]
            }
        })]
    }

    fn configure(&self, settings: Map<String, Value>) {
        self.apply(&settings, false);
    }

    fn stop(&self) {
        for h in self.relay.iter().chain(&self.watch) {
            h.abort();
        }
        if let Some(h) = self.server.lock().unwrap().take() {
            h.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_with_an_error_is_asked_again() {
        let mut shelf = Shelf::default();
        shelf.set_library(json!({"playlists": [], "error": library::RELOGIN}));
        assert!(fresh(&shelf.library, false).is_none(), "после входа подсказка «войдите» не должна оставаться");
        shelf.set_library(json!({"playlists": [], "error": ""}));
        assert!(fresh(&shelf.library, false).is_some());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn own_playlist_is_told_and_played_without_a_search() {
        let mut settings = Map::new();
        for (k, v) in [("soloist_dir", "/nonexistent-soloist"), ("client_id", "id"), ("client_secret", "secret"), ("refresh_token", "token")] {
            settings.insert(k.into(), v.into());
        }
        let p = SpotifyPlugin::new(&settings, Arc::new(|_, _| Box::pin(async { Err("недоступен".into()) })));
        let sh = p.shared();
        assert!(sh.ctx.keys.has_user());
        let rows = json!([{"ID": "spotify:playlist:p1", "Title": "В дорогу", "Count": "12"}]);
        sh.shelf.lock().unwrap().set_library(json!({"playlists": rows, "error": ""}));
        let told = p.request("tool", json!({"name": PLAYLISTS_TOOL, "arguments": {}})).await;
        assert_eq!(told, Ok(json!("Плейлисты хозяина в Spotify, всего 1: «В дорогу» (треков: 12).")));
        let plan = sh.plan(Want::Find(Kind::Playlist), "дорога").await.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((plan.uri.as_str(), plan.label.as_str()), ("spotify:playlist:p1", "В дорогу"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn another_login_starts_with_an_empty_library() {
        let mut settings = Map::new();
        settings.insert("soloist_dir".into(), "/nonexistent-soloist".into());
        let p = SpotifyPlugin::new(&settings, Arc::new(|_, _| Box::pin(async { Err("недоступен".into()) })));
        let old = p.shared();
        old.shelf.lock().unwrap().set_library(json!({"playlists": [], "error": ""}));
        old.shelf.lock().unwrap().set_liked(vec![json!({"ID": "spotify:track:a"})]);
        keys_changed(&p.state, &settings);
        // Запрос, начатый до входа, дописывает в старую полку, а не в новую.
        old.shelf.lock().unwrap().set_library(json!({"playlists": [], "error": ""}));
        let shelf = p.shared().shelf;
        let shelf = shelf.lock().unwrap();
        assert!(shelf.library.is_none() && shelf.liked.is_none() && shelf.liked_ids.is_empty());
    }
}
