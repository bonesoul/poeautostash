//! poeautostash: screenshots the Path of Exile window while switched on with F7.
//!
//! F7 starts taking screenshots of the game, one every interval; F7 again stops. The hotkey works while the game
//! has the keyboard. An icon in the taskbar's notification area says what the program is doing and has a menu. On an HDR screen the screenshots hold the colours the game drew (see `capture`).

mod capture;
mod display;
mod recorder;
mod scrgb;
mod tray;
mod window;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Console::SetConsoleCtrlHandler;
use windows::Win32::System::Diagnostics::Debug::Beep;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey, VK_F7,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, PostThreadMessageW, SW_SHOWNORMAL, WM_APP, WM_HOTKEY,
    WM_QUIT,
};
use windows::core::{BOOL, HSTRING, PCWSTR, w};

use recorder::{Recorder, Settings};
use tray::{Choice, Tray};

/// Prints a line with the time of day in front.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {{
        // SAFETY: no preconditions.
        let now = unsafe { ::windows::Win32::System::SystemInformation::GetLocalTime() };
        println!("[{:02}:{:02}:{:02}] {}", now.wHour, now.wMinute, now.wSecond, format_args!($($arg)*));
    }};
}

const HOTKEY_ID: i32 = 1;

/// To the main thread's queue, from a run's thread: the run ended by itself (the game closed, or something
/// failed). Its number comes along, for a late notice of an old run not to be taken for the current one's.
const MSG_RUN_ENDED: u32 = WM_APP + 10;

const USAGE: &str = "\
poeautostash: screenshots the Path of Exile window while switched on with F7.

Usage: poeautostash [options]

  F7 starts taking screenshots of the game; F7 again stops. The icon in the
  taskbar's notification area has a menu with the same, and Exit. Ctrl+C quits
  too.

Options:
  --interval <ms>    Time from one screenshot to the next (default 1000)
  --out <folder>     Where the screenshots go (default: screenshots)
  --window <title>   Capture the window with this title instead of Path of Exile's
  --once             Take one screenshot now and quit (no hotkey)
  --no-sound         No beeps on start and stop
  -h, --help         This text";

struct Options {
    settings: Settings,
    window: Option<String>,
    once: bool,
    sound: bool,
}

/// The main thread's id, for the console's Ctrl+C handler to post the quit message to.
static MAIN_THREAD: AtomicU32 = AtomicU32::new(0);

