use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, ensure};

use crate::audio::{Feed, FeedState};
use crate::diagnostics;
use crate::ffmpeg_native;
use crate::recorder::{Process, audio_route, command, log_tail};
use crate::settings::Settings;

const SAMPLE_RATE: f64 = 48_000.0;
const MAX_BOX_SIZE: usize = 2 * 1024 * 1024;

struct Fragment {
    start: u64,
    end: u64,
    bytes: Arc<[u8]>,
}

#[derive(Default)]
struct Ring {
    header: Arc<[u8]>,
    fragments: VecDeque<Fragment>,
    bytes: usize,
}

pub struct Snapshot {
    pub start: f64,
    pub end: f64,
    header: Arc<[u8]>,
    fragments: Vec<Arc<[u8]>>,
}

impl Snapshot {
    pub fn write(&self, file: &mut File) -> Result<()> {
        file.write_all(&self.header)?;
        for fragment in &self.fragments {
            file.write_all(fragment)?;
        }
        Ok(())
    }
}

pub struct AudioRecording {
    feed: Option<Feed>,
    encoder: Option<AudioEncoder>,
    ring: Arc<Mutex<Ring>>,
    feed_state: Arc<FeedState>,
    epoch: i64,
    log: PathBuf,
}

enum AudioEncoder {
    External(Process),
    Embedded(JoinHandle<Result<()>>),
}

impl AudioRecording {
    pub fn start(
        directory: &Path,
        settings: &Settings,
        synthetic: bool,
        microphone_muted: Arc<AtomicBool>,
        epoch: i64,
    ) -> Result<Option<Self>> {
        let Some(feed) = Feed::spawn(settings, synthetic, &epoch.to_string(), microphone_muted)?
        else {
            return Ok(None);
        };
        let log = directory.join("audio.log");
        let (layout, tracks, filters) = audio_filters(&feed, settings);
        let (encoder, stream): (_, Box<dyn Read + Send>) = if let Some(library) =
            ffmpeg_native::library()
        {
            let (input, output) = std::io::pipe()?;
            let source = PathBuf::from(&feed.name);
            let bitrate = settings.audio_bitrate;
            let worker = thread::Builder::new()
                .name("rewind-audio-encoder".into())
                .spawn(move || library.audio(&source, output, layout, tracks, bitrate, filters))?;
            diagnostics::record("audio", format_args!("Embedded FFmpeg audio started"));
            (AudioEncoder::Embedded(worker), Box::new(input))
        } else {
            let mut cmd = command(&settings.ffmpeg);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(File::create(&log)?)
                .args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
            cmd.args([
                "-f",
                "s16le",
                "-ar",
                "48000",
                "-ac",
                &feed.channels.to_string(),
                "-channel_layout",
                &layout,
                "-probesize",
                "32",
                "-analyzeduration",
                "0",
                "-i",
                &feed.name,
                "-filter_complex",
                &filters,
            ]);
            for index in 0..tracks {
                cmd.args(["-map", &format!("[a{index}]")]);
            }
            cmd.args([
                "-c:a",
                "aac",
                "-b:a",
                &format!("{}k", settings.audio_bitrate),
                "-movflags",
                "+empty_moov+default_base_moof+skip_trailer",
                "-frag_duration",
                "500000",
                "-flush_packets",
                "1",
                "-f",
                "mp4",
                "pipe:1",
            ]);
            let mut process =
                Process::start(&mut cmd).context("Не удалось запустить кодировщик звука")?;
            let stdout = process
                .child
                .stdout
                .take()
                .context("FFmpeg не открыл поток звука")?;
            diagnostics::record(
                "audio",
                format_args!("Audio FFmpeg started: pid={}", process.child.id()),
            );
            (AudioEncoder::External(process), Box::new(stdout))
        };
        let ring = Arc::new(Mutex::new(Ring::default()));
        let output = Arc::clone(&ring);
        // Keep one minute of headroom for video stalls. A byte cap also bounds malformed output.
        let retention = (settings.seconds as u64 + 60) * SAMPLE_RATE as u64;
        let bytes_per_second =
            settings.active_tracks().count() * settings.audio_bitrate as usize * 125;
        let byte_limit = 2 * bytes_per_second * (settings.seconds as usize + 60) + MAX_BOX_SIZE;
        thread::Builder::new()
            .name("rewind-audio-buffer".into())
            .spawn(move || {
                if let Err(error) = read_fragments(stream, &output, retention, byte_limit) {
                    diagnostics::record(
                        "audio",
                        format_args!("Could not buffer encoded audio: {error:#}"),
                    );
                }
            })?;
        Ok(Some(Self {
            feed_state: feed.state(),
            feed: Some(feed),
            encoder: Some(encoder),
            ring,
            epoch,
            log,
        }))
    }

