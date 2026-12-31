//! Private Android player. No station-wide installer, boot scripts or changes to Alice.
//! Soloist stays in the plugin process group. Only the handle we own can stop it.
use super::{Job, Order, Setup, Stage, free_kb};
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::{env, fs};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

const PLAYER: &str = "https://soloist-builds.spotifycdn.com/soloist_release_arm64.tar.gz";
const LIBS: &str = "https://github.com/Horohi/soloist-station-lite/releases/download/v1.6.4/soloist-station-lite.tar.gz";
const LIBS_HASH: &str = "f464519d55780e5dc41d5d44fef9f1566ee1ca2c9b39a00e1325ea1066732baf";
const MODULE: &str = "libasound_module_pcm_jarvis.so";
const CA_FILE: &str = "ca-certificates.crt";
const LOG_FILE: &str = "soloist.log";
const RELAY_SOCK: &str = "pcm.sock";
const CA_DIRS: &[&str] = &[
    "/apex/com.android.conscrypt/cacerts",
    "/system/etc/security/cacerts",
];
const LOADER: &str = "lib64/ld-linux-aarch64.so.1";
const LIB_FILES: &[&str] = &[
    LOADER,
    "lib64/libc.so.6",
    "lib64/libasound.so.2",
    "lib64/libpulse.so.0",
    "lib64/libm.so.6",
    "lib64/libatomic.so.1",
    "lib64/libdl.so.2",
    "lib64/libpthread.so.0",
    "lib64/librt.so.1",
    "lib64/libgcc_s.so.1",
];
const DISK: &str = "Не удалось записать файлы плеера. Проверьте свободное место";
const INVALID: &str = "Повреждён или изменился формат пакета Soloist";
const RUNTIME: &str = "На этой прошивке не удалось запустить Soloist для ARM64";
const EXTERNAL: &str = "На колонке уже есть отдельный Soloist. Управляйте им через его установщик";
const SINK: &str = "Нет проигрывателя Android. Обновите пакет станции через JarvisSetup";
type Result<T> = std::result::Result<T, &'static str>;

pub(crate) fn enabled() -> bool {
    static ANDROID: OnceLock<bool> = OnceLock::new();
    *ANDROID.get_or_init(|| {
        Path::new("/system/bin/getprop").is_file() && Path::new("/system/bin/linker64").is_file()
    })
}

fn external() -> bool {
    let dir = Path::new(crate::keys::DEFAULT_SOLOIST_DIR);
    dir.join("bin/soloist").exists() || dir.join("start.sh").exists()
}

pub(crate) fn home() -> PathBuf {
    env::current_dir()
        .unwrap_or_default()
        .join("soloist-android")
}

pub(crate) fn log() -> PathBuf {
    home().join(LOG_FILE)
}

pub(crate) fn relay_sock() -> PathBuf {
    home().join(RELAY_SOCK)
}

pub(crate) fn aaudio_sink() -> Option<PathBuf> {
    let cwd = env::current_dir().ok()?;
    sink_for(&cwd)
        .ok()
        .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("aaudio-sink"))
}

pub(crate) fn supports_relay() -> bool {
    managed() && aaudio_sink().is_some()
}

pub(crate) fn fits(env: &[u8], duck: bool) -> bool {
    let var = format!("JARVIS_ANDROID_RELAY_SOCK={}", relay_sock().display());
    crate::relay::has_var(env, &var) == duck
}

pub(crate) fn managed() -> bool {
    enabled() && !external()
}

fn sink_for(cwd: &Path) -> Result<PathBuf> {
    if !cwd.is_absolute() || !cwd.ends_with("plugins/spotify/data") {
        return Err("Не удалось определить папку данных Джарвиса");
    }
    let base = cwd.ancestors().nth(3).ok_or(SINK)?;
    for name in ["aaudio-sink", "mini1-pcm"] {
        let path = base.join(name);
        if path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        {
            return Ok(path);
        }
    }
    Err(SINK)
}

fn private_dir(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(e)
            if e.kind() == io::ErrorKind::AlreadyExists
                && path.symlink_metadata().is_ok_and(|m| m.is_dir()) =>
        {
            Ok(())
        }
        _ => Err(DISK),
    }
}

fn atomic(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let _ = fs::remove_file(&tmp);
    let mut f = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|_| DISK)?;
    f.write_all(text.as_bytes())
        .and_then(|_| f.sync_all())
        .and_then(|_| fs::rename(tmp, path))
        .map_err(|_| DISK)
}

