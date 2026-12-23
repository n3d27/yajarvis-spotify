//! Страница входа целиком: сервер на свободном порту, настоящие запросы по TCP.

use serde_json::{Map, Value, json};
use spotify_core::login::{self, Login};
use spotify_core::web::Base;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const ID: &str = "testclientid42";
const SECRET: &str = "SECRETVALUE9876xyz";
/// `ID:SECRET` в Basic: другие ключи заглушка Spotify не принимает.
const GOOD_AUTH: &str = "dGVzdGNsaWVudGlkNDI6U0VDUkVUVkFMVUU5ODc2eHl6";

struct Fixture {
    addr: SocketAddr,
    dir: PathBuf,
    login: Arc<Login>,
    changes: Arc<AtomicUsize>,
}

fn tmpdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("spotify-login-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

async fn start(tag: &str, settings: Value) -> Fixture {
    let dir = tmpdir(tag);
    let mut s: Map<String, Value> = settings.as_object().unwrap().clone();
    // Папка Soloist без spotify_api.conf: ключи только из настроек и со страницы.
    s.insert("soloist_dir".into(), dir.join("no-soloist").display().to_string().into());
    let base = stub_spotify(Arc::new(std::sync::Mutex::new(Vec::new()))).await;
    let changes = Arc::new(AtomicUsize::new(0));
    let c = changes.clone();
    let login = Arc::new(Login::new(dir.clone(), s, base, Box::new(move |_| {
        c.fetch_add(1, Ordering::SeqCst);
    })));
    let l = login::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let (addr, _h) = login::serve(login.clone(), l).unwrap();
    Fixture { addr, dir, login, changes }
}

async fn raw(addr: SocketAddr, req: &[u8]) -> String {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(req).await.unwrap();
    let mut out = Vec::new();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), s.read_to_end(&mut out)).await;
    String::from_utf8_lossy(&out).into_owned()
}

fn post(path: &str, body: &str) -> Vec<u8> {
    post_with(path, body, "Origin: http://127.0.0.1:8899\r\n")
}

