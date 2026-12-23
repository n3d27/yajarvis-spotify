//! Страница входа в Spotify: маленький HTTP/1.1-сервер на tokio, доступный только из домашней сети.
//! Запасная страница `http://<ip колонки>:8899`; основной вход — кнопками карточки в панели. Секреты, коды и токены на страницу
//! и в журнал не попадают.

use crate::keys::{self, Keys, Source, Sources};
use crate::web::{self, Base, enc};
use serde_json::{Map, Value, json};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

pub const PORT: u16 = 8899;
pub const REDIRECT_URI: &str = "http://127.0.0.1:8888/callback";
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
/// Как часто фоновая задача проверяет имя пользователя в Spotify.
pub const NAME_REFRESH: Duration = Duration::from_secs(10 * 60);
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
    let (a, b) = (expected.as_bytes(), got.as_bytes());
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

/// Первые 4 символа и многоточие.
pub fn mask(s: &str) -> String {
    if s.chars().count() <= 4 { "…".into() } else { format!("{}…", s.chars().take(4).collect::<String>()) }
}

pub fn authorize_url(client_id: &str, state: &str) -> String {
    format!(
        "{AUTHORIZE}?client_id={}&response_type=code&redirect_uri={}&scope={}&show_dialog=true&state={}",
        enc(client_id),
        enc(REDIRECT_URI),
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

/// Строка журнала при запуске.
pub fn startup_line(ip: Option<Ipv4Addr>, port: u16) -> String {
    match ip {
        Some(ip) => format!("spotify-плагин: страница входа — http://{ip}:{port}"),
        None => format!("spotify-плагин: страница входа — http://<ip колонки>:{port}"),
    }
}

// ---------- запрос и ответ ----------

#[derive(Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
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
    Ok(Request { method, path, headers, body })
}

pub struct Response {
    pub status: u16,
    pub body: String,
    /// Значение для `Set-Cookie`.
    pub cookie: Option<String>,
    /// Куда перейти (ответ 302). Только адреса, которые построили мы сами.
    pub location: Option<String>,
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        302 => "Found",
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
            self.cookie.as_ref().map(|c| format!("Set-Cookie: sid={c}; HttpOnly; SameSite=Strict; Path=/; Max-Age=900\r\n")).unwrap_or_default(),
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
    Failed,
}

pub struct View {
    pub csrf: String,
    pub flash: Flash,
    /// `None` — токена нет.
    pub logged: Option<Who>,
    pub keys: Keys,
    pub sources: Sources,
    pub authorize: Option<String>,
    pub can_logout: bool,
}

fn source_label(s: Source) -> &'static str {
    match s {
        Source::Panel => "настройки панели",
        Source::Page => "эта страница",
        Source::Conf => "spotify_api.conf",
        Source::None => "не задано",
    }
}

const CSS: &str = "*{box-sizing:border-box}body{margin:0;background:#0f1218;color:#e6e9ef;font:16px/1.5 -apple-system,system-ui,Segoe UI,Roboto,sans-serif}main{max-width:560px;margin:0 auto;padding:16px}h1{font-size:22px;margin:8px 0 16px}h2{font-size:17px;margin:0 0 8px}section{background:#181c25;border:1px solid #262c39;border-radius:12px;padding:14px 16px;margin:0 0 14px}p{margin:6px 0}ol,ul{margin:6px 0;padding-left:22px}.muted{color:#9aa3b5;font-size:14px}.ok{color:#4ade80}.bad{color:#f59e0b}.err{background:#3a1b1b;border:1px solid #7a2b2b;border-radius:8px;padding:10px 12px;margin:0 0 14px}.good{background:#14301f;border:1px solid #226b3c;border-radius:8px;padding:10px 12px;margin:0 0 14px}label{display:block;margin:10px 0 4px;font-size:14px;color:#c4cad8}input,textarea{width:100%;background:#0f1218;color:#e6e9ef;border:1px solid #333b4d;border-radius:8px;padding:10px;font:inherit}button,a.btn{display:inline-block;background:#1db954;color:#06210f;border:0;border-radius:8px;padding:10px 16px;font:inherit;font-weight:600;text-decoration:none;margin-top:12px}button.sec{background:#2a3142;color:#e6e9ef}a{color:#7ab8ff}code{background:#0f1218;border-radius:4px;padding:1px 5px;word-break:break-all}";

