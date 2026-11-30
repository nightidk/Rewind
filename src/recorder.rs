use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::os::windows::{
    io::{AsRawHandle, FromRawHandle, OwnedHandle},
    process::CommandExt,
};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc::{self, Receiver, TryRecvError},
};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use tempfile::{Builder, TempDir};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW};

use crate::audio_recording::{AudioRecording, Snapshot};
use crate::diagnostics;
use crate::ffmpeg_native;
use crate::settings::{CaptureMode, Encoder, ExportCodec, Settings};

const SEGMENT: u32 = 2;
const PRUNE_BATCH: u32 = 8;

#[derive(Debug, Clone, Serialize)]
pub struct Display {
    pub label: String,
    pub primary: bool,
    #[serde(skip)]
    pub handle: usize,
    #[serde(skip)]
    pub x: i32,
    #[serde(skip)]
    pub y: i32,
    #[serde(skip)]
    pub width: i32,
    #[serde(skip)]
    pub height: i32,
}

#[derive(Clone)]
enum VideoInput {
    Synthetic,
    Wgc {
        adapter: Option<u32>,
        monitor: usize,
        repeats: bool,
        automatic_size: Option<(i32, i32)>,
    },
    Dxgi {
        adapter: Option<u32>,
        output: u32,
    },
    Gdi(Display),
}

struct CapturePlan {
    input: VideoInput,
    encoder: Encoder,
}

fn dxgi_output(display: &Display) -> Option<(u32, u32, Option<Encoder>)> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1().ok()? };
    for index in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        for output in 0.. {
            let Ok(screen) = (unsafe { adapter.EnumOutputs(output) }) else {
                break;
            };
            let Ok(desc) = (unsafe { screen.GetDesc() }) else {
                continue;
            };
            if desc.Monitor.0 as usize == display.handle {
                let encoder =
                    unsafe { adapter.GetDesc1().ok() }.and_then(|desc| match desc.VendorId {
                        0x10de => Some(Encoder::Nvidia),
                        0x1002 => Some(Encoder::Amd),
                        0x8086 => Some(Encoder::Intel),
                        _ => None,
                    });
                return Some((index, output, encoder));
            }
        }
    }
    None
}

fn capture_plans(
    settings: &Settings,
    displays: &[Display],
    synthetic: bool,
) -> Result<VecDeque<CapturePlan>> {
    let plan = |input, encoder| CapturePlan { input, encoder };
    if synthetic {
        return Ok([plan(VideoInput::Synthetic, settings.encoder)].into());
    }
    if !settings.automatic_capture && matches!(settings.mode, CaptureMode::Dxgi) {
        return Ok([plan(
            VideoInput::Dxgi {
                adapter: None,
                output: settings.display as u32,
            },
            settings.encoder,
        )]
        .into());
    }
    let display = displays
        .get(settings.display)
        .context("Выбранный монитор отключён")?;
    let output = dxgi_output(display);
    let repeats = (settings.automatic_capture || matches!(settings.mode, CaptureMode::Wgc))
        && wgc_repeats(settings);
    let automatic_size = (repeats && ffmpeg_native::library().is_some())
        .then_some((display.width & !1, display.height & !1));
    let wgc = VideoInput::Wgc {
        adapter: output
            .map(|(adapter, _, _)| adapter)
            .or(automatic_size.map(|_| 0)),
        monitor: display.handle,
        repeats,
        automatic_size,
    };
    let gdi = VideoInput::Gdi(display.clone());
    if !settings.automatic_capture {
        let input = if matches!(settings.mode, CaptureMode::Wgc) {
            wgc
        } else {
            gdi
        };
        return Ok([plan(input, settings.encoder)].into());
    }
    let mut plans = VecDeque::new();
    let dxgi = output.map(|(adapter, output, _)| VideoInput::Dxgi {
        adapter: Some(adapter),
        output,
    });
    let hardware = output.and_then(|(_, _, encoder)| encoder);
    if repeats {
        plans.push_back(plan(wgc.clone(), hardware.unwrap_or(Encoder::Cpu)));
    }
    if let (Some(dxgi), Some(encoder)) = (&dxgi, hardware) {
        plans.push_back(plan(dxgi.clone(), encoder));
    }
    if let Some(dxgi) = dxgi {
        if repeats && hardware.is_some() {
            plans.push_back(plan(wgc, Encoder::Cpu));
        }
        plans.push_back(plan(dxgi, Encoder::Cpu));
    }
    if let Some(encoder) = hardware {
        plans.push_back(plan(gdi.clone(), encoder));
    }
    plans.push_back(plan(gdi, Encoder::Cpu));
    Ok(plans)
}

fn wgc_repeats(settings: &Settings) -> bool {
    if let Some(library) = ffmpeg_native::library() {
        return library.wgc_repeats;
    }
    command(&settings.ffmpeg)
        .args(["-hide_banner", "-h", "filter=gfxcapture"])
        .output()
        .is_ok_and(|help| {
            help.status.success() && String::from_utf8_lossy(&help.stdout).contains("dup_frames")
        })
}

fn wgc_source(
    settings: &Settings,
    monitor: usize,
    repeats: bool,
    automatic_size: Option<(i32, i32)>,
) -> String {
    // Vsync can arrive slightly before the minimum update interval at the target FPS.
    let capture_fps = if repeats {
        (settings.fps * 5).div_ceil(4)
    } else {
        settings.fps
    };
    let cursor = u8::from(settings.cursor);
    let size = if settings.native_resolution {
        automatic_size.map_or_else(
            || ":width=-2:height=-2".into(),
            |(width, height)| format!(":width={width}:height={height}:resize_mode=scale_aspect"),
        )
    } else {
        format!(
            ":width={}:height={}:resize_mode=scale_aspect",
            settings.width, settings.height
        )
    };
    format!(
        "gfxcapture=hmonitor={monitor}:max_framerate={capture_fps}:capture_cursor={cursor}{size}"
    )
}

pub fn command(executable: &Path) -> Command {
    let mut command = Command::new(executable);
    command.creation_flags(0x0800_0000);
    command
}

pub struct Process {
    pub child: Child,
    _job: OwnedHandle,
}

impl Process {
    pub fn start(command: &mut Command) -> Result<Self> {
        let job = unsafe {
            let handle = CreateJobObjectW(None, None)?;
            let job = OwnedHandle::from_raw_handle(handle.0);
            let info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
                BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION {
                    LimitFlags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                    ..Default::default()
                },
                ..Default::default()
            };
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of_val(&info) as u32,
            )?;
            job
        };
        let mut child = command.spawn().context("Не удалось запустить процесс")?;
        if let Err(error) = unsafe {
            AssignProcessToJobObject(HANDLE(job.as_raw_handle()), HANDLE(child.as_raw_handle()))
        } {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error).context("Не удалось привязать процесс к Rewind");
        }
        Ok(Self { child, _job: job })
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Debug, PartialEq)]
struct Segment {
    index: u32,
    start: f64,
    end: f64,
}

fn filename(index: u32) -> String {
    format!("chunk-{index:09}.ts")
}

fn parse_segments(csv: &str) -> Vec<Segment> {
    csv.split_inclusive('\n')
        .filter_map(|line| {
            let (name, range) = line.strip_suffix('\n')?.trim_end().split_once(',')?;
            let index = name
                .strip_prefix("chunk-")?
                .strip_suffix(".ts")?
                .parse()
                .ok()?;
            let (start, end) = range.split_once(',')?;
            let (start, end): (f64, f64) = (start.parse().ok()?, end.parse().ok()?);
            (start.is_finite() && end.is_finite() && end > start).then_some(Segment {
                index,
                start,
                end,
            })
        })
        .collect()
}

fn clip_start(segments: &[Segment], seconds: u32) -> usize {
    let cutoff = segments
        .last()
        .map_or(0.0, |last| last.end - f64::from(seconds));
    let first = segments.partition_point(|segment| segment.start < cutoff - 0.04);
    first.min(segments.len().saturating_sub(1))
}

