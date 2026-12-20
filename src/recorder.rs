//! Takes screenshots of the game's window, one every interval, on a thread of its own until told to stop.

use std::error::Error;
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::System::SystemInformation::GetLocalTime;

use crate::capture::{Image, WindowCapture};
use crate::log;
use crate::window::GameWindow;

type Outcome<T> = Result<T, Box<dyn Error + Send + Sync>>;

/// How long one frame is waited for: a game that draws at all has one by then.
const FRAME_WAIT: Duration = Duration::from_millis(250);

#[derive(Clone, Debug)]
pub struct Settings {
    /// The time from one screenshot to the next.
    pub interval: Duration,
    /// The folder the screenshots go to.
    pub out: PathBuf,
}

/// A screenshotting run in progress.
pub struct Recorder {
    stop: Sender<()>,
    thread: JoinHandle<()>,
}

impl Recorder {
    /// Starts screenshotting `window`. `on_end` is called on the recorder's thread when the run ends by itself (the
    /// game closed, or something failed), not when it's stopped.
    pub fn start(
        window: &GameWindow,
        settings: Settings,
        on_end: impl FnOnce() + Send + 'static,
    ) -> Self {
        let (stop, stopped) = channel();
        let hwnd = window.hwnd.0 as isize; // a window handle is only a number: it can cross threads
        let thread = thread::spawn(move || {
            let by_itself = match record(HWND(hwnd as _), &settings, &stopped) {
                Ok(End::Stopped(saved)) => {
                    log!(
                        "Stopped: {saved} screenshot(s) saved to {}",
                        settings.out.display()
                    );
                    false
                }
                Ok(End::WindowClosed(saved)) => {
                    log!(
                        "The game's window closed: stopped, {saved} screenshot(s) saved to {}",
                        settings.out.display()
                    );
                    true
                }
                Err(error) => {
                    log!("Screenshotting failed: {error}");
                    true
                }
            };
            if by_itself {
                on_end();
            }
        });

        Self { stop, thread }
    }

    /// False once the run has ended by itself.
    pub fn is_running(&self) -> bool {
        !self.thread.is_finished()
    }

    /// Stops the run, after the screenshot being written (if any).
    pub fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.thread.join();
    }
}

enum End {
    Stopped(usize),
    WindowClosed(usize),
}

fn record(hwnd: HWND, settings: &Settings, stopped: &Receiver<()>) -> Outcome<End> {
    fs::create_dir_all(&settings.out)?;
    let mut capture = WindowCapture::new(hwnd)?;
    capture.set_measures(true); // for the first frame's report
    log!("Capture: {}", capture.mode());
    if !capture.colours_as_drawn() {
        log!("Warning: the screenshots will be brighter than the game draws them");
    }

    let (mut saved, mut waiting_said, mut first) = (0usize, false, true);
    let mut next = Instant::now();
    loop {
        if capture.is_closed() {
            return Ok(End::WindowClosed(saved));
        }

        let started = Instant::now();
        match capture.try_capture(FRAME_WAIT)? {
            Some(image) => {
                if first {
                    first = false;
                    report_range(&capture);
                    capture.set_measures(false);
                }

                let path = settings.out.join(file_name());
                save_png(&path, &image)?;
                saved += 1;
                waiting_said = false;
                log!(
                    "{} ({}x{}, {} ms)",
                    path.display(),
                    image.width,
                    image.height,
                    started.elapsed().as_millis()
                );
            }
            None if !waiting_said => {
                waiting_said = true;
                log!("No new frame: the game is minimised or its picture hasn't changed. Waiting.");
            }
            None => {}
        }

        next = (next + settings.interval).max(Instant::now());
        match stopped.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return Ok(End::Stopped(saved)),
        }
    }
}

/// One screenshot of `window`, saved to `settings.out`; its path.
pub fn capture_once(window: &GameWindow, settings: &Settings) -> Outcome<PathBuf> {
    fs::create_dir_all(&settings.out)?;
    let mut capture = WindowCapture::new(window.hwnd)?;
    capture.set_measures(true);
    log!("Capture: {}", capture.mode());

    let image = capture
        .try_capture(Duration::from_secs(2))?
        .ok_or("no frame arrived within 2 seconds (is the window minimised?)")?;
    report_range(&capture);
    let path = settings.out.join(file_name());
    save_png(&path, &image)?;
    log!("{} ({}x{})", path.display(), image.width, image.height);
    Ok(path)
}

/// Off an HDR screen: says when a good part of the picture is over SDR white, which the screenshots show as white.
fn report_range(capture: &WindowCapture) {
    if let Some(range) = capture.last_range()
        && range.share_over >= 0.001
    {
        log!(
            "Note: {:.1} % of the picture is brighter than SDR white (up to {:.1}x): HDR content, or Windows' Auto HDR at work on the game. Those pixels are saved as white.",
            range.share_over * 100.0,
            range.brightest
        );
    }
}

/// `poe-20261220-153045-123.png`, by the local time.
fn file_name() -> String {
    // SAFETY: no preconditions.
    let now = unsafe { GetLocalTime() };
    format!(
        "poe-{:04}{:02}{:02}-{:02}{:02}{:02}-{:03}.png",
        now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond, now.wMilliseconds
    )
}

fn save_png(path: &Path, image: &Image) -> Outcome<()> {
    let mut encoder = png::Encoder::new(
        BufWriter::new(File::create(path)?),
        image.width,
        image.height,
    );
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&image.rgb)?;
    writer.finish()?;
    Ok(())
}