fn main() -> ExitCode {
    let options = match parse(std::env::args().skip(1)) {
        Ok(Some(options)) => options,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(problem) => {
            eprintln!("{problem}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    // Window rectangles in real pixels, whatever the screen's scaling: the capture is cropped by them.
    // SAFETY: no preconditions; fails harmlessly when the awareness is already set.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };

    // The Windows Runtime, for the capture, held by the main thread for as long as the program runs. Each run's
    // thread joins this apartment by itself. Were a run's thread the one to initialise it, it would be torn down
    // when that thread ends, and the next run would crash on the factories `windows` keeps from the first.
    // SAFETY: no preconditions.
    if let Err(error) = unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
        log!("The Windows Runtime could not be initialised: {error}");
        return ExitCode::FAILURE;
    }

    if options.once {
        once(&options)
    } else {
        listen(&options)
    }
}

/// `--once`: one screenshot, now.
fn once(options: &Options) -> ExitCode {
    let Some(window) = window::find(options.window.as_deref()) else {
        log!("{}", not_found(options));
        return ExitCode::FAILURE;
    };

    log!("Window: \"{}\"", window.title);
    match recorder::capture_once(&window, &options.settings) {
        Ok(_) => ExitCode::SUCCESS,
        Err(error) => {
            log!("Screenshot failed: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Waits for F7, or a pick from the tray icon's menu, and switches the screenshotting on and off, until Exit or
/// Ctrl+C.
fn listen(options: &Options) -> ExitCode {
    // SAFETY: no preconditions.
    MAIN_THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);

    // SAFETY: registers the hotkey for this thread's message queue; unregistered below.
    if let Err(error) = unsafe { RegisterHotKey(None, HOTKEY_ID, MOD_NOREPEAT, u32::from(VK_F7.0)) }
    {
        log!("F7 could not be registered as a hotkey (is another program using it?): {error}");
        return ExitCode::FAILURE;
    }

    // SAFETY: the handler is a function that lives as long as the process.
    let _ = unsafe { SetConsoleCtrlHandler(Some(on_console_ctrl), true) };

    // The program works without its icon: F7 and Ctrl+C remain.
    let mut tray = match Tray::new(tip(false)) {
        Ok(tray) => Some(tray),
        Err(error) => {
            log!("No icon in the notification area: {error}");
            None
        }
    };

    log!(
        "Ready. F7 starts screenshotting the game every {} ms into \"{}\"; F7 again stops. Ctrl+C quits.",
        options.settings.interval.as_millis(),
        options.settings.out.display()
    );

    let mut recorder: Option<Recorder> = None;
    let mut runs = 0usize;
    let mut message = MSG::default();
    // SAFETY: `message` is valid for writes. 0 is WM_QUIT, -1 an error: both end the loop.
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
        if !message.hwnd.0.is_null() {
            // The tray's hidden window's: it passes what matters back to this queue.
            // SAFETY: the message is the one just received.
            unsafe { DispatchMessageW(&message) };
            continue;
        }

        match message.message {
            WM_HOTKEY if message.wParam.0 == HOTKEY_ID as usize => {
                recorder = toggle(recorder, options, &mut runs);
            }
            tray::MSG_MENU => {
                let running = is_running(&recorder);
                match tray.as_ref().and_then(|tray| tray.menu(running)) {
                    Some(Choice::Toggle) => recorder = toggle(recorder, options, &mut runs),
                    Some(Choice::OpenFolder) => open_folder(&options.settings.out),
                    Some(Choice::Exit) => break,
                    None => {}
                }
            }
            tray::MSG_RESTORE => {
                if let Some(tray) = &tray {
                    tray.restore();
                }
            }
            MSG_RUN_ENDED if message.wParam.0 == runs => {
                if let Some(ended) = recorder.take() {
                    ended.stop(); // it has ended: this only waits for its thread
                }
            }
            _ => {}
        }

        if let Some(tray) = &mut tray {
            tray.set_tip(tip(is_running(&recorder)));
        }
    }

    if let Some(recorder) = recorder {
        recorder.stop();
    }

    drop(tray); // takes the icon out of the notification area
    // SAFETY: registered above on this thread.
    let _ = unsafe { UnregisterHotKey(None, HOTKEY_ID) };
    ExitCode::SUCCESS
}

fn is_running(recorder: &Option<Recorder>) -> bool {
    recorder.as_ref().is_some_and(Recorder::is_running)
}

/// The tray icon's tooltip.
fn tip(running: bool) -> &'static str {
    if running {
        "poeautostash: screenshotting (F7 stops)"
    } else {
        "poeautostash: idle (F7 starts screenshotting)"
    }
}

/// F7, or the menu: stops the run in progress, or starts one, the `runs`-th.
fn toggle(recorder: Option<Recorder>, options: &Options, runs: &mut usize) -> Option<Recorder> {
    if let Some(recorder) = recorder {
        let was_running = recorder.is_running();
        recorder.stop(); // one that ended by itself has said so already: F7 then starts anew
        if was_running {
            beep(options.sound, Tone::Stop);
            return None;
        }
    }

    let Some(window) = window::find(options.window.as_deref()) else {
        log!("{}", not_found(options));
        beep(options.sound, Tone::Problem);
        return None;
    };

    if window.is_minimised() {
        log!("The game is minimised: its picture comes once it's back on screen.");
    }

    log!(
        "Started: screenshotting \"{}\" every {} ms. F7 stops.",
        window.title,
        options.settings.interval.as_millis()
    );
    beep(options.sound, Tone::Start);
    *runs += 1;
    let (sound, run, main_thread) = (options.sound, *runs, MAIN_THREAD.load(Ordering::SeqCst));
    Some(Recorder::start(
        &window,
        options.settings.clone(),
        move || {
            beep(sound, Tone::Problem);
            // SAFETY: posting to a thread id is safe whatever the id.
            let _ =
                unsafe { PostThreadMessageW(main_thread, MSG_RUN_ENDED, WPARAM(run), LPARAM(0)) };
        },
    ))
}

/// Opens the screenshots' folder in Explorer, made first when there is none yet.
fn open_folder(folder: &Path) {
    match fs::create_dir_all(folder).and_then(|()| std::path::absolute(folder)) {
        Ok(folder) => {
            // SAFETY: the strings are valid for the call.
            unsafe {
                ShellExecuteW(
                    None,
                    w!("open"),
                    &HSTRING::from(folder.as_os_str()),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                );
            }
        }
        Err(error) => log!(
            "The folder \"{}\" could not be opened: {error}",
            folder.display()
        ),
    }
}

fn not_found(options: &Options) -> String {
    match &options.window {
        Some(title) => format!("No window titled \"{title}\" was found."),
        None => "Path of Exile's window was not found: is the game running?".to_owned(),
    }
}

enum Tone {
    Start,
    Stop,
    Problem,
}

/// A short beep that says what F7 did, for when the game covers this window.
fn beep(sound: bool, tone: Tone) {
    if !sound {
        return;
    }

    thread::spawn(move || {
        let notes: &[(u32, u32)] = match tone {
            Tone::Start => &[(660, 70), (990, 90)],
            Tone::Stop => &[(990, 70), (660, 90)],
            Tone::Problem => &[(330, 250)],
        };
        for &(frequency, milliseconds) in notes {
            // SAFETY: no preconditions.
            let _ = unsafe { Beep(frequency, milliseconds) };
        }
    });
}

/// Ctrl+C, Ctrl+Break or the console closing: ends the message loop, which stops the run and quits.
unsafe extern "system" fn on_console_ctrl(_kind: u32) -> BOOL {
    let main_thread = MAIN_THREAD.load(Ordering::SeqCst);
    // SAFETY: posting to a thread id is safe whatever the id.
    let posted = unsafe { PostThreadMessageW(main_thread, WM_QUIT, WPARAM(0), LPARAM(0)) };
    posted.is_ok().into()
}

/// The options from the command line; `None` when help was asked for.
fn parse(mut args: impl Iterator<Item = String>) -> Result<Option<Options>, String> {
    let mut options = Options {
        settings: Settings {
            interval: Duration::from_millis(1000),
            out: PathBuf::from("screenshots"),
        },
        window: None,
        once: false,
        sound: true,
    };

    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value."));
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "--once" => options.once = true,
            "--no-sound" => options.sound = false,
            "--interval" => {
                let text = value("--interval")?;
                let milliseconds: u64 = text
                    .parse()
                    .map_err(|_| format!("--interval takes milliseconds, not \"{text}\"."))?;
                if milliseconds == 0 {
                    return Err("--interval must be at least 1 ms.".to_owned());
                }

                options.settings.interval = Duration::from_millis(milliseconds);
            }
            "--out" => options.settings.out = PathBuf::from(value("--out")?),
            "--window" => options.window = Some(value("--window")?),
            other => return Err(format!("Unknown option: {other}")),
        }
    }

    Ok(Some(options))
}