pub fn log_tail(path: &Path) -> String {
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let length = file.metadata().map_or(0, |info| info.len());
    let _ = file.seek(SeekFrom::Start(length.saturating_sub(1_600)));
    let mut bytes = Vec::new();
    let _ = file.take(1_600).read_to_end(&mut bytes);
    String::from_utf8_lossy(&bytes).trim().into()
}

struct Session {
    process: Option<Process>,
    native_video: Option<ffmpeg_native::Task>,
    audio: Option<AudioRecording>,
    directory: Arc<TempDir>,
    settings: Settings,
    segments: Vec<Segment>,
    buffer_from: u32,
    pruned_before: u32,
    retired: VecDeque<u32>,
    progress: Arc<CaptureProgress>,
    rate_sample: RateSample,
    fps: Option<u16>,
    encoder: Encoder,
    mode: Option<CaptureMode>,
    reset_at: u64,
    level: Option<u16>,
    stop_at: Option<Instant>,
}

#[derive(Default)]
struct CaptureProgress {
    micros: AtomicU64,
    frames: AtomicU64,
    fresh_frames: AtomicU64,
}

struct RateSample {
    at: Instant,
    frames: u64,
    micros: u64,
}

impl RateSample {
    fn measure(&mut self, now: Self) -> Option<u16> {
        let wall = now.at.duration_since(self.at);
        if wall < Duration::from_secs(1) {
            return None;
        }
        // After a stall the encoder can submit several video seconds at once.
        let video = Duration::from_micros(now.micros.saturating_sub(self.micros));
        let frames = now.frames.saturating_sub(self.frames);
        *self = now;
        Some((frames as f64 / wall.max(video).as_secs_f64()).round() as u16)
    }
}

impl Session {
    fn active(&self) -> bool {
        self.process.is_some() || self.native_video.is_some()
    }

