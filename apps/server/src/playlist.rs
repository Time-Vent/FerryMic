//! 连续播放：把一组音效（界面上当前文件夹里看得到的卡片）按卡片顺序或随机顺序一个接一个播放。
//! Continuous play: plays a set of sounds (the cards visible in the current folder) one
//! after another, in card order or shuffled.
//!
//! - 放在后端而不是界面里：窗口最小化到托盘、只用手机遥控时也能接着播，电脑和手机同时开着
//!   也不会各放一遍。
//!   It lives in the back end rather than the UI, so it keeps going while the window is
//!   in the tray or only the phone is used, and a PC + phone pair doesn't play it twice.
//! - 一个小线程每 30 ms 看一眼 [`PlayingSet`]：当前音效**自然播完**（最后看到的进度离结尾
//!   不到 [`END_SLACK_SECS`]）就放下一个；**中途消失**（被停止、被独占音效打断、按了全部停止）
//!   就结束连续播放——谁停的都一样，不用在每个停止入口单独处理。
//!   A small thread checks [`PlayingSet`] every 30 ms: when the current sound **ends
//!   naturally** (last seen within [`END_SLACK_SECS`] of its end) the next one starts;
//!   when it **vanishes midway** (stopped, cut off by an exclusive sound, stop all) the
//!   run ends — whoever stopped it, so no stop path needs special handling.
//! - 循环模式的音效会一直循环，直到被停止（于是连续播放也随之结束）。
//!   A looping sound keeps looping until stopped (which then ends the run).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use soundboard::{BoardCommand, SoundId};

use crate::audio::PlayingSet;
use crate::library::Library;
use crate::loader::Player;

/// 检查间隔。Poll interval.
const POLL: Duration = Duration::from_millis(30);
/// 最后看到的进度离结尾不到这么多秒，就算自然播完（轮询间隔 + 音频缓冲的余量）。
/// Last seen within this many seconds of the end = ended naturally (poll interval +
/// audio buffer slack).
const END_SLACK_SECS: f32 = 0.3;
/// 时长未知（还在加载）时，最多等多久它开始播放，超时就跳过。
/// How long to wait for a sound of unknown length (still loading) to start before skipping it.
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// 时长已知时，在「时长 + 这段宽限」内一直没看到它在播（太短、落在两次检查之间），就当播完了。
/// With a known length, not seeing it play within "length + this grace" (too short,
/// fell between two checks) counts as finished.
const START_GRACE_SECS: f32 = 1.0;

/// 连续播放状态（供界面显示）。Run status (for the UI).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlaylistStatus {
    pub shuffle: bool,
    /// 当前是第几个（从 1 开始）。Current position (1-based).
    pub index: usize,
    pub total: usize,
    pub current: SoundId,
}

/// 一次检查的结论。The outcome of one check.
#[derive(Debug, PartialEq)]
enum Step {
    Wait,
    Advance,
    Cancel,
}

/// 一次连续播放。One run.
struct Run {
    queue: Vec<SoundId>,
    pos: usize,
    shuffle: bool,
    /// 当前音效什么时候发出的播放请求。When the current sound was requested.
    started: Instant,
    /// 已经看到它在播。It has been seen playing.
    seen: bool,
    last_progress: f32,
}

impl Run {
    fn current(&self) -> SoundId {
        self.queue[self.pos]
    }

    /// 根据这次看到的进度决定怎么做。`length_secs` = 时长 / 倍速（未知为 None）。
    /// Decide from this check's progress. `length_secs` = duration / speed (None if unknown).
    fn observe(
        &mut self,
        progress: Option<f32>,
        failed: bool,
        length_secs: Option<f32>,
        waited: Duration,
    ) -> Step {
        match progress {
            Some(p) => {
                self.seen = true;
                self.last_progress = p;
                Step::Wait
            }
            None if !self.seen => {
                let timed_out = match length_secs {
                    Some(len) => waited.as_secs_f32() > len + START_GRACE_SECS,
                    None => waited > START_TIMEOUT,
                };
                if failed || timed_out {
                    Step::Advance
                } else {
                    Step::Wait
                }
            }
            None => match length_secs {
                Some(len) if (1.0 - self.last_progress).max(0.0) * len > END_SLACK_SECS => {
                    Step::Cancel
                }
                _ => Step::Advance,
            },
        }
    }
}