    pub fn level(&self) -> Option<u16> {
        self.feed.as_ref().map(Feed::take_level)
    }

    pub fn stop(&mut self) {
        self.feed.take();
    }

    pub fn tick(&mut self) {
        if let Some(feed) = &mut self.feed
            && let Err(error) = feed.check()
        {
            diagnostics::record("audio", format_args!("Audio input ended: {error:#}"));
            self.stop();
        }
        let stopped = match &mut self.encoder {
            Some(AudioEncoder::External(process)) => match process.child.try_wait() {
                Ok(None) => return,
                Ok(Some(status)) => status.to_string(),
                Err(error) => error.to_string(),
            },
            Some(AudioEncoder::Embedded(worker)) if worker.is_finished() => {
                let Some(AudioEncoder::Embedded(worker)) = self.encoder.take() else {
                    return;
                };
                match worker.join() {
                    Ok(Ok(())) => "completed".into(),
                    Ok(Err(error)) => format!("{error:#}"),
                    Err(_) => "worker panicked".into(),
                }
            }
            _ => return,
        };
        let stderr = log_tail(&self.log);
        diagnostics::record(
            "audio",
            format_args!("Audio FFmpeg ended: status={stopped}, stderr={stderr}"),
        );
        self.encoder.take();
        self.stop();
    }

    fn offset(&self) -> f64 {
        // AAC-LC adds one 1024-sample priming block to the fragmented MP4 timeline.
        (self.feed_state.started.load(Ordering::Acquire) - self.epoch) as f64 / 1_000_000.0
            - 1024.0 / SAMPLE_RATE
    }

    pub fn ready_through(&self, end: f64) -> bool {
        self.encoder.is_none()
            || self.ring.lock().is_ok_and(|ring| {
                ring.fragments
                    .back()
                    .is_some_and(|last| last.end as f64 / SAMPLE_RATE + self.offset() >= end)
            })
    }

    pub fn snapshot(&self, start: f64, end: f64) -> Option<Snapshot> {
        let ring = self.ring.lock().ok()?;
        let offset = self.offset();
        if ring.fragments.back()?.end as f64 / SAMPLE_RATE + offset <= start {
            return None;
        }
        let time = |part: &Fragment| part.start as f64 / SAMPLE_RATE + offset;
        let first = ring
            .fragments
            .partition_point(|part| time(part) <= start)
            .saturating_sub(1);
        let fragments: Vec<_> = ring
            .fragments
            .iter()
            .skip(first)
            .take_while(|part| time(part) < end)
            .map(|part| Arc::clone(&part.bytes))
            .collect();
        (!fragments.is_empty()).then(|| Snapshot {
            start: time(&ring.fragments[first]),
            end: ring.fragments[first + fragments.len() - 1].end as f64 / SAMPLE_RATE + offset,
            header: Arc::clone(&ring.header),
            fragments,
        })
    }
}