    fn start(
        root: &Path,
        settings: &Settings,
        plan: CapturePlan,
        microphone_muted: Arc<AtomicBool>,
    ) -> Result<Self> {
        let synthetic = matches!(plan.input, VideoInput::Synthetic);
        let direct = plan.encoder == Encoder::Nvidia
            && (matches!(plan.input, VideoInput::Wgc { .. })
                || (settings.native_resolution && matches!(plan.input, VideoInput::Dxgi { .. })));
        let directory = Arc::new(Builder::new().prefix("buffer-").tempdir_in(root)?);
        let epoch = chrono::Utc::now().timestamp_micros();
        let audio = AudioRecording::start(
            directory.path(),
            settings,
            synthetic,
            microphone_muted,
            epoch,
        )
        .unwrap_or_else(|error| {
            diagnostics::record(
                "audio",
                format_args!("Could not start audio encoder: {error:#}"),
            );
            None
        });
        // Capture sources have their own PTS origins. Tie the first video frame to the same
        // session clock as audio, then preserve the capture source's frame timing.
        let filter_clock = format!(
            "setpts='PTS-STARTPTS+if(eq(N,0),st(0,max(0,RTCTIME-{epoch})),ld(0))/(1000000*TB)'"
        );
        let filter_clock = if matches!(plan.input, VideoInput::Wgc { repeats: true, .. }) {
            format!("{filter_clock},fps={}", settings.fps)
        } else {
            filter_clock
        };
        let mut cmd = command(&settings.ffmpeg);
        cmd.current_dir(directory.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(File::create(directory.path().join("capture.log"))?)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostats",
                "-stats_period",
                "0.2",
                "-progress",
                "pipe:1",
                "-filter_complex_threads",
                "2",
                "-filter_threads",
                "2",
            ]);
        let size_filter = if settings.native_resolution {
            "pad=ceil(iw/2)*2:ceil(ih/2)*2".into()
        } else {
            format!(
                "scale={0}:{1}:flags=fast_bilinear:force_original_aspect_ratio=decrease:force_divisible_by=2,pad={0}:{1}:(ow-iw)/2:(oh-ih)/2",
                settings.width, settings.height
            )
        };
        let software_video = format!("{size_filter},setsar=1");
        let download_filter = |mode| {
            if matches!(mode, CaptureMode::Wgc) {
                "hwdownload,format=bgra,setsar=1".into()
            } else {
                format!("hwdownload,format=bgra,{software_video}")
            }
        };
        let hardware = match &plan.input {
            VideoInput::Wgc {
                adapter,
                monitor,
                repeats,
                automatic_size,
            } => Some((
                wgc_source(settings, *monitor, *repeats, *automatic_size),
                *adapter,
                CaptureMode::Wgc,
            )),
            VideoInput::Dxgi { adapter, output } => Some((
                format!(
                    "ddagrab=output_idx={output}:framerate={}:draw_mouse={}",
                    settings.fps,
                    u8::from(settings.cursor)
                ),
                *adapter,
                CaptureMode::Dxgi,
            )),
            _ => None,
        };
        let progress = Arc::new(CaptureProgress::default());
        let mut session = Self {
            process: None,
            native_video: None,
            audio,
            directory,
            settings: settings.clone(),
            segments: Vec::new(),
            buffer_from: 0,
            pruned_before: 0,
            retired: VecDeque::new(),
            progress: Arc::clone(&progress),
            rate_sample: RateSample {
                at: Instant::now(),
                frames: 0,
                micros: 0,
            },
            fps: None,
            encoder: plan.encoder,
            mode: None,
            reset_at: 0,
            level: None,
            stop_at: None,
        };
        let native_input = match &plan.input {
            VideoInput::Gdi(display) => Some((
                format!(
                    r"movie=filename=desktop:format_name=gdigrab:format_opts='framerate={}\:draw_mouse={}\:offset_x={}\:offset_y={}\:video_size={}x{}'",
                    settings.fps,
                    u8::from(settings.cursor),
                    display.x,
                    display.y,
                    display.width,
                    display.height
                ),
                None,
                CaptureMode::Gdi,
            )),
            _ => hardware,
        };
        if let Some((filter, adapter, mode)) = native_input
            && let Some(library) = ffmpeg_native::library()
        {
            let automatic_monitor = match &plan.input {
                VideoInput::Wgc {
                    monitor,
                    automatic_size: Some(_),
                    ..
                } => Some(*monitor),
                _ => None,
            };
            let pixel_format = if plan.encoder == Encoder::Intel {
                "nv12"
            } else {
                "yuv420p"
            };
            let graph = if matches!(mode, CaptureMode::Gdi) {
                format!("{filter},{filter_clock},{software_video},format={pixel_format}[v]")
            } else if direct {
                format!("{filter},{filter_clock}[v]")
            } else {
                format!(
                    "{filter},{filter_clock},{},format={pixel_format}[v]",
                    download_filter(mode)
                )
            };
            session.native_video = Some(library.video(
                ffmpeg_native::VideoConfig {
                    graph,
                    encoder: plan.encoder.ffmpeg(),
                    adapter,
                    automatic_monitor,
                    directory: Arc::clone(&session.directory),
                    fps: settings.fps,
                    bitrate: settings.bitrate,
                    list_size: settings.seconds.div_ceil(SEGMENT) + 8,
                    segment_seconds: SEGMENT,
                },
                move |micros, fresh| {
                    if fresh {
                        progress.fresh_frames.fetch_add(1, Ordering::Relaxed);
                    }
                    progress.micros.store(micros, Ordering::Relaxed);
                    progress.frames.fetch_add(1, Ordering::Release);
                },
            )?);
            session.mode = Some(mode);
            diagnostics::record(
                "capture",
                format_args!(
                    "Embedded FFmpeg video started: mode={mode:?}, encoder={:?}, target_fps={}",
                    plan.encoder, settings.fps
                ),
            );
            return Ok(session);
        }
        if let VideoInput::Dxgi {
            adapter: Some(adapter),
            ..
        }
        | VideoInput::Wgc {
            adapter: Some(adapter),
            ..
        } = &plan.input
        {
            cmd.args([
                "-init_hw_device",
                &format!("d3d11va=screen:{adapter}"),
                "-filter_hw_device",
                "screen",
            ]);
        }
        let mut hardware_input = |filter: String, mode| {
            let filter = if direct {
                format!("{filter},{filter_clock}[v]")
            } else {
                format!("{filter},{filter_clock},{}[v]", download_filter(mode))
            };
            cmd.args(["-filter_complex", &filter]);
            Some(mode)
        };
        let mode = match plan.input {
            VideoInput::Synthetic => {
                cmd.args([
                    "-re",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!(
                        "color=c=black:s=320x180:r={},select='not(mod(n,3))'",
                        settings.fps
                    ),
                ]);
                None
            }
            VideoInput::Wgc {
                monitor, repeats, ..
            } => hardware_input(
                wgc_source(settings, monitor, repeats, None),
                CaptureMode::Wgc,
            ),
            VideoInput::Dxgi { output, .. } => hardware_input(
                format!(
                    "ddagrab=output_idx={output}:framerate={}:draw_mouse={}",
                    settings.fps,
                    u8::from(settings.cursor)
                ),
                CaptureMode::Dxgi,
            ),
            VideoInput::Gdi(display) => {
                cmd.args([
                    "-f",
                    "gdigrab",
                    "-framerate",
                    &settings.fps.to_string(),
                    "-draw_mouse",
                    &u8::from(settings.cursor).to_string(),
                    "-offset_x",
                    &display.x.to_string(),
                    "-offset_y",
                    &display.y.to_string(),
                    "-video_size",
                    &format!("{}x{}", display.width, display.height),
                    "-i",
                    "desktop",
                ]);
                Some(CaptureMode::Gdi)
            }
        };
        let filter_input = matches!(mode, Some(CaptureMode::Dxgi | CaptureMode::Wgc));
        cmd.args([
            "-map",
            if filter_input { "[v]" } else { "0:v:0" },
            "-fps_mode:v",
            "vfr",
        ]);
        if !direct {
            if !filter_input {
                cmd.args(["-vf", &format!("{filter_clock},{software_video}")]);
            }
            cmd.args([
                "-pix_fmt",
                if plan.encoder == Encoder::Intel {
                    "nv12"
                } else {
                    "yuv420p"
                },
            ]);
        }
        cmd.args(["-c:v", plan.encoder.ffmpeg()]);
        match plan.encoder {
            Encoder::Cpu => cmd.args([
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-sc_threshold",
                "0",
                "-x264-params",
                // Override the fixed frame duration implied by the zerolatency tune.
                "filler=1:force-cfr=0",
            ]),
            Encoder::Nvidia => {
                cmd.args([
                    "-preset",
                    "p4",
                    "-tune",
                    "ll",
                    "-zerolatency",
                    "1",
                    "-delay",
                    "4",
                    "-forced-idr",
                    "1",
                    "-rc",
                    "cbr",
                ]);
                // Older builds enable filler with CBR and do not expose a separate option.
                if command(&settings.ffmpeg)
                    .args(["-hide_banner", "-h", "encoder=h264_nvenc"])
                    .output()
                    .is_ok_and(|help| {
                        String::from_utf8_lossy(&help.stdout).contains("-cbr_padding")
                    })
                {
                    cmd.args(["-cbr_padding", "1"]);
                }
                &mut cmd
            }
            Encoder::Amd => cmd.args([
                "-quality",
                "speed",
                "-rc",
                "cbr",
                "-enforce_hrd",
                "1",
                "-filler_data",
                "1",
            ]),
            Encoder::Intel => cmd.args([
                "-preset",
                "veryfast",
                "-forced_idr",
                "1",
                "-look_ahead",
                "0",
            ]),
        };
        let period = SEGMENT.to_string();
        let bitrate = format!("{}k", settings.bitrate);
        cmd.args([
            "-b:v",
            &bitrate,
            "-minrate",
            &bitrate,
            "-maxrate",
            &bitrate,
            "-bufsize",
            &bitrate,
            "-g",
            &(settings.fps * SEGMENT).to_string(),
            "-bf",
            "0",
            "-force_key_frames",
            &format!("expr:gte(t,n_forced*{SEGMENT})"),
            "-f",
            "segment",
            "-segment_time",
            &period,
            // Keep the same clock in every segment for alignment with the independent audio.
            "-segment_format_options",
            "mpegts_copyts=1:mpegts_flags=+initial_discontinuity",
            "-segment_time_delta",
            &(0.5 / f64::from(settings.fps)).to_string(),
            "-segment_list",
            "segments.csv",
            "-segment_list_type",
            "csv",
            "-segment_list_size",
            &(settings.seconds.div_ceil(SEGMENT) + 8).to_string(),
            "chunk-%09d.ts",
        ]);
        let mut process = Process::start(&mut cmd)
            .context("Не удалось запустить FFmpeg. Проверьте путь в настройках видео")?;
        diagnostics::record(
            "capture",
            format_args!(
                "Video FFmpeg started: pid={}, mode={mode:?}, encoder={:?}, target_fps={}, executable={}",
                process.child.id(),
                plan.encoder,
                settings.fps,
                settings.ffmpeg.display()
            ),
        );
        let pipe = process
            .child
            .stdout
            .take()
            .context("FFmpeg не открыл поток состояния")?;
        let progress_reader = Arc::clone(&progress);
        thread::Builder::new()
            .name("rewind-clock".into())
            .spawn(move || {
                for line in BufReader::new(pipe).lines().map_while(|line| line.ok()) {
                    if let Some(micros) = line
                        .strip_prefix("out_time_us=")
                        .and_then(|value| value.parse::<u64>().ok())
                    {
                        progress_reader.micros.fetch_max(micros, Ordering::Relaxed);
                    } else if let Some(count) = line
                        .strip_prefix("frame=")
                        .and_then(|value| value.parse().ok())
                    {
                        progress_reader.fresh_frames.store(count, Ordering::Relaxed);
                        progress_reader.frames.store(count, Ordering::Release);
                    }
                }
            })?;
        session.process = Some(process);
        session.mode = mode;
        Ok(session)
    }

    fn reset_buffer(&mut self) {
        self.reset_at = self.recorded();
        self.level = None;
        if let Some(last) = self.segments.last() {
            self.buffer_from = last.index + 1;
            self.segments.clear();
        }
    }

    fn recorded(&self) -> u64 {
        self.progress.micros.load(Ordering::Relaxed) / 1_000_000
    }

    fn remove_chunk(&self, index: u32) -> Result<()> {
        let path = self.directory.path().join(filename(index));
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("Не удалось очистить старые сегменты буфера"),
        }
    }

    fn release_export(&mut self, pinned: Range<u32>) {
        self.retired
            .extend(pinned.start..pinned.end.min(self.pruned_before));
    }

    fn read_index(&mut self, pinned: Option<&Range<u32>>) -> Result<()> {
        for _ in 0..PRUNE_BATCH {
            let Some(&index) = self.retired.front() else {
                break;
            };
            self.remove_chunk(index)?;
            self.retired.pop_front();
        }
        let path = self.directory.path().join("segments.csv");
        match fs::read_to_string(path) {
            Ok(csv) => {
                let floor = self.pruned_before.max(self.buffer_from);
                let segments: Vec<_> = parse_segments(&csv)
                    .into_iter()
                    .filter(|item| item.index >= floor)
                    .collect();
                if segments.last().map(|item| item.index)
                    >= self.segments.last().map(|item| item.index)
                {
                    self.segments = segments;
                }
                let keep_from = clip_start(&self.segments, self.settings.seconds).saturating_sub(1);
                let prune_through = self
                    .segments
                    .get(keep_from)
                    .map_or(floor, |first| first.index);
                let batch_end = prune_through.min(self.pruned_before.saturating_add(PRUNE_BATCH));
                while self.pruned_before < batch_end {
                    if pinned.is_none_or(|range| !range.contains(&self.pruned_before)) {
                        self.remove_chunk(self.pruned_before)?;
                    }
                    self.pruned_before += 1;
                }
                self.segments.drain(..keep_from);
                Ok(())
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(error).context("Не удалось прочитать буфер"),
        }
    }

    fn tick(&mut self, pinned: Option<&Range<u32>>) -> Result<()> {
        if self.active()
            && self.progress.frames.load(Ordering::Acquire) > 0
            && let Some(fps) = self.rate_sample.measure(RateSample {
                at: Instant::now(),
                frames: self.progress.fresh_frames.load(Ordering::Relaxed),
                micros: self.progress.micros.load(Ordering::Relaxed),
            })
        {
            self.fps = Some(fps);
        }
        if let Some(audio) = &mut self.audio {
            audio.tick();
            self.level = audio.level();
        }
        let mut finished = None;
        if let Some(result) = self
            .native_video
            .as_mut()
            .and_then(ffmpeg_native::Task::finished)
        {
            self.native_video.take();
            if let Some(audio) = &mut self.audio {
                audio.stop();
            }
            self.read_index(pinned)?;
            return result.context("Запись через встроенный FFmpeg прервалась");
        }
        if let Some(process) = &mut self.process {
            if let Some(status) = process.child.try_wait()? {
                let stderr = log_tail(&self.directory.path().join("capture.log"));
                diagnostics::record(
                    "capture",
                    format_args!(
                        "FFmpeg exited: pid={}, status={status}, stop_requested={}, stderr={stderr}",
                        process.child.id(),
                        self.stop_at.is_some()
                    ),
                );
                finished = Some(status.success());
            } else if self
                .stop_at
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                diagnostics::record(
                    "capture",
                    format_args!("FFmpeg did not exit after stop: pid={}", process.child.id()),
                );
                self.process.take();
                finished = Some(true);
            }
        }
        if let Some(success) = finished {
            self.process.take();
            if let Some(audio) = &mut self.audio {
                audio.stop();
            }
            self.read_index(pinned)?;
            if !success {
                bail!(
                    "Запись прервалась. {}",
                    log_tail(&self.directory.path().join("capture.log"))
                );
            }
        } else if self.active() || self.buffer_from > self.pruned_before || !self.retired.is_empty()
        {
            self.read_index(pinned)?;
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        if let Some(task) = &self.native_video {
            task.stop();
            self.stop_at.get_or_insert_with(Instant::now);
        }
        if let Some(process) = &mut self.process
            && self.stop_at.is_none()
        {
            self.stop_at = Some(Instant::now() + Duration::from_secs(3));
            if let Some(mut stdin) = process.child.stdin.take() {
                stdin
                    .write_all(b"q\n")
                    .context("Не удалось остановить FFmpeg")?;
            }
        }
        Ok(())
    }
}

