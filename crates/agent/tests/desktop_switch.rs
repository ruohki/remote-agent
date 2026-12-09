//! The video pipeline survives any number of desktop switches.
//!
//! On Windows every switch to or from the secure desktop (UAC prompt, lock, sign-in,
//! Ctrl+Alt+Del) can leave the screen uncapturable for a moment, which the pipeline may answer
//! with a reopen. The reopen budget used to be spent over the whole session, so the second UAC
//! prompt (four switches) ended it. The budget is for failures *in a row*.

mod support;

use anyhow::{bail, Result};
use protocol::common::{DisplayInfo, VideoCodec};
use remote_agent::audio::AudioSource;
use remote_agent::capture::{CaptureConfig, Capturer, Frame};
use remote_agent::encode::{Encoder, EncoderConfig};
use remote_agent::session::media::MediaFactory;
use remote_agent::session::video::{PipelineConfig, PipelineEvent, VideoPipeline};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use support::FakeMedia;
use tokio::sync::mpsc;

/// Capture errors per simulated switch: enough to force a pipeline reopen.
const ERRORS_PER_SWITCH: u32 = 6;
/// Good frames between switches.
const FRAMES_BETWEEN: u32 = 10;

/// Wraps [`FakeMedia`]; its capturers fail on a schedule shared across reopens.
#[derive(Clone)]
struct SwitchingMedia {
    inner: FakeMedia,
    /// Capture calls so far, across every capturer this factory made.
    calls: Arc<AtomicU32>,
    /// Number of switches to simulate; `u32::MAX` = the screen never comes back.
    switches: u32,
}

struct SwitchingCapturer {
    inner: Box<dyn Capturer>,
    calls: Arc<AtomicU32>,
    switches: u32,
}

impl Capturer for SwitchingCapturer {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame>> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let period = FRAMES_BETWEEN + ERRORS_PER_SWITCH;
        let switch = n / period;
        let never_back = self.switches == u32::MAX && n >= FRAMES_BETWEEN;
        if never_back || (switch < self.switches && n % period >= FRAMES_BETWEEN) {
            bail!("DuplicateOutput: E_ACCESSDENIED (simulated desktop switch {switch})");
        }
        self.inner.next_frame(timeout)
    }

    fn size(&self) -> (u32, u32) {
        self.inner.size()
    }

    fn stop(&mut self) {
        self.inner.stop()
    }
}

impl MediaFactory for SwitchingMedia {
    fn list_displays(&self) -> Result<Vec<DisplayInfo>> {
        self.inner.list_displays()
    }

    fn available_codecs(&self) -> Vec<VideoCodec> {
        self.inner.available_codecs()
    }

    fn create_capturer(&self, cfg: &CaptureConfig) -> Result<Box<dyn Capturer>> {
        Ok(Box::new(SwitchingCapturer {
            inner: self.inner.create_capturer(cfg)?,
            calls: Arc::clone(&self.calls),
            switches: self.switches,
        }))
    }

    fn create_encoder(&self, cfg: &EncoderConfig) -> Result<Box<dyn Encoder>> {
        self.inner.create_encoder(cfg)
    }

    fn create_cursor_source(&self) -> Option<Box<dyn remote_agent::cursor::CursorSource>> {
        None
    }

    fn audio_available(&self) -> bool {
        false
    }

    fn create_audio_source(&self) -> Result<Box<dyn AudioSource>> {
        bail!("no audio")
    }
}

fn cfg() -> PipelineConfig {
    PipelineConfig {
        display_index: 0,
        codec: VideoCodec::H264,
        max_fps: 60,
        max_bitrate_kbps: 4000,
        show_cursor: false,
        viewport: None,
    }
}

/// Run the pipeline until `calls` capture calls happened or it failed; returns the failure.
async fn run(media: SwitchingMedia, until_calls: u32, limit: Duration) -> Option<String> {
    let calls = Arc::clone(&media.calls);
    let (frame_tx, mut frame_rx) = mpsc::channel(8);
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let media: Arc<dyn MediaFactory> = Arc::new(media);
    let _pipeline =
        tokio::task::spawn_blocking(move || VideoPipeline::start(media, cfg(), frame_tx, ev_tx))
            .await
            .unwrap()
            .expect("pipeline starts");
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        tokio::select! {
            _ = frame_rx.recv() => {}
            ev = ev_rx.recv() => match ev {
                Some(PipelineEvent::Failed(msg)) => return Some(msg),
                Some(_) => {}
                None => return Some("pipeline event channel closed".into()),
            },
            _ = tokio::time::sleep_until(deadline) => {
                panic!("only {} capture calls within {limit:?}", calls.load(Ordering::SeqCst));
            }
        }
        if calls.load(Ordering::SeqCst) >= until_calls {
            return None;
        }
    }
}

#[tokio::test]
async fn many_desktop_switches_do_not_end_the_session() {
    // Two UAC prompts plus a lock and unlock: six switches, each costing a reopen.
    let switches = 6;
    let media = SwitchingMedia {
        inner: FakeMedia::default(),
        calls: Arc::new(AtomicU32::new(0)),
        switches,
    };
    let after_last = switches * (FRAMES_BETWEEN + ERRORS_PER_SWITCH) + FRAMES_BETWEEN;
    if let Some(msg) = run(media, after_last, Duration::from_secs(30)).await {
        panic!("pipeline gave up after recoverable switches: {msg}");
    }
}

#[tokio::test]
async fn a_screen_that_never_comes_back_still_ends_the_session() {
    let media = SwitchingMedia {
        inner: FakeMedia::default(),
        calls: Arc::new(AtomicU32::new(0)),
        switches: u32::MAX,
    };
    let failed = run(media, u32::MAX, Duration::from_secs(30)).await;
    assert!(
        failed.is_some_and(|m| m.contains("capture keeps failing")),
        "expected the pipeline to give up"
    );
}