pub fn render(v: &View) -> String {
    let e = html_escape;
    let csrf = e(&v.csrf);
    let mut o = String::new();
    o.push_str("<!doctype html><html lang=ru><head><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\"><meta name=color-scheme content=dark><title>Spotify для Джарвиса</title><style>");
    o.push_str(CSS);
    o.push_str("</style></head><body><main><h1>Spotify для Джарвиса</h1>");

    match &v.flash {
        Flash::None => {}
        Flash::Ok(m) => o.push_str(&format!("<div class=good>{}</div>", e(m))),
        Flash::Err(m) => o.push_str(&format!("<div class=err>{}</div>", e(m))),
    }

    o.push_str("<section>");
    match &v.logged {
        None => o.push_str("<p class=bad><b>Spotify: вход не выполнен</b></p>"),
        Some(Who::Known(name)) => o.push_str(&format!("<p class=ok><b>Spotify: вход выполнен ({})</b></p>", e(name))),
        Some(Who::Unknown) => o.push_str("<p class=ok><b>Spotify: вход выполнен</b></p>"),
        Some(Who::Failed) => o.push_str("<p class=bad><b>Spotify: токен сохранён, но проверить вход не удалось</b></p>"),
    }
    if v.keys.can_search() {
        o.push_str("<p>Ключи приложения: <span class=ok>заданы</span></p>");
    } else {
        o.push_str("<p>Ключи приложения: <span class=bad>не заданы</span></p>");
    }
    o.push_str("<ul class=muted>");
    for (name, val, src) in [
        ("Client ID", &v.keys.client_id, v.sources.client_id),
        ("Client Secret", &v.keys.client_secret, v.sources.client_secret),
        ("Refresh token", &v.keys.refresh_token, v.sources.refresh_token),
    ] {
        let shown = if val.is_empty() || name == "Refresh token" { String::new() } else { format!(" {}", e(&mask(val))) };
        o.push_str(&format!("<li>{name}:{shown} — {}</li>", source_label(src)));
    }
    o.push_str("</ul>");
    if v.sources.refresh_token == Source::Panel {
        o.push_str("<p class=bad>В настройках панели указан refresh token — он главнее входа со страницы. Чтобы использовать вход отсюда, очистите это поле в панели.</p>");
    }
    o.push_str("</section>");

    o.push_str("<section><h2>1. Ключи приложения Spotify</h2><ol>");
    o.push_str("<li>Откройте <a href=\"https://developer.spotify.com/dashboard\" rel=noreferrer>developer.spotify.com/dashboard</a> и нажмите <b>Create app</b>.</li>");
    o.push_str("<li>В поле <b>Redirect URIs</b> добавьте <code>http://127.0.0.1:8888/callback</code>.</li>");
    o.push_str("<li>Откройте <b>Settings</b> приложения и скопируйте <b>Client ID</b> и <b>Client Secret</b>.</li></ol>");
    o.push_str(&format!(
        "<form method=post action=\"/creds\"><input type=hidden name=csrf value=\"{csrf}\"><label for=cid>Client ID</label><input id=cid name=client_id autocomplete=off autocapitalize=off spellcheck=false maxlength=200><label for=sec>Client Secret</label><input id=sec name=client_secret type=password autocomplete=off maxlength=200><p class=muted>Пустое поле оставляет сохранённое значение.</p><button type=submit>Сохранить</button></form></section>"
    ));

    o.push_str("<section><h2>2. Вход</h2>");
    match &v.authorize {
        Some(url) => o.push_str(&format!(
            "<p>Нажмите, войдите в Spotify и нажмите «Принять».</p><a class=btn href=\"{}\" rel=noreferrer>Войти через Spotify</a>",
            e(url)
        )),
        None => o.push_str("<p class=muted>Сначала сохраните ключи приложения (шаг 1).</p>"),
    }
    o.push_str("</section>");

    o.push_str(&format!(
        "<section><h2>3. Вставьте адрес</h2><p>После „Принять“ браузер откроет страницу с ошибкой: она не загрузится или покажет сообщение прокси, например Bad Request. Это нормально. Скопируйте адрес из строки браузера целиком (он начинается с http://127.0.0.1:8888/callback) и вставьте сюда.</p><form method=post action=\"/code\"><input type=hidden name=csrf value=\"{csrf}\"><label for=u>Адрес страницы</label><textarea id=u name=url rows=4 autocomplete=off autocapitalize=off spellcheck=false maxlength=4000></textarea><button type=submit>Готово</button></form></section>"
    ));

    if v.can_logout {
        o.push_str(&format!(
            "<section><h2>Выйти</h2><p class=muted>Удалит ключи и токен, сохранённые этой страницей.</p><form method=post action=\"/logout\"><input type=hidden name=csrf value=\"{csrf}\"><button class=sec type=submit>Выйти</button></form></section>"
        ));
    }
    o.push_str("<p class=muted>Страница доступна только из домашней сети.</p></main></body></html>");
    o
}