fn post_with(path: &str, body: &str, extra: &str) -> Vec<u8> {
    format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:8899\r\n{extra}Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// POST с Origin и cookie сеанса.
fn post_c(path: &str, body: &str, sid: &str) -> Vec<u8> {
    post_with(path, body, &format!("Origin: http://127.0.0.1:8899\r\nCookie: sid={sid}\r\n"))
}

fn sid_of(resp: &str) -> String {
    resp.split("Set-Cookie: sid=").nth(1).expect("Set-Cookie").split(';').next().unwrap().to_string()
}

/// `state` входа без приписанного адреса колонки.
fn state_of(resp: &str) -> String {
    resp.split("&amp;state=").nth(1).expect("ссылка входа").split(['"', '.']).next().unwrap().to_string()
}

fn get(path: &str, sid: &str) -> Vec<u8> {
    format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:8899\r\nCookie: sid={sid}\r\n\r\n").into_bytes()
}

#[tokio::test(flavor = "current_thread")]
async fn post_without_valid_csrf_is_rejected() {
    let f = start("csrf", json!({})).await;
    for body in ["client_id=a&client_secret=b".to_string(), "csrf=wrong&client_id=a&client_secret=b".to_string(), "csrf=&client_id=a".to_string()] {
        let r = raw(f.addr, &post("/creds", &body)).await;
        assert!(r.starts_with("HTTP/1.1 403"), "{r}");
    }
    for path in ["/code", "/logout"] {
        assert!(raw(f.addr, &post(path, "url=x")).await.starts_with("HTTP/1.1 403"));
    }
    assert!(!f.dir.join("creds.json").exists());
    assert_eq!(f.changes.load(Ordering::SeqCst), 0);
}

fn enc_url(code: &str, st: &str) -> String {
    let url = format!("http://127.0.0.1:8888/callback?code={code}&state={st}");
    url.replace(':', "%3A").replace('/', "%2F").replace('?', "%3F").replace('&', "%26").replace('=', "%3D")
}

#[tokio::test(flavor = "current_thread")]
async fn bad_pasted_input_is_explained_without_echo() {
    let f = start("paste", json!({"client_id": ID, "client_secret": SECRET})).await;
    let csrf = f.login.csrf().to_string();
    let page = raw(f.addr, b"GET / HTTP/1.1\r\nHost: 127.0.0.1:8899\r\n\r\n").await;
    let (sid, state) = (sid_of(&page), state_of(&page));
    // Голый код отклоняется, даже в действующем сеансе.
    let r = raw(f.addr, &post_c("/code", &format!("csrf={csrf}&url=ABCDEFGH12345678"), &sid)).await;
    assert!(r.contains("Вставьте адрес целиком, вместе с https://"), "{r}");
    assert!(!r.contains("ABCDEFGH12345678"));
    // Чужой state.
    let r = raw(f.addr, &post_c("/code", &format!("csrf={csrf}&url={}", enc_url("ABCDEFGH12345678", "nope")), &sid)).await;
    assert!(r.contains("Вход устарел"));
    assert!(!r.contains("ABCDEFGH12345678") && !r.contains("nope"));
    // Верный state, но без cookie или с cookie другого браузера.
    let body = format!("csrf={csrf}&url={}", enc_url("ABCDEFGH12345678", &state));
    assert!(raw(f.addr, &post("/code", &body)).await.contains("Вход устарел"));
    let other = sid_of(&raw(f.addr, b"GET / HTTP/1.1\r\nHost: 127.0.0.1:8899\r\n\r\n").await);
    assert!(raw(f.addr, &post_c("/code", &body, &other)).await.contains("Вход устарел"));
    // Отказ в Spotify.
    let r = raw(f.addr, &post_c("/code", &format!("csrf={csrf}&url=http%3A%2F%2F127.0.0.1%3A8888%2Fcallback%3Ferror%3Daccess_denied"), &sid)).await;
    assert!(r.contains("Вход отменён"));
    assert!(!f.dir.join("token.json").exists());
}

#[tokio::test(flavor = "current_thread")]
async fn host_and_origin_are_enforced() {
    let f = start("rebind", json!({"client_id": ID})).await;
    let csrf = f.login.csrf().to_string();
    let body = format!("csrf={csrf}&client_id={ID}&client_secret={SECRET}");
    // Чужое имя хоста: ни GET, ни POST.
    let r = raw(f.addr, b"GET / HTTP/1.1\r\nHost: evil.example:8899\r\n\r\n").await;
    assert!(r.starts_with("HTTP/1.1 403"), "{r}");
    assert!(!r.contains(&csrf));
    assert!(raw(f.addr, b"GET / HTTP/1.1\r\n\r\n").await.starts_with("HTTP/1.1 403"), "no Host");
    let evil = format!(
        "POST /creds HTTP/1.1\r\nHost: evil.example:8899\r\nOrigin: http://evil.example:8899\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    assert!(raw(f.addr, evil.as_bytes()).await.starts_with("HTTP/1.1 403"));
    // IP в Host, но без Origin/Referer, с чужим Origin, с null.
    assert!(raw(f.addr, &post_with("/creds", &body, "")).await.starts_with("HTTP/1.1 403"));
    assert!(raw(f.addr, &post_with("/creds", &body, "Origin: http://evil.example\r\n")).await.starts_with("HTTP/1.1 403"));
    assert!(raw(f.addr, &post_with("/creds", &body, "Origin: null\r\n")).await.starts_with("HTTP/1.1 403"));
    assert!(!f.dir.join("creds.json").exists());
    // Referer вместо Origin подходит, если совпадает.
    let r = raw(f.addr, &post_with("/creds", &body, "Referer: http://127.0.0.1:8899/\r\n")).await;
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    assert!(f.dir.join("creds.json").exists());
    // Имя .local тоже допустимо для GET.
    assert!(raw(f.addr, b"GET / HTTP/1.1\r\nHost: speaker.local:8899\r\n\r\n").await.starts_with("HTTP/1.1 200"));
}

#[tokio::test(flavor = "current_thread")]
async fn oversized_body_is_rejected() {
    let f = start("big", json!({})).await;
    let r = raw(
        f.addr,
        b"POST /code HTTP/1.1\r\nHost: 127.0.0.1:8899\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: 16385\r\n\r\n",
    )
    .await;
    assert!(r.starts_with("HTTP/1.1 413"), "{r}");
    // Настоящее тело больше 16 КБ с честной длиной.
    let body = format!("csrf=x&url={}", "a".repeat(17 * 1024));
    let r = raw(f.addr, &post("/code", &body)).await;
    assert!(r.starts_with("HTTP/1.1 413"), "{r}");
    // Ровно на пределе — доходит до проверки CSRF.
    let body = format!("csrf=x&url={}", "a".repeat(16 * 1024 - 11));
    assert_eq!(body.len(), 16 * 1024);
    assert!(raw(f.addr, &post("/code", &body)).await.starts_with("HTTP/1.1 403"));
}

#[tokio::test(flavor = "current_thread")]
async fn odd_requests_are_refused() {
    let f = start("odd", json!({})).await;
    assert!(raw(f.addr, b"GET /nope HTTP/1.1\r\nHost: 127.0.0.1:8899\r\n\r\n").await.starts_with("HTTP/1.1 404"));
    assert!(raw(f.addr, b"DELETE / HTTP/1.1\r\nHost: 127.0.0.1:8899\r\n\r\n").await.starts_with("HTTP/1.1 405"));
    assert!(raw(f.addr, b"nonsense\r\n\r\n").await.starts_with("HTTP/1.1 400"));
    let r = raw(f.addr, b"POST /code HTTP/1.1\r\nContent-Type: text/plain\r\nContent-Length: 1\r\n\r\nx").await;
    assert!(r.starts_with("HTTP/1.1 415"), "{r}");
}

/// Заглушка Spotify: `/api/token` и `/v1/me`. Запросы складываются в журнал.
async fn stub_spotify(log: Arc<std::sync::Mutex<Vec<String>>>) -> Base {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = l.accept().await.unwrap();
            let log = log.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let mut n = 0;
                // Заголовки и короткое тело приходят одним-двумя чтениями.
                for _ in 0..20 {
                    let k = s.read(&mut buf[n..]).await.unwrap_or(0);
                    n += k;
                    let t = String::from_utf8_lossy(&buf[..n]).into_owned();
                    if let Some(i) = t.find("\r\n\r\n") {
                        let want: usize = t.to_lowercase().split("content-length:").nth(1).and_then(|x| x.split("\r\n").next()).and_then(|x| x.trim().parse().ok()).unwrap_or(0);
                        if n >= i + 4 + want {
                            break;
                        }
                    }
                    if k == 0 {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let body = if req.starts_with("POST /api/token") {
                    let app = req.contains("grant_type=client_credentials");
                    if app && !req.contains(GOOD_AUTH) {
                        "{\"error\":\"invalid_client\"}"
                    } else if app {
                        r#"{"access_token":"app","expires_in":3600}"#
                    } else if req.contains("code=GOODCODE12345") || req.contains("refresh_token=REFRESH-NEW") {
                        r#"{"access_token":"acc","expires_in":3600,"refresh_token":"REFRESH-NEW"}"#
                    } else {
                        "{\"error\":\"invalid_grant\"}"
                    }
                } else {
                    r#"{"id":"u1","display_name":"Аня"}"#
                };
                let status = if body.contains("invalid_") { "400 Bad Request" } else { "200 OK" };
                log.lock().unwrap().push(req);
                let _ = s
                    .write_all(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes())
                    .await;
            });
        }
    });
    Base { accounts: format!("http://127.0.0.1:{port}"), api: format!("http://127.0.0.1:{port}") }
}

