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

    write_frame(&mut stdin, &json!({"id":1,"method":"init","params":{"api":2,"info":{},"settings":{"login_page":false}}})).await.unwrap();
    let reply = read_frame(&mut stdout).await.unwrap();
    assert_eq!(reply["result"]["api"], 2);
    assert_eq!(reply["result"]["tools"][0]["name"], "spotify_playlists");

    write_frame(&mut stdin, &json!({"id":2,"method":"command","params":"привет"})).await.unwrap();
    assert_eq!(read_frame(&mut stdout).await.unwrap(), json!({"id":2,"result":null}));

    write_frame(&mut stdin, &json!({"id":3,"method":"shutdown","params":null})).await.unwrap();
    drop(stdin);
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
        next: u64,
        /// Звук, который плагин отдал ядру.
        pub pcm: Vec<Value>,
        /// Состояния, о которых плагин сообщил сам.
        pub states: Vec<Value>,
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
            format!("#!/bin/sh\nshift 3\nif [ \"$1\" = now ]; then echo \"$GLIBC_TUNABLES\" >> '{dir}/polls'; cat '{dir}/now.json'; elif [ \"$1\" = queue ]; then cat '{dir}/queue.json' 2>/dev/null || true; else echo \"ctl $*\" >> '{dir}/log'; fi\n"),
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
        write_frame(&mut stdin, &json!({"id":0,"method":"init","params":{"api":2,"info":{},"settings":settings}})).await.unwrap();
        let reply = read_frame(&mut stdout).await.unwrap();
        let tools = reply["result"]["tools"].clone();
        Plug { root, solo, child, stdin, stdout, tools, next: 0, pcm: vec![], states: vec![] }
    }

    impl Plug {
        pub async fn call(&mut self, method: &str, params: Value) -> Value {
            self.next += 1;
            write_frame(&mut self.stdin, &json!({"id":self.next,"method":method,"params":params})).await.unwrap();
            loop {
                let mut frame = read_frame(&mut self.stdout).await.unwrap();
                // Плагин тоже зовёт ядро: `music.pcm` здесь играет «сам», как без колонки.
                if frame["method"].is_string() {
                    let kept = if frame["method"] == "music.state" { &mut self.states } else { &mut self.pcm };
                    kept.push(frame["params"].take());
                    write_frame(&mut self.stdin, &json!({"id":frame["id"],"result":null})).await.unwrap();
                } else if frame["id"] == self.next {
                    return frame["result"].take();
                }
            }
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
        /// Состояние Soloist с такими `options` и позицией.
        pub fn now(&self, options: &str, status: &str, pos_ms: u64) {
            let now = include_str!("fixtures/now_playing.json")
                .replacen("\"status\":\"paused\"", &format!("\"status\":\"{status}\""), 1)
                .replacen("\"options\":{\"shuffle\":true}", &format!("\"options\":{options}"), 1)
                .replacen("\"position_ms\":62762", &format!("\"position_ms\":{pos_ms}"), 1);
            std::fs::write(self.solo.join("now.json"), now).unwrap();
        }
        /// Опросы Soloist: у каждого — `GLIBC_TUNABLES`, с которым его запустили.
        pub fn polls(&self) -> Vec<String> {
            std::fs::read_to_string(self.solo.join("polls")).unwrap_or_default().lines().map(String::from).collect()
        }
        /// Ядро спрашивает `state` раз в полсекунды столько времени; сколько раз опросили Soloist.
        pub async fn polls_while_asked(&mut self, ms: u64) -> usize {
            let before = self.polls().len();
            let t = Instant::now();
            while t.elapsed().as_millis() < ms as u128 {
                self.music("state", json!(null)).await;
                self.music("snapshot", json!(null)).await;
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            self.polls().len() - before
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
            write_frame(&mut self.stdin, &json!({"id":0,"method":"shutdown","params":null})).await.unwrap();
            // Ядро при остановке закрывает канал: без этого процесс ждал бы ввода.
            drop(self.stdin);
            let _ = self.child.wait().await;
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

use std::time::Duration;

const NO_KEYS: &str = "Сначала войдите в Spotify: в панели откройте Настройки, Плагины, Spotify.";
const SOLOIST_DOWN: &str = "Spotify не играет: на колонке не найден плеер Soloist. Что делать, написано в настройках плагина Spotify.";
const LOGGED_OUT: &str = "Spotify на колонке не в сети: откройте Spotify на телефоне и выберите эту колонку в списке устройств — один раз, дальше колонка войдёт сама.";
const LIKED: &str = "spotify:user:fake:collection";

async fn ms(n: u64) {
    tokio::time::sleep(Duration::from_millis(n)).await;
}

#[tokio::test(flavor = "current_thread")]
async fn tools_are_playlists_and_shuffle() {
    let mut p = harness::start("tools", None).await;
    let tools = p.tools.as_array().unwrap();
    let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["spotify_playlists", "spotify_shuffle"], "музыку включает play_music ядра");
    // Ядро молча отбрасывает инструменты другой формы.
    assert!(tools.iter().all(|t| t["type"] == "function" && t["parameters"].is_object()));
    let told = p.call("tool", json!({"name": "spotify_playlists", "arguments": {}})).await;
    assert_eq!(told, json!("Чтобы видеть плейлисты, войдите в Spotify: Настройки → Плагины → Spotify → «Настроить Spotify»."));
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

/// Модель выбирала «включи повтор»: другой команды, похожей на «перемешай», у неё не было.
#[tokio::test(flavor = "current_thread")]
async fn shuffle_tool_mixes_and_ends_the_repeat() {
    let mut p = harness::start("shuffletool", None).await;
    let ask = |on: bool| json!({"name": "spotify_shuffle", "arguments": {"on": on}});
    assert_eq!(p.call("tool", ask(true)).await, json!("Spotify сейчас ничего не играет."));
    p.playing();
    assert_eq!(p.call("tool", ask(false)).await, json!("Включил по порядку."));
    assert_eq!(p.wait_log(1).await, ["shuffle off"]);
    p.now(r#"{"shuffle":false,"repeat":"track"}"#, "playing", 62_762);
    assert_eq!(p.call("tool", ask(true)).await, json!("Перемешал."));
    assert_eq!(p.wait_log(3).await, ["shuffle off", "shuffle on", "repeat off"]);
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn new_playlist_does_not_inherit_the_repeat() {
    let mut p = harness::start("newlist", None).await;
    p.now(r#"{"shuffle":false,"repeat":"track"}"#, "playing", 62_762);
    p.music("play_playlist", json!({"id": "spotify:playlist:p2", "query": "Дорога"})).await;
    let mut log = p.wait_log(3).await;
    log.sort();
    assert_eq!(log, ["play spotify:playlist:p2", "repeat off", "shuffle off"]);
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn repeat_stuck_at_the_end_starts_again() {
    let mut p = harness::start("stuck", None).await;
    let repeat = r#"{"shuffle":false,"repeat":"track"}"#;
    p.now(repeat, "playing", 178_000);
    p.music("state", json!(null)).await;
    ms(900).await;
    assert!(p.log().is_empty(), "трек ещё играет");
    // Трек длится 178,6 с: Soloist молчит, но считает время дальше.
    p.now(repeat, "playing", 181_000);
    for _ in 0..8 {
        assert_eq!(p.music("state", json!(null)).await["state"]["active"], true);
        ms(500).await;
    }
    assert_eq!(p.log(), ["ctl seek 0"], "перемотка одна, пока Soloist её выполняет");
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn repeat_waiting_on_the_last_seconds_starts_again() {
    let mut p = harness::start("stuckbuf", None).await;
    p.now(r#"{"shuffle":false,"repeat":"track"}"#, "buffering", 176_600);
    for _ in 0..8 {
        p.music("state", json!(null)).await;
        ms(500).await;
    }
    assert_eq!(p.log(), ["ctl seek 0"]);
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn buffering_keeps_spotify_active() {
    let mut p = harness::start("buffering", None).await;
    p.now(r#"{"shuffle":false}"#, "buffering", 165_000);
    let st = p.music("state", json!(null)).await["state"].clone();
    assert_eq!((&st["active"], &st["playing"]), (&json!(true), &json!(true)), "{st}");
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
    // Так шлёт ядро: `abs` — признак, сама позиция в `delta`.
    p.music("seek", json!({"delta": 5.0, "abs": true})).await;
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
    // Заглушка пишет журнал раньше, чем меняет состояние.
    ms(200).await;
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

/// Пока Soloist не выполнил паузу, динамик занят: ядро должно подождать с голосом Джарвиса.
#[tokio::test(flavor = "current_thread")]
async fn voice_waits_until_soloist_releases_the_speaker() {
    let mut p = harness::start("pcmrelease", None).await;
    p.playing();
    p.music("state", json!(null)).await;
    let dir = p.solo.display().to_string();
    std::fs::write(p.solo.join("scripts/control.sh"), format!("sleep 0.4\necho \"$*\" >> '{dir}/log'\ncp '{dir}/paused.json' '{dir}/now.json'\n")).unwrap();
    let st = p.music("pause", json!(null)).await["state"].clone();
    assert_eq!((st["paused"].clone(), st["pcm_released"].clone()), (json!(true), json!(false)), "{st}");
    assert_eq!(p.wait_log(1).await, ["pause"]);
    let t = std::time::Instant::now();
    loop {
        let st = p.music("state", json!(null)).await["state"].clone();
        if st["pcm_released"].is_null() {
            assert_eq!(st["paused"], true, "{st}");
            break;
        }
        assert!(t.elapsed().as_secs() < 2, "{st}");
        ms(30).await;
    }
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

/// «Плеер» панели: без входа медиатека открывается с подсказкой, а не с «неизвестной командой».
#[tokio::test(flavor = "current_thread")]
async fn library_without_login_explains_what_to_do() {
    let mut p = harness::start("libnologin", None).await;
    let r = p.music("library", json!({"refresh": false})).await;
    assert!(r.get("error").is_none(), "{r}");
    assert!(r["value"]["error"].as_str().unwrap().contains("Настроить Spotify"), "{r}");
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

/// «В очередь» для целого альбома или плейлиста: Soloist так не умеет. Говорим прямо и не сбиваем музыку.
#[tokio::test(flavor = "current_thread")]
async fn queueing_a_whole_list_is_refused_and_keeps_the_music() {
    let mut p = harness::start("queuelist", None).await;
    p.playing();
    p.music("state", json!(null)).await;
    for (op, args) in [
        ("play_album", json!({"id": "spotify:album:xyz", "queue": true})),
        ("play_playlist", json!({"id": "spotify:playlist:xyz", "queue": true})),
        ("play_liked", json!({"queue": true})),
    ] {
        let r = p.music(op, args).await;
        assert!(r["error"].as_str().is_some_and(|e| e.contains("по одному")), "{op}: {r}");
        assert_eq!(r["state"]["playing"], true, "{op}: {r}");
    }
    ms(300).await;
    assert!(p.log().is_empty(), "{:?}", p.log());
    p.finish().await;
}

/// «Джарвис, перемешай»: ядро уже поставило музыку на паузу под разговор.
#[tokio::test(flavor = "current_thread")]
async fn shuffle_phrase_works_during_voice_pause() {
    let mut p = harness::start("shufflevoice", None).await;
    p.playing();
    p.music("state", json!(null)).await;
    p.music("pause", json!(null)).await;
    assert_eq!(p.wait_log(1).await, ["pause"]);
    assert_eq!(p.call("command", json!("перемешай")).await["answer"], "Перемешал.");
    assert_eq!(p.wait_log(2).await, ["pause", "shuffle on"]);
    p.finish().await;
}

/// Ядро ждёт паузу 1,4 с и без подтверждения музыку потом не вернёт: медленный Soloist не должен его задержать.
#[tokio::test(flavor = "current_thread")]
async fn slow_soloist_does_not_lose_the_voice_pause() {
    let mut p = harness::start("slowpause", None).await;
    p.playing();
    p.music("state", json!(null)).await;
    let dir = p.solo.display().to_string();
    std::fs::write(p.solo.join("scripts/control.sh"), format!("sleep 3\necho \"$*\" >> '{dir}/log'\n")).unwrap();
    let t = std::time::Instant::now();
    let mut st = p.music("pause", json!(null)).await["state"].clone();
    while !st["pcm_released"].is_null() {
        assert!(t.elapsed().as_millis() < 1300, "{st}");
        ms(60).await;
        st = p.music("state", json!(null)).await["state"].clone();
    }
    assert_eq!(st["paused"], true, "{st}");
    p.finish().await;
}

/// Опрос застал музыку до паузы, а сразу после неё Soloist ответил пусто: для ядра это всё равно пауза.
#[tokio::test(flavor = "current_thread")]
async fn done_pause_stays_paused_when_soloist_answers_nothing() {
    let mut p = harness::start("emptypause", None).await;
    p.playing();
    p.music("state", json!(null)).await;
    ms(900).await;
    let dir = p.solo.display().to_string();
    std::fs::write(p.solo.join("scripts/control.sh"), format!("sleep 0.5\necho '{{}}' > '{dir}/now.json'\n")).unwrap();
    p.music("pause", json!(null)).await;
    ms(900).await;
    let st = p.music("state", json!(null)).await["state"].clone();
    assert_eq!((st["paused"].clone(), st["pcm_released"].clone()), (json!(true), json!(null)), "{st}");
    p.finish().await;
}

/// Soloist не выполнил паузу: ядро должно увидеть, что музыка играет, а не считать её остановленной.
#[tokio::test(flavor = "current_thread")]
async fn failed_pause_is_not_reported_as_paused() {
    let mut p = harness::start("failedpause", None).await;
    p.playing();
    p.music("state", json!(null)).await;
    std::fs::write(p.solo.join("scripts/control.sh"), "exit 1\n").unwrap();
    p.music("pause", json!(null)).await;
    ms(1200).await;
    let st = p.music("state", json!(null)).await["state"].clone();
    assert_eq!((st["playing"].clone(), st["paused"].clone()), (json!(true), json!(false)), "{st}");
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
        ("icon", "music"), ("main", "spotify-plugin"), ("min_core", "0.11.3"), ("homepage", "https://github.com/n3d27/yajarvis-spotify")] {
        assert_eq!(m[k], v, "{k}");
    }
    assert_eq!(m["api"], 2);
    assert_eq!(m["permissions"], json!(["music.pcm", "tools"]));
    assert_eq!(m["provides"], serde_json::json!(["music", "commands", "tools"]));
    // Настраивать нечего: вход и ключи — в мастере, который открывает кнопка карточки.
    assert_eq!(m["settings"], json!([]));
    let actions: Vec<&str> = m["actions"].as_array().unwrap().iter().map(|a| a["id"].as_str().unwrap()).collect();
    assert_eq!(actions, ["login", "status", "logout"]);
    assert_eq!(m["version"], env!("CARGO_PKG_VERSION"));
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

/// Звук идёт через ядро: на время голоса ядро приглушает музыку громкостью и паузу не ставит.
#[tokio::test(flavor = "current_thread")]
async fn silent_spotify_is_asked_rarely() {
    let mut p = harness::start("quiet", None).await;
    p.music("state", json!(null)).await;
    let idle = p.polls_while_asked(6000).await;
    assert!((1..=2).contains(&idle), "в тишине опросов: {idle}");
    // Заиграл с телефона: ядро узнаёт само, а дальше опрос снова частый.
    p.playing();
    let t = std::time::Instant::now();
    while p.music("state", json!(null)).await["state"]["playing"] != true {
        assert!(t.elapsed().as_secs() < 6, "ядро не узнало, что Spotify играет");
        ms(200).await;
    }
    let playing = p.polls_while_asked(4000).await;
    assert!(playing >= 3, "во время музыки опросов: {playing}");
    // Без этой настройки каждый опрос пишет в системный журнал Станции 25 строк.
    assert!(p.polls().iter().all(|t| t == "glibc.pthread.rseq=0"), "{:?}", p.polls());
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn command_sees_spotify_started_from_the_phone() {
    let mut p = harness::start("phone", None).await;
    p.music("state", json!(null)).await;
    p.playing();
    ms(1600).await;
    // «Следующий» приходит от ядра как `related`: играющему Spotify это следующий трек, а не новая волна.
    assert_eq!(p.music("related", json!(null)).await["value"], "Включил следующий трек.");
    assert_eq!(p.wait_log(1).await, ["next"]);
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn sound_through_the_core_is_ducked_instead_of_paused() {
    let capture = std::env::temp_dir().join(format!("spotify-capture-{}.sh", std::process::id()));
    // Как loopback: 20 мс звука (0x0101) каждые 20 мс.
    std::fs::write(&capture, "head -c 3840 /dev/zero | tr '\\0' '\\1' > \"$0.pcm\"\nwhile cat \"$0.pcm\"; do sleep 0.02; done\n").unwrap();
    let env = [("JARVIS_SPOTIFY_CAPTURE", format!("sh {}", capture.display())), ("JARVIS_SPOTIFY_APLAY", "false".to_string())];
    let mut p = harness::start_env("mixed", None, json!({}), &env).await;
    p.playing();
    p.volume(0.0).await;
    let t = std::time::Instant::now();
    let mut st = p.music("state", json!(null)).await["state"].clone();
    while st["mixed"] != true || st["playing"] != true {
        assert!(t.elapsed().as_secs() < 5, "{st}");
        ms(50).await;
        st = p.music("state", json!(null)).await["state"].clone();
    }
    assert!(p.pcm.iter().any(|c| c["first"] == true && !c["pcm"].as_str().unwrap().is_empty()));
    // Пока ядро следит за Spotify, напоминать не о чем. Потеряло — плагин сообщает сам.
    assert!(p.states.is_empty(), "{:?}", p.states);
    let t = std::time::Instant::now();
    while p.states.is_empty() {
        assert!(t.elapsed().as_secs() < 12, "ядро так и не узнало, что музыка играет");
        ms(200).await;
        p.call("command", json!("какая погода")).await;
    }
    assert_eq!((p.states[0]["playing"].clone(), p.states[0]["active"].clone()), (json!(true), json!(true)));
    // Пауза человека по-прежнему останавливает музыку.
    let st = p.music("pause", json!(null)).await["state"].clone();
    assert_eq!((st["paused"].clone(), st["pcm_released"].clone()), (json!(true), json!(null)), "{st}");
    assert_eq!(p.wait_log(1).await, ["pause"]);
    p.finish().await;
    let _ = std::fs::remove_file(capture.with_extension("sh.pcm"));
    let _ = std::fs::remove_file(capture);
}

/// Spotify Web API понарошку: поиск отвечает не сразу, как настоящий.
mod fake_spotify {
    use super::*;
    use jarvis_plugin_sdk::Value;
    use std::io::{BufRead, BufReader, Read, Write};

    pub const STATION: &str = "spotify:station:track:liked1";
    pub const MINE: &str = "spotify:playlist:mine";
    pub const ROAD: &str = "spotify:playlist:road";

    fn track(id: &str, name: &str, artist: &str) -> Value {
        json!({"uri": format!("spotify:track:{id}"), "name": name, "artists": [{"name": artist}]})
    }

    /// Что не так с этим Spotify.
    #[derive(Clone, Copy, Default)]
    pub struct Trouble {
        pub no_likes: bool,
        /// Список плейлистов приходит через столько.
        pub slow_lists: Duration,
    }

    fn answer(path: &str, trouble: Trouble) -> Value {
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let said = |word: &str| {
            let enc: String = word.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
            query.contains(&enc)
        };
        match path {
            "/api/token" => json!({"access_token": "token", "expires_in": 3600}),
            "/v1/me" => json!({"id": "me"}),
            "/v1/me/tracks" if trouble.no_likes => json!({"total": 0, "items": []}),
            "/v1/me/tracks" => json!({"total": 1, "items": [{"track": {"id": "liked1", "uri": "spotify:track:liked1", "name": "Лайк"}}]}),
            "/v1/me/playlists" => {
                std::thread::sleep(trouble.slow_lists);
                json!({"total": 2, "items": [
                    {"uri": MINE, "name": "Мой плейлист", "tracks": {"total": 3}},
                    {"uri": ROAD, "name": "В дорогу", "tracks": {"total": 5}}]})
            }
            "/v1/me/albums" => json!({"total": 0, "items": []}),
            "/v1/search" => {
                std::thread::sleep(Duration::from_millis(500));
                if query.contains("type=artist&") {
                    return json!({"artists": {"items": [{"uri": "spotify:artist:alisa", "name": "Алиса"}]}});
                }
                let found = if said("плейлист") {
                    vec![track("namesake", "Мой плейлист", "Ангел")]
                } else if said("узык") {
                    vec![track("mirage", "Музыка нас связала", "Мираж")]
                } else if said("лиса") {
                    vec![track("sky", "Небо", "Другие")]
                } else {
                    vec![track("blood", "Группа крови", "Кино")]
                };
                json!({"tracks": {"items": found}})
            }
            _ => json!({}),
        }
    }

    /// Адрес сервера. Потоки живут до конца теста.
    fn start(trouble: Trouble) -> String {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in server.incoming().map_while(Result::ok) {
                std::thread::spawn(move || {
                    let mut input = BufReader::new(stream.try_clone().unwrap());
                    let mut first = String::new();
                    input.read_line(&mut first).unwrap();
                    let mut length = 0;
                    loop {
                        let mut line = String::new();
                        if input.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                            break;
                        }
                        if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            length = n.trim().parse().unwrap();
                        }
                    }
                    let _ = input.take(length).read_to_end(&mut Vec::new());
                    let body = answer(first.split(' ').nth(1).unwrap_or("/"), trouble).to_string();
                    let mut stream = stream;
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                });
            }
        });
        url
    }

    /// Плагин с ключами приложения; `user` — ещё и со входом в аккаунт.
    pub async fn plug(tag: &str, user: bool) -> harness::Plug {
        plug_with(tag, user, Trouble::default()).await
    }

    pub async fn plug_with(tag: &str, user: bool, trouble: Trouble) -> harness::Plug {
        let mut keys = json!({"liked_uri": "", "client_id": "id", "client_secret": "secret"});
        if user {
            keys["refresh_token"] = json!("refresh");
        }
        harness::start_env(tag, None, keys, &[("JARVIS_SPOTIFY_API", start(trouble))]).await
    }
}

use fake_spotify::{MINE, ROAD, STATION, Trouble};

/// Что плагин включал в Soloist, по порядку.
fn plays(p: &harness::Plug) -> Vec<String> {
    p.log().iter().filter_map(|l| l.strip_prefix("play ").or_else(|| l.strip_prefix("ctl play "))).map(String::from).collect()
}

/// Ядро отдаёт фразу с лишним словом в начале и плагину, и модели. Модель успела первой: поиск
/// плагина не должен перебить музыку через секунду. Так было 27.12: сначала плейлист, потом песня.
#[tokio::test(flavor = "current_thread")]
async fn phrase_gives_way_to_the_model() {
    let mut p = fake_spotify::plug("twice", true).await;
    let r = p.call("command", json!("адрес включи кино в спотифай")).await;
    assert_eq!(r["handled"], true, "{r}");
    let r = p.music("play_playlist", json!({"query": "Мой плейлист", "shuffle": false})).await;
    assert!(r.get("error").is_none(), "{r}");
    ms(1200).await;
    assert_eq!(plays(&p), [MINE]);
    p.finish().await;
}

/// То же, но фраза дошла до плагина, когда модель уже включила музыку.
#[tokio::test(flavor = "current_thread")]
async fn late_phrase_is_not_a_second_request() {
    let mut p = fake_spotify::plug("late", true).await;
    p.music("play_playlist", json!({"query": "Мой плейлист", "shuffle": false})).await;
    assert_eq!(p.call("command", json!("адрес включи кино в спотифай")).await, json!(null));
    ms(1200).await;
    assert_eq!(plays(&p), [MINE]);
    p.finish().await;
}

/// Плагин по фразе уже включил тот же плейлист: просьба модели не начинает его заново.
#[tokio::test(flavor = "current_thread")]
async fn model_does_not_restart_what_the_phrase_started() {
    let mut p = fake_spotify::plug("same", true).await;
    let r = p.call("command", json!("адрес включи плейлист дорога в спотифай")).await;
    assert_eq!(r["handled"], true, "{r}");
    let t = std::time::Instant::now();
    while plays(&p).is_empty() && t.elapsed().as_secs() < 5 {
        ms(50).await;
    }
    let r = p.music("play_playlist", json!({"query": "дорога", "shuffle": false})).await;
    assert_eq!(r["value"]["ID"], ROAD, "{r}");
    ms(300).await;
    assert_eq!(plays(&p), [ROAD]);
    // Остановили и попросили снова — это уже новая просьба.
    p.music("stop", json!(null)).await;
    p.music("play_playlist", json!({"query": "дорога", "shuffle": false})).await;
    assert_eq!(plays(&p), [ROAD, ROAD]);
    p.finish().await;
}

/// «Стоп», пока плагин ищет по фразе: музыка потом не включается сама.
#[tokio::test(flavor = "current_thread")]
async fn stop_cancels_the_search() {
    let mut p = fake_spotify::plug("cancel", true).await;
    p.call("command", json!("адрес включи кино в спотифай")).await;
    p.music("stop", json!(null)).await;
    ms(1200).await;
    assert!(plays(&p).is_empty(), "{:?}", p.log());
    p.finish().await;
}

/// Одна фраза без модели по-прежнему включает музыку.
#[tokio::test(flavor = "current_thread")]
async fn phrase_alone_still_plays() {
    let mut p = fake_spotify::plug("alone", true).await;
    p.call("command", json!("адрес включи кино в спотифай")).await;
    let t = std::time::Instant::now();
    while plays(&p).is_empty() && t.elapsed().as_secs() < 5 {
        ms(50).await;
    }
    assert_eq!(plays(&p), ["spotify:track:blood"]);
    p.finish().await;
}

/// «Мой плейлист» — это плейлист, а не песня с таким названием. Какой именно, знает модель.
#[tokio::test(flavor = "current_thread")]
async fn my_playlist_is_not_a_song() {
    let mut p = fake_spotify::plug("mine", true).await;
    assert_eq!(p.call("command", json!("жалюзи включи мой плейлист в спотифай")).await, json!(null));
    let r = p.music("play", json!({"query": "мой плейлист"})).await;
    assert_eq!(r["value"]["ID"], MINE, "{r}");
    let r = p.music("play", json!({"query": "мой плейлист дорога"})).await;
    assert_eq!(r["value"]["ID"], ROAD, "{r}");
    let r = p.music("play", json!({"query": "плейлист"})).await;
    assert_eq!(r["error"], "Какой плейлист включить в Spotify? Назовите его.", "{r}");
    assert_eq!(plays(&p), [MINE, ROAD]);
    p.finish().await;
}

/// Spotify долго отдаёт список плейлистов: ждём его, а не переспрашиваем, какой плейлист включить.
/// Пока ждали, список не потерялся: следующая просьба отвечает сразу.
#[tokio::test(flavor = "current_thread")]
async fn slow_playlists_are_waited_for() {
    let mut p = fake_spotify::plug_with("slowlists", true, Trouble { slow_lists: Duration::from_millis(7000), ..Default::default() }).await;
    let r = p.music("play", json!({"query": "мой плейлист"})).await;
    assert_eq!(r["value"]["ID"], MINE, "{r}");
    let t = std::time::Instant::now();
    let r = p.music("play_playlist", json!({"query": "дорога", "shuffle": false})).await;
    assert_eq!(r["value"]["ID"], ROAD, "{r}");
    assert!(t.elapsed().as_millis() < 1500);
    p.finish().await;
}

/// «Включи музыку» — рекомендации, а не песня со словом «музыка».
#[tokio::test(flavor = "current_thread")]
async fn plain_music_plays_recommendations() {
    let mut p = fake_spotify::plug("plain", true).await;
    let r = p.music("play", json!({"query": "музыка"})).await;
    assert_eq!(r["value"]["ID"], STATION, "{r}");
    p.finish().await;
}

/// Любимых треков нет, рекомендовать не по чему: включаем самый большой плейлист хозяина вперемешку,
/// а не пустое «Любимое». Так было 27.12: «Включил: Любимое» — и тишина.
#[tokio::test(flavor = "current_thread")]
async fn plain_music_without_likes_plays_own_playlist() {
    let mut p = fake_spotify::plug_with("nolikes", true, Trouble { no_likes: true, ..Default::default() }).await;
    let r = p.music("play", json!({"query": "музыка"})).await;
    assert_eq!((&r["value"]["ID"], &r["value"]["Title"]), (&json!(ROAD), &json!("В дорогу")), "{r}");
    assert_eq!(p.log(), ["shuffle on", format!("play {ROAD}").as_str()]);
    let r = p.music("play_liked", json!({"shuffle": false})).await;
    assert_eq!(r["error"], "В любимых треках Spotify пока пусто.", "{r}");
    assert_eq!(plays(&p), [ROAD]);
    p.finish().await;
}

/// Без входа в аккаунт рекомендаций нет: включаем любимое из настроек, а без него ищем, как раньше.
#[tokio::test(flavor = "current_thread")]
async fn plain_music_without_login_still_plays() {
    let mut p = harness::start("plainliked", None).await;
    let r = p.music("play", json!({"query": "музыка"})).await;
    assert_eq!(r["value"]["ID"], LIKED, "{r}");
    assert_eq!(p.log(), ["shuffle on", format!("play {LIKED}").as_str()]);
    p.finish().await;
    let mut p = fake_spotify::plug("plainfind", false).await;
    let r = p.music("play", json!({"query": "музыка"})).await;
    assert_eq!(r["value"]["ID"], "spotify:track:mirage", "{r}");
    p.finish().await;
}

/// «Группа Алиса» — исполнитель, даже если в общем поиске он не нашёлся.
#[tokio::test(flavor = "current_thread")]
async fn band_is_found_by_the_word_band() {
    let mut p = fake_spotify::plug("band", true).await;
    let r = p.music("play", json!({"query": "группа Алиса"})).await;
    assert_eq!(r["value"]["ID"], "spotify:artist:alisa", "{r}");
    let r = p.music("play", json!({"query": "группа крови"})).await;
    assert_eq!(r["value"]["ID"], "spotify:track:blood", "{r}");
    p.finish().await;
}