// ---------- состояние и обработчики ----------

pub type OnChange = Box<dyn Fn(&Map<String, Value>) + Send + Sync>;

pub struct Login {
    settings: Mutex<Map<String, Value>>,
    data_dir: PathBuf,
    base: Base,
    csrf: String,
    sessions: Mutex<Sessions>,
    name: Mutex<Option<(Result<String, ()>, Instant)>>,
    /// Вход из карточки плагина в панели: его сеанс и введённый Client ID до ввода секрета.
    card: Mutex<Card>,
    /// Открыта ли страница входа целиком. Иначе на порту отвечает только короткий адрес `/go`.
    page_open: AtomicBool,
    on_change: OnChange,
}

#[derive(Default)]
struct Card {
    sid: Option<String>,
    client_id: String,
    /// Полная ссылка Spotify, на которую ведёт короткий адрес, и когда её выдали.
    link: Option<(String, Instant)>,
    /// Короткий адрес на колонке, если удалось занять порт.
    short: Option<String>,
}

/// Ответ карточке плагина: сообщение и, если нужно, следующее поле.
fn card(message: &str, prompt: Option<(&str, &str, &str)>) -> Value {
    let mut v = json!({"message": message});
    if let Some((step, kind, label)) = prompt {
        v["prompt"] = json!({"step": step, "type": kind, "label": label});
    }
    v
}