pub fn audio_route(system: f64, mic: f64, app: Option<usize>) -> String {
    if let Some(app) = app {
        return format!("pan=stereo|c0=c{app}|c1=c{}", app + 1);
    }
    let pan = format!("pan=stereo|c0={system}*c0+{mic}*c2|c1={system}*c1+{mic}*c3");
    if system > 0.0 && mic > 0.0 && system + mic > 1.0 {
        // Float samples retain peaks above full scale until the limiter can attenuate them.
        format!("aformat=sample_fmts=dbl,{pan},alimiter=limit=0.98:level=0:latency=1")
    } else {
        pan
    }
}

struct ExportJob {
    result: Receiver<Result<PathBuf>>,
    pinned: Range<u32>,
}

struct ClipAudio {
    start: f64,
    end: f64,
    snapshot: Option<Snapshot>,
}

fn start_export(session: &Session, codec: ExportCodec) -> Result<ExportJob> {
    let segments = &session.segments[clip_start(&session.segments, session.settings.seconds)..];
    let first = segments.first().context("В буфере пока нет записи.")?;
    let last = segments.last().context("В буфере пока нет записи.")?;
    let pinned = first.index..last.index + 1;
    let chunks: Vec<_> = segments.iter().map(|segment| segment.index).collect();
    let working = session.directory.path().to_owned();
    let mut settings = session.settings.clone();
    settings.export_codec = codec;
    let encoder = session.encoder;
    let audio = ClipAudio {
        start: first.start,
        end: last.end,
        snapshot: session
            .audio
            .as_ref()
            .and_then(|audio| audio.snapshot(first.start, last.end)),
    };
    let (result, receiver) = mpsc::channel();
    thread::Builder::new()
        .name("rewind-export".into())
        .spawn(move || {
            let _ = result.send(mux_clip(&working, &settings, encoder, &chunks, Some(audio)));
        })?;
    Ok(ExportJob {
        result: receiver,
        pinned,
    })
}

fn export_video_options(cmd: &mut Command, name: &str, bitrate: u32) {
    cmd.creation_flags(CREATE_NO_WINDOW.0 | BELOW_NORMAL_PRIORITY_CLASS.0);
    cmd.args([
        "-c:v",
        name,
        "-pix_fmt",
        if name.ends_with("_qsv") {
            "nv12"
        } else {
            "yuv420p"
        },
    ]);
    cmd.args(match name {
        "hevc_nvenc" | "av1_nvenc" => &["-preset", "p4"][..],
        "hevc_qsv" | "av1_qsv" => &["-preset", "veryfast"],
        "libx265" => &[
            "-preset",
            "ultrafast",
            "-x265-params",
            "pools=2:frame-threads=2:log-level=error",
        ],
        "libsvtav1" => &["-preset", "10", "-svtav1-params", "lp=4"],
        "libaom-av1" => &["-cpu-used", "8", "-threads:v", "4", "-row-mt", "1"],
        _ => &[],
    });
    let bitrate = format!("{bitrate}k");
    cmd.args(["-b:v", &bitrate]);
    if name != "libsvtav1" {
        cmd.args(["-maxrate", &bitrate, "-bufsize", &bitrate]);
    }
}

fn export_encoders(codec: ExportCodec, preferred: Encoder) -> impl Iterator<Item = &'static str> {
    let (hardware, software): (Option<_>, &[_]) = match codec {
        ExportCodec::H264 => (None, &[]),
        ExportCodec::Hevc => (
            match preferred {
                Encoder::Nvidia => Some("hevc_nvenc"),
                Encoder::Amd => Some("hevc_amf"),
                Encoder::Intel => Some("hevc_qsv"),
                Encoder::Cpu => None,
            },
            &["libx265"],
        ),
        ExportCodec::Av1 => (
            match preferred {
                Encoder::Nvidia => Some("av1_nvenc"),
                Encoder::Amd => Some("av1_amf"),
                Encoder::Intel => Some("av1_qsv"),
                Encoder::Cpu => None,
            },
            &["libsvtav1", "libaom-av1"],
        ),
    };
    hardware.into_iter().chain(software.iter().copied())
}

fn export_encoder(
    settings: &Settings,
    preferred: Encoder,
    log: &Path,
) -> Result<Option<&'static str>> {
    if settings.export_codec == ExportCodec::H264 {
        return Ok(None);
    }
    for name in export_encoders(settings.export_codec, preferred) {
        let mut probe = command(&settings.ffmpeg);
        probe
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(log)?)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=s=320x256:r=30",
                "-frames:v",
                "1",
            ]);
        export_video_options(&mut probe, name, settings.bitrate);
        probe.args(["-f", "null", "NUL"]);
        if Process::start(&mut probe)?.child.wait()?.success() {
            return Ok(Some(name));
        }
    }
    bail!(
        "FFmpeg не смог открыть кодировщик {}. {}",
        settings.export_codec.label(),
        log_tail(log)
    );
}