/// 连续播放控制器。Continuous-play controller.
pub struct Playlist {
    run: Mutex<Option<Run>>,
    player: Arc<Player>,
    library: Arc<Library>,
    playing: Arc<PlayingSet>,
}

impl Playlist {
    /// 创建并启动检查线程。Create the controller and start its polling thread.
    pub fn new(player: Arc<Player>, library: Arc<Library>, playing: Arc<PlayingSet>) -> Arc<Self> {
        let this = Arc::new(Self {
            run: Mutex::new(None),
            player,
            library,
            playing,
        });
        let worker = this.clone();
        std::thread::Builder::new()
            .name("soundbridge-playlist".into())
            .spawn(move || loop {
                std::thread::sleep(POLL);
                worker.tick();
            })
            .expect("spawn playlist thread");
        this
    }

    /// 开始连续播放：先停掉正在播的，再从第一个开始。跳过不存在或加载失败的音效。
    /// Start a run: stop whatever plays, then begin with the first sound. Missing or
    /// broken sounds are skipped.
    pub fn start(&self, ids: Vec<SoundId>, shuffle: bool) -> Result<PlaylistStatus, String> {
        let mut queue: Vec<SoundId> = ids
            .into_iter()
            .filter(|&id| {
                self.library.entry(id).is_some() && self.library.runtime(id).error.is_none()
            })
            .collect();
        queue.dedup();
        if queue.is_empty() {
            return Err(tr!("没有可以播放的音效", "No sounds to play").into());
        }
        if shuffle {
            shuffle_in_place(&mut queue);
        }
        let mut run = self.run.lock().unwrap();
        self.player.send(BoardCommand::StopAll);
        *run = Some(Run {
            queue,
            pos: 0,
            shuffle,
            started: Instant::now(),
            seen: false,
            last_progress: 0.0,
        });
        let r = run.as_ref().unwrap();
        self.player.trigger(r.current());
        Ok(status_of(r))
    }

    /// 结束连续播放并停掉当前音效。End the run and stop the current sound.
    pub fn stop(&self) {
        if let Some(r) = self.run.lock().unwrap().take() {
            self.player.send(BoardCommand::Stop {
                sound_id: r.current(),
            });
        }
    }

    /// 跳到下一个。Skip to the next sound.
    pub fn next(&self) -> Option<PlaylistStatus> {
        let mut run = self.run.lock().unwrap();
        if let Some(r) = run.as_ref() {
            self.player.send(BoardCommand::Stop {
                sound_id: r.current(),
            });
        }
        self.advance(&mut run);
        run.as_ref().map(status_of)
    }

    pub fn status(&self) -> Option<PlaylistStatus> {
        self.run.lock().unwrap().as_ref().map(status_of)
    }

    /// 检查当前音效，必要时换下一个或结束。Check the current sound; advance or end if needed.
    fn tick(&self) {
        let mut run = self.run.lock().unwrap();
        let Some(r) = run.as_mut() else { return };
        let id = r.current();
        let progress = self
            .playing
            .snapshot()
            .into_iter()
            .find(|(i, _)| *i == id)
            .map(|(_, p)| p);
        let entry = self.library.entry(id);
        let rt = self.library.runtime(id);
        let failed = entry.is_none() || rt.error.is_some();
        let speed = entry.map(|e| e.meta.speed).unwrap_or(1.0).max(0.01);
        let length = rt.duration_secs.map(|d| d / speed);
        match r.observe(progress, failed, length, r.started.elapsed()) {
            Step::Wait => {}
            Step::Advance => self.advance(&mut run),
            Step::Cancel => *run = None,
        }
    }