const ASK_ID: (&str, &str, &str) = ("client_id", "text", "Client ID");
const ASK_SECRET: (&str, &str, &str) = ("client_secret", "password", "Client Secret");
const ASK_URL: (&str, &str, &str) = ("url", "text", "Адрес из строки браузера, начинается с http://127.0.0.1:8888");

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
            card: Mutex::new(Card::default()),
            page_open: AtomicBool::new(true),
            on_change,
        }
    }

    pub fn set_settings(&self, settings: Map<String, Value>) {
        *self.settings.lock().unwrap() = settings;
        *self.name.lock().unwrap() = None;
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
            Some((Err(()), _)) => Who::Failed,
            None => Who::Unknown,
        })
    }

    /// Спрашивает у Spotify имя пользователя и кэширует результат, в том числе неудачу.
    /// Вызывается фоновой задачей не чаще раза в `NAME_REFRESH`, а не из `GET /`.
    pub async fn refresh_name(&self) {
        let (keys, _) = self.keys_now();
        if !keys.has_user() {
            return;
        }
        let r = tokio::time::timeout(ME_TIMEOUT, web::me_name(&keys, &self.base, &self.store())).await;
        let v = match r {
            Ok(Ok(n)) => Ok(n),
            _ => Err(()),
        };
        *self.name.lock().unwrap() = Some((v, Instant::now()));
    }

    fn page(&self, flash: Flash, now: Instant, sid: Option<&str>) -> Response {
        let (keys, sources) = self.keys_now();
        let logged = self.who(&keys);
        let mut cookie = None;
        let authorize = (!keys.client_id.is_empty()).then(|| {
            let (id, state) = self.sessions.lock().unwrap().issue(sid, now, || random_hex(16));
            cookie = Some(id);
            authorize_url(&keys.client_id, &state)
        });
        let (pid, psec) = keys::load_creds(&self.data_dir);
        let can_logout = !pid.is_empty() || !psec.is_empty() || !keys::page_token(&self.store()).is_empty();
        let v = View { csrf: self.csrf.clone(), flash, logged, keys, sources, authorize, can_logout };
        Response { status: 200, body: render(&v), cookie, location: None }
    }

    pub async fn handle(&self, req: &Request, now: Instant) -> Response {
        // Защита от DNS-rebinding: имя хоста должно быть IP-адресом или `*.local`.
        if !req.header("host").is_some_and(host_ok) {
            return Response::plain(403, "Откройте страницу по IP-адресу колонки.");
        }
        if req.path == "/go" {
            return match self.go_target(now) {
                Some(l) => Response { status: 302, body: String::new(), cookie: None, location: Some(l) },
                None => Response::plain(404, "Ссылка устарела. В панели нажмите «Войти в Spotify» ещё раз."),
            };
        }
        if !self.page_is_open() {
            return Response::plain(404, "Страница входа выключена. Войдите кнопкой в панели: Настройки → Плагины → Spotify.");
        }
        let sid = session_from_cookie(req.header("cookie"));
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/") => self.page(Flash::None, now, sid.as_deref()),
            ("GET", "/favicon.ico") => Response { status: 204, body: String::new(), cookie: None, location: None },
            ("POST", "/creds" | "/code" | "/logout") => {
                // Форма должна прийти с этой же страницы.
                let host = req.header("host").unwrap_or("");
                if !origin_ok(host, req.header("origin"), req.header("referer")) {
                    return Response::plain(403, "Запрос пришёл не с этой страницы.");
                }
                let form = parse_form(&String::from_utf8_lossy(&req.body));
                if !csrf_ok(&self.csrf, form_get(&form, "csrf")) {
                    return Response::plain(403, "Форма устарела. Обновите страницу и попробуйте ещё раз.");
                }
                let flash = match req.path.as_str() {
                    "/creds" => self.save_creds(&form),
                    "/code" => self.exchange(form_get(&form, "url"), now, sid.as_deref()).await,
                    _ => self.logout(),
                };
                self.page(flash, now, sid.as_deref())
            }
            (_, "/" | "/favicon.ico" | "/creds" | "/code" | "/logout") => Response::plain(405, "Метод не поддерживается."),
            _ => Response::plain(404, "Страница не найдена."),
        }
    }

    fn save_creds(&self, form: &[(String, String)]) -> Flash {
        let (id, secret) = (form_get(form, "client_id").trim(), form_get(form, "client_secret").trim());
        let valid = |s: &str| s.len() <= MAX_FIELD && s.chars().all(|c| c.is_ascii_graphic());
        if id.is_empty() && secret.is_empty() {
            return Flash::Err("Введите Client ID и Client Secret.".into());
        }
        if !valid(id) || !valid(secret) {
            return Flash::Err("Значения не похожи на ключи Spotify: уберите пробелы и лишние символы.".into());
        }
        let (old_id, old_secret) = keys::load_creds(&self.data_dir);
        let new_id = if id.is_empty() { old_id } else { id.to_string() };
        let new_secret = if secret.is_empty() { old_secret } else { secret.to_string() };
        if keys::save_creds(&self.data_dir, &new_id, &new_secret).is_err() {
            eprintln!("spotify-плагин: не удалось сохранить ключи со страницы входа");
            return Flash::Err("Не удалось сохранить ключи на колонке.".into());
        }
        self.changed();
        let (_, src) = self.keys_now();
        if src.client_id == Source::Panel || src.client_secret == Source::Panel {
            Flash::Ok("Сохранено. Но часть ключей задана в настройках панели — они главнее.".into())
        } else {
            Flash::Ok("Ключи сохранены. Теперь шаг 2.".into())
        }
    }

    async fn exchange(&self, url: &str, now: Instant, sid: Option<&str>) -> Flash {
        let (keys, src) = self.keys_now();
        if !keys.can_search() {
            return Flash::Err("Сначала сохраните ключи приложения (шаг 1).".into());
        }
        let pasted = match parse_pasted(url) {
            Ok(p) => p,
            Err(PasteError::Empty) => return Flash::Err("Вставьте адрес страницы, которая не загрузилась.".into()),
            Err(PasteError::Denied) => return Flash::Err("Вход отменён в Spotify. Начните заново с шага 2.".into()),
            Err(PasteError::Bare) => return Flash::Err("Вставьте адрес целиком, вместе с https://… (или http://127.0.0.1:8888/callback?code=…), а не только код.".into()),
            Err(PasteError::NoCode) => {
                return Flash::Err("В адресе не нашёл код. Скопируйте всю строку целиком, она начинается с http://127.0.0.1:8888/callback".into());
            }
        };
        let stale = || Flash::Err("Вход устарел или начат не здесь. Нажмите «Войти через Spotify» ещё раз (шаг 2).".into());
        // `state` из адреса должен принадлежать сеансу этого браузера (cookie).
        let (Some(sid), Some(state)) = (sid, pasted.state.as_deref()) else { return stale() };
        if !self.sessions.lock().unwrap().check(sid, state, now) {
            return stale();
        }
        let ex = match web::exchange_code(&self.base, &keys, &pasted.code, REDIRECT_URI).await {
            Ok(ex) => ex,
            Err(e) if e == "invalid_grant" => {
                return Flash::Err("Spotify не принял код: он уже использован или устарел. Начните заново с шага 2.".into());
            }
            Err(e) => {
                eprintln!("spotify-плагин: вход через страницу не удался: {e}");
                return Flash::Err(format!("Spotify не принял запрос ({e}). Проверьте Client ID и Client Secret и попробуйте ещё раз."));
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
            Err(_) => Flash::Ok(format!("Готово! Вход выполнен.{tail}")),
        }
    }

    /// Кнопки карточки плагина в панели (RPC `panel.action`): тот же вход, но по шагам.
    /// Панель пускает сюда только вошедшего в неё человека.
    pub async fn card_action(&self, action: &str, step: &str, value: &str, now: Instant) -> Value {
        let said = |f: Flash| match f {
            // Тексты общие со страницей входа, но шагов с номерами в карточке нет.
            Flash::Ok(m) | Flash::Err(m) => m
                .replace("Начните заново с шага 2.", "Нажмите «Войти в Spotify» ещё раз.")
                .replace("Нажмите «Войти через Spotify» ещё раз (шаг 2).", "Нажмите «Войти в Spotify» ещё раз."),
            Flash::None => String::new(),
        };
        match (action, step) {
            ("login", "") if !self.keys_now().0.can_search() => card(
                "Нужны ключи Spotify. На developer.spotify.com/dashboard нажмите Create app, в Redirect URIs добавьте http://127.0.0.1:8888/callback и скопируйте Client ID и Client Secret из Settings.",
                Some(ASK_ID),
            ),
            ("login", "") => self.card_link(now),
            ("login", "client_id") => {
                self.card.lock().unwrap().client_id = value.trim().to_string();
                card("", Some(ASK_SECRET))
            }
            ("login", "client_secret") => {
                let id = std::mem::take(&mut self.card.lock().unwrap().client_id);
                let form = [("client_id".to_string(), id), ("client_secret".to_string(), value.to_string())];
                match self.save_creds(&form) {
                    Flash::Err(m) => card(&m, Some(ASK_ID)),
                    _ => self.card_link(now),
                }
            }
            ("login", "url") => {
                let sid = self.card.lock().unwrap().sid.clone();
                match self.exchange(value, now, sid.as_deref()).await {
                    f @ Flash::Err(_) => card(&said(f), Some(ASK_URL)),
                    f => {
                        self.card.lock().unwrap().link = None;
                        card(&said(f), None)
                    }
                }
            }
            ("status", _) => {
                self.refresh_name().await;
                let (keys, src) = self.keys_now();
                let m = match self.who(&keys) {
                    None => "Вход не выполнен: музыка играет, но лайки, плейлисты и поиск недоступны.".to_string(),
                    Some(Who::Known(n)) if src.refresh_token == Source::Conf => {
                        format!("Вход выполнен: {n} (из настроек Soloist). Если не видны плейлисты, нажмите «Войти в Spotify».")
                    }
                    Some(Who::Known(n)) => format!("Вход выполнен: {n}."),
                    Some(_) => "Вход сохранён, но Spotify сейчас не отвечает или его отозвали. Попробуйте войти заново.".to_string(),
                };
                card(&m, None)
            }
            ("logout", _) => {
                self.logout();
                let left = self.keys_now().0.has_user();
                card(if left { "Вышли. Остался вход из настроек Soloist: его плагин не удаляет." } else { "Вышли из Spotify." }, None)
            }
            _ => card("Неизвестное действие.", None),
        }
    }

    fn card_link(&self, now: Instant) -> Value {
        let keys = self.keys_now().0;
        let mut c = self.card.lock().unwrap();
        let (sid, state) = self.sessions.lock().unwrap().issue(c.sid.as_deref(), now, || random_hex(16));
        c.sid = Some(sid);
        let link = authorize_url(&keys.client_id, &state);
        let m = match &c.short {
            Some(short) => format!(
                "1. Откройте {short} и нажмите «Принять». 2. Появится страница с ошибкой, так и должно быть. 3. Скопируйте её адрес из строки браузера и вставьте ниже."
            ),
            None => format!("Откройте ссылку, нажмите «Принять», скопируйте адрес страницы с ошибкой и вставьте ниже: {link}"),
        };
        c.link = Some((link, now));
        card(&m, Some(ASK_URL))
    }

    /// Куда ведёт короткий адрес; живёт столько же, сколько вход.
    pub fn go_target(&self, now: Instant) -> Option<String> {
        let c = self.card.lock().unwrap();
        c.link.as_ref().filter(|(_, at)| now.saturating_duration_since(*at) < STATE_TTL).map(|(l, _)| l.clone())
    }

    pub fn set_short(&self, url: Option<String>) {
        self.card.lock().unwrap().short = url;
    }

    pub fn set_page(&self, open: bool) {
        self.page_open.store(open, Ordering::Relaxed);
    }

    pub fn page_is_open(&self) -> bool {
        self.page_open.load(Ordering::Relaxed)
    }

    fn logout(&self) -> Flash {
        keys::clear_page(&self.data_dir);
        self.sessions.lock().unwrap().clear();
        self.changed();
        Flash::Ok("Готово: ключи и токен, сохранённые этой страницей, удалены.".into())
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
        let u = authorize_url("cid 1", "st&1");
        assert!(u.starts_with("https://accounts.spotify.com/authorize?client_id=cid%201&response_type=code&"));
        assert!(u.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A8888%2Fcallback"));
        assert!(u.contains("scope=user-library-read%20user-library-modify%20user-read-private%20playlist-read-private%20playlist-read-collaborative"));
        assert!(u.contains("show_dialog=true"));
        assert!(u.ends_with("state=st%261"));
    }

    fn view(name: Option<Who>) -> View {
        View {
            csrf: "csrf-token".into(),
            flash: Flash::Ok("<b>x</b>".into()),
            logged: name,
            keys: Keys {
                client_id: "abcd1234clientid".into(),
                client_secret: "wxyz9876SECRETSECRET".into(),
                refresh_token: "rtrtRTTOKENVALUE".into(),
                liked_uri: String::new(),
            },
            sources: Sources { client_id: Source::Page, client_secret: Source::Conf, refresh_token: Source::Panel },
            authorize: Some(authorize_url("abcd1234clientid", "st\"<1")),
            can_logout: true,
        }
    }

    #[test]
    fn page_escapes_and_hides_secrets() {
        let html = render(&view(Some(Who::Known("<script>alert(1)</script>".into()))));
        assert!(!html.contains("<script>alert"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(!html.contains("<b>x</b>"));
        assert!(!html.contains("SECRETSECRET") && !html.contains("RTTOKENVALUE"));
        assert!(!html.contains("clientid\""), "client id must be masked");
        assert!(html.contains("abcd…") && html.contains("wxyz…"));
        assert!(html.contains("Spotify: вход выполнен (&lt;script"));
        assert!(html.contains("главнее"), "panel override is announced");
        assert!(html.contains("Войти через Spotify") && html.contains("Готово") && html.contains("Сохранить"));
        assert!(html.contains("name=csrf value=\"csrf-token\""));
        assert!(html.contains("&amp;state=st%22%3C1"));
        assert!(!html.contains("state=st\"<1"));
        assert!(render(&view(None)).contains("Spotify: вход не выполнен"));
        assert!(render(&view(Some(Who::Unknown))).contains("Spotify: вход выполнен</b>"));
        assert!(render(&view(Some(Who::Failed))).contains("проверить вход не удалось"));
    }

    #[test]
    fn mask_shows_four_chars() {
        assert_eq!(mask("abcdefgh"), "abcd…");
        assert_eq!(mask("abc"), "…");
        assert_eq!(mask("абвгде"), "абвг…");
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
    fn startup_line_text() {
        let l = startup_line(Some("192.168.1.50".parse().unwrap()), 8899);
        assert_eq!(l, "spotify-плагин: страница входа — http://192.168.1.50:8899");
        let n = startup_line(None, 8899);
        assert_eq!(n, "spotify-плагин: страница входа — http://<ip колонки>:8899");
        for line in [l, n] {
            for bad in ["активация", "окончен", "прерван", "не открылся"] {
                assert!(!line.contains(bad));
            }
        }
    }

    #[test]
    fn response_has_no_store_and_security_headers() {
        let r = Response::plain(403, "x").to_bytes();
        let t = String::from_utf8(r).unwrap();
        assert!(!t.contains("Set-Cookie"));
        let c = Response { status: 200, body: String::new(), cookie: Some("abc".into()), location: None };
        assert!(String::from_utf8(c.to_bytes()).unwrap().contains("Set-Cookie: sid=abc; HttpOnly; SameSite=Strict; Path=/;"));
        assert!(t.starts_with("HTTP/1.1 403 Forbidden\r\n"));
        assert!(t.contains("Cache-Control: no-store\r\n"));
        assert!(t.contains("Content-Security-Policy: default-src 'none'"));
        // С no-referrer браузер шлёт форму с `Origin: null`, и проверка источника её отвергает.
        assert!(t.contains("Referrer-Policy: same-origin\r\n"), "{t}");
    }
}
