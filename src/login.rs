//! Мастер входа: `http://<ip колонки>:8899`. Открывается кнопкой «Настроить Spotify» в карточке плагина
//! и сам закрывается. Проверяет Soloist, принимает ключи приложения и проводит вход.
//! Секреты, коды и токены на страницу и в журнал не попадают.

use crate::keys::{self, Keys, Source, Sources};
use crate::setup::{self, Expiry, Order, Setup, Stage};
use crate::web::{self, Base, enc};
use serde_json::{Map, Value};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

pub const PORT: u16 = 8899;
/// Если основной занят: на Станции Мини 1 его держит сама система. Оба знает страница возврата (`docs/index.html`).
pub const FALLBACK_PORT: u16 = 8898;
/// Старый адрес возврата: на нём ничего нет, адрес страницы с ошибкой человек копирует сам.
pub const REDIRECT_URI: &str = "http://127.0.0.1:8888/callback";
/// Страница, которая возвращает браузер на колонку (`docs/index.html`, GitHub Pages): Spotify не
/// разрешает возврат на http-адрес домашней сети. Адрес колонки едет в `state`.
pub const BRIDGE_URI: &str = "https://n3d27.github.io/yajarvis-spotify/";
const DASHBOARD: &str = "https://developer.spotify.com/dashboard";
const APPS: &str = "https://www.spotify.com/account/apps/";
const SOLOIST_KEY: &str = "https://developer.spotify.com/dashboard/soloist";
const SOLOIST_PACKAGE: &str = "https://github.com/Horohi/soloist-station-lite#standalone-installsh";
/// Сколько мастер открыт после последнего действия на странице: первый раз человек ещё заводит приложение Spotify.
pub const OPEN_FOR: Duration = Duration::from_secs(60 * 60);
pub const SCOPE: &str = "user-library-read user-library-modify user-read-private playlist-read-private playlist-read-collaborative";
pub const AUTHORIZE: &str = "https://accounts.spotify.com/authorize";
/// Предел тела запроса.
pub const MAX_BODY: usize = 16 * 1024;
const MAX_HEAD: usize = 8 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const HANDLE_TIMEOUT: Duration = Duration::from_secs(40);
pub const STATE_TTL: Duration = Duration::from_secs(15 * 60);
/// Свежее состояние входа используется повторно, чтобы GET не плодил записи.
const STATE_REUSE: Duration = Duration::from_secs(5 * 60);
const SESSION_CAP: usize = 16;
const ME_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_CONNS: usize = 16;
const MAX_FIELD: usize = 200;

// ---------- чистые функции ----------

pub fn html_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            c => o.push(c),
        }
    }
    o
}

/// Клиент из домашней сети: частный, loopback или link-local адрес (в том числе IPv4 в IPv6).
pub fn is_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => a.is_private() || a.is_loopback() || a.is_link_local(),
        IpAddr::V6(a) => {
            if let Some(v4) = a.to_ipv4_mapped() {
                return is_lan(IpAddr::V4(v4));
            }
            let first = a.segments()[0];
            a.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Раскодирует `%XX` и `+`.
pub fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut o = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => o.push(b' '),
            b'%' if i + 2 < b.len() && hex_val(b[i + 1]).is_some() && hex_val(b[i + 2]).is_some() => {
                o.push(hex_val(b[i + 1]).unwrap() << 4 | hex_val(b[i + 2]).unwrap());
                i += 2;
            }
            c => o.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&o).into_owned()
}

pub fn parse_form(s: &str) -> Vec<(String, String)> {
    s.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (url_decode(k), url_decode(v))
        })
        .collect()
}

fn form_get<'a>(f: &'a [(String, String)], k: &str) -> &'a str {
    f.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str()).unwrap_or("")
}

/// Что вставил пользователь.
#[derive(Debug, PartialEq, Eq)]
pub struct Pasted {
    pub code: String,
    pub state: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PasteError {
    Empty,
    /// Spotify вернул `error=…` (например, пользователь нажал «Отмена»).
    Denied,
    NoCode,
    /// Вставлен только код, без адреса: state не проверить.
    Bare,
}

/// Код и `state` из адреса `http://127.0.0.1:8888/callback?code=…&state=…`. Голый код не принимается.
pub fn parse_pasted(input: &str) -> Result<Pasted, PasteError> {
    let t = input.trim();
    if t.is_empty() {
        return Err(PasteError::Empty);
    }
    if t.contains("://") || t.contains('?') || t.contains("code=") || t.contains("error=") {
        let q = t.split_once('?').map(|(_, q)| q).unwrap_or(t);
        let q = q.split('#').next().unwrap_or("");
        let p = parse_form(q);
        if !form_get(&p, "error").is_empty() {
            return Err(PasteError::Denied);
        }
        let code = form_get(&p, "code").trim();
        if code.is_empty() || code.len() > 2048 || code.chars().any(char::is_whitespace) {
            return Err(PasteError::NoCode);
        }
        let state = form_get(&p, "state").trim();
        return Ok(Pasted { code: code.to_string(), state: (!state.is_empty()).then(|| state.to_string()) });
    }
    Err(PasteError::Bare)
}

/// Сеанс браузера: `state` входа привязан к cookie.
struct Session {
    sid: String,
    state: String,
    issued: Instant,
    /// Последнее использование (для вытеснения LRU).
    used: Instant,
}

/// Сеансы входа, не более 16, вытесняются самые давние.
#[derive(Default)]
pub struct Sessions {
    list: Vec<Session>,
}

impl Sessions {
    fn prune(&mut self, now: Instant) {
        self.list.retain(|x| now.saturating_duration_since(x.issued) < STATE_TTL);
    }

    /// `state` для сеанса `sid`: свежий (младше 5 минут) используется повторно, иначе новый.
    /// Неизвестный или пустой `sid` — новый сеанс. Возвращает `(sid, state)`.
    pub fn issue(&mut self, sid: Option<&str>, now: Instant, make: impl Fn() -> String) -> (String, String) {
        self.prune(now);
        if let Some(x) = sid.and_then(|id| self.list.iter_mut().find(|x| x.sid == id)) {
            if now.saturating_duration_since(x.issued) >= STATE_REUSE {
                x.state = make();
                x.issued = now;
            }
            x.used = now;
            return (x.sid.clone(), x.state.clone());
        }
        let n = Session { sid: make(), state: make(), issued: now, used: now };
        let out = (n.sid.clone(), n.state.clone());
        self.list.push(n);
        if self.list.len() > SESSION_CAP {
            if let Some(i) = self.list.iter().enumerate().min_by_key(|(_, x)| x.used).map(|(i, _)| i) {
                self.list.remove(i);
            }
        }
        out
    }

    /// `state` из адреса принадлежит именно этому сеансу и ещё действует.
    pub fn check(&mut self, sid: &str, state: &str, now: Instant) -> bool {
        self.prune(now);
        self.list.iter().any(|x| x.sid == sid && x.state == state)
    }

    pub fn remove(&mut self, sid: &str) {
        self.list.retain(|x| x.sid != sid);
    }

