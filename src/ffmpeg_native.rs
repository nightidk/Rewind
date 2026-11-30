use std::ffi::{CString, c_char, c_void};
use std::io::{Read, Write};
use std::mem::transmute;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, ensure};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
    LoadLibraryExW,
};
use windows::core::{HSTRING, s};

use crate::diagnostics;

#[repr(C)]
struct Callbacks {
    context: *mut c_void,
    read: Option<unsafe extern "C" fn(*mut c_void, *mut u8, i32) -> i32>,
    write: Option<unsafe extern "C" fn(*mut c_void, *const u8, i32) -> i32>,
    stop: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
    progress: Option<unsafe extern "C" fn(*mut c_void, i64, i32)>,
    source_changed: Option<unsafe extern "C" fn(i32)>,
}

type Aac = unsafe extern "C" fn(*const c_char, i32, i32, *const c_char, *const Callbacks) -> i32;
type Video = unsafe extern "C" fn(
    *const c_char,
    *const c_char,
    *const c_char,
    *const c_char,
    *const c_char,
    i32,
    i32,
    i32,
    u32,
    usize,
    *const Callbacks,
) -> i32;
type ErrorText = unsafe extern "C" fn(i32, *mut c_char, i32);
type Init = unsafe extern "C" fn();
type WgcRepeats = unsafe extern "C" fn() -> i32;
#[repr(C)]
struct ReplayOptions {
    encoders: *const *const c_char,
    titles: *const *const c_char,
    audio_offset_us: i64,
    duration_us: i64,
    video_bitrate: i32,
    audio_bitrate: i32,
    track_count: i32,
}

type Mux =
    unsafe extern "C" fn(*const c_char, *const c_char, *const c_char, *const ReplayOptions) -> i32;
type Export = unsafe extern "system" fn() -> isize;

pub struct Library {
    aac: Aac,
    video: Video,
    mux: Mux,
    error_text: ErrorText,
    pub wgc_repeats: bool,
}

pub fn library() -> Option<&'static Library> {
    static LIBRARY: OnceLock<Option<Library>> = OnceLock::new();
    LIBRARY
        .get_or_init(|| {
            let executable = std::env::current_exe().ok()?;
            let path = executable
                .parent()?
                .join("ffmpeg-native")
                .join("rewind-ffmpeg.dll");
            if !path.is_file() {
                return None;
            }
            Library::load(&path)
                .inspect_err(|error| {
                    diagnostics::record(
                        "app",
                        format_args!("Embedded FFmpeg unavailable: {error:#}"),
                    );
                })
                .ok()
        })
        .as_ref()
}

impl Library {
    fn load(path: &Path) -> Result<Self> {
        // Keep the library loaded for the lifetime of the process and all encoder threads.
        let module = unsafe {
            LoadLibraryExW(
                &HSTRING::from(path.as_os_str()),
                None,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )
        }?;
        let aac =
            unsafe { GetProcAddress(module, s!("rewind_aac")) }.context("Missing rewind_aac")?;
        let video = unsafe { GetProcAddress(module, s!("rewind_video_capture")) }
            .context("Missing rewind_video_capture")?;
        let mux = unsafe { GetProcAddress(module, s!("rewind_export")) }
            .context("Missing rewind_export")?;
        let error_text = unsafe { GetProcAddress(module, s!("rewind_av_error")) }
            .context("Missing rewind_av_error")?;
        let init =
            unsafe { GetProcAddress(module, s!("rewind_init")) }.context("Missing rewind_init")?;
        let wgc_repeats = unsafe { GetProcAddress(module, s!("rewind_wgc_repeats")) };
        Ok(unsafe {
            transmute::<Export, Init>(init)();
            Self {
                aac: transmute::<Export, Aac>(aac),
                video: transmute::<Export, Video>(video),
                mux: transmute::<Export, Mux>(mux),
                error_text: transmute::<Export, ErrorText>(error_text),
                wgc_repeats: wgc_repeats
                    .is_some_and(|query| transmute::<Export, WgcRepeats>(query)() != 0),
            }
        })
    }