    /// 放下一个；已经是最后一个就结束。Play the next one; end after the last.
    fn advance(&self, run: &mut Option<Run>) {
        let Some(r) = run.as_mut() else { return };
        if r.pos + 1 >= r.queue.len() {
            *run = None;
            return;
        }
        r.pos += 1;
        r.started = Instant::now();
        r.seen = false;
        r.last_progress = 0.0;
        self.player.trigger(r.current());
    }
}

fn status_of(r: &Run) -> PlaylistStatus {
    PlaylistStatus {
        shuffle: r.shuffle,
        index: r.pos + 1,
        total: r.queue.len(),
        current: r.current(),
    }
}

/// 洗牌（Fisher–Yates，随机数来自系统随机种子的 SipHash，和访问码一样，不用额外依赖）。
/// Shuffle (Fisher–Yates; randomness from SipHash keyed by OS randomness, like the access
/// code — no extra dependency).
fn shuffle_in_place(v: &mut [SoundId]) {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let state = RandomState::new();
    for i in (1..v.len()).rev() {
        let mut h = state.build_hasher();
        h.write_usize(i);
        let j = (h.finish() % (i as u64 + 1)) as usize;
        v.swap(i, j);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run() -> Run {
        Run {
            queue: vec![1, 2, 3],
            pos: 0,
            shuffle: false,
            started: Instant::now(),
            seen: false,
            last_progress: 0.0,
        }
    }

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn natural_end_advances_midway_stop_cancels() {
        // 播到 98%（2 秒长的音效还剩 0.04 秒）后消失：自然播完。
        // Vanishes after 98% (0.04 s left of 2 s): ended naturally.
        let mut r = run();
        assert_eq!(r.observe(Some(0.5), false, Some(2.0), ms(1000)), Step::Wait);
        assert_eq!(
            r.observe(Some(0.98), false, Some(2.0), ms(1960)),
            Step::Wait
        );
        assert_eq!(r.observe(None, false, Some(2.0), ms(2000)), Step::Advance);

        // 播到一半就消失：被停止了。Vanishes halfway: it was stopped.
        let mut r = run();
        assert_eq!(r.observe(Some(0.5), false, Some(2.0), ms(1000)), Step::Wait);
        assert_eq!(r.observe(None, false, Some(2.0), ms(1030)), Step::Cancel);
    }

    #[test]
    fn waits_for_loading_and_skips_broken_or_missed_sounds() {
        // 还没开始、时长未知（加载中）：继续等，超时才跳过。
        // Not started, unknown length (loading): keep waiting; skip only after the timeout.
        let mut r = run();
        assert_eq!(r.observe(None, false, None, ms(3000)), Step::Wait);
        assert_eq!(
            r.observe(None, false, None, START_TIMEOUT + ms(1)),
            Step::Advance
        );
        // 加载失败：马上跳过。Failed to load: skip right away.
        assert_eq!(run().observe(None, true, None, ms(10)), Step::Advance);
        // 很短的音效落在两次检查之间：过了「时长 + 宽限」就当播完。
        // A very short sound fell between two checks: done after "length + grace".
        let mut r = run();
        assert_eq!(r.observe(None, false, Some(0.02), ms(500)), Step::Wait);
        assert_eq!(r.observe(None, false, Some(0.02), ms(1100)), Step::Advance);
    }

    #[test]
    fn shuffle_keeps_every_sound_once() {
        let mut v: Vec<SoundId> = (1..=50).collect();
        shuffle_in_place(&mut v);
        let mut sorted = v.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (1..=50).collect::<Vec<_>>());
        assert_ne!(v, sorted, "50 张牌洗完还按顺序的概率可以忽略");
    }
}