fn mux_clip(
    working: &Path,
    settings: &Settings,
    preferred: Encoder,
    chunks: &[u32],
    audio: Option<ClipAudio>,
) -> Result<PathBuf> {
    let playlist = working.join("clip.list");
    let mut list = File::create(&playlist)?;
    for &index in chunks {
        writeln!(list, "{}", filename(index))?;
    }
    drop(list);
    let output = &settings.output;
    fs::create_dir_all(output)
        .with_context(|| format!("Не удалось создать папку {}", output.display()))?;
    let file = Builder::new()
        .prefix(".rewind-")
        .suffix(".part")
        .tempfile_in(output)?;
    let destination = output.join(format!(
        "Replay-{}.mp4",
        chrono::Local::now().format("%Y-%m-%d_%H-%M-%S-%3f")
    ));
    let start = audio.as_ref().map(|audio| {
        if audio.start == 0.0 {
            first_video_time(&working.join(filename(chunks[0]))).unwrap_or(audio.start)
        } else {
            audio.start
        }
    });
    let snapshot = audio
        .as_ref()
        .and_then(|audio| audio.snapshot.as_ref())
        .map(|snapshot| {
            let mut file = Builder::new()
                .prefix("audio-")
                .suffix(".mp4")
                .tempfile_in(working)?;
            snapshot.write(file.as_file_mut())?;
            Ok::<_, anyhow::Error>(file)
        })
        .transpose()?;
    if let Some(library) = ffmpeg_native::library()
        && let (Some(audio), Some(start)) = (&audio, start)
    {
        library
            .mux(
                chunks.iter().map(|&index| working.join(filename(index))),
                file.path(),
                ffmpeg_native::ExportConfig {
                    audio: audio
                        .snapshot
                        .as_ref()
                        .zip(snapshot.as_ref())
                        .map(|(part, file)| (file.path(), part.start - start)),
                    duration: (audio.end - start).max(0.001),
                    video_bitrate: settings.bitrate,
                    audio_bitrate: settings.audio_bitrate,
                    encoders: &mut export_encoders(settings.export_codec, preferred),
                    titles: &mut settings
                        .active_tracks()
                        .map(|(track, _, _)| track.name.as_str()),
                },
            )
            .context("Не удалось сохранить клип")?;
        diagnostics::record(
            "export",
            format_args!(
                "Embedded FFmpeg saved {} clip",
                settings.export_codec.label()
            ),
        );
        return finish_clip(file, destination);
    }
    let log = working.join("export.log");
    let encoder = export_encoder(settings, preferred, &log)?;
    let mut cmd = command(&settings.ffmpeg);
    cmd.current_dir(working)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(File::create(&log)?)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-y",
            "-protocol_whitelist",
            "file,concatf",
            "-i",
            "concatf:clip.list",
        ]);
    let mut audio_maps = Vec::new();
    if let (Some(audio), Some(start)) = (audio, start) {
        let count = settings.active_tracks().count();
        if count > 0 {
            let duration = (audio.end - start).max(0.001);
            let mut copy = false;
            if let (Some(file), Some(audio)) = (&snapshot, audio.snapshot) {
                let trim = (start - audio.start).max(0.0);
                copy = audio.start <= start && audio.end >= start + duration;
                if copy {
                    cmd.args([
                        "-ss",
                        &format!("{trim:.6}"),
                        "-t",
                        &format!("{duration:.6}"),
                        "-i",
                    ])
                    .arg(file.path());
                    audio_maps.push("1:a".into());
                } else {
                    cmd.arg("-i").arg(file.path());
                    let delay = ((audio.start - start).max(0.0) * 48_000.0).round() as u64;
                    let filters: Vec<_> = (0..count).map(|index| format!(
                        "[1:a:{index}]atrim=start={trim:.6},asetpts=PTS-STARTPTS,adelay={delay}S:all=1,apad=whole_dur={duration:.6},atrim=duration={duration:.6}[a{index}]"
                    )).collect();
                    cmd.args(["-filter_complex", &filters.join(";")]);
                    audio_maps.extend((0..count).map(|index| format!("[a{index}]")));
                }
            } else {
                cmd.args([
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("anullsrc=r=48000:cl=stereo:d={duration:.6}"),
                ]);
                audio_maps.resize(count, "1:a:0".into());
            }
            if copy {
                cmd.args(["-c:a", "copy"]);
            } else {
                cmd.args([
                    "-c:a",
                    "aac",
                    "-b:a",
                    &format!("{}k", settings.audio_bitrate),
                ]);
            }
        }
    } else {
        audio_maps.push("0:a?".into());
        cmd.args(["-c:a", "copy"]);
    }
    cmd.args(["-map", "0:v:0"]);
    for map in audio_maps {
        cmd.args(["-map", &map]);
    }
    if let Some(encoder) = encoder {
        export_video_options(&mut cmd, encoder, settings.bitrate);
        cmd.args(["-fps_mode:v", "vfr"]);
        if settings.export_codec == ExportCodec::Hevc {
            cmd.args(["-tag:v", "hvc1"]);
        }
    } else {
        cmd.args(["-c:v", "copy"]);
    }
    for (index, (track, _, _)) in settings.active_tracks().enumerate() {
        cmd.arg(format!("-metadata:s:a:{index}"))
            .arg(format!("handler_name={}", track.name))
            .arg(format!("-metadata:s:a:{index}"))
            .arg(format!("title={}", track.name))
            .arg(format!("-disposition:a:{index}"))
            .arg(if index == 0 { "default" } else { "0" });
    }
    cmd.args(["-f", "mp4"]).arg(file.path());
    let mut process = Process::start(&mut cmd)?;
    ensure!(
        process.child.wait()?.success(),
        "Не удалось сохранить клип. {}",
        log_tail(&log)
    );
    finish_clip(file, destination)
}

fn finish_clip(file: tempfile::NamedTempFile, destination: PathBuf) -> Result<PathBuf> {
    file.as_file()
        .sync_all()
        .context("Не удалось сбросить клип на диск")?;
    file.persist_noclobber(&destination)
        .with_context(|| format!("Не удалось записать клип в {}", destination.display()))?;
    Ok(destination)
}

fn first_video_time(path: &Path) -> Option<f64> {
    // The segment CSV reports zero for the first chunk even when its first frame starts later.
    // Read the timestamp of its first video PES packet. The segment muxer keeps the input PTS.
    let mut input = BufReader::new(File::open(path).ok()?);
    let mut packet = [0; 188];
    for _ in 0..128 {
        input.read_exact(&mut packet).ok()?;
        if packet[0] != 0x47 || packet[1] & 0x40 == 0 || packet[3] & 0x10 == 0 {
            continue;
        }
        let start = if packet[3] & 0x20 != 0 {
            5 + usize::from(packet[4])
        } else {
            4
        };
        if let Some(pes) = packet.get(start..start + 14)
            && pes[..3] == [0, 0, 1]
            && pes[3] & 0xf0 == 0xe0
            && pes[7] & 0x80 != 0
        {
            let [a, b, c, d, e] = pes[9..14].try_into().ok()?;
            let pts = (u64::from(a & 0x0e) << 29)
                | (u64::from(b) << 22)
                | (u64::from(c & 0xfe) << 14)
                | (u64::from(d) << 7)
                | u64::from(e >> 1);
            return Some(pts as f64 / 90_000.0);
        }
    }
    None
}

#[derive(Default)]
pub struct Recorder {
    export: Option<ExportJob>,
    session: Option<Session>,
    plans: VecDeque<CapturePlan>,
    saving: Option<(Option<u32>, Instant, ExportCodec)>,
    cycle: u32,
    microphone_muted: Arc<AtomicBool>,
    pub last: Option<PathBuf>,
    pub error: Option<String>,
}

#[derive(Serialize)]
pub struct Status<'a> {
    pub phase: &'static str,
    pub seconds: f64,
    pub recorded: u64,
    pub cycle: u32,
    pub level: Option<u16>,
    pub actual_fps: Option<u16>,
    pub encoder: Option<Encoder>,
    pub capture_mode: Option<CaptureMode>,
    pub limit: Option<u32>,
    pub saving: bool,
    pub microphone_muted: bool,
    pub last: Option<&'a Path>,
    pub error: Option<&'a str>,
}

fn next_session(
    directory: &Path,
    settings: &Settings,
    plans: &mut VecDeque<CapturePlan>,
    microphone_muted: &Arc<AtomicBool>,
) -> Result<Session> {
    let mut error = anyhow::anyhow!("Не найден доступный способ захвата.");
    while let Some(plan) = plans.pop_front() {
        match Session::start(directory, settings, plan, Arc::clone(microphone_muted)) {
            Ok(session) => return Ok(session),
            Err(cause) => {
                diagnostics::record("capture", format_args!("FFmpeg could not start: {cause:#}"));
                error = cause;
            }
        }
    }
    Err(error)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    Saved,
    Failed,
}

pub fn recording_error_text(error: &anyhow::Error) -> String {
    if error
        .downcast_ref::<windows::core::Error>()
        .is_some_and(|error| {
            error.code() == windows::Win32::Media::Audio::AUDCLNT_E_DEVICE_INVALIDATED
        })
    {
        "Аудиоустройство недоступно. Проверьте настройки звука.".into()
    } else {
        format!("{error:#}")
    }
}

