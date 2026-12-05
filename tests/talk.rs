use spotify_core::soloist::{Op, SpotState};
use spotify_core::talk::{Mark, Player, Talk, run_start_with};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Stub {
    state: Mutex<SpotState>,
    ops: Mutex<Vec<Op>>,
}

impl Stub {
    fn new(status: &str) -> Arc<Stub> {
        Arc::new(Stub {
            state: Mutex::new(SpotState { status: status.into(), uri: "u1".into(), ..Default::default() }),
            ops: Mutex::new(vec![]),
        })
    }
    fn ops(&self) -> Vec<Op> {
        self.ops.lock().unwrap().clone()
    }
}

impl Player for Stub {
    fn now(&self) -> Pin<Box<dyn Future<Output = Option<SpotState>> + Send + '_>> {
        Box::pin(async move { Some(self.state.lock().unwrap().clone()) })
    }
    fn cmd(&self, op: Op) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            match op {
                Op::Pause => self.state.lock().unwrap().status = "paused".into(),
                Op::Resume => self.state.lock().unwrap().status = "playing".into(),
                _ => {}
            }
            self.ops.lock().unwrap().push(op);
            Ok(())
        })
    }
}

async fn until(f: impl Fn() -> bool) -> bool {
    for _ in 0..100 {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(150)).await;
}

#[tokio::test]
async fn pause_then_resume() {
    let s = Stub::new("playing");
    let t = Arc::new(Talk::default());
    t.handle(Mark::Start, s.clone());
    assert!(t.in_talk());
    assert!(until(|| s.ops() == vec![Op::Pause]).await);
    t.handle(Mark::Start, s.clone()); // второй Start не перезаписывает паузу
    settle().await;
    t.handle(Mark::End, s.clone());
    assert!(until(|| s.ops() == vec![Op::Pause, Op::Resume]).await);
    assert!(!t.in_talk());
}

#[tokio::test]
async fn failsafe_ends_talk() {
    let s = Stub::new("playing");
    let t = Arc::new(Talk::new(Duration::from_millis(50)));
    t.handle(Mark::Start, s.clone());
    assert!(until(|| s.ops() == vec![Op::Pause, Op::Resume]).await);
    assert!(!t.in_talk());
}

#[tokio::test]
async fn user_pause_mid_talk_blocks_resume() {
    let s = Stub::new("playing");
    let t = Arc::new(Talk::default());
    t.handle(Mark::Start, s.clone());
    assert!(until(|| s.ops() == vec![Op::Pause]).await);
    t.user_paused();
    t.handle(Mark::End, s.clone());
    settle().await;
    assert_eq!(s.ops(), vec![Op::Pause]);
}

#[tokio::test]
async fn deferred_play_runs_at_end() {
    let s = Stub::new("playing");
    let t = Arc::new(Talk::default());
    t.handle(Mark::Start, s.clone());
    assert!(until(|| s.ops() == vec![Op::Pause]).await);
    assert!(t.defer(Op::Play(Some("u2".into()))));
    t.handle(Mark::End, s.clone());
    assert!(until(|| s.ops().len() == 2).await);
    settle().await;
    assert_eq!(s.ops(), vec![Op::Pause, Op::Play(Some("u2".into()))]);
}

#[tokio::test]
async fn start_when_idle_still_defers() {
    let s = Stub::new("paused");
    let t = Arc::new(Talk::default());
    t.handle(Mark::Start, s.clone());
    settle().await;
    assert!(s.ops().is_empty());
    assert!(t.defer(Op::Play(None)));
    t.handle(Mark::End, s.clone());
    assert!(until(|| s.ops() == vec![Op::Play(None)]).await);
}

struct FailFirstNow {
    inner: Arc<Stub>,
    fails: Mutex<u32>,
}

impl Player for FailFirstNow {
    fn now(&self) -> Pin<Box<dyn Future<Output = Option<SpotState>> + Send + '_>> {
        Box::pin(async move {
            {
                let mut f = self.fails.lock().unwrap();
                if *f > 0 {
                    *f -= 1;
                    return None;
                }
            }
            self.inner.now().await
        })
    }
    fn cmd(&self, op: Op) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        self.inner.cmd(op)
    }
}

