//! Spotify Web API: поиск, лайки, «любимое» и «волна». HTTP тонкий и блокирующий (ureq, rustls)
//! в `spawn_blocking`; чистые части (URL, разбор ответов) тестируются отдельно.

use crate::keys::{self, Keys};
use crate::net::{self, Route};
use crate::pick::{Kind, Pick, album_name, artist_name, pick};
use serde_json::Value;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const ACCOUNTS: &str = "https://accounts.spotify.com";
const API: &str = "https://api.spotify.com";
/// В аккаунте нет ни одного лайка: ни любимого, ни рекомендаций по нему.
pub const EMPTY_LIKED: &str = "в любимом пусто";
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

/// Базовые адреса; подменяются в тестах.
#[derive(Clone)]
pub struct Base {
    pub accounts: String,
    pub api: String,
}

impl Default for Base {
    fn default() -> Self {
        // Тесты протокола запускают плагин отдельным процессом и подставляют свой Spotify.
        #[cfg(debug_assertions)]
        if let Ok(url) = std::env::var("JARVIS_SPOTIFY_API") {
            return Base { accounts: url.clone(), api: url };
        }
        Base { accounts: ACCOUNTS.into(), api: API.into() }
    }
}

static APP_TOKEN: Mutex<Option<(String, Instant)>> = Mutex::new(None);
static USER_TOKEN: Mutex<Option<(String, Instant)>> = Mutex::new(None);

/// Сбросить кэши токенов: ключи сменились, чужой токен использовать нельзя.
pub fn reset_tokens() {
    *APP_TOKEN.lock().unwrap() = None;
    *USER_TOKEN.lock().unwrap() = None;
}

pub fn search_types(kind: Kind) -> &'static str {
    match kind {
        Kind::Any => "track,artist,album,playlist",
        Kind::Track => "track",
        Kind::Artist => "artist",
        Kind::Album => "album",
        Kind::Playlist => "playlist",
        Kind::Podcast => "show,episode",
    }
}

pub fn enc(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

pub fn search_url(base: &str, query: &str, kind: Kind) -> String {
    format!("{base}/v1/search?q={}&type={}&limit=5", enc(query), enc(search_types(kind)))
}

pub fn library_url(base: &str, uri: &str) -> String {
    format!("{base}/v1/me/library?uris={}", enc(uri))
}

pub fn tracks_url(base: &str, limit: u32, offset: u64) -> String {
    format!("{base}/v1/me/tracks?limit={limit}&offset={offset}")
}

pub fn basic_auth(id: &str, secret: &str) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let data = format!("{id}:{secret}").into_bytes();
    let mut o = String::from("Basic ");
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        o.push(T[(n >> 18) as usize & 63] as char);
        o.push(T[(n >> 12) as usize & 63] as char);
        o.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        o.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    o
}

pub struct TokenReply {
    pub access: String,
    pub ttl: u64,
    pub rotated: Option<String>,
}

pub fn parse_token(v: &Value) -> Result<TokenReply, String> {
    let access = v.get("access_token").and_then(Value::as_str).ok_or("spotify token: нет access_token")?.to_string();
    let ttl = v.get("expires_in").and_then(Value::as_u64).unwrap_or(3600).saturating_sub(60).max(30);
    let rotated = v.get("refresh_token").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    Ok(TokenReply { access, ttl, rotated })
}

pub fn parse_me(v: &Value) -> Option<String> {
    let id = v.get("id")?.as_str().filter(|s| !s.is_empty())?;
    Some(format!("spotify:user:{id}:collection"))
}

pub fn parse_total(v: &Value) -> u64 {
    v.get("total").and_then(Value::as_u64).unwrap_or(0)
}

pub fn parse_track_id(v: &Value) -> Option<String> {
    let uri = v.pointer("/items/0/track/uri")?.as_str()?;
    let id = uri.strip_prefix("spotify:track:")?;
    (!id.is_empty()).then(|| id.to_string())
}

pub fn wave_from_id(id: &str) -> String {
    format!("spotify:station:track:{id}")
}

/// Ответ без секретов: код и тело (для JSON).
struct Reply {
    status: u16,
    body: String,
}

