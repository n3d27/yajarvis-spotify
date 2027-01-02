//! Музыкальный провайдер ядра (RPC `music`), свои быстрые фразы и настройки плагина.

use crate::events::Events;
use crate::keys::{self, Keys};
use crate::library::{self, Api, LIKED_ID};
use crate::light::{self, Light};
use crate::login::{self, Login, OnChange, Player};
use crate::music::{self, Control, Phrase, Req, View, Want};
use crate::net::{self, Route};
use crate::pick::Kind;
use crate::proxy::Proxy;
use crate::relay;
use crate::setup::{self, Setup};
use crate::soloist::{Op, Reach, Soloist, SpotState};
use crate::speaker::Speaker;
use crate::start::run_start;
use crate::web;
use jarvis_plugin_sdk::process::HostLink;
use jarvis_plugin_sdk::{Map, Plugin, Response, Value, json};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Быструю фразу ядро ждёт 2 с, дальше отдаёт её модели: держим запас.
const COMMAND_BUDGET: Duration = Duration::from_millis(1500);
/// Проверка Soloist перед быстрым запуском внутри `COMMAND_BUDGET`.
const PLAY_REACH_BUDGET: Duration = Duration::from_millis(1100);
/// Ядро ждёт ответа не вечно (`state` — 3 с, транспорт — 10 с, лайк — 30 с, запуск — 70 с).
/// Наши потолки заметно ниже.
const STATE_BUDGET: Duration = Duration::from_millis(1500);
const TRANSPORT_BUDGET: Duration = Duration::from_secs(5);
const LIKE_BUDGET: Duration = Duration::from_secs(20);
/// Как часто мастер входа проверяет, появился ли Soloist.
const PLAYER_WATCH: Duration = Duration::from_secs(4);
const LIBRARY_BUDGET: Duration = Duration::from_secs(20);
/// Соединение с Soloist закрылось: через сколько открыть снова, от и до.
const EVENTS_RETRY: (Duration, Duration) = (Duration::from_secs(2), Duration::from_secs(30));
/// Сколько ждать, пока ядро примет наше сообщение.
const TELL_WAIT: Duration = Duration::from_secs(3);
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
/// опрос Soloist — запуск программы. О начале музыки сразу сообщает `events`.
const IDLE_FRESH_FOR: Duration = Duration::from_secs(4);
/// Команде человека кэш молчащего Spotify не старше этого: событие о начале могло потеряться.
const IDLE_STALE_AFTER: Duration = Duration::from_millis(1500);
/// Сколько держать последнее состояние, пока Soloist отвечает пусто или молчит.
const HOLD_LAST: Duration = Duration::from_secs(15);
/// Ядро спрашивает `state` активного источника раз в секунду; дольше тишины — оно не следит за нами.
const CORE_FOLLOWS_FOR: Duration = Duration::from_secs(4);
/// После «стоп» столько ждём, пока пауза дойдёт до Soloist, прежде чем верить его «играет».
const STOP_GRACE: Duration = Duration::from_secs(3);
/// Дольше этого не держим голос Джарвиса: ядро ждёт паузу 1,4 с, а без подтверждения потом не вернёт музыку.
const RELEASE_WAIT: Duration = Duration::from_secs(1);
/// Запуск считается завершённым, когда Soloist заиграл его, но не дольше этого.
const STARTING_FOR: Duration = Duration::from_secs(8);
/// Сколько ждать запуска, который Soloist принял, но не подтвердил.
const LATE_STARTING_FOR: Duration = Duration::from_secs(120);
/// Через сколько повторить запуск, если Soloist принял его и молчит. Меньше `STARTING_FOR`.
const START_AGAIN_AFTER: Duration = Duration::from_secs(6);
/// Столько после запуска его ещё сверяют и правят через `control.sh` (`start::MAX_RECHECK`).
const LAUNCH_SETTLES: Duration = Duration::from_secs(7);
/// Столько ждём от ядра громкость: по ней видно, говорит ли Джарвис.
const LEVEL_WAIT: Duration = Duration::from_secs(1);
/// Дольше не ждём конца речи: музыка важнее, чем ошибка в догадке.
const SPEECH_MAX: Duration = Duration::from_secs(30);
/// То же, когда ядро сообщило о начале разговора, а о конце ещё нет.
const DIALOG_MAX: Duration = Duration::from_secs(120);
/// Пока Джарвис говорит, ядро убавляет музыку до 0,22 её громкости, но не громче 0,18.
const DUCK_MAX: f64 = 0.18;
const DUCK_SHARE: f64 = 0.3;
/// Перемешать попросили вместе с музыкой, если между просьбами прошло не больше.
const ASKED_TOGETHER: Duration = Duration::from_secs(5);
/// Ядро отдаёт одну и ту же фразу и плагину, и модели: просьбы ближе этого друг к другу — одна просьба.
const SAME_REQUEST: Duration = Duration::from_secs(5);
/// Ядро ждёт инструмент 15 с и потом убивает плагин.
const TOOL_BUDGET: Duration = Duration::from_secs(12);
/// Дольше свои плейлисты перед запуском не ждём: ищем во всём Spotify.
const OWN_BUDGET: Duration = Duration::from_secs(6);
/// Столько ждём их, когда искать больше негде: «мой плейлист», «включи музыку».
const ONLY_OWN_BUDGET: Duration = Duration::from_secs(15);
/// Застрявший повтор перезапускаем не чаще: Soloist нужно время на перемотку.
const RESTART_EVERY: Duration = Duration::from_secs(5);
/// Дольше этого повторяемый трек не стоит в конце сам: он застрял.
const STUCK_AFTER: Duration = Duration::from_millis(1500);
/// Столько трек должен идти без звука, чтобы перезапустить звук: обычно динамик открывается за полсекунды.
const SILENT_FOR: Duration = Duration::from_secs(2);
/// Сколько ждать, что трек переключит Алиса: мост Soloist успевает за 0,6–1,6 с.
const ALICE_SKIPS_IN: Duration = Duration::from_secs(3);
/// Сколько раз подряд перезапускать звук. Не помогло — он, может быть, идёт мимо динамика колонки.
const REVIVALS: u8 = 2;
const NO_KEYS: &str = "Сначала войдите в Spotify: в панели откройте Настройки, Плагины, Spotify.";
const NO_LIKES: &str = "В любимом Spotify пока пусто: поставьте лайк хотя бы одному треку.";
const WHICH_PLAYLIST: &str = "Какой плейлист включить в Spotify? Назовите его.";
const PLAYLISTS_TOOL: &str = "spotify_playlists";
const SHUFFLE_TOOL: &str = "spotify_shuffle";
const RESUME_TOOL: &str = "spotify_resume";
const ALBUM_TOOL: &str = "spotify_album";
const NOTHING: &str = "Spotify сейчас ничего не играет.";
/// Прошлая просьба заняла всё время, которое ядро ждёт инструмент.
const BUSY: &str = "Spotify ещё включает прошлую просьбу. Повторите через несколько секунд.";
const SOLOIST_DOWN: &str = "Spotify не играет: на колонке не найден плеер Soloist. Что делать, написано в настройках плагина Spotify.";
const LOGGED_OUT_PREFIX: &str = "Spotify на колонке не в сети: откройте Spotify на телефоне и выберите ";
const LOGGED_OUT_TAIL: &str = " — один раз, дальше колонка войдёт сама.";
const QUEUE_LIST: &str = "Spotify не умеет ставить в очередь альбом или плейлист целиком. Добавьте треки по одному.";
const UNKNOWN: &str = "Spotify: неизвестная команда.";
/// Рабочий каталог плагина: здесь лежат `token.json` и `creds.json`.
const DATA_DIR: &str = ".";
/// Адрес местного прокси для Soloist (`proxy.rs`).
const PROXY_FILE: &str = "proxy.json";
const GUIDE_EVERY: Duration = Duration::from_secs(3);
/// Сколько ждать Soloist, когда плагин удаляют.
const RELEASE_FOR: Duration = Duration::from_secs(5);
/// Столько раз перезапускаем Soloist ради прокси, если его `start.sh` окружение не передаёт.
const GUIDE_TRIES: u8 = 2;

/// Короткая причина для «Spotify не ответил: …».
fn short(e: &str) -> String {
    let line = e.lines().next().unwrap_or("").trim().trim_end_matches('.');
    let line: String = line.chars().take(80).collect();
    if line.is_empty() { "ошибка".into() } else { line }
}

