//! Установка Soloist из мастера: поддельный релиз по HTTP и поддельный установщик.

use sha2::{Digest, Sha256};
use spotify_core::login::{self, Login};
use spotify_core::setup::{Env, Order, Setup, Stage};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const KEY: &str = "spak_TESTKEY-1234567890";

/// Архив с `install.sh` внутри папки, как в настоящем пакете.
fn package(dir: &std::path::Path, script: &str) -> Vec<u8> {
    let inner = dir.join("soloist-station-lite");
    std::fs::create_dir_all(&inner).unwrap();
    std::fs::write(inner.join("install.sh"), script).unwrap();
    let out = dir.join("p.tar.gz");
    assert!(std::process::Command::new("tar").arg("czf").arg(&out).arg("-C").arg(dir).arg("soloist-station-lite").status().unwrap().success());
    std::fs::read(out).unwrap()
}

async fn release(body: Vec<u8>, sum: String) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = l.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let sums = format!("{sum}  soloist-station-lite.tar.gz\n").into_bytes();
            let data = if String::from_utf8_lossy(&buf[..n]).contains("SHA256SUMS") { &sums } else { &body };
            let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", data.len()).as_bytes()).await;
            let _ = s.write_all(data).await;
        }
    });
    format!("http://127.0.0.1:{port}")
}