// Only these two fixed slot names are ever used as paths. Commit the new one
// after the player has started, keeping the previous working build until then.
fn active(base: &Path) -> Option<&'static str> {
    match fs::read_to_string(base.join("active")).as_deref() {
        Ok("A") => Some("A"),
        Ok("B") => Some("B"),
        _ => None,
    }
}

pub(crate) fn installed() -> bool {
    managed() && active(&home()).is_some()
}

pub(crate) fn version() -> Option<String> {
    let base = home();
    super::version(&base.join(active(&base)?))
}

fn fetch(url: &str, digest: Option<&str>) -> Result<Vec<u8>> {
    let agent = ureq::AgentBuilder::new()
        .https_only(true)
        .timeout(Duration::from_secs(90))
        .build();
    let mut data = Vec::new();
    const MAX: u64 = 48 << 20;
    let err = if url == PLAYER {
        "Не удалось скачать Soloist с сервера Spotify"
    } else {
        "Не удалось скачать звуковые библиотеки с GitHub"
    };
    agent
        .get(url)
        .call()
        .map_err(|_| err)?
        .into_reader()
        .take(MAX + 1)
        .read_to_end(&mut data)
        .map_err(|_| err)?;
    if data.is_empty() || data.len() as u64 > MAX {
        return Err(INVALID);
    }
    if digest.is_some_and(|s| format!("{:x}", Sha256::digest(&data)) != s) {
        return Err("Не совпала контрольная сумма звуковых библиотек");
    }
    Ok(data)
}

// Never unpack archive paths. Copy only allowlisted regular files into a fresh slot.
fn extract(bytes: &[u8], slot: &Path, names: &[&str]) -> Result<()> {
    let mut stream = GzDecoder::new(bytes).take(100 << 20);
    let mut found = 0;
    for entry in tar::Archive::new(&mut stream)
        .entries()
        .map_err(|_| INVALID)?
    {
        let mut f = entry.map_err(|_| INVALID)?;
        let name = f.path().map_err(|_| INVALID)?;
        let clean = name.strip_prefix(".").unwrap_or(&name);
        let Some(&allowed) = names.iter().find(|n| Path::new(n) == clean) else {
            continue;
        };
        if !f.header().entry_type().is_file() || !(64..=64 << 20).contains(&f.size()) {
            return Err(INVALID);
        }
        let mut elf = [0; 20];
        f.read_exact(&mut elf).map_err(|_| INVALID)?;
        if !elf.starts_with(b"\x7fELF\x02\x01") || elf[18..] != [183, 0] {
            return Err(INVALID);
        }
        let mut out = fs::OpenOptions::new()
            .write(true)
            .mode(0o700)
            .create_new(true)
            .open(slot.join(allowed))
            .map_err(|_| DISK)?;
        out.write_all(&elf).map_err(|_| DISK)?;
        if io::copy(&mut f, &mut out).map_err(|_| DISK)? + elf.len() as u64 != f.size() {
            return Err(INVALID);
        }
        out.sync_all().map_err(|_| DISK)?;
        found += 1;
    }
    // Consume the gzip trailer, including the CRC.
    io::copy(&mut stream, &mut io::sink()).map_err(|_| INVALID)?;
    if found != names.len() || stream.limit() == 0 {
        return Err(INVALID);
    }
    Ok(())
}

fn prepare(slot: &Path) -> Result<()> {
    if slot.try_exists().map_err(|_| DISK)? {
        if !slot.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return Err(DISK);
        }
        fs::remove_dir_all(slot).map_err(|_| DISK)?;
    }
    private_dir(slot)?;
    private_dir(&slot.join("lib64"))?;
    if free_kb(slot).is_some_and(|kb| kb < 80_000) {
        return Err("Для установки Soloist освободите 80 МБ");
    }
    extract(&fetch(LIBS, Some(LIBS_HASH))?, slot, LIB_FILES)?;
    extract(&fetch(PLAYER, None)?, slot, &["soloist"])?;
    atomic(
        &slot.join("alsa.conf"),
        include_str!("../../extras/android/alsa.conf"),
    )
}