impl Recorder {
    pub fn start(
        &mut self,
        directory: &Path,
        settings: &Settings,
        displays: &[Display],
        synthetic: bool,
    ) -> Result<()> {
        ensure!(
            self.can_configure(),
            "Сначала дождитесь остановки записи или сохранения клипа."
        );
        settings.validate()?;
        self.error = None;
        self.plans = capture_plans(settings, displays, synthetic)?;
        self.session = Some(next_session(
            directory,
            settings,
            &mut self.plans,
            &self.microphone_muted,
        )?);
        self.cycle = self.cycle.wrapping_add(1);
        Ok(())
    }

    pub fn stop(&mut self) -> Result<()> {
        self.plans.clear();
        if let Some(session) = &mut self.session {
            session.stop()?;
        }
        Ok(())
    }

    pub fn toggle_microphone(&self) {
        self.microphone_muted.fetch_xor(true, Ordering::Relaxed);
    }

    pub fn can_configure(&self) -> bool {
        self.saving.is_none()
            && self.export.is_none()
            && self
                .session
                .as_ref()
                .is_none_or(|session| !session.active())
    }

    pub fn save(&mut self, codec: ExportCodec) -> Result<bool> {
        if self.saving.is_some() || self.export.is_some() {
            return Ok(false);
        }
        let session = self.session.as_ref().context("Сначала включите буфер.")?;
        self.error = None;
        if session.active()
            || session.segments.last().is_some_and(|last| {
                session
                    .audio
                    .as_ref()
                    .is_some_and(|audio| !audio.ready_through(last.end))
            })
        {
            self.saving = Some((
                session.segments.last().map(|segment| segment.index),
                Instant::now() + Duration::from_secs(5),
                codec,
            ));
        } else {
            self.export = Some(start_export(session, codec)?);
        }
        Ok(true)
    }

    pub fn tick(&mut self, report_capture_error: impl FnOnce(&str)) -> Option<SaveOutcome> {
        match self.update(report_capture_error) {
            Ok(true) => Some(SaveOutcome::Saved),
            Ok(false) => None,
            Err(error) => {
                diagnostics::record("capture", format_args!("Could not save replay: {error:#}"));
                self.error = Some(format!("{error:#}"));
                Some(SaveOutcome::Failed)
            }
        }
    }

    fn update(&mut self, report_capture_error: impl FnOnce(&str)) -> Result<bool> {
        if let Some(session) = &mut self.session {
            let was_recording = session.active();
            if let Err(mut error) = session.tick(self.export.as_ref().map(|export| &export.pinned))
            {
                diagnostics::record("capture", format_args!("Recording error: {error:#}"));
                session.process.take();
                session.native_video.take();
                if let Some(audio) = &mut session.audio {
                    audio.stop();
                }
                let fallback = session.progress.frames.load(Ordering::Relaxed) == 0
                    && session.stop_at.is_none()
                    && !self.plans.is_empty();
                if fallback && let Some(root) = session.directory.path().parent() {
                    match next_session(
                        root,
                        &session.settings,
                        &mut self.plans,
                        &self.microphone_muted,
                    ) {
                        Ok(next) => {
                            self.session = Some(next);
                            self.error = None;
                            return Ok(false);
                        }
                        Err(last_error) => error = last_error,
                    }
                }
                let message = recording_error_text(&error);
                if was_recording {
                    report_capture_error(&message);
                }
                self.error = Some(message);
            }
        }
        if let Some(export) = &self.export {
            let status = export.result.try_recv();
            if !matches!(status, Err(TryRecvError::Empty))
                && let Some(export) = self.export.take()
            {
                if let Some(session) = &mut self.session {
                    session.release_export(export.pinned);
                }
                self.last = Some(status.context("Фоновое сохранение прервалось")??);
                self.cycle = self.cycle.wrapping_add(1);
                if let Some(session) = &mut self.session {
                    session.reset_buffer();
                }
                return Ok(true);
            }
        }
        if let Some(session) = &mut self.session
            && let Some((last, deadline, codec)) = self.saving
            && (session.segments.last().is_some_and(|segment| {
                (!session.active() || Some(segment.index) > last)
                    && session
                        .audio
                        .as_ref()
                        .is_none_or(|audio| audio.ready_through(segment.end))
            }) || Instant::now() >= deadline)
        {
            self.saving = None;
            self.export = Some(start_export(session, codec)?);
        }
        Ok(false)
    }