    pub fn clear(&mut self) {
        self.list.clear();
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }
}

/// Значение cookie `sid`, если оно похоже на наш идентификатор (32 hex-символа).
pub fn session_from_cookie(header: Option<&str>) -> Option<String> {
    header?
        .split(';')
        .filter_map(|p| p.trim().split_once('='))
        .find(|(k, _)| *k == "sid")
        .map(|(_, v)| v.trim())
        .filter(|v| v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_string)
}

/// `Host` годится: IP-адрес (IPv4 или IPv6 в скобках) или имя `*.local`, с необязательным портом.
/// Так DNS-rebinding с чужим именем не проходит.
pub fn host_ok(host: &str) -> bool {
    let h = host.trim();
    let name = if let Some(rest) = h.strip_prefix('[') {
        let Some((addr, tail)) = rest.split_once(']') else { return false };
        if !(tail.is_empty() || (tail.starts_with(':') && tail[1..].bytes().all(|b| b.is_ascii_digit()) && tail.len() > 1)) {
            return false;
        }
        return addr.parse::<std::net::Ipv6Addr>().is_ok();
    } else {
        match h.split_once(':') {
            Some((n, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => n,
            Some(_) => return false,
            None => h,
        }
    };
    if name.parse::<Ipv4Addr>().is_ok() {
        return true;
    }
    let l = name.to_ascii_lowercase();
    l.len() > 6
        && l.ends_with(".local")
        && l[..l.len() - 6].split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

/// Источник POST-запроса совпадает с `Host`: нужен `Origin`, иначе `Referer`.
pub fn origin_ok(host: &str, origin: Option<&str>, referer: Option<&str>) -> bool {
    let own = format!("http://{}", host.trim());
    match (origin, referer) {
        (Some(o), _) => o.trim().eq_ignore_ascii_case(&own),
        (None, Some(r)) => {
            let r = r.trim();
            r.len() >= own.len()
                && r[..own.len()].eq_ignore_ascii_case(&own)
                && matches!(r.as_bytes().get(own.len()), None | Some(b'/' | b'?' | b'#'))
        }
        (None, None) => false,
    }
}

fn csrf_ok(expected: &str, got: &str) -> bool {
    same(expected.as_bytes(), got.as_bytes())
}

/// Сравнение секретов за одинаковое время.
pub(crate) fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && !a.is_empty() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

pub fn random_hex(bytes: usize) -> String {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut b = vec![0u8; bytes];
    let got = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).is_ok();
    if !got {
        // Запасной вариант: хеш времени, pid и адреса стека.
        let seed = format!(
            "{:?}{}{:p}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0),
            std::process::id(),
            &b
        );
        let h = Sha256::digest(seed.as_bytes());
        for (i, x) in b.iter_mut().enumerate() {
            *x = h[i % h.len()];
        }
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn authorize_url(client_id: &str, redirect: &str, state: &str) -> String {
    format!(
        "{AUTHORIZE}?client_id={}&response_type=code&redirect_uri={}&scope={}&show_dialog=true&state={}",
        enc(client_id),
        enc(redirect),
        enc(SCOPE),
        enc(state)
    )
}

/// Лучший IPv4 колонки в домашней сети: сначала wlan, затем проводной, затем любой частный.
pub fn pick_lan_ip(ifs: &[(String, Ipv4Addr)]) -> Option<Ipv4Addr> {
    let rank = |name: &str, ip: &Ipv4Addr| -> Option<u8> {
        if ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || !ip.is_private() {
            return None;
        }
        Some(if name.starts_with("wlan") || name.starts_with("wl") {
            0
        } else if name.starts_with("eth") || name.starts_with("en") {
            1
        } else {
            2
        })
    };
    ifs.iter().filter_map(|(n, ip)| rank(n, ip).map(|r| (r, *ip))).min_by_key(|(r, _)| *r).map(|(_, ip)| ip)
}

/// IPv4-адреса интерфейсов (`getifaddrs`).
pub fn interfaces() -> Vec<(String, Ipv4Addr)> {
    let mut out = Vec::new();
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 {
            return out;
        }
        let mut cur = head;
        while !cur.is_null() {
            let a = &*cur;
            if !a.ifa_addr.is_null() && (*a.ifa_addr).sa_family as i32 == libc::AF_INET {
                let sin = &*(a.ifa_addr as *const libc::sockaddr_in);
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                let name = std::ffi::CStr::from_ptr(a.ifa_name).to_string_lossy().into_owned();
                out.push((name, ip));
            }
            cur = a.ifa_next;
        }
        libc::freeifaddrs(head);
    }
    out
}

// ---------- запрос и ответ ----------

#[derive(Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    /// Часть адреса после `?`.
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

/// Разбор строки запроса и заголовков. Ошибка — код статуса.
pub fn parse_head(head: &str) -> Result<(String, String, Vec<(String, String)>), u16> {
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut p = first.split(' ');
    let (method, target, version) = (p.next().unwrap_or(""), p.next().unwrap_or(""), p.next().unwrap_or(""));
    if method.is_empty() || target.is_empty() || !version.starts_with("HTTP/1.") || p.next().is_some() {
        return Err(400);
    }
    let path = target.split(['?', '#']).next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    for l in lines.filter(|l| !l.is_empty()) {
        let (k, v) = l.split_once(':').ok_or(400u16)?;
        headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
    }
    Ok((method.to_string(), path, headers))
}

/// Длина тела из заголовка: проверка предела до чтения тела.
pub fn check_body_len(headers: &[(String, String)]) -> Result<usize, u16> {
    if headers.iter().any(|(k, _)| k == "transfer-encoding") {
        return Err(501);
    }
    let v = headers.iter().find(|(k, _)| k == "content-length").map(|(_, v)| v.as_str());
    match v {
        None => Err(411),
        Some(v) => {
            let n: usize = v.trim().parse().map_err(|_| 400u16)?;
            if n > MAX_BODY { Err(413) } else { Ok(n) }
        }
    }
}

async fn read_request(s: &mut TcpStream) -> Result<Request, u16> {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > MAX_HEAD {
            return Err(431);
        }
        let n = s.read(&mut chunk).await.map_err(|_| 400u16)?;
        if n == 0 {
            return Err(400);
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = std::str::from_utf8(&buf[..end]).map_err(|_| 400u16)?.to_string();
    let (method, path, headers) = parse_head(&head)?;
    let mut body = buf[end + 4..].to_vec();
    if method == "POST" {
        let want = check_body_len(&headers)?;
        let ct = headers.iter().find(|(k, _)| k == "content-type").map(|(_, v)| v.to_ascii_lowercase()).unwrap_or_default();
        if !ct.starts_with("application/x-www-form-urlencoded") {
            return Err(415);
        }
        while body.len() < want {
            let n = s.read(&mut chunk).await.map_err(|_| 400u16)?;
            if n == 0 {
                return Err(400);
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(want);
    } else {
        body.clear();
    }
    let query = head.lines().next().and_then(|l| l.split(' ').nth(1)).and_then(|t| t.split_once('?')).map_or("", |(_, q)| q);
    let query = query.split('#').next().unwrap_or("").to_string();
    Ok(Request { method, path, query, headers, body })
}

pub struct Response {
    pub status: u16,
    pub body: String,
    /// Значение для `Set-Cookie`.
    pub cookie: Option<String>,
    /// Куда перейти (ответ 303). Только адреса, которые построили мы сами.
    pub location: Option<String>,
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        303 => "See Other",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        _ => "Error",
    }
}

impl Response {
    pub fn plain(status: u16, text: &str) -> Response {
        Response { status, cookie: None, location: None, body: format!("<!doctype html><meta charset=utf-8><title>{status}</title><p>{}", html_escape(text)) }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let body = if self.status == 204 { "" } else { &self.body };
        let head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n{}{}Cache-Control: no-store\r\nPragma: no-cache\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: same-origin\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'\r\nConnection: close\r\n\r\n",
            self.status,
            reason(self.status),
            body.len(),
            self.cookie.as_ref().map(|c| format!("Set-Cookie: sid={c}; HttpOnly; SameSite=Lax; Path=/; Max-Age=900\r\n")).unwrap_or_default(),
            self.location.as_ref().map(|l| format!("Location: {l}\r\n")).unwrap_or_default()
        );
        let mut v = head.into_bytes();
        v.extend_from_slice(body.as_bytes());
        v
    }
}

// ---------- страница ----------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Flash {
    None,
    Ok(String),
    Err(String),
}

/// Что известно об имени пользователя (из кэша, без запросов к Spotify).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Who {
    Known(String),
    Unknown,
    /// Spotify вход не подтвердил: причина из `web`.
    Failed(String),
}

const FIX_KEYS: &str = "Скопируйте Client ID и Client Secret ещё раз на вкладке «Приложение».";

/// Что сказать о неподтверждённом входе и поможет ли войти ещё раз.
fn not_confirmed(e: &str) -> (String, bool) {
    if web::is_refusal(e) {
        (format!("Вход сохранён, но Spotify отказал: {e}. {} Входить ещё раз не нужно.", web::cure(e)), false)
    } else if e == web::BAD_KEYS {
        (format!("{e}. {FIX_KEYS}"), false)
    } else if web::needs_login(e) {
        (format!("Вход сохранён, но Spotify его не подтвердил: {e}. Войдите ещё раз."), true)
    } else {
        (format!("Вход сохранён, но проверить его не удалось: {e}. Попробуйте позже."), false)
    }
}

/// Почему вход через страницу не дошёл до конца.
fn not_finished(e: &str) -> String {
    if web::is_refusal(e) {
        format!("Spotify отказал: {e}. {}", web::cure(e))
    } else if e == web::BAD_KEYS {
        format!("{e}. {FIX_KEYS}")
    } else {
        format!("Вход не завершён: {e}. Попробуйте ещё раз.")
    }
}

/// Состояние Soloist на колонке.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Player {
    Unknown,
    Missing,
    LoggedOut,
    Ready,
}

pub struct Links {
    /// С возвратом на колонку: копировать ничего не надо.
    pub bridge: String,
    /// Со старым адресом возврата: адрес страницы с ошибкой надо вставить.
    pub paste: String,
}

pub struct View {
    pub csrf: String,
    pub flash: Flash,
    /// `None` — вход не выполнен.
    pub logged: Option<Who>,
    /// Ключи введены в мастере, значит, в приложении прописан `BRIDGE_URI`.
    pub own_app: bool,
    pub sources: Sources,
    /// `None` — ключей ещё нет.
    pub links: Option<Links>,
    pub player: Player,
    pub stage: Stage,
    /// Выбранная вкладка; `None` — первый незаконченный шаг.
    pub step: Option<Step>,
    pub client_id: String,
    /// Есть ли что удалять.
    pub soloist: bool,
    /// Версия пакета Soloist, если он её записал.
    pub version: Option<String>,
    pub expiry: Expiry,
}

const CSS: &str = "*{box-sizing:border-box}:root{color-scheme:dark;--bg:#111113;--card:#1a1a1e;--line:#2b2b31;--soft:#232328;--text:#f2f2f4;--dim:#a3a3ad;--green:#1ed760;--amber:#ffb454;--red:#ff7a70}body{margin:0;background:var(--bg);color:var(--text);font:16px/1.55 -apple-system,system-ui,Segoe UI,Roboto,sans-serif}main{max-width:620px;margin:0 auto;padding:32px 20px 48px}h1{font-size:15px;font-weight:600;color:var(--dim);margin:0 0 16px}h2{font-size:26px;line-height:1.2;letter-spacing:-.01em;margin:0 0 8px}h3{font-size:16px;margin:0 0 4px}p{margin:0 0 16px}a{color:var(--text);text-underline-offset:3px}a:hover{color:var(--green)}:focus-visible{outline:2px solid var(--green);outline-offset:2px}\
nav{display:grid;grid-template-columns:repeat(4,1fr);gap:8px;margin:0 0 32px}nav a{display:block;padding:12px;border-radius:12px;background:var(--card);border:1px solid var(--line);text-decoration:none;font-size:14px;font-weight:600;line-height:1.3;color:var(--text)}nav a:hover{border-color:#4a4a53;color:var(--text)}nav a[aria-current]{border-color:var(--green);background:#16241b}nav small{display:block;margin-top:2px;font-size:13px;font-weight:400;color:var(--dim)}nav .yes{color:var(--green)}nav .no{color:var(--amber)}\
h2+form,h2+.card,h2+.msg{margin-top:20px}.sure{border-top:1px solid var(--line);padding-top:16px}.lead{color:var(--dim);margin-bottom:24px}.steps{list-style:none;counter-reset:s;margin:0 0 24px;padding:0}.steps>li{counter-increment:s;position:relative;padding:0 0 18px 44px}.steps>li:before{content:counter(s);position:absolute;left:0;top:-2px;width:28px;height:28px;border-radius:50%;background:var(--soft);color:var(--text);font-size:14px;font-weight:600;line-height:28px;text-align:center}.steps>li:not(:last-child):after{content:'';position:absolute;left:14px;top:32px;bottom:8px;width:1px;background:var(--line)}.steps small{display:block;color:var(--dim);font-size:14px}\
kbd{font:inherit;font-size:14px;font-weight:600;background:var(--soft);border:1px solid var(--line);border-radius:6px;padding:1px 7px;white-space:nowrap}code.copy{display:block;margin:8px 0 0;padding:10px 12px;border-radius:8px;background:var(--soft);border:1px dashed #4a4a53;font:14px/1.4 ui-monospace,Menlo,Consolas,monospace;word-break:break-all;user-select:all;-webkit-user-select:all}\
form,.card{background:var(--card);border:1px solid var(--line);border-radius:14px;padding:20px;margin:0 0 16px}form>:last-child,.card>:last-child{margin-bottom:0}label{display:block;margin:0 0 16px;font-size:14px;font-weight:600}label small{font-weight:400;color:var(--dim);font-size:13px}input:not([type=checkbox]),textarea{display:block;width:100%;margin-top:6px;background:var(--bg);color:var(--text);border:1px solid #3a3a42;border-radius:8px;padding:11px 12px;font:inherit;font-weight:400}label.check{display:flex;gap:12px;align-items:flex-start}label.check input{width:18px;height:18px;margin:2px 0 0;flex:none;accent-color:var(--red)}label.check small{display:block}\
button,a.btn{display:block;width:100%;background:var(--green);color:#06210f;border:0;border-radius:10px;padding:13px 18px;font:inherit;font-weight:700;text-align:center;text-decoration:none;cursor:pointer}button:hover,a.btn:hover{background:#3be477;color:#06210f}button.sec,a.sec{background:var(--soft);color:var(--text);border:1px solid var(--line)}button.sec:hover,a.sec:hover{background:#2d2d33;color:var(--text)}button.del{background:transparent;color:var(--red);border:1px solid var(--red)}button.del:hover{background:#2c1917;color:var(--red)}\
.msg{border-radius:10px;padding:12px 16px;margin:0 0 24px;background:#16241b;border:1px solid #265c39}.msg.bad{background:#2c1917;border-color:#6d322d}.now{font-size:18px;font-weight:600;color:var(--green)}details{margin:0 0 12px}summary{cursor:pointer;color:var(--dim);font-size:15px;padding:4px 0}summary:hover{color:var(--text)}details[open]>summary{margin-bottom:10px}pre{white-space:pre-wrap;word-break:break-word;font-size:13px;color:var(--dim)}p,li,summary,small{text-wrap:pretty}.path{display:inline-block}footer p{margin:0 0 4px}footer{margin-top:32px;padding-top:16px;border-top:1px solid var(--line);color:var(--dim);font-size:14px}\
@media(max-width:520px){main{padding:20px 16px 40px}nav{grid-template-columns:repeat(2,1fr)}h2{font-size:23px}}";

/// Вкладки мастера. Любую можно открыть в любой момент.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Soloist,
    App,
    Login,
    Manage,
}

impl Step {
    pub fn path(self) -> &'static str {
        match self {
            Step::Soloist => "/?step=soloist",
            Step::App => "/?step=app",
            Step::Login => "/?step=login",
            Step::Manage => "/?step=manage",
        }
    }