fn fail(e: &str) -> String {
    if web::is_refusal(e) {
        return format!("Spotify отказал: {e}.");
    }
    if e.starts_with(net::VPN_DOWN) {
        return format!("{}.", short(e));
    }
    let fix = if web::needs_login(e) {
        "Войдите ещё раз"
    } else if e == web::BAD_KEYS {
        "Проверьте их"
    } else {
        return format!("Spotify не ответил: {}.", short(e));
    };
    format!("{}. {fix}: в панели откройте Настройки, Плагины, Spotify.", e.replacen("вход", "Вход", 1))
}

/// Пустое любимое — не сбой Spotify.
fn liked_fail(e: &str) -> String {
    if e == web::EMPTY_LIKED { NO_LIKES.into() } else { fail(e) }
}

/// Всё, что зависит от настроек; при `configure` собирается заново.
struct Ctx {
    keys: Keys,
    soloist: Arc<Soloist>,
    store: PathBuf,
    /// Папка Soloist.
    dir: PathBuf,
    /// Приглушать музыку под голосом, а не ставить на паузу: звук Soloist идёт через плагин.
    duck: bool,
    /// Когда кольцу гореть в такт музыке.
    light: Light,
}

impl Ctx {
    /// `soloist` — уже созданный Soloist (если папка не менялась), чтобы не терять его состояние.
    fn build(settings: &Map<String, Value>, soloist: Option<Arc<Soloist>>) -> Ctx {
        let dir = keys::soloist_dir(settings);
        let (keys, _) = Keys::resolve_full(settings, Path::new(&dir), Path::new(DATA_DIR));
        let soloist = soloist.unwrap_or_else(|| Arc::new(Soloist::new(&dir)));
        let duck = !settings.get("pause").and_then(Value::as_bool).unwrap_or(false);
        Ctx { keys, soloist, store: Path::new(DATA_DIR).join(keys::TOKEN_FILE), dir: dir.into(), duck, light: Light::parse(settings) }
    }

    /// Мосту Soloist велели оставить голосовые команды другим (`soloist mode yandex`).
    fn bridge_is_deaf(&self) -> bool {
        std::fs::read_to_string(self.dir.join("data/requests/mode_state")).is_ok_and(|mode| mode.trim() == "yandex")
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
            Want::Liked | Want::LikedShuffle | Want::Music => self.keys.liked_uri.is_empty() && !self.keys.has_user(),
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
    /// Когда Soloist последний раз отдали запуск.
    launched: Option<Instant>,
    /// Последней была пауза (человека или ядра под разговор): смена трека должна включить музыку.
    paused: bool,
    /// Музыка включится, когда Джарвис договорит: номер ожидания. Новая команда его отменяет.
    held: Option<u64>,
    holds: u64,
    /// Последняя просьба перемешать.
    shuffle_asked: Option<(Instant, bool)>,
    /// С какого времени повторяемый трек стоит в конце.
    at_end: Option<Instant>,
    /// Когда перезапускали застрявший повтор.
    restarted: Option<Instant>,
    /// С какого времени трек идёт, а динамик молчит, и сколько раз звук уже перезапускали.
    silent: Option<Instant>,
    revived: u8,
    /// Номер последней просьбы, которая решает, что играть. Поиск по фразе, пока он шёл, могла обогнать другая.
    asked: u64,
    /// Когда ядро последний раз просило что-то включить.
    core_asked: Option<Instant>,
    /// Когда «включи спотифай» продолжило музыку и какую.
    opened: Option<(Plan, Instant)>,
    /// Что и когда плагин включил сам, по фразе.
    by_phrase: Option<(String, Instant)>,
}

/// Громкость, которую шлёт ядро. Сама она на Soloist не действует, но по ней видно, что Джарвис
/// говорит: Soloist занимает динамик целиком, и начатая в это время музыка обрывает голос.
#[derive(Clone, Copy, Default)]
struct Level {
    /// `None` — неизвестно: ядро шлёт громкость, только пока считает, что музыка играет.
    talking: Option<bool>,
    /// Идёт разговор: событие о начале было, о конце ещё нет.
    dialog: bool,
    last: f64,
    /// Громкость без приглушения; 0 — ещё не знаем.
    full: f64,
}

impl Level {
    fn hear(&mut self, v: f64) {
        let talking = v <= DUCK_MAX + 1e-6 && (self.full == 0.0 || v <= self.full * DUCK_SHARE);
        if !talking {
            self.full = v;
        }
        self.last = v;
        self.talking = Some(talking);
    }