fn player(slot: &Path) -> Command {
    let mut c = Command::new(slot.join(LOADER));
    c.arg("--library-path")
        .arg(slot.join("lib64"))
        .arg(slot.join("soloist"))
        .env("GLIBC_TUNABLES", "glibc.pthread.rseq=0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    c
}

pub(crate) fn control() -> Command {
    let base = home();
    player(&base.join(active(&base).unwrap_or("unconfigured")))
}

async fn checked_version(slot: &Path) -> Result<String> {
    let out = timeout(
        Duration::from_secs(6),
        player(slot)
            .arg("--version")
            .stdout(Stdio::piped())
            .output(),
    )
    .await
    .map_err(|_| RUNTIME)?
    .map_err(|_| RUNTIME)?;
    if !out.status.success() {
        return Err(RUNTIME);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let v = text
        .strip_prefix("soloist ")
        .and_then(|s| s.split_whitespace().next())
        .and_then(super::clean_version)
        .ok_or(RUNTIME)?;
    atomic(&slot.join("version"), &v)?;
    Ok(v)
}

// The official setup command reads stdin. No key in process arguments, shell scripts or logs.
async fn set_key(slot: &Path, data: &Path, key: &str) -> Result<()> {
    const ERR: &str = "Soloist не сохранил ключ. Проверьте ключ и повторите попытку";
    let mut child = player(slot)
        .arg("setup-api-key")
        .arg("--data-dir")
        .arg(data)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|_| RUNTIME)?;
    let mut input = child.stdin.take().ok_or(ERR)?;
    input.write_all(key.as_bytes()).await.map_err(|_| ERR)?;
    input.write_all(b"\n").await.map_err(|_| ERR)?;
    drop(input);
    let status = timeout(Duration::from_secs(8), child.wait())
        .await
        .map_err(|_| ERR)?
        .map_err(|_| ERR)?;
    if !status.success() {
        return Err(ERR);
    }
    Ok(())
}

async fn stop(child: &mut Option<Child>) -> Result<()> {
    if let Some(mut c) = child.take() {
        if c.try_wait().map_err(|_| RUNTIME)?.is_none() {
            if let Some(pid) = c.id() {
                // A direct, unreaped child. Never trust a pidfile from another process.
                unsafe {
                    libc::kill(pid as i32, libc::SIGTERM);
                }
            }
            if timeout(Duration::from_secs(2), c.wait()).await.is_err() {
                c.kill().await.map_err(|_| RUNTIME)?;
            }
        }
    }
    Ok(())
}

fn extract_pems(text: &str, out: &mut String) -> usize {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let mut count = 0;
    let mut rest = text;
    while let Some(start) = rest.find(BEGIN) {
        let block = &rest[start..];
        let Some(end_pos) = block.find(END) else {
            break;
        };
        let cert = &block[..end_pos + END.len()];
        for line in cert.lines() {
            out.push_str(line.trim_end_matches('\r'));
            out.push('\n');
        }
        count += 1;
        rest = &block[end_pos + END.len()..];
    }
    count
}

fn ca_bundle_from(dir: &Path, out: &Path) -> Result<usize> {
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|_| DISK)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| fs::metadata(p).is_ok_and(|m| m.is_file()))
        .collect();
    paths.sort();
    let mut pem = String::new();
    let mut count = 0;
    for path in paths {
        if let Ok(text) = fs::read_to_string(&path) {
            count += extract_pems(&text, &mut pem);
        }
    }
    if count == 0 {
        return Err("На колонке не найдены корневые сертификаты TLS");
    }
    atomic(out, &pem)?;
    Ok(count)
}

fn ca_env(base: &Path) -> Result<(PathBuf, Option<PathBuf>)> {
    let bundle = base.join(CA_FILE);
    for dir in CA_DIRS {
        let dir = Path::new(dir);
        if dir.is_dir() && ca_bundle_from(dir, &bundle).is_ok() {
            return Ok((bundle, Some(dir.to_path_buf())));
        }
    }
    let system = Path::new("/etc/ssl/certs/ca-certificates.crt");
    if system.is_file() {
        return Ok((system.to_path_buf(), None));
    }
    Err("На колонке не найдены корневые сертификаты TLS")
}

// Do not persist player output: it may contain account or network details.
// Keep only fixed diagnostic markers, once per stream, and drain both pipes.
async fn collect_status(mut stream: impl AsyncRead + Unpin, log: std::sync::Arc<fs::File>) {
    const MARKERS: [&str; 5] = [
        "client expired",
        "update to continue using it",
        "ssl_cacert_badfile",
        "certificate verify failed",
        "could not resolve host",
    ];
    let mut seen = [false; MARKERS.len()];
    let mut buf = [0u8; 4096];
    let mut kept = 0;
    while let Ok(n) = stream.read(&mut buf[kept..]).await {
        if n == 0 {
            break;
        }
        let end = kept + n;
        buf[kept..end].make_ascii_lowercase();
        for (i, marker) in MARKERS.iter().enumerate() {
            if !seen[i]
                && buf[..end]
                    .windows(marker.len())
                    .any(|s| s == marker.as_bytes())
            {
                seen[i] = true;
                let _ = (&*log).write_all(format!("{marker}\n").as_bytes());
            }
        }
        kept = end.min(32);
        buf.copy_within(end - kept..end, 0);
    }
}