#[tokio::test(flavor = "current_thread")]
async fn get_makes_no_outbound_calls() {
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let base = stub_spotify(log.clone()).await;
    let dir = tmpdir("noget");
    spotify_core::keys::save_page_token(&dir.join("token.json"), "PAGE-RT", false).unwrap();
    let mut s = Map::new();
    s.insert("client_id".into(), ID.into());
    s.insert("client_secret".into(), SECRET.into());
    s.insert("soloist_dir".into(), dir.join("none").display().to_string().into());
    let login = Arc::new(Login::new(dir.clone(), s, base, Box::new(|_| {})));
    let (addr, _h) = login::serve(login.clone(), login::bind("127.0.0.1:0".parse().unwrap()).unwrap()).unwrap();
    for _ in 0..5 {
        let r = raw(addr, b"GET / HTTP/1.1\r\nHost: 127.0.0.1:8899\r\n\r\n").await;
        assert!(r.contains("✓ выполнен") && r.contains("Вход выполнен"), "{r}");
    }
    assert!(log.lock().unwrap().is_empty(), "GET must not call Spotify: {:?}", log.lock().unwrap());
    // Фоновая проверка: одна попытка; неудача кэшируется, страницы по-прежнему без запросов.
    login.refresh_name().await;
    let calls = log.lock().unwrap().len();
    assert!(calls >= 1);
    for _ in 0..3 {
        let r = raw(addr, b"GET / HTTP/1.1\r\nHost: 127.0.0.1:8899\r\n\r\n").await;
        assert!(r.contains("Spotify его не подтвердил"), "{r}");
    }
    assert_eq!(log.lock().unwrap().len(), calls);
}


