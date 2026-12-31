//! Установка Soloist из мастера: скачать пакет, сверить контрольную сумму, запустить его установщик.
//! Пакет сторонний (github.com/Horohi/soloist-station-lite), ставится только по кнопке человека.

pub(crate) mod android;

use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering}};
use std::time::Duration;

const RELEASE: &str = "https://github.com/Horohi/soloist-station-lite/releases/latest/download";
const PACKAGE: &str = "soloist-station-lite.tar.gz";
/// Больше такой пакет весить не должен: защита от чужого ответа.
const MAX_PACKAGE: u64 = 60 << 20;
/// Столько места нужно на диске и в памяти: пакет распаковывается в `/tmp`, а это память.
const NEED_DISK_KB: u64 = 40_000;
const NEED_MEMORY_KB: u64 = 85_000;
const INSTALL_TIMEOUT: Duration = Duration::from_secs(300);
/// Обновление держит сжатый пакет в памяти и заменяет файлы по одному: на диске нужен только запас.
const NEED_UPDATE_KB: u64 = 6_000;
/// Пакет (около 19 МБ) и распаковка, когда Soloist уже остановлен.
const NEED_UPDATE_MEMORY_KB: u64 = 32_000;
/// Заменяет файлы Soloist ($1) файлами пакета ($2) и записывает версию ($3). Настройки не трогает.
/// Повторяет `cmd_update` из `soloist-cli`: та кладёт пакет на диск, а места на колонке мало.
/// Плеер пишется порциями: раздел держит место под несжатые данные, пока не сбросит их на диск,
/// и при записи одним куском свободное место на несколько секунд падает до нуля.
const REPLACE: &str = r#"
fail() { echo "ERROR: $1" >&2; exit 1; }
bad() { fail "новые файлы не записались: освободите место на колонке и нажмите «Обновить Soloist» ещё раз"; }
put() { [ -f "$dir/scripts/$1" ] || return 0; cp "$dir/scripts/$1" "$dir/$2.new" && chmod 755 "$dir/$2.new" && mv -f "$dir/$2.new" "$dir/$2" || bad; }
dir=${1%/}
player=$dir/bin/soloist
gunzip -c "$2" | tar -tf - | grep -qx ./bin/soloist || fail "в пакете нет плеера"
rm -f "$player" || bad
sync
gunzip -c "$2" | tar -xof - -C "$dir" --exclude ./bin/soloist --exclude ./start.sh --exclude ./spotify_api.conf --exclude ./spotify-network.conf \
  --exclude ./data --exclude './data/*' --exclude ./version --exclude ./install.sh --exclude ./tests --exclude './tests/*' \
  --exclude ./src --exclude './src/*' --exclude ./docs --exclude './docs/*' --exclude ./README.md --exclude ./Makefile \
  --exclude ./.gitignore --exclude ./yam.yaml --exclude ./config.env.example || bad
sync
: > "$player" || bad
gunzip -c "$2" | tar -xOf - ./bin/soloist | while :; do
  was=$(wc -c < "$player")
  dd bs=4k count=1000 conv=notrunc >> "$player" 2>/dev/null || exit 1
  sync
  [ "$(wc -c < "$player")" != "$was" ] || break