    pub fn status(&self) -> Status<'_> {
        let microphone_muted = self.microphone_muted.load(Ordering::Relaxed);
        let Some(session) = &self.session else {
            return Status {
                phase: "idle",
                seconds: 0.0,
                recorded: 0,
                cycle: self.cycle,
                level: None,
                actual_fps: None,
                encoder: None,
                capture_mode: None,
                limit: None,
                saving: false,
                microphone_muted,
                last: self.last.as_deref(),
                error: self.error.as_deref(),
            };
        };
        let recorded = session.recorded();
        let phase = if !session.active() {
            "idle"
        } else if session.stop_at.is_some() {
            "stopping"
        } else if recorded == 0 && session.segments.is_empty() && session.buffer_from == 0 {
            "starting"
        } else {
            "recording"
        };
        let available = session
            .segments
            .last()
            .zip(
                session
                    .segments
                    .get(clip_start(&session.segments, session.settings.seconds)),
            )
            .map_or(0.0, |(last, first)| last.end - first.start);
        let seconds = if phase == "idle" {
            available
        } else {
            recorded.saturating_sub(session.reset_at) as f64
        }
        .min(f64::from(session.settings.seconds));
        Status {
            phase,
            seconds,
            recorded,
            cycle: self.cycle,
            level: session.level,
            actual_fps: (phase == "recording").then_some(session.fps).flatten(),
            encoder: Some(session.encoder),
            capture_mode: session.mode,
            limit: Some(session.settings.seconds),
            saving: self.export.is_some() || self.saving.is_some(),
            microphone_muted,
            last: self.last.as_deref(),
            error: self.error.as_deref(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Track;

    #[test]
    fn wgc_switching_keeps_native_monitor_dimensions() {
        let settings = Settings {
            native_resolution: true,
            fps: 60,
            cursor: true,
            ..Settings::default()
        };
        assert_eq!(
            wgc_source(&settings, 42, true, Some((1920, 1080))),
            "gfxcapture=hmonitor=42:max_framerate=75:capture_cursor=1:width=1920:height=1080:resize_mode=scale_aspect"
        );
    }

    #[test]
    fn capture_rate_counts_updates_and_handles_stalls_and_catchup() {
        let start = Instant::now();
        let sample = |wall_ms, frames, video_ms: u64| RateSample {
            at: start + Duration::from_millis(wall_ms),
            frames,
            micros: video_ms * 1000,
        };
        let mut rate = sample(0, 0, 0);
        assert_eq!(rate.measure(sample(500, 4, 500)), None);
        assert_eq!(rate.measure(sample(1000, 8, 1000)), Some(8));
        assert_eq!(rate.measure(sample(2000, 8, 1000)), Some(0));
        assert_eq!(rate.measure(sample(3000, 83, 2250)), Some(60));
    }
    #[test]
    fn device_invalidation_has_an_actionable_message() {
        let error = windows::core::Error::from_hresult(
            windows::Win32::Media::Audio::AUDCLNT_E_DEVICE_INVALIDATED,
        );
        let error = anyhow::Error::new(error).context("WASAPI");
        assert_eq!(
            recording_error_text(&error),
            "Аудиоустройство недоступно. Проверьте настройки звука."
        );
    }

    #[test]
    fn unfinished_index_line_is_invisible() {
        let input = "chunk-000000001.ts,2.000000,4.000000\r\nchunk-000000002.ts,4.000000,6.000000";
        assert_eq!(
            parse_segments(input),
            [Segment {
                index: 1,
                start: 2.0,
                end: 4.0
            }]
        );
    }

    fn until(
        recorder: &mut Recorder,
        predicate: impl Fn(&Recorder) -> bool,
    ) -> Result<Option<SaveOutcome>> {
        let deadline = Instant::now() + Duration::from_secs(22);
        let mut outcome = None;
        while !predicate(recorder) {
            std::thread::sleep(Duration::from_millis(60));
            outcome = recorder.tick(|_| {}).or(outcome);
            ensure!(
                recorder.error.is_none(),
                "{}",
                recorder.error.as_deref().unwrap_or_default()
            );
            ensure!(
                Instant::now() < deadline,
                "Тайм-аут записи: {} / {}",
                recorder.status().phase,
                recorder.status().seconds
            );
        }
        Ok(outcome)
    }

    #[test]
    #[ignore = "requires FFmpeg"]
    fn mixed_peaks_are_limited_before_pcm_clips() -> Result<()> {
        let ffmpeg = crate::ffmpeg::find(Path::new(""), &std::env::current_dir()?)
            .context("FFmpeg missing")?;
        let tone = "0.8*sin(2*PI*440*t)";
        let source = format!("aevalsrc={tone}|{tone}|{tone}|{tone}:s=48000:d=0.2:c=quad");
        let samples = command(&ffmpeg)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &source,
                "-af",
                &audio_route(1.0, 1.0, None),
                "-f",
                "s16le",
                "pipe:1",
            ])
            .output()?;
        ensure!(
            samples.status.success(),
            "{}",
            String::from_utf8_lossy(&samples.stderr)
        );
        let peak = samples
            .stdout
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs())
            .max()
            .context("Missing test samples")?;
        assert!((31_000..=32_150).contains(&peak), "mixed peak={peak}");
        Ok(())
    }

    #[test]
    #[ignore = "requires FFmpeg and suspends the test video encoder"]
    fn audio_buffer_advances_while_video_encoder_is_suspended() -> Result<()> {
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_SUSPEND_RESUME};

        #[link(name = "ntdll")]
        unsafe extern "system" {
            fn NtSuspendProcess(process: HANDLE) -> i32;
            fn NtResumeProcess(process: HANDLE) -> i32;
        }

        let root = tempfile::tempdir_in(std::env::current_dir()?.join("target"))?;
        let settings = Settings {
            seconds: 10,
            bitrate: 1500,
            ffmpeg: crate::ffmpeg::find(&PathBuf::new(), root.path()).context("FFmpeg missing")?,
            output: root.path().join("clips"),
            ..Settings::default()
        };
        let mut recorder = Recorder::default();
        recorder.start(root.path(), &settings, &[], true)?;
        until(&mut recorder, |r| r.status().recorded >= 2)?;
        let session = recorder.session.as_ref().context("Missing session")?;
        let video_id = session
            .process
            .as_ref()
            .context("Missing video FFmpeg")?
            .child
            .id();
        let handle = unsafe {
            OwnedHandle::from_raw_handle(OpenProcess(PROCESS_SUSPEND_RESUME, false, video_id)?.0)
        };
        let handle = HANDLE(handle.as_raw_handle());
        ensure!(
            unsafe { NtSuspendProcess(handle) } >= 0,
            "Could not suspend the test video encoder"
        );
        let before = recorder.status().recorded;
        let buffered = until(&mut recorder, |r| {
            r.session
                .as_ref()
                .and_then(|session| session.audio.as_ref())
                .is_some_and(|audio| audio.ready_through((before + 5) as f64))
        });
        let after = recorder.status().recorded;
        ensure!(
            unsafe { NtResumeProcess(handle) } >= 0,
            "Could not resume the test video encoder"
        );
        buffered?;
        assert!(
            after <= before + 1,
            "Video should not have advanced while suspended"
        );
        assert_eq!(recorder.status().phase, "recording");
        until(&mut recorder, |r| r.status().recorded > before + 2)?;
        assert!(recorder.save(ExportCodec::H264)?);
        assert_eq!(
            until(&mut recorder, |r| r.last.is_some())?,
            Some(SaveOutcome::Saved)
        );
        let audio = command(&settings.ffmpeg)
            .args(["-v", "error", "-ss", "1", "-i"])
            .arg(recorder.last.as_deref().context("Missing replay")?)
            .args([
                "-map", "0:a:0", "-t", "3", "-ac", "1", "-f", "s16le", "pipe:1",
            ])
            .output()?;
        ensure!(
            audio.status.success(),
            "{}",
            String::from_utf8_lossy(&audio.stderr)
        );
        assert!(audio.stdout.len() >= 48_000 * 2 * 3 - 2048);
        assert!(
            audio
                .stdout
                .chunks(9_600)
                .all(|block| block.iter().any(|&byte| byte != 0))
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires FFmpeg and FFprobe in PATH and runs the capture clock"]
    fn bounded_ring_exports_named_mix_and_separate_tracks() -> Result<()> {
        let temp = tempfile::tempdir_in(std::env::current_dir()?.join("target"))?;
        let mut settings = Settings {
            seconds: 10,
            output: temp.path().join("Клипы с пробелом"),
            width: 640,
            height: 360,
            ffmpeg: crate::ffmpeg::find(&PathBuf::new(), temp.path()).context("FFmpeg missing")?,
            fps: 60,
            bitrate: 16_000,
            export_codec: ExportCodec::Hevc,
            microphone_device: "default".into(),
            tracks: vec![
                Track {
                    name: "Микс".into(),
                    system: true,
                    microphone: true,
                    application: None,
                },
                Track {
                    name: "Система".into(),
                    system: true,
                    microphone: false,
                    application: None,
                },
                Track {
                    name: "Микрофон".into(),
                    system: false,
                    microphone: true,
                    application: None,
                },
            ],
            ..Settings::default()
        };
        settings.tracks.extend((0..7).map(|index| {
            Track {
                name: format!("Приложение {}", index + 1),
                system: false,
                microphone: false,
                application: Some(
                    temp.path()
                        .join(format!("app-{index}.exe"))
                        .to_string_lossy()
                        .into_owned(),
                ),
            }
        }));
        settings.validate()?;
        settings.write(temp.path())?;
        let settings = Settings::load(temp.path())?;
        let mut recorder = Recorder::default();
        recorder.start(temp.path(), &settings, &[], true)?;
        until(&mut recorder, |r| r.status().seconds == 1.0)?;
        assert!(
            recorder
                .session
                .as_ref()
                .is_some_and(|s| s.segments.is_empty())
        );
        assert!(recorder.status().level.is_some_and(|level| level > 1000));
        until(&mut recorder, |r| {
            r.session.as_ref().is_some_and(|s| s.pruned_before >= 1)
        })?;
        assert_eq!(recorder.status().seconds, 10.0);
        let before = recorder.status().recorded;
        let session = recorder
            .session
            .as_ref()
            .context("Missing recording session")?;
        let pinned = session.pruned_before;
        let retained_file = session.directory.path().join(filename(pinned));
        assert!(retained_file.is_file());
        let (pending, receiver) = mpsc::channel();
        recorder.export = Some(ExportJob {
            result: receiver,
            pinned: pinned..pinned + 1,
        });
        until(&mut recorder, |r| {
            r.session.as_ref().is_some_and(|s| s.pruned_before > pinned)
        })?;
        assert!(recorder.status().recorded > before);
        assert!(recorder.status().saving);
        assert_eq!(recorder.status().seconds, 10.0);
        assert!(retained_file.is_file());
        drop(pending);
        assert_eq!(recorder.tick(|_| {}), Some(SaveOutcome::Failed));
        assert_eq!(recorder.tick(|_| {}), None);
        assert!(!retained_file.exists());
        let process_id = recorder
            .session
            .as_ref()
            .and_then(|session| session.process.as_ref())
            .context("Missing capture process")?
            .child
            .id();
        assert!(recorder.save(ExportCodec::H264)?);
        assert!(!recorder.save(ExportCodec::Av1)?);
        assert_eq!(
            until(&mut recorder, |r| r.last.is_some())?,
            Some(SaveOutcome::Saved)
        );
        assert_eq!(recorder.tick(|_| {}), None);
        assert_eq!(recorder.status().phase, "recording");
        assert_eq!(recorder.status().seconds, 0.0);
        assert_eq!(
            recorder
                .session
                .as_ref()
                .and_then(|session| session.process.as_ref())
                .map(|process| process.child.id()),
            Some(process_id)
        );
        let output = command(Path::new("ffprobe.exe"))
            .args([
                "-v",
                "error",
                "-show_streams",
                "-show_format",
                "-show_packets",
                "-show_entries",
                "packet=stream_index,pts:stream:format",
                "-of",
                "json",
            ])
            .arg(recorder.last.as_deref().context("Missing clip")?)
            .output()?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let probe: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        let streams = probe["streams"].as_array().context("Missing streams")?;
        let packets = probe["packets"].as_array().context("Missing packets")?;
        assert_eq!(streams.len(), 11);
        assert_eq!(streams[0]["codec_name"], "h264");
        assert_eq!(streams[0]["width"], 320);
        assert_eq!(streams[0]["height"], 180);
        let video_frames = packets
            .iter()
            .filter(|packet| packet["stream_index"] == 0)
            .count();
        let video_duration: f64 = streams[0]["duration"]
            .as_str()
            .context("Missing video duration")?
            .parse()?;
        let delivered_fps = video_frames as f64 / video_duration;
        assert!(
            (19.0..=21.0).contains(&delivered_fps),
            "delivered FPS={delivered_fps}"
        );
        let bitrate: i64 = streams[0]["bit_rate"]
            .as_str()
            .context("Missing video bitrate")?
            .parse()?;
        eprintln!("Exported video bitrate: {bitrate} bit/s");
        assert!(
            (15_200_000..=16_800_000).contains(&bitrate),
            "video bitrate={bitrate}"
        );
        let mut levels = Vec::new();
        for (index, (stream, (track, _, _))) in streams[1..]
            .iter()
            .zip(settings.active_tracks())
            .enumerate()
        {
            assert_eq!(stream["codec_name"], "aac");
            assert_eq!(stream["tags"]["handler_name"], track.name);
            assert_eq!(stream["disposition"]["default"], u32::from(index == 0));
            let timestamps: Vec<_> = packets
                .iter()
                .filter(|packet| packet["stream_index"] == index + 1)
                .map(|packet| packet["pts"].as_i64().context("Missing audio PTS"))
                .collect::<Result<_>>()?;
            assert!(timestamps.len() > 300);
            assert!(
                timestamps
                    .windows(2)
                    .all(|pair| (pair[1] - pair[0] - 1024).abs() <= 1),
                "Discontinuous AAC timestamps in {}",
                track.name
            );
            let audio = command(&settings.ffmpeg)
                .args(["-v", "error", "-ss", "1", "-i"])
                .arg(recorder.last.as_deref().context("Missing clip")?)
                .args([
                    "-map",
                    &format!("0:a:{index}"),
                    "-t",
                    "0.2",
                    "-ac",
                    "1",
                    "-f",
                    "s16le",
                    "pipe:1",
                ])
                .output()?;
            ensure!(
                audio.status.success(),
                "{}",
                String::from_utf8_lossy(&audio.stderr)
            );
            let level = |frequency: f64| {
                let (real, imaginary) = audio.stdout.chunks_exact(2).enumerate().fold(
                    (0.0, 0.0),
                    |(real, imaginary), (i, b)| {
                        let sample = f64::from(i16::from_le_bytes([b[0], b[1]]));
                        let phase = i as f64 * frequency * std::f64::consts::TAU / 48_000.0;
                        (
                            real + sample * phase.cos(),
                            imaginary + sample * phase.sin(),
                        )
                    },
                );
                real.hypot(imaginary) / (audio.stdout.len() / 2) as f64
            };
            let system_level = level(440.0);
            let mic_level = level(880.0);
            assert_eq!(system_level > 500.0, track.system);
            assert_eq!(mic_level > 500.0, track.microphone);
            if track.application.is_some() {
                assert!(level(index as f64 * 440.0) > 500.0);
            }
            levels.push([system_level, mic_level]);
        }
        for gain in [levels[0][0] / levels[1][0], levels[0][1] / levels[2][1]] {
            assert!((0.95..=1.05).contains(&gain), "mixed-to-solo gain={gain}");
        }
        let duration: f64 = probe["format"]["duration"]
            .as_str()
            .context("Missing duration")?
            .parse()?;
        assert!((8.0..=10.15).contains(&duration), "duration={duration}");
        until(&mut recorder, |r| r.status().seconds > 0.0)?;
        recorder.stop()?;
        until(&mut recorder, Recorder::can_configure)?;
        assert!(recorder.status().seconds > 0.0);
        let seconds = recorder.status().seconds;
        let blocked = temp.path().join("invalid-output");
        fs::write(&blocked, b"")?;
        recorder
            .session
            .as_mut()
            .context("Missing recording session")?
            .settings
            .output = blocked;
        recorder.save(ExportCodec::H264)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut outcome = None;
        while recorder.status().saving && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            outcome = recorder.tick(|_| {}).or(outcome);
        }
        assert_eq!(outcome, Some(SaveOutcome::Failed));
        assert_eq!(recorder.tick(|_| {}), None);
        assert!(!recorder.status().saving);
        assert!(
            recorder
                .error
                .as_deref()
                .is_some_and(|error| error.contains("Не удалось создать папку"))
        );
        assert_eq!(recorder.status().seconds, seconds);
        Ok(())
    }

    #[test]
    #[ignore = "requires FFmpeg with HEVC and AV1 encoders and FFprobe"]
    fn export_selects_mp4_codec_and_preserves_track_names() -> Result<()> {
        let temp = tempfile::tempdir_in(std::env::current_dir()?.join("target"))?;
        let name = " Голос = «чат» ";
        let mut settings = Settings {
            bitrate: 1500,
            ffmpeg: crate::ffmpeg::find(&PathBuf::new(), temp.path()).context("FFmpeg missing")?,
            output: temp.path().join("Клипы"),
            tracks: vec![Track {
                name: name.into(),
                system: true,
                microphone: false,
                application: None,
            }],
            ..Settings::default()
        };
        let source = command(&settings.ffmpeg)
            .current_dir(temp.path())
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x256:rate=30",
                "-f",
                "lavfi",
                "-i",
                "sine=sample_rate=48000",
                "-t",
                "2",
                "-g",
                "30",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-c:a",
                "aac",
                "-f",
                "segment",
                "-segment_time",
                "1",
                "-segment_format",
                "mpegts",
                "chunk-%09d.ts",
            ])
            .output()?;
        ensure!(
            source.status.success(),
            "{}",
            String::from_utf8_lossy(&source.stderr)
        );
        for preferred in [Encoder::Cpu, Encoder::Nvidia] {
            for (codec, expected) in [
                (ExportCodec::H264, "h264"),
                (ExportCodec::Hevc, "hevc"),
                (ExportCodec::Av1, "av1"),
            ] {
                settings.export_codec = codec;
                let clip = mux_clip(temp.path(), &settings, preferred, &[0, 1], None)?;
                let probe = command(Path::new("ffprobe.exe"))
                    .args(["-v", "error", "-show_streams", "-of", "json"])
                    .arg(&clip)
                    .output()?;
                ensure!(
                    probe.status.success(),
                    "{}",
                    String::from_utf8_lossy(&probe.stderr)
                );
                let probe: serde_json::Value = serde_json::from_slice(&probe.stdout)?;
                assert_eq!(probe["streams"][0]["codec_name"], expected);
                assert_eq!(probe["streams"][0]["nb_frames"], "60");
                assert_eq!(probe["streams"][1]["codec_name"], "aac");
                assert_eq!(probe["streams"][1]["tags"]["handler_name"], name);
                if codec == ExportCodec::Hevc {
                    assert_eq!(probe["streams"][0]["codec_tag_string"], "hvc1");
                }
                // FFprobe exposes hdlr in stream tags. Check the title stored in the name atom too.
                let mut title = ((8 + name.len()) as u32).to_be_bytes().to_vec();
                title.extend_from_slice(b"name");
                title.extend_from_slice(name.as_bytes());
                assert!(
                    fs::read(clip)?
                        .windows(title.len())
                        .any(|atom| atom == title)
                );
            }
        }
        Ok(())
    }
}
