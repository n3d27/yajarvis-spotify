//! Запуск музыки в Soloist: команды по порядку и сверка перемешивания после Play.

use crate::soloist::{Op, Soloist, SpotState};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// Потолок сверки перемешивания от Play.
pub const MAX_RECHECK: Duration = Duration::from_secs(6);
/// Моменты сверки перемешивания (от Play): Spotify может вернуть прежнее позже.
pub const RECHECKS: [Duration; 3] = [Duration::from_millis(1000), Duration::from_millis(2500), Duration::from_millis(5000)];

type Fut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// То, что от Soloist нужно запуску; в тестах подменяется заглушкой.
pub trait Player: Send + Sync + 'static {
    fn now(&self) -> Fut<'_, Option<SpotState>>;
    fn cmd(&self, op: Op) -> Fut<'_, Result<(), String>>;
}

impl Player for Soloist {
    fn now(&self) -> Fut<'_, Option<SpotState>> {
        Box::pin(Soloist::now(self))
    }
    fn cmd(&self, op: Op) -> Fut<'_, Result<(), String>> {
        Box::pin(Soloist::cmd(self, op))
    }
}

/// Запуск: команды по порядку (сбой не-Play
/// игнорируется, сбой Play — ошибка), затем в фоне сверка перемешивания, т.к. Spotify может вернуть прежнее.
pub async fn run_start(p: Arc<dyn Player>, ops: Vec<Op>, want_shuffle: Option<bool>) -> Result<(), String> {
    run_start_with(p, ops, want_shuffle, &RECHECKS).await
}

/// Как `run_start`, но с заданными моментами сверки (от Play, по возрастанию; не дольше 6 с).
pub async fn run_start_with(
    p: Arc<dyn Player>,
    ops: Vec<Op>,
    want_shuffle: Option<bool>,
    checks: &[Duration],
) -> Result<(), String> {
    for op in ops {
        let is_play = matches!(op, Op::Play(_));
        if let Err(e) = p.cmd(op).await {
            if is_play {
                return Err(e);
            }
        }
    }
    if let Some(want) = want_shuffle {
        let checks: Vec<Duration> = checks.iter().copied().filter(|d| *d <= MAX_RECHECK).collect();
        tokio::spawn(async move {
            let began = tokio::time::Instant::now();
            let (mut first, mut good) = (true, 0);
            for at in checks {
                tokio::time::sleep_until(began + at).await;
                match p.now().await {
                    Some(s) if !s.status.is_empty() && s.shuffle == want => {
                        good += 1;
                        if good >= 2 {
                            return;
                        }
                    }
                    Some(s) if !s.status.is_empty() => {
                        good = 0;
                        let _ = p.cmd(Op::Shuffle(want)).await;
                        if want && first {
                            let _ = p.cmd(Op::Next).await;
                        }
                        first = false;
                    }
                    _ => good = 0,
                }
            }
        });
    }
    Ok(())
}
