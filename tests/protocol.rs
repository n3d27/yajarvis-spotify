use jarvis_plugin_sdk::{json, process::{read_frame, write_frame}};
use std::process::Stdio;
use tokio::process::Command;

#[tokio::test(flavor = "current_thread")]
async fn init_then_command_then_shutdown() {
    let dir = std::env::temp_dir().join(format!("spotify-plugin-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_spotify-plugin"))
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();

    write_frame(&mut stdin, &json!({"method":"init","params":{"api":1,"info":{},"settings":{"login_page":false}}})).await.unwrap();
    let reply = read_frame(&mut stdout).await.unwrap();
    assert_eq!(reply["result"]["api"], 1);
    assert_eq!(reply["result"]["tools"], json!([]));

    write_frame(&mut stdin, &json!({"method":"command","params":"привет"})).await.unwrap();
    assert_eq!(read_frame(&mut stdout).await.unwrap(), json!({"result":null}));

    write_frame(&mut stdin, &json!({"method":"shutdown","params":null})).await.unwrap();
    let status = child.wait().await.unwrap();
    assert!(status.success());
    let _ = std::fs::remove_dir_all(&dir);
}

mod harness {
    use super::*;
    use jarvis_plugin_sdk::Value;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    pub struct Plug {
        pub root: PathBuf,
        pub solo: PathBuf,
        child: tokio::process::Child,
        stdin: tokio::process::ChildStdin,
        stdout: tokio::process::ChildStdout,
        pub tools: Value,
    }

