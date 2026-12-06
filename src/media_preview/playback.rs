//! Stream the current edit locally, without an intermediate media file. Only the
//! playback worker touches WinMM. FFmpeg backpressure bounds memory on long inputs.
use super::{SourceStamp, ffmpeg};
use crate::{
    engine::hidden,
    i18n::tr,
    media_options,
    model::{ConversionSettings, OutputFormat},
    tools::ToolPaths,
};
use anyhow::{Result, ensure};
use std::{
    collections::VecDeque,
    io::Read,
    ops::Range,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows_sys::Win32::Media::Audio::*;

const RATE: u32 = 48_000;
const BYTES_PER_SECOND: u32 = RATE * 4; // stereo signed 16-bit PCM
const BLOCK: usize = (BYTES_PER_SECOND / 50) as usize;
const QUEUE: usize = 6;

struct Signals {
    paused: AtomicBool,
    looping: AtomicBool,
    stop: AtomicBool,
    cursor: AtomicU64,
}

pub struct Playback {
    signals: Arc<Signals>,
    worker: Option<JoinHandle<Result<()>>>,
}

impl Playback {
    pub fn start(
        input: PathBuf,
        tools: ToolPaths,
        stamp: SourceStamp,
        settings: ConversionSettings,
        range: Range<f64>,
        position: f64,
        looping: bool,
    ) -> Result<Self> {
        let first = position..range.end;
        Self::start_with_pass(input, tools, stamp, settings, range, first, looping)
    }

    /// Audition from a clicked source position, including outside the trim.
    /// Subsequent passes always use the unmodified selection.
    pub fn start_with_pass(
        input: PathBuf,
        tools: ToolPaths,
        stamp: SourceStamp,
        settings: ConversionSettings,
        range: Range<f64>,
        first: Range<f64>,
        looping: bool,
    ) -> Result<Self> {
        let signals = Arc::new(Signals {
            paused: AtomicBool::new(false),
            looping: AtomicBool::new(looping),
            stop: AtomicBool::new(false),
            cursor: AtomicU64::new(first.start.to_bits()),
        });
        let control = Arc::clone(&signals);
        let worker = thread::Builder::new()
            .name("audio-preview".into())
            .spawn(move || {
                let mut output = Output::open()?;
                play(&control, range, first, &mut output, |at| {
                    stamp.verify(&input)?;
                    let mut command = pcm_command(&input, &tools, &settings, at)?;
                    Decoder::start(&mut command)
                })
            })?;
        Ok(Self {
            signals,
            worker: Some(worker),
        })
    }

    pub fn pause(&self, value: bool) {
        self.signals.paused.store(value, Relaxed);
    }
    pub fn set_loop(&self, value: bool) {
        self.signals.looping.store(value, Relaxed);
    }
    pub fn position(&self) -> f64 {
        f64::from_bits(self.signals.cursor.load(Relaxed))
    }
    pub fn finished(&mut self) -> Option<Result<()>> {
        if !self.worker.as_ref()?.is_finished() {
            return None;
        }
        Some(self.worker.take()?.join().unwrap_or_else(|_| {
            Err(anyhow::anyhow!(tr(
                "Riproduzione interrotta",
                "Playback interrupted"
            )))
        }))
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.signals.stop.store(true, Relaxed);
    }
}

fn pcm_command(
    input: &Path,
    tools: &ToolPaths,
    settings: &ConversionSettings,
    range: Range<f64>,
) -> Result<Command> {
    ensure!(
        range.start.is_finite()
            && range.end.is_finite()
            && range.start >= 0.0
            && range.end > range.start,
        tr("Intervallo audio non valido", "Invalid audio interval")
    );
    media_options::validate(&settings.media_options)?;
    let text = settings.format == OutputFormat::Txt;
    // Keep time-dependent filters anchored to the selection when scrubbing.
    let time_dependent = !text
        && (settings.audio.normalize
            || settings.media_options.keys().any(|key| {
                matches!(
                    key.as_str(),
                    "audio_fade_in" | "audio_fade_out_start" | "audio_tempo" | "audio_delay_ms"
                )
            }));
    let start = if time_dependent {
        settings
            .video
            .trim_start
            .unwrap_or(0.0)
            .clamp(0.0, range.start)
    } else {
        range.start
    };
    let mut command = ffmpeg(tools, input, Some(start))?;
    hidden(&mut command);
    command.args(["-map", "0:a:0", "-vn", "-sn", "-dn"]);
    if start < range.start {
        command.args(["-ss", &(range.start - start).to_string()]);
    }
    if !text {
        let mut filters = media_options::audio_filters(settings)
            .or_else(|| {
                settings
                    .audio
                    .normalize
                    .then(|| "loudnorm=I=-16:TP=-1.5:LRA=11".to_owned())
            })
            .into_iter()
            .collect::<Vec<_>>();
        let channels = settings
            .media_options
            .get("audio_channels")
            .and_then(|v| v.parse().ok())
            .unwrap_or(settings.audio.channels);
        if channels == 1 {
            filters.push("aformat=channel_layouts=mono".into());
        }
        if !filters.is_empty() {
            command.args(["-af", &filters.join(",")]);
        }
    }
    command.args([
        "-t",
        &(range.end - range.start).to_string(),
        "-ac",
        "2",
        "-ar",
        &RATE.to_string(),
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]);
    Ok(command)
}

// The reader may block inside read() while FFmpeg seeks or probes. Owning the
// child separately lets the playback worker stop it even during a stalled read.
struct Decoder {
    child: Child,
    blocks: mpsc::Receiver<std::io::Result<Vec<u8>>>,
}
impl Decoder {
    fn start(command: &mut Command) -> Result<Self> {
        let (tx, blocks) = mpsc::sync_channel(QUEUE);
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut decoder = Self { child, blocks };
        let mut stdout = decoder.child.stdout.take().unwrap();
        thread::Builder::new()
            .name("audio-pcm".into())
            .spawn(move || {
                loop {
                    let mut bytes = Vec::with_capacity(BLOCK);
                    match stdout.by_ref().take(BLOCK as u64).read_to_end(&mut bytes) {
                        Ok(0) => break,
                        Ok(_) => {
                            if tx.send(Ok(bytes)).is_err() {
                                break;
                            }
                        }
                        Err(error) => {
                            let _ = tx.send(Err(error));
                            break;
                        }
                    }
                }
            })?;
        Ok(decoder)
    }
}
impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn play(
    signals: &Signals,
    range: Range<f64>,
    mut pass: Range<f64>,
    output: &mut Output,
    mut decode: impl FnMut(Range<f64>) -> Result<Decoder>,
) -> Result<()> {
    // For short edits keep one complete pass (at most ~11 MiB). Consecutive
    // loops can then be queued sample-to-sample without launching FFmpeg again.
    let mut cache = Vec::new();
    let mut paused = false;
    while !signals.stop.load(Relaxed) {
        let mut decoder = if cache.is_empty() {
            Some(decode(pass.clone())?)
        } else {
            None
        };
        let cache_pass = pass == range && range.end - range.start <= 60.0;
        let mut index = 0;
        let start = pass.start;
        let mut bytes = 0u64;
        let mut last_data = Instant::now();
        loop {
            if signals.stop.load(Relaxed) {
                return Ok(());
            }
            let pause = signals.paused.load(Relaxed);
            if paused != pause {
                output.pause(pause)?;
                paused = pause;
            }
            output.reap(signals)?;
            if paused || output.buffers.len() >= QUEUE {
                thread::sleep(Duration::from_millis(if paused { 15 } else { 4 }));
                last_data = Instant::now();
                continue;
            }
            let block = if let Some(decoder) = &mut decoder {
                match decoder.blocks.try_recv() {
                    Ok(block) => {
                        let block = block?;
                        if cache_pass
                            && bytes + block.len() as u64 <= u64::from(BYTES_PER_SECOND) * 60
                        {
                            cache.push(block.clone());
                        }
                        Some(block)
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        if let Some(status) = decoder.child.try_wait()? {
                            ensure!(
                                status.success() && bytes > 0,
                                tr(
                                    "FFmpeg non ha potuto leggere l’audio selezionato.",
                                    "FFmpeg could not decode the selected audio."
                                )
                            );
                            None
                        } else {
                            wait_for_decoder(last_data)?;
                            continue;
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        wait_for_decoder(last_data)?;
                        continue;
                    }
                }
            } else {
                cache.get(index).cloned()
            };
            let Some(block) = block else {
                if signals.looping.load(Relaxed) {
                    break;
                }
                if output.buffers.is_empty() {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(4));
                continue;
            };
            last_data = Instant::now();
            bytes += block.len() as u64;
            index += 1;
            output.write(
                block,
                (start + bytes as f64 / f64::from(BYTES_PER_SECOND)).min(pass.end),
            )?;
        }
        pass = range.clone();
    }
    Ok(())
}

fn wait_for_decoder(last_data: Instant) -> Result<()> {
    ensure!(
        last_data.elapsed() < Duration::from_secs(30),
        tr(
            "Tempo scaduto durante la lettura audio.",
            "Audio decoding timed out."
        )
    );
    thread::sleep(Duration::from_millis(4));
    Ok(())
}

struct Output {
    device: HWAVEOUT,
    buffers: VecDeque<Buffer>,
}
struct Buffer {
    header: *mut WAVEHDR,
    _samples: Vec<u8>,
    end: f64,
}
const HEADER_SIZE: u32 = size_of::<WAVEHDR>() as u32;

fn check(code: u32) -> Result<()> {
    ensure!(
        code == 0,
        "{} ({code})",
        tr(
            "Dispositivo audio non disponibile",
            "Audio device unavailable"
        )
    );
    Ok(())
}

impl Output {
    fn open() -> Result<Self> {
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 2,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: BYTES_PER_SECOND,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let mut device = std::ptr::null_mut();
        // SAFETY: WinMM copies the supplied format. No callbacks are registered.
        check(unsafe { waveOutOpen(&mut device, WAVE_MAPPER, &format, 0, 0, 0) })?;
        Ok(Self {
            device,
            buffers: VecDeque::with_capacity(QUEUE),
        })
    }
    fn pause(&self, pause: bool) -> Result<()> {
        // SAFETY: the handle belongs exclusively to this worker until Drop.
        check(unsafe {
            if pause {
                waveOutPause(self.device)
            } else {
                waveOutRestart(self.device)
            }
        })
    }
    fn write(&mut self, mut samples: Vec<u8>, end: f64) -> Result<()> {
        let mut header = Box::new(WAVEHDR {
            lpData: samples.as_mut_ptr(),
            dwBufferLength: samples.len() as u32,
            ..Default::default()
        });
        // SAFETY: both allocations stay at fixed addresses. After preparation
        // only WinMM accesses the header until unprepare returns success.
        check(unsafe { waveOutPrepareHeader(self.device, &mut *header, HEADER_SIZE) })?;
        let header = Box::into_raw(header);
        self.buffers.push_back(Buffer {
            header,
            _samples: samples,
            end,
        });
        check(unsafe { waveOutWrite(self.device, header, HEADER_SIZE) })
    }
    fn reap(&mut self, signals: &Signals) -> Result<()> {
        while let Some(buffer) = self.buffers.front() {
            // SAFETY: each pointer remains valid until WinMM releases the block.
            let status = unsafe { waveOutUnprepareHeader(self.device, buffer.header, HEADER_SIZE) };
            if status == WAVERR_STILLPLAYING {
                break;
            }
            check(status)?;
            signals.cursor.store(buffer.end.to_bits(), Relaxed);
            unsafe {
                drop(Box::from_raw(buffer.header));
            }
            self.buffers.pop_front();
        }
        Ok(())
    }
}
impl Drop for Output {
    fn drop(&mut self) {
        // SAFETY: reset returns queued blocks. Never free storage still owned by
        // a faulty/disconnected driver, even if cleanup fails.
        unsafe {
            waveOutReset(self.device);
            for buffer in self.buffers.drain(..) {
                if waveOutUnprepareHeader(self.device, buffer.header, HEADER_SIZE) == 0 {
                    drop(Box::from_raw(buffer.header));
                } else {
                    std::mem::forget(buffer);
                }
            }
            waveOutClose(self.device);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_preview::settings_for_interval;

    fn fixture() -> Option<(tempfile::TempDir, PathBuf, ToolPaths)> {
        let tools = ToolPaths::discover();
        let Some(ffmpeg) = &tools.ffmpeg else {
            eprintln!("SKIP playback fixture: FFmpeg unavailable");
            return None;
        };
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("test audio.wav");
        // Generated noise only. The optional device test below always mutes it.
        let status = hidden(&mut Command::new(ffmpeg))
            .args([
                "-v",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                "anoisesrc=r=48000:d=1:a=0.1:s=123",
                "-ac",
                "2",
                "-c:a",
                "pcm_s16le",
            ])
            .arg(&input)
            .status()
            .unwrap();
        assert!(status.success());
        Some((dir, input, tools))
    }

    #[test]
    fn preview_pcm_matches_precise_cut_gain_mute_and_seek() {
        let Some((_dir, input, tools)) = fixture() else {
            return;
        };
        let decode = |settings: &ConversionSettings, range| {
            let output = pcm_command(&input, &tools, settings, range)
                .unwrap()
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            output.stdout
        };
        let mut settings = ConversionSettings::default();
        settings.select_output_format(OutputFormat::Wav);
        let data = decode(&settings, 0.0..1.0);
        let cut = decode(&settings, 0.125..0.375);
        let rate = BYTES_PER_SECOND as usize;
        assert_eq!(cut, data[rate / 8..rate * 3 / 8]);
        let half =
            settings_for_interval(&settings, 0.125, 0.375, -6.020599913279624, false).unwrap();
        let quieter = decode(&half, 0.125..0.375);
        assert_eq!(quieter.len(), rate / 4);
        assert!(cut.iter().any(|b| *b != 0));
        for (a, b) in cut
            .as_chunks::<2>()
            .0
            .iter()
            .zip(quieter.as_chunks::<2>().0)
        {
            assert!((i16::from_le_bytes(*a) / 2 - i16::from_le_bytes(*b)).abs() <= 1);
        }
        let muted = settings_for_interval(&settings, 0.125, 0.375, 0.0, true).unwrap();
        assert_eq!(decode(&muted, 0.25..0.375), vec![0; rate / 8]);
        settings.video.trim_start = Some(0.125);
        settings
            .media_options
            .insert("audio_fade_in".into(), "0.3".into());
        let fade = decode(&settings, 0.125..0.375);
        assert_eq!(decode(&settings, 0.25..0.375), fade[rate / 8..]);
        settings
            .media_options
            .insert("audio_volume".into(), "1,invalid".into());
        assert!(pcm_command(&input, &tools, &settings, 0.0..0.25).is_err());
    }

    #[test]
    #[ignore = "requires a Windows playback device"]
    fn silent_device_returns_to_the_trim_after_a_seek_past_its_end() {
        let Some((_dir, input, tools)) = fixture() else {
            return;
        };
        let mut settings = ConversionSettings::default();
        settings.select_output_format(OutputFormat::Wav);
        let settings = settings_for_interval(&settings, 0.15, 0.45, 0.0, true).unwrap();
        let stamp = SourceStamp::read(&input).unwrap();
        let mut player =
            Playback::start_with_pass(input, tools, stamp, settings, 0.15..0.45, 0.65..1.0, true)
                .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut heard_tail = false;
        loop {
            let position = player.position();
            heard_tail |= position > 0.7;
            if heard_tail && (0.15..=0.45).contains(&position) {
                break;
            }
            assert!(Instant::now() < deadline, "cursor={position}");
            assert!(player.finished().is_none());
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    #[ignore = "requires a Windows playback device"]
    fn silent_device_pause_resume_and_loop_from_selection_start() {
        let Some((_dir, input, tools)) = fixture() else {
            return;
        };
        let mut settings = ConversionSettings::default();
        settings.select_output_format(OutputFormat::Wav);
        let settings = settings_for_interval(&settings, 0.15, 0.55, 0.0, true).unwrap();
        let stamp = SourceStamp::read(&input).unwrap();
        let mut player =
            Playback::start(input, tools, stamp, settings, 0.15..0.55, 0.35, true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let wait_for = |player: &mut Playback, condition: fn(f64) -> bool| {
            while !condition(player.position()) {
                assert!(Instant::now() < deadline, "cursor={}", player.position());
                assert!(player.finished().is_none(), "preview stopped unexpectedly");
                thread::sleep(Duration::from_millis(5));
            }
        };
        wait_for(&mut player, |time| time > 0.35);
        player.pause(true);
        thread::sleep(Duration::from_millis(100));
        let paused = player.position();
        thread::sleep(Duration::from_millis(180));
        assert_eq!(player.position(), paused);
        player.pause(false);
        wait_for(&mut player, |time| time < 0.30);
        wait_for(&mut player, |time| time > 0.45);
        wait_for(&mut player, |time| time < 0.30);
        player.set_loop(false);
        loop {
            if let Some(result) = player.finished() {
                result.unwrap();
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!((player.position() - 0.55).abs() < 0.001);
    }
}
