// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Recording cues: the start / stop / done clicks.
//!
//! One persistent thread keeps a warm rodio output stream for the whole app
//! life: opening a fresh CoreAudio output at the moment the microphone comes
//! up made the start beep stutter. Callers only push to a bounded channel
//! (never blocks; a full buffer drops the beep, never the take).
//!
//! The caller decides whether cues play (a setting); this module has no
//! settings access.
use std::io::Cursor;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const START_BYTES: &[u8] = include_bytes!("../resources/sounds/click1.mp3");
const STOP_BYTES: &[u8] = include_bytes!("../resources/sounds/click2.mp3");
const COMPLETE_BYTES: &[u8] = include_bytes!("../resources/sounds/click3.mp3");

/// A second cue of the same kind inside this window, with nothing of the
/// other kind in between, is the same user action seen twice.
const EDGE_DEDUP_WINDOW: Duration = Duration::from_secs(3);

/// How long the start click stays audible after it is queued: `click1.mp3` is
/// silent for 0.10 s, loud from 0.15 to 0.45 s, then fades under -40 dBFS;
/// plus ~50 ms of output latency. A capture that starts inside this window
/// silences what it records until it ends (`capture::lead_in`), so the click
/// played through speakers does not land in the take.
pub const START_AUDIBLE_FOR: Duration = Duration::from_millis(500);

/// When the last start click was queued (`None` before the first one).
static LAST_START: Mutex<Option<Instant>> = Mutex::new(None);

/// The instant until which the last start click can still be heard, if one
/// was queued. A capture opened after it mutes nothing.
pub fn start_cue_audible_until() -> Option<Instant> {
    LAST_START
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .map(|queued| queued + START_AUDIBLE_FOR)
}

/// Runs `then` on a worker thread once the start cue just queued has been
/// heard (at once when none was). For work that silences the output: on
/// macOS « couper le son des autres apps » mutes the output device itself,
/// which swallowed the start click when it ran right after [`play`] (the cue
/// is rendered asynchronously).
pub fn after_start_cue(then: impl FnOnce() + Send + 'static) {
    let until = start_cue_audible_until();
    std::thread::spawn(move || {
        if let Some(until) = until {
            let now = Instant::now();
            if until > now {
                std::thread::sleep(until - now);
            }
        }
        then();
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cue {
    /// The take starts (click1).
    Start,
    /// The take stops (click2).
    Stop,
    /// The text landed (click3).
    Complete,
}

impl Cue {
    fn bytes(self) -> &'static [u8] {
        match self {
            Self::Start => START_BYTES,
            Self::Stop => STOP_BYTES,
            Self::Complete => COMPLETE_BYTES,
        }
    }
}

struct Player {
    tx: SyncSender<Cue>,
    last_edge: Mutex<Option<(Cue, Instant)>>,
}

fn player() -> &'static Player {
    static PLAYER: OnceLock<Player> = OnceLock::new();
    PLAYER.get_or_init(|| {
        let (tx, rx) = sync_channel::<Cue>(8);
        if let Err(e) = std::thread::Builder::new()
            .name("munrel-cues".into())
            .spawn(move || run(rx))
        {
            tracing::warn!("cues: no player thread: {e}");
        }
        Player {
            tx,
            last_edge: Mutex::new(None),
        }
    })
}

/// Opens the output stream now so the first start click is not a cold start.
pub fn warm_up() {
    let _ = player();
}

/// Queues `cue` (non-blocking).
pub fn play(cue: Cue) {
    match player().tx.try_send(cue) {
        Ok(()) if cue == Cue::Start => {
            *LAST_START.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        }
        Ok(()) => {}
        Err(e) => tracing::warn!("cues: dropped {cue:?}: {e}"),
    }
}

/// Start / stop edge, at most once per edge (a shortcut and a button can
/// report the same stop): start → stop → start still clicks every time.
pub fn play_edge(cue: Cue) {
    let p = player();
    {
        let mut last = p.last_edge.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((previous, at)) = *last {
            if previous == cue && at.elapsed() < EDGE_DEDUP_WINDOW {
                return;
            }
        }
        *last = Some((cue, Instant::now()));
    }
    play(cue);
}

/// Player thread: one warm stream, rebuilt after a render error (device gone).
fn run(rx: Receiver<Cue>) {
    let mut warm = open_stream();
    while let Ok(cue) = rx.recv() {
        if warm.is_none() {
            warm = open_stream();
        }
        let Some(stream) = warm.as_ref() else {
            tracing::warn!("cues: no audio output device, skipping {cue:?}");
            continue;
        };
        if let Err(e) = render(stream, cue) {
            tracing::warn!("cues: {cue:?} failed, rebuilding output: {e}");
            warm = None;
        }
    }
}

fn open_stream() -> Option<rodio::MixerDeviceSink> {
    match rodio::DeviceSinkBuilder::open_default_sink() {
        Ok(stream) => Some(stream),
        Err(e) => {
            tracing::warn!("cues: cannot open the output stream: {e}");
            None
        }
    }
}

/// Starts one sound on the warm stream and detaches it (overlapping cues mix).
fn render(stream: &rodio::MixerDeviceSink, cue: Cue) -> Result<(), String> {
    let player = rodio::Player::connect_new(stream.mixer());
    let source = rodio::Decoder::try_from(Cursor::new(cue.bytes())).map_err(|e| e.to_string())?;
    player.append(source);
    player.detach();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_window_stays_shorter_than_a_spoken_first_word() {
        // Longer would cut the beginning of what the user says after the click.
        assert!(START_AUDIBLE_FOR <= Duration::from_millis(600));
        assert!(START_AUDIBLE_FOR >= Duration::from_millis(450));
    }

    #[test]
    fn bundled_cues_decode() {
        for cue in [Cue::Start, Cue::Stop, Cue::Complete] {
            assert!(
                rodio::Decoder::try_from(Cursor::new(cue.bytes())).is_ok(),
                "{cue:?}"
            );
        }
    }
}