async fn start(
    base: &Path,
    slot: &Path,
    name: &str,
    via: Option<&str>,
    sink: &Path,
    relay_sock: Option<&Path>,
) -> Result<Child> {
    let plugins = base.parent().and_then(Path::parent).ok_or(SINK)?;
    if !plugins
        .join(MODULE)
        .symlink_metadata()
        .is_ok_and(|m| m.is_file())
    {
        return Err("В архиве плагина нет модуля звука Android");
    }
    let (ca_file, ca_dir) = ca_env(base)?;
    let log_path = base.join(LOG_FILE);
    let _ = fs::remove_file(&log_path);
    let log = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(&log_path)
        .map_err(|_| DISK)?;

    let mut cmd = player(slot);
    cmd.arg("--device-name")
        .arg(name)
        .arg("--data-dir")
        .arg(base.join("data"))
        .arg("--cache-dir")
        .arg(base.join("cache"))
        .args(["--cache-size", "100", "--ws", crate::soloist::WS_ADDR])
        .env("HOME", base)
        .env("SPOTIFY_SSL_CERT_FILE", &ca_file)
        .env("SSL_CERT_FILE", &ca_file)
        .env("CURL_CA_BUNDLE", &ca_file)
        .env("ALSA_CONFIG_PATH", slot.join("alsa.conf"))
        .env("ALSA_PLUGIN_DIR", plugins)
        .env("APULSE_PLAYBACK_DEVICE", "default")
        .env("APULSE_EXTERNAL_VOLUME", "0")
        // Bound decoded audio queued before uncork and after seeks.
        .env("APULSE_MAX_TLENGTH_MS", "120")
        .env("APULSE_YIELD_PATH", base.join("unused-yield"))
        .env("JARVIS_ANDROID_SINK", sink)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(sock) = relay_sock {
        cmd.env("JARVIS_ANDROID_RELAY_SOCK", sock);
    }
    if let Some(dir) = ca_dir {
        cmd.env("SPOTIFY_SSL_CERT_DIR", &dir)
            .env("SSL_CERT_DIR", dir);
    }
    if let Some(url) = via {
        cmd.env("ALL_PROXY", url);
    }
    #[cfg(target_os = "linux")]
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    if tokio::net::TcpStream::connect(crate::soloist::WS_ADDR)
        .await
        .is_ok()
    {
        return Err("Порт Soloist уже занят. Проверьте, нет ли второго плеера");
    }
    let mut child = cmd.spawn().map_err(|_| RUNTIME)?;
    let log = std::sync::Arc::new(log);
    if let Some(output) = child.stdout.take() {
        tokio::spawn(collect_status(output, log.clone()));
    }
    if let Some(output) = child.stderr.take() {
        tokio::spawn(collect_status(output, log));
    }
    for _ in 0..50 {
        sleep(Duration::from_millis(120)).await;
        if let Some(exit) = child.try_wait().map_err(|_| RUNTIME)? {
            return Err(if exit.code() == Some(10) {
                "Истёк срок Soloist. Обновите плеер"
            } else {
                RUNTIME
            });
        }
        if tokio::net::TcpStream::connect(crate::soloist::WS_ADDR)
            .await
            .is_ok()
        {
            return Ok(child);
        }
    }
    Err("Плеер не открыл локальное управление. Проверьте сеть и обновите Soloist")
}

fn device_name(base: &Path) -> String {
    fs::read_to_string(base.join("device-name"))
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Джарвис".into())
}

pub(crate) fn saved_name() -> String {
    device_name(&home())
}

async fn stage(setup: &Setup, slot: &Path) -> Result<String> {
    setup.say("Загружаю плеер Spotify и библиотеки для звука Android");
    let path = slot.to_owned();
    tokio::task::spawn_blocking(move || prepare(&path))
        .await
        .map_err(|_| DISK)??;
    checked_version(slot).await
}