    fn result(&self, code: i32) -> Result<()> {
        if code >= 0 {
            return Ok(());
        }
        let mut message = [0_u8; 256];
        unsafe {
            (self.error_text)(code, message.as_mut_ptr().cast(), message.len() as i32);
        }
        let end = message
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(message.len());
        Err(anyhow::anyhow!(
            "{} ({code})",
            String::from_utf8_lossy(&message[..end])
        ))
    }

    pub fn mux(
        &self,
        chunks: impl Iterator<Item = PathBuf>,
        output: &Path,
        config: ExportConfig<'_>,
    ) -> Result<()> {
        let mut playlist = String::from("concat:");
        for (index, path) in chunks.enumerate() {
            if index != 0 {
                playlist.push('|');
            }
            playlist.push_str(path.to_str().context("Capture path must be UTF-8")?);
        }
        let playlist = CString::new(playlist)?;
        let output = video_path(output.to_path_buf())?;
        let (audio, offset) = match config.audio {
            Some((path, offset)) => (Some(video_path(path.to_path_buf())?), offset),
            None => (None, 0.0),
        };
        let titles = config
            .titles
            .map(CString::new)
            .collect::<Result<Vec<_>, _>>()?;
        let title_pointers = titles
            .iter()
            .map(|title| title.as_ptr())
            .collect::<Vec<_>>();
        let encoders = config
            .encoders
            .map(CString::new)
            .collect::<Result<Vec<_>, _>>()?;
        let encoder_pointers = encoders
            .iter()
            .map(|encoder| encoder.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect::<Vec<_>>();
        let options = ReplayOptions {
            encoders: encoder_pointers.as_ptr(),
            titles: title_pointers.as_ptr(),
            audio_offset_us: (offset * 1_000_000.0).round() as i64,
            duration_us: (config.duration * 1_000_000.0).round() as i64,
            video_bitrate: (config.video_bitrate * 1000) as i32,
            audio_bitrate: (config.audio_bitrate * 1000) as i32,
            track_count: title_pointers.len() as i32,
        };
        self.result(unsafe {
            (self.mux)(
                playlist.as_ptr(),
                audio
                    .as_ref()
                    .map_or(std::ptr::null(), |path| path.as_ptr()),
                output.as_ptr(),
                &options,
            )
        })
    }

    pub fn audio(
        &self,
        path: &Path,
        mut output: std::io::PipeWriter,
        layout: String,
        tracks: usize,
        bitrate: u32,
        graph: String,
    ) -> Result<()> {
        let mut streams = (std::fs::File::open(path)?, &mut output);
        let layout = CString::new(layout)?;
        let graph = CString::new(graph)?;
        let io = Callbacks {
            context: (&raw mut streams).cast(),
            read: Some(read_pcm),
            write: Some(write_audio),
            stop: None,
            progress: None,
            source_changed: None,
        };
        self.result(unsafe {
            (self.aac)(
                layout.as_ptr(),
                tracks as i32,
                (bitrate * 1000) as i32,
                graph.as_ptr(),
                &io,
            )
        })
    }

    pub fn video(
        &'static self,
        config: VideoConfig,
        progress: impl FnMut(u64, bool) + Send + 'static,
    ) -> Result<Task> {
        let stop = Arc::new(AtomicBool::new(false));
        let mut state = (Arc::clone(&stop), progress);
        let thread = thread::Builder::new()
            .name("rewind-video-encoder".into())
            .spawn(move || {
                let graph = CString::new(config.graph)?;
                let encoder = CString::new(config.encoder)?;
                let adapter = CString::new(
                    config
                        .adapter
                        .map(|value| value.to_string())
                        .unwrap_or_default(),
                )?;
                let pattern = video_path(config.directory.path().join("chunk-%09d.ts"))?;
                let index = video_path(config.directory.path().join("segments.csv"))?;
                fn callbacks<F: FnMut(u64, bool)>(state: &mut (Arc<AtomicBool>, F)) -> Callbacks {
                    Callbacks {
                        context: (state as *mut (Arc<AtomicBool>, F)).cast(),
                        read: None,
                        write: None,
                        stop: Some(stopped::<F>),
                        progress: Some(video_progress::<F>),
                        source_changed: Some(video_source_changed),
                    }
                }
                let io = callbacks(&mut state);
                self.result(unsafe {
                    (self.video)(
                        graph.as_ptr(),
                        encoder.as_ptr(),
                        adapter.as_ptr(),
                        pattern.as_ptr(),
                        index.as_ptr(),
                        config.fps as i32,
                        (config.bitrate * 1000) as i32,
                        config.list_size as i32,
                        config.segment_seconds,
                        config.automatic_monitor.unwrap_or_default(),
                        &io,
                    )
                })
            })?;
        Ok(Task {
            stop,
            thread: Some(thread),
        })
    }
}

pub struct ExportConfig<'a> {
    pub audio: Option<(&'a Path, f64)>,
    pub duration: f64,
    pub video_bitrate: u32,
    pub audio_bitrate: u32,
    pub encoders: &'a mut dyn Iterator<Item = &'static str>,
    pub titles: &'a mut dyn Iterator<Item = &'a str>,
}

fn video_path(path: PathBuf) -> Result<CString> {
    ensure!(path.is_absolute(), "Capture paths must be absolute");
    Ok(CString::new(
        path.to_str().context("Capture path must be UTF-8")?,
    )?)
}

pub struct VideoConfig {
    pub graph: String,
    pub encoder: &'static str,
    pub adapter: Option<u32>,
    pub automatic_monitor: Option<usize>,
    pub directory: Arc<tempfile::TempDir>,
    pub fps: u32,
    pub bitrate: u32,
    pub list_size: u32,
    pub segment_seconds: u32,
}

pub struct Task {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<()>>>,
}

impl Task {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn finished(&mut self) -> Option<Result<()>> {
        if !self.thread.as_ref()?.is_finished() {
            return None;
        }
        Some(
            self.thread
                .take()?
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Embedded FFmpeg worker panicked"))),
        )
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        self.stop();
    }
}

unsafe extern "C" fn read_pcm(context: *mut c_void, bytes: *mut u8, length: i32) -> i32 {
    let streams = unsafe { &mut *context.cast::<(std::fs::File, &mut std::io::PipeWriter)>() };
    let data = unsafe { std::slice::from_raw_parts_mut(bytes, length as usize) };
    match streams.0.read_exact(data) {
        Ok(()) => length,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::BrokenPipe
            ) =>
        {
            0
        }
        Err(_) => -5,
    }
}

unsafe extern "C" fn write_audio(context: *mut c_void, bytes: *const u8, length: i32) -> i32 {
    let streams = unsafe { &mut *context.cast::<(std::fs::File, &mut std::io::PipeWriter)>() };
    let data = unsafe { std::slice::from_raw_parts(bytes, length as usize) };
    if streams.1.write_all(data).is_ok() {
        length
    } else {
        -5
    }
}

unsafe extern "C" fn stopped<F>(context: *mut c_void) -> i32 {
    let state = unsafe { &*context.cast::<(Arc<AtomicBool>, F)>() };
    state.0.load(Ordering::Relaxed).into()
}

unsafe extern "C" fn video_progress<F: FnMut(u64, bool)>(
    context: *mut c_void,
    timestamp: i64,
    fresh: i32,
) {
    let state = unsafe { &mut *context.cast::<(Arc<AtomicBool>, F)>() };
    state.1(timestamp.max(0) as u64, fresh != 0);
}

unsafe extern "C" fn video_source_changed(fullscreen: i32) {
    let source = if fullscreen != 0 {
        "fullscreen window"
    } else {
        "display"
    };
    diagnostics::record("capture", format_args!("Automatic video source: {source}"));
}
