//! Установка Soloist из мастера: скачать пакет, сверить контрольную сумму, запустить его установщик.
//! Пакет сторонний (github.com/Horohi/soloist-station-lite), ставится только по кнопке человека.

use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const RELEASE: &str = "https://github.com/Horohi/soloist-station-lite/releases/latest/download";
const PACKAGE: &str = "soloist-station-lite.tar.gz";
/// Больше такой пакет весить не должен: защита от чужого ответа.
const MAX_PACKAGE: u64 = 60 << 20;
/// Столько места нужно на диске и в памяти: пакет распаковывается в `/tmp`, а это память.
const NEED_DISK_KB: u64 = 40_000;
const NEED_MEMORY_KB: u64 = 85_000;
const INSTALL_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stage {
    Idle,
    /// Что происходит сейчас.
    Running(String),
    /// Почему не вышло и последние строки установщика.
    Failed(String, String),
    Done,
    Removed,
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
}

impl Default for Env {
    fn default() -> Self {
        Env { release: RELEASE.into(), work: "/tmp/soloist-setup".into(), disk: "/data".into(), check_memory: true, settle: Duration::from_secs(20) }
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
}

#[derive(Clone)]
pub struct Setup {
    env: Env,
    stage: Arc<Mutex<Stage>>,
}

impl Setup {
    pub fn new(env: Env) -> Setup {
        Setup { env, stage: Arc::new(Mutex::new(Stage::Idle)) }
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

    fn spawn(&self, job: Job) {
        {
            let mut s = self.stage.lock().unwrap();
            if matches!(*s, Stage::Running(_)) {
                return;
            }
            *s = Stage::Running("Готовлюсь".into());
        }
        let me = self.clone();
        tokio::spawn(async move {
            let (done, said, result) = match &job {
                Job::Install(order) => (Stage::Done, "установлен", me.run(order).await),
                Job::Rekey(order, script) => (Stage::Done, "перезапущен с новым ключом", me.rekey(script, order).await),
                Job::Remove(script) => (Stage::Removed, "удалён", me.uninstall(script).await),
            };
            let _ = std::fs::remove_dir_all(&me.env.work);
            let stage = match result {
                Ok(()) => {
                    eprintln!("spotify-плагин: Soloist {said}");
                    done
                }
                Err((why, log)) => {
                    eprintln!("spotify-плагин: Soloist не {said}: {why}");
                    // Установщик ключ не печатает, но на страницу и в журнал он не должен попасть никогда.
                    Stage::Failed(why, match &job {
                        Job::Install(order) | Job::Rekey(order, _) => log.replace(&order.key, "…"),
                        Job::Remove(_) => log,
                    })
                }
            };
            *me.stage.lock().unwrap() = stage;
            // «Установлен, запускается» — ненадолго: потом страница верит только самому Soloist.
            tokio::time::sleep(me.env.settle).await;
            let mut s = me.stage.lock().unwrap();
            if matches!(*s, Stage::Done | Stage::Removed) {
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
        let ok = tokio::process::Command::new("sh")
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
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg(&copy);
        self.execute(cmd, "").await?;
        if script.exists() { Err(plain("файлы Soloist остались на колонке")) } else { Ok(()) }
    }

    async fn rekey(&self, script: &Path, order: &Order) -> Result<(), (String, String)> {
        let plain = |why: &str| (why.to_string(), String::new());
        self.say("Меняю ключ и перезапускаю Soloist");
        std::fs::create_dir_all(&self.env.work).map_err(|_| plain("не удалось создать временную папку"))?;
        let old = std::fs::read_to_string(script).map_err(|_| plain("не нашёл настройки Soloist"))?;
        let new = with_key(&old, &order.key).ok_or_else(|| plain("не нашёл ключ в настройках Soloist"))?;
        replace_script(script, &new).map_err(|_| plain("не удалось записать настройки Soloist"))?;
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg(script);
        self.execute(cmd, "").await
    }

    async fn install(&self, script: &Path, order: &Order) -> Result<(), (String, String)> {
        // Ответы на вопросы установщика: ключи поиска для Алисы (или пропустить) и прокси по его же совету.
        let answers = match &order.app {
            Some((id, secret)) => format!("{id}\n{secret}\n\n"),
            None => "\n\n".to_string(),
        };
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg(script).args(["--linear", "--", &order.key, &order.name]).current_dir(script.parent().unwrap_or(Path::new("/")));
        self.execute(cmd, &answers).await
    }

    async fn execute(&self, mut cmd: tokio::process::Command, answers: &str) -> Result<(), (String, String)> {
        let log = self.env.work.join("install.log");
        let out = std::fs::File::create(&log).map_err(|_| ("не удалось начать установку".to_string(), String::new()))?;
        let err = out.try_clone().map_err(|_| ("не удалось начать установку".to_string(), String::new()))?;
        // Вывод — в файл, а не в канал: Soloist остаётся работать и держал бы канал открытым.
        let mut child = cmd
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

/// Замена целиком: оборванная запись не должна оставить Soloist без `start.sh`. Внутри ключ, поэтому 0700.
fn replace_script(path: &Path, text: &str) -> std::io::Result<()> {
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