/// Человек с аккаунтом и Premium, но без приложения, ключей и Soloist: от пустой колонки до «Готово».
#[tokio::test(flavor = "current_thread")]
async fn newcomer_goes_from_nothing_to_done_without_copying_addresses() {
    use std::os::unix::fs::PermissionsExt;
    let f = start("newcomer", json!({})).await;
    f.login.set_player(login::Player::Missing);
    let csrf = f.login.csrf().to_string();
    let r = raw(f.addr, &get("/", "")).await;
    assert!(r.contains("Поставьте плеер") && raw(f.addr, &get("/?step=app", "")).await.contains(login::BRIDGE_URI), "{r}");
    assert!(!r.contains("accounts.spotify.com/authorize"));

    // Опечатки в ключах видны сразу, ничего не сохраняется.
    for (id, secret, why) in [(ID, "", "Заполните оба"), (ID, ID, "одно и то же"), ("не+ключ", SECRET, "не похоже"), (ID, "WRONGSECRET", "не принял эти ключи")] {
        let r = raw(f.addr, &post("/creds", &format!("csrf={csrf}&client_id={id}&client_secret={secret}"))).await;
        assert!(r.contains(why), "{why}: {r}");
        assert!(!f.dir.join("creds.json").exists());
    }
    let r = raw(f.addr, &post("/creds", &format!("csrf={csrf}&client_id={ID}&client_secret={SECRET}"))).await;
    assert!(r.contains("Ключи подошли") && !r.contains(SECRET), "{r}");
    assert_eq!(std::fs::metadata(f.dir.join("creds.json")).unwrap().permissions().mode() & 0o777, 0o600);
    // Кнопка входа сразу с возвратом на эту колонку; вставлять ничего не просим.
    assert!(r.contains("redirect_uri=https%3A%2F%2Fn3d27.github.io") && r.contains(".127.0.0.1%3A8899\"") && !r.contains("action=\"/code\""), "{r}");
    let (sid, state) = (sid_of(&r), state_of(&r));

    // Возврат в чужом браузере не срабатывает.
    let back = format!("/callback?code=GOODCODE12345&state={state}.127.0.0.1%3A8899");
    raw(f.addr, &get(&back, "другой")).await;
    assert!(raw(f.addr, &get("/", "")).await.contains("Вход устарел"));
    assert!(!f.dir.join("token.json").exists());

    // В своём — готово, и кода в адресе уже нет.
    let r = raw(f.addr, &get(&back, &sid)).await;
    assert!(r.starts_with("HTTP/1.1 303") && r.contains("Location: /?step=login\r\n"), "{r}");
    f.login.set_player(login::Player::Ready);
    let r = raw(f.addr, &get("/", &sid)).await;
    assert!(r.contains("Вход выполнен как Аня") && r.contains("Всё готово") && r.contains("✓ работает"), "{r}");
    assert!(!r.contains("GOODCODE12345") && !r.contains("REFRESH-NEW"));
    assert!(!raw(f.addr, &get("/", &sid)).await.contains("Вход выполнен как"), "сообщение показываем один раз");
    let status = f.login.card_action("status", None).await;
    assert!(status.contains("Вход выполнен: Аня") && status.contains("Soloist работает"), "{status}");

    // Выход возвращает к началу.
    assert!(f.login.card_action("logout", None).await.contains("Вышли из Spotify"));
    assert!(raw(f.addr, &get("/", &sid)).await.contains("Create app"));
}

