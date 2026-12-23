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
    let changes = Arc::new(AtomicUsize::new(0));
    let c = changes.clone();
    let login = Arc::new(Login::new(dir.clone(), s, Base::default(), Box::new(move |_| {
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

fn state_of(resp: &str) -> String {
    resp.split("&amp;state=").nth(1).unwrap().split('"').next().unwrap().to_string()
}

#[tokio::test(flavor = "current_thread")]
async fn get_root_shows_authorize_link_and_no_secrets() {
    let f = start("get", json!({"client_id": ID, "client_secret": SECRET})).await;
    let r = raw(f.addr, b"GET / HTTP/1.1\r\nHost: 127.0.0.1:8899\r\n\r\n").await;
    assert!(r.starts_with("HTTP/1.1 200 OK"), "{r}");
    assert!(r.contains("Cache-Control: no-store"));
    assert!(r.contains("https://accounts.spotify.com/authorize?client_id=testclientid42&amp;response_type=code"));
    assert!(r.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A8888%2Fcallback"));
    assert!(r.contains("show_dialog=true"));
    assert!(r.contains("&amp;state="));
    assert!(r.contains("Spotify: вход не выполнен"));
    assert!(r.contains("Ключи приложения: <span class=ok>заданы"));
    assert!(r.contains("1. Ключи приложения Spotify") && r.contains("2. Вход") && r.contains("3. Вставьте адрес"));
    assert!(!r.contains(SECRET), "secret leaked");
    assert!(r.contains("SECR…"), "masked secret");
    // GET без побочных эффектов: ничего не записано, кэши не трогали.
    assert_eq!(f.changes.load(Ordering::SeqCst), 0);
    assert!(!f.dir.join("creds.json").exists() && !f.dir.join("token.json").exists());
    assert!(r.contains("; HttpOnly; SameSite=Strict; Path=/"));
    // Тот же браузер (cookie) получает тот же state; другой браузер — другой.
    let sid = sid_of(&r);
    let same = raw(f.addr, format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:8899\r\nCookie: sid={sid}\r\n\r\n").as_bytes()).await;
    assert_eq!(state_of(&r), state_of(&same));
    assert_eq!(sid_of(&same), sid);
    let other = raw(f.addr, b"GET / HTTP/1.1\r\nHost: 127.0.0.1:8899\r\n\r\n").await;
    assert_ne!(state_of(&r), state_of(&other));
    assert_ne!(sid_of(&other), sid);
}

#[tokio::test(flavor = "current_thread")]
async fn without_keys_there_is_no_authorize_link() {
    let f = start("nokeys", json!({})).await;
    let r = raw(f.addr, b"GET / HTTP/1.1\r\nHost: 127.0.0.1:8899\r\n\r\n").await;
    assert!(r.contains("Ключи приложения: <span class=bad>не заданы"));
    assert!(!r.contains("accounts.spotify.com/authorize?"));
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

#[tokio::test(flavor = "current_thread")]
async fn saving_keys_then_logout() {
    use std::os::unix::fs::PermissionsExt;
    let f = start("save", json!({})).await;
    let csrf = f.login.csrf().to_string();
    let r = raw(f.addr, &post("/creds", &format!("csrf={csrf}&client_id={ID}&client_secret={SECRET}"))).await;
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    assert!(r.contains("Ключи сохранены"));
    assert!(!r.contains(SECRET));
    assert!(r.contains("authorize?client_id=testclientid42"));
    let mode = std::fs::metadata(f.dir.join("creds.json")).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(f.changes.load(Ordering::SeqCst), 1);
    // Выход удаляет сохранённое.
    let r = raw(f.addr, &post("/logout", &format!("csrf={csrf}"))).await;
    assert!(r.contains("удалены"));
    assert!(!f.dir.join("creds.json").exists());
    assert_eq!(f.changes.load(Ordering::SeqCst), 2);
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
    let body = format!("csrf={csrf}&client_id=other");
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
                    if req.contains("code=GOODCODE12345") {
                        r#"{"access_token":"acc","expires_in":3600,"refresh_token":"REFRESH-NEW"}"#
                    } else {
                        "{\"error\":\"invalid_grant\"}"
                    }
                } else {
                    r#"{"id":"u1","display_name":"Аня"}"#
                };
                let status = if body.contains("invalid_grant") { "400 Bad Request" } else { "200 OK" };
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
async fn full_login_flow_against_stub_spotify() {
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let base = stub_spotify(log.clone()).await;
    let dir = tmpdir("flow");
    let mut s = Map::new();
    s.insert("client_id".into(), ID.into());
    s.insert("client_secret".into(), SECRET.into());
    s.insert("soloist_dir".into(), dir.join("none").display().to_string().into());
    let login = Arc::new(Login::new(dir.clone(), s, base, Box::new(|_| {})));
    let (addr, _h) = login::serve(login.clone(), login::bind("127.0.0.1:0".parse().unwrap()).unwrap()).unwrap();
    let csrf = login.csrf().to_string();

    let page = raw(addr, b"GET / HTTP/1.1\r\nHost: 127.0.0.1:8899\r\n\r\n").await;
    let (state, sid) = (state_of(&page), sid_of(&page));
    let cb = |code: &str, st: &str| format!("csrf={csrf}&url={}", enc_url(code, st));
    let post = |path: &str, body: &str| post_c(path, body, &sid);

    // Плохой код: Spotify отвечает invalid_grant, токен не сохраняется, state остаётся.
    let r = raw(addr, &post("/code", &cb("BADCODE123456", &state))).await;
    assert!(r.contains("не принял код"), "{r}");
    assert!(!dir.join("token.json").exists());

    // Хороший код.
    let r = raw(addr, &post("/code", &cb("GOODCODE12345", &state))).await;
    assert!(r.contains("Готово! Вход выполнен как Аня"), "{r}");
    assert!(!r.contains("REFRESH-NEW") && !r.contains("GOODCODE12345") && !r.contains(SECRET));
    let tok: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("token.json")).unwrap()).unwrap();
    assert_eq!(tok["page_token"], "REFRESH-NEW");
    {
        let l = log.lock().unwrap();
        let ex = l.iter().find(|r| r.contains("GOODCODE12345")).unwrap();
        assert!(ex.contains("grant_type=authorization_code"));
        assert!(ex.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A8888%2Fcallback"));
        assert!(ex.to_lowercase().contains("authorization: basic "));
    }
    // Состояние одноразовое.
    let r = raw(addr, &post("/code", &cb("GOODCODE12345", &state))).await;
    assert!(r.contains("Вход устарел"), "{r}");
    assert!(!r.contains("Готово! Вход выполнен как"));

    // Статус на главной: токен есть — имя берётся из /v1/me.
    let page = raw(addr, format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:8899\r\nCookie: sid={sid}\r\n\r\n").as_bytes()).await;
    assert!(page.contains("Spotify: вход выполнен (Аня)"), "{page}");
    assert!(page.contains("Refresh token: — эта страница"));

    // Выйти.
    let r = raw(addr, &post("/logout", &format!("csrf={csrf}"))).await;
    assert!(r.contains("Spotify: вход не выполнен"));
    assert!(!dir.join("token.json").exists());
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
        assert!(r.contains("Spotify: вход выполнен</b>"), "{r}");
    }
    assert!(log.lock().unwrap().is_empty(), "GET must not call Spotify: {:?}", log.lock().unwrap());
    // Фоновая проверка: одна попытка; неудача кэшируется, страницы по-прежнему без запросов.
    login.refresh_name().await;
    let calls = log.lock().unwrap().len();
    assert!(calls >= 1);
    for _ in 0..3 {
        let r = raw(addr, b"GET / HTTP/1.1\r\nHost: 127.0.0.1:8899\r\n\r\n").await;
        assert!(r.contains("проверить вход не удалось"), "{r}");
    }
    assert_eq!(log.lock().unwrap().len(), calls);
}

/// Вход из карточки плагина: ключи по шагам, ссылка, вставленный адрес, статус и выход.
#[tokio::test(flavor = "current_thread")]
async fn card_login_goes_step_by_step() {
    use std::time::Instant;
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let base = stub_spotify(log).await;
    let dir = tmpdir("card");
    let mut s: Map<String, Value> = Map::new();
    s.insert("soloist_dir".into(), dir.join("no-soloist").display().to_string().into());
    let l = Login::new(dir, s, base, Box::new(|_| {}));
    let act = async |a: &str, step: &str, v: &str| l.card_action(a, step, v, Instant::now()).await;

    assert!(act("status", "", "").await["message"].as_str().unwrap().contains("не выполнен"));
    assert_eq!(act("login", "", "").await["prompt"]["step"], "client_id");
    let r = act("login", "client_id", ID).await;
    assert_eq!((r["prompt"]["step"].clone(), r["prompt"]["type"].clone()), (json!("client_secret"), json!("password")));
    let r = act("login", "client_secret", SECRET).await;
    let m = r["message"].as_str().unwrap().to_string();
    assert_eq!(r["prompt"]["step"], "url");
    // Без короткого адреса остаётся полная ссылка. Ядро не пропускает сообщения длиннее 500 знаков.
    assert!(!m.contains(SECRET) && m.contains("accounts.spotify.com/authorize"), "{m}");
    assert!(m.chars().count() <= 500, "{}", m.chars().count());
    assert!(r["prompt"]["label"].as_str().unwrap().chars().count() <= 120);

    // С коротким адресом длинной ссылки в карточке нет, а сам адрес ведёт на неё.
    l.set_short(Some("http://192.168.1.50:8899/go".into()));
    let m = act("login", "", "").await["message"].as_str().unwrap().to_string();
    assert!(m.contains("http://192.168.1.50:8899/go") && !m.contains("accounts.spotify.com") && m.chars().count() < 260, "{m}");
    let m = l.go_target(Instant::now()).unwrap();
    assert!(m.starts_with("https://accounts.spotify.com/authorize"), "{m}");
    assert!(l.go_target(Instant::now() + std::time::Duration::from_secs(3600)).is_none(), "ссылка устаревает");

    let bad = act("login", "url", "http://127.0.0.1:8888/callback?code=GOOD&state=чужой").await;
    assert_eq!(bad["prompt"]["step"], "url", "{bad}");
    let state = m.rsplit("state=").next().unwrap().to_string();
    let ok = act("login", "url", &format!("http://127.0.0.1:8888/callback?code=GOODCODE12345&state={state}")).await;
    assert!(ok["message"].as_str().unwrap().contains("Вход выполнен"), "{ok}");
    assert!(ok.get("prompt").is_none(), "{ok}");
    assert!(act("logout", "", "").await["message"].as_str().unwrap().contains("Вышли"));
}

/// Пока страница входа выключена, на порту живёт только короткий адрес из карточки.
#[tokio::test(flavor = "current_thread")]
async fn short_link_redirects_and_nothing_else_is_open() {
    let f = start("go", json!({"client_id": ID, "client_secret": SECRET})).await;
    f.login.set_page(false);
    let get = |p: &str| format!("GET {p} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").into_bytes();
    assert!(raw(f.addr, &get("/go")).await.contains("Войти в Spotify"), "до нажатия кнопки ссылки нет");
    f.login.set_short(Some("http://127.0.0.1/go".into()));
    f.login.card_action("login", "", "", std::time::Instant::now()).await;
    let r = raw(f.addr, &get("/go")).await;
    assert!(r.starts_with("HTTP/1.1 302") && r.contains("Location: https://accounts.spotify.com/authorize?client_id="), "{r}");
    assert!(raw(f.addr, &get("/")).await.starts_with("HTTP/1.1 404"));
    assert!(raw(f.addr, &post("/logout", "")).await.starts_with("HTTP/1.1 404"));
    f.login.set_page(true);
    assert!(raw(f.addr, &get("/")).await.starts_with("HTTP/1.1 200"));
}