    pub fn from_query(query: &str) -> Option<Step> {
        let name = query.split('&').find_map(|p| p.strip_prefix("step="))?;
        [Step::Soloist, Step::App, Step::Login, Step::Manage].into_iter().find(|s| s.path().ends_with(&format!("={name}")))
    }
}

/// Spotify не принимает сохранённые ключи: ни входить, ни ждать нет смысла.
fn keys_rejected(v: &View) -> bool {
    matches!(&v.logged, Some(Who::Failed(e)) if e == web::BAD_KEYS)
}

/// Первый незаконченный шаг.
fn next_step(v: &View) -> Step {
    if matches!(v.stage, Stage::Running(_)) || matches!(v.player, Player::Missing | Player::LoggedOut) {
        Step::Soloist
    } else if v.links.is_none() || keys_rejected(v) {
        Step::App
    } else {
        Step::Login
    }
}

fn tab(o: &mut String, step: Step, current: Step, title: &str, state: (&str, &str)) {
    let cur = if step == current { " aria-current=step" } else { "" };
    o.push_str(&format!("<a href=\"{}\"{cur}>{title}<small class={}>{}</small></a>", step.path(), state.0, state.1));
}

pub fn render(v: &View) -> String {
    let e = html_escape;
    let csrf = format!("<input type=hidden name=csrf value=\"{}\">", e(&v.csrf));
    let step = v.step.unwrap_or_else(|| next_step(v));
    let running = matches!(v.stage, Stage::Running(_));
    let starting = matches!(v.stage, Stage::Done | Stage::Updated { .. }) && v.player == Player::Missing;
    // На вкладке с ходом работы полей нет: обновление не сбросит то, что человек печатает.
    let progress = (running && matches!(step, Step::Soloist | Step::Manage)) || (starting && step == Step::Soloist);
    let logged = matches!(v.logged, Some(Who::Known(_) | Who::Unknown));

    let mut o = String::new();
    o.push_str("<!doctype html><html lang=ru><head><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\"><meta name=color-scheme content=dark>");
    if progress {
        o.push_str("<meta http-equiv=refresh content=2>");
    }
    o.push_str(&format!("<title>Spotify для Джарвиса</title><style>{CSS}</style></head><body><main><h1>Spotify для Джарвиса</h1><nav aria-label=\"Шаги настройки\">"));
    let soloist = match v.player {
        _ if running => ("no", "идёт работа"),
        Player::Ready => ("yes", "✓ работает"),
        Player::Missing if v.expiry == Expiry::Over => ("no", "срок истёк"),
        Player::Missing => ("no", "не найден"),
        Player::LoggedOut => ("no", "ждёт подключения"),
        Player::Unknown => ("dim", "проверяется"),
    };
    tab(&mut o, Step::Soloist, step, "1. Плеер", soloist);
    let app = match v.links {
        _ if keys_rejected(v) => ("no", "не подходят"),
        Some(_) => ("yes", "✓ ключи есть"),
        None => ("no", "нужны ключи"),
    };
    tab(&mut o, Step::App, step, "2. Приложение", app);
    let login = match &v.logged {
        None => ("no", "не выполнен"),
        Some(Who::Failed(_)) => ("no", "не подтверждён"),
        Some(_) => ("yes", "✓ выполнен"),
    };
    tab(&mut o, Step::Login, step, "3. Вход", login);
    tab(&mut o, Step::Manage, step, "Управление", ("dim", "выход, удаление"));
    o.push_str("</nav>");
    match &v.flash {
        Flash::None => {}
        Flash::Ok(m) => o.push_str(&format!("<div class=msg role=status>{}</div>", e(m))),
        Flash::Err(m) => o.push_str(&format!("<div class=\"msg bad\" role=alert>{}</div>", e(m))),
    }

    match step {
        _ if progress => {
            let what = match &v.stage {
                Stage::Running(what) => what.clone(),
                Stage::Updated { to, .. } => format!("Soloist обновлён до {to}, запускается"),
                _ => "Soloist установлен, запускается".into(),
            };
            o.push_str(&format!("<h2>Подождите немного</h2><p class=now role=status>{}…</p><p class=lead>Страница обновляется сама. Не выключайте колонку.</p>", e(&what)));
        }
        Step::Soloist => soloist_step(&mut o, v, &csrf),
        Step::App => app_step(&mut o, v, &csrf),
        Step::Login => login_step(&mut o, v, &csrf, logged),
        Step::Manage => manage_step(&mut o, v, &csrf),
    }
    o.push_str("<footer><p>Страница видна только в домашней сети.</p><p>Закроется через час без действий. Всё сохранённое останется.</p><p>Открыть снова: <span class=path>панель Джарвиса → Плагины → Spotify → «Настроить Spotify»</span></p></footer></main></body></html>");
    o
}

fn failed(o: &mut String, stage: &Stage) {
    if let Stage::Failed(why, log) = stage {
        o.push_str(&format!("<div class=\"msg bad\" role=alert>Не получилось: {}.</div>", html_escape(why)));
        if !log.is_empty() {
            o.push_str(&format!("<details><summary>Что написал установщик</summary><pre>{}</pre></details>", html_escape(log)));
        }
    }
}

/// Итог последнего обновления и форма с кнопкой.
fn update_form(o: &mut String, v: &View, csrf: &str, button: &str) {
    let have = v.version.as_deref().map(html_escape);
    match (&v.stage, &have) {
        (Stage::Updated { to, same_player }, _) => {
            let note = if *same_player { ", но сам плеер в нём прежний: срок его работы не изменился" } else { "" };
            o.push_str(&format!("<div class=msg role=status>Soloist обновлён до {}{note}.</div>", html_escape(to)));
        }
        (Stage::Newest, Some(have)) => o.push_str(&format!("<div class=msg role=status>Новее {have} пока нет.</div>")),
        (Stage::Newest, None) => o.push_str("<div class=msg role=status>Новой версии пока нет.</div>"),
        _ => {}
    }
    o.push_str(&format!(
        "<form method=post action=\"/update\">{csrf}<h3>Обновление плеера</h3><p>{}Ключ, имя колонки и вход сохранятся. Если найдётся новая версия, музыка прервётся на пару минут.</p><button{} type=submit>Обновить Soloist</button></form>",
        have.map(|h| format!("Стоит {h}. ")).unwrap_or_default(),
        button
    ));
}

fn key_form(csrf: &str, button: &str) -> String {
    format!("<form method=post action=\"/soloist\">{csrf}<label>Новый ключ Soloist<input name=key type=password autocomplete=off maxlength=200 required></label><button class=sec type=submit>{button}</button></form>")
}

fn soloist_step(o: &mut String, v: &View, csrf: &str) {
    let key_page = format!("<a href=\"{SOLOIST_KEY}\" target=_blank rel=noreferrer>developer.spotify.com/dashboard/soloist</a>");
    if setup::android::enabled() && !setup::android::managed() {
        o.push_str("<h2>Внешний Soloist</h2><p>На колонке уже есть отдельный плеер. Обновляйте его через его установщик. Плагин оставит его файлы и ключи без изменений.</p>");
        if v.player == Player::Ready { o.push_str("<p>Плеер отвечает. Перейдите к шагу «Приложение».</p>"); }
        return;
    }
    match v.player {
        Player::Ready => {
            o.push_str("<h2>Плеер работает</h2><p class=lead>Soloist играет Spotify на самой колонке, а плагин им управляет.</p>");
            if v.expiry == Expiry::Soon {
                o.push_str("<div class=\"msg bad\" role=alert>Плеер скоро перестанет работать: Spotify выпускает его сборки на 90 дней. Обновите его.</div>");
            }
            failed(o, &v.stage);
            let next = if v.links.is_none() { Step::App } else { Step::Login };
            o.push_str(&format!("<p><a class=btn href=\"{}\">Дальше</a></p>", next.path()));
            update_form(o, v, csrf, " class=sec");
            o.push_str(&format!("<details><summary>Поменять ключ Soloist</summary><p>Ключ берут на {key_page}. Плеер перезапустится, музыка прервётся.</p>{}</details>", key_form(csrf, "Поменять ключ")));
        }
        Player::LoggedOut => {
            o.push_str("<h2>Подключите колонку</h2><p class=lead>Soloist установлен. Осталось один раз выбрать колонку в приложении Spotify.</p>");
            failed(o, &v.stage);
            o.push_str(&format!(
                "<ol class=steps><li>Откройте Spotify на телефоне и включите любой трек.</li><li>Нажмите значок устройств рядом с плеером.</li><li>Выберите колонку в списке.</li></ol>\
<p><a class=btn href=\"/\">Проверить</a></p>\
<details><summary>Колонка не подключается</summary><p>Правильный ли ключ, Soloist узнаёт только при подключении. Скопируйте его ещё раз на {key_page}.</p>{}</details>",
                key_form(csrf, "Поменять ключ")
            ));
        }
        Player::Unknown => o.push_str("<h2>Проверяю плеер</h2><p class=lead>Это займёт несколько секунд.</p><p><a class=\"btn sec\" href=\"/?step=soloist\">Обновить</a></p>"),
        Player::Missing if v.expiry == Expiry::Over && v.soloist => {
            o.push_str("<h2>Срок плеера истёк</h2><p class=lead>Spotify выпускает сборки Soloist на 90 дней, эта больше не запускается. Нужна более новая.</p>");
            failed(o, &v.stage);
            update_form(o, v, csrf, "");
            o.push_str(&format!("<p class=lead>Если новой версии ещё нет, её должен выпустить автор пакета <a href=\"{SOLOIST_PACKAGE}\" target=_blank rel=noreferrer>soloist-station-lite</a>. Загляните сюда позже.</p>"));
        }
        Player::Missing if setup::android::enabled() => {
            android_step(o, v, csrf, &key_page);
        }
        Player::Missing => {
            o.push_str("<h2>Поставьте плеер</h2><p class=lead>Soloist играет Spotify на самой колонке. Без него музыки не будет.</p>");
            failed(o, &v.stage);
            if matches!(v.stage, Stage::Failed(..)) && v.soloist && v.version.is_some() {
                update_form(o, v, csrf, "");
            }
            o.push_str(&format!(
                "<ol class=steps><li>Откройте {key_page}<small>Войдите аккаунтом с Premium и создайте ключ.</small></li><li>Вставьте ключ ниже<small>Колонка скачает и поставит всё сама, обычно меньше минуты.</small></li></ol>\
<form method=post action=\"/soloist\">{csrf}<label>Ключ Soloist <small>обычно начинается с spak_</small><input name=key type=password autocomplete=off maxlength=200 required></label><label>Имя колонки в Spotify<input name=name value=\"Джарвис\" maxlength=40></label><button type=submit>Установить Soloist</button></form>\
<details><summary>Что именно будет установлено</summary><p>Пакет <a href=\"{SOLOIST_PACKAGE}\" target=_blank rel=noreferrer>soloist-station-lite</a> с GitHub: официальный плеер Spotify и мост к кнопкам колонки. Это сторонний проект, не часть плагина и YaJarvis.</p><p>Он займёт около 30 МБ и добавится в автозапуск. Музыку из Spotify сможет включать ещё и Алиса. Если Spotify из вашей сети недоступен, установщик включит свой прокси.</p></details>"
            ));
        }
    }
}