async fn setup(tag: &str, script: &str, sum: Option<String>) -> (Setup, PathBuf) {
    let dir = std::env::temp_dir().join(format!("spotify-setup-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let body = package(&dir, &script.replace("@DIR@", &dir.display().to_string()));
    let sum = sum.unwrap_or_else(|| Sha256::digest(&body).iter().map(|b| format!("{b:02x}")).collect());
    let env = Env { release: release(body, sum).await, work: dir.join("work"), disk: dir.clone(), check_memory: false, settle: Duration::from_millis(300) };
    (Setup::new(env), dir)
}

async fn finish(s: &Setup) -> Stage {
    for _ in 0..200 {
        let st = s.stage();
        if !matches!(st, Stage::Running(_)) {
            return st;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!("не закончилась: {:?}", s.stage())
}

#[tokio::test(flavor = "current_thread")]
async fn installs_with_key_name_and_answers() {
    // Как настоящий: задаёт вопросы и оставляет работать фоновый процесс с тем же выводом.
    let script = "#!/bin/sh\nset -e\nprintf '%s\\n' \"$@\" > @DIR@/args\nread A; read B; read C; echo \"$A|$B|$C|\" > @DIR@/answers\nsleep 20 &\necho ok\n";
    let (s, dir) = setup("ok", script, None).await;
    let t = std::time::Instant::now();
    s.start(Order::new(KEY, "Кухня", Some(("ID1".into(), "SEC1".into()))).ok().unwrap());
    assert_eq!(finish(&s).await, Stage::Done);
    assert!(t.elapsed().as_secs() < 10, "не ждём оставшийся Soloist");
    assert_eq!(std::fs::read_to_string(dir.join("args")).unwrap(), format!("--linear\n--\n{KEY}\nКухня\n"));
    assert_eq!(std::fs::read_to_string(dir.join("answers")).unwrap(), "ID1|SEC1||\n");
    assert!(!dir.join("work").exists(), "временные файлы убраны");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(s.stage(), Stage::Idle, "если Soloist потом удалили, страница снова предложит установку");
}

#[tokio::test(flavor = "current_thread")]
async fn wrong_checksum_is_never_run() {
    let (s, dir) = setup("sum", "#!/bin/sh\ntouch @DIR@/ran\n", Some("0".repeat(64))).await;
    s.start(Order::new(KEY, "", None).ok().unwrap());
    let Stage::Failed(why, _) = finish(&s).await else { panic!() };
    assert!(why.contains("контрольная сумма"), "{why}");
    assert!(!dir.join("ran").exists() && !dir.join("work").exists());
}

#[tokio::test(flavor = "current_thread")]
async fn page_starts_install_and_shows_the_reason_without_the_key() {
    let (s, dir) = setup("page", "#!/bin/sh\necho \"ключ $3\"\necho 'ERROR: Архитектура не поддерживается.' >&2\nexit 1\n", None).await;
    let settings = serde_json::from_value(serde_json::json!({"soloist_dir": dir.join("none").display().to_string()})).unwrap();
    let l = Arc::new(Login::new(dir.clone(), settings, Default::default(), Box::new(|_| {})).with_setup(s.clone()));
    l.set_player(login::Player::Missing);
    let (addr, _h) = login::serve(l.clone(), login::bind("127.0.0.1:0".parse().unwrap()).unwrap()).unwrap();
    let send = async |req: String| {
        let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
        c.write_all(req.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        let _ = c.read_to_end(&mut out).await;
        String::from_utf8_lossy(&out).into_owned()
    };
    let get = "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".to_string();
    let post = |csrf: &str, key: &str| {
        let body = format!("csrf={csrf}&key={key}&name=");
        format!("POST /soloist HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://127.0.0.1\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}", body.len())
    };
    assert!(send(post("чужой", KEY)).await.starts_with("HTTP/1.1 403"));
    assert!(send(post(l.csrf(), "short")).await.starts_with("HTTP/1.1 303"));
    assert!(send(get.clone()).await.contains("Это не похоже на ключ Soloist"));
    assert_eq!(s.stage(), Stage::Idle);
    assert!(send(post(l.csrf(), KEY)).await.starts_with("HTTP/1.1 303"));
    finish(&s).await;
    let page = send(get).await;
    assert!(page.contains("Не получилось: Архитектура не поддерживается.") && page.contains("Установить Soloist"), "{page}");
    assert!(!page.contains(KEY) && page.contains("ключ …"), "ключ на страницу не попадает");
}

#[tokio::test(flavor = "current_thread")]
async fn wrong_key_is_replaced_without_installing_again() {
    use std::os::unix::fs::PermissionsExt;
    let (s, dir) = setup("rekey", "#!/bin/sh\ntouch @DIR@/ran\n", None).await;
    let solo = dir.join("solo");
    std::fs::create_dir_all(&solo).unwrap();
    let start = solo.join("start.sh");
    std::fs::write(&start, format!("#!/bin/sh\nAPI_KEY=\"spak_old-old-old-old\"\necho \"$API_KEY\" > {}/started\nsleep 20 &\n", dir.display())).unwrap();
    let settings = serde_json::from_value(serde_json::json!({"soloist_dir": solo.display().to_string()})).unwrap();
    let l = Arc::new(Login::new(dir.clone(), settings, Default::default(), Box::new(|_| {})).with_setup(s.clone()));
    let (addr, _h) = login::serve(l.clone(), login::bind("127.0.0.1:0".parse().unwrap()).unwrap()).unwrap();
    let body = format!("csrf={}&key={KEY}", l.csrf());
    let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = "POST /soloist HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://127.0.0.1\r\nContent-Type: application/x-www-form-urlencoded";
    c.write_all(format!("{head}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    let _ = c.read_to_end(&mut Vec::new()).await;
    assert_eq!(finish(&s).await, Stage::Done);
    assert_eq!(std::fs::read_to_string(dir.join("started")).unwrap(), format!("{KEY}\n"));
    assert_eq!(std::fs::metadata(&start).unwrap().permissions().mode() & 0o777, 0o700);
    assert!(!dir.join("ran").exists() && !solo.join("start.sh.new").exists());
}

#[tokio::test(flavor = "current_thread")]
async fn removal_needs_confirmation_and_clears_what_was_ticked() {
    let (s, dir) = setup("remove", "", None).await;
    let (solo, data) = (dir.join("solo"), dir.join("data"));
    std::fs::create_dir_all(&solo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(solo.join("start.sh"), "").unwrap();
    // Как настоящий: удаляет папку, в которой лежит сам.
    std::fs::write(solo.join("uninstall.sh"), format!("set -e\nrm -rf {}\necho ok\n", solo.display())).unwrap();
    spotify_core::keys::save_creds(&data, "ID1", "SEC1").unwrap();
    let settings = serde_json::from_value(serde_json::json!({"soloist_dir": solo.display().to_string()})).unwrap();
    let l = Arc::new(Login::new(data.clone(), settings, Default::default(), Box::new(|_| {})).with_setup(s.clone()));
    let (addr, _h) = login::serve(l.clone(), login::bind("127.0.0.1:0".parse().unwrap()).unwrap()).unwrap();
    let send = async |req: String| {
        let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
        c.write_all(req.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        let _ = c.read_to_end(&mut out).await;
        String::from_utf8_lossy(&out).into_owned()
    };
    let remove = async |csrf: &str, what: &str| {
        let body = format!("csrf={csrf}&{what}");
        let r = send(format!("POST /remove HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://127.0.0.1\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}", body.len())).await;
        (r, send("GET /?step=manage HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".into()).await)
    };
    assert!(remove("чужой", "soloist=1&keys=1&sure=1").await.0.starts_with("HTTP/1.1 403"));
    assert!(remove(l.csrf(), "soloist=1&keys=1").await.1.contains("Подтвердите удаление"));
    assert!(remove(l.csrf(), "sure=1").await.1.contains("Отметьте, что удалить"));
    assert!(solo.exists());
    assert!(std::fs::read_dir(&data).unwrap().count() > 0, "без подтверждения ничего не тронуто");

    let (r, _) = remove(l.csrf(), "soloist=1&keys=1&sure=1").await;
    assert!(r.starts_with("HTTP/1.1 303") && r.contains("Location: /?step=manage\r\n"), "{r}");
    assert_eq!(finish(&s).await, Stage::Removed);
    assert!(!solo.exists() && std::fs::read_dir(&data).unwrap().count() == 0);
    // Чужая установка без своего скрипта удаления: не ломаем её и ключи не трогаем.
    std::fs::create_dir_all(&solo).unwrap();
    std::fs::write(solo.join("start.sh"), "").unwrap();
    assert!(remove(l.csrf(), "soloist=1&sure=1").await.1.contains("другим способом"));
    assert!(solo.join("start.sh").exists());
}
