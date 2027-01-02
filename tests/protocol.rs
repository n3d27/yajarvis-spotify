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
    assert_eq!(reply["result"]["tools"].as_array().unwrap().len(), 5);

    write_frame(&mut stdin, &json!({"id":2,"method":"command","params":"привет"})).await.unwrap();
    let mut reply = read_frame(&mut stdout).await.unwrap();
    while reply["method"].is_string() {
        reply = read_frame(&mut stdout).await.unwrap();
    }
    assert_eq!(reply, json!({"id":2,"result":null}));

    write_frame(&mut stdin, &json!({"id":3,"method":"shutdown","params":null})).await.unwrap();
    let status = child.wait().await.unwrap();
    assert!(status.success());
    let _ = std::fs::remove_dir_all(&dir);
}

mod vpn;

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
        /// Джарвис говорит: ядро приглушает музыку.
        pub talking: bool,
        level: Option<f64>,
        ids: u64,
        /// Что плагин сам сообщил ядру: метод и параметры.
        pub told: Vec<(String, Value)>,
        /// Что ядро отвечает на `network`: дорога в интернет. Ядро старше 0.11.8 такого вызова не знает.
        pub route: Value,
        /// Настройки, с которыми плагин запущен.
        pub settings: Value,
        replies: std::collections::HashMap<u64, Value>,
        /// События Soloist; `None` рвёт соединение.
        events: tokio::sync::mpsc::UnboundedSender<Option<String>>,
    }

    type Events = tokio::sync::mpsc::UnboundedReceiver<Option<String>>;

    /// WebSocket Soloist. Первое соединение получает события, остальные приходят с командами.
    async fn soloist_ws(listener: tokio::net::TcpListener, events: Events, solo: PathBuf) {
        let events = std::sync::Arc::new(tokio::sync::Mutex::new(events));
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(ws_client(s, events.clone(), solo.clone()));
        }
    }

    async fn ws_client(mut s: tokio::net::TcpStream, events: std::sync::Arc<tokio::sync::Mutex<Events>>, solo: PathBuf) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        fn frame(first: u8, data: &[u8]) -> Vec<u8> {
            let mut f = vec![first];
            if data.len() < 126 {
                f.push(data.len() as u8);
            } else {
                f.push(126);
                f.extend((data.len() as u16).to_be_bytes());
            }
            f.extend(data);
            f
        }
        // Длинное сообщение приходит двумя частями, между ними ping.
        fn message(text: &str) -> Vec<u8> {
            let (a, b) = text.as_bytes().split_at(text.len() / 2);
            [frame(0x01, a), frame(0x89, b"hi"), frame(0x80, b)].concat()
        }
        let state = |solo: &Path| {
            let mut v: Value = serde_json::from_str(&std::fs::read_to_string(solo.join("now.json")).unwrap()).unwrap();
            v["type"] = json!("playback_state");
            v.to_string()
        };
        let mut hello = Vec::new();
        while !hello.ends_with(b"\r\n\r\n") {
            match s.read_u8().await {
                Ok(b) => hello.push(b),
                Err(_) => return,
            }
        }
        let (mut r, mut w) = s.into_split();
        w.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n").await.unwrap();
        w.write_all(&message(&json!({"type": "auth_state", "logged_in": true}).to_string())).await.unwrap();
        w.write_all(&message(&state(&solo))).await.unwrap();
        let (tx, mut commands) = tokio::sync::mpsc::unbounded_channel::<String>();
        let reader = tokio::spawn(async move {
            while let Ok(first) = r.read_u8().await {
                let Ok(second) = r.read_u8().await else { return };
                assert_eq!(second & 0x80, 0x80, "клиент обязан ставить маску");
                let mut data = vec![0; 4 + (second & 0x7f) as usize];
                if r.read_exact(&mut data).await.is_err() {
                    return;
                }
                assert_eq!(data[..4], [0; 4]);
                match first {
                    0x8a => assert_eq!(&data[4..], b"hi"),
                    _ => tx.send(serde_json::from_slice::<Value>(&data[4..]).unwrap()["command"].as_str().unwrap().into()).unwrap(),
                }
            }
        });
        let mut events = events.try_lock().ok();
        loop {
            let event = async {
                match events.as_mut() {
                    Some(e) => e.recv().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                e = event => match e {
                    Some(Some(text)) => w.write_all(&message(&text)).await.unwrap(),
                    _ => break,
                },
                c = commands.recv() => {
                    let Some(c) = c else { break };
                    if c == "get_state" {
                        w.write_all(&message(&state(&solo))).await.unwrap();
                        continue;
                    }
                    let (verb, becomes) = match c.as_str() {
                        "pause" => ("pause", "paused"),
                        "play" => ("play", "playing"),
                        "skip_next" => ("next", ""),
                        other => panic!("{other}"),
                    };
                    for file in ["log", "direct"] {
                        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(solo.join(file)).unwrap();
                        std::io::Write::write_all(&mut f, format!("{verb}\n").as_bytes()).unwrap();
                    }
                    // Soloist команду выполнил, но с ответом завис.
                    if solo.join("mute").exists() {
                        continue;
                    }
                    if std::fs::copy(solo.join(format!("{becomes}.json")), solo.join("now.json")).is_ok() {
                        let _ = w.write_all(&message(&state(&solo))).await;
                    }
                    let _ = w.write_all(&message(&json!({"type": "command_result", "command": c}).to_string())).await;
                }
            }
        }
        reader.abort();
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
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut settings = json!({"soloist_dir": sdir, "login_page": false, "liked_uri": "spotify:user:fake:collection",
            "root_dir": root.join("sys").display().to_string()});
        // Порт Soloist пишет сам, плагин узнаёт его из этого файла.
        std::fs::create_dir_all(solo.join("data")).unwrap();
        std::fs::write(solo.join("data/ws.port"), listener.local_addr().unwrap().port().to_string()).unwrap();
        for (k, v) in extra.as_object().unwrap() {
            settings[k] = v.clone();
        }
        let all = settings.clone();
        write_frame(&mut stdin, &json!({"id":0,"method":"init","params":{"api":2,"info":{},"settings":settings}})).await.unwrap();
        let (events, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(soloist_ws(listener, rx, solo.clone()));
        let mut reply = read_frame(&mut stdout).await.unwrap();
        while reply["method"].is_string() {
            write_frame(&mut stdin, &json!({"id":reply["id"],"result":null})).await.unwrap();
            reply = read_frame(&mut stdout).await.unwrap();
        }
        let tools = reply["result"]["tools"].clone();
        Plug { root, solo, child, stdin, stdout, tools, talking: false, level: None, ids: 0, told: vec![], route: json!(null), settings: all, replies: Default::default(), events }
    }

    impl Plug {
        pub async fn call(&mut self, method: &str, params: Value) -> Value {
            let id = self.send(method, params).await;
            self.reply(id).await
        }
        /// Отправить запрос, не дожидаясь ответа: ядро шлёт их параллельно.
        pub async fn send(&mut self, method: &str, params: Value) -> u64 {
            self.ids += 1;
            write_frame(&mut self.stdin, &json!({"id":self.ids,"method":method,"params":params})).await.unwrap();
            self.ids
        }
        pub async fn reply(&mut self, id: u64) -> Value {
            loop {
                if let Some(v) = self.replies.remove(&id) {
                    return v;
                }
                self.frame().await;
            }
        }
        /// Один кадр от плагина: ответ или его собственный вызов ядра.
        async fn frame(&mut self) {
            let mut f = read_frame(&mut self.stdout).await.unwrap();
            let id = f["id"].as_u64().unwrap();
            if f["method"] == "network" {
                write_frame(&mut self.stdin, &json!({"id":id,"result":self.route})).await.unwrap();
            } else if let Some(method) = f["method"].as_str().map(String::from) {
                self.told.push((method, f["params"].take()));
                write_frame(&mut self.stdin, &json!({"id":id,"result":null})).await.unwrap();
            } else {
                self.replies.insert(id, f["result"].take());
            }
        }
        /// Читать всё, что плагин пришлёт за это время.
        pub async fn listen(&mut self, ms: u64) {
            // Кадр читаем целиком: оборванное чтение сбило бы поток.
            let until = Instant::now() + std::time::Duration::from_millis(ms);
            while Instant::now() < until {
                self.call("ping", json!(null)).await;
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
        /// Soloist сообщил о новом состоянии.
        pub fn event(&self, status: &str) {
            let now: Value = serde_json::from_str(include_str!("fixtures/now_playing.json")).unwrap();
            let mut event = json!({"type": "playback_state", "status": status});
            for k in ["item", "context", "options"] {
                event[k] = now[k].clone();
            }
            self.events.send(Some(json!({"type": "playback_changed", "status": status}).to_string())).unwrap();
            self.events.send(Some(event.to_string())).unwrap();
        }
        /// Музыку увели на другое устройство или вернули: полного состояния Soloist при этом не шлёт.
        pub fn device(&self, active: bool) {
            self.events.send(Some(json!({"type": "device_changed", "is_active": active}).to_string())).unwrap();
        }
        /// Команды, которые пришли Soloist напрямую, а не через control.sh.
        pub fn direct(&self) -> Vec<String> {
            std::fs::read_to_string(self.solo.join("direct")).unwrap_or_default().lines().map(String::from).collect()
        }
        /// Состояние динамика, как его пишет ядро Linux: `closed`, `state: RUNNING`, `state: PREPARED`.
        pub fn speaker(&self, state: &str) {
            let dir = self.root.join("sys/proc/asound/card0/pcm0p/sub0");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("status"), format!("{state}\n")).unwrap();
        }
        /// Мост Soloist отмечает, что Алису позвали и она слушает или отвечает.
        pub fn alice(&self, active: bool) {
            let mut shm = 0x5344_554b_u32.to_le_bytes().to_vec();
            shm.extend(u32::from(active).to_le_bytes());
            shm.extend(i64::MAX.to_le_bytes());
            shm.resize(64, 0);
            std::fs::create_dir_all(self.root.join("sys/tmp")).unwrap();
            std::fs::write(self.root.join("sys/tmp/soloist_duck"), shm).unwrap();
        }
        /// Soloist запущен при загрузке колонки, без прокси. `start.sh` запускает его заново с тем окружением, какое дали.
        pub fn boot_soloist(&self, start: &str) {
            let (solo, proc) = (self.solo.display(), self.root.join("sys/proc"));
            std::fs::create_dir_all(proc.join("4000")).unwrap();
            std::fs::create_dir_all(self.solo.join("data")).unwrap();
            std::fs::write(proc.join("4000/environ"), "PATH=/bin\0HOME=/root\0").unwrap();
            std::fs::write(self.solo.join("data/soloist.pid"), "4000\n").unwrap();
            let proc = proc.display();
            let script = format!(
                "{start}\nnohup true >/dev/null 2>&1\necho \"$ALL_PROXY\" >> '{solo}/starts'\npid=$((4000 + $(wc -l < '{solo}/starts')))\nmkdir -p '{proc}'/$pid\n\
                 printf 'PATH=/bin\\0ALL_PROXY=%s\\0APULSE_PLAYBACK_DEVICE=%s\\0APULSE_YIELD_PATH=%s\\0SOLOIST_DUCK_PATH=%s\\0SOLOIST_DMIX_FIX=%s\\0' \"$ALL_PROXY\" \"$APULSE_PLAYBACK_DEVICE\" \"$APULSE_YIELD_PATH\" \"$SOLOIST_DUCK_PATH\" \"$SOLOIST_DMIX_FIX\" > '{proc}'/$pid/environ\necho $pid > '{solo}/data/soloist.pid'\n"
            );
            std::fs::write(self.solo.join("start.sh"), script).unwrap();
        }
        /// С каким `ALL_PROXY` плагин запускал Soloist.
        pub fn starts(&self) -> Vec<String> {
            std::fs::read_to_string(self.solo.join("starts")).unwrap_or_default().lines().map(String::from).collect()
        }
        /// Сколько процессов сейчас подключено к общему микшеру.
        pub fn mixer_users(&self, n: u32) {
            let dir = self.root.join("sys/proc/sysvipc");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("shm"), format!("       key      shmid perms                  size  cpid  lpid nattch   uid\n      1024     327682   666                   496  2815  2312      {n}     0\n")).unwrap();
        }
        /// Куда сейчас играет Soloist: `APULSE_PLAYBACK_DEVICE` из его окружения.
        pub fn plays_into(&self) -> String {
            self.soloist_env("APULSE_PLAYBACK_DEVICE")
        }
        pub fn soloist_env(&self, name: &str) -> String {
            let pid = std::fs::read_to_string(self.solo.join("data/soloist.pid")).unwrap();
            let env = std::fs::read_to_string(self.root.join("sys/proc").join(pid.trim()).join("environ")).unwrap();
            env.split('\0').find_map(|v| v.strip_prefix(name)?.strip_prefix('=')).unwrap_or("").to_string()
        }
        /// Модуль петли лежит в прошивке, но сама петля не загружена.
        pub fn has_loop_module(&self) {
            let (proc, module) = (self.root.join("sys/proc/sys/kernel"), self.root.join("sys/lib/modules/5.4/kernel/sound/drivers"));
            std::fs::create_dir_all(&proc).unwrap();
            std::fs::create_dir_all(&module).unwrap();
            std::fs::write(proc.join("osrelease"), "5.4\n").unwrap();
            std::fs::write(module.join("snd-aloop.ko"), "").unwrap();
        }
        /// В прошивке есть звуковая петля ALSA.
        pub fn has_loop(&self) {
            std::fs::create_dir_all(self.root.join("sys/proc/asound/Loopback")).unwrap();
        }
        /// Станция Мини 1: рабочего `aplay` нет, и ядро играет своим `mini1-pcm`.
        pub fn is_mini1(&self) {
            let dir = self.root.join("sys/data/opt/jarvisd");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("mini1-pcm"), "").unwrap();
        }
        /// Soloist перезапускают.
        pub fn hang_up(&self) {
            self.events.send(None).unwrap();
        }
        pub async fn music(&mut self, op: &str, args: Value) -> Value {
            let r = self.call("music", json!({"op":op,"args":args})).await;
            self.follow(&r["state"]).await;
            r
        }
        /// Как `volume_loop` ядра: громкость приходит, только пока музыка играет, и только новая.
        async fn follow(&mut self, state: &Value) {
            match state["playing"].as_bool() {
                Some(true) => {
                    let v = if self.talking { 0.115 } else { 0.5225 };
                    if self.level.replace(v) != Some(v) {
                        self.volume(v).await;
                    }
                }
                Some(false) => self.level = None,
                None => {}
            }
        }
        /// Джарвис договорил.
        pub async fn hush(&mut self) {
            self.talking = false;
            self.music("state", json!(null)).await;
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
        /// Перезапуск ядра: оно убивает плагин вместе со всей его группой процессов.
        pub async fn killed(mut self) {
            // SAFETY: обычный системный вызов, группу процессов создали мы сами.
            unsafe { libc::killpg(self.child.id().unwrap() as i32, libc::SIGKILL) };
            let _ = self.child.wait().await;
            let _ = std::fs::remove_dir_all(&self.root);
        }
        pub async fn finish(mut self) {
            self.send("shutdown", json!(null)).await;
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
async fn music_is_started_only_by_the_core_tool() {
    let mut p = harness::start("tools", None).await;
    let tools = p.tools.as_array().unwrap();
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(
        names,
        [
            "spotify_playlists",
            "spotify_shuffle",
            "spotify_resume",
            "spotify_album",
            "spotify_catalog"
        ]
    );
    // Ядро молча отбрасывает инструменты другой формы.
    assert!(tools.iter().all(|t| t["type"] == "function" && t["parameters"].is_object()));
    let told = p.call("tool", json!({"name": "spotify_playlists", "arguments": {}})).await;
    assert_eq!(told, "Чтобы видеть плейлисты, войдите в Spotify: Настройки → Плагины → Spotify → «Настроить Spotify».");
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

/// Лог 25.12: на «вперемешку» Джарвис включал лайки: другого способа перемешать у модели не было.
#[tokio::test(flavor = "current_thread")]
async fn assistant_can_shuffle_what_is_playing() {
    let mut p = harness::start("shuffletool", None).await;
    let tool = p.tools.as_array().unwrap().iter().find(|t| t["name"] == "spotify_shuffle").unwrap().clone();
    assert_eq!(tool["parameters"]["required"], json!(["on"]));
    let ask = |on: bool| json!({"name": "spotify_shuffle", "arguments": {"on": on}});
    assert_eq!(p.call("tool", ask(true)).await, "Spotify сейчас ничего не играет.");
    p.playing();
    // Ответ «ничего не играет» плагин помнит полторы секунды.
    ms(1600).await;
    // Ядро ставит музыку на паузу, пока слушает просьбу.
    p.music("pause", json!(null)).await;
    p.wait_log(1).await;
    assert_eq!(p.call("tool", ask(true)).await, "Перемешал.");
    assert_eq!(p.call("tool", ask(false)).await, "Включил по порядку.");
    assert_eq!(p.wait_log(3).await, ["pause", "shuffle on", "shuffle off"]);
    p.finish().await;
}

/// Повтор остаётся от прошлой музыки: в новом плейлисте он крутил бы первую песню.
#[tokio::test(flavor = "current_thread")]
async fn new_music_does_not_inherit_the_repeat() {
    let mut p = harness::start("newlist", None).await;
    p.now(r#"{"shuffle":false,"repeat":"track"}"#, "playing", 62_762);
    p.music("play_playlist", json!({"id": "spotify:playlist:p2", "query": "Дорога"})).await;
    assert_eq!(p.wait_log(3).await, ["repeat off", "shuffle off", "play spotify:playlist:p2"]);
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn shuffle_ends_the_repeat_of_one_track() {
    let mut p = harness::start("mixrepeat", None).await;
    // Первый опрос мог бы ещё застать прежнюю музыку.
    p.music("state", json!(null)).await;
    p.now(r#"{"shuffle":false,"repeat":"track"}"#, "playing", 62_762);
    assert_eq!(p.call("tool", json!({"name": "spotify_shuffle", "arguments": {"on": true}})).await, "Перемешал.");
    assert_eq!(p.wait_log(2).await, ["shuffle on", "repeat off"]);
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
async fn silent_spotify_is_asked_rarely() {
    let mut p = harness::start("idle", None).await;
    p.music("state", json!(null)).await;
    let idle = p.polls_while_asked(6000).await;
    assert!((1..=2).contains(&idle), "в тишине опросов: {idle}");
    // Заиграл с телефона, а событие потерялось: ядро всё равно узнаёт, и опрос снова частый.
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

/// Журнал 28.12, 15:54:29: музыку вернули с телефона, ядро об этом не узнало, и Джарвис остался без динамика.
#[tokio::test(flavor = "current_thread")]
async fn music_back_from_another_device_is_told() {
    let mut p = harness::start("back", None).await;
    p.playing();
    let here = std::fs::read_to_string(p.solo.join("now.json")).unwrap();
    std::fs::write(p.solo.join("now.json"), here.replacen('{', "{\"is_active\":false,", 1)).unwrap();
    p.device(false);
    p.listen(300).await;
    assert!(p.told.is_empty(), "{:?}", p.told);
    std::fs::write(p.solo.join("now.json"), here.replacen('{', "{\"is_active\":true,", 1)).unwrap();
    p.device(true);
    p.listen(500).await;
    let playing: Vec<_> = p.told.iter().map(|(m, v)| (m.as_str(), v["playing"] == true)).collect();
    assert_eq!(playing, [("music.state", true)]);
    p.finish().await;
}

/// control.sh тратит на паузу 0,4 с, под нагрузкой больше секунды, на «продолжи» — 0,9 с.
#[tokio::test(flavor = "current_thread")]
async fn pause_resume_and_next_go_straight_to_soloist() {
    let mut p = harness::start("direct", None).await;
    p.playing();
    std::fs::write(p.solo.join("scripts/control.sh"), "sleep 3\n").unwrap();
    p.music("state", json!(null)).await;
    p.music("next", json!(null)).await;
    p.wait_log(1).await;
    p.music("pause", json!(null)).await;
    let asked = std::time::Instant::now();
    while p.music("state", json!(null)).await["state"]["pcm_released"] == false {
        ms(20).await;
    }
    assert!(asked.elapsed() < Duration::from_millis(600), "{:?}", asked.elapsed());
    p.music("resume", json!(null)).await;
    p.wait_log(3).await;
    assert_eq!(p.direct(), ["next", "pause", "play"]);
    p.finish().await;
}

/// 28.12: «продолжи» открывало динамик, когда его закрывал чужой звук, и музыка шла без звука.
#[tokio::test(flavor = "current_thread")]
async fn resume_waits_until_the_speaker_is_free() {
    let mut p = harness::start("free", None).await;
    p.playing();
    p.speaker("closed");
    p.music("state", json!(null)).await;
    p.music("pause", json!(null)).await;
    p.wait_log(1).await;
    p.speaker("state: RUNNING");
    p.music("resume", json!(null)).await;
    ms(500).await;
    assert_eq!(p.direct(), ["pause"], "динамик ещё занят");
    p.speaker("closed");
    let freed = std::time::Instant::now();
    p.wait_log(2).await;
    assert_eq!(p.direct(), ["pause", "play"]);
    assert!(freed.elapsed() > Duration::from_millis(250) && freed.elapsed() < Duration::from_millis(700), "{:?}", freed.elapsed());
    p.finish().await;
}

/// Трек идёт, а динамик не играет: перезапускаем звук, но не бесконечно.
#[tokio::test(flavor = "current_thread")]
async fn silent_music_is_restarted() {
    let mut p = harness::start("mutefix", None).await;
    p.playing();
    p.speaker("state: RUNNING");
    p.polls_while_asked(3500).await;
    assert!(p.log().is_empty(), "{:?}", p.log());
    p.speaker("state: PREPARED");
    p.polls_while_asked(1200).await;
    assert!(p.log().is_empty(), "Soloist может ещё открывать динамик: {:?}", p.log());
    p.polls_while_asked(9000).await;
    assert_eq!(p.log(), ["pause", "play", "pause", "play"]);
    p.finish().await;
}

/// Журнал 28.12, 17:21: после «перемешай» музыка стояла ещё 3–11 секунд, разговор ждал продолжения.
#[tokio::test(flavor = "current_thread")]
async fn conversation_ends_after_shuffle() {
    let mut p = harness::start("shuffleend", None).await;
    let shuffle = |on: bool| json!({"name": "spotify_shuffle", "arguments": {"on": on}});
    assert_eq!(p.call("tool", shuffle(true)).await, "Spotify сейчас ничего не играет.");
    p.listen(200).await;
    assert!(p.told.is_empty(), "не вышло — человек может переспросить: {:?}", p.told);
    p.playing();
    ms(1600).await;
    for (on, said) in [(true, "Перемешал."), (false, "Включил по порядку.")] {
        let answer = p.call("tool", shuffle(on)).await;
        assert!(answer.as_str().unwrap().starts_with(said), "{answer}");
        p.listen(200).await;
        assert_eq!(p.told.pop().unwrap(), ("dialog.close".to_string(), json!({"now": false})));
    }
    p.finish().await;
}

/// Журнал 28.12, 17:03: «Алиса, дальше» переключали и мост Soloist, и Джарвис, который услышал то же слово.
#[tokio::test(flavor = "current_thread")]
async fn next_for_alice_is_left_to_her() {
    let mut p = harness::start("alicenext", None).await;
    p.playing();
    p.music("state", json!(null)).await;
    p.alice(true);
    let asked = std::time::Instant::now();
    p.music("next", json!(null)).await;
    assert!(asked.elapsed() < Duration::from_millis(500), "ядро ждать не должно: {:?}", asked.elapsed());
    ms(600).await;
    p.alice(false);
    let now = std::fs::read_to_string(p.solo.join("now.json")).unwrap();
    std::fs::write(p.solo.join("now.json"), now.replacen("5cEsFmTLxsQfKm9OOMws28", "4iRg9tHDgmRPvv56IC46Pl", 1)).unwrap();
    ms(3200).await;
    assert!(p.log().is_empty(), "{:?}", p.log());
    // Не позвали — переключаем сразу, позвали, но она не переключила — всё равно переключаем.
    p.music("next", json!(null)).await;
    ms(400).await;
    assert_eq!(p.log(), ["next"]);
    p.alice(true);
    p.music("next", json!(null)).await;
    ms(1500).await;
    assert_eq!(p.log(), ["next"]);
    assert_eq!(p.wait_log(2).await, ["next", "next"]);
    // Мосту Soloist велели не слушать голос: ждать его незачем.
    std::fs::create_dir_all(p.solo.join("data/requests")).unwrap();
    std::fs::write(p.solo.join("data/requests/mode_state"), "yandex\n").unwrap();
    p.music("next", json!(null)).await;
    ms(500).await;
    assert_eq!(p.log(), ["next", "next", "next"]);
    p.finish().await;
}

/// Две просьбы включить музыку подряд занимают Spotify надолго, а инструмент ядро ждёт 15 секунд. Не успели — честно
/// говорим об этом, и команда не догоняет потом сама.
#[tokio::test(flavor = "current_thread")]
async fn tool_does_not_wait_for_a_busy_spotify_forever() {
    let mut p = fake_spotify::plug_with("busytool", true, Trouble { slow_search: Some(Duration::from_secs(8)), ..Default::default() }).await;
    for _ in 0..2 {
        p.send("music", json!({"op": "play", "args": {"query": "небо"}})).await;
    }
    ms(300).await;
    let asked = std::time::Instant::now();
    let said = p.call("tool", json!({"name": "spotify_shuffle", "arguments": {"on": true}})).await;
    assert!(asked.elapsed() < Duration::from_secs(14), "ядро уже не ждёт: {:?}", asked.elapsed());
    assert!(said.as_str().unwrap().contains("ещё включает"), "{said}");
    p.listen(8000).await;
    assert!(!p.log().iter().any(|l| l.contains("shuffle on")), "{:?}", p.log());
    p.finish().await;
}

/// Soloist переключил трек, но ответил поздно: второй раз «дальше» не нужно.
#[tokio::test(flavor = "current_thread")]
async fn late_answer_does_not_skip_twice() {
    let mut p = harness::start("latenext", None).await;
    p.playing();
    std::fs::write(p.solo.join("mute"), "").unwrap();
    p.music("state", json!(null)).await;
    p.music("next", json!(null)).await;
    ms(1800).await;
    assert_eq!(p.log(), ["next"]);
    p.finish().await;
}

/// Напрямую не вышло — команду выполняет control.sh.
#[tokio::test(flavor = "current_thread")]
async fn control_sh_is_the_fallback() {
    let mut p = harness::start("fallback", None).await;
    std::fs::write(p.solo.join("data/ws.port"), "1").unwrap();
    p.playing();
    p.music("state", json!(null)).await;
    p.music("pause", json!(null)).await;
    assert_eq!(p.wait_log(1).await, ["pause"]);
    assert!(p.direct().is_empty());
    p.finish().await;
}

/// Журнал 28.12, 15:51:46: Soloist принял запуск, но так и не заиграл, а Джарвис уже сказал «Включил».
#[tokio::test(flavor = "current_thread")]
async fn silent_start_is_repeated_once() {
    let mut p = harness::start("silent", None).await;
    let play = format!("play {LIKED}");
    p.music("play_liked", json!({"shuffle": false})).await;
    let plays = |p: &harness::Plug| p.log().iter().filter(|l| **l == play).count();
    p.polls_while_asked(5000).await;
    assert_eq!(plays(&p), 1);
    p.polls_while_asked(9000).await;
    assert_eq!(plays(&p), 2, "{:?}", p.log());
    p.finish().await;
}

/// Issue 1: Spotify играет на телевизоре. Это не наша музыка: паузу под голос ставить нечему.
#[tokio::test(flavor = "current_thread")]
async fn music_on_another_device_is_left_alone() {
    let mut p = harness::start("elsewhere", None).await;
    p.playing();
    assert_eq!(p.music("state", json!(null)).await["state"]["playing"], true);
    // Перевели на телевизор: Soloist всё ещё пишет «играет», но активен не он.
    let now = std::fs::read_to_string(p.solo.join("now.json")).unwrap();
    std::fs::write(p.solo.join("now.json"), now.replacen("\"status\":\"playing\"", "\"status\":\"playing\",\"is_active\":false", 1)).unwrap();
    ms(1000).await;
    p.music("state", json!(null)).await;
    ms(300).await;
    let st = p.music("state", json!(null)).await["state"].clone();
    assert_eq!((&st["active"], &st["playing"]), (&json!(false), &json!(false)), "{st}");
    // Ядро останавливает источник, когда включают другой: телевизор при этом не замолкает.
    p.music("stop", json!(null)).await;
    p.music("pause", json!(null)).await;
    ms(300).await;
    assert!(p.log().is_empty(), "{:?}", p.log());
    // А явная просьба до него доходит.
    assert_eq!(p.call("command", json!("дальше")).await, json!(null), "ядро ещё следит за нами: ответит само");
    ms(4100).await;
    assert_eq!(p.call("command", json!("дальше")).await, json!({"handled": true, "answer": "Переключаю."}));
    assert_eq!(p.wait_log(1).await, ["next"]);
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
    assert_eq!(p.wait_log(2).await, ["shuffle off", format!("play {LIKED}").as_str()]);
    p.finish().await;
}

/// Лог 25.12: перемешивание оставалось от лайков, и вместо популярного у артиста играли
/// акапеллы и концертные записи. Без него Spotify начинает с «Популярных треков».
#[tokio::test(flavor = "current_thread")]
async fn artist_starts_with_popular_songs() {
    let mut p = harness::start("artist", None).await;
    p.music("play_id", json!({"id": "spotify:artist:xyz", "title": "Кино"})).await;
    assert_eq!(p.wait_log(2).await, ["shuffle off", "play spotify:artist:xyz"]);
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn track_keeps_the_shuffle_mode() {
    let mut p = harness::start("trackmode", None).await;
    p.music("play_id", json!({"id": "spotify:track:xyz", "title": "Кукушка"})).await;
    assert_eq!(p.wait_log(1).await, ["play spotify:track:xyz"]);
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn play_liked_shuffle_turns_shuffle_on() {
    let mut p = harness::start("likedsh", None).await;
    p.music("play_liked", json!({"shuffle": true})).await;
    assert_eq!(p.wait_log(2).await, ["shuffle on", format!("play {LIKED}").as_str()]);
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

/// Лог 25.12: Джарвис замолкал на полуслове. Soloist занимает динамик целиком, поэтому музыка
/// начинается, только когда Джарвис договорил.
#[tokio::test(flavor = "current_thread")]
async fn music_waits_until_the_assistant_has_finished_speaking() {
    for (op, args, sent) in [
        ("play_liked", json!({"shuffle": false}), vec!["shuffle off".to_string(), format!("play {LIKED}")]),
        ("resume", json!(null), vec!["play".to_string()]),
        ("next", json!(null), vec!["next".to_string(), "play".to_string()]),
    ] {
        let mut p = harness::start(&format!("speak{op}"), None).await;
        p.playing();
        p.music("state", json!(null)).await;
        p.talking = true;
        p.music("pause", json!(null)).await;
        p.wait_log(1).await;
        let r = p.music(op, args).await;
        assert_eq!(r["state"]["playing"], true, "{op}: {r}");
        for _ in 0..6 {
            ms(300).await;
            let st = p.music("state", json!(null)).await["state"].clone();
            assert_eq!(st["playing"], true, "{op}: ядро должно следить за Spotify: {st}");
        }
        assert_eq!(p.log(), ["pause"], "{op}: музыка заиграла поверх голоса");
        p.hush().await;
        assert_eq!(p.wait_log(1 + sent.len()).await[1..], sent, "{op}");
        p.finish().await;
    }
}

/// То же, когда до просьбы ничего не играло: о разговоре ядро сообщает уже после ответа на неё.
#[tokio::test(flavor = "current_thread")]
async fn first_song_waits_for_the_assistant_too() {
    let mut p = harness::start("speakfirst", None).await;
    p.talking = true;
    p.music("play_liked", json!({"shuffle": false})).await;
    ms(1500).await;
    assert!(p.log().is_empty(), "{:?}", p.log());
    p.hush().await;
    assert_eq!(p.wait_log(2).await, ["shuffle off", format!("play {LIKED}").as_str()]);
    p.finish().await;
}

/// «Стоп» или «пауза», пока музыка ждёт: она уже не начнётся.
#[tokio::test(flavor = "current_thread")]
async fn waiting_music_is_cancelled_by_pause_and_stop() {
    for op in ["pause", "stop"] {
        let mut p = harness::start(&format!("speak-{op}"), None).await;
        p.talking = true;
        p.music("play_liked", json!({"shuffle": false})).await;
        p.music(op, json!(null)).await;
        p.hush().await;
        ms(1500).await;
        assert!(p.log().iter().all(|l| l == "pause"), "{op}: {:?}", p.log());
        p.finish().await;
    }
}

/// Событие разговора, как его шлёт ядро.
async fn dialog(p: &mut harness::Plug, kind: &str) {
    p.call("event", json!({"type": format!("dialog.{kind}"), "ts": 1, "profile": "x", "engine": "gemini"})).await;
}

/// Разговор ещё идёт: музыка ждёт его конца, что бы ни говорила громкость.
#[tokio::test(flavor = "current_thread")]
async fn music_waits_for_the_end_of_the_dialog() {
    let mut p = harness::start("dialogplay", None).await;
    dialog(&mut p, "listening").await;
    p.music("play_liked", json!({"shuffle": false})).await;
    ms(1300).await;
    assert!(p.log().is_empty(), "{:?}", p.log());
    dialog(&mut p, "ended").await;
    assert_eq!(p.wait_log(2).await, ["shuffle off", format!("play {LIKED}").as_str()]);
    p.finish().await;
}

/// Лог 25.12, 05:11:37: после перезапуска ядро не знало, что играет Spotify, и не ставило паузу под голос.
/// То же, если музыку включили с телефона. Плагин сообщает ядру сам.
#[tokio::test(flavor = "current_thread")]
async fn core_is_told_when_spotify_starts_on_its_own() {
    let mut p = harness::start("told", None).await;
    p.listen(500).await;
    assert!(p.told.is_empty(), "Soloist молчит: {:?}", p.told);
    p.playing();
    p.event("playing");
    p.listen(500).await;
    let (method, state) = p.told.first().expect("ядро ничего не узнало");
    assert_eq!(method, "music.state");
    assert_eq!((&state["active"], &state["playing"]), (&json!(true), &json!(true)), "{state}");
    assert_eq!(state["cur"]["Title"], "ONLY POSITIVE");
    assert_eq!(p.told.len(), 1, "одно событие — одно сообщение: {:?}", p.told);
    p.event("paused");
    p.listen(300).await;
    assert_eq!(p.told.len(), 1, "пауза чужой источник не вытесняет: {:?}", p.told);
    p.finish().await;
}

/// Soloist обновили или перезапустили: плагин подключается к нему снова.
#[tokio::test(flavor = "current_thread")]
async fn events_come_back_after_soloist_restarts() {
    let mut p = harness::start("reconnect", None).await;
    p.playing();
    p.event("playing");
    p.listen(300).await;
    p.hang_up();
    let before = p.told.len();
    // После подключения Soloist сам присылает состояние.
    p.listen(3000).await;
    assert_eq!(p.told.len(), before + 1, "{:?}", p.told);
    p.finish().await;
}

/// «Стоп» от ядра: запоздалое «играет» не возвращает Spotify.
#[tokio::test(flavor = "current_thread")]
async fn late_playing_event_after_stop_is_not_told() {
    let mut p = harness::start("toldstop", None).await;
    p.playing();
    p.music("stop", json!(null)).await;
    p.event("playing");
    p.listen(500).await;
    assert!(p.told.is_empty(), "{:?}", p.told);
    p.finish().await;
}

/// Ядро шлёт запросы параллельно: «пауза» не обгоняет запуск, а состояние его не ждёт.
#[tokio::test(flavor = "current_thread")]
async fn pause_waits_for_the_start_and_state_does_not() {
    let mut p = harness::start("orders", None).await;
    p.playing();
    p.music("state", json!(null)).await;
    let control = p.solo.join("scripts/control.sh");
    let slow = format!("sleep 1\n{}", std::fs::read_to_string(&control).unwrap());
    std::fs::write(&control, slow).unwrap();
    let play = p.send("music", json!({"op":"play_liked","args":{"shuffle":false}})).await;
    ms(100).await;
    let pause = p.send("music", json!({"op":"pause","args":null})).await;
    let asked = std::time::Instant::now();
    assert_eq!(p.call("music", json!({"op":"state","args":null})).await["state"]["active"], true);
    assert!(asked.elapsed() < Duration::from_millis(600), "state ждал запуск: {:?}", asked.elapsed());
    p.reply(play).await;
    p.reply(pause).await;
    let log = p.wait_log(3).await;
    assert_eq!(log, ["shuffle off", format!("play {LIKED}").as_str(), "pause"]);
    p.finish().await;
}

/// Ядро следит за Spotify и ставит паузу само: второй не нужно.
#[tokio::test(flavor = "current_thread")]
async fn plugin_leaves_the_pause_to_the_core() {
    let mut p = harness::start("noborrow", None).await;
    p.playing();
    p.music("state", json!(null)).await;
    dialog(&mut p, "listening").await;
    ms(500).await;
    assert!(p.log().is_empty(), "{:?}", p.log());
    p.finish().await;
}

/// Лог 25.12, 05:11:53: «включи моргенштерна вперемешку» ядро отдало Алисе и оборвало ответ.
#[tokio::test(flavor = "current_thread")]
async fn named_shuffle_request_goes_to_the_model() {
    let mut p = harness::start("pass", None).await;
    assert_eq!(p.call("command", json!("включи моргенштерна вперемешку")).await, json!({"passthrough": true}));
    assert_eq!(p.call("command", json!("включи свет")).await, json!(null));
    p.finish().await;
}

/// Журнал 28.12, 17:50:57: «включи группу скриптонит» ядро приняло за умный дом и отдало Алисе, а она
/// ответила «Нет настроек Спотифай».
#[tokio::test(flavor = "current_thread")]
async fn music_requests_go_to_the_model_and_smart_home_does_not() {
    let mut p = harness::start("music-or-home", None).await;
    for music in [
        "включи группу скриптонит", "включи группу алиса", "Включи песню скриптонита", "поставь альбом 2004", "включи мою любимую",
        "включи какую-нибудь музыку", "включи певицу земфиру", "включи трек группа крови",
    ] {
        assert_eq!(p.call("command", json!(music)).await, json!({"passthrough": true}), "{music}");
    }
    for other in [
        "включи свет", "включи группу света на кухне", "включи группу ламп", "включи чайник", "включи скриптонита", "выключи группу люстр",
        "включи группу кино в яндекс музыке", "включи песню на ютубе", "включи любимый сценарий", "включи песню у алисы", "поставь любимый свет", "включи музыкальный центр",
    ] {
        assert_eq!(p.call("command", json!(other)).await, json!(null), "{other}");
    }
    p.finish().await;
}

/// Лог 28.12, 15:44:03: «какие у меня плейлисты в спотифай» ядро отдало Алисе, до инструмента не дошло.
#[tokio::test(flavor = "current_thread")]
async fn question_about_playlists_goes_to_the_model() {
    let mut p = harness::start("which", None).await;
    for ask in ["какие у меня плейлисты в спотифай", "Какие есть плейлисты?"] {
        assert_eq!(p.call("command", json!(ask)).await, json!({"passthrough": true}), "{ask}");
    }
    for other in ["какие у меня плейлисты в яндекс музыке", "какие у меня таймеры", "что такое плейлист"] {
        assert_eq!(p.call("command", json!(other)).await, json!(null), "{other}");
    }
    p.finish().await;
}

/// Ядро не сказало, говорит ли Джарвис: музыка всё равно включается.
#[tokio::test(flavor = "current_thread")]
async fn music_starts_when_the_core_sends_no_volume() {
    let mut p = harness::start("novolume", None).await;
    p.call("music", json!({"op": "play_liked", "args": {"shuffle": false}})).await;
    assert_eq!(p.wait_log(2).await.len(), 2);
    p.finish().await;
}

/// «Включи Моргенштерна вперемешку»: модель зовёт перемешивание и музыку вместе, в любом порядке.
#[tokio::test(flavor = "current_thread")]
async fn shuffle_asked_together_with_music_applies_to_it() {
    let shuffle = json!({"name": "spotify_shuffle", "arguments": {"on": true}});
    let artist = json!({"id": "spotify:artist:abc", "title": "Артист"});
    for first in [true, false] {
        let mut p = harness::start(&format!("both{first}"), None).await;
        p.talking = true;
        if first {
            p.call("tool", shuffle.clone()).await;
        }
        p.music("play_id", artist.clone()).await;
        if !first {
            p.call("tool", shuffle.clone()).await;
        }
        p.hush().await;
        assert_eq!(p.wait_log(2).await[..2], ["shuffle on", "play spotify:artist:abc"], "сначала перемешать: {first}");
        p.finish().await;
    }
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
    std::fs::write(p.solo.join("data/ws.port"), "1").unwrap();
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
        ("icon", "music"), ("main", "spotify-plugin"), ("min_core", "0.11.9"), ("homepage", "https://github.com/n3d27/yajarvis-spotify")] {
        assert_eq!(m[k], v, "{k}");
    }
    assert_eq!(m["api"], 2);
    // `music.pcm`: через него идёт звук, и им же плагин сообщает ядру «играет Spotify».
    assert_eq!(m["permissions"], json!(["music.pcm", "dialog", "network"]));
    assert_eq!(m["provides"], serde_json::json!(["music", "commands", "tools", "events"]));
    // Вход и ключи — в мастере, который открывает кнопка карточки. Здесь звук и свет, и по умолчанию всё как обычно.
    let settings: Vec<_> = m["settings"].as_array().unwrap().iter().map(|s| json!([s["key"], s["type"], s["default"]])).collect();
    assert_eq!(settings, [json!(["pause", "bool", false]), json!(["light", "select", "Всегда"]), json!(["light_from", "text", "08:00"]), json!(["light_to", "text", "23:00"])]);
    // Варианты в настройках — те же, что понимает код.
    let light = &m["settings"][1]["options"];
    let parsed: Vec<_> = light.as_array().unwrap().iter().map(|o| spotify_core::light::Light::parse(json!({"light": o}).as_object().unwrap())).collect();
    assert_eq!(parsed, [spotify_core::light::Light::Always, spotify_core::light::Light::Day(480, 1380), spotify_core::light::Light::Never]);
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

/// Настоящий сбой `play` (не таймаут Soloist): ядро не считает, что музыка играет.
#[tokio::test(flavor = "current_thread")]
async fn failed_play_is_not_reported_as_playing() {
    let mut p = harness::start("failplay", None).await;
    play_exits(&p.solo, 1);
    let r = p.music("play_liked", json!({"shuffle": false})).await;
    assert_eq!(r["state"]["playing"], true, "{r}");
    p.wait_log(2).await;
    ms(300).await;
    let st = p.music("state", json!(null)).await["state"].clone();
    assert_eq!(st["playing"], false, "{st}");
    p.finish().await;
}

/// Модель присылает «моё любимое» запросом поиска, а не `play_liked`.
#[tokio::test(flavor = "current_thread")]
async fn play_query_for_liked_plays_liked_songs() {
    let mut p = harness::start("likedq", None).await;
    let r = p.music("play", json!({"query": "моё любимое"})).await;
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(r["value"]["ID"], LIKED);
    assert_eq!(p.wait_log(2).await, ["shuffle off", format!("play {LIKED}").as_str()]);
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

/// Spotify Web API понарошку: поиск отвечает не сразу, как настоящий.
mod fake_spotify {
    use super::*;
    use jarvis_plugin_sdk::Value;
    use std::io::{BufRead, BufReader, Read, Write};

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
        /// Поиск отвечает через столько, вместо обычной половины секунды.
        pub slow_search: Option<Duration>,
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
                std::thread::sleep(trouble.slow_search.unwrap_or(Duration::from_millis(500)));
                if query.contains("type=album&") {
                    let found = if said("рови") || said("кино") { vec![json!({"uri": "spotify:album:blood", "name": "Группа крови", "artists": [{"name": "Кино"}]})] } else { vec![] };
                    return json!({"albums": {"items": found}});
                }
                if query.contains("type=artist&") {
                    return json!({"artists": {"items": [{"uri": "spotify:artist:alisa", "name": "Алиса"}]}});
                }
                let found = if said("плейлист") {
                    vec![track("namesake", "Мой плейлист", "Ангел")]
                } else if said("тарый") {
                    vec![track("old", "Старый альбом", "Другие")]
                } else if said("узык") {
                    vec![track("mirage", "Музыка нас связала", "Мираж")]
                } else if said("лиса") || said("ебо") {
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

    /// Плагин со входом и адрес его Spotify.
    pub async fn plug_at(tag: &str) -> (harness::Plug, String) {
        let url = start(Trouble::default());
        let keys = json!({"liked_uri": "", "client_id": "id", "client_secret": "secret", "refresh_token": "refresh"});
        let p = harness::start_env(tag, None, keys, &[("JARVIS_SPOTIFY_API", url.clone())]).await;
        (p, url.trim_start_matches("http://").to_string())
    }
}

use fake_spotify::{MINE, ROAD, Trouble};

/// Что плагин включал в Soloist, по порядку.
fn plays(p: &harness::Plug) -> Vec<String> {
    p.log().iter().filter_map(|l| l.strip_prefix("play ").or_else(|| l.strip_prefix("ctl play "))).map(String::from).collect()
}

/// То же, дождавшись `n` запусков: музыка ждёт, пока Джарвис договорит.
async fn wait_plays(p: &harness::Plug, n: usize) -> Vec<String> {
    let t = std::time::Instant::now();
    while plays(p).len() < n && t.elapsed().as_secs() < 5 {
        ms(50).await;
    }
    plays(p)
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
    assert_eq!(wait_plays(&p, 1).await, [ROAD]);
    let r = p.music("play_playlist", json!({"query": "дорога", "shuffle": false})).await;
    assert_eq!(r["value"]["ID"], ROAD, "{r}");
    ms(300).await;
    assert_eq!(plays(&p), [ROAD]);
    // Остановили и попросили снова — это уже новая просьба.
    p.music("stop", json!(null)).await;
    p.music("play_playlist", json!({"query": "дорога", "shuffle": false})).await;
    assert_eq!(wait_plays(&p, 2).await, [ROAD, ROAD]);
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
    assert_eq!(wait_plays(&p, 1).await, ["spotify:track:blood"]);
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
    assert_eq!(wait_plays(&p, 2).await, [MINE, ROAD]);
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
    for args in [json!({"query": "музыка"}), json!({"query": "что угодно", "autoplay": true})] {
        let r = p.music("play", args).await;
        assert_eq!((&r["value"]["ID"], &r["value"]["Title"]), (&json!("spotify:station:track:liked1"), &json!("Рекомендации")), "{r}");
    }
    p.finish().await;
    // Без входа в аккаунт рекомендовать не по чему: любимое из настроек.
    let mut p = harness::start("plain-conf", None).await;
    let r = p.music("play", json!({"query": "музыка"})).await;
    assert_eq!(r["value"]["ID"], LIKED, "{r}");
    assert_eq!(p.wait_log(2).await, ["shuffle on", format!("play {LIKED}").as_str()]);
    p.finish().await;
}

/// Лайков нет: включаем самый большой плейлист хозяина вперемешку. Просили именно любимое — говорим, что пусто.
#[tokio::test(flavor = "current_thread")]
async fn plain_music_without_likes_plays_own_playlist() {
    let mut p = fake_spotify::plug_with("nolikes", true, Trouble { no_likes: true, ..Default::default() }).await;
    let r = p.music("play", json!({"query": "музыка"})).await;
    assert_eq!((&r["value"]["ID"], &r["value"]["Title"]), (&json!(ROAD), &json!("В дорогу")), "{r}");
    assert_eq!(p.wait_log(2).await, ["shuffle on", format!("play {ROAD}").as_str()]);
    let r = p.music("play_liked", json!({"shuffle": false})).await;
    assert_eq!(r["error"], "В любимом Spotify пока пусто: поставьте лайк хотя бы одному треку.", "{r}");
    assert_eq!(plays(&p), [ROAD]);
    p.finish().await;
}

/// Слово «вперемешку» в просьбе — режим, а не часть названия.
#[tokio::test(flavor = "current_thread")]
async fn shuffle_word_is_not_searched() {
    let mut p = fake_spotify::plug("mixed", true).await;
    let r = p.music("play", json!({"query": "мой плейлист дорога вперемешку"})).await;
    assert_eq!(r["value"]["ID"], ROAD, "{r}");
    assert_eq!(p.wait_log(2).await, ["shuffle on", format!("play {ROAD}").as_str()]);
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

/// Причину отказа Джарвис говорит словами, а не «spotify token: HTTP 400».
#[tokio::test(flavor = "current_thread")]
async fn trouble_with_the_login_is_said_in_words() {
    let cases = [
        ("invalid_grant", "Вход в Spotify устарел. Войдите ещё раз: в панели откройте Настройки, Плагины, Spotify."),
        ("invalid_client", "Spotify не принимает ключи приложения. Проверьте их: в панели откройте Настройки, Плагины, Spotify."),
    ];
    for (error, said) in cases {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut s, _)) = server.accept().await {
                let _ = s.read(&mut [0; 4096]).await;
                let mut rest = Vec::new();
                let body = json!({"error": error}).to_string();
                let reply = format!("HTTP/1.1 400 X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(reply.as_bytes()).await;
                // Запрос мог прийти двумя частями: закрыть, не дочитав, значит оборвать и ответ.
                let _ = s.shutdown().await;
                let _ = s.read_to_end(&mut rest).await;
            }
        });
        let keys = json!({"liked_uri": "", "client_id": "id", "client_secret": "secret", "refresh_token": "refresh"});
        let mut p = harness::start_env(error, None, keys, &[("JARVIS_SPOTIFY_API", url)]).await;
        p.playing();
        assert_eq!(p.music("play_liked", json!({"shuffle": false})).await["error"], said);
        assert_eq!(p.music("like", json!({"on": true, "id": "spotify:track:T1"})).await["error"], said);
        p.finish().await;
    }
}

/// В настройках VPN включили «Spotify»: поиск, лайки и вход идут через него. VPN сломался — говорим об этом, а не идём в обход.
#[tokio::test(flavor = "current_thread")]
async fn requests_go_through_the_vpn() {
    let (mut p, spotify) = fake_spotify::plug_at("vpn").await;
    let vpn = vpn::Vpn::start(spotify.clone()).await;
    let r = p.music("play", json!({"query": "мой плейлист дорога"})).await;
    assert_eq!(r["value"]["ID"], ROAD, "{r}");
    assert!(vpn.asked().is_empty());
    p.route = vpn.route();
    p.listen(2500).await;
    let r = p.music("play", json!({"query": "группа крови"})).await;
    assert_eq!(r["value"]["ID"], "spotify:track:blood", "{r}");
    assert!(!vpn.asked().is_empty() && vpn.asked().iter().all(|a| *a == spotify), "{:?}", vpn.asked());
    p.route = json!({"error": "плагин VPN запускается"});
    p.listen(2500).await;
    let r = p.music("play", json!({"query": "звезда по имени солнце"})).await;
    assert_eq!(r["error"], "VPN Джарвиса не работает: плагин VPN запускается.", "{r}");
    p.finish().await;
}

/// Звук Soloist качает сам, а прокси узнаёт только при запуске. Без VPN плагин его не трогает, а с VPN
/// перезапускает один раз и не посреди музыки.
#[tokio::test(flavor = "current_thread")]
async fn soloist_goes_through_the_vpn() {
    let mut p = harness::start("vpn-sound", None).await;
    p.boot_soloist("");
    p.playing();
    p.listen(2500).await;
    let vpn = vpn::Vpn::start("127.0.0.1:9".into()).await;
    p.route = vpn.route();
    p.listen(4500).await;
    assert!(p.starts().is_empty(), "музыка играет");
    p.now("{}", "paused", 1000);
    p.listen(5000).await;
    let starts = p.starts();
    assert_eq!(starts.len(), 1);
    assert!(starts[0].starts_with("socks5h://soloist:") && starts[0].contains("@127.0.0.1:"), "{starts:?}");
    p.listen(3000).await;
    assert_eq!(p.starts().len(), 1);
    p.finish().await;
}

/// `start.sh` не передаёт окружение плееру: перезапускать его вечно бесполезно.
#[tokio::test(flavor = "current_thread")]
async fn deaf_start_script_is_not_repeated_forever() {
    let mut p = harness::start("vpn-deaf", None).await;
    p.boot_soloist("unset ALL_PROXY");
    p.route = vpn::Vpn::start("127.0.0.1:9".into()).await.route();
    p.listen(11_000).await;
    assert_eq!(p.starts(), ["", ""]);
    p.finish().await;
}

/// Петля в прошивке есть, но не загружается. Настоящий `start.sh` работает дольше, чем плагин между двумя проверками,
/// и счёт попыток начинался заново: Soloist перезапускался без конца, около десяти раз в минуту.
#[tokio::test(flavor = "current_thread")]
async fn slow_start_script_is_not_repeated_forever() {
    let mut p = harness::start("slowstart", None).await;
    p.boot_soloist("sleep 4");
    p.has_loop_module();
    p.now("{}", "paused", 1000);
    p.listen(27_000).await;
    assert_eq!(p.starts().len(), 2);
    p.finish().await;
}

/// Звук идёт через ядро: на время голоса ядро приглушает музыку громкостью и паузу не ставит.
#[tokio::test(flavor = "current_thread")]
async fn sound_through_the_core_is_ducked_instead_of_paused() {
    let capture = std::env::temp_dir().join(format!("spotify-capture-{}.sh", std::process::id()));
    // Как loopback: 20 мс звука (0x0101) каждые 20 мс.
    std::fs::write(&capture, "head -c 3840 /dev/zero | tr '\\0' '\\1' > \"$0.pcm\"\nwhile cat \"$0.pcm\"; do sleep 0.02; done\n").unwrap();
    let env = [("JARVIS_SPOTIFY_CAPTURE", format!("sh {}", capture.display())), ("JARVIS_SPOTIFY_APLAY", "false".to_string())];
    let mut p = harness::start_env("mixed", None, json!({}), &env).await;
    p.playing();
    let t = std::time::Instant::now();
    let mut st = p.music("state", json!(null)).await["state"].clone();
    while st["mixed"] != true || st["playing"] != true {
        assert!(t.elapsed().as_secs() < 5, "{st}");
        ms(50).await;
        st = p.music("state", json!(null)).await["state"].clone();
    }
    assert!(p.told.iter().any(|(m, c)| m == "music.pcm" && c["first"] == true && !c["pcm"].as_str().unwrap().is_empty()));
    // Пауза человека по-прежнему останавливает музыку.
    let st = p.music("pause", json!(null)).await["state"].clone();
    assert_eq!((st["paused"].clone(), st["pcm_released"].clone()), (json!(true), json!(null)), "{st}");
    assert_eq!(p.wait_log(1).await, ["pause"]);
    p.finish().await;
    let _ = std::fs::remove_file(capture.with_extension("sh.pcm"));
    let _ = std::fs::remove_file(capture);
}

/// Issue #12: просили альбом, а включалась песня с тем же названием. Слово «album» модель пишет и по-английски.
#[tokio::test(flavor = "current_thread")]
async fn album_is_not_a_song_of_the_same_name() {
    let mut p = fake_spotify::plug("album", false).await;
    for q in ["альбом Группа крови", "album Группа крови", "Группа крови Кино альбом"] {
        let r = p.music("play", json!({"query": q})).await;
        assert_eq!(r["value"]["ID"], "spotify:album:blood", "{q}: {r}");
    }
    let r = p.music("play", json!({"query": "группа крови"})).await;
    assert_eq!(r["value"]["ID"], "spotify:track:blood", "{r}");
    let r = p.music("play", json!({"query": "Кино album"})).await;
    assert_eq!(r["value"]["ID"], "spotify:album:blood", "любой альбом Кино: {r}");
    // Такого альбома нет: так и говорим, а не включаем песню или другой альбом.
    for q in ["альбом Небо", "альбом Кино Червячки"] {
        let r = p.music("play", json!({"query": q})).await;
        assert_eq!(r["error"], format!("В Spotify не нашёл «{q}»."), "{r}");
    }
    for q in ["старый альбом", "песню Старый альбом", "Старый альбом Другие"] {
        let r = p.music("play", json!({"query": q})).await;
        assert_eq!(r["value"]["ID"], "spotify:track:old", "песня так называется: {r}");
    }
    p.finish().await;
}

/// Живая проверка 02.01: «включи альбом Последний герой» модель передала в `play_music` без слова «альбом», и заиграла песня.
#[tokio::test(flavor = "current_thread")]
async fn album_tool_plays_an_album_and_ends_the_conversation() {
    let mut p = fake_spotify::plug("albumtool", false).await;
    let album = |name: &str| json!({"name": "spotify_album", "arguments": {"album": name}});
    assert_eq!(p.call("tool", album("Кино Группа крови")).await, "Включаю альбом Кино — Группа крови.");
    assert_eq!(wait_plays(&p, 1).await, ["spotify:album:blood"]);
    p.listen(300).await;
    assert_eq!(p.told.pop().unwrap(), ("dialog.close".to_string(), json!({"now": false})));
    let closed = p.told.iter().filter(|(m, _)| m == "dialog.close").count();
    assert_eq!(p.call("tool", album("Небо")).await, "В Spotify не нашёл «альбом Небо».");
    p.listen(300).await;
    assert_eq!(p.told.iter().filter(|(m, _)| m == "dialog.close").count(), closed, "не нашли — человек скажет другой");
    assert_eq!(plays(&p).len(), 1);
    p.finish().await;
}

/// Живая проверка 02.01: после «перемотай на две минуты» Джарвис ещё восемь секунд слушал.
#[tokio::test(flavor = "current_thread")]
async fn seek_is_silent_and_pause_does_not_end_the_conversation() {
    let mut p = harness::start("seekclose", None).await;
    p.playing();
    p.music("state", json!(null)).await;
    p.music("pause", json!(null)).await;
    p.listen(300).await;
    let closed = |p: &harness::Plug| p.told.iter().filter(|(m, _)| m == "dialog.close").count();
    assert_eq!(closed(&p), 0, "паузу ставит и само ядро, пока слушает");
    p.music("repeat", json!({"on": true})).await;
    p.listen(300).await;
    assert_eq!(p.told.pop().unwrap(), ("dialog.close".to_string(), json!({"now": false})), "повтора не слышно: пусть скажет");
    p.music("seek", json!({"delta": 120})).await;
    p.listen(300).await;
    assert_eq!(p.told.pop().unwrap(), ("dialog.close".to_string(), json!({"now": true})), "перемотку слышно и без слов");
    p.finish().await;
}

/// Живая проверка 02.01, Soloist 1.6.5: на касание паузу ставит Джарвис, а мост Soloist тут же её снимает.
#[tokio::test(flavor = "current_thread")]
async fn bridge_leaves_the_buttons_to_jarvis() {
    let mut p = harness::start_with("buttons", None, json!({"pause": true})).await;
    p.boot_soloist("export APULSE_DIAG=0");
    // VPN у Soloist уже есть: свой повод для перезапуска у кнопок должен остаться.
    p.route = vpn::Vpn::start("127.0.0.1:9".into()).await.route();
    p.now("{}", "paused", 1000);
    p.listen(5000).await;
    let conf = p.solo.join("spotify_api.conf");
    assert_eq!((p.starts().len(), conf.exists()), (1, false), "старый мост настройки не знает");
    std::fs::write(p.solo.join("bin/soloist-bridge"), "HARDWARE_BUTTONS=").unwrap();
    std::fs::write(p.solo.join("version"), "v1.6.5\n").unwrap();
    p.listen(5000).await;
    assert!(std::fs::read_to_string(&conf).unwrap().contains("HARDWARE_BUTTONS=\"off\""));
    assert_eq!(p.starts().len(), 2, "мост читает настройку только при запуске");
    p.listen(5000).await;
    assert_eq!(p.starts().len(), 2);
    p.call("uninstall", json!(null)).await;
    assert!(!conf.exists());
    assert_eq!(p.starts().len(), 3);
    p.finish().await;
}

/// Живая проверка 02.01: пока VPN «применяет настройки», Soloist перезапускался мимо него, а потом ещё раз уже через него.
#[tokio::test(flavor = "current_thread")]
async fn soloist_never_restarts_past_a_vpn_that_is_not_ready() {
    let mut p = harness::start_with("vpnwait", None, json!({"pause": true})).await;
    p.boot_soloist("export APULSE_DIAG=0");
    p.now("{}", "paused", 1000);
    std::fs::write(p.solo.join("bin/soloist-bridge"), "HARDWARE_BUTTONS=").unwrap();
    std::fs::write(p.solo.join("version"), "v1.6.5\n").unwrap();
    p.route = json!({"error": "VPN применяет настройки"});
    p.listen(7000).await;
    assert!(p.starts().is_empty(), "{:?}", p.starts());
    p.route = vpn::Vpn::start("127.0.0.1:9".into()).await.route();
    p.listen(7000).await;
    let starts = p.starts();
    assert!(starts.len() == 1 && starts[0].starts_with("socks5h://soloist:"), "{starts:?}");
    p.finish().await;
}

/// Под голосом музыка тише, а не на паузе: плагин сам пускает звук Soloist через петлю. Кому нужна пауза, включает
/// её в настройках, и всё возвращается как было.
#[tokio::test(flavor = "current_thread")]
async fn music_is_ducked_unless_pause_is_chosen() {
    let mut p = harness::start("duck", None).await;
    p.boot_soloist("export APULSE_DIAG=0");
    p.has_loop();
    let before = std::fs::read_to_string(p.solo.join("start.sh")).unwrap();
    p.playing();
    p.listen(4000).await;
    assert!(p.starts().is_empty(), "музыка играет");
    p.now("{}", "paused", 1000);
    p.listen(5000).await;
    assert_eq!((p.starts().len(), p.plays_into().as_str()), (1, "jarvis_spotify"));
    // Динамик общий: уступать его Алисе не нужно, а приглушает музыку ядро, один раз, а не вместе с мостом.
    assert_eq!(p.soloist_env("APULSE_YIELD_PATH"), "/tmp/soloist.yield.disabled");
    assert_eq!(p.soloist_env("SOLOIST_DUCK_PATH"), "/tmp/soloist_duck.disabled");
    assert!(std::fs::read_to_string(p.solo.join("jarvis-alsa.conf")).unwrap().contains("hw:Loopback,0,0"));
    let start = std::fs::read_to_string(p.solo.join("start.sh")).unwrap();
    assert_eq!(start.matches("jarvis-alsa.conf").count(), 2, "{start}");
    // Вставка от прошлой версии плагина: обновляется, и Soloist узнаёт о новом.
    let old = start.replace("export APULSE_YIELD_PATH=/tmp/soloist.yield.disabled SOLOIST_DUCK_PATH=/tmp/soloist_duck.disabled SOLOIST_DMIX_FIX=0\n", "true\n");
    assert_ne!(old, start);
    std::fs::write(p.solo.join("start.sh"), old).unwrap();
    p.listen(4000).await;
    assert_eq!(std::fs::read_to_string(p.solo.join("start.sh")).unwrap(), start);
    // Конфиг положила другая версия плагина, с другими словами в первой строке: он всё равно наш.
    let conf = p.solo.join("jarvis-alsa.conf");
    let text = std::fs::read_to_string(&conf).unwrap();
    std::fs::write(&conf, format!("# Создан плагином Spotify для YaJarvis: по-другому.\n{}", text.split_once('\n').unwrap().1)).unwrap();
    let mut pause = p.settings.clone();
    pause["pause"] = json!(true);
    p.call("configure", pause).await;
    p.listen(5000).await;
    assert_eq!((p.starts().len(), p.plays_into().as_str()), (2, ""));
    assert!(!p.solo.join("jarvis-alsa.conf").exists());
    assert_eq!(std::fs::read_to_string(p.solo.join("start.sh")).unwrap(), before, "start.sh прежний");
    p.finish().await;
}

/// Станция Мини 1, жалоба 30.12: 0.3.7 и 0.3.8 пустили звук через петлю, а играть его там нечем, и вместо музыки
/// тишина. Там Soloist играет сам, как раньше, а сделанное прошлой версией плагин убирает.
#[tokio::test(flavor = "current_thread")]
async fn mini1_plays_without_the_loop() {
    let mut p = harness::start("mini1", None).await;
    p.boot_soloist("export APULSE_DIAG=0");
    p.has_loop();
    let before = std::fs::read_to_string(p.solo.join("start.sh")).unwrap();
    p.now("{}", "paused", 1000);
    p.listen(5000).await;
    assert_eq!((p.starts().len(), p.plays_into().as_str()), (1, "jarvis_spotify"), "так было в 0.3.8");
    // Обновили плагин, пока музыка «играла» в тишине: ждать паузы незачем.
    p.playing();
    p.is_mini1();
    p.listen(5000).await;
    assert_eq!((p.starts().len(), p.plays_into().as_str()), (2, ""));
    assert!(!p.solo.join("jarvis-alsa.conf").exists());
    assert_eq!(std::fs::read_to_string(p.solo.join("start.sh")).unwrap(), before);
    p.listen(4000).await;
    assert_eq!(p.starts().len(), 2);
    p.finish().await;
}

/// Обновили плагин на Мини 1, а VPN для Spotify включён. Пока ядро не сказало, какой дорогой идти, Soloist не трогаем:
/// иначе он запускался мимо VPN.
#[tokio::test(flavor = "current_thread")]
async fn soloist_is_not_restarted_before_the_road_is_known() {
    let mut p = harness::start("mini1vpn", None).await;
    p.boot_soloist("");
    p.is_mini1();
    std::fs::write(p.root.join("sys/proc/4000/environ"), "PATH=/bin\0APULSE_PLAYBACK_DEVICE=jarvis_spotify\0").unwrap();
    p.playing();
    ms(5000).await;
    assert!(p.starts().is_empty(), "ядро ещё молчит: {:?}", p.starts());
    p.route = vpn::Vpn::start("127.0.0.1:9".into()).await.route();
    p.listen(6000).await;
    let starts = p.starts();
    assert_eq!(starts.len(), 1, "{starts:?}");
    assert!(starts[0].starts_with("socks5h://soloist:"), "{starts:?}");
    assert_eq!(p.plays_into(), "");
    p.finish().await;
}

/// Ночью кольцо моргало под Spotify и мешало спать. Настройка гасит его штатным выключателем моста Soloist.
#[tokio::test(flavor = "current_thread")]
async fn ring_goes_dark_when_asked() {
    let mut p = harness::start("light", None).await;
    let led = p.solo.join("data/requests/led");
    std::fs::create_dir_all(led.parent().unwrap()).unwrap();
    p.listen(6000).await;
    assert!(!led.exists(), "по умолчанию свет не трогаем");
    let mut dark = p.settings.clone();
    dark["light"] = json!("Никогда");
    p.call("configure", dark).await;
    p.listen(6000).await;
    assert_eq!(std::fs::read_to_string(&led).unwrap(), "off\n");
    p.finish().await;
}

/// Issue 13, Станция Миди: пакет Soloist 1.6.3 включает там `SOLOIST_DMIX_FIX`, а с ней наша петля не открывается
/// («File descriptor in bad state»), и вместо музыки тишина. Диагностику звука люди тоже включают сами.
#[tokio::test(flavor = "current_thread")]
async fn loop_opens_on_a_midi_station() {
    // Свежий `start.sh` ставит переменную в начале, а обновление Soloist с 1.6.2 дописывает её перед самым запуском.
    // Там же у старых пакетов и своя `APULSE_YIELD_PATH`, на любой Станции.
    let fresh = "export SOLOIST_DMIX_FIX=1\nexport APULSE_DIAG=1";
    let updated = "export APULSE_DIAG=0\nexport APULSE_YIELD_PATH=/tmp/soloist.yield\nexport SOLOIST_DMIX_FIX=1";
    for (tag, start) in [("midi", fresh), ("midi-updated", updated)] {
        loop_opens_with(tag, start).await;
    }
}

async fn loop_opens_with(tag: &str, start: &str) {
    let mut p = harness::start(tag, None).await;
    p.boot_soloist(start);
    p.has_loop();
    let before = std::fs::read_to_string(p.solo.join("start.sh")).unwrap();
    p.now("{}", "paused", 1000);
    p.listen(5000).await;
    assert_eq!((p.plays_into().as_str(), p.soloist_env("SOLOIST_DMIX_FIX").as_str()), ("jarvis_spotify", "0"));
    assert_eq!(p.soloist_env("APULSE_YIELD_PATH"), "/tmp/soloist.yield.disabled");
    p.listen(4000).await;
    assert_eq!(p.starts().len(), 1, "перезапускает один раз");
    // Первая 0.3.7 ставила вставку раньше, и её перебивали: она переезжает.
    let now = std::fs::read_to_string(p.solo.join("start.sh")).unwrap();
    let (from, to) = (now.find("# Плагин Spotify").unwrap(), now.find("nohup true").unwrap());
    let block = now[from..to].to_string();
    std::fs::write(p.solo.join("start.sh"), format!("{block}{}", now.replace(&block, ""))).unwrap();
    p.listen(4000).await;
    assert_eq!(std::fs::read_to_string(p.solo.join("start.sh")).unwrap(), now);
    // Паузе вместо приглушения эта переменная нужна по-прежнему: возвращаем как было.
    let mut pause = p.settings.clone();
    pause["pause"] = json!(true);
    p.call("configure", pause).await;
    p.listen(5000).await;
    assert_eq!((p.plays_into().as_str(), p.soloist_env("SOLOIST_DMIX_FIX").as_str()), ("", "1"));
    assert_eq!(std::fs::read_to_string(p.solo.join("start.sh")).unwrap(), before, "start.sh прежний");
    p.finish().await;
}

/// Плагин удаляют, а Soloist остаётся: без плагина петлю никто не слушает, а прокси не работает. Перед удалением
/// плагин возвращает всё как было, и Spotify играет сам.
#[tokio::test(flavor = "current_thread")]
async fn soloist_plays_on_its_own_after_the_plugin_is_removed() {
    let mut p = harness::start("removed", None).await;
    p.boot_soloist("export APULSE_DIAG=0");
    p.has_loop();
    let before = std::fs::read_to_string(p.solo.join("start.sh")).unwrap();
    p.route = vpn::Vpn::start("127.0.0.1:9".into()).await.route();
    p.now("{}", "paused", 1000);
    p.listen(7000).await;
    assert_eq!(p.plays_into(), "jarvis_spotify");
    assert!(p.soloist_env("ALL_PROXY").starts_with("socks5h://"), "{:?}", p.starts());
    let starts = p.starts().len();
    p.call("uninstall", json!(null)).await;
    assert_eq!((p.starts().len(), p.plays_into().as_str(), p.soloist_env("ALL_PROXY").as_str()), (starts + 1, "", ""));
    assert!(!p.solo.join("jarvis-alsa.conf").exists());
    assert_eq!(std::fs::read_to_string(p.solo.join("start.sh")).unwrap(), before, "start.sh прежний");
    // И до самого конца ничего не меняет обратно.
    p.listen(4000).await;
    assert_eq!((p.starts().len(), p.plays_into().as_str()), (starts + 1, ""));
    p.finish().await;
}

/// Часы на колонке показывают время трека. Ответ прошлого опроса старше секунды, и время отставало (живая проверка 02.01).
#[tokio::test(flavor = "current_thread")]
async fn track_time_does_not_lag_behind() {
    let mut p = harness::start("clock", None).await;
    p.playing();
    let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();
    let now = std::fs::read_to_string(p.solo.join("now.json")).unwrap();
    std::fs::write(p.solo.join("now.json"), now.replacen("1700000000000", &unix.to_string(), 1).replacen("\"speed\":0", "\"speed\":1", 1)).unwrap();
    p.music("state", json!(null)).await;
    ms(700).await;
    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();
    let pos = p.music("state", json!(null)).await["state"]["pos"].as_f64().unwrap();
    let want = 62.762 + (at - unix) as f64 / 1000.0;
    assert!((pos - want).abs() < 0.15, "{pos} вместо {want}");
    p.finish().await;
}

/// Плагин погасил огоньки моста: при удалении он их зажигает.
#[tokio::test(flavor = "current_thread")]
async fn light_follows_the_setting_and_comes_back_after_removal() {
    let mut p = harness::start_with("light", None, json!({"pause": true})).await;
    let requests = p.solo.join("data/requests");
    std::fs::create_dir_all(&requests).unwrap();
    // Мост: читает слово и запоминает.
    let r = requests.clone();
    let bridge = tokio::spawn(async move {
        loop {
            if let Ok(word) = std::fs::read_to_string(r.join("led")) {
                std::fs::remove_file(r.join("led")).unwrap();
                let (lamp, state) = match word.trim() {
                    "f0" => ("led_fx_state", "off"),
                    "f1" => ("led_fx_state", "on"),
                    word => ("led_state", if word == "off" { "off" } else { "on" }),
                };
                std::fs::write(r.join(lamp), state).unwrap();
            }
            ms(20).await;
        }
    });
    let lamps = || ["led_state", "led_fx_state"].map(|f| std::fs::read_to_string(requests.join(f)).unwrap_or_default());
    p.listen(500).await;
    assert_eq!(lamps(), ["", ""], "по умолчанию не трогаем");
    let mut dark = p.settings.clone();
    dark["light"] = json!("Никогда");
    p.call("configure", dark).await;
    p.listen(1000).await;
    assert_eq!(lamps(), ["off", "off"]);
    p.call("uninstall", json!(null)).await;
    assert_eq!(lamps(), ["on", "on"]);
    bridge.abort();
    p.finish().await;
}

/// Soloist и так играет сам: перед удалением плагина его незачем прерывать.
#[tokio::test(flavor = "current_thread")]
async fn removing_the_plugin_leaves_an_untouched_soloist_alone() {
    let mut p = harness::start_with("removed-plain", None, json!({"pause": true})).await;
    p.boot_soloist("export APULSE_DIAG=0");
    p.has_loop();
    p.playing();
    p.call("uninstall", json!(null)).await;
    assert!(p.starts().is_empty());
    p.finish().await;
}

/// Петлю настроили руками по инструкции: плагин её не трогает. А без петли в прошивке не делаем ничего.
#[tokio::test(flavor = "current_thread")]
async fn handmade_loop_is_kept_and_firmware_without_it_is_left_alone() {
    let mut p = harness::start("handmade", None).await;
    p.boot_soloist("export APULSE_PLAYBACK_DEVICE=jarvis_spotify");
    std::fs::write(p.solo.join("jarvis-alsa.conf"), "pcm hw:Loopback,0,0").unwrap();
    p.listen(4500).await;
    assert_eq!(std::fs::read_to_string(p.solo.join("jarvis-alsa.conf")).unwrap(), "pcm hw:Loopback,0,0");
    assert!(p.starts().is_empty());
    p.finish().await;

    let mut p = harness::start("noloop", None).await;
    p.boot_soloist("export APULSE_DIAG=0");
    p.listen(4500).await;
    assert!(p.starts().is_empty() && !p.solo.join("jarvis-alsa.conf").exists());
    p.finish().await;
}

/// Со звуком через плагин динамик общий: «продолжи» не ждёт, пока договорят Джарвис или Алиса.
#[tokio::test(flavor = "current_thread")]
async fn resume_does_not_wait_for_a_shared_speaker() {
    let env = [("JARVIS_SPOTIFY_CAPTURE", "sleep 60".to_string()), ("JARVIS_SPOTIFY_APLAY", "false".to_string())];
    let mut p = harness::start_env("shared", None, json!({}), &env).await;
    p.playing();
    p.now("{}", "paused", 1000);
    p.speaker("state: RUNNING");
    p.listen(500).await;
    let t = std::time::Instant::now();
    p.music("resume", json!(null)).await;
    while p.direct().is_empty() && t.elapsed().as_millis() < 900 {
        ms(20).await;
    }
    assert_eq!(p.direct(), ["play"], "ждал динамик");
    p.finish().await;
}

/// Звук Soloist и `aplay` для тестов громкости: 20 мс отсчётов 0x1010 каждые 20 мс, пока музыка не выключена.
/// Плагин закрыл вход, и скрипт выходит сам: иначе он крутился бы и после тестов.
struct Tone(std::path::PathBuf);

impl Tone {
    fn new(tag: &str) -> Tone {
        let dir = std::env::temp_dir().join(format!("spotify-tone-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("capture.sh"), "head -c 3840 /dev/zero | tr '\\0' '\\20' > \"$0.pcm\"\n\
            while :; do if [ -e \"$0.off\" ]; then head -c 3840 /dev/zero; else cat \"$0.pcm\"; fi || exit; sleep 0.02; done\n").unwrap();
        std::fs::write(dir.join("aplay.sh"), "cat > /dev/null\n").unwrap();
        Tone(dir)
    }
    fn env(&self) -> [(&'static str, String); 2] {
        let run = |file: &str| format!("sh {}", self.0.join(file).display());
        [("JARVIS_SPOTIFY_CAPTURE", run("capture.sh")), ("JARVIS_SPOTIFY_APLAY", run("aplay.sh"))]
    }
    fn on(&self, on: bool) {
        let off = self.0.join("capture.sh.off");
        if on { std::fs::remove_file(off).unwrap() } else { std::fs::write(off, "").unwrap() }
    }
}

impl Drop for Tone {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Громкость последнего отсчёта, который плагин отдал ядру.
fn loud(p: &harness::Plug) -> f64 {
    use base64::Engine;
    let pcm = p.told.iter().rev().find(|(m, c)| m == "music.pcm" && !c["pcm"].as_str().unwrap().is_empty()).unwrap().1["pcm"].clone();
    let raw = base64::engine::general_purpose::STANDARD.decode(pcm.as_str().unwrap()).unwrap();
    i16::from_le_bytes([raw[raw.len() - 2], raw[raw.len() - 1]]) as f64 / 0x1010 as f64
}

/// Ядро приглушает музыку под Алису лишь на пару секунд, а рассказывать она может долго. Пока мост Soloist
/// отмечает, что она занята, плагин держит музыку тихой сам.
#[tokio::test(flavor = "current_thread")]
async fn music_stays_quiet_while_alice_speaks() {
    let tone = Tone::new("hush");
    let mut p = harness::start_env("hush", None, json!({}), &tone.env()).await;
    p.playing();
    p.listen(1500).await;
    let full = loud(&p);
    assert!(full > 0.4, "{full}");
    p.alice(true);
    p.listen(1500).await;
    let hushed = loud(&p);
    assert!(hushed < full * 0.3 && hushed > full * 0.1, "{full} → {hushed}");
    // Джарвис заговорил вместе с ней: тише один раз, а не дважды.
    p.volume(0.115).await;
    p.listen(1200).await;
    assert!((loud(&p) - 0.115).abs() < 0.03, "{}", loud(&p));
    p.volume(0.5225).await;
    // Мост снимает отметку через 30 с, а Алиса ещё говорит: к микшеру подключён не только плагин.
    p.mixer_users(2);
    p.alice(false);
    p.listen(1800).await;
    assert!(loud(&p) < 0.2, "{}", loud(&p));
    p.mixer_users(1);
    p.listen(2500).await;
    assert!(loud(&p) > 0.45, "{}", loud(&p));
    // Без Алисы чужой звук музыку не приглушает: это забота ядра.
    p.mixer_users(2);
    p.listen(1000).await;
    assert!(loud(&p) > 0.45, "{}", loud(&p));
    p.finish().await;
}

/// На Миди к микшеру всегда подключён системный процесс. Это не Алиса: договорила — музыка возвращается.
#[tokio::test(flavor = "current_thread")]
async fn music_comes_back_where_the_mixer_is_always_taken() {
    let tone = Tone::new("taken");
    let mut p = harness::start_env("taken", None, json!({}), &tone.env()).await;
    p.mixer_users(2);
    p.playing();
    p.listen(2500).await;
    let full = loud(&p);
    p.alice(true);
    p.listen(1000).await;
    assert!(loud(&p) < full * 0.3, "{full} → {}", loud(&p));
    // Алиса заговорила отдельным потоком и ещё говорит, а отметку мост уже снял.
    p.mixer_users(3);
    p.alice(false);
    p.listen(1500).await;
    assert!(loud(&p) < full * 0.3, "{}", loud(&p));
    p.mixer_users(2);
    p.listen(2500).await;
    assert!(loud(&p) > full * 0.8, "{full} → {}", loud(&p));
    p.finish().await;
}

/// Там же, но Алису спросили сразу после паузы: плагин от микшера уже отключился и сам себя не считает.
#[tokio::test(flavor = "current_thread")]
async fn question_right_after_a_pause_does_not_leave_music_quiet() {
    let tone = Tone::new("gate");
    let mut p = harness::start_env("gate", None, json!({}), &tone.env()).await;
    p.mixer_users(2);
    p.playing();
    p.listen(3000).await;
    let full = loud(&p);
    tone.on(false);
    p.listen(1600).await;
    p.mixer_users(1);
    p.listen(1300).await;
    p.alice(true);
    p.mixer_users(2);
    p.listen(2000).await;
    p.alice(false);
    p.mixer_users(1);
    p.listen(200).await;
    tone.on(true);
    p.listen(100).await;
    p.mixer_users(2);
    p.listen(4000).await;
    assert!(loud(&p) > full * 0.8, "{full} → {}", loud(&p));
    p.finish().await;
}

/// Микшер Яндекса не чистит место убитого плеера: следующий звук виснет, колонка молчит. Поэтому `aplay`
/// заканчивает сам, даже когда ядро убивает плагин со всей его группой процессов.
#[tokio::test(flavor = "current_thread")]
async fn player_leaves_the_mixer_when_the_plugin_is_killed() {
    let dir = std::env::temp_dir().join(format!("spotify-killed-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (capture, aplay) = (dir.join("capture.sh"), dir.join("aplay.sh"));
    std::fs::write(&capture, "while :; do head -c 3840 /dev/zero | tr '\\0' '\\20' || exit; sleep 0.02; done\n").unwrap();
    std::fs::write(&aplay, "trap : INT\necho > \"$0.plays\"\ncat > /dev/null\necho > \"$0.left\"\n").unwrap();
    let env = [("JARVIS_SPOTIFY_CAPTURE", format!("sh {}", capture.display())), ("JARVIS_SPOTIFY_APLAY", format!("sh {}", aplay.display()))];
    let mut p = harness::start_env("killed", None, json!({}), &env).await;
    p.playing();
    p.listen(1500).await;
    assert!(dir.join("aplay.sh.plays").exists());
    assert!(!dir.join("aplay.sh.left").exists());
    p.killed().await;
    ms(1000).await;
    assert!(dir.join("aplay.sh.left").exists(), "aplay убит и не отцепился от микшера");
    let _ = std::fs::remove_dir_all(dir);
}

/// Журнал 30.12, 00:09:19: «включи спотифай» ядро отдало Алисе как команду умного дома, и музыка осталась на паузе.
#[tokio::test(flavor = "current_thread")]
async fn turning_spotify_on_continues_the_paused_track() {
    let mut p = harness::start("open-paused", None).await;
    p.now("{}", "paused", 1000);
    let r = p.call("command", json!("включи мой спотифай")).await;
    assert_eq!((&r["handled"], &r["answer"]), (&json!(true), &json!("Продолжаю в Spotify.")), "{r}");
    assert_eq!(r["state"]["active"], json!(true), "ядро следит за Spotify: {r}");
    p.wait_log(1).await;
    ms(300).await;
    assert_eq!(p.log(), ["play"], "тот же трек, без нового поиска");
    p.finish().await;
}

/// Журнал 30.12, 02:21: голосом та же просьба приходит от модели, и она звала `play_music` с запросом «музыка»:
/// вместо песни на паузе включались рекомендации. Теперь у неё есть свой инструмент.
#[tokio::test(flavor = "current_thread")]
async fn assistant_can_turn_spotify_on() {
    let resume = json!({"name": "spotify_resume", "arguments": {}});
    let mut p = harness::start("opentool", None).await;
    p.now("{}", "paused", 1000);
    assert_eq!(p.call("tool", resume.clone()).await, "Продолжаю в Spotify.");
    // Модель заодно позвала и `play_music`: просьба одна, песню она не меняет.
    let r = p.music("play", json!({"query": "музыка"})).await;
    assert!(r["error"].is_null() && r["value"]["ID"].as_str().unwrap().starts_with("spotify:track:"), "{r}");
    ms(500).await;
    assert_eq!(p.log(), ["play"]);
    // Назвали исполнителя — это уже другая просьба.
    p.music("play_id", json!({"id": "spotify:artist:abc", "title": "Артист"})).await;
    assert!(p.wait_log(2).await.iter().any(|l| l == "play spotify:artist:abc"), "{:?}", p.log());
    // И наоборот: музыку уже включают, продолжать поверх неё нечего.
    assert_eq!(p.call("tool", resume).await, "Уже включаю.");
    p.finish().await;
}

/// Продолжать нечего: то же, что «включи музыку в спотифай».
#[tokio::test(flavor = "current_thread")]
async fn turning_spotify_on_with_nothing_paused_starts_music() {
    let mut p = harness::start("open-idle", None).await;
    let opened = p.call("command", json!("включи спотифай")).await;
    let asked = p.call("command", json!("включи музыку в спотифай")).await;
    assert_eq!(opened["handled"], json!(true), "{opened}");
    assert_eq!(opened["answer"], asked["answer"]);
    assert_eq!(p.call("command", json!("выключи спотифай")).await, json!(null));
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn shared_music_starts_during_dialog() {
    let env = [
        ("JARVIS_SPOTIFY_CAPTURE", "sleep 60".to_string()),
        ("JARVIS_SPOTIFY_APLAY", "false".to_string()),
    ];
    let mut p = harness::start_env("quickshared", None, json!({}), &env).await;
    p.listen(500).await;
    dialog(&mut p, "listening").await;
    p.music("play_liked", json!({"shuffle": false})).await;
    assert_eq!(p.wait_log(2).await, ["shuffle off", format!("play {LIKED}").as_str()]);
    dialog(&mut p, "ended").await;
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn confirmed_song_protocol() {
    let env = [
        ("JARVIS_SPOTIFY_CAPTURE", "sleep 60".to_string()),
        ("JARVIS_SPOTIFY_APLAY", "false".to_string()),
    ];
    let mut p = harness::start_env("confirmed", None, json!({}), &env).await;
    p.playing();
    p.listen(500).await;
    dialog(&mut p, "listening").await;
    let id = "spotify:track:5cEsFmTLxsQfKm9OOMws28";
    let ok = p.music("play_id", json!({"id":id,"title":"target"})).await;
    assert_eq!(ok["value"]["ID"], id, "{ok}");
    let bad = p
        .music("play_id", json!({"id":"spotify:track:wrong","title":"other"}))
        .await;
    assert!(bad["error"].as_str().unwrap_or("").contains("не подтвердил"), "{bad}");
    dialog(&mut p, "ended").await;
    p.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn album_direct_without_search() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let uri = "spotify:track:5cEsFmTLxsQfKm9OOMws28";
    let server = tokio::spawn(async move {
        while let Ok((mut c, _)) = listener.accept().await {
            let mut buf = [0; 4096];
            let n = c.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req.split_whitespace().nth(1).unwrap();
            tx.send(path.to_owned()).unwrap();
            let body=match path {
                "/api/token"=>json!({"access_token":"sample","expires_in":3600}),
                "/v1/albums/76ThthchnyANx9FJUhFkPX"=>json!({"name":"A","uri":"spotify:album:76ThthchnyANx9FJUhFkPX","tracks":{"items":[{"name":"First","uri":"spotify:track:one"},{"name":"Second","uri":uri}],"total":2}}),
                _=>json!({})
            }.to_string();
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
    let env = [
        ("JARVIS_SPOTIFY_API", addr),
        ("JARVIS_SPOTIFY_CAPTURE", "sleep 60".to_string()),
        ("JARVIS_SPOTIFY_APLAY", "false".to_string()),
    ];
    let mut p = harness::start_env(
        "byalbum",
        None,
        json!({"client_id":"test","client_secret":"example"}),
        &env,
    )
    .await;
    p.playing();
    p.listen(500).await;
    let list = p
        .call(
            "tool",
            json!({"name":"spotify_catalog","arguments":{"action":"tracks"}}),
        )
        .await;
    assert!(list.as_str().unwrap_or("").contains("2. Second"), "{list}");
    for q in ["с альбома номер 2", "Second"] {
        let r = p.music("play", json!({"query":q})).await;
        assert_eq!(r["value"]["ID"], uri, "{r}");
    }
    let before = p.log();
    let miss = p.music("play", json!({"query":"номер 3"})).await;
    assert!(miss["error"].as_str().unwrap_or("").contains("всего 2"), "{miss}");
    assert_eq!(before, p.log());
    let mut paths = Vec::new();
    while let Ok(x) = rx.try_recv() {
        paths.push(x)
    }
    assert_eq!(
        paths.iter().filter(|v| v.starts_with("/v1/albums/")).count(),
        1,
        "{paths:?}"
    );
    assert!(!paths.iter().any(|x| x.contains("/search")), "{paths:?}");
    p.finish().await;
    server.abort();
}