/// Отказы, при которых входить заново бесполезно: что пишет Spotify, что это значит и что делать.
const REFUSALS: [(&str, &str, &str); 4] = [
    (
        "unavailable in this country",
        "колонка выходит в интернет из страны, где Spotify не работает",
        "Включите переключатель «Spotify» в настройках VPN Джарвиса (нужен YaJarvis 0.11.8). Если он уже включён, выберите сервер в другой стране.",
    ),
    ("not registered", NOT_LISTED, ADD_USER),
    ("not be registered", NOT_LISTED, ADD_USER),
    ("premium subscription required", "владельцу приложения Spotify нужна подписка Premium", "Когда она появится, всё заработает само."),
];
const NOT_LISTED: &str = "аккаунта нет в списке User Management вашего приложения Spotify";
const ADD_USER: &str = "Добавьте его на developer.spotify.com/dashboard: ваше приложение, раздел User Management.";

pub const EXPIRED: &str = "вход в Spotify устарел";
pub const NO_SCOPE: &str = "входу в Spotify не хватает разрешений";
pub const BAD_KEYS: &str = "Spotify не принимает ключи приложения";

/// Понятная причина отказа, а если её нет — код HTTP.
fn refused(r: &Reply) -> String {
    let body = r.body.to_lowercase();
    let said = |words: &str| body.contains(words);
    let known = REFUSALS.iter().find(|(words, ..)| r.status == 403 && said(words)).map(|(_, why, _)| *why);
    match r.status {
        _ if known.is_some() => known.unwrap_or_default().into(),
        400 | 401 if said("invalid_client") => BAD_KEYS.into(),
        400 if said("invalid_grant") => EXPIRED.into(),
        401 => EXPIRED.into(),
        403 if said("insufficient client scope") => NO_SCOPE.into(),
        429 => "слишком много запросов подряд".into(),
        500..=599 => format!("сбой на стороне Spotify (HTTP {})", r.status),
        n => format!("HTTP {n}"),
    }
}

/// Spotify ответил и отказал: дело не во входе и не в связи.
pub fn is_refusal(e: &str) -> bool {
    REFUSALS.iter().any(|(_, why, _)| *why == e)
}

/// Что делать с отказом.
pub fn cure(e: &str) -> &'static str {
    REFUSALS.iter().find(|(_, why, _)| *why == e).map_or("", |(.., cure)| cure)
}

/// Поможет только новый вход.
pub fn needs_login(e: &str) -> bool {
    e == EXPIRED || e == NO_SCOPE
}