fn android_step(o: &mut String, v: &View, csrf: &str, key_page: &str) {
    failed(o, &v.stage);
    if v.soloist {
        o.push_str("<h2>Плеер не отвечает</h2><p>Проверьте интернет на колонке и обновите Soloist.</p>");
        update_form(o, v, csrf, "");
        o.push_str(&key_form(csrf, "Поменять ключ"));
        return;
    }
    o.push_str(&format!(r#"<h2>Soloist для Android</h2>
<p class=lead>Музыку воспроизводит сама колонка через звуковой выход Джарвиса.</p>
<ol class=steps><li>Откройте {key_page}<small>Войдите с подпиской Premium и создайте ключ.</small></li>
<li>Введите ключ здесь<small>Откройте эту страницу только в своей доверенной сети. Ключ сохранит Soloist на колонке.</small></li></ol>
<form method=post action="/soloist">{csrf}<label>Ключ Soloist<input name=key type=password autocomplete=off maxlength=200 required></label>
<label>Имя колонки в Spotify<input name=name value="Джарвис" maxlength=40></label>
<button type=submit>Установить Soloist</button></form>
<details><summary>Что установится</summary><p>Плеер загружается с сервера Spotify, звуковые библиотеки из <a href="https://github.com/Horohi/soloist-station-lite/releases/tag/v1.6.4" target=_blank rel=noreferrer>Soloist Station Lite 1.6.4</a>. Нужны 80 МБ для установки и до 100 МБ для кэша. Плеер запускается вместе с плагином. Автозапуск Android и настройки Алисы останутся прежними.</p></details>"#));
}

fn app_step(o: &mut String, v: &View, csrf: &str) {
    let have = v.links.is_some() && !keys_rejected(v);
    if keys_rejected(v) {
        o.push_str("<h2>Замените ключи приложения</h2><p class=lead>Сохранённые ключи Spotify не принимает. Откройте своё приложение, скопируйте Client ID и Client Secret и вставьте их ниже.</p>");
    } else if have {
        o.push_str("<h2>Ключи приложения сохранены</h2>");
        o.push_str(if v.own_app { "<p class=lead>По ним плагин видит ваши лайки и плейлисты.</p>" } else { "<p class=lead>Плагин взял их из прежних настроек. Можно ввести свои.</p>" });
        o.push_str(&format!("<div class=card><h3>Client ID</h3><p>{}</p><h3>Client Secret</h3><p>Сохранён на колонке, здесь не показывается.</p></div><p><a class=btn href=\"/?step=login\">Дальше</a></p><details><summary>Как создать приложение и заменить ключи</summary>", html_escape(&v.client_id)));
    } else {
        o.push_str("<h2>Создайте приложение Spotify</h2><p class=lead>Нужно один раз, чтобы плагин видел ваши лайки и плейлисты. Займёт пару минут.</p>");
    }
    o.push_str(&format!(
        "<ol class=steps><li>Откройте <a href=\"{DASHBOARD}\" target=_blank rel=noreferrer>developer.spotify.com/dashboard</a><small>Войдите в Spotify и примите условия, если попросят.</small></li>\
<li>Нажмите <kbd>Create app</kbd></li>\
<li>Заполните <kbd>App name</kbd> и <kbd>App description</kbd><small>Подойдёт любое, например YaJarvis.</small></li>\
<li>В <kbd>Redirect URIs</kbd> вставьте адрес и нажмите <kbd>Add</kbd><code class=copy>{BRIDGE_URI}</code></li>\
<li>Отметьте <kbd>Web API</kbd>, согласитесь с условиями и нажмите <kbd>Save</kbd></li>\
<li>Скопируйте ключи сюда<small>Client Secret откроется по ссылке View client secret.</small></li></ol>\
<form method=post action=\"/creds\">{csrf}<label>Client ID<input name=client_id autocomplete=off autocapitalize=off spellcheck=false maxlength=200 required></label><label>Client Secret<input name=client_secret type=password autocomplete=off maxlength=200 required></label><button type=submit>Проверить и сохранить</button></form>"
    ));
    if have {
        o.push_str("</details>");
    }
}

fn login_step(o: &mut String, v: &View, csrf: &str, logged: bool) {
    let e = html_escape;
    let Some(l) = &v.links else {
        o.push_str("<h2>Сначала нужны ключи</h2><p class=lead>Вход работает через ваше приложение Spotify. Создайте его на предыдущем шаге.</p><p><a class=btn href=\"/?step=app\">К ключам приложения</a></p>");
        return;
    };
    let failed = match &v.logged {
        Some(Who::Failed(why)) => Some(not_confirmed(why)),
        _ => None,
    };
    let folded = logged || failed.as_ref().is_some_and(|(_, relogin)| !relogin);
    if logged {
        o.push_str("<h2>Вход выполнен</h2>");
        if let Some(Who::Known(n)) = &v.logged {
            o.push_str(&format!("<div class=card><h3>Аккаунт</h3><p>{}</p></div>", e(n)));
        }
        o.push_str(if v.player == Player::Ready {
            "<p class=lead>Всё готово, страницу можно закрыть. Скажите «Джарвис, включи мои лайки в спотифай» или откройте «Плеер» в панели.</p>"
        } else {
            "<p class=lead>Музыка заиграет, когда будет готов плеер.</p><p><a class=btn href=\"/?step=soloist\">К плееру</a></p>"
        });
        o.push_str("<details><summary>Войти ещё раз или другим аккаунтом</summary>");
    } else if let Some((why, relogin)) = failed {
        o.push_str(if relogin { "<h2>Войдите в Spotify</h2>" } else { "<h2>Вход не проверен</h2>" });
        // Сразу после входа то же самое уже сказано вверху страницы.
        if !matches!(&v.flash, Flash::Err(said) if *said == why) {
            o.push_str(&format!("<div class=\"msg bad\">{}</div>", e(&why)));
        }
        if keys_rejected(v) {
            o.push_str("<p><a class=btn href=\"/?step=app\">К ключам</a></p>");
        } else if !relogin {
            o.push_str(&format!("<form method=post action=\"/check\">{csrf}<button type=submit>Проверить ещё раз</button></form>"));
        }
        if !relogin {
            o.push_str("<details><summary>Войти ещё раз или другим аккаунтом</summary>");
        }
    } else {
        o.push_str("<h2>Войдите в Spotify</h2>");
    }
    if v.own_app {
        o.push_str(&format!(
            "<p class=lead>Нажмите кнопку и согласитесь. Spotify сам вернёт вас сюда.</p><p><a class=btn href=\"{}\" rel=noreferrer>Войти через Spotify</a></p>\
<details><summary>Spotify пишет «redirect_uri: Not matching configuration»</summary><p>В <a href=\"{DASHBOARD}\" target=_blank rel=noreferrer>настройках приложения</a> в <kbd>Redirect URIs</kbd> должен быть точно такой адрес, с косой чертой в конце. После <kbd>Add</kbd> нажмите <kbd>Save</kbd>.<code class=copy>{BRIDGE_URI}</code></p></details>",
            e(&l.bridge)
        ));
    } else {
        o.push_str(&format!(
            "<ol class=steps><li>Войдите и согласитесь<small><a href=\"{}\" target=_blank rel=noreferrer>Войти через Spotify</a></small></li><li>Откроется страница с ошибкой<small>Так и должно быть.</small></li><li>Скопируйте её адрес из строки браузера и вставьте сюда</li></ol>\
<form method=post action=\"/code\">{csrf}<label>Адрес страницы с ошибкой <small>начинается с {REDIRECT_URI}</small><textarea name=url rows=3 autocomplete=off autocapitalize=off spellcheck=false maxlength=4000></textarea></label><button type=submit>Готово</button></form>\
<details><summary>Не хочу копировать адрес</summary><p>Добавьте в <a href=\"{DASHBOARD}\" target=_blank rel=noreferrer>настройках приложения</a> в <kbd>Redirect URIs</kbd> этот адрес, сохраните и <a href=\"{}\" rel=noreferrer>войдите так</a>.<code class=copy>{BRIDGE_URI}</code></p></details>",
            e(&l.paste),
            e(&l.bridge)
        ));
    }
    if folded {
        o.push_str("</details>");
    }
    if v.sources.refresh_token == Source::Panel {
        o.push_str("<div class=\"msg bad\">В старых настройках плагина указан refresh token, он главнее входа отсюда.</div>");
    }
}

fn manage_step(o: &mut String, v: &View, csrf: &str) {
    o.push_str("<h2>Управление</h2><p class=lead>Здесь можно выйти из Spotify и убрать всё, что поставил мастер.</p>");
    if v.stage == Stage::Removed {
        o.push_str("<div class=msg role=status>Soloist удалён с колонки.</div>");
    }
    failed(o, &v.stage);
    let keys = v.links.is_some() || v.logged.is_some();
    if v.soloist || keys {
        o.push_str(&format!("<form method=post action=\"/remove\">{csrf}<h3>Удалить с колонки</h3><p class=lead>Отметьте, что убрать.</p>"));
        if v.soloist && setup::android::enabled() {
            o.push_str("<label class=check><input type=checkbox name=soloist value=1><span>Плеер Soloist<small>Будут удалены сам плеер, его ключ и кэш в папке плагина.</small></span></label>");
        } else if v.soloist {
            o.push_str("<label class=check><input type=checkbox name=soloist value=1><span>Плеер Soloist<small>Музыка остановится, Spotify перестанет играть и у Джарвиса, и у Алисы. Освободится около 30 МБ. Чтобы вернуть, понадобится ключ Soloist.</small></span></label>");
        }
        if keys {
            o.push_str("<label class=check><input type=checkbox name=keys value=1><span>Ключи приложения и вход<small>Чтобы вернуть, понадобятся Client ID и Client Secret. Само приложение в Spotify останется.</small></span></label>");
        }
        o.push_str("<label class=\"check sure\"><input type=checkbox name=sure value=1 required><span>Понимаю, что отменить удаление нельзя</span></label><button class=del type=submit>Удалить отмеченное</button></form>");
    } else {
        o.push_str("<p class=lead>Soloist, ключей и входа на колонке нет.</p>");
    }
    if !setup::android::enabled() { o.push_str("<div class=card><h3>Удалить и сам плагин</h3><p>Сначала удалите Soloist здесь: вместе с плагином он не удаляется. Потом в панели Джарвиса откройте Настройки → Плагины → Spotify и внизу нажмите <kbd>Удалить</kbd>.</p></div>"); }
    o.push_str(&format!("<div class=card><h3>Закрыть плагину доступ к аккаунту</h3><p>Доступ отзывают в самом Spotify: <a href=\"{APPS}\" target=_blank rel=noreferrer>spotify.com/account/apps</a>. Приложение можно удалить в <a href=\"{DASHBOARD}\" target=_blank rel=noreferrer>панели разработчика</a>.</p></div>"));
}

// ---------- состояние и обработчики ----------

pub type OnChange = Box<dyn Fn(&Map<String, Value>) + Send + Sync>;

pub struct Login {
    settings: Mutex<Map<String, Value>>,
    data_dir: PathBuf,
    base: Base,
    csrf: String,
    sessions: Mutex<Sessions>,
    name: Mutex<Option<(Result<String, String>, Instant)>>,
    /// Видит ли плагин Soloist: без него вход удастся, а музыка не заиграет.
    player: Mutex<Player>,
    /// Установка Soloist по кнопке мастера.
    setup: Setup,
    /// Последнее обращение к странице: от него отсчитывается закрытие.
    touched: Mutex<Instant>,
    /// Сообщение для следующего показа страницы: после возврата из Spotify адрес с кодом убираем.
    flash: Mutex<Option<Flash>>,
    on_change: OnChange,
}

impl Login {
    /// `on_change` вызывается после сохранения или удаления данных: пересобрать ключи и сбросить кэши токенов.
    pub fn new(data_dir: PathBuf, settings: Map<String, Value>, base: Base, on_change: OnChange) -> Login {
        Login {
            settings: Mutex::new(settings),
            data_dir,
            base,
            csrf: random_hex(16),
            sessions: Mutex::new(Sessions::default()),
            name: Mutex::new(None),
            player: Mutex::new(Player::Unknown),
            setup: Setup::new(Default::default()),
            touched: Mutex::new(Instant::now()),
            flash: Mutex::new(None),
            on_change,
        }
    }

    pub fn set_settings(&self, settings: Map<String, Value>) {
        *self.settings.lock().unwrap() = settings;
        *self.name.lock().unwrap() = None;
    }

    /// Продлевает работу страницы.
    pub fn touch(&self) {
        *self.touched.lock().unwrap() = Instant::now();
    }

    /// Пора ли закрыть страницу.
    pub fn idle(&self) -> bool {
        self.touched.lock().unwrap().elapsed() >= OPEN_FOR && !matches!(self.setup.stage(), Stage::Running(_))
    }

    fn soloist_file(&self, name: &str) -> PathBuf {
        PathBuf::from(keys::soloist_dir(&self.settings.lock().unwrap())).join(name)
    }

    pub fn csrf(&self) -> &str {
        &self.csrf
    }

    fn keys_now(&self) -> (Keys, Sources) {
        let s = self.settings.lock().unwrap().clone();
        Keys::resolve_full(&s, std::path::Path::new(&keys::soloist_dir(&s)), &self.data_dir)
    }

    fn store(&self) -> PathBuf {
        self.data_dir.join(keys::TOKEN_FILE)
    }

    fn changed(&self) {
        *self.name.lock().unwrap() = None;
        // Замок настроек держим на время пересборки: `configure` не вклинится со старым снимком.
        let s = self.settings.lock().unwrap();
        (self.on_change)(&s);
    }

    /// Имя из кэша; к Spotify не обращается.
    fn who(&self, keys: &Keys) -> Option<Who> {
        if !keys.has_user() {
            return None;
        }
        Some(match self.name.lock().unwrap().as_ref() {
            Some((Ok(n), _)) => Who::Known(n.clone()),
            Some((Err(e), _)) => Who::Failed(e.clone()),
            None => Who::Unknown,
        })
    }

    /// Спрашивает у Spotify имя пользователя и кэширует результат, в том числе неудачу.
    /// `GET /` этого не делает: страница открывается мгновенно и без запросов наружу.
    pub async fn refresh_name(&self) {
        let (keys, _) = self.keys_now();
        if !keys.has_user() {
            return;
        }
        let r = tokio::time::timeout(ME_TIMEOUT, web::me_name(&keys, &self.base, &self.store())).await;
        let v = r.unwrap_or_else(|_| Err("Spotify долго не отвечает".into()));
        *self.name.lock().unwrap() = Some((v, Instant::now()));
    }

    fn page(&self, flash: Flash, step: Option<Step>, now: Instant, sid: Option<&str>, host: &str) -> Response {
        let (keys, sources) = self.keys_now();
        let logged = self.who(&keys);
        let mut cookie = None;
        let links = keys.can_search().then(|| {
            let (id, state) = self.sessions.lock().unwrap().issue(sid, now, || random_hex(16));
            cookie = Some(id);
            Links {
                bridge: authorize_url(&keys.client_id, BRIDGE_URI, &format!("{state}.{host}")),
                paste: authorize_url(&keys.client_id, REDIRECT_URI, &state),
            }
        });
        let v = View {
            csrf: self.csrf.clone(),
            flash,
            logged,
            own_app: sources.client_id == Source::Page,
            sources,
            links,
            player: *self.player.lock().unwrap(),
            stage: self.setup.stage(),
            step,
            client_id: keys.client_id,
            soloist: if setup::android::enabled() { setup::android::installed() } else { self.soloist_file("start.sh").is_file() },
            version: if setup::android::enabled() { setup::android::version() } else { setup::version(&self.soloist_file("")) },
            expiry: self.setup.expiry(),
        };
        Response { status: 200, body: render(&v), cookie, location: None }
    }

    pub async fn handle(&self, req: &Request, now: Instant) -> Response {
        // Защита от DNS-rebinding: имя хоста должно быть IP-адресом или `*.local`.
        if !req.header("host").is_some_and(host_ok) {
            return Response::plain(403, "Откройте страницу по IP-адресу колонки.");
        }
        self.touch();
        let sid = session_from_cookie(req.header("cookie"));
        let see = |step: Step, flash: Flash| {
            *self.flash.lock().unwrap() = Some(flash);
            Response { status: 303, body: String::new(), cookie: None, location: Some(step.path().into()) }
        };
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/") => {
                let flash = self.flash.lock().unwrap().take().unwrap_or(Flash::None);
                self.page(flash, Step::from_query(&req.query), now, sid.as_deref(), req.header("host").unwrap_or(""))
            }
            // Возврат из Spotify через `BRIDGE_URI`. `state` проверяется по cookie этого браузера.
            ("GET", "/callback") => {
                let flash = self.exchange(&format!("?{}", req.query), BRIDGE_URI, now, sid.as_deref()).await;
                see(Step::Login, flash)
            }
            ("GET", "/favicon.ico") => Response { status: 204, body: String::new(), cookie: None, location: None },
            ("POST", "/creds" | "/code" | "/check" | "/logout" | "/soloist" | "/update" | "/remove") => {
                // Форма должна прийти с этой же страницы.
                let host = req.header("host").unwrap_or("");
                if !origin_ok(host, req.header("origin"), req.header("referer")) {
                    return Response::plain(403, "Запрос пришёл не с этой страницы.");
                }
                let form = parse_form(&String::from_utf8_lossy(&req.body));
                if !csrf_ok(&self.csrf, form_get(&form, "csrf")) {
                    return Response::plain(403, "Форма устарела. Обновите страницу и попробуйте ещё раз.");
                }
                let (step, flash) = match req.path.as_str() {
                    "/creds" => (Step::App, self.save_creds(&form).await),
                    // Дальше страница обновляется сама: повторять отправку формы ей нельзя.
                    "/soloist" => return see(Step::Soloist, self.install(&form)),
                    "/update" => return see(Step::Soloist, self.update()),
                    "/remove" => return see(Step::Manage, self.remove(&form)),
                    "/code" => (Step::Login, self.exchange(form_get(&form, "url"), REDIRECT_URI, now, sid.as_deref()).await),
                    "/check" => {
                        self.refresh_name().await;
                        return see(Step::Login, Flash::None);
                    }
                    _ => (Step::Manage, self.logout()),
                };
                // С ошибкой остаёмся на том же шаге; после ключей идём ко входу.
                let step = Some(if step == Step::App && !matches!(flash, Flash::Err(_)) { Step::Login } else { step });
                self.page(flash, step, now, sid.as_deref(), host)
            }
            (_, "/" | "/callback" | "/favicon.ico" | "/creds" | "/code" | "/check" | "/logout" | "/soloist" | "/update" | "/remove") => Response::plain(405, "Метод не поддерживается."),
            _ => Response::plain(404, "Страница не найдена."),
        }
    }

    async fn save_creds(&self, form: &[(String, String)]) -> Flash {
        let (id, secret) = (form_get(form, "client_id").trim(), form_get(form, "client_secret").trim());
        let valid = |s: &str| !s.is_empty() && s.len() <= MAX_FIELD && s.chars().all(|c| c.is_ascii_graphic());
        if id.is_empty() || secret.is_empty() {
            return Flash::Err("Заполните оба поля: Client ID и Client Secret.".into());
        }
        if !valid(id) || !valid(secret) {
            return Flash::Err("Это не похоже на ключи Spotify: в них только латинские буквы и цифры, без пробелов.".into());
        }
        if id == secret {
            return Flash::Err("В оба поля вставлено одно и то же. Client Secret показывается по ссылке View client secret.".into());
        }
        // Сразу спрашиваем Spotify: иначе ошибка в ключах всплыла бы только в конце входа.
        let keys = Keys { client_id: id.into(), client_secret: secret.into(), ..Default::default() };
        let unchecked = match web::check_app(&self.base, &keys).await {
            Ok(true) => None,
            Ok(false) => return Flash::Err("Spotify не принял эти ключи. Скопируйте Client ID и Client Secret ещё раз из настроек приложения.".into()),
            Err(e) => Some(e),
        };
        if self.keys_now().0.client_id != id {
            // Вход привязан к приложению: со сменой приложения старый не подходит.
            self.logout();
        }
        if keys::save_creds(&self.data_dir, id, secret).is_err() {
            eprintln!("spotify-плагин: не удалось сохранить ключи");
            return Flash::Err("Не удалось сохранить ключи на колонке.".into());
        }
        self.changed();
        match unchecked {
            None => Flash::Ok("Ключи подошли. Остался вход.".into()),
            Some(e) if web::is_refusal(&e) => Flash::Err(format!("Ключи сохранены, но Spotify отказал: {e}. {}", web::cure(&e))),
            Some(e) => Flash::Ok(format!("Ключи сохранены, но проверить их не удалось: {e}. Продолжайте.")),
        }
    }

    async fn exchange(&self, url: &str, redirect: &str, now: Instant, sid: Option<&str>) -> Flash {
        let (keys, src) = self.keys_now();
        if !keys.can_search() {
            return Flash::Err("Сначала сохраните ключи приложения.".into());
        }
        let pasted = match parse_pasted(url) {
            Ok(p) => p,
            Err(PasteError::Empty) => return Flash::Err("Вставьте адрес страницы, которая не загрузилась.".into()),
            Err(PasteError::Denied) => return Flash::Err("Вход отменён в Spotify. Попробуйте ещё раз.".into()),
            Err(PasteError::Bare) => return Flash::Err("Вставьте адрес целиком, вместе с https://… (или http://127.0.0.1:8888/callback?code=…), а не только код.".into()),
            Err(PasteError::NoCode) => {
                return Flash::Err("В адресе не нашёл код. Скопируйте всю строку целиком, она начинается с http://127.0.0.1:8888/callback".into());
            }
        };
        let stale = || Flash::Err("Вход устарел или начат не здесь. Нажмите «Войти через Spotify» ещё раз.".into());
        // `state` из адреса должен принадлежать сеансу этого браузера (cookie).
        let (Some(sid), Some(state)) = (sid, pasted.state.as_deref()) else { return stale() };
        // Через страницу возврата к `state` приписан адрес колонки.
        let state = state.split('.').next().unwrap_or("");
        if !self.sessions.lock().unwrap().check(sid, state, now) {
            return stale();
        }
        let ex = match web::exchange_code(&self.base, &keys, &pasted.code, redirect).await {
            Ok(ex) => ex,
            Err(e) if e == "invalid_grant" => {
                return Flash::Err("Spotify не принял код: он уже использован или устарел. Попробуйте ещё раз.".into());
            }
            Err(e) => {
                eprintln!("spotify-плагин: вход через страницу не удался: {e}");
                return Flash::Err(not_finished(&e));
            }
        };
        self.sessions.lock().unwrap().remove(sid);
        if keys::save_page_token(&self.store(), &ex.refresh, src.refresh_token == Source::Panel).is_err() {
            eprintln!("spotify-плагин: не удалось сохранить токен со страницы входа");
            return Flash::Err("Не удалось сохранить токен на колонке.".into());
        }
        self.changed();
        eprintln!("spotify-плагин: вход выполнен через страницу");
        let tail = if src.refresh_token == Source::Panel {
            " В настройках панели указан refresh token — он главнее; очистите это поле, чтобы использовать вход отсюда."
        } else {
            ""
        };
        match web::me_with_access(&self.base, &ex.access).await {
            Ok(name) => {
                *self.name.lock().unwrap() = Some((Ok(name.clone()), Instant::now()));
                Flash::Ok(format!("Готово! Вход выполнен как {name}.{tail}"))
            }
            Err(e) if web::is_refusal(&e) => {
                let (why, _) = not_confirmed(&e);
                *self.name.lock().unwrap() = Some((Err(e), Instant::now()));
                Flash::Err(why)
            }
            Err(_) => Flash::Ok(format!("Готово! Вход выполнен.{tail}")),
        }
    }

    /// Кнопки карточки плагина в панели (RPC `panel.action`). `url` — адрес мастера, если порт занят нами.
    pub async fn card_action(&self, action: &str, url: Option<&str>) -> String {
        match (action, url) {
            ("login", Some(url)) => format!("Откройте в браузере: {url}"),
            ("login", None) => format!("Не получилось открыть страницу входа: порты {PORT} и {FALLBACK_PORT} на колонке заняты."),
            ("status", _) => {
                self.refresh_name().await;
                let (keys, src) = self.keys_now();
                let login = match self.who(&keys) {
                    None => "Вход не выполнен: нажмите «Настроить Spotify».".to_string(),
                    Some(Who::Known(n)) if src.refresh_token == Source::Conf => {
                        format!("Вход выполнен: {n} (из настроек Soloist). Если не видны плейлисты, войдите ещё раз.")
                    }
                    Some(Who::Known(n)) => format!("Вход выполнен: {n}."),
                    Some(Who::Failed(why)) => not_confirmed(&why).0,
                    Some(Who::Unknown) => "Вход сохранён, но Spotify его ещё не подтвердил.".to_string(),
                };
                match &*self.player.lock().unwrap() {
                    Player::Missing if self.setup.expiry() == Expiry::Over => format!("{login} У плеера Soloist истёк срок: нажмите «Настроить Spotify» и обновите его."),
                    Player::Missing => format!("{login} Soloist на колонке не отвечает: без него музыка не заиграет. Что делать, написано на странице входа."),
                    Player::LoggedOut => format!("{login} Soloist ещё не подключён: в приложении Spotify на телефоне выберите колонку в списке устройств."),
                    Player::Ready => format!("{login} Soloist работает."),
                    Player::Unknown => login,
                }
            }
            ("logout", _) => {
                self.logout();
                let left = self.keys_now().0.has_user();
                if left { "Вышли. Остался вход из настроек Soloist: его плагин не удаляет." } else { "Вышли из Spotify." }.into()
            }
            _ => "Неизвестное действие.".into(),
        }
    }

    /// Подменить источник пакета Soloist (тесты).
    /// Починить Soloist, который не может запуститься из-за своих же библиотек (см. `Setup::mend`).
    pub fn mend_soloist(&self) {
        self.setup.mend(&self.soloist_file(""));
    }

    /// С каким прокси Soloist запускать дальше: при установке, обновлении и перезапуске.
    pub fn soloist_via(&self, proxy: Option<String>) {
        self.setup.via(proxy);
    }

    /// Пускать ли звук Soloist на Android через сокет плагина.
    pub fn soloist_duck(&self, on: bool) {
        self.setup.set_duck(on);
    }

    /// Окружение запущенного Soloist. `None` — не запущен или прямо сейчас ставится и меняется.
    pub fn soloist_env(&self, proc: &std::path::Path) -> Option<Vec<u8>> {
        if self.soloist_changing() {
            return None;
        }
        if setup::android::managed() {
            let pid = self.setup.android_pid()?;
            return std::fs::read(proc.join(pid.to_string()).join("environ")).ok();
        }
        let pid = std::fs::read_to_string(self.soloist_file("data/soloist.pid")).ok()?;
        std::fs::read(proc.join(pid.trim()).join("environ")).ok()
    }

    /// Soloist прямо сейчас ставится, меняется или перезапускается.
    pub fn soloist_changing(&self) -> bool {
        matches!(self.setup.stage(), Stage::Running(_))
    }

    /// Запустить Soloist заново, чтобы он узнал прокси.
    pub fn restart_soloist(&self) {
        self.setup.reroute(&self.soloist_file(""));
    }

    pub fn with_setup(mut self, setup: Setup) -> Login {
        self.setup = setup;
        self
    }

    /// Кнопка «Установить Soloist».
    fn install(&self, form: &[(String, String)]) -> Flash {
        let (keys, _) = self.keys_now();
        let app = keys.can_search().then(|| (keys.client_id.clone(), keys.client_secret.clone()));
        match Order::new(form_get(form, "key"), form_get(form, "name"), app) {
            Ok(order) => {
                // Уже стоит — второй раз качать незачем, меняем только ключ.
                let script = self.soloist_file("start.sh");
                if setup::android::installed() || script.is_file() {
                    self.setup.change_key(order, script);
                } else {
                    self.setup.start(order);
                }
                Flash::None
            }
            Err(e) => Flash::Err(e.into()),
        }
    }

    /// Кнопка «Обновить Soloist».
    fn update(&self) -> Flash {
        if !setup::android::installed() && (!self.soloist_file("stop.sh").is_file() || !self.soloist_file("version").is_file()) {
            return Flash::Err("Этот Soloist не умеет обновляться сам: обновите его тем же способом, каким ставили.".into());
        }
        self.setup.update(self.soloist_file(""));
        Flash::None
    }

    /// Форма «Удалить с колонки».
    fn remove(&self, form: &[(String, String)]) -> Flash {
        let on = |name: &str| form_get(form, name) == "1";
        if !on("soloist") && !on("keys") {
            return Flash::Err("Отметьте, что удалить.".into());
        }
        if !on("sure") {
            return Flash::Err("Подтвердите удаление галочкой.".into());
        }
        if matches!(self.setup.stage(), Stage::Running(_)) {
            return Flash::Err("Soloist ещё ставится или меняется. Дождитесь конца и попробуйте снова.".into());
        }
        let script = self.soloist_file("uninstall.sh");
        if on("soloist") && !setup::android::installed() && !script.is_file() {
            return Flash::Err("У этого Soloist нет своего удаления: его ставили другим способом, тем же способом его и убирают.".into());
        }
        let mut flash = Flash::None;
        if on("keys") {
            self.logout();
            flash = if self.keys_now().0.can_search() && !on("soloist") {
                Flash::Ok("Ключи и вход из плагина удалены. Остались ключи из настроек Soloist, они удаляются вместе с ним.".into())
            } else {
                Flash::Ok("Ключи и вход удалены.".into())
            };
        }
        if on("soloist") {
            self.setup.remove(script);
        }
        flash
    }

    pub fn set_player(&self, p: Player) {
        *self.player.lock().unwrap() = p;
    }

    fn logout(&self) -> Flash {
        keys::clear_page(&self.data_dir);
        self.sessions.lock().unwrap().clear();
        self.changed();
        Flash::Ok("Вы вышли: ключи и вход удалены с колонки.".into())
    }
}