/// Человек нажал в Spotify «Отмена».
#[tokio::test(flavor = "current_thread")]
async fn cancelled_login_is_explained() {
    let f = start("cancel", json!({"client_id": ID, "client_secret": SECRET})).await;
    let r = raw(f.addr, &get("/", "")).await;
    raw(f.addr, &get(&format!("/callback?error=access_denied&state={}.127.0.0.1", state_of(&r)), &sid_of(&r))).await;
    assert!(raw(f.addr, &get("/", "")).await.contains("Вход отменён"));
}

/// Ключи из настроек Soloist: в приложении старый адрес возврата, адрес страницы с ошибкой вставляют руками.
#[tokio::test(flavor = "current_thread")]
async fn soloist_keys_login_by_pasted_address() {
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let base = stub_spotify(log.clone()).await;
    let dir = tmpdir("flow");
    let solo = dir.join("solo");
    std::fs::create_dir_all(&solo).unwrap();
    std::fs::write(solo.join("spotify_api.conf"), format!("SPOTIFY_CLIENT_ID=\"{ID}\"\nSPOTIFY_CLIENT_SECRET=\"{SECRET}\"\n")).unwrap();
    let mut s = Map::new();
    s.insert("soloist_dir".into(), solo.display().to_string().into());
    let login = Arc::new(Login::new(dir.clone(), s, base, Box::new(|_| {})));
    let (addr, _h) = login::serve(login.clone(), login::bind("127.0.0.1:0".parse().unwrap()).unwrap()).unwrap();
    let csrf = login.csrf().to_string();
    let page = raw(addr, &get("/", "")).await;
    let (state, sid) = (state_of(&page), sid_of(&page));
    assert!(page.contains("; HttpOnly; SameSite=Lax; Path=/"));
    let form = |code: &str| format!("csrf={csrf}&url={}", enc_url(code, &state));
    assert!(raw(addr, &post_c("/code", &form("BADCODE123456"), &sid)).await.contains("не принял код"));
    let r = raw(addr, &post_c("/code", &form("GOODCODE12345"), &sid)).await;
    assert!(r.contains("Вход выполнен как Аня") && !r.contains("GOODCODE12345"), "{r}");
    {
        let l = log.lock().unwrap();
        let ex = l.iter().find(|r| r.contains("GOODCODE12345")).unwrap();
        assert!(ex.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A8888%2Fcallback") && ex.contains(GOOD_AUTH));
    }
    assert!(raw(addr, &post_c("/code", &form("GOODCODE12345"), &sid)).await.contains("Вход устарел"), "state одноразовый");
}