/// Запрос к Spotify по той дороге, которую выбрал хозяин: напрямую или через VPN Джарвиса.
async fn http(method: &'static str, url: String, auth: String, form: &[(&'static str, &str)]) -> Result<Reply, String> {
    let agent = ureq::AgentBuilder::new().timeout(HTTP_TIMEOUT);
    let agent = match net::known(&mut net::road()).await {
        Route::Direct => agent,
        Route::Vpn { socks, user, pass } => {
            let proxy = ureq::Proxy::new(format!("socks5://{user}:{pass}@{socks}"));
            agent.proxy(proxy.map_err(|_| format!("{}: непонятный адрес", net::VPN_DOWN))?)
        }
        Route::Blocked(why) => return Err(format!("{}: {why}", net::VPN_DOWN)),
    };
    let form: Vec<(&'static str, String)> = form.iter().map(|(k, v)| (*k, v.to_string())).collect();
    // Лайку и очереди тело ответа не нужно: хватает кода.
    let reads = method == "GET" || !form.is_empty();
    tokio::task::spawn_blocking(move || {
        let req = agent.build().request(method, &url).set("Authorization", &auth);
        let res = if !form.is_empty() {
            req.send_form(&form.iter().map(|(k, v)| (*k, v.as_str())).collect::<Vec<_>>())
        } else if method == "GET" {
            req.call()
        } else {
            req.set("Content-Length", "0").send_bytes(&[])
        };
        match res {
            Ok(r) | Err(ureq::Error::Status(_, r)) => {
                let status = r.status();
                match r.into_string() {
                    Ok(body) => Ok(Reply { status, body }),
                    Err(_) if reads && (200..300).contains(&status) => Err("не удалось прочитать ответ Spotify".into()),
                    // Отказ и без тела понятен по коду.
                    Err(_) => Ok(Reply { status, body: String::new() }),
                }
            }
            Err(_) => Err("нет связи со Spotify".into()),
        }
    })
    .await
    .map_err(|_| "внутренняя ошибка".to_string())?
}

fn cached(slot: &Mutex<Option<(String, Instant)>>) -> Option<String> {
    slot.lock().unwrap().as_ref().filter(|(_, exp)| Instant::now() < *exp).map(|(t, _)| t.clone())
}

fn store(slot: &Mutex<Option<(String, Instant)>>, t: &str, ttl: u64) {
    *slot.lock().unwrap() = Some((t.to_string(), Instant::now() + Duration::from_secs(ttl)));
}

async fn app_token(keys: &Keys, base: &Base) -> Result<String, String> {
    if let Some(t) = cached(&APP_TOKEN) {
        return Ok(t);
    }
    let url = format!("{}/api/token", base.accounts);
    let auth = basic_auth(&keys.client_id, &keys.client_secret);
    let r = http("POST", url, auth, &[("grant_type", "client_credentials")]).await?;
    if !(200..300).contains(&r.status) {
        return Err(refused(&r));
    }
    let v: Value = serde_json::from_str(&r.body).map_err(|_| "ответ не разобрать".to_string())?;
    let t = parse_token(&v)?;
    store(&APP_TOKEN, &t.access, t.ttl);
    Ok(t.access)
}

/// Какие refresh-токены пробовать: сначала действующий (возможно ротированный), затем токен из настроек.
pub fn refresh_candidates(configured: &str, effective: &str) -> Vec<String> {
    let mut v = vec![effective.to_string()];
    if effective != configured {
        v.push(configured.to_string());
    }
    v
}

/// `invalid_grant` в теле ответа токен-эндпойнта: токен отозван или устарел.
pub fn is_invalid_grant(status: u16, body: &str) -> bool {
    status == 400 && serde_json::from_str::<Value>(body).ok().and_then(|v| v.get("error").and_then(Value::as_str).map(|e| e == "invalid_grant")).unwrap_or(false)
}

static USER_REFRESH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn user_token(keys: &Keys, base: &Base, store_path: &Path) -> Result<String, String> {
    if !keys.has_user() {
        return Err("нет refresh-токена".into());
    }
    if let Some(t) = cached(&USER_TOKEN) {
        return Ok(t);
    }
    // Один обмен за раз; второй вызов найдёт токен в кэше.
    let _guard = USER_REFRESH.lock().await;
    if let Some(t) = cached(&USER_TOKEN) {
        return Ok(t);
    }
    let auth = basic_auth(&keys.client_id, &keys.client_secret);
    let effective = keys::effective_refresh(&keys.refresh_token, store_path);
    let mut last = String::new();
    for rt in refresh_candidates(&keys.refresh_token, &effective) {
        let (url, auth) = (format!("{}/api/token", base.accounts), auth.clone());
        let r = http("POST", url, auth, &[("grant_type", "refresh_token"), ("refresh_token", &rt)]).await?;
        if (200..300).contains(&r.status) {
            let v: Value = serde_json::from_str(&r.body).map_err(|_| "ответ не разобрать".to_string())?;
            let t = parse_token(&v)?;
            if let Some(new) = &t.rotated {
                keys::save_rotated(&keys.refresh_token, new, store_path);
            }
            store(&USER_TOKEN, &t.access, t.ttl);
            return Ok(t.access);
        }
        last = refused(&r);
        if !is_invalid_grant(r.status, &r.body) {
            break;
        }
    }
    Err(last)
}

/// Ответ обмена кода авторизации.
pub struct Exchange {
    pub access: String,
    pub refresh: String,
}

/// Обмен кода со страницы входа на токены. Ошибка — короткая причина без секретов.
pub async fn exchange_code(base: &Base, keys: &Keys, code: &str, redirect_uri: &str) -> Result<Exchange, String> {
    let url = format!("{}/api/token", base.accounts);
    let auth = basic_auth(&keys.client_id, &keys.client_secret);
    let form = [("grant_type", "authorization_code"), ("code", code), ("redirect_uri", redirect_uri)];
    let r = http("POST", url, auth, &form).await?;
    if !(200..300).contains(&r.status) {
        return Err(if is_invalid_grant(r.status, &r.body) { "invalid_grant".into() } else { refused(&r) });
    }
    let v: Value = serde_json::from_str(&r.body).map_err(|_| "ответ не разобрать".to_string())?;
    let t = parse_token(&v)?;
    let refresh = t.rotated.ok_or_else(|| "в ответе нет refresh-токена".to_string())?;
    Ok(Exchange { access: t.access, refresh })
}

/// Имя пользователя для показа: `display_name`, иначе `id`.
pub fn parse_display_name(v: &Value) -> Option<String> {
    ["display_name", "id"]
        .iter()
        .filter_map(|k| v.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_string)
}

fn me_reply(r: Reply) -> Result<String, String> {
    if !(200..300).contains(&r.status) {
        return Err(refused(&r));
    }
    let v: Value = serde_json::from_str(&r.body).map_err(|_| "ответ не разобрать".to_string())?;
    parse_display_name(&v).ok_or_else(|| "нет имени".to_string())
}

/// `GET /v1/me` с уже полученным access-токеном.
pub async fn me_with_access(base: &Base, access: &str) -> Result<String, String> {
    let (u, auth) = (format!("{}/v1/me", base.api), format!("Bearer {access}"));
    me_reply(http("GET", u, auth, &[]).await?)
}

/// `GET /v1/me` от имени сохранённого пользователя.
pub async fn me_name(keys: &Keys, base: &Base, store_path: &Path) -> Result<String, String> {
    me_reply(user_call(keys, base, store_path, "GET", format!("{}/v1/me", base.api)).await?)
}

pub async fn search(keys: &Keys, query: &str, kind: Kind) -> Result<Option<Pick>, String> {
    search_at(&Base::default(), keys, query, kind).await
}

pub async fn search_at(base: &Base, keys: &Keys, query: &str, kind: Kind) -> Result<Option<Pick>, String> {
    if matches!(kind, Kind::Any | Kind::Track)
        && let Some((a, t)) = crate::pick::requested_song(query)
    {
        let clean = |s: &str| {
            s.replace(['"', '«', '»'], " ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        let (artist, title) = (clean(a), clean(t));
        let mut filter = format!("track:\"{title}\"");
        if !artist.is_empty() {
            filter.push_str(&format!(" artist:\"{artist}\""));
        }
        for q in [filter, format!("{artist} {title}").trim().to_owned()] {
            let url = search_url(&base.api, &q, Kind::Track).replace("&limit=5", "&limit=10");
            let v = app_get(keys, base, url).await?;
            if let Some(p) = crate::pick::exact_song(&v, a, t) {
                return Ok(Some(p));
            }
        }
        return Ok(None);
    }
    // Просили альбом. Нет такого — так и скажем: песня с этим названием или другой альбом исполнителя его не заменят.
    // Другое дело песня, которая сама называется «Старый альбом».
    if kind == Kind::Any && let Some(name) = album_name(query) {
        let v = app_get(keys, base, search_url(&base.api, &name, Kind::Album)).await?;
        if let Some(p) = crate::pick::album(&name, &v) {
            return Ok(Some(p));
        }
        let general = app_get(keys, base, search_url(&base.api, query, kind)).await?;
        return Ok(crate::pick::song_named_album(query, &general));
    }
    let general = app_get(keys, base, search_url(&base.api, query, kind)).await?;
    let found = pick(query, kind, &general);
    // «Группа Алиса» в общем поиске не нашлась: ищем по имени, без слова «группа».
    let Some(name) = artist_name(query).filter(|_| kind == Kind::Any && found.is_none()) else { return Ok(found) };
    for (kind, loose) in [(Kind::Any, false), (Kind::Artist, true)] {
        let v = app_get(keys, base, search_url(&base.api, &name, kind)).await?;
        if let Some(p) = crate::pick::band(&name, &v, loose) {
            return Ok(Some(p));
        }
    }
    Ok(crate::pick::song_called(query, &general, false))
}

/// Запрос с пользовательским токеном и одним повтором на 401.
async fn user_call(keys: &Keys, base: &Base, store_path: &Path, method: &'static str, url: String) -> Result<Reply, String> {
    for attempt in 0..2 {
        let tok = user_token(keys, base, store_path).await?;
        let (u, auth) = (url.clone(), format!("Bearer {tok}"));
        let r = http(method, u, auth, &[]).await?;
        if r.status == 401 && attempt == 0 {
            *USER_TOKEN.lock().unwrap() = None;
            continue;
        }
        return Ok(r);
    }
    Err(EXPIRED.into())
}

/// Подходят ли ключи приложения. `Err` — Spotify не ответил, и это не значит, что они неверны.
pub async fn check_app(base: &Base, keys: &Keys) -> Result<bool, String> {
    let (url, auth) = (format!("{}/api/token", base.accounts), basic_auth(&keys.client_id, &keys.client_secret));
    let r = http("POST", url, auth, &[("grant_type", "client_credentials")]).await?;
    match r.status {
        200..=299 => Ok(true),
        400 | 401 => Ok(false),
        _ => Err(refused(&r)),
    }
}

/// JSON по пользовательскому токену. Ошибка — код HTTP (0 — нет связи) и причина.
pub async fn user_get(keys: &Keys, base: &Base, store_path: &Path, url: String) -> Result<Value, (u16, String)> {
    let r = user_call(keys, base, store_path, "GET", url).await.map_err(|e| (0, e))?;
    if !(200..300).contains(&r.status) {
        return Err((r.status, refused(&r)));
    }
    serde_json::from_str(&r.body).map_err(|_| (0, "ответ не разобрать".to_string()))
}

/// JSON по токену приложения: поиск не требует входа.
pub async fn app_get(keys: &Keys, base: &Base, url: String) -> Result<Value, String> {
    if !keys.can_search() {
        return Err("нет ключей".into());
    }
    for attempt in 0..2 {
        let tok = app_token(keys, base).await?;
        let (u, auth) = (url.clone(), format!("Bearer {tok}"));
        let r = http("GET", u, auth, &[]).await?;
        if r.status == 401 && attempt == 0 {
            *APP_TOKEN.lock().unwrap() = None;
            continue;
        }
        if !(200..300).contains(&r.status) {
            return Err(refused(&r));
        }
        return serde_json::from_str(&r.body).map_err(|_| "ответ не разобрать".to_string());
    }
    Err(BAD_KEYS.into())
}

pub async fn like(keys: &Keys, uri: &str, on: bool, store_path: &Path) -> Result<(), String> {
    let base = Base::default();
    let r = user_call(keys, &base, store_path, if on { "PUT" } else { "DELETE" }, library_url(&base.api, uri)).await?;
    if (200..300).contains(&r.status) { Ok(()) } else { Err(refused(&r)) }
}

pub async fn liked_uri(keys: &Keys, store_path: &Path) -> Result<String, String> {
    liked_uri_at(&Base::default(), keys, store_path).await
}

pub async fn liked_uri_at(base: &Base, keys: &Keys, store_path: &Path) -> Result<String, String> {
    // Soloist примет и пустое любимое, но ничего не заиграет. Не узнали число — включаем как есть.
    if keys.has_user()
        && let Ok(v) = user_get(keys, base, store_path, tracks_url(&base.api, 1, 0)).await
        && v.get("total").and_then(Value::as_u64) == Some(0)
    {
        return Err(EMPTY_LIKED.into());
    }
    if !keys.liked_uri.is_empty() {
        return Ok(keys.liked_uri.clone());
    }
    let r = user_call(keys, base, store_path, "GET", format!("{}/v1/me", base.api)).await?;
    if !(200..300).contains(&r.status) {
        return Err(refused(&r));
    }
    let v: Value = serde_json::from_str(&r.body).map_err(|_| "ответ не разобрать".to_string())?;
    parse_me(&v).ok_or_else(|| "spotify me: нет id".to_string())
}

fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    }
    u64::from_le_bytes(b) ^ std::time::SystemTime::now().elapsed().map_or(0, |d| d.as_nanos() as u64)
}

pub async fn wave_uri(keys: &Keys, store_path: &Path) -> Result<String, String> {
    wave_uri_at(&Base::default(), keys, store_path).await
}

pub async fn wave_uri_at(base: &Base, keys: &Keys, store_path: &Path) -> Result<String, String> {
    let r = user_call(keys, base, store_path, "GET", tracks_url(&base.api, 1, 0)).await?;
    if !(200..300).contains(&r.status) {
        return Err(refused(&r));
    }
    let v: Value = serde_json::from_str(&r.body).map_err(|_| "ответ не разобрать".to_string())?;
    let total = parse_total(&v);
    if total == 0 {
        return Err(EMPTY_LIKED.into());
    }
    let off = random_u64() % total;
    let r = user_call(keys, base, store_path, "GET", tracks_url(&base.api, 1, off)).await?;
    if !(200..300).contains(&r.status) {
        return Err(refused(&r));
    }
    let v: Value = serde_json::from_str(&r.body).map_err(|_| "ответ не разобрать".to_string())?;
    parse_track_id(&v).map(|id| wave_from_id(&id)).ok_or_else(|| "spotify tracks: нет трека".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Один ответ вместо Spotify. Дожидаемся всех заголовков, прежде чем закрывать соединение.
    async fn http_reply(headers: &str, body: &[u8]) -> Result<Reply, String> {
        reply_to("GET", "200 OK", headers, body).await
    }

    async fn reply_to(method: &'static str, status: &str, headers: &str, body: &[u8]) -> Result<Reply, String> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/search", listener.local_addr().unwrap());
        let serve = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut line = String::new();
            loop {
                line.clear();
                assert!(reader.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" { break; }
            }
            let head = format!("HTTP/1.1 {status}\r\n{headers}\r\nConnection: close\r\n\r\n");
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
            socket.shutdown().await.unwrap();
        };
        let (reply, ()) = tokio::join!(http(method, url, String::from("Bearer test"), &[]), serve);
        reply
    }

    #[tokio::test]
    async fn spotify_reads_gzip_json() {
        use flate2::{Compression, write::GzEncoder};
        use std::io::Write;

        let json = r#"{"tracks":{"items":[{"name":"Музыка"}]}}"#;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(json.as_bytes()).unwrap();
        let body = encoder.finish().unwrap();
        let headers = format!("Content-Encoding: gzip\r\nContent-Length: {}", body.len());
        assert_eq!(http_reply(&headers, &body).await.unwrap().body, json);
    }

    #[tokio::test]
    async fn truncated_reply_is_a_read_error() {
        let reply = http_reply("Content-Length: 100", b"{").await;
        assert_eq!(reply.err().as_deref(), Some("не удалось прочитать ответ Spotify"));
    }

    /// Оборвался отказ: по коду всё равно видно, почему Spotify отказал.
    #[tokio::test]
    async fn truncated_refusal_keeps_its_status() {
        for (status, code) in [("401 Unauthorized", 401), ("403 Forbidden", 403), ("429 Too Many Requests", 429)] {
            assert_eq!(reply_to("GET", status, "Content-Length: 100", b"{").await.unwrap().status, code);
        }
    }

    /// Лайк поставлен, а тело ответа никому не нужно: его обрыв — не ошибка.
    #[tokio::test]
    async fn done_is_done_even_if_the_reply_is_broken() {
        let empty_gzip = "Content-Encoding: gzip\r\nContent-Length: 0";
        for method in ["PUT", "DELETE"] {
            assert_eq!(reply_to(method, "200 OK", empty_gzip, b"").await.unwrap().status, 200, "{method}");
        }
    }

    #[test]
    fn spotify_errors_are_explained() {
        let why = |status, body: &str| refused(&Reply { status, body: body.into() });
        assert_eq!(why(400, r#"{"error":"invalid_grant","error_description":"Refresh token revoked"}"#), EXPIRED);
        assert_eq!(why(401, r#"{"error":{"status":401,"message":"The access token expired"}}"#), EXPIRED);
        assert_eq!(why(400, r#"{"error":"invalid_client"}"#), BAD_KEYS);
        assert_eq!(why(401, r#"{"error":"invalid_client","error_description":"Invalid client secret"}"#), BAD_KEYS);
        assert_eq!(why(403, r#"{"error":{"status":403,"message":"Insufficient client scope"}}"#), NO_SCOPE);
        assert_eq!(why(429, "Too many requests"), "слишком много запросов подряд");
        assert_eq!(why(503, "upstream connect error"), "сбой на стороне Spotify (HTTP 503)");
        assert_eq!(why(403, r#"{"error":{"status":403,"message":"Forbidden."}}"#), "HTTP 403");
        let country = why(403, "Spotify is unavailable in this country");
        assert!(is_refusal(&country) && cure(&country).contains("VPN"));
        assert!(!is_refusal(EXPIRED) && !is_refusal(BAD_KEYS));
    }

    #[test]
    fn reset_tokens_clears_both_caches() {
        store(&APP_TOKEN, "app", 3600);
        store(&USER_TOKEN, "user", 3600);
        assert!(cached(&APP_TOKEN).is_some() && cached(&USER_TOKEN).is_some());
        reset_tokens();
        assert!(cached(&APP_TOKEN).is_none() && cached(&USER_TOKEN).is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn search_without_keys_errors() {
        assert_eq!(search(&Keys::default(), "кино", Kind::Any).await, Err("нет ключей".to_string()));
    }

    #[test]
    fn urls_are_built() {
        assert_eq!(
            search_url("https://x", "a b&c", Kind::Podcast),
            "https://x/v1/search?q=a%20b%26c&type=show%2Cepisode&limit=5"
        );
        assert_eq!(
            library_url("https://x", "spotify:track:abc"),
            "https://x/v1/me/library?uris=spotify%3Atrack%3Aabc"
        );
        assert_eq!(tracks_url("https://x", 50, 7), "https://x/v1/me/tracks?limit=50&offset=7");
        assert!(!search_url("https://x", "q", Kind::Any).contains("market"));
    }

    #[test]
    fn basic_auth_encodes() {
        assert_eq!(basic_auth("Aladdin", "open sesame"), "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==");
        assert_eq!(basic_auth("a", "b"), "Basic YTpi");
    }

    #[test]
    fn token_parsed_with_rotation() {
        let t = parse_token(&json!({"access_token":"at","expires_in":3600,"refresh_token":"new"})).unwrap();
        assert_eq!((t.access.as_str(), t.ttl, t.rotated.as_deref()), ("at", 3540, Some("new")));
        let t = parse_token(&json!({"access_token":"at"})).unwrap();
        assert!(t.rotated.is_none());
        assert!(parse_token(&json!({"error":"invalid_grant"})).is_err());
    }

    #[test]
    fn refresh_falls_back_to_configured_token() {
        assert_eq!(refresh_candidates("A", "B"), vec!["B", "A"]);
        assert_eq!(refresh_candidates("A", "A"), vec!["A"]);
        assert!(is_invalid_grant(400, r#"{"error":"invalid_grant"}"#));
        assert!(!is_invalid_grant(400, r#"{"error":"invalid_client"}"#));
        assert!(!is_invalid_grant(500, ""));
    }

    #[test]
    fn display_name_falls_back_to_id() {
        assert_eq!(parse_display_name(&json!({"display_name":"Аня","id":"x"})).unwrap(), "Аня");
        assert_eq!(parse_display_name(&json!({"display_name":" ","id":"x"})).unwrap(), "x");
        assert!(parse_display_name(&json!({})).is_none());
    }

    #[test]
    fn me_and_wave_parsed() {
        assert_eq!(parse_me(&json!({"id":"testuser"})).unwrap(), "spotify:user:testuser:collection");
        assert!(parse_me(&json!({})).is_none());
        assert_eq!(parse_total(&json!({"total":12})), 12);
        let v = json!({"items":[{"track":{"uri":"spotify:track:T1"}}]});
        assert_eq!(wave_from_id(&parse_track_id(&v).unwrap()), "spotify:station:track:T1");
        assert!(parse_track_id(&json!({"items":[]})).is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn liked_uri_from_keys_needs_no_network() {
        let k = Keys { liked_uri: "spotify:user:testuser:collection".into(), ..Keys::default() };
        assert_eq!(liked_uri(&k, Path::new("/nonexistent/token.json")).await.unwrap(), "spotify:user:testuser:collection");
    }
}