pub(super) async fn run(setup: &Setup, job: &Job) -> Result<Stage> {
    if !managed() {
        return Err(EXTERNAL);
    }
    let cwd = env::current_dir().map_err(|_| DISK)?;
    let base = home();
    if !cwd.ends_with("plugins/spotify/data") {
        return Err(SINK);
    }
    let mut child = setup.child.lock().await;
    private_dir(&base)?;
    if matches!(job, Job::Remove(_)) {
        stop(&mut child).await?;
        setup.android_pid.store(0, Ordering::Relaxed);
        fs::remove_dir_all(&base).map_err(|_| DISK)?;
        return Ok(Stage::Removed);
    }
    let sink = sink_for(&cwd)?;
    let use_relay = setup.duck.load(Ordering::Relaxed)
        && sink.file_name().and_then(|n| n.to_str()) == Some("aaudio-sink");
    let sock = use_relay.then(|| base.join(RELAY_SOCK));
    private_dir(&base.join("data"))?;
    private_dir(&base.join("cache"))?;
    let old = active(&base);
    let new = if old == Some("A") { "B" } else { "A" };
    let slot = base.join(new);
    let old_name = device_name(&base);
    let (to, order) = match job {
        Job::Install(order) => (Some(stage(setup, &slot).await?), Some(order)),
        Job::Update(_) => (Some(stage(setup, &slot).await?), None),
        Job::Rekey(order, _) => (None, Some(order)),
        Job::Reroute(_) => (None, None),
        Job::Mend(_) | Job::Remove(_) => return Err(EXTERNAL),
    };
    let via = setup.via.lock().unwrap().clone();
    let target = if to.is_some() {
        new
    } else {
        old.ok_or(RUNTIME)?
    };
    let new_name = if matches!(job, Job::Install(_)) {
        order.map(|o| o.name.as_str()).unwrap_or(&old_name)
    } else {
        &old_name
    };
    let running = child
        .as_mut()
        .is_some_and(|c| matches!(c.try_wait(), Ok(None)));
    if matches!(job, Job::Update(_)) && running && version() == to {
        return Ok(Stage::Newest);
    }
    setup.say("Запускаю Soloist на Android");
    stop(&mut child).await?;
    setup.android_pid.store(0, Ordering::Relaxed);
    let result = async {
        if let Some(Order { key, .. }) = order {
            set_key(&base.join(target), &base.join("data"), key).await?;
        }
        let started = start(&base, &base.join(target), new_name, via.as_deref(), &sink, sock.as_deref()).await?;
        if to.is_some() {
            atomic(&base.join("device-name"), new_name)?;
            atomic(&base.join("active"), target)?;
        }
        setup.android_pid.store(started.id().unwrap_or(0), Ordering::Relaxed);
        *child = Some(started);
        Ok::<(), &'static str>(())
    }
    .await;
    if let Err(e) = result {
        if running && let Some(prev) = old {
            *child = start(&base, &base.join(prev), &old_name, via.as_deref(), &sink, sock.as_deref())
                .await
                .ok();
            let pid = child.as_ref().and_then(Child::id).unwrap_or(0);
            setup.android_pid.store(pid, Ordering::Relaxed);
        }
        return Err(e);
    }
    Ok(match (job, to) {
        (Job::Update(_), Some(to)) => Stage::Updated {
            to,
            same_player: false,
        },
        (Job::Reroute(_), _) => Stage::Idle,
        _ => Stage::Done,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use std::os::unix::fs::symlink;

    #[test]
    fn only_a_checked_sink_in_the_core_directory() {
        let root = env::temp_dir().join(format!("spotify-helper-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let data = root.join("plugins/spotify/data");
        assert!(sink_for(&root).is_err());
        assert!(sink_for(&data).is_err());
        symlink("/bin/sh", root.join("aaudio-sink")).unwrap();
        assert!(sink_for(&data).is_err());
        let mini = root.join("mini1-pcm");
        fs::write(&mini, b"").unwrap();
        fs::set_permissions(&mini, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(sink_for(&data).unwrap(), mini);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fits_checks_android_relay_socket_env() {
        let sock = relay_sock();
        assert_eq!(sock, home().join("pcm.sock"));
        let var = format!("JARVIS_ANDROID_RELAY_SOCK={}\0", sock.display());
        let with = format!("PATH=/system/bin\0{var}JARVIS_ANDROID_SINK=/data/aaudio-sink\0");
        let without = "PATH=/system/bin\0JARVIS_ANDROID_SINK=/data/aaudio-sink\0";
        assert!(fits(with.as_bytes(), true));
        assert!(!fits(with.as_bytes(), false));
        assert!(!fits(without.as_bytes(), true));
        assert!(fits(without.as_bytes(), false));
    }

    fn package(body: &[u8]) -> Vec<u8> {
        let mut a = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for name in ["install.sh", "soloist"] {
            let mut h = tar::Header::new_gnu();
            h.set_size(body.len() as u64);
            h.set_mode(0o755);
            h.set_cksum();
            a.append_data(&mut h, name, body).unwrap();
        }
        a.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn only_expected_regular_arm64_files_can_be_installed() {
        let root = env::temp_dir().join(format!("spotify-archive-{}", std::process::id()));
        private_dir(&root).unwrap();
        let mut elf = [0; 64];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        assert!(extract(&package(&elf), &root, &["soloist"]).is_err());
        elf[18] = 183;
        let bytes = package(&elf);
        extract(&bytes, &root, &["soloist"]).unwrap();
        assert!(!root.join("install.sh").exists());
        assert_eq!(fs::read(root.join("soloist")).unwrap(), elf);
        assert!(extract(&bytes, &root, &["soloist"]).is_err());
        assert!(extract(&bytes, &root, &["missing"]).is_err());
        fs::remove_file(root.join("soloist")).unwrap();
        assert!(extract(&bytes[..bytes.len() - 4], &root, &["soloist"]).is_err());
        atomic(&root.join("active"), "../../").unwrap();
        assert_eq!(active(&root), None);
        atomic(&root.join("active"), "B").unwrap();
        assert_eq!(active(&root), Some("B"));
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn logs_only_fixed_diagnostics_even_across_read_boundaries() {
        let path = env::temp_dir().join(format!("spotify-markers-{}", std::process::id()));
        let log = fs::File::create(&path).unwrap();
        let data = format!(
            "{}client expired; client expired; token=private; CURLE_SSL_CACERT_BADFILE",
            " ".repeat(4090)
        );
        collect_status(data.as_bytes(), std::sync::Arc::new(log)).await;
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "client expired\nssl_cacert_badfile\n"
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn ca_bundle_extracts_only_pem_blocks_from_android_cacerts() {
        let root = env::temp_dir().join(format!("spotify-cacerts-{}", std::process::id()));
        let certs = root.join("cacerts");
        fs::create_dir_all(&certs).unwrap();
        let out = root.join(CA_FILE);
        assert!(ca_bundle_from(&certs, &out).is_err());
        fs::write(
            certs.join("a.0"),
            "Certificate:\n  Subject: CN=Root A\n-----BEGIN CERTIFICATE-----\r\nQUFB\r\n-----END CERTIFICATE-----\r\nSHA1 Fingerprint=00\n",
        )
        .unwrap();
        fs::write(certs.join("junk.txt"), "no pem here").unwrap();
        fs::write(
            certs.join("b.0"),
            "-----BEGIN CERTIFICATE-----\nQkJC\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        assert_eq!(ca_bundle_from(&certs, &out).unwrap(), 2);
        let text = fs::read_to_string(&out).unwrap();
        assert_eq!(
            text,
            "-----BEGIN CERTIFICATE-----\nQUFB\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\nQkJC\n-----END CERTIFICATE-----\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_arch = "aarch64")]
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "only in an isolated Android staging directory without user data"]
    async fn device_setup() {
        let cwd = env::current_dir().unwrap();
        assert!(cwd.to_string_lossy().contains("/.music-qa-") && !home().exists());
        assert!(managed());
        let setup = Setup::new(Default::default());
        let fake = Order::new("spak_TESTKEY-1234567890", "QA", None).unwrap();
        assert_eq!(run(&setup, &Job::Install(fake)).await.unwrap(), Stage::Done);
        println!("QA installed version {}", version().unwrap());
        let soloist = crate::soloist::Soloist::new(home());
        assert!(matches!(
            soloist.reach().await,
            crate::soloist::Reach::LoggedOut
        ));
        println!("QA ctl logged out");
        stop(&mut *setup.child.lock().await).await.unwrap();
        run(&setup, &Job::Reroute(home())).await.unwrap();
        assert!(matches!(
            soloist.reach().await,
            crate::soloist::Reach::LoggedOut
        ));
        println!("QA restarted");
        run(&setup, &Job::Remove(home())).await.unwrap();
        assert!(!home().exists());
        println!("QA removed");
    }
}