    /// Заглушка Soloist: control.sh пишет аргументы в `log`, `soloist ctl … now --json` печатает `now.json`.
    fn stub(solo: &Path) {
        std::fs::create_dir_all(solo.join("scripts")).unwrap();
        std::fs::create_dir_all(solo.join("bin")).unwrap();
        let dir = solo.display();
        std::fs::write(solo.join("now.json"), "{}").unwrap();
        std::fs::write(
            solo.join("scripts/control.sh"),
            format!(
                "echo \"$*\" >> '{dir}/log'\n\
                 case \"$1\" in\n\
                 pause) [ -f '{dir}/paused.json' ] && cp '{dir}/paused.json' '{dir}/now.json';;\n\
                 play) [ -f '{dir}/playing.json' ] && cp '{dir}/playing.json' '{dir}/now.json';;\n\
                 esac\nexit 0\n"
            ),
        )
        .unwrap();
        // `soloist ctl -w <addr> <команда> …`: `now` читает now.json, остальное пишется в журнал.
        std::fs::write(
            solo.join("bin/soloist"),
            format!("#!/bin/sh\nshift 3\nif [ \"$1\" = now ]; then cat '{dir}/now.json'; elif [ \"$1\" = queue ]; then cat '{dir}/queue.json' 2>/dev/null || true; else echo \"ctl $*\" >> '{dir}/log'; fi\n"),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(solo.join("bin/soloist"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    pub async fn start(tag: &str, soloist_dir: Option<&str>) -> Plug {
        start_with(tag, soloist_dir, json!({})).await
    }

    /// `extra` дополняет настройки.
    pub async fn start_with(tag: &str, soloist_dir: Option<&str>, extra: Value) -> Plug {
        start_env(tag, soloist_dir, extra, &[]).await
    }

    pub async fn start_env(tag: &str, soloist_dir: Option<&str>, extra: Value, env: &[(&str, String)]) -> Plug {
        let root = std::env::temp_dir().join(format!("spotify-plugin-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("plugins/spotify/data");
        std::fs::create_dir_all(&data).unwrap();
        let solo = root.join("solo");
        stub(&solo);
        let sdir = soloist_dir.map(str::to_string).unwrap_or_else(|| solo.display().to_string());
        let mut child = Command::new(env!("CARGO_BIN_EXE_spotify-plugin"))
            .current_dir(&data)
            .envs(env.iter().map(|(k, v)| (*k, v.as_str())))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut settings = json!({"soloist_dir": sdir, "login_page": false, "liked_uri": "spotify:user:fake:collection"});
        for (k, v) in extra.as_object().unwrap() {
            settings[k] = v.clone();
        }
        write_frame(&mut stdin, &json!({"method":"init","params":{"api":1,"info":{},"settings":settings}})).await.unwrap();
        let reply = read_frame(&mut stdout).await.unwrap();
        let tools = reply["result"]["tools"].clone();
        Plug { root, solo, child, stdin, stdout, tools }
    }

    impl Plug {
        pub async fn call(&mut self, method: &str, params: Value) -> Value {
            write_frame(&mut self.stdin, &json!({"method":method,"params":params})).await.unwrap();
            read_frame(&mut self.stdout).await.unwrap()["result"].clone()
        }
        pub async fn music(&mut self, op: &str, args: Value) -> Value {
            self.call("music", json!({"op":op,"args":args})).await
        }
        pub async fn volume(&mut self, v: f64) {
            assert_eq!(self.call("volume", json!({"v":v})).await, json!(null));
        }
        /// Soloist играет трек из фикстуры; пауза и play в control.sh переключают его состояние.
        pub fn playing(&self) {
            let paused = include_str!("fixtures/now_playing.json");
            let playing = paused.replacen("\"status\":\"paused\"", "\"status\":\"playing\"", 1);
            std::fs::write(self.solo.join("now.json"), &playing).unwrap();
            std::fs::write(self.solo.join("playing.json"), &playing).unwrap();
            std::fs::write(self.solo.join("paused.json"), paused).unwrap();
        }
        pub fn log(&self) -> Vec<String> {
            std::fs::read_to_string(self.solo.join("log")).unwrap_or_default().lines().map(String::from).collect()
        }
        pub async fn wait_log(&self, n: usize) -> Vec<String> {
            let t = Instant::now();
            while self.log().len() < n && t.elapsed().as_secs() < 5 {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            self.log()
        }
        pub async fn finish(mut self) {
            write_frame(&mut self.stdin, &json!({"method":"shutdown","params":null})).await.unwrap();
            let _ = self.child.wait().await;
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

use std::time::Duration;

const NO_KEYS: &str = "Spotify не ответил: нет ключей.";
const SOLOIST_DOWN: &str = "Spotify не отвечает: Soloist не запущен или не установлен.";
const LOGGED_OUT: &str = "Spotify на колонке не в сети: откройте Spotify на телефоне и выберите эту колонку в списке устройств — один раз, дальше колонка войдёт сама.";
const LIKED: &str = "spotify:user:fake:collection";

async fn ms(n: u64) {
    tokio::time::sleep(Duration::from_millis(n)).await;
}

#[tokio::test(flavor = "current_thread")]
async fn no_tools_any_more() {
    let p = harness::start("tools", None).await;
    assert_eq!(p.tools, json!([]));
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn command_unknown_is_null_fast() {
    let mut p = harness::start("cmdnull", None).await;
    let t = std::time::Instant::now();
    assert_eq!(p.call("command", json!("какая погода")).await, json!(null));
    assert_eq!(p.call("command", json!("включи кино")).await, json!(null));
    assert!(t.elapsed().as_millis() < 300, "{:?}", t.elapsed());
    // «Лайк» спрашивает Soloist, играет ли он, но укладывается в срок ядра на `command` (2 с).
    let t = std::time::Instant::now();
    assert_eq!(p.call("command", json!("лайк")).await, json!(null));
    assert!(t.elapsed().as_millis() < 1600, "{:?}", t.elapsed());
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn shuffle_phrase_only_while_spotify_plays() {
    let mut p = harness::start("shuffle", None).await;
    assert_eq!(p.call("command", json!("перемешай")).await, json!(null));
    p.playing();
    assert_eq!(p.call("command", json!("перемешай")).await, json!({"handled": true, "answer": "Перемешал."}));
    assert_eq!(p.wait_log(1).await, ["shuffle on"]);
    // Ядро переключилось на другой источник: «перемешай» уже не наше.
    p.music("stop", json!(null)).await;
    assert_eq!(p.call("command", json!("по порядку")).await, json!(null));
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn service_phrase_answers_at_once_with_state() {
    let mut p = harness::start("cmdliked", None).await;
    let t = std::time::Instant::now();
    let r = p.call("command", json!("включи мое любимое в спотифай")).await;
    assert!(t.elapsed().as_millis() < 1500);
    assert_eq!(r["handled"], true);
    assert_eq!(r["answer"], "Включаю любимое в Spotify.");
    assert_eq!(r["state"]["playing"], true);
    assert_eq!(r["state"]["active"], true);
    assert_eq!(p.wait_log(2).await, ["shuffle off", format!("play {LIKED}").as_str()]);
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn service_phrase_without_keys_says_so() {
    let mut p = harness::start("cmdnokeys", None).await;
    let r = p.call("command", json!("включи кино в спотифае")).await;
    assert_eq!(r, json!({"handled": true, "answer": NO_KEYS}));
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn play_liked_turns_shuffle_off_and_returns_track() {
    let mut p = harness::start("liked", None).await;
    let r = p.music("play_liked", json!({"shuffle": false, "queue": false})).await;
    assert_eq!(r["value"]["ID"], LIKED);
    assert_eq!(r["value"]["Title"], "Любимое");
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(p.log(), ["shuffle off", format!("play {LIKED}").as_str()]);
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn play_liked_shuffle_turns_shuffle_on() {
    let mut p = harness::start("likedsh", None).await;
    p.music("play_liked", json!({"shuffle": true})).await;
    assert_eq!(p.log(), ["shuffle on", format!("play {LIKED}").as_str()]);
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn play_without_keys_is_an_error() {
    let mut p = harness::start("nokeys", None).await;
    let r = p.music("play", json!({"query": "что угодно"})).await;
    assert_eq!(r["error"], NO_KEYS);
    assert!(r["state"].is_object());
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn transport_ops_reach_soloist() {
    let mut p = harness::start("transport", None).await;
    p.playing();
    assert_eq!(p.music("prev", json!(null)).await["value"], true);
    assert_eq!(p.music("next", json!(null)).await["value"], true);
    assert_eq!(p.music("pause", json!(null)).await["value"], true);
    assert_eq!(p.music("resume", json!(null)).await["value"], true);
    p.music("repeat", json!({"on": true})).await;
    p.music("repeat", json!({"on": false})).await;
    // Фикстура стоит на 62.762 с.
    p.music("seek", json!({"delta": 10})).await;
    p.music("seek", json!({"abs": 5})).await;
    assert_eq!(p.wait_log(8).await, ["prev", "next", "pause", "play", "repeat track", "repeat off", "ctl seek 72762", "ctl seek 5000"]);
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn state_and_snapshot_read_now() {
    let mut p = harness::start("state", None).await;
    std::fs::write(p.solo.join("now.json"), include_str!("fixtures/now_playing.json")).unwrap();
    let st = p.music("state", json!(null)).await["state"].clone();
    assert_eq!(st["active"], true);
    assert_eq!(st["paused"], true);
    assert_eq!(st["playing"], false);
    assert_eq!(st["cur"]["Title"], "ONLY POSITIVE");
    assert_eq!(st["cur"]["Author"], "Endspiel, TumaniYO");
    let snap = p.music("snapshot", json!(null)).await["value"].clone();
    assert_eq!(snap["source"], "spotify");
    assert_eq!(snap["track"]["Title"], "ONLY POSITIVE");
    assert_eq!(snap["cover"], "https://i.scdn.co/image/large");
    assert_eq!(snap["error"], "");
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn soloist_down_is_inactive_with_error_in_snapshot() {
    let mut p = harness::start("down", Some("/nonexistent")).await;
    let t = std::time::Instant::now();
    assert_eq!(p.music("state", json!(null)).await["state"]["active"], false);
    assert_eq!(p.music("snapshot", json!(null)).await["value"]["error"], SOLOIST_DOWN);
    assert_eq!(p.music("pause", json!(null)).await["error"], SOLOIST_DOWN);
    assert!(t.elapsed().as_secs() < 9);
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn stop_pauses_and_goes_inactive_until_next_play() {
    let mut p = harness::start("stop", None).await;
    p.playing();
    let r = p.music("stop", json!(null)).await;
    assert_eq!(r["value"], true);
    assert_eq!((r["state"]["active"].clone(), r["state"]["playing"].clone()), (json!(true), json!(false)));
    let st = p.music("state", json!(null)).await["state"].clone();
    assert_eq!((st["active"].clone(), st["paused"].clone()), (json!(true), json!(true)), "{st}");
    assert_eq!(p.wait_log(1).await, ["pause"]);
    p.music("resume", json!(null)).await;
    assert_eq!(p.music("state", json!(null)).await["state"]["active"], true);
    p.finish().await;
}

/// Ядро остановило Spotify (например, позвали Алису), а потом Soloist заиграл в обход Джарвиса:
/// мост Алисы, телефон. Плагин снова сообщает, что Spotify играет.
#[tokio::test(flavor = "current_thread")]
async fn stopped_spotify_is_active_again_when_soloist_plays() {
    let mut p = harness::start("stopagain", None).await;
    p.playing();
    p.music("stop", json!(null)).await;
    assert_eq!(p.wait_log(1).await, ["pause"]);
    p.playing();
    let t = std::time::Instant::now();
    let mut s = json!(null);
    while t.elapsed().as_secs() < 8 {
        s = p.music("state", json!(null)).await["state"].clone();
        if s["playing"] == true {
            break;
        }
        ms(200).await;
    }
    assert_eq!(s["active"], true, "{s}");
    assert_eq!(s["playing"], true, "{s}");
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn unknown_op_is_reported_so_core_falls_back() {
    let mut p = harness::start("unknown", None).await;
    let r = p.music("propose", json!({"query": "x"})).await;
    assert!(r["error"].as_str().unwrap().contains("неизвестная команда"), "{r}");
    p.finish().await;
}

/// Ядро 0.11 на время разговора само шлёт `pause` и ждёт в ответе паузу с тем же треком.
#[tokio::test(flavor = "current_thread")]
async fn voice_pause_of_the_core_is_acknowledged_at_once() {
    let mut p = harness::start("voicepause", None).await;
    p.playing();
    let before = p.music("state", json!(null)).await["state"].clone();
    let st = p.music("pause", json!(null)).await["state"].clone();
    assert_eq!((st["active"].clone(), st["paused"].clone(), st["playing"].clone()), (json!(true), json!(true), json!(false)), "{st}");
    assert_eq!(st["cur"]["ID"], before["cur"]["ID"]);
    p.music("resume", json!(null)).await;
    assert_eq!(p.wait_log(2).await, ["pause", "play"]);
    p.finish().await;
}

/// «Джарвис, следующий»: ядро поставило паузу под разговор, а после `next` само музыку не вернёт.
#[tokio::test(flavor = "current_thread")]
async fn next_and_prev_from_pause_start_playing() {
    for op in ["next", "prev", "related"] {
        let mut p = harness::start(&format!("skip{op}"), None).await;
        p.playing();
        p.music("state", json!(null)).await;
        p.music("pause", json!(null)).await;
        let r = p.music(op, json!(null)).await;
        assert_eq!((r["state"]["playing"].clone(), r["state"]["paused"].clone()), (json!(true), json!(false)), "{op}: {r}");
        let sent = if op == "related" { "next" } else { op };
        assert_eq!(p.wait_log(3).await, ["pause", sent, "play"], "{op}");
        p.finish().await;
    }
}

/// Пока музыка играет, лишнего «играй» нет: Soloist не дёргаем.
#[tokio::test(flavor = "current_thread")]
async fn next_while_playing_sends_only_next() {
    let mut p = harness::start("skipplaying", None).await;
    p.playing();
    p.music("state", json!(null)).await;
    p.music("next", json!(null)).await;
    assert_eq!(p.wait_log(1).await, ["next"]);
    ms(300).await;
    assert_eq!(p.log(), ["next"]);
    p.finish().await;
}

/// Паузу под разговор ставит ядро: громкость сама по себе Soloist не останавливает.
#[tokio::test(flavor = "current_thread")]
async fn volume_never_pauses_soloist() {
    let mut p = harness::start("volnopause", None).await;
    p.playing();
    p.music("state", json!(null)).await;
    for v in [0.475, 0.1045, 0.475] {
        p.volume(v).await;
    }
    ms(300).await;
    assert!(p.log().is_empty(), "{:?}", p.log());
    p.finish().await;
}

/// Файлы ретранслятора: с ними плагин считает, что звук Soloist идёт через него.
fn relay_env(tag: &str) -> Vec<(&'static str, String)> {
    let dir = std::env::temp_dir().join(format!("spotify-duck-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    vec![("JARVIS_SPOTIFY_CAPTURE", "sleep 30".into()), ("JARVIS_SPOTIFY_APLAY", "cat".into())]
}

/// Ядро услышало «Джарвис»: приглушило музыку и просит паузу. Динамик через плагин не занят,
/// поэтому паузу отклоняем: музыка остаётся тихо играть, как YouTube.
#[tokio::test(flavor = "current_thread")]
async fn relay_declines_voice_pause_after_duck() {
    let mut p = harness::start_env("duckfirst", None, json!({}), &relay_env("a")).await;
    p.playing();
    p.music("state", json!(null)).await;
    p.volume(0.475).await;
    p.volume(0.1045).await;
    let r = p.music("pause", json!(null)).await;
    assert!(r["error"].as_str().is_some_and(|e| !e.is_empty()), "{r}");
    assert_eq!(r["state"]["playing"], true, "{r}");
    ms(500).await;
    assert!(p.log().is_empty(), "{:?}", p.log());
    p.finish().await;
}

/// То же, но `pause` обогнала приглушение: пока неясно, просим подождать, потом отклоняем.
#[tokio::test(flavor = "current_thread")]
async fn relay_declines_voice_pause_when_duck_comes_second() {
    let mut p = harness::start_env("ducksecond", None, json!({}), &relay_env("b")).await;
    p.playing();
    p.music("state", json!(null)).await;
    p.volume(0.475).await;
    let r = p.music("pause", json!(null)).await;
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!((r["state"]["paused"].clone(), r["state"]["pcm_released"].clone()), (json!(true), json!(false)), "{r}");
    p.volume(0.1045).await;
    let st = p.music("state", json!(null)).await;
    assert!(st["error"].as_str().is_some_and(|e| !e.is_empty()), "{st}");
    assert_eq!(st["state"]["playing"], true, "{st}");
    let st = p.music("state", json!(null)).await;
    assert!(st.get("error").is_none(), "отказ сообщаем один раз: {st}");
    ms(500).await;
    assert!(p.log().is_empty(), "{:?}", p.log());
    p.finish().await;
}

/// Пауза из панели или быстрой командой: приглушения нет, Soloist останавливается.
#[tokio::test(flavor = "current_thread")]
async fn relay_real_pause_stops_soloist() {
    let mut p = harness::start_env("realpause", None, json!({}), &relay_env("c")).await;
    p.playing();
    p.music("state", json!(null)).await;
    p.volume(0.475).await;
    p.music("pause", json!(null)).await;
    assert_eq!(p.wait_log(1).await, ["pause"]);
    let st = p.music("state", json!(null)).await;
    assert_eq!((st["state"]["paused"].clone(), st["state"]["pcm_released"].clone()), (json!(true), json!(null)), "{st}");
    p.finish().await;
}

/// «Джарвис, пауза»: музыка уже приглушена давно, это просьба человека.
#[tokio::test(flavor = "current_thread")]
async fn relay_pause_asked_during_talk_stops_soloist() {
    let mut p = harness::start_env("talkpause", None, json!({}), &relay_env("d")).await;
    p.playing();
    p.music("state", json!(null)).await;
    p.volume(0.475).await;
    p.volume(0.1045).await;
    ms(1100).await;
    let r = p.music("pause", json!(null)).await;
    assert_eq!(r["state"]["paused"], true, "{r}");
    assert_eq!(p.wait_log(1).await, ["pause"]);
    p.finish().await;
}

/// Нажали паузу и сразу «продолжить»: отложенная пауза не должна сработать следом.
#[tokio::test(flavor = "current_thread")]
async fn relay_resume_cancels_pending_pause() {
    let mut p = harness::start_env("pauseresume", None, json!({}), &relay_env("e")).await;
    p.playing();
    p.music("state", json!(null)).await;
    p.volume(0.475).await;
    p.music("pause", json!(null)).await;
    p.music("resume", json!(null)).await;
    ms(600).await;
    assert_ne!(p.log().last().map(String::as_str), Some("pause"), "{:?}", p.log());
    p.finish().await;
}

/// «Плеер» панели: без входа медиатека открывается с подсказкой, а не с «неизвестной командой».
#[tokio::test(flavor = "current_thread")]
async fn library_without_login_explains_what_to_do() {
    let mut p = harness::start("libnologin", None).await;
    let r = p.music("library", json!({"refresh": false})).await;
    assert!(r.get("error").is_none(), "{r}");
    assert!(r["value"]["error"].as_str().unwrap().contains("Войти в Spotify"), "{r}");
    assert_eq!(p.music("suggest", json!({"query": "ки"})).await["value"]["suggestions"], json!([]));
    p.finish().await;
}

/// Панель включает и ставит в очередь по ссылке, а не словами: поиск тут не нужен.
#[tokio::test(flavor = "current_thread")]
async fn panel_plays_albums_playlists_and_queues_by_uri() {
    let mut p = harness::start("byuri", None).await;
    p.playing();
    let r = p.music("enqueue", json!({"id": "spotify:track:abc", "query": "spotify:track:abc", "title": "Песня"})).await;
    assert_eq!(r["value"]["Title"], "Песня", "{r}");
    assert_eq!(p.wait_log(1).await, ["ctl add-to-queue spotify:track:abc"]);
    p.music("play_album", json!({"id": "spotify:album:xyz", "shuffle": false})).await;
    p.music("play_playlist", json!({"id": "liked", "shuffle": false})).await;
    let log = p.wait_log(5).await;
    assert!(log.contains(&"play spotify:album:xyz".to_string()) && log.iter().any(|l| l.starts_with("play spotify:user:")), "{log:?}");
    p.finish().await;
}

/// «Дальше» в «Плеере»: очередь Soloist.
#[tokio::test(flavor = "current_thread")]
async fn snapshot_lists_upcoming_tracks() {
    let mut p = harness::start("upcoming", None).await;
    p.playing();
    let item = |id: &str, name: &str| json!({"uid": id, "source": "queue", "item": {"uri": format!("spotify:track:{id}"), "decorations": {"identity": {"name": name}}}});
    std::fs::write(p.solo.join("queue.json"), json!({"type": "queue_changed", "upcoming": [item("a", "Первый"), item("b", "Второй")]}).to_string()).unwrap();
    p.music("snapshot", json!(null)).await;
    ms(400).await;
    let v = p.music("snapshot", json!(null)).await["value"].clone();
    let titles: Vec<_> = v["next"].as_array().unwrap().iter().map(|t| t["Title"].clone()).collect();
    assert_eq!(titles, ["Первый", "Второй"], "{v}");
    p.finish().await;
}

/// Сразу после запуска трека Soloist бывает занят и на `now` отвечает пусто. Ядро 0.10.39 снимает
/// источник с активных по первому же `active:false` и обратно уже не подхватывает, поэтому
/// короткий сбой опроса — не остановка: плагин держит последнее известное состояние.
#[tokio::test(flavor = "current_thread")]
async fn soloist_glitch_right_after_play_keeps_spotify_active() {
    let mut p = harness::start("glitch", None).await;
    p.playing();
    assert_eq!(p.music("state", json!(null)).await["state"]["active"], true);
    std::fs::write(p.solo.join("now.json"), "{}").unwrap();
    ms(1200).await;
    for _ in 0..3 {
        let st = p.music("state", json!(null)).await["state"].clone();
        assert_eq!((st["active"].clone(), st["playing"].clone()), (json!(true), json!(true)), "{st}");
        ms(400).await;
    }
    p.finish().await;
}

/// Кнопка «назад» в плеере: сразу после `prev` Soloist отвечает пусто. Очередь команд не должна
/// затирать этим состояние, иначе ядро снимет Spotify с активных.
#[tokio::test(flavor = "current_thread")]
async fn empty_soloist_answer_after_prev_keeps_spotify_active() {
    let mut p = harness::start("prevglitch", None).await;
    p.playing();
    assert_eq!(p.music("state", json!(null)).await["state"]["active"], true);
    std::fs::write(p.solo.join("now.json"), "{}").unwrap();
    assert_eq!(p.music("prev", json!(null)).await["value"], true);
    assert_eq!(p.wait_log(1).await, ["prev"]);
    ms(600).await;
    for _ in 0..3 {
        let st = p.music("state", json!(null)).await["state"].clone();
        assert_eq!(st["active"], true, "{st}");
        ms(400).await;
    }
    p.finish().await;
}

/// Голосовое «следующий» ядро шлёт как `related`. Пока Spotify играет, это следующий трек
/// в том же плейлисте, а не «Рекомендации».
#[tokio::test(flavor = "current_thread")]
async fn related_while_playing_is_next_track() {
    let mut p = harness::start("relatednext", None).await;
    p.playing();
    assert_eq!(p.music("state", json!(null)).await["state"]["active"], true);
    let r = p.music("related", json!({"expected": ""})).await;
    assert_eq!(r["value"], "Включил следующий трек.", "{r}");
    assert_eq!(p.wait_log(1).await, ["next"]);
    p.finish().await;
}

/// Заглушка вышедшего из Spotify Soloist: `Error: not logged in`, код 3.
fn logged_out(solo: &std::path::Path) {
    std::fs::write(solo.join("bin/soloist"), "#!/bin/sh\necho 'Error: not logged in' >&2\nexit 3\n").unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn logged_out_soloist_is_reported_not_played() {
    let mut p = harness::start("loggedout", None).await;
    logged_out(&p.solo);
    assert_eq!(p.music("play_liked", json!({"shuffle": false})).await["error"], LOGGED_OUT);
    assert_eq!(p.music("pause", json!(null)).await["error"], LOGGED_OUT);
    assert_eq!(p.music("snapshot", json!(null)).await["value"]["error"], LOGGED_OUT);
    let r = p.call("command", json!("включи мое любимое в спотифай")).await;
    assert_eq!(r, json!({"handled": true, "answer": LOGGED_OUT}));
    ms(300).await;
    assert!(p.log().is_empty(), "{:?}", p.log());
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn logged_out_names_the_device_from_settings() {
    let mut p = harness::start("loggedoutname", None).await;
    logged_out(&p.solo);
    std::fs::create_dir_all(p.solo.join("data")).unwrap();
    std::fs::write(p.solo.join("data/settings"), "{\"device_name\":\"Кухня\"}").unwrap();
    let r = p.music("play_liked", json!({"shuffle": false})).await;
    assert!(r["error"].as_str().unwrap().contains("выберите устройство «Кухня» — один раз"), "{r}");
    p.finish().await;
}

#[test]
fn settings_json_is_valid_manifest() {
    let m: serde_json::Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
    for (k, v) in [("id", "spotify"), ("name", "Spotify"), ("kind", "rust"), ("arch", "arm64"), ("category", "media"),
        ("icon", "music"), ("main", "spotify-plugin"), ("min_core", "0.11.0"), ("homepage", "https://github.com/n3d27/yajarvis-spotify")] {
        assert_eq!(m[k], v, "{k}");
    }
    assert_eq!(m["api"], 1);
    assert_eq!(m["provides"], serde_json::json!(["music", "commands"]));
    // Вход и ключи — кнопками карточки; отдельная страница входа по желанию.
    let keys: Vec<&str> = m["settings"].as_array().unwrap().iter().map(|s| s["key"].as_str().unwrap()).collect();
    assert_eq!(keys, ["login_page"]);
    assert_eq!(m["settings"][0]["type"], "bool");
    assert_eq!(m["settings"][0]["default"], false);
    let actions: Vec<&str> = m["actions"].as_array().unwrap().iter().map(|a| a["id"].as_str().unwrap()).collect();
    assert_eq!(actions, ["login", "status", "logout"]);
    assert_eq!(m["version"], "0.3.4");
    let d = m["description"].as_str().unwrap();
    assert!(!d.contains("8899"), "{d}");
    assert!(d.chars().count() < 260, "описание длинное: {}", d.chars().count());
}

/// Soloist, который отвечает через `secs` секунд: и `ctl now`, и control.sh.
fn slow(solo: &std::path::Path, secs: u32) {
    let dir = solo.display();
    std::fs::write(solo.join("bin/soloist"), format!("#!/bin/sh\nsleep {secs}\nshift 3\n[ \"$1\" = now ] && cat '{dir}/now.json'\n")).unwrap();
    std::fs::write(solo.join("scripts/control.sh"), format!("sleep {secs}\necho \"$*\" >> '{dir}/log'\n")).unwrap();
}

/// Ядро убивает плагин без перезапуска, если тот хоть раз не ответил в срок
/// (`state` — 3 с, транспорт — 10 с). Медленный Soloist не должен задерживать ответы.
#[tokio::test(flavor = "current_thread")]
async fn slow_soloist_never_delays_answers() {
    let mut p = harness::start_with("slow", None, json!({})).await;
    p.playing();
    // Кэш прогрет, пока Soloist быстрый.
    p.music("state", json!(null)).await;
    slow(&p.solo, 6);
    for (op, limit) in [("state", 300), ("snapshot", 300), ("pause", 300), ("resume", 300), ("next", 300), ("stop", 300)] {
        let t = std::time::Instant::now();
        let r = p.music(op, json!(null)).await;
        assert!(t.elapsed().as_millis() < limit, "{op}: {} мс, {r}", t.elapsed().as_millis());
        assert!(r.get("state").is_some() || r.get("value").is_some(), "{op}: {r}");
    }
    let t = std::time::Instant::now();
    p.volume(0.18).await;
    p.volume(0.95).await;
    assert!(t.elapsed().as_millis() < 300);
    p.finish().await;
}

/// Звук Soloist через плагин: `volume` ядра задаёт громкость, как у YouTube.
#[tokio::test(flavor = "current_thread")]
async fn relay_applies_core_volume() {
    use std::io::Write;
    let dir = std::env::temp_dir().join(format!("spotify-relay-proto-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fifo = dir.join("in.pcm");
    assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
    let out = dir.join("out.pcm");
    let script = dir.join("aplay.sh");
    std::fs::write(&script, format!("#!/bin/sh\ncat >> '{}'\n", out.display())).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let capture = dir.join("arecord.sh");
    std::fs::write(&capture, format!("#!/bin/sh\nexec cat '{}'\n", fifo.display())).unwrap();
    std::fs::set_permissions(&capture, std::fs::Permissions::from_mode(0o755)).unwrap();
    let env = [("JARVIS_SPOTIFY_CAPTURE", capture.display().to_string()), ("JARVIS_SPOTIFY_APLAY", script.display().to_string())];
    let mut p = harness::start_env("relay", None, json!({}), &env).await;
    p.playing();
    p.volume(0.18).await;
    let f2 = fifo.clone();
    tokio::task::spawn_blocking(move || {
        let mut f = std::fs::OpenOptions::new().write(true).open(&f2).unwrap();
        f.write_all(&[0x10, 0x27, 0x10, 0x27]).unwrap(); // 10000, 10000
    })
    .await
    .unwrap();
    let t = std::time::Instant::now();
    while std::fs::read(&out).unwrap_or_default().len() < 4 && t.elapsed().as_secs() < 5 {
        ms(30).await;
    }
    assert_eq!(std::fs::read(&out).unwrap(), [0x08, 0x07, 0x08, 0x07]); // 1800 = 10000 * 0.18
    ms(300).await;
    assert!(p.log().is_empty(), "паузы быть не должно: {:?}", p.log());
    p.finish().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// control.sh с кодом `code` на `play`; прочие команды проходят.
fn play_exits(solo: &std::path::Path, code: u32) {
    let dir = solo.display();
    std::fs::write(
        solo.join("scripts/control.sh"),
        format!("echo \"$*\" >> '{dir}/log'\n[ \"$1\" = play ] && exit {code}\nexit 0\n"),
    )
    .unwrap();
}

/// Soloist завис и не ответил на `play` вовремя (код 124), но команду принял и включит позже.
/// Ядро не должно услышать «не получилось» и потерять Spotify из виду.
#[tokio::test(flavor = "current_thread")]
async fn play_late_soloist_is_still_starting() {
    let mut p = harness::start("lateplay", None).await;
    play_exits(&p.solo, 124);
    let r = p.music("play_liked", json!({"shuffle": false})).await;
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(r["value"]["ID"], LIKED);
    assert_eq!(r["state"]["playing"], true, "{r}");
    assert_eq!(r["state"]["active"], true, "{r}");
    let s = p.music("state", json!(null)).await;
    assert_eq!(s["state"]["playing"], true, "{s}");
    p.finish().await;
}

/// Настоящий сбой `play` (не таймаут Soloist) — по-прежнему ошибка.
#[tokio::test(flavor = "current_thread")]
async fn play_failure_is_still_an_error() {
    let mut p = harness::start("failplay", None).await;
    play_exits(&p.solo, 1);
    let r = p.music("play_liked", json!({"shuffle": false})).await;
    assert!(r["error"].as_str().is_some_and(|e| e.contains("не удалась")), "{r}");
    p.finish().await;
}

/// Модель присылает «моё любимое» запросом поиска, а не `play_liked`.
#[tokio::test(flavor = "current_thread")]
async fn play_query_for_liked_plays_liked_songs() {
    let mut p = harness::start("likedq", None).await;
    let r = p.music("play", json!({"query": "моё любимое"})).await;
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(r["value"]["ID"], LIKED);
    assert_eq!(p.log(), ["shuffle off", format!("play {LIKED}").as_str()]);
    p.finish().await;
}

/// Soloist играет, а ядро за Spotify не следит (не спрашивает `state`): «дальше» плагин берёт
/// на себя, выполняет и сообщает ядру, что играет Spotify.
#[tokio::test(flavor = "current_thread")]
async fn control_phrase_claimed_when_core_lost_spotify() {
    let mut p = harness::start("claim", None).await;
    p.playing();
    let r = p.call("command", json!("дальше")).await;
    assert_eq!(r["handled"], true, "{r}");
    assert_eq!(r["state"]["active"], true, "{r}");
    assert_eq!(r["state"]["playing"], true, "{r}");
    assert_eq!(p.wait_log(1).await, ["next"]);
    let r = p.call("command", json!("что играет")).await;
    assert!(r["answer"].as_str().unwrap_or("").starts_with("Играет «"), "{r}");
    p.finish().await;
}

/// Ядро следит за Spotify само (спрашивает `state`): фразы управления — его, не наши.
#[tokio::test(flavor = "current_thread")]
async fn control_phrase_left_to_core_while_it_follows_spotify() {
    let mut p = harness::start("noclaim", None).await;
    p.playing();
    p.music("state", json!(null)).await;
    assert_eq!(p.call("command", json!("дальше")).await, json!(null));
    p.finish().await;
}

/// Soloist молчит: «дальше» не наше.
#[tokio::test(flavor = "current_thread")]
async fn control_phrase_ignored_when_soloist_is_silent() {
    let mut p = harness::start("silentclaim", None).await;
    assert_eq!(p.call("command", json!("дальше")).await, json!(null));
    p.finish().await;
}
