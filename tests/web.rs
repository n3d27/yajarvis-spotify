//! Любимое и рекомендации на поддельном Spotify.

use spotify_core::keys::Keys;
use spotify_core::web::{self, Base};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Spotify, в котором `total` любимых треков (`None` — запрос лайков падает).
async fn spotify(total: Option<u32>) -> Base {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = head.split(' ').nth(1).unwrap_or("").to_string();
                let (code, body) = match (path.as_str(), total) {
                    ("/api/token", _) => (200, r#"{"access_token":"at","expires_in":3600}"#.to_string()),
                    ("/v1/me", _) => (200, r#"{"id":"me"}"#.to_string()),
                    (q, Some(99)) if q.contains("type=track&") && q.contains("DemoBand") => (200,r#"{"tracks":{"items":[{"uri":"spotify:track:s","name":"TestSong","artists":[{"name":"DemoBand"}]},{"uri":"spotify:track:r","name":"DemoBand","artists":[{"name":"DemoBand"}]}]}}"#.to_string()),
                    (_, Some(0)) => (200, r#"{"total":0,"items":[]}"#.to_string()),
                    (_, Some(n)) => (200, format!(r#"{{"total":{n},"items":[{{"track":{{"uri":"spotify:track:T1"}}}}]}}"#)),
                    (_, None) => (500, "{}".to_string()),
                };
                let reply = format!("HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(reply.as_bytes()).await; // Запрос мог прийти двумя частями: закрыть, не дочитав, значит оборвать и ответ.
                let _ = s.shutdown().await;
                let _ = s.read_to_end(&mut Vec::new()).await;
            });
        }
    });
    Base { accounts: at.clone(), api: at }
}

fn keys() -> Keys {
    Keys { client_id: "id".into(), client_secret: "secret".into(), refresh_token: "r".into(), ..Keys::default() }
}

fn store(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("spotify-web-{tag}-{}.json", std::process::id()))
}

/// Лог 25.12: «мои лайки» отвечали «Включил», хотя в аккаунте нет ни одного лайка.
#[tokio::test(flavor = "current_thread")]
async fn empty_liked_is_an_error_not_a_start() {
    let base = spotify(Some(0)).await;
    assert_eq!(web::liked_uri_at(&base, &keys(), &store("empty")).await, Err(web::EMPTY_LIKED.to_string()));
    let configured = Keys { liked_uri: "spotify:user:x:collection".into(), ..keys() };
    assert_eq!(web::liked_uri_at(&base, &configured, &store("empty2")).await, Err(web::EMPTY_LIKED.to_string()));
}

#[tokio::test(flavor = "current_thread")]
async fn liked_with_tracks_plays_the_collection() {
    let base = spotify(Some(3)).await;
    assert_eq!(web::liked_uri_at(&base, &keys(), &store("some")).await.unwrap(), "spotify:user:me:collection");
}

/// Не удалось узнать число лайков — это не «пусто»: включаем как раньше.
#[tokio::test(flavor = "current_thread")]
async fn liked_plays_when_the_count_is_unknown() {
    let base = spotify(None).await;
    assert_eq!(web::liked_uri_at(&base, &keys(), &store("unknown")).await.unwrap(), "spotify:user:me:collection");
}

#[tokio::test(flavor = "current_thread")]
async fn empty_liked_leaves_no_recommendations() {
    let base = spotify(Some(0)).await;
    assert_eq!(web::wave_uri_at(&base, &keys(), &store("wave")).await, Err(web::EMPTY_LIKED.to_string()));
}

/// Issue 2: токен обновляется, а сам Spotify отказывает по стране. Входить заново бесполезно.
#[tokio::test(flavor = "current_thread")]
async fn refusal_by_country_is_named() {
    for body in ["Spotify is unavailable in this country", r#"{"error":{"status":403,"message":"Spotify is unavailable in this country"}}"#] {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let (code, body) = if String::from_utf8_lossy(&buf[..n]).contains("/api/token") {
                    (200, r#"{"access_token":"at","expires_in":3600}"#)
                } else {
                    (403, body)
                };
                let reply = format!("HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(reply.as_bytes()).await; // Запрос мог прийти двумя частями: закрыть, не дочитав, значит оборвать и ответ.
                let _ = s.shutdown().await;
                let _ = s.read_to_end(&mut Vec::new()).await;
            }
        });
        let base = Base { accounts: at.clone(), api: at };
        let why = "колонка выходит в интернет из страны, где Spotify не работает";
        assert_eq!(web::me_name(&keys(), &base, &store("country")).await.unwrap_err(), why);
        assert_eq!(web::liked_uri_at(&base, &keys(), &store("country")).await.unwrap_err(), why);
        assert_eq!(web::wave_uri_at(&base, &keys(), &store("country")).await.unwrap_err(), why);
        assert_eq!(web::search_at(&base, &keys(), "кино", spotify_core::pick::Kind::Any).await.unwrap_err(), why);
        assert!(web::is_refusal(why));
    }
    assert!(!web::is_refusal("HTTP 403"));
}

#[tokio::test(flavor = "current_thread")]
async fn strict_search() {
    let base = spotify(Some(99)).await;
    let k = keys();
    let find = |q| web::search_at(&base, &k, q, spotify_core::pick::Kind::Any);
    assert_eq!(
        find("DemoBand — DemoBand").await.unwrap().unwrap().uri,
        "spotify:track:r"
    );
    assert!(find("DemoBand — Нет такой").await.unwrap().is_none());
    assert!(find("Пример — Нет такой").await.unwrap().is_none());
}