// ---------- сервер ----------

async fn send(s: &mut TcpStream, r: &Response) {
    let _ = tokio::time::timeout(IO_TIMEOUT, async {
        let _ = s.write_all(&r.to_bytes()).await;
        let _ = s.shutdown().await;
    })
    .await;
}

async fn connection(login: Arc<Login>, mut s: TcpStream, peer: SocketAddr) {
    if !is_lan(peer.ip()) {
        send(&mut s, &Response::plain(403, "Доступ только из домашней сети.")).await;
        return;
    }
    let req = match tokio::time::timeout(IO_TIMEOUT, read_request(&mut s)).await {
        Ok(Ok(r)) => r,
        Ok(Err(status)) => {
            send(&mut s, &Response::plain(status, "Запрос не принят.")).await;
            return;
        }
        Err(_) => return,
    };
    let resp = tokio::time::timeout(HANDLE_TIMEOUT, login.handle(&req, Instant::now()))
        .await
        .unwrap_or_else(|_| Response::plain(400, "Слишком долго."));
    send(&mut s, &resp).await;
}

/// Занимает основной порт, а если он занят — запасной.
pub fn bind_with_fallback(addr: SocketAddr, fallback: u16) -> std::io::Result<TcpListener> {
    match bind(addr) {
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => bind(SocketAddr::new(addr.ip(), fallback)),
        result => result,
    }
}