    /// Занят ли динамик голосом. `None` — неизвестно.
    fn busy(&self) -> Option<bool> {
        if self.dialog { Some(true) } else { self.talking }
    }
}

/// Команда в очереди к Soloist.
struct Order {
    soloist: Arc<Soloist>,
    op: Op,
    /// Можно выполнить сразу, мимо `control.sh`.
    quick: bool,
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
#[derive(Clone)]
struct Plan {
    ops: Vec<Op>,
    shuffle: Option<bool>,
    label: String,
    uri: String,
    /// Когда попросили.
    made: Instant,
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
    album_cache: Arc<crate::album::Cache>,
    shelf: Arc<Mutex<Shelf>>,
    /// Команды Soloist по очереди, в фоне: ответ ядру не ждёт их.
    queue: tokio::sync::mpsc::UnboundedSender<Order>,
    /// Когда ядро последний раз спрашивало `state`: так оно следит за активным источником.
    polled: Arc<Mutex<Option<Instant>>>,
    /// Что последним сказали ядру в `state`: активен ли Spotify (для журнала).
    reported_active: Arc<AtomicBool>,
    pausing: Arc<Mutex<Option<Pausing>>>,
    /// Звук Soloist идёт через плагин: `volume` ядра задаёт его громкость, как у YouTube.
    relay: Option<relay::Volume>,
    level: Arc<tokio::sync::watch::Sender<Level>>,
    speaker: Arc<Speaker>,
    /// Ядро шлёт запросы параллельно, а запуск и пауза должны идти в том порядке, в каком их просили.
    orders: Arc<tokio::sync::Mutex<()>>,
}

impl Shared {
    /// Найти, что играть. Ошибка — готовая фраза.
    async fn plan(&self, want: Want, query: &str) -> Result<Plan, String> {
        let c = &self.ctx;
        if c.missing_keys(want) {
            return Err(NO_KEYS.into());
        }
        if want == Want::Find(Kind::Any) {
            let req = crate::album::Request::parse(query);
            let current = if req.strict || (crate::pick::album_name(query).is_none() && self.album_cache.ready()) {
                tokio::time::timeout(Duration::from_millis(1200), c.soloist.now())
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            if let Some(sp) = current.filter(crate::album::usable) {
                let api = crate::catalog::Catalog {
                    keys: &c.keys,
                    base: &web::Base::default(),
                };
                let choice = tokio::time::timeout(
                    Duration::from_secs(if req.strict { 10 } else { 3 }),
                    self.album_cache.choose(&api, &sp, &req),
                )
                .await;
                match choice {
                    Ok(Ok(Some((uri, label)))) => {
                        if !c
                            .soloist
                            .now()
                            .await
                            .is_some_and(|p| crate::album::usable(&p) && p.album_uri == sp.album_uri)
                        {
                            return Err("Альбом сменился, повторите просьбу.".into());
                        }
                        return Ok(Plan::new(uri, label, None));
                    }
                    Ok(Err(e)) => return Err(e),
                    Err(_) if req.strict => return Err("Не удалось вовремя получить список альбома.".into()),
                    _ => {}
                }
            } else if req.strict {
                return Err("Уточните альбом, у колонки нет текущего списка.".into());
            }
        }
        let mut query = query.trim().to_string();
        if want == Want::Find(Kind::Playlist) {
            if let Some((uri, title)) = self.own_playlist(&query).await {
                return Ok(Plan::new(uri, title, None));
            }
            if crate::pick::own_words(&query).is_empty() {
                return Err(WHICH_PLAYLIST.into());
            }
            query = music::playlist_name(&query).unwrap_or(query);
        }
        let (uri, label, shuffle) = match want {
            Want::Find(kind) => match web::search(&c.keys, &query, kind).await {
                Ok(Some(p)) => (p.uri, p.label, None),
                Ok(None) => return Err(format!("В Spotify не нашёл «{query}».")),
                Err(e) => return Err(fail(&e)),
            },
            Want::Liked | Want::LikedShuffle => match web::liked_uri(&c.keys, &c.store).await {
                Ok(u) => (u, "Любимое".to_string(), Some(want == Want::LikedShuffle)),
                Err(e) => return Err(liked_fail(&e)),
            },
            // Без входа в аккаунт рекомендовать не по чему: любимое из настроек.
            Want::Music if !c.keys.has_user() => (c.keys.liked_uri.clone(), "Любимое".to_string(), Some(true)),
            Want::Music => match web::wave_uri(&c.keys, &c.store).await {
                Ok(u) => (u, "Рекомендации".to_string(), None),
                // Лайков ещё нет, но музыку просили любую.
                Err(e) => match self.biggest_playlist().await.filter(|_| e == web::EMPTY_LIKED) {
                    Some((uri, title)) => (uri, title, Some(true)),
                    None => return Err(liked_fail(&e)),
                },
            },
            Want::Wave => match web::wave_uri(&c.keys, &c.store).await {
                Ok(u) => (u, "Рекомендации".to_string(), None),
                Err(e) => return Err(liked_fail(&e)),
            },
        };
        Ok(Plan::new(uri, label, shuffle))
    }

    /// Просьба словами от ядра: «мой плейлист рок», «кино вперемешку», «музыка».
    async fn plan_words(&self, query: &str) -> Result<Plan, String> {
        let want = music::want_of(query);
        if !matches!(want, Want::Find(_)) {
            return self.plan(want, "").await;
        }
        let bare = music::unmixed(query);
        let query = bare.as_deref().unwrap_or(query);
        let want = if music::playlist_name(query).is_some() { Want::Find(Kind::Playlist) } else { want };
        let plan = self.plan(want, query).await?;
        Ok(if bare.is_some() { plan.with_shuffle(true) } else { plan })
    }

    async fn biggest_playlist(&self) -> Option<(String, String)> {
        let library = self.library_within(ONLY_OWN_BUDGET).await?;
        let size = |p: &&Value| p["Count"].as_str().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
        let p = library["playlists"].as_array()?.iter().filter(|p| size(p) > 0).max_by_key(size)?;
        Some((p["ID"].as_str()?.to_string(), p["Title"].as_str()?.to_string()))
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
        if let Some(r) = self.seen_fresh().await.err {
            return Err(r);
        }
        {
            let mut f = self.flags.lock().unwrap();
            f.stopped = None;
            f.paused = false;
            f.starting = Some(Starting { label: plan.label.clone(), uri: plan.uri.clone(), at: Instant::now(), patience: STARTING_FOR });
        }
        *self.pausing.lock().unwrap() = None;
        let Some((id, rx)) = self.hold() else {
            return self.launch(plan).await;
        };
        let (me, held) = (self.clone(), plan.clone());
        tokio::spawn(async move {
            if me.quiet(id, rx).await && let Err(e) = me.launch(held).await {
                eprintln!("spotify-плагин: запуск не удался: {e}");
            }
        });
        Ok(plan)
    }

    /// Музыка не играет, не запускается и не ждёт конца разговора.
    async fn quiet_now(&self) -> bool {
        let sp = self.ctx.soloist.now().await;
        !self.level.borrow().dialog && self.idle(sp.as_ref())
    }

    /// Команда Soloist в очередь: ответ ядру её не ждёт.
    fn order(&self, op: Op) {
        // Запуск идёт через `control.sh`: прямая команда обогнала бы его, и музыка заиграла бы после паузы.
        let quick = self.flags.lock().unwrap().launched.is_none_or(|at| at.elapsed() >= LAUNCH_SETTLES);
        let _ = self.queue.send(Order { soloist: self.ctx.soloist.clone(), op, quick });
    }

    async fn launch(&self, mut plan: Plan) -> Result<Plan, String> {
        let began = Instant::now();
        {
            let mut f = self.flags.lock().unwrap();
            f.launched = Some(began);
            if let Some(s) = f.starting.as_mut() {
                s.at = began;
            }
            // «Включи Моргенштерна вперемешку» модель делит на две просьбы, порядок любой.
            if let Some((at, on)) = f.shuffle_asked.take()
                && at.elapsed() < ASKED_TOGETHER + plan.made.elapsed()
            {
                plan = plan.with_shuffle(on);
            }
        }
        // Повтор был для прошлого трека: в новом плейлисте он крутил бы первую песню.
        if self.cache.seen.lock().unwrap().sp.as_ref().is_some_and(|sp| sp.repeat == "track") {
            plan.ops.insert(0, Op::Repeat(false));
        }
        let ran = run_start(self.ctx.soloist.clone(), plan.ops.clone(), plan.shuffle).await;
        self.flags.lock().unwrap().launched = Some(Instant::now());
        match ran {
            Ok(()) => {
                let (me, again) = (self.clone(), plan.clone());
                tokio::spawn(async move { me.start_again(again, began).await });
                Ok(plan)
            }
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

    /// Soloist принял запуск, но не заиграл: так бывает, когда у колонки пропал интернет. Пробуем ещё раз, один.
    async fn start_again(&self, plan: Plan, began: Instant) {
        tokio::time::sleep_until((began + START_AGAIN_AFTER).into()).await;
        let sp = self.ctx.soloist.now().await.filter(|s| !s.status.is_empty());
        self.view(sp.as_ref());
        {
            let mut f = self.flags.lock().unwrap();
            // Заиграло, поставили на паузу или попросили другое — запуск уже не наш.
            let Some(s) = f.starting.as_mut().filter(|s| s.at == began) else { return };
            if sp.is_some_and(|sp| sp.status == "playing") {
                return;
            }
            s.at = Instant::now();
            f.launched = Some(s.at);
        }
        eprintln!("spotify-плагин: Soloist не заиграл «{}» за {} с, включаю ещё раз", plan.label, START_AGAIN_AFTER.as_secs());
        if let Err(e) = run_start(self.ctx.soloist.clone(), plan.ops, plan.shuffle).await {
            eprintln!("spotify-плагин: повторный запуск не удался: {e}");
        }
    }

    /// При микшировании ядром запускать сразу, иначе ждать тишины.
    fn hold(&self) -> Option<(u64, tokio::sync::watch::Receiver<Level>)> {
        let rx = self.level.subscribe();
        let immediate = (self.ctx.duck && self.relay.is_some()) || rx.borrow().busy() == Some(false);
        let mut f = self.flags.lock().unwrap();
        f.holds += 1;
        f.held = (!immediate).then_some(f.holds);
        f.held.map(|id| (id, rx))
    }

    /// Дождаться тишины. `false` — музыку тем временем остановили или заказали другую.
    async fn quiet(&self, id: u64, mut rx: tokio::sync::watch::Receiver<Level>) -> bool {
        let began = Instant::now();
        loop {
            let (talking, dialog) = {
                let l = rx.borrow_and_update();
                (l.busy(), l.dialog)
            };
            if talking == Some(false) || self.flags.lock().unwrap().held != Some(id) {
                break;
            }
            let limit = if dialog {
                DIALOG_MAX
            } else if talking.is_some() {
                SPEECH_MAX
            } else {
                LEVEL_WAIT
            };
            if tokio::time::timeout(limit.saturating_sub(began.elapsed()), rx.changed()).await.is_err() {
                if dialog {
                    self.level.send_modify(|l| l.dialog = false);
                } else if talking.is_some() {
                    // Так долго не говорят: это обычная громкость, просто маленькая.
                    self.level.send_modify(|l| (l.full, l.talking) = (l.last, Some(false)));
                }
                break;
            }
        }
        eprintln!("spotify-плагин: ждал конца речи {} мс", began.elapsed().as_millis());
        self.assume("playing");
        let mut f = self.flags.lock().unwrap();
        let mine = f.held == Some(id);
        if mine {
            f.held = None;
        }
        mine
    }

    /// Команды, от которых Soloist заиграет: выполнить, когда Джарвис договорит.
    async fn sound(&self, ops: Vec<Op>) -> Result<(), String> {
        if let Some(e) = self.seen_fresh().await.err {
            return Err(e);
        }
        *self.pausing.lock().unwrap() = None;
        self.assume("playing");
        {
            let mut f = self.flags.lock().unwrap();
            f.paused = false;
            f.stopped = None;
        }
        let send = |me: &Shared, ops: Vec<Op>| {
            for op in ops {
                me.order(op);
            }
        };
        match self.hold() {
            None => send(self, ops),
            Some((id, rx)) => {
                let me = self.clone();
                tokio::spawn(async move {
                    if me.quiet(id, rx).await {
                        send(&me, ops);
                    }
                });
            }
        }
        Ok(())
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
        let started = match self.start(plan?).await {
            Ok(p) => self.checked_play(p).await.map(|_| ()),
            Err(e) => Err(e),
        };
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
        if let Some(sp) = &seen.sp {
            self.mind_repeat(sp.repeat_at_end());
            self.mind_silence(sp);
        }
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

    /// Сторож Soloist видит застрявший повтор, но его перезапуск не срабатывает: перематываем сами.
    fn mind_repeat(&self, at_end: bool) {
        let restart = {
            let mut f = self.flags.lock().unwrap();
            if !at_end {
                f.at_end = None;
                return;
            }
            let stuck = f.at_end.get_or_insert_with(Instant::now).elapsed() >= STUCK_AFTER;
            let restart = stuck && f.restarted.is_none_or(|at| at.elapsed() >= RESTART_EVERY);
            if restart {
                f.restarted = Some(Instant::now());
            }
            restart
        };
        if restart {
            eprintln!("spotify-плагин: повтор застрял в конце трека, включаю сначала");
            self.order(Op::Seek(0));
        }
    }

    /// Трек идёт, а динамик молчит: Soloist не смог его открыть и сам не попробует. Перезапускаем звук.
    fn mind_silence(&self, sp: &SpotState) {
        let playing = sp.status == "playing" && !sp.buffering && !sp.elsewhere;
        let silent = playing && self.speaker.is_silent();
        {
            let mut f = self.flags.lock().unwrap();
            if !silent {
                f.silent = None;
                if playing {
                    f.revived = 0;
                }
                return;
            }
            if f.silent.get_or_insert_with(Instant::now).elapsed() < SILENT_FOR || f.revived >= REVIVALS {
                return;
            }
            f.silent = None;
            f.revived += 1;
        }
        let env = self.ctx.soloist.pid().and_then(|pid| self.speaker.env_of(&pid));
        eprintln!("spotify-плагин: музыка идёт без звука, перезапускаю звук ({})", self.speaker.fault(env.as_deref()));
        self.order(Op::Pause);
        self.order(Op::Resume);
    }

    /// Spotify молчит, и ничего не меняется: опрашивать его часто незачем.
    fn idle(&self, sp: Option<&SpotState>) -> bool {
        sp.is_none_or(|sp| sp.status != "playing" || sp.elsewhere)
            && self.pausing.lock().unwrap().is_none()
            && { let f = self.flags.lock().unwrap(); f.starting.is_none() && f.held.is_none() }
    }

    /// Состояние без ожидания: из кэша; несвежий кэш обновляется в фоне.
    fn seen(&self) -> Seen {
        let mut seen = self.cache.seen.lock().unwrap().clone();
        // Опрос, попавший до паузы, ещё видит «играет»: ядро решило бы, что паузы не было.
        if self.pausing.lock().unwrap().is_some()
            && let Some(sp) = seen.sp.as_mut()
        {
            sp.status = "paused".into();
        } else if self.flags.lock().unwrap().held.is_some()
            && let Some(sp) = seen.sp.as_mut()
        {
            // Музыка ждёт конца речи. Для ядра она уже играет, иначе оно не пришлёт громкость.
            (sp.status, sp.elsewhere) = ("playing".into(), false);
        }
        let fresh_for = if self.idle(seen.sp.as_ref()) { IDLE_FRESH_FOR } else { FRESH_FOR };
        if seen.at.is_none_or(|t| t.elapsed() >= fresh_for) {
            let me = self.clone();
            tokio::spawn(async move { me.refresh().await });
        }
        seen
    }

    /// Как `seen`, но пустой или старый кэш сначала обновляет, ожидая не дольше `STATE_BUDGET`.
    async fn seen_fresh(&self) -> Seen {
        let sp = self.cache.seen.lock().unwrap().sp.clone();
        self.seen_within(if self.idle(sp.as_ref()) { IDLE_STALE_AFTER } else { STALE_AFTER }).await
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
            (sp.status, sp.elsewhere) = (status.into(), false);
        }
    }

    /// Команда Soloist в очередь. Ошибка — только если Soloist заведомо недоступен.
    async fn transport(&self, op: Op) -> Result<(), String> {
        let seen = self.seen_fresh().await;
        if let Some(e) = seen.err {
            return Err(e);
        }
        // Ядро ставит на паузу колонку, а не телевизор, на который перевели музыку.
        if matches!(op, Op::Pause) && seen.sp.is_some_and(|sp| sp.elsewhere) {
            return Ok(());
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
                f.held = None;
            }
            _ => {}
        }
        self.order(op);
        Ok(())
    }

    /// Следующий или предыдущий трек. С паузы — ещё и включить: ядро 0.11 ставит паузу само, пока
    /// слушает «следующий», а после смены трека музыку уже не возвращает.
    async fn skip(&self, op: Op) -> Result<(), String> {
        if !self.speaker.alice_is_busy() || self.ctx.bridge_is_deaf() {
            return self.skip_now(op).await;
        }
        // «Алиса, дальше»: Джарвис услышал то же слово, но переключит мост Soloist. Вдвоём пропустили бы два трека.
        let seen = self.seen_fresh().await;
        if let Some(e) = seen.err {
            return Err(e);
        }
        let (me, was) = (self.clone(), seen.sp.map(|sp| sp.uri));
        tokio::spawn(async move {
            let asked = Instant::now();
            while asked.elapsed() < ALICE_SKIPS_IN {
                tokio::time::sleep(Duration::from_millis(200)).await;
                if me.ctx.soloist.now().await.is_some_and(|sp| Some(sp.uri) != was) {
                    return me.refresh().await;
                }
            }
            if let Err(e) = me.skip_now(op).await {
                eprintln!("spotify-плагин: переключение: {e}");
            }
        });
        Ok(())
    }

    async fn skip_now(&self, op: Op) -> Result<(), String> {
        let sp = self.seen_fresh().await.sp;
        let paused = sp.as_ref().is_some_and(|sp| sp.status == "paused")
            || (self.flags.lock().unwrap().paused && !sp.is_some_and(|sp| sp.elsewhere));
        if paused { self.sound(vec![op, Op::Resume]).await } else { self.transport(op).await }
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
        let done = f.held.is_none() && f.starting.as_ref().is_some_and(|s| {
            s.at.elapsed() >= s.patience
                || sp.is_some_and(|sp| sp.status == "playing" && !sp.elsewhere && (sp.uri == s.uri || sp.context == s.uri))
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
        if out["state"]["playing"] == false {
            // Дальше ядро громкость не шлёт: что было известно, устарело.
            self.level.send_if_modified(|l| l.talking.take().is_some());
        }
        out
    }

    async fn music_inner(&self, params: &Value) -> Value {
        let req = music::parse(params);
        let plays = matches!(req, Req::Play { .. } | Req::PlayId { .. } | Req::PlayLiked { .. } | Req::PlayPlaylist { .. });
        if plays || matches!(req, Req::Stop) {
            let mut f = self.flags.lock().unwrap();
            f.asked += 1;
            f.core_asked = plays.then(Instant::now);
        }
        let _turn = if in_order(&req) { Some(self.orders.lock().await) } else { None };
        let budget = match &req {
            Req::State | Req::Snapshot => STATE_BUDGET,
            Req::Like { .. } => LIKE_BUDGET,
            Req::Library { .. } | Req::Items { .. } | Req::Search { .. } => LIBRARY_BUDGET,
            Req::Play { .. } | Req::PlayId { .. } | Req::PlayLiked { .. } | Req::PlayPlaylist { .. } | Req::Related | Req::Enqueue { .. } => PLAY_BUDGET,
            _ => TRANSPORT_BUDGET,
        };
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
                self.checked_play(self.start(Plan::new(query, title, None)).await?)
                    .await
            }
            // «Включи спотифай» модель иногда понимает сразу двумя способами: музыка уже продолжилась.
            Req::Play { query } if music::want_of(&query) == Want::Music && self.just_opened().is_some() => {
                Ok(self.just_opened().map_or(Value::Null, Plan::track))
            }
            Req::Play { query } => match self.plan_words(&query).await {
                Ok(p) => self.checked_play(self.start_once(p).await?).await,
                Err(e) => Err(e),
            },
            Req::PlayId { id, title } if id.starts_with("spotify:") => {
                self.checked_play(self.start(Plan::new(id, title, None)).await?).await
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
                    Ok(p) => self.checked_play(self.start_once(p).await?).await,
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
            Req::Resume => self.sound(vec![Op::Resume]).await.map(|()| json!(true)),
            Req::Stop => {
                {
                    let mut f = self.flags.lock().unwrap();
                    f.stopped = Some(Instant::now());
                    f.starting = None;
                    f.held = None;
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
                let pos = self.seen().sp.map_or(0, |s| s.pos_now());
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

    /// Событие разговора от ядра.
    fn dialog(&self, kind: &str) {
        match kind {
            "dialog.ended" => self.level.send_modify(|l| l.dialog = false),
            "dialog.listening" | "dialog.thinking" | "dialog.speaking_start" => {
                self.level.send_if_modified(|l| !std::mem::replace(&mut l.dialog, true));
            }
            _ => {}
        }
    }

    /// Soloist заиграл. Ядро могло об этом не знать: музыку включили с телефона или мостом Алисы, или
    /// само ядро перезапустилось. Без этого оно не ставит паузу под голос: Soloist занимает динамик целиком.
    async fn tell_playing(&self, sp: SpotState, core: &HostLink) {
        {
            let mut seen = self.cache.seen.lock().unwrap();
            let now = Some(Instant::now());
            *seen = Seen { sp: Some(sp), good: now, err: None, at: now };
        }
        let state = self.remote();
        // Только что остановили или поставили на паузу: событие запоздало.
        if state["playing"] != true {
            return;
        }
        match core.call("music.state", state, TELL_WAIT).await {
            Ok(_) if self.core_follows() => {}
            Ok(_) => eprintln!("spotify-плагин: Soloist заиграл сам, сообщил ядру"),
            Err(e) => eprintln!("spotify-плагин: ядро не приняло «играет Spotify»: {e}"),
        }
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
        let mut sp = tokio::time::timeout(PLAY_REACH_BUDGET, self.seen_within(Duration::ZERO)).await.ok()?.sp?;
        let wanted = if c == Control::Resume { "paused" } else { "playing" };
        if sp.status != wanted {
            return None;
        }
        sp.status = if c == Control::Pause { "paused" } else { "playing" }.into();
        let elsewhere = std::mem::take(&mut sp.elsewhere);
        let state = music::remote(Some(&sp), &self.view(Some(&sp)));
        if state["active"] != true {
            return None;
        }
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
                self.order(Op::Pause);
                "Пауза.".into()
            }
            Control::Resume => {
                self.sound(vec![Op::Resume]).await.ok()?;
                "Продолжаю.".into()
            }
            Control::Next => {
                self.skip(Op::Next).await.ok()?;
                "Переключаю.".into()
            }
            Control::Prev => {
                self.skip(Op::Prev).await.ok()?;
                "Назад.".into()
            }
        };
        let mut done = json!({"handled": true, "answer": answer});
        // Играет другое устройство: на самой колонке для ядра по-прежнему тихо.
        if !elsewhere {
            done["state"] = state;
        }
        Some(done)
    }

    /// Перемешать то, что играет, не трогая сам трек. `None` — Spotify не играет, и просьба не наша.
    /// Пауза не помеха: ядро само ставит её, пока слушает команду.
    async fn shuffle(&self, on: bool) -> Option<&'static str> {
        let paused = {
            let mut f = self.flags.lock().unwrap();
            f.shuffle_asked = Some((Instant::now(), on));
            // Музыка ещё ждёт конца речи: перемешаем при запуске.
            if f.held.is_some() && f.starting.is_some() {
                return Some(shuffled(on));
            }
            if f.stopped.is_some() {
                return None;
            }
            f.paused
        };
        let sp = tokio::time::timeout(PLAY_REACH_BUDGET, self.seen_within(Duration::ZERO)).await.ok()?.sp?;
        if sp.status != "playing" && !(paused && sp.status == "paused") {
            return None;
        }
        self.order(Op::Shuffle(on));
        // На повторе одного трека до перемешанного списка дело не дойдёт.
        if on && sp.repeat == "track" {
            self.order(Op::Repeat(false));
        }
        let mut shelf = self.shelf.lock().unwrap();
        shelf.next.clear();
        shelf.next_for = None;
        Some(shuffled(on))
    }

    /// Свои быстрые фразы: отвечают сразу, работа идёт в фоне. `None` — не наша фраза.
    async fn command(&self, text: &str) -> Option<Value> {
        let text = normalize(text);
        if let Some(c) = music::control(&text) {
            return self.control(c).await;
        }
        let Some(phrase) = music::phrase(&text) else {
            // Иначе ядро примет фразу за сценарий Алисы: оборвёт ответ или спросит её вместо модели.
            let for_model = music::shuffles_named(&text) || music::asks_playlists(&text) || music::names_music(&text);
            return for_model.then(|| json!({"passthrough": true}));
        };
        match phrase {
            Phrase::Shuffle(on) => {
                let answer = self.shuffle(on).await?;
                Some(json!({"handled": true, "answer": answer}))
            }
            Phrase::Open => self.open().await,
            Phrase::Play { want, query } => self.play_phrase(want, query).await,
        }
    }

    /// Ядро только что само просило что-то включить.
    fn core_just_asked(&self) -> bool {
        self.flags.lock().unwrap().core_asked.is_some_and(|at| at.elapsed() < SAME_REQUEST)
    }

    /// Что только что продолжило «включи спотифай».
    fn just_opened(&self) -> Option<Plan> {
        self.flags.lock().unwrap().opened.as_ref().filter(|(_, at)| at.elapsed() < SAME_REQUEST).map(|(plan, _)| plan.clone())
    }

    /// «Включи спотифай»: продолжить то, что стоит на паузе, а если нечего — включить музыку. Без нас ядро примет
    /// это за команду умного дома и отдаст Алисе.
    async fn open(&self) -> Option<Value> {
        if self.core_just_asked() {
            return None;
        }
        let seen = tokio::time::timeout(PLAY_REACH_BUDGET, self.seen_within(Duration::ZERO)).await.ok()?;
        // Играющее тоже «продолжаем»: ядро ставит паузу, пока слушает, и опрос мог её не застать.
        let Some(mut sp) = seen.sp.filter(|sp| !sp.elsewhere) else {
            return self.play_phrase(Want::Music, String::new()).await;
        };
        if let Err(e) = self.sound(vec![Op::Resume]).await {
            return Some(json!({"handled": true, "answer": e}));
        }
        self.flags.lock().unwrap().opened = Some((Plan::new(sp.uri.clone(), sp.title.clone(), None), Instant::now()));
        sp.status = "playing".into();
        let state = music::remote(Some(&sp), &self.view(Some(&sp)));
        Some(json!({"handled": true, "answer": "Продолжаю в Spotify.", "state": state}))
    }

    async fn play_phrase(&self, want: Want, query: String) -> Option<Value> {
        // Модель слышит ту же фразу и уже включила музыку сама: второй раз не нужно.
        if self.core_just_asked() {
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

/// Команды, которые меняют музыку: по одной, в порядке прихода. Остальное их не ждёт.
fn in_order(req: &Req) -> bool {
    matches!(
        req,
        Req::Play { .. } | Req::PlayId { .. } | Req::PlayLiked { .. } | Req::PlayPlaylist { .. } | Req::Related
            | Req::Pause | Req::Resume | Req::Stop | Req::Next | Req::Prev | Req::Seek { .. } | Req::Repeat(_)
    )
}

/// Следит за Soloist, пока жив плагин.
async fn watch_soloist(state: Arc<Mutex<Shared>>, core: HostLink, login: Arc<Login>) {
    let mut wait = EVENTS_RETRY.0;
    loop {
        let addr = state.lock().unwrap().ctx.soloist.ws_addr();
        if let Some(mut events) = Events::open(&addr).await {
            wait = EVENTS_RETRY.0;
            while let Some(sp) = events.playing().await {
                let sh = state.lock().unwrap().clone();
                sh.tell_playing(sp, &core).await;
            }
        } else {
            login.mend_soloist();
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(EVENTS_RETRY.1);
    }
}

/// Держит Soloist запущенным так, как просят настройки: через VPN, если он включён для Spotify, и со звуком
/// через плагин, если музыку просили приглушать. То и другое плеер узнаёт только при запуске, поэтому
/// его приходится перезапускать: один раз и когда музыки не слышно. Если ничего не включали, не трогает.
async fn guide_soloist(state: Arc<Mutex<Shared>>, login: Arc<Login>, root: String, core: HostLink) {
    let file = PathBuf::from(DATA_DIR).join(PROXY_FILE);
    let proc = PathBuf::from(format!("{root}/proc"));
    let mut road = net::road();
    let mut proxy: Option<Proxy> = None;
    let mut sound: Option<[tokio::task::JoinHandle<()>; 2]> = None;
    let mut tries = 0;
    // Для какой версии Soloist уже проверено, умеет ли мост не трогать кнопки.
    let mut checked = None;
    loop {
        let sh = state.lock().unwrap().clone();
        let version = Some(std::fs::read(sh.ctx.dir.join("version")).ok());
        if version != checked {
            checked = version;
            // На Мини 1 жесты YaJarvis узнаёт только из журнала Алисы: пусть их пока ловит мост.
            if !relay::is_mini1(&root) {
                crate::buttons::leave_to_jarvis(&sh.ctx.dir);
            }
        }
        let way = road.borrow_and_update().clone();
        let vpn = matches!(way, Some(Route::Vpn { .. }));
        let known = vpn || way == Some(Route::Direct);
        let env = login.soloist_env(&proc);
        let uses = |url: &str| env.as_ref().is_some_and(|e| relay::has_var(e, &format!("ALL_PROXY={url}")));
        // VPN могли выключить, пока плагин обновляли, а Soloist ещё ходит через прокси.
        if proxy.is_none() && (vpn || crate::proxy::saved(&file).is_some_and(|url| uses(&url))) {
            proxy = Proxy::open(&file, net::road()).await.inspect_err(|e| eprintln!("spotify-плагин: прокси для Soloist не открылся: {e}")).ok();
        }
        let mut right = !crate::buttons::unread(&sh.ctx.dir);
        if let Some(r) = &proxy {
            login.soloist_via(vpn.then(|| r.url.clone()));
            right &= !vpn || uses(&r.url);
        }
        // Soloist ещё играет в петлю, а забирать звук оттуда уже некому: музыки не слышно, ждать её конца незачем.
        let mut unheard = false;
        if let Some(env) = &env
            && let Some(on) = relay::arrange(&sh.ctx.dir, &root, sh.ctx.duck)
        {
            let fits = relay::fits(env, on);
            unheard = !on && !fits;
            right &= fits;
        }
        match (sound.is_some(), relay_setup(&sh.ctx.dir).is_some()) {
            (false, true) => {
                sound = start_relay(&sh.ctx.dir, core.clone()).map(|(volume, task)| {
                    sh.speaker.shared.store(true, Ordering::Relaxed);
                    state.lock().unwrap().relay = Some(volume.clone());
                    [task, tokio::spawn(mind_alice(sh.speaker.clone(), sh.level.clone(), volume))]
                });
            }
            (true, false) => {
                sh.speaker.shared.store(false, Ordering::Relaxed);
                state.lock().unwrap().relay = None;
                sound.take().into_iter().flatten().for_each(|t| t.abort());
            }
            _ => {}
        }
        // Пока Soloist перезапускается, его окружения не видно: это ещё не успех. А пока ядро не сказало, какой
        // дорогой идти, не перезапускаем: он ушёл бы мимо VPN.
        if right && env.is_some() {
            tries = 0;
        } else if !right && known && env.is_some() && tries < GUIDE_TRIES && (unheard || sh.quiet_now().await) {
            tries += 1;
            login.restart_soloist();
        }
        let _ = tokio::time::timeout(GUIDE_EVERY, road.changed()).await;
    }
}

fn shuffled(on: bool) -> &'static str {
    if on { "Перемешал." } else { "Включил по порядку." }
}

/// Результат операции: готовый ответ ядру или `value` к нему.
enum Done {
    Raw(Value),
    Value(Value),
}

/// Как часто смотреть, не пора ли погасить или зажечь кольцо.
const LIGHT_EVERY: Duration = Duration::from_secs(5);
/// За столько мост читает просьбу: он смотрит в файл двадцать раз в секунду.
const LIGHT_NEXT: Duration = Duration::from_millis(100);

/// Следит, чтобы свет в такт музыке горел, когда просят настройки. `zone` — часовой пояс из YaJarvis.
async fn mind_light(state: Arc<Mutex<Shared>>, root: String, zone: String, set: Arc<tokio::sync::Notify>) {
    let (mut keeper, mut told) = (light::Keeper::default(), false);
    loop {
        let ctx = state.lock().unwrap().ctx.clone();
        let utc = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |t| t.as_secs() as i64);
        let now = light::local(&zone, utc);
        if now.is_none() && matches!(ctx.light, Light::Day(..)) && !std::mem::replace(&mut told, true) {
            eprintln!("spotify-плагин: не знаю часовой пояс «{zone}», свет в такт музыке горит всегда");
        }
        let taken = light::led_by_yajarvis(&root, relay::available(&ctx.dir));
        let asked = keeper.keep(ctx.light, &ctx.dir, Path::new(DATA_DIR), taken, now);
        let _ = tokio::time::timeout(if asked { LIGHT_NEXT } else { LIGHT_EVERY }, set.notified()).await;
    }
}

/// Исполнитель очереди команд Soloist: по одной, по порядку, затем опрос состояния.
fn spawn_queue(
    cache: Arc<Cache>,
    pausing: Arc<Mutex<Option<Pausing>>>,
    speaker: Arc<Speaker>,
) -> tokio::sync::mpsc::UnboundedSender<Order> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Order>();
    tokio::spawn(async move {
        while let Some(Order { soloist, op, quick }) = rx.recv().await {
            let pause = matches!(op, Op::Pause);
            if quick && op == Op::Resume {
                speaker.free().await;
            }
            let direct = quick && crate::events::command(&soloist.ws_addr(), &op).await.is_some();
            match if direct { Ok(()) } else { soloist.cmd(op).await } {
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
        // Страница артиста начинается с популярных треков, но только по порядку.
        let shuffle = shuffle.or_else(|| uri.starts_with("spotify:artist:").then_some(false));
        let mut ops = Vec::new();
        if let Some(on) = shuffle {
            ops.push(Op::Shuffle(on));
        }
        ops.push(Op::Play(Some(uri.clone())));
        Plan { ops, shuffle, label, uri, made: Instant::now() }
    }

    fn with_shuffle(self, on: bool) -> Plan {
        Plan { made: self.made, ..Plan::new(self.uri, self.label, Some(on)) }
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

pub struct SpotifyPlugin {
    state: Arc<Mutex<Shared>>,
    login: Arc<Login>,
    server: Mutex<Option<(u16, tokio::task::JoinHandle<()>)>>,
    core: Option<HostLink>,
    watch: Option<tokio::task::JoinHandle<()>>,
    /// Следит, как запущен Soloist: через VPN ли он ходит и куда играет.
    guide: Option<tokio::task::JoinHandle<()>>,
    /// Следит за светом в такт музыке; будят его, когда сменили настройку.
    light: Option<tokio::task::JoinHandle<()>>,
    light_set: Arc<tokio::sync::Notify>,
    /// Корень файловой системы; не пуст только в тестах.
    root: String,
}

/// Дольше ядро звук не держит: оно само ждёт колонку до 3 с.
const PCM_WAIT: Duration = Duration::from_secs(4);

/// Ретранслятор, если он настроен: команды входа и выхода. Тесты подменяют их через окружение.
fn relay_setup(dir: &Path) -> Option<(Vec<String>, Vec<String>)> {
    let split = |cmd: String| cmd.split_whitespace().map(String::from).collect::<Vec<_>>();
    let aplay = std::env::var("JARVIS_SPOTIFY_APLAY").map(split).unwrap_or_else(|_| relay::aplay_command());
    match std::env::var("JARVIS_SPOTIFY_CAPTURE") {
        Ok(cmd) => Some((split(cmd), aplay)),
        Err(_) => relay::available(dir).then(|| (relay::capture_command(), aplay)),
    }
}

/// Звук Soloist из петли ALSA в ядро.
fn start_relay(dir: &Path, core: HostLink) -> Option<(relay::Volume, tokio::task::JoinHandle<()>)> {
    let (capture, aplay) = relay_setup(dir)?;
    eprintln!("spotify-плагин: звук Spotify идёт через ядро");
    let volume = relay::Volume::default();
    let core: relay::Core = Arc::new(move |method, params| {
        let core = core.clone();
        Box::pin(async move { core.call(method, params, PCM_WAIT).await })
    });
    Some((volume.clone(), relay::spawn(capture, volume, aplay, core)))
}

/// Как часто смотреть, не заговорила ли Алиса.
const ALICE_EVERY: Duration = Duration::from_millis(100);

/// Алиса договорила, если к динамику столько никто другой не подключён.
const ALICE_TAIL: Duration = Duration::from_millis(500);
/// Как часто пересчитывать подключённых к микшеру, пока Алиса молчит.
const COUNT_EVERY: Duration = Duration::from_secs(1);
/// Дольше после снятой отметки не ждём: к микшеру мог надолго подключиться кто-то посторонний.
const ALICE_MAX: Duration = Duration::from_secs(120);

/// Держит музыку тихой, пока Алиса слушает, думает и отвечает. Ядро приглушает её лишь на пару секунд после
/// вопроса. Мост Soloist ставит отметку на весь разговор, но через 30 с снимает её для страховки, поэтому
/// после неё смотрим, звучит ли вместе с музыкой кто-то, кого до вопроса не было. На Станции Миди к микшеру
/// всегда подключён системный процесс, и он не в счёт.
async fn mind_alice(speaker: Arc<Speaker>, level: Arc<tokio::sync::watch::Sender<Level>>, volume: relay::Volume) {
    let (mut marked, mut quiet_until): (Option<Instant>, Option<Instant>) = (None, None);
    // Меньшее из двух последних: Алиса подключается чуть раньше отметки, и сама она не «обычный» сосед.
    let (mut usual, mut last, mut counted): (u64, u64, Option<Instant>) = (0, 0, None);
    // Кто подключён к микшеру, кроме нас самих.
    let others = || speaker.mixer_users().saturating_sub(volume.on_mixer() as u64);
    loop {
        let now = Instant::now();
        let busy = speaker.alice_is_busy();
        if busy {
            marked = Some(now);
        }
        let still = quiet_until.is_some_and(|at| now < at);
        if busy || (still && marked.is_some_and(|at| now - at < ALICE_MAX) && others() > usual) {
            quiet_until = Some(now + ALICE_TAIL);
        } else if !still && counted.is_none_or(|at| now - at >= COUNT_EVERY) {
            let count = others();
            (usual, last, counted) = (count.min(last), count, Some(now));
        }
        let full = Some(level.borrow().full as f32).filter(|v| *v > 0.0).unwrap_or(relay::NORMAL);
        volume.hush((busy || still).then_some(full));
        tokio::time::sleep(ALICE_EVERY).await;
    }
}

/// Плагин удаляют, а Soloist остаётся: дальше он играет сам, без петли и прокси, которые держал плагин.
async fn release_soloist(dir: &std::path::Path, root: &str, login: &Login) {
    let env = login.soloist_env(&PathBuf::from(format!("{root}/proc"))).unwrap_or_default();
    let looped = relay::arrange(dir, root, false) == Some(false) && !relay::fits(&env, false);
    let proxied = crate::proxy::saved(&PathBuf::from(DATA_DIR).join(PROXY_FILE)).is_some_and(|url| relay::has_var(&env, &format!("ALL_PROXY={url}")));
    if crate::buttons::give_back(dir) | looped | proxied {
        login.soloist_via(None);
        login.restart_soloist();
        // Не успеет — `start.sh` закончит и без плагина: у него своя группа процессов.
        let done = async {
            while login.soloist_changing() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        let _ = tokio::time::timeout(RELEASE_FOR, done).await;
    }
}

/// Плагин удаляют: зажигает свет, который погасил он. Мост молчит — долго не ждём: время нужно и `release_soloist`.
async fn release_light(dir: &Path) {
    for _ in 0..6 {
        if !light::give_back(dir, Path::new(DATA_DIR)) {
            return;
        }
        tokio::time::sleep(LIGHT_NEXT).await;
    }
}

impl SpotifyPlugin {
    /// `core` — связь с ядром; без неё плагин только отвечает.
    /// `zone` — часовой пояс колонки.
    pub fn new(settings: &Map<String, Value>, core: Option<HostLink>, zone: &str) -> Self {
        let cache = Arc::new(Cache::default());
        let pausing = Arc::new(Mutex::new(None));
        // Другая папка бывает только в тестах.
        let root = settings.get("root_dir").and_then(Value::as_str).unwrap_or("");
        let speaker = Arc::new(Speaker::new(root));
        let state = Arc::new(Mutex::new(Shared {
            ctx: Arc::new(Ctx::build(settings, None)),
            relay: None,
            flags: Arc::new(Mutex::new(Flags::default())),
            cache: cache.clone(),
            album_cache: Arc::default(),
            shelf: Arc::new(Mutex::new(Shelf::default())),
            queue: spawn_queue(cache, pausing.clone(), speaker.clone()),
            speaker,
            pausing,
            level: Arc::new(tokio::sync::watch::channel(Level::default()).0),
            polled: Arc::new(Mutex::new(None)),
            reported_active: Arc::new(AtomicBool::new(false)),
            orders: Arc::default(),
        }));
        // Страница входа сохранила или удалила данные: пересобрать ключи и сбросить кэши токенов.
        let st = state.clone();
        let on_change: OnChange = Box::new(move |settings| keys_changed(&st, settings));
        let setup = Setup::new(setup::Env { work: format!("{root}/tmp/soloist-setup").into(), ..Default::default() });
        let login = Arc::new(Login::new(PathBuf::from(DATA_DIR), settings.clone(), web::Base::default(), on_change).with_setup(setup));
        let watch = core.clone().map(|core| tokio::spawn(watch_soloist(state.clone(), core, login.clone())));
        if let Some(core) = core.clone() {
            tokio::spawn(net::follow(core));
        }
        let light_set = Arc::new(tokio::sync::Notify::new());
        let light = core.is_some().then(|| tokio::spawn(mind_light(state.clone(), root.to_string(), zone.to_string(), light_set.clone())));
        let guide = core.clone().map(|core| tokio::spawn(guide_soloist(state.clone(), login.clone(), root.to_string(), core)));
        let p = SpotifyPlugin { state, login, server: Mutex::new(None), core, watch, guide, light, light_set, root: root.to_string() };
        p.apply(settings, true);
        p
    }

    fn shared(&self) -> Shared {
        self.state.lock().unwrap().clone()
    }

    /// Договорить и закончить разговор: пока он открыт, музыка стоит на паузе. После `play_music` ядро делает это
    /// само, а после инструмента плагина ждёт продолжения. До YaJarvis 0.11.6 вызова нет, и всё идёт по-старому.
    /// `now` — молча, не дожидаясь ответа.
    fn close_dialog(core: Option<HostLink>, now: bool) {
        if let Some(core) = core {
            tokio::spawn(async move { core.call("dialog.close", json!({"now": now}), TELL_WAIT).await });
        }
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
        self.light_set.notify_one();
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
        if server.as_ref().is_none_or(|(_, h)| h.is_finished()) {
            let addr = SocketAddr::from((Ipv4Addr::UNSPECIFIED, login::PORT));
            let (port, handle) = match login::bind_with_fallback(addr, login::FALLBACK_PORT).and_then(|l| login::serve(self.login.clone(), l)) {
                Ok((local, h)) => (local.port(), h),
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
            *server = Some((port, handle));
        }
        let host = login::pick_lan_ip(&login::interfaces()).map_or("<ip колонки>".to_string(), |ip| ip.to_string());
        Some(format!("http://{host}:{}", server.as_ref()?.0))
    }
}

impl Plugin for SpotifyPlugin {
    fn request(&self, method: &str, params: Value) -> Response<'_> {
        let method = method.to_string();
        let sh = self.shared();
        // Сразу, а не в очереди ответов: порядок громкостей важен.
        if method == "volume" && let Some(v) = params["v"].as_f64() {
            sh.level.send_modify(|l| l.hear(v));
            if let Some(relay) = &sh.relay {
                relay.set(v as f32);
            }
        }
        if method == "event" {
            sh.dialog(params["type"].as_str().unwrap_or(""));
        }
        if method == "uninstall" {
            [&self.guide, &self.light].into_iter().flatten().for_each(|h| h.abort());
        }
        let (login, core, root) = (self.login.clone(), self.core.clone(), self.root.clone());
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
                "tool" if params["name"] == crate::catalog::TOOL => {
                    let result = tokio::time::timeout(TOOL_BUDGET, async {
                        let args = &params["arguments"];
                        let sp = sh.ctx.soloist.now().await;
                        let api = crate::catalog::Catalog {
                            keys: &sh.ctx.keys,
                            base: &web::Base::default(),
                        };
                        if args["action"] == "tracks"
                            && let Some(p) = sp.as_ref().filter(|v| crate::album::usable(v))
                        {
                            let name = args["album"].as_str().unwrap_or("").trim();
                            let artist = args["artist"].as_str().unwrap_or("").trim();
                            if (name.is_empty() || name.eq_ignore_ascii_case(&p.album))
                                && (artist.is_empty() || artist.to_lowercase() == p.primary_artist.to_lowercase())
                            {
                                return sh
                                    .album_cache
                                    .list(&api, p, args["offset"].as_u64().unwrap_or(0) as usize)
                                    .await;
                            }
                        }
                        api.info(args, sp.as_ref()).await
                    })
                    .await
                    .unwrap_or_else(|_| Err("Spotify не ответил вовремя.".into()));
                    Ok(result
                        .unwrap_or_else(|e| format!("Не удалось получить справку Spotify. {e}"))
                        .into())
                }
                "music" => {
                    let r = sh.music(&params).await;
                    // «Перемотай на минуту» — просьба закончена, а ядро слушает дальше. «Дальше» и лайк сюда не входят: они чаще
                    // приходят из панели и от быстрых слов и оборвали бы чужой разговор.
                    if matches!(params["op"].as_str(), Some("seek" | "repeat")) && r["error"].is_null() {
                        // Перемотку слышно и так: ответ не нужен.
                        Self::close_dialog(core, params["op"] == "seek");
                    }
                    Ok(r)
                }
                "tool" if params["name"] == ALBUM_TOOL => {
                    let album = params["arguments"]["album"].as_str().unwrap_or("").trim();
                    if album.is_empty() {
                        return Ok("Какой альбом включить?".into());
                    }
                    let ask = json!({"op": "play", "args": {"query": format!("альбом {album}")}});
                    let Ok(r) = tokio::time::timeout(TOOL_BUDGET, sh.music(&ask)).await else { return Ok(BUSY.into()) };
                    if let Some(e) = r["error"].as_str() {
                        return Ok(e.into());
                    }
                    Self::close_dialog(core, false);
                    Ok(format!("Включаю альбом {}.", r["value"]["Title"].as_str().unwrap_or(album)).into())
                }
                "tool" if params["name"] == PLAYLISTS_TOOL => {
                    match tokio::time::timeout(TOOL_BUDGET, sh.library(false)).await {
                        Ok(library) => library.map(|v| library::told(&v).into()),
                        Err(_) => Err(fail("слишком долго")),
                    }
                }
                "tool" if params["name"] == SHUFFLE_TOOL => {
                    let on = params["arguments"]["on"].as_bool().unwrap_or(true);
                    let act = async {
                        let _turn = sh.orders.lock().await;
                        sh.shuffle(on).await
                    };
                    let Ok(done) = tokio::time::timeout(TOOL_BUDGET, act).await else { return Ok(BUSY.into()) };
                    if done.is_some() {
                        Self::close_dialog(core, false);
                    }
                    Ok(done.unwrap_or(NOTHING).into())
                }
                "tool" if params["name"] == RESUME_TOOL => {
                    let act = async {
                        let _turn = sh.orders.lock().await;
                        if sh.core_just_asked() {
                            return json!("Уже включаю.");
                        }
                        let done = sh.open().await;
                        Self::close_dialog(core, false);
                        done.map_or_else(|| fail("не отвечает").into(), |r| r["answer"].clone())
                    };
                    Ok(tokio::time::timeout(TOOL_BUDGET, act).await.unwrap_or(json!(BUSY)))
                }
                "command" => {
                    let text = params.as_str().unwrap_or("");
                    let r = tokio::time::timeout(COMMAND_BUDGET, sh.command(text)).await.ok().flatten();
                    Ok(r.unwrap_or(Value::Null))
                }
                // Ядро ждёт уборки 6 секунд.
                "uninstall" => {
                    // Сначала свет: при перезапуске Soloist мост лежит несколько секунд и просьбу не прочтёт.
                    release_light(&sh.ctx.dir).await;
                    release_soloist(&sh.ctx.dir, &root, &login).await;
                    Ok(Value::Null)
                }
                _ => Ok(Value::Null),
            }
        })
    }

    /// Музыку модель включает инструментом ядра, а плейлистов хозяина не знает, перемешать играющее и продолжить Spotify
    /// с паузы без него не умеет.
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
            "description": "Включить или выключить режим «вперемешку» для того, что уже играет в Spotify, не меняя музыку. \
                Вызывай, когда просят «вперемешку», «перемешай», «включи режим вперемешку», «в случайном порядке», «по порядку», \
                «выключи перемешивание» и не называют, что включить. play_music и «мои лайки» в этом случае не нужны. \
                Ответь одним-двумя словами: разговор после этого закончится.",
            "parameters": {
                "type": "object",
                "properties": {"on": {"type": "boolean", "description": "true — вперемешку, false — по порядку"}},
                "required": ["on"]
            }
        }), json!({
            "type": "function",
            "name": RESUME_TOOL,
            "description": "Включить Spotify, когда просят просто «включи спотифай», «запусти Spotify», «вруби мой спотифай», «через спотифай» \
                и не говорят, что именно включить: продолжит то, что стояло на паузе. Вызывай его вместо play_music и не подставляй туда «музыка». \
                Если назвали музыку, песню, исполнителя, плейлист, лайки или рекомендации — это play_music, а альбом — spotify_album. \
                Ответь одним-двумя словами: разговор после этого закончится.",
            "parameters": {"type": "object", "properties": {}}
        }), json!({
            "type": "function",
            "name": ALBUM_TOOL,
            "description": "Включить альбом в Spotify: «включи альбом Последний герой», «последний альбом Кино», «весь альбом Ночь». \
                Вызывай его вместо play_music, когда сказали «альбом» и назвали Spotify, или он сейчас играет, или он основной сервис \
                хозяина: play_music включит песню с тем же названием. Для альбома из другого сервиса — play_music. \
                Ответь одним-двумя словами: разговор после этого закончится.",
            "parameters": {
                "type": "object",
                "properties": {"album": {"type": "string", "description": "исполнитель и название альбома, например «Кино Последний герой»; \
                    если название не сказали — только исполнитель, для последнего альбома — «последний Кино»"}},
                "required": ["album"]
            }
        }), crate::catalog::schema()]
    }

    fn configure(&self, settings: Map<String, Value>) {
        self.apply(&settings, false);
    }

    fn stop(&self) {
        if let Some((_, h)) = self.server.lock().unwrap().take() {
            h.abort();
        }
        if let Some(h) = &self.watch {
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
        let p = SpotifyPlugin::new(&settings, None, "");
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
        let p = SpotifyPlugin::new(&settings, None, "");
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

fn confirmed_song(uri: &str, sp: &SpotState) -> bool {
    sp.status == "playing" && !sp.buffering && !sp.elsewhere && sp.uri == uri
}

impl Shared {
    async fn checked_play(&self, mut plan: Plan) -> Result<Value, String> {
        if !plan.uri.starts_with("spotify:track:") || !self.ctx.duck || self.relay.is_none() {
            return Ok(plan.track());
        }
        let mut last = String::new();
        let confirmed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(sp) = self.ctx.soloist.now().await
                    && sp.status == "playing"
                    && !sp.buffering
                    && !sp.elsewhere
                {
                    last = format!("{} — {}", sp.artists, sp.title);
                    if confirmed_song(&plan.uri, &sp) {
                        if !sp.title.is_empty() && !sp.artists.is_empty() {
                            plan.label = last.clone();
                        }
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
        .await;
        if confirmed.is_ok() {
            Ok(plan.track())
        } else {
            let actual = if last.is_empty() {
                String::new()
            } else {
                format!(" Сейчас играет «{last}».")
            };
            Err(format!(
                "Soloist не подтвердил запуск «{}» на колонке.{actual}",
                plan.label
            ))
        }
    }
}

#[test]
fn verify_local_playback() {
    let mut sp = crate::soloist::parse_now(include_str!("../tests/fixtures/now_playing.json")).unwrap();
    let id = sp.uri.clone();
    assert!(!confirmed_song(&id, &sp));
    sp.status = "playing".into();
    sp.elsewhere = false;
    assert!(!confirmed_song("spotify:track:wrong", &sp));
    assert!(confirmed_song(&id, &sp));
    sp.buffering = true;
    assert!(!confirmed_song(&id, &sp));
    sp.buffering = false;
    sp.elsewhere = true;
    assert!(!confirmed_song(&id, &sp));
}