done || bad
[ -s "$player" ] || bad
rm -f "$2"
put stop.sh stop.sh
put status.sh status.sh
put soloist-cli bin/soloist-cli
chmod 755 "$dir" "$dir"/bin/* "$dir"/scripts/* || bad
echo "$3" > "$dir/version.new" && mv -f "$dir/version.new" "$dir/version" || bad
for s in guard start; do
  [ ! -f "$dir/scripts/migrate-standalone-$s.sh" ] || sh "$dir/scripts/migrate-standalone-$s.sh" "$dir" || true
done
sync
"#;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stage {
    Idle,
    /// Что происходит сейчас.
    Running(String),
    /// Почему не вышло и последние строки установщика.
    Failed(String, String),
    Done,
    Removed,
    /// Обновлён до этой версии. `same_player` — в новом пакете лежит прежний плеер, и срок у него прежний.
    Updated { to: String, same_player: bool },
    /// Новее установленной версии нет.
    Newest,
}

/// Сборка Soloist работает 90 дней, потом выходит с кодом 10. О сроке он пишет в свой журнал.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expiry {
    Fine,
    Soon,
    Over,
}

/// Откуда качать и куда ставить; в тестах подменяется.
#[derive(Clone)]
pub struct Env {
    pub release: String,
    pub work: PathBuf,
    /// Раздел, на который ставит установщик.
    pub disk: PathBuf,
    pub check_memory: bool,
    /// Сколько после установки ждать запуска Soloist.
    pub settle: Duration,
    /// Журнал Soloist: `start.sh` начинает его заново при каждом запуске.
    pub log: PathBuf,
}

impl Default for Env {
    fn default() -> Self {
        Env { release: RELEASE.into(), work: "/tmp/soloist-setup".into(), disk: "/data".into(), check_memory: true, settle: Duration::from_secs(20), log: "/tmp/soloist.log".into() }
    }
}

pub struct Order {
    pub key: String,
    pub name: String,
    /// Client ID и Secret, если их уже ввели: с ними музыку ищет и Алиса.
    pub app: Option<(String, String)>,
}

impl Order {
    /// Проверяет введённое. Ключ и имя попадают в `start.sh` внутри кавычек, поэтому набор знаков узкий.
    pub fn new(key: &str, name: &str, app: Option<(String, String)>) -> Result<Order, &'static str> {
        let (key, name) = (key.trim(), name.trim());
        if key.is_empty() {
            return Err("Вставьте ключ Soloist.");
        }
        if key.len() == 32 && key.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err("Это похоже на Client ID или Client Secret. Ключ Soloist берут на другой странице, по ссылке из первого шага.");
        }
        if !(16..=200).contains(&key.len()) || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
            return Err("Это не похоже на ключ Soloist: скопируйте его целиком, без пробелов.");
        }
        let name = if name.is_empty() { "Джарвис" } else { name };
        if name.chars().count() > 40 || name.starts_with('-') || name.chars().any(|c| c.is_control() || "\"'$`\\".contains(c)) {
            return Err("Имя колонки: до 40 знаков, без кавычек и знаков $ ` \\.");
        }
        Ok(Order { key: key.into(), name: name.into(), app })
    }
}

enum Job {
    Install(Order),
    Rekey(Order, PathBuf),
    Remove(PathBuf),
    /// Папка Soloist.
    Update(PathBuf),
    Mend(PathBuf),
    /// Запустить заново: прокси и звуковой выход плеер узнаёт только при запуске.
    Reroute(PathBuf),
}

#[derive(Clone)]
pub struct Setup {
    env: Env,
    child: Arc<tokio::sync::Mutex<Option<tokio::process::Child>>>,
    stage: Arc<Mutex<Stage>>,
    /// Прокси для Soloist, когда он ходит через VPN.
    via: Arc<Mutex<Option<String>>>,
    /// Передавать ли звук Soloist на Android через сокет плагина.
    duck: Arc<AtomicBool>,
    /// PID процесса Soloist, запущенного плагином на Android.
    android_pid: Arc<AtomicU32>,
    /// Номер последней работы: результат новой не должен стереть таймер прежней.
    turn: Arc<AtomicU64>,
}

impl Setup {
    pub fn new(env: Env) -> Setup {
        Setup {
            env,
            child: Default::default(),
            stage: Arc::new(Mutex::new(Stage::Idle)),
            via: Arc::default(),
            duck: Arc::new(AtomicBool::new(true)),
            android_pid: Arc::new(AtomicU32::new(0)),
            turn: Arc::default(),
        }
    }

    pub fn set_duck(&self, on: bool) {
        self.duck.store(on, Ordering::Relaxed);
    }

    pub fn android_pid(&self) -> Option<u32> {
        let pid = self.android_pid.load(Ordering::Relaxed);
        (pid != 0).then_some(pid)
    }

    pub fn stage(&self) -> Stage {
        self.stage.lock().unwrap().clone()
    }

    fn say(&self, text: impl Into<String>) {
        *self.stage.lock().unwrap() = Stage::Running(text.into());
    }

    /// Начинает установку в фоне. Второе нажатие, пока идёт первая, ничего не делает.
    pub fn start(&self, order: Order) {
        self.spawn(Job::Install(order));
    }

    /// Soloist уже стоит, но ключ не тот: меняет ключ в его `start.sh` и перезапускает.
    pub fn change_key(&self, order: Order, script: PathBuf) {
        self.spawn(Job::Rekey(order, script));
    }

    /// Удаляет Soloist его же скриптом `uninstall.sh`.
    pub fn remove(&self, script: PathBuf) {
        self.spawn(Job::Remove(script));
    }

    /// Обновляет Soloist до последнего выпуска; ключ, имя колонки и настройки остаются.
    pub fn update(&self, dir: PathBuf) {
        self.spawn(Job::Update(dir));
    }

    /// Soloist не запустился, потому что `nohup` получил его библиотеки: чинит `start.sh` и запускает.
    /// Так бывает на Станции Миди с GLIBC 2.30. Другие причины не трогает.
    pub fn mend(&self, dir: &Path) {
        if android::enabled() { return; }
        let log = std::fs::read_to_string(&self.env.log).unwrap_or_default();
        let broken = log.lines().any(|l| l.starts_with("nohup:") && l.contains("GLIBC_") && l.contains("not found"));
        if broken && std::fs::read_to_string(dir.join("start.sh")).is_ok_and(|s| mended(&s).is_some()) {
            self.spawn(Job::Mend(dir.to_path_buf()));
        }
    }

    pub fn via(&self, proxy: Option<String>) {
        *self.via.lock().unwrap() = proxy;
    }

    /// Перезапускает Soloist его же `start.sh`, теперь с прокси.
    pub fn reroute(&self, dir: &Path) {
        if android::installed() || (!android::enabled() && dir.join("start.sh").is_file()) {
            self.spawn(Job::Reroute(dir.to_path_buf()));
        }
    }

    pub fn expiry(&self) -> Expiry {
        let path = if android::enabled() { android::log() } else { self.env.log.clone() };
        let mut head = Vec::new();
        // Срок Soloist проверяет при запуске, это начало журнала.
        let _ = std::fs::File::open(path).and_then(|f| f.take(64 * 1024).read_to_end(&mut head));
        let head = String::from_utf8_lossy(&head);
        if head.contains("client expired") {
            Expiry::Over
        } else if head.contains("update to continue using it") {
            Expiry::Soon
        } else {
            Expiry::Fine
        }
    }

    fn spawn(&self, job: Job) {
        {
            let mut s = self.stage.lock().unwrap();
            if matches!(*s, Stage::Running(_)) {
                return;
            }
            *s = Stage::Running("Готовлюсь".into());
        }
        let turn = self.turn.fetch_add(1, Ordering::Relaxed) + 1;
        let me = self.clone();
        tokio::spawn(async move {
            let (said, result) = if android::enabled() {
                ("настроен",android::run(&me,&job).await.map_err(|why| (why.to_owned(), String::new())))
            } else {
                let finished = match &job {
                Job::Install(order) => ("установлен", me.run(order).await.map(|()| Stage::Done)),
                Job::Rekey(order, script) => ("перезапущен с новым ключом", me.rekey(script, order).await.map(|()| Stage::Done)),
                Job::Remove(script) => ("удалён", me.uninstall(script).await.map(|()| Stage::Removed)),
                Job::Update(dir) => ("обновлён", me.upgrade(dir).await),
                Job::Mend(dir) => ("запущен", me.repair(dir).await.map(|()| Stage::Done)),
                Job::Reroute(dir) => ("перезапущен с новыми настройками", me.restart(dir).await.map(|()| Stage::Idle)),
                };
                let _ = std::fs::remove_dir_all(&me.env.work);
                finished
            };
            let stage = match result {
                Ok(done) => {
                    if done == Stage::Newest {
                        eprintln!("spotify-плагин: новой версии Soloist нет");
                    } else {
                        eprintln!("spotify-плагин: Soloist {said}");
                    }
                    done
                }
                Err((why, log)) => {
                    eprintln!("spotify-плагин: Soloist не {said}: {why}");
                    // Установщик ключ не печатает, но на страницу и в журнал он не должен попасть никогда.
                    Stage::Failed(why, match &job {
                        Job::Install(order) | Job::Rekey(order, _) => log.replace(&order.key, "…"),
                        Job::Remove(_) | Job::Update(_) | Job::Mend(_) | Job::Reroute(_) => log,
                    })
                }
            };
            *me.stage.lock().unwrap() = stage;
            // «Установлен, запускается» — ненадолго: потом страница верит только самому Soloist.
            tokio::time::sleep(me.env.settle).await;
            let mut s = me.stage.lock().unwrap();
            if me.turn.load(Ordering::Relaxed) == turn && matches!(*s, Stage::Done | Stage::Removed | Stage::Updated { .. } | Stage::Newest) {
                *s = Stage::Idle;
            }
        });
    }

    async fn run(&self, order: &Order) -> Result<(), (String, String)> {
        let plain = |why: String| (why, String::new());
        let work = self.env.work.clone();
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).map_err(|_| plain("не удалось создать временную папку".into()))?;
        if free_kb(&self.env.disk).is_some_and(|kb| kb < NEED_DISK_KB) {
            return Err(plain("на колонке мало места: нужно 40 МБ. Удалите ненужные плагины и попробуйте снова".into()));
        }
        if self.env.check_memory && memory_kb().is_some_and(|kb| kb < NEED_MEMORY_KB) {
            return Err(plain("на колонке мало свободной памяти. Перезагрузите её и попробуйте снова".into()));
        }

        self.say("Скачиваю Soloist с GitHub");
        let (me, dir) = (self.clone(), work.clone());
        tokio::task::spawn_blocking(move || me.download(&dir)).await.map_err(|_| plain("внутренняя ошибка".into()))?.map_err(plain)?;

        self.say("Распаковываю");
        let package = work.join(PACKAGE);
        // busybox tar на колонке собран без gzip: распаковываем отдельной программой.
        let ok = tokio::process::Command::new("/bin/sh")
            .args(["-c", "gunzip -c \"$1\" | tar xf - -C \"$2\"", "sh"])
            .arg(&package)
            .arg(&work)
            .env("PATH", PATH)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        if !ok.is_ok_and(|s| s.success()) {
            return Err(plain("пакет не распаковался".into()));
        }
        let _ = std::fs::remove_file(&package);
        let script = find_installer(&work).ok_or_else(|| plain("в пакете нет установщика".into()))?;
        // Установщик сам пишет `start.sh` и сразу его запускает.
        mend_file(&script).map_err(|_| plain("не удалось подготовить установщик".into()))?;

        self.say("Устанавливаю на колонку. Это займёт до двух минут");
        self.install(&script, order).await
    }

    /// Пакет и его контрольная сумма из того же релиза.
    fn download(&self, dir: &Path) -> Result<(), String> {
        let agent = ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(15)).timeout_read(Duration::from_secs(30)).build();
        let get = |file: &str| agent.get(&format!("{}/{file}", self.env.release)).call().map_err(|_| "GitHub не отвечает. Проверьте интернет на колонке и попробуйте снова".to_string());
        let sums = get("SHA256SUMS")?.into_string().map_err(|_| "не удалось прочитать контрольную сумму".to_string())?;
        let want = checksum(&sums, PACKAGE).ok_or("в релизе нет контрольной суммы пакета")?;
        let res = get(PACKAGE)?;
        let total: u64 = res.header("Content-Length").and_then(|v| v.parse().ok()).unwrap_or(0);
        let mut input = res.into_reader().take(MAX_PACKAGE + 1);
        let mut file = std::fs::File::create(dir.join(PACKAGE)).map_err(|_| "не удалось записать пакет".to_string())?;
        let (mut hash, mut buf, mut got) = (Sha256::new(), vec![0u8; 64 * 1024], 0u64);
        loop {
            let n = input.read(&mut buf).map_err(|_| "скачивание прервалось. Попробуйте снова".to_string())?;
            if n == 0 {
                break;
            }
            got += n as u64;
            if got > MAX_PACKAGE {
                return Err("пакет неожиданно большой".into());
            }
            hash.update(&buf[..n]);
            file.write_all(&buf[..n]).map_err(|_| "не хватило памяти, чтобы сохранить пакет".to_string())?;
            if total > 0 {
                self.say(format!("Скачиваю Soloist с GitHub: {}%", (got * 100 / total).min(100)));
            }
        }
        let have: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if have != want { Err("контрольная сумма пакета не сошлась, ставить его нельзя. Попробуйте снова".into()) } else { Ok(()) }
    }

    async fn uninstall(&self, script: &Path) -> Result<(), (String, String)> {
        let plain = |why: &str| (why.to_string(), String::new());
        self.say("Удаляю Soloist");
        std::fs::create_dir_all(&self.env.work).map_err(|_| plain("не удалось создать временную папку"))?;
        // Скрипт удаляет и собственную папку, а sh дочитывает файл по ходу дела: запускаем копию.
        let copy = self.env.work.join("uninstall.sh");
        std::fs::copy(script, &copy).map_err(|_| plain("не нашёл скрипт удаления"))?;
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg(&copy);
        self.execute(cmd, "").await?;
        if script.exists() { Err(plain("файлы Soloist остались на колонке")) } else { Ok(()) }
    }

    async fn upgrade(&self, dir: &Path) -> Result<Stage, (String, String)> {
        let plain = |why: &str| (why.to_string(), String::new());
        self.say("Проверяю, есть ли новая версия Soloist");
        let _ = std::fs::remove_dir_all(&self.env.work);
        std::fs::create_dir_all(&self.env.work).map_err(|_| plain("не удалось создать временную папку"))?;
        let me = self.clone();
        let latest = tokio::task::spawn_blocking(move || me.latest()).await.ok().flatten().ok_or_else(|| plain("GitHub не отвечает. Проверьте интернет на колонке и попробуйте снова"))?;
        if version(dir).as_ref() == Some(&latest) {
            return Ok(Stage::Newest);
        }
        if free_kb(dir).is_some_and(|kb| kb < NEED_UPDATE_KB) {
            return Err(plain("на колонке мало места: для обновления нужно 6 МБ. Удалите ненужные плагины и попробуйте снова"));
        }
        let player = player_print(dir);
        // Сначала остановить: работающий Soloist занимает память, в которую качается пакет.
        self.say("Останавливаю Soloist");
        let put = match self.script(&dir.join("stop.sh")).await {
            Ok(()) => self.replace(dir, &latest).await,
            Err(e) => Err(e),
        };
        let _ = std::fs::remove_file(self.env.work.join(PACKAGE));
        let _ = mend_file(&dir.join("start.sh"));
        self.say(if put.is_ok() { "Запускаю новый Soloist" } else { "Возвращаю прежний Soloist" });
        let up = self.script(&dir.join("start.sh")).await;
        put.and(up)?;
        Ok(Stage::Updated { to: latest, same_player: player.is_some() && player == player_print(dir) })
    }

    async fn replace(&self, dir: &Path, to: &str) -> Result<(), (String, String)> {
        if self.env.check_memory && memory_kb().is_some_and(|kb| kb < NEED_UPDATE_MEMORY_KB) {
            return Err(("на колонке мало свободной памяти. Перезагрузите её и попробуйте снова".into(), String::new()));
        }
        let (me, work) = (self.clone(), self.env.work.clone());
        tokio::task::spawn_blocking(move || me.download(&work)).await.map_err(|_| "внутренняя ошибка".to_string()).and_then(|r| r).map_err(|why| (why, String::new()))?;
        self.say("Заменяю файлы Soloist");
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.args(["-c", REPLACE, "sh"]).arg(dir).arg(self.env.work.join(PACKAGE)).arg(to);
        self.execute(cmd, "").await
    }

    /// Версия последнего выпуска: на её страницу GitHub переадресует с `/releases/latest`.
    fn latest(&self) -> Option<String> {
        let agent = ureq::AgentBuilder::new().redirects(0).timeout_connect(Duration::from_secs(15)).timeout_read(Duration::from_secs(30)).build();
        let page = agent.get(self.env.release.trim_end_matches("/download")).call().ok()?;
        clean_version(page.header("Location")?.rsplit('/').next()?)
    }

    async fn script(&self, path: &Path) -> Result<(), (String, String)> {
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg(path);
        self.execute(cmd, "").await
    }

    async fn rekey(&self, script: &Path, order: &Order) -> Result<(), (String, String)> {
        let plain = |why: &str| (why.to_string(), String::new());
        self.say("Меняю ключ и перезапускаю Soloist");
        std::fs::create_dir_all(&self.env.work).map_err(|_| plain("не удалось создать временную папку"))?;
        let old = std::fs::read_to_string(script).map_err(|_| plain("не нашёл настройки Soloist"))?;
        let new = with_key(&old, &order.key).ok_or_else(|| plain("не нашёл ключ в настройках Soloist"))?;
        let new = mended(&new).unwrap_or(new);
        replace_script(script, &new).map_err(|_| plain("не удалось записать настройки Soloist"))?;
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg(script);
        self.execute(cmd, "").await
    }

    async fn restart(&self, dir: &Path) -> Result<(), (String, String)> {
        self.say("Перезапускаю Soloist с новыми настройками");
        std::fs::create_dir_all(&self.env.work).map_err(|_| ("не удалось создать временную папку".to_string(), String::new()))?;
        self.script(&dir.join("start.sh")).await
    }

    async fn repair(&self, dir: &Path) -> Result<(), (String, String)> {
        let plain = |why: &str| (why.to_string(), String::new());
        self.say("Чиню запуск Soloist");
        std::fs::create_dir_all(&self.env.work).map_err(|_| plain("не удалось создать временную папку"))?;
        let start = dir.join("start.sh");
        mend_file(&start).map_err(|_| plain("не удалось записать настройки Soloist"))?;
        self.script(&start).await
    }

    async fn install(&self, script: &Path, order: &Order) -> Result<(), (String, String)> {
        // Ответы на вопросы установщика: ключи поиска для Алисы (или пропустить) и прокси по его же совету.
        let answers = match &order.app {
            Some((id, secret)) => format!("{id}\n{secret}\n\n"),
            None => "\n\n".to_string(),
        };
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg(script).args(["--linear", "--", &order.key, &order.name]);
        self.execute(cmd, &answers).await
    }

    async fn execute(&self, mut cmd: tokio::process::Command, answers: &str) -> Result<(), (String, String)> {
        let log = self.env.work.join("install.log");
        let out = std::fs::File::create(&log).map_err(|_| ("не удалось начать установку".to_string(), String::new()))?;
        let err = out.try_clone().map_err(|_| ("не удалось начать установку".to_string(), String::new()))?;
        // Вывод — в файл, а не в канал: Soloist остаётся работать и держал бы канал открытым.
        if let Some(proxy) = self.via.lock().unwrap().as_ref() {
            cmd.env("ALL_PROXY", proxy);
        }
        // Soloist и его мост запоминают папку, из которой их запустили. Увидев в ней `bin/soloist`, как в папке
        // установщика, мост ищет свои скрипты там, а её потом удаляют, и команды моста пропадают.
        let mut child = cmd
            .current_dir("/")
            .env("PATH", PATH)
            .env("HOME", "/root")
            .stdin(Stdio::piped())
            .stdout(out)
            .stderr(err)
            .process_group(0)
            .spawn()
            .map_err(|_| ("не удалось запустить установщик".to_string(), String::new()))?;
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            let _ = stdin.write_all(answers.as_bytes()).await;
        }
        let status = tokio::time::timeout(INSTALL_TIMEOUT, child.wait()).await;
        let text = tail(&std::fs::read_to_string(&log).unwrap_or_default());
        match status {
            Ok(Ok(s)) if s.success() => Ok(()),
            Ok(_) => Err((reason(&text), text)),
            Err(_) => {
                let _ = child.kill().await;
                Err(("колонка не закончила за пять минут".into(), text))
            }
        }
    }
}

/// Отпечаток файла плеера: по нему видно, сменился ли он вместе с пакетом.
fn player_print(dir: &Path) -> Option<u64> {
    use std::hash::Hasher;
    use std::io::Read;
    let mut file = std::fs::File::open(dir.join("bin/soloist")).ok()?;
    let mut print = std::collections::hash_map::DefaultHasher::new();
    let mut part = vec![0; 64 << 10];
    loop {
        match file.read(&mut part).ok()? {
            0 => return Some(print.finish()),
            n => print.write(&part[..n]),
        }
    }
}

/// Версия пакета Soloist из его файла `version`, например `v1.6.2`.
pub fn version(dir: &Path) -> Option<String> {
    clean_version(std::fs::read_to_string(dir.join("version")).ok()?.lines().next()?)
}

fn clean_version(v: &str) -> Option<String> {
    let v = v.trim();
    (!v.is_empty() && v.len() <= 20 && v.chars().all(|c| c.is_ascii_alphanumeric() || ".-".contains(c))).then(|| v.to_string())
}

const PATH: &str = "/bin:/usr/bin:/sbin:/usr/sbin";

/// `start.sh` с новым ключом; `None` — строки с ключом в нём нет.
fn with_key(script: &str, key: &str) -> Option<String> {
    let mut found = false;
    let mut out = String::with_capacity(script.len());
    for line in script.split_inclusive('\n') {
        if !found && line.starts_with("API_KEY=") {
            found = true;
            out.push_str(&format!("API_KEY=\"{key}\"\n"));
        } else {
            out.push_str(line);
        }
    }
    found.then_some(out)
}

/// Скрипт пакета, в котором библиотеки Soloist получает только Soloist, а не `nohup`: `None` — менять нечего.
/// Было `LD_LIBRARY_PATH=… LD_PRELOAD=… nohup soloist`, станет `nohup env LD_LIBRARY_PATH=… LD_PRELOAD=… soloist`.
/// Системному `nohup` чужая glibc не подходит, если своя старше: Станция Миди с GLIBC 2.30.
fn mended(script: &str) -> Option<String> {
    let mut lines: Vec<String> = script.split_inclusive('\n').map(String::from).collect();
    let first = lines.iter().position(|l| l.starts_with("LD_LIBRARY_PATH=") && l.trim_end().ends_with('\\'))?;
    let assigned = lines[first..].iter().take_while(|l| l.starts_with("LD_") && l.trim_end().ends_with('\\')).count();
    let command = lines.get(first + assigned)?.strip_prefix("nohup /").map(|rest| format!("/{rest}"))?;
    lines[first + assigned] = command;
    lines[first] = format!("nohup env {}", lines[first]);
    Some(lines.concat())
}

fn mend_file(path: &Path) -> std::io::Result<()> {
    match mended(&std::fs::read_to_string(path)?) {
        Some(text) => replace_script(path, &text),
        None => Ok(()),
    }
}

/// Замена целиком: оборванная запись не должна оставить Soloist без `start.sh`. Внутри ключ, поэтому 0700.
pub(crate) fn replace_script(path: &Path, text: &str) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("sh.new");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o700).open(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

fn checksum(sums: &str, file: &str) -> Option<String> {
    let line = sums.lines().find(|l| l.split_whitespace().nth(1).is_some_and(|f| f.trim_start_matches('*') == file))?;
    let sum = line.split_whitespace().next()?.to_lowercase();
    (sum.len() == 64 && sum.chars().all(|c| c.is_ascii_hexdigit())).then_some(sum)
}

/// `install.sh` в корне архива или в его единственной папке.
fn find_installer(dir: &Path) -> Option<PathBuf> {
    let root = dir.join("install.sh");
    if root.is_file() {
        return Some(root);
    }
    std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path().join("install.sh")).find(|p| p.is_file())
}

/// Последние строки без цветов терминала.
fn tail(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else if c != '\r' {
            clean.push(c);
        }
    }
    let lines: Vec<&str> = clean.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(12)..].join("\n")
}

/// Причина словами установщика, если он её назвал.
fn reason(log: &str) -> String {
    log.lines().rev().find_map(|l| l.trim().strip_prefix("ERROR:")).map_or("установщик остановился с ошибкой".into(), |l| l.trim().trim_end_matches('.').to_string())
}

fn free_kb(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `statvfs` заполняет переданную структуру; путь — корректная C-строка.
    let st = unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(c.as_ptr(), &mut st) == 0).then_some(st)?
    };
    Some(st.f_bavail as u64 * st.f_frsize as u64 / 1024)
}

fn memory_kb() -> Option<u64> {
    let t = std::fs::read_to_string("/proc/meminfo").ok()?;
    t.lines().find_map(|l| l.strip_prefix("MemAvailable:"))?.split_whitespace().next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_accepts_keys_and_explains_mistakes() {
        assert!(Order::new(" spak_AbC-123_xyz789 ", "Кухня", None).is_ok_and(|o| o.key == "spak_AbC-123_xyz789" && o.name == "Кухня"));
        assert_eq!(Order::new("spak_AbC-123_xyz789", "", None).unwrap_or_else(|e| panic!("{e}")).name, "Джарвис");
        for (key, name, why) in [
            ("", "", "Вставьте"),
            ("0123456789abcdef0123456789abcdef", "", "Client ID"),
            ("spak_abc def ghi jkl", "", "не похоже"),
            ("spak_abcdef123456\";reboot", "", "не похоже"),
            ("spak_AbC-123_xyz789", "Кухня$(reboot)", "Имя"),
            ("spak_AbC-123_xyz789", "а\"б", "Имя"),
            ("spak_AbC-123_xyz789", "--tui", "Имя"),
        ] {
            assert!(Order::new(key, name, None).is_err_and(|e| e.contains(why)), "{key} {name}");
        }
    }

    #[test]
    fn checksum_is_taken_for_the_exact_file() {
        let a = "a".repeat(64);
        let b = "B".repeat(64);
        let sums = format!("{a}  other-{PACKAGE}\n{b}  {PACKAGE}\n");
        assert_eq!(checksum(&sums, PACKAGE), Some("b".repeat(64)));
        assert_eq!(checksum("123  soloist-station-lite.tar.gz", PACKAGE), None);
    }

    #[test]
    fn only_the_key_line_changes() {
        let s = "a\nAPI_KEY=\"old\"\n    -k \"$API_KEY\" \\\nz";
        assert_eq!(with_key(s, "new").unwrap(), "a\nAPI_KEY=\"new\"\n    -k \"$API_KEY\" \\\nz");
        assert_eq!(with_key("exec soloist -k old", "new"), None);
    }

    #[test]
    fn log_tail_is_readable() {
        let t = tail("\u{1b}[1;31mкрасное\u{1b}[0m\r\n\nERROR: Недостаточно места в /data.\n");
        assert_eq!(t, "красное\nERROR: Недостаточно места в /data.");
        assert_eq!(reason(&t), "Недостаточно места в /data");
        assert_eq!(reason("что-то"), "установщик остановился с ошибкой");
    }
}