/// Занимает порт (синхронно, чтобы ошибку увидеть сразу). Нужен контекст tokio.
pub fn bind(addr: SocketAddr) -> std::io::Result<TcpListener> {
    let l = std::net::TcpListener::bind(addr)?;
    l.set_nonblocking(true)?;
    TcpListener::from_std(l)
}

/// Запускает сервер на занятом порту; возвращает адрес и задачу.
pub fn serve(login: Arc<Login>, listener: TcpListener) -> std::io::Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let local = listener.local_addr()?;
    let slots = Arc::new(Semaphore::new(MAX_CONNS));
    let h = tokio::spawn(async move {
        loop {
            let Ok((s, peer)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            };
            let Ok(permit) = slots.clone().try_acquire_owned() else {
                continue;
            };
            let l = login.clone();
            tokio::spawn(async move {
                connection(l, s, peer).await;
                drop(permit);
            });
        }
    });
    Ok((local, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn busy_port_gives_way_to_the_spare_one() {
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let primary = occupied.local_addr().unwrap();
        let spare = bind_with_fallback(primary, 0).unwrap();
        assert_ne!(spare.local_addr().unwrap().port(), primary.port());
        let second = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let error = bind_with_fallback(primary, second.local_addr().unwrap().port()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
    }

    /// Страница возврата пускает только на порты мастера: сменили порт здесь — смените и там.
    #[test]
    fn return_page_knows_both_ports() {
        let page = include_str!("../docs/index.html");
        assert_eq!((PORT, FALLBACK_PORT), (8899, 8898));
        assert_eq!(page.matches(":889[89]$").count(), 2);
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn parses_code_and_state_from_pasted_url() {
        let p = parse_pasted("  http://127.0.0.1:8888/callback?code=AQD-x_y.z%2B1&state=abc123  ").unwrap();
        assert_eq!(p, Pasted { code: "AQD-x_y.z+1".into(), state: Some("abc123".into()) });
        let p = parse_pasted("http://127.0.0.1:8888/callback?state=s1&code=CODE12345#frag").unwrap();
        assert_eq!((p.code.as_str(), p.state.as_deref()), ("CODE12345", Some("s1")));
        // Без схемы, только query.
        let p = parse_pasted("?code=CODE12345&state=s2").unwrap();
        assert_eq!(p.state.as_deref(), Some("s2"));
    }

    #[test]
    fn bare_code_and_junk_are_rejected() {
        assert_eq!(parse_pasted("AQBx-12_34abcdef"), Err(PasteError::Bare));
        assert_eq!(parse_pasted("   "), Err(PasteError::Empty));
        assert_eq!(parse_pasted("http://127.0.0.1:8888/callback?error=access_denied&state=x"), Err(PasteError::Denied));
        assert_eq!(parse_pasted("http://127.0.0.1:8888/callback"), Err(PasteError::NoCode));
        assert_eq!(parse_pasted("http://127.0.0.1:8888/callback?state=x"), Err(PasteError::NoCode));
        assert_eq!(parse_pasted("не код"), Err(PasteError::Bare));
    }

    #[test]
    fn session_state_is_bound_to_cookie_and_expires() {
        let t0 = Instant::now();
        let n = std::cell::Cell::new(0);
        let make = || {
            n.set(n.get() + 1);
            format!("{:032x}", n.get())
        };
        let mut ss = Sessions::default();
        let (sid, st) = ss.issue(None, t0, &make);
        assert!(ss.check(&sid, &st, t0));
        // Чужой сеанс с верным state и свой сеанс с чужим state не проходят.
        assert!(!ss.check("other", &st, t0));
        assert!(!ss.check(&sid, "other", t0));
        // Тот же сеанс получает тот же state, пока он свежий (< 5 минут).
        assert_eq!(ss.issue(Some(&sid), t0 + Duration::from_secs(60), &make), (sid.clone(), st.clone()));
        // Позже — новый state в том же сеансе; старый уже не годится.
        let t1 = t0 + Duration::from_secs(6 * 60);
        let (sid2, st2) = ss.issue(Some(&sid), t1, &make);
        assert_eq!(sid2, sid);
        assert_ne!(st2, st);
        assert!(!ss.check(&sid, &st, t1) && ss.check(&sid, &st2, t1));
        // Истекает через 15 минут после выдачи.
        assert!(ss.check(&sid, &st2, t1 + Duration::from_secs(14 * 60)));
        assert!(!ss.check(&sid, &st2, t1 + Duration::from_secs(16 * 60)));
        assert!(ss.is_empty() || ss.len() <= 1);
        ss.remove(&sid);
        assert!(!ss.check(&sid, &st2, t1));
    }

    #[test]
    fn sessions_are_capped_with_lru_eviction() {
        let t0 = Instant::now();
        let n = std::cell::Cell::new(0u64);
        let make = || {
            n.set(n.get() + 1);
            format!("{:032x}", n.get())
        };
        let mut ss = Sessions::default();
        let (first, first_state) = ss.issue(None, t0, &make);
        let mut ids = Vec::new();
        for i in 1..16u64 {
            ids.push(ss.issue(None, t0 + Duration::from_secs(i), &make).0);
        }
        assert_eq!(ss.len(), 16);
        // Первый сеанс использовали недавно, поэтому вытесняется следующий по давности.
        ss.issue(Some(&first), t0 + Duration::from_secs(20), &make);
        ss.issue(None, t0 + Duration::from_secs(21), &make);
        assert_eq!(ss.len(), 16);
        assert!(ss.check(&first, &first_state, t0 + Duration::from_secs(22)));
        assert!(!ss.check(&ids[0], &make(), t0 + Duration::from_secs(22)));
        assert!(!ss.list.iter().any(|x| x.sid == ids[0]));
    }

    #[test]
    fn cookie_parsing() {
        let id = "0123456789abcdef0123456789abcdef";
        assert_eq!(session_from_cookie(Some(&format!("a=b; sid={id}; c=d"))).as_deref(), Some(id));
        assert_eq!(session_from_cookie(Some("sid=short")), None);
        assert_eq!(session_from_cookie(Some(&format!("sid={id}zz"))), None);
        assert_eq!(session_from_cookie(None), None);
    }

    #[test]
    fn host_must_be_ip_or_dot_local() {
        for ok in ["192.168.1.5", "192.168.1.5:8899", "127.0.0.1:8899", "[::1]:8899", "[fe80::1]", "speaker.local", "Speaker-1.local:8899", "a.b.local"] {
            assert!(host_ok(ok), "{ok}");
        }
        for bad in ["", "evil.example", "evil.example:8899", "192.168.1.5.evil.com", "local", ".local", "x..local", "localhost", "192.168.1.5:", "[::1", "[::1]x", "[zz]", "a.local.evil.com", "192.168.1.5:80a"] {
            assert!(!host_ok(bad), "{bad}");
        }
    }

    #[test]
    fn post_origin_must_match_host() {
        let h = "192.168.1.5:8899";
        assert!(origin_ok(h, Some("http://192.168.1.5:8899"), None));
        assert!(origin_ok(h, None, Some("http://192.168.1.5:8899/")));
        assert!(origin_ok(h, None, Some("http://192.168.1.5:8899/?x=1")));
        assert!(!origin_ok(h, None, None), "neither header");
        assert!(!origin_ok(h, Some("http://evil.example"), None));
        assert!(!origin_ok(h, Some("null"), None));
        assert!(!origin_ok(h, Some("http://192.168.1.5:8899.evil.com"), None));
        assert!(!origin_ok(h, Some("https://192.168.1.5:8899"), None));
        // Origin главнее Referer.
        assert!(!origin_ok(h, Some("http://evil.example"), Some("http://192.168.1.5:8899/")));
        assert!(!origin_ok(h, None, Some("http://192.168.1.5:8899.evil.com/")));
        assert!(!origin_ok(h, None, Some("http://192.168.1.5:88990/")));
    }

    #[test]
    fn lan_only_ip_check() {
        for ok in ["192.168.1.20", "10.0.0.5", "172.16.3.4", "127.0.0.1", "169.254.1.1", "::1", "fe80::1", "fd12:3456::1", "::ffff:192.168.0.9", "::ffff:127.0.0.1"] {
            assert!(is_lan(ip(ok)), "{ok}");
        }
        for bad in ["8.8.8.8", "172.32.0.1", "100.64.0.1", "0.0.0.0", "2001:4860:4860::8888", "::ffff:8.8.8.8", "::", "fec0::1"] {
            assert!(!is_lan(ip(bad)), "{bad}");
        }
    }

    #[test]
    fn escapes_html() {
        assert_eq!(html_escape("<a href=\"x\">&'</a>"), "&lt;a href=&quot;x&quot;&gt;&amp;&#39;&lt;/a&gt;");
        assert_eq!(html_escape("Привет"), "Привет");
    }

    #[test]
    fn csrf_compare() {
        assert!(csrf_ok("abc123", "abc123"));
        assert!(!csrf_ok("abc123", "abc124"));
        assert!(!csrf_ok("abc123", "abc12"));
        assert!(!csrf_ok("", ""));
        assert_eq!(random_hex(16).len(), 32);
        assert_ne!(random_hex(16), random_hex(16));
    }

    #[test]
    fn body_limit() {
        let h = |v: &str| vec![("content-length".to_string(), v.to_string())];
        assert_eq!(check_body_len(&h("16384")), Ok(16384));
        assert_eq!(check_body_len(&h("16385")), Err(413));
        assert_eq!(check_body_len(&h("99999999999")), Err(413));
        assert_eq!(check_body_len(&h("abc")), Err(400));
        assert_eq!(check_body_len(&[]), Err(411));
        assert_eq!(check_body_len(&[("transfer-encoding".into(), "chunked".into())]), Err(501));
    }

    #[test]
    fn parses_request_head() {
        let (m, p, h) = parse_head("POST /code?x=1 HTTP/1.1\r\nHost: a\r\nContent-Length: 5").unwrap();
        assert_eq!((m.as_str(), p.as_str()), ("POST", "/code"));
        assert_eq!(h[1], ("content-length".to_string(), "5".to_string()));
        assert_eq!(parse_head("garbage").unwrap_err(), 400);
        assert_eq!(parse_head("GET / HTTP/2").unwrap_err(), 400);
    }

    #[test]
    fn form_decoding() {
        let f = parse_form("a=1+2&b=%D0%B0%25&c&d=%zz");
        assert_eq!(form_get(&f, "a"), "1 2");
        assert_eq!(form_get(&f, "b"), "а%");
        assert_eq!(form_get(&f, "c"), "");
        assert_eq!(form_get(&f, "d"), "%zz");
    }

    #[test]
    fn authorize_link_has_required_params() {
        let u = authorize_url("cid 1", REDIRECT_URI, "st&1");
        assert!(u.starts_with("https://accounts.spotify.com/authorize?client_id=cid%201&response_type=code&"));
        assert!(u.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A8888%2Fcallback"));
        assert!(u.contains("scope=user-library-read%20user-library-modify%20user-read-private%20playlist-read-private%20playlist-read-collaborative"));
        assert!(u.contains("show_dialog=true"));
        assert!(u.ends_with("state=st%261"));
    }

    fn view(player: Player, keys: bool, own_app: bool, logged: Option<Who>) -> String {
        let links = keys.then(|| Links {
            bridge: authorize_url("abcd1234clientid", BRIDGE_URI, "st\"<1.192.168.1.50:8899"),
            paste: authorize_url("abcd1234clientid", REDIRECT_URI, "st"),
        });
        render(&View { csrf: "csrf-token".into(), flash: Flash::Ok("<b>x</b>".into()), logged, own_app, sources: Sources::default(), links, player, stage: Stage::Idle, step: None, client_id: "abcd1234clientid".into(), soloist: true, version: None, expiry: Expiry::Fine })
    }

    fn on(step: Step, player: Player, keys: bool, logged: Option<Who>, stage: Stage) -> String {
        let links = keys.then(|| Links { bridge: "https://b".into(), paste: "https://p".into() });
        render(&View { csrf: "c".into(), flash: Flash::None, logged, own_app: true, sources: Sources::default(), links, player, stage, step: Some(step), client_id: "id<1>".into(), soloist: player != Player::Missing, version: None, expiry: Expiry::Fine })
    }

    #[test]
    fn first_unfinished_step_opens_by_itself() {
        let current = |h: &str| h.split(" aria-current=step>").nth(1).unwrap().split('<').next().unwrap().to_string();
        assert_eq!(current(&view(Player::Missing, false, false, None)), "1. Плеер");
        assert_eq!(current(&view(Player::LoggedOut, true, true, None)), "1. Плеер");
        assert_eq!(current(&view(Player::Ready, false, false, None)), "2. Приложение");
        assert_eq!(current(&view(Player::Ready, true, true, None)), "3. Вход");
    }

    #[test]
    fn any_step_can_be_reopened_from_any_state() {
        for (step, name) in [(Step::Soloist, "soloist"), (Step::App, "app"), (Step::Login, "login"), (Step::Manage, "manage")] {
            assert_eq!(Step::from_query(&format!("step={name}")), Some(step));
            for player in [Player::Missing, Player::LoggedOut, Player::Ready, Player::Unknown] {
                let h = on(step, player, player != Player::Missing, None, Stage::Idle);
                for link in ["soloist", "app", "login", "manage"] {
                    assert!(h.contains(&format!("<a href=\"/?step={link}\"")), "{name} {link}");
                }
            }
        }
        assert_eq!(Step::from_query("step=<x>"), None);
        assert_eq!(Step::from_query(""), None);
        // Готовый шаг с ключами: видно, что сохранено, и можно заменить; секрет не показываем.
        let h = on(Step::App, Player::Ready, true, Some(Who::Known("Аня".into())), Stage::Idle);
        assert!(h.contains("id&lt;1&gt;") && h.contains("Create app") && h.contains(BRIDGE_URI) && h.contains("action=\"/creds\""));
        assert!(on(Step::Soloist, Player::Ready, true, None, Stage::Idle).contains("Поменять ключ"));
        assert!(on(Step::Login, Player::Ready, false, None, Stage::Idle).contains("Сначала нужны ключи"));
    }

    #[test]
    fn newcomer_steps_have_links_and_escape_messages() {
        let h = view(Player::Missing, false, false, None);
        for want in [SOLOIST_KEY, SOLOIST_PACKAGE, "name=csrf value=\"csrf-token\"", "Установить Soloist"] {
            assert!(h.contains(want), "{want}");
        }
        assert!(!h.contains("<b>x</b>"), "сообщения экранируются");
        let h = view(Player::Ready, false, false, None);
        for want in [DASHBOARD, BRIDGE_URI, "Create app", "Web API", "View client secret"] {
            assert!(h.contains(want), "{want}");
        }
        assert!(!h.contains("Войти через Spotify"), "вход показываем, когда есть ключи");
    }

    #[test]
    fn progress_refreshes_only_where_nothing_is_typed() {
        let run = || Stage::Running("Скачиваю: 40%".into());
        let h = on(Step::Soloist, Player::Missing, false, None, run());
        assert!(h.contains("http-equiv=refresh") && h.contains("Скачиваю: 40%") && !h.contains("<input"));
        let h = on(Step::App, Player::Missing, false, None, run());
        assert!(!h.contains("http-equiv=refresh") && h.contains("action=\"/creds\""), "ключи можно вводить, пока ставится плеер");
        assert!(on(Step::Soloist, Player::Missing, false, None, Stage::Done).contains("запускается"));
        let h = on(Step::Soloist, Player::Missing, false, None, Stage::Failed("мало <места>".into(), "лог <b>".into()));
        assert!(h.contains("мало &lt;места&gt;") && h.contains("лог &lt;b&gt;") && h.contains("action=\"/soloist\"") && !h.contains("http-equiv=refresh"));
    }

    #[test]
    fn manage_offers_only_what_exists() {
        let h = on(Step::Manage, Player::Ready, true, None, Stage::Idle);
        assert!(h.contains("name=soloist") && h.contains("name=keys") && h.contains("name=sure value=1 required"));
        let h = on(Step::Manage, Player::Missing, false, None, Stage::Removed);
        assert!(!h.contains("action=\"/remove\"") && h.contains("Soloist удалён"));
        assert!(on(Step::Manage, Player::Ready, false, None, Stage::Running("Удаляю Soloist".into())).contains("http-equiv=refresh"));
    }

    #[test]
    fn next_step_after_keys_is_login_without_copying() {
        let h = view(Player::Ready, true, true, None);
        assert!(h.contains("Войти через Spotify") && h.contains("redirect_uri=https%3A%2F%2Fn3d27.github.io%2Fyajarvis-spotify%2F"));
        assert!(!h.contains("Create app") && !h.contains("action=\"/code\""));
        assert!(h.contains("st%22%3C1.192.168.1.50%3A8899") && !h.contains("st\"<1"));
    }

    #[test]
    fn keys_from_soloist_keep_the_old_redirect() {
        let h = view(Player::Ready, true, false, None);
        assert!(h.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A8888%2Fcallback") && h.contains("action=\"/code\""));
        assert!(h.contains(BRIDGE_URI), "подсказка, как обойтись без копирования");
    }

    #[test]
    fn done_page_names_the_account_and_escapes_it() {
        let h = view(Player::Ready, true, true, Some(Who::Known("<script>alert(1)</script>".into())));
        assert!(h.contains("Вход выполнен") && h.contains("&lt;script&gt;alert(1)") && !h.contains("<script>"));
        let failed = |why: &str| view(Player::Ready, true, true, Some(Who::Failed(why.into())));
        assert!(failed(web::EXPIRED).contains("не подтвердил: вход в Spotify устарел. Войдите ещё раз."));
        assert!(!failed(web::BAD_KEYS).contains("Войдите в Spotify</h2>"), "вход тут не поможет");
        assert!(failed("аккаунта нет в списке User Management вашего приложения Spotify").contains("Добавьте его"));
        let country = failed("колонка выходит в интернет из страны, где Spotify не работает");
        assert!(country.contains("Spotify отказал: колонка выходит") && country.contains("Входить ещё раз не нужно") && !country.contains("Войдите в Spotify"));
        assert!(failed("нет связи со Spotify").contains("Попробуйте позже"));
    }

    #[test]
    fn rejected_keys_lead_to_the_key_fields() {
        let h = view(Player::Ready, true, true, Some(Who::Failed(web::BAD_KEYS.into())));
        assert!(h.contains("не подходят") && !h.contains("ключи есть"));
        assert!(h.contains("Замените ключи приложения") && !h.contains("Ключи приложения сохранены"));
        let (form, folded) = (h.find("action=\"/creds\"").unwrap(), h.find("Как создать приложение"));
        assert!(folded.is_none_or(|at| at > form), "поля видны сразу");
        let login = on(Step::Login, Player::Ready, true, Some(Who::Failed(web::BAD_KEYS.into())), Stage::Idle);
        assert!(login.contains("href=\"/?step=app\">К ключам") && !login.contains("/check"));
        let country = on(Step::Login, Player::Ready, true, Some(Who::Failed("колонка выходит в интернет из страны, где Spotify не работает".into())), Stage::Idle);
        assert!(country.contains("action=\"/check\"") && country.contains("Проверить ещё раз"));
    }

    #[test]
    fn refusal_right_after_login_is_said_once() {
        let why = "колонка выходит в интернет из страны, где Spotify не работает";
        let page = |flash| {
            let links = Some(Links { bridge: "https://b".into(), paste: "https://p".into() });
            let (step, logged) = (Some(Step::Login), Some(Who::Failed(why.into())));
            render(&View { csrf: "c".into(), flash, logged, own_app: true, sources: Sources::default(), links, player: Player::Ready, stage: Stage::Idle, step, client_id: "id".into(), soloist: true, version: None, expiry: Expiry::Fine })
        };
        let twice = page(Flash::Err(not_confirmed(why).0));
        assert_eq!(twice.matches(why).count(), 1);
        assert_eq!(page(Flash::None).matches(why).count(), 1);
    }

    #[test]
    fn unfinished_login_is_explained() {
        assert_eq!(not_finished(web::BAD_KEYS), "Spotify не принимает ключи приложения. Скопируйте Client ID и Client Secret ещё раз на вкладке «Приложение».");
        assert!(not_finished("колонка выходит в интернет из страны, где Spotify не работает").starts_with("Spotify отказал: колонка выходит"));
        assert_eq!(not_finished("нет связи со Spotify"), "Вход не завершён: нет связи со Spotify. Попробуйте ещё раз.");
    }

    #[test]
    fn lan_ip_picks_wlan_first() {
        let v = |s: &str| s.parse::<Ipv4Addr>().unwrap();
        let ifs = vec![
            ("lo".to_string(), v("127.0.0.1")),
            ("eth0".to_string(), v("10.0.0.2")),
            ("wlan0".to_string(), v("192.168.1.50")),
            ("p2p0".to_string(), v("169.254.3.3")),
        ];
        assert_eq!(pick_lan_ip(&ifs), Some(v("192.168.1.50")));
        assert_eq!(pick_lan_ip(&ifs[..2]), Some(v("10.0.0.2")));
        assert_eq!(pick_lan_ip(&ifs[..1]), None);
        assert_eq!(pick_lan_ip(&[]), None);
    }

    #[test]
    fn response_has_no_store_and_security_headers() {
        let r = Response::plain(403, "x").to_bytes();
        let t = String::from_utf8(r).unwrap();
        assert!(!t.contains("Set-Cookie"));
        let c = Response { status: 200, body: String::new(), cookie: Some("abc".into()), location: None };
        assert!(String::from_utf8(c.to_bytes()).unwrap().contains("Set-Cookie: sid=abc; HttpOnly; SameSite=Lax; Path=/;"));
        assert!(t.starts_with("HTTP/1.1 403 Forbidden\r\n"));
        assert!(t.contains("Cache-Control: no-store\r\n"));
        assert!(t.contains("Content-Security-Policy: default-src 'none'"));
        // С no-referrer браузер шлёт форму с `Origin: null`, и проверка источника её отвергает.
        assert!(t.contains("Referrer-Policy: same-origin\r\n"), "{t}");
    }
}
