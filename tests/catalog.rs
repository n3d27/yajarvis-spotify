use serde_json::json;
use spotify_core::{
    catalog::Catalog,
    keys::Keys,
    soloist::{SpotState, parse_now},
    web::Base,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn server() -> Base {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut c, _)) = l.accept().await {
            let mut b = [0; 4096];
            let n = c.read(&mut b).await.unwrap();
            let req = String::from_utf8_lossy(&b[..n]);
            let q = req.split_whitespace().nth(1).unwrap();
            let album = json!({"name":"Example","uri":"spotify:album:AA","artists":[{"name":"Sample"}],"release_date":"2004-01-02","album_type":"album","total_tracks":3,"tracks":{"items":[{"name":"First"},{"name":"Second"}],"total":3,"next":"more"}});
            let r = if q == "/api/token" {
                json!({"access_token":"sample","expires_in":3600})
            } else if q == "/v1/albums/AA" {
                album
            } else if q.starts_with("/v1/albums/AA/tracks?limit=10&offset=2") {
                json!({"total":3,"items":[{"name":"Third"}]})
            } else if q.contains("type=album") {
                json!({"albums":{"items":[album]}})
            } else if q.contains("type=artist") {
                json!({"artists":{"items":[{"name":"Same","uri":"spotify:artist:B"},{"name":"Same","uri":"spotify:artist:C"}]}})
            } else if q.contains("type=track") {
                json!({"tracks":{"items":[{"name":"Right","artists":[{"uri":"spotify:artist:A"}]},{"name":"Wrong","artists":[{"uri":"spotify:artist:B"}]}]}})
            } else if q == "/v1/artists/A" {
                json!({"genres":["EBM"]})
            } else if q.starts_with("/v1/artists/A/albums?") {
                json!({"total":2,"items":[album,{"name":"Other","album_type":"single"}]})
            } else {
                panic!("{q}")
            };
            let body = r.to_string();
            let _ = c
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await;
            let _ = c.shutdown().await;
            let _ = c.read_to_end(&mut Vec::new()).await;
        }
    });
    Base {
        accounts: at.clone(),
        api: at,
    }
}
#[tokio::test(flavor = "current_thread")]
async fn catalog_read_only() {
    let base = server().await;
    let keys = Keys {
        client_id: "sample".into(),
        client_secret: "sample".into(),
        ..Default::default()
    };
    let api = Catalog {
        keys: &keys,
        base: &base,
    };
    let sp = SpotState {
        album_uri: "spotify:album:AA".into(),
        artist_uri: "spotify:artist:A".into(),
        primary_artist: "Sample".into(),
        artists: "Sample".into(),
        title: "First".into(),
        status: "playing".into(),
        dur_ms: 283000,
        ..Default::default()
    };
    let current = api.info(&json!({"action":"current"}), Some(&sp)).await.unwrap();
    assert!(current.contains("2004") && current.contains("4:43"));
    let list = api.info(&json!({"action":"tracks"}), Some(&sp)).await.unwrap();
    assert!(list.contains("1. First. 2. Second. 3. Third."));
    assert_eq!(
        api.album("Sample", "Example", None).await.unwrap()["uri"],
        "spotify:album:AA"
    );
    assert!(api.album("Wrong", "Example", None).await.is_err());
    assert!(
        api.info(&json!({"action":"releases","artist":"Same"}), None)
            .await
            .is_err()
    );
    let artist = api.info(&json!({"action":"artist"}), Some(&sp)).await.unwrap();
    assert!(artist.contains("EBM") && artist.contains("год неизвестен"));
    let songs = api.info(&json!({"action":"songs"}), Some(&sp)).await.unwrap();
    assert!(songs.contains("Right") && !songs.contains("Wrong"));
    assert!(api.info(&json!({"action":"play"}), Some(&sp)).await.is_err());
}
#[test]
fn album_metadata() {
    let v = json!({"status":"playing","item":{"uri":"spotify:track:T","decorations":{"identity":{"name":"First"},"parent":{"entity":{"uri":"spotify:album:AA","decorations":{"identity":{"name":"Example"}}}},"creators":[{"entity":{"uri":"spotify:artist:A","decorations":{"identity":{"name":"Sample"}}}}]}}});
    let p = parse_now(&v.to_string()).unwrap();
    assert_eq!(p.primary_artist, "Sample");
    assert_eq!(p.album_uri, "spotify:album:AA");
    assert_eq!(spotify_core::music::track(&p)["Album"], "Example");
}
