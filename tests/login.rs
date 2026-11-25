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
    format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

#[tokio::test(flavor = "current_thread")]
async fn get_root_shows_authorize_link_and_no_secrets() {
    let f = start("get", json!({"client_id": ID, "client_secret": SECRET})).await;
    let r = raw(f.addr, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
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
    // Повторный GET отдаёт тот же state (не плодит записи).
    let again = raw(f.addr, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
    let st = |t: &str| t.split("&amp;state=").nth(1).unwrap().split('"').next().unwrap().to_string();
    assert_eq!(st(&r), st(&again));
}

#[tokio::test(flavor = "current_thread")]
async fn without_keys_there_is_no_authorize_link() {
    let f = start("nokeys", json!({})).await;
    let r = raw(f.addr, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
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

#[tokio::test(flavor = "current_thread")]
async fn bad_pasted_input_is_explained_without_echo() {
    let f = start("paste", json!({"client_id": ID, "client_secret": SECRET})).await;
    let csrf = f.login.csrf().to_string();
    // Нет входного окна: код без state отклоняется.
    let r = raw(f.addr, &post("/code", &format!("csrf={csrf}&url=ABCDEFGH12345678"))).await;
    assert!(r.contains("Вход устарел"), "{r}");
    assert!(!r.contains("ABCDEFGH12345678"));
    // Чужой state.
    let r = raw(f.addr, &post("/code", &format!("csrf={csrf}&url=http%3A%2F%2F127.0.0.1%3A8888%2Fcallback%3Fcode%3DABCDEFGH12345678%26state%3Dnope"))).await;
    assert!(r.contains("Вход устарел"));
    assert!(!r.contains("ABCDEFGH12345678") && !r.contains("nope"));
    // Отказ в Spotify.
    let r = raw(f.addr, &post("/code", &format!("csrf={csrf}&url=http%3A%2F%2F127.0.0.1%3A8888%2Fcallback%3Ferror%3Daccess_denied"))).await;
    assert!(r.contains("Вход отменён"));
    assert!(!f.dir.join("token.json").exists());
}

#[tokio::test(flavor = "current_thread")]
async fn oversized_body_is_rejected() {
    let f = start("big", json!({})).await;
    let r = raw(
        f.addr,
        b"POST /code HTTP/1.1\r\nHost: x\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: 16385\r\n\r\n",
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
    assert!(raw(f.addr, b"GET /nope HTTP/1.1\r\nHost: x\r\n\r\n").await.starts_with("HTTP/1.1 404"));
    assert!(raw(f.addr, b"DELETE / HTTP/1.1\r\nHost: x\r\n\r\n").await.starts_with("HTTP/1.1 405"));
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

    let page = raw(addr, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
    let state = page.split("&amp;state=").nth(1).unwrap().split('"').next().unwrap().to_string();
    let cb = |code: &str, st: &str| {
        let url = format!("http://127.0.0.1:8888/callback?code={code}&state={st}");
        format!("csrf={csrf}&url={}", url.replace(':', "%3A").replace('/', "%2F").replace('?', "%3F").replace('&', "%26").replace('=', "%3D"))
    };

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
    let page = raw(addr, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
    assert!(page.contains("Spotify: вход выполнен (Аня)"), "{page}");
    assert!(page.contains("Refresh token: — эта страница"));

    // Выйти.
    let r = raw(addr, &post("/logout", &format!("csrf={csrf}"))).await;
    assert!(r.contains("Spotify: вход не выполнен"));
    assert!(!dir.join("token.json").exists());
}