#[tokio::test]
async fn pause_retries_failed_now() {
    let s = Stub::new("playing");
    let p = Arc::new(FailFirstNow { inner: s.clone(), fails: Mutex::new(1) });
    let t = Arc::new(Talk::default());
    t.handle(Mark::Start, p);
    assert!(until(|| s.ops() == vec![Op::Pause]).await);
}

/// Заглушка: после Play показывает перемешивание `after_play`; Shuffle(on) его выставляет.
struct ShuffleStub {
    inner: Arc<Stub>,
    after_play: bool,
}
impl Player for ShuffleStub {
    fn now(&self) -> Pin<Box<dyn Future<Output = Option<SpotState>> + Send + '_>> {
        self.inner.now()
    }
    fn cmd(&self, op: Op) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        match &op {
            Op::Play(_) => self.inner.state.lock().unwrap().shuffle = self.after_play,
            Op::Shuffle(on) => self.inner.state.lock().unwrap().shuffle = *on,
            _ => {}
        }
        self.inner.cmd(op)
    }
}

async fn deferred_with_shuffle(ops: Vec<Op>, want: bool, sticky: bool) -> Vec<Op> {
    let s = Stub::new("playing");
    let p = Arc::new(ShuffleStub { inner: s.clone(), after_play: sticky });
    let t = Arc::new(Talk::new(Duration::from_secs(60)));
    t.handle(Mark::Start, p.clone());
    assert!(t.in_talk());
    assert!(t.defer_start(ops, Some(want)));
    t.handle(Mark::End, p);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    s.ops()
}

#[tokio::test(flavor = "current_thread")]
async fn deferred_liked_rechecks_shuffle_off() {
    let ops = deferred_with_shuffle(vec![Op::Shuffle(false), Op::Play(Some("c".into()))], false, true).await;
    let tail: Vec<Op> = ops.into_iter().skip_while(|o| *o != Op::Shuffle(false)).collect();
    assert_eq!(tail, vec![Op::Shuffle(false), Op::Play(Some("c".into())), Op::Shuffle(false)]);
}

#[tokio::test(flavor = "current_thread")]
async fn deferred_liked_shuffle_rechecks_shuffle_on_and_next() {
    let ops = deferred_with_shuffle(vec![Op::Shuffle(true), Op::Play(Some("c".into()))], true, false).await;
    let tail: Vec<Op> = ops.into_iter().skip_while(|o| *o != Op::Shuffle(true)).collect();
    assert_eq!(tail, vec![Op::Shuffle(true), Op::Play(Some("c".into())), Op::Shuffle(true), Op::Next]);
}

/// Заглушка: после Play перемешивание выключено, но перед второй сверкой само возвращается в `true`.
struct FlipStub {
    inner: Arc<Stub>,
    reads: Mutex<u32>,
}
impl Player for FlipStub {
    fn now(&self) -> Pin<Box<dyn Future<Output = Option<SpotState>> + Send + '_>> {
        let n = {
            let mut r = self.reads.lock().unwrap();
            *r += 1;
            *r
        };
        if n == 2 {
            self.inner.state.lock().unwrap().shuffle = true;
        }
        self.inner.now()
    }
    fn cmd(&self, op: Op) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        match &op {
            Op::Play(_) => self.inner.state.lock().unwrap().shuffle = false,
            Op::Shuffle(on) => self.inner.state.lock().unwrap().shuffle = *on,
            _ => {}
        }
        self.inner.cmd(op)
    }
}

#[tokio::test(flavor = "current_thread")]
async fn liked_shuffle_flip_back_is_corrected_without_next() {
    let s = Stub::new("playing");
    let p = Arc::new(FlipStub { inner: s.clone(), reads: Mutex::new(0) });
    let ms = Duration::from_millis;
    let ops = vec![Op::Shuffle(false), Op::Play(Some("c".into()))];
    run_start_with(p, ops, Some(false), &[ms(20), ms(60), ms(100), ms(140)]).await.unwrap();
    tokio::time::sleep(ms(400)).await;
    let ops = s.ops();
    assert_eq!(
        ops,
        vec![Op::Shuffle(false), Op::Play(Some("c".into())), Op::Shuffle(false)],
        "{ops:?}"
    );
    assert!(!s.state.lock().unwrap().shuffle);
    assert!(!ops.contains(&Op::Next));
}