fn audio_filters(feed: &Feed, settings: &Settings) -> (String, usize, String) {
    let apps = settings.applications();
    let layout = if apps.is_empty() {
        "quad".to_owned()
    } else {
        format!("{}C", feed.channels)
    };
    let count = settings.active_tracks().count();
    let mut filter = String::new();
    if count > 1 {
        let outputs = (0..count)
            .map(|index| format!("[s{index}]"))
            .collect::<String>();
        filter.push_str(&format!("[0:a:0]asplit={count}{outputs};"));
    }
    for (index, (track, system, microphone)) in settings.active_tracks().enumerate() {
        if index > 0 {
            filter.push(';');
        }
        let input = if count == 1 {
            "[0:a:0]".into()
        } else {
            format!("[s{index}]")
        };
        let system = if system {
            f64::from(settings.system_volume) / 100.0
        } else {
            0.0
        };
        let mic = if microphone {
            f64::from(settings.microphone_volume) / 100.0
        } else {
            0.0
        };
        let app = track.application.as_ref().and_then(|path| {
            apps.iter()
                .position(|app| app.eq_ignore_ascii_case(path))
                .map(|index| 4 + index * 2)
        });
        filter.push_str(&format!(
            "{input}{},aformat=sample_fmts=fltp[a{index}]",
            audio_route(system, mic, app)
        ));
    }
    (layout, count, filter)
}

fn box_payload<'a>(mut bytes: &'a [u8], wanted: &[u8; 4]) -> Option<&'a [u8]> {
    while bytes.len() >= 8 {
        let len = u32::from_be_bytes(bytes[..4].try_into().ok()?) as usize;
        if !(8..=bytes.len()).contains(&len) {
            return None;
        }
        if &bytes[4..8] == wanted {
            return Some(&bytes[8..len]);
        }
        bytes = &bytes[len..];
    }
    None
}

fn fragment_clock(moof: &[u8]) -> Option<(u64, u64)> {
    let track = box_payload(moof.get(8..)?, b"traf")?;
    let clock = box_payload(track, b"tfdt")?;
    let start = match clock.first()? {
        0 => Some(u32::from_be_bytes(clock.get(4..8)?.try_into().ok()?).into()),
        1 => Some(u64::from_be_bytes(clock.get(4..12)?.try_into().ok()?)),
        _ => None,
    }?;
    let run = box_payload(track, b"trun")?;
    let samples = u64::from(u32::from_be_bytes(run.get(4..8)?.try_into().ok()?)) * 1024;
    Some((start, start.checked_add(samples)?))
}

fn read_fragments(
    mut input: impl Read,
    ring: &Mutex<Ring>,
    retention: u64,
    byte_limit: usize,
) -> Result<()> {
    let mut header = Vec::new();
    let mut moof = None;
    let mut prefix = [0; 8];
    while input.read(&mut prefix[..1])? != 0 {
        input.read_exact(&mut prefix[1..])?;
        let len = u32::from_be_bytes(prefix[..4].try_into()?) as usize;
        ensure!(
            (8..=MAX_BOX_SIZE).contains(&len),
            "Invalid audio container box size {len}"
        );
        let mut bytes = vec![0; len];
        bytes[..8].copy_from_slice(&prefix);
        input.read_exact(&mut bytes[8..])?;
        match &prefix[4..] {
            b"ftyp" | b"moov" => {
                ensure!(
                    header.len() + len <= MAX_BOX_SIZE,
                    "Audio container header too large"
                );
                header.extend(bytes);
            }
            b"moof" => moof = Some(bytes),
            b"mdat" => {
                let mut fragment = moof.take().context("Missing audio fragment metadata")?;
                let (start, end) =
                    fragment_clock(&fragment).context("Missing audio fragment timestamp")?;
                fragment.extend(bytes);
                let mut ring = ring
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Audio buffer lock failed"))?;
                if ring.header.is_empty() {
                    ring.header = std::mem::take(&mut header).into();
                }
                ring.bytes += fragment.len();
                ring.fragments.push_back(Fragment {
                    start,
                    end,
                    bytes: fragment.into(),
                });
                while ring.fragments.len() > 1
                    && (ring.bytes > byte_limit
                        || ring.fragments[1].start < start.saturating_sub(retention))
                {
                    if let Some(old) = ring.fragments.pop_front() {
                        ring.bytes -= old.bytes.len();
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}
