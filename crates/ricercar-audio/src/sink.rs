use crate::device::{DeviceInfo, DeviceKind, alsa_format, classify, supported_containers};
use crate::dsd::native::{self, NativeFormat};
use crate::error::{AudioError, Result};
use crate::fmt::{Container, PcmFormat, append_container, negotiate};

/// A byte sink for one track. `open` configures the exact source format:
/// sinks must refuse (never silently resample) what they cannot honor.
pub trait AudioSink: Send {
    fn device(&self) -> &DeviceInfo;
    fn opened_format(&self) -> Option<PcmFormat>;
    /// Container actually negotiated with the device by the last `open`.
    fn opened_container(&self) -> Option<Container>;
    /// (Re)open the sink at the exact given format.
    fn open(&mut self, fmt: PcmFormat) -> Result<()>;
    /// Open for native DSD: `fmt` is the 32-bit word stream (rate = DSD
    /// rate / 32); the sink picks the DSD format the device takes.
    fn open_dsd(&mut self, fmt: PcmFormat) -> Result<()> {
        let _ = fmt;
        Err(refuse(self.device(), "native DSD".into()))
    }
    /// DSD format negotiated by the last `open_dsd`.
    fn opened_dsd(&self) -> Option<NativeFormat> {
        None
    }
    /// Write interleaved LSB-aligned i32 samples (native DSD: words);
    /// consumes them all or errors.
    fn write_i32(&mut self, samples: &[i32]) -> Result<()>;
    /// Flush everything currently queued (used before a format change).
    fn drain(&mut self) -> Result<()>;
    /// Release the device.
    fn close(&mut self);
    /// Halt output without underrunning; `resume` continues where it stopped.
    fn pause(&mut self) -> Result<()> {
        Ok(())
    }
    fn resume(&mut self) -> Result<()> {
        Ok(())
    }
    /// Throw away queued, not yet audible audio (seek / stop).
    fn discard(&mut self) -> Result<()> {
        Ok(())
    }
    /// Frames written but not yet audible.
    fn delay_frames(&self) -> u64 {
        0
    }
    /// Queued frames the last `pause` had to throw away (devices without
    /// hardware pause); reading resets it.
    fn take_dropped_frames(&mut self) -> u64 {
        0
    }
}

pub fn make_sink(device: &DeviceInfo) -> Box<dyn AudioSink> {
    match device.kind {
        DeviceKind::Null | DeviceKind::Hardware | DeviceKind::Virtual => {
            Box::new(AlsaSink::new(device.clone()))
        }
        // Renderers are driven by `spawn_external`; a bare engine on one
        // (a config naming a renderer that is gone) discards.
        DeviceKind::Network => Box::new(NullSink::new(device.clone())),
        DeviceKind::File => Box::new(FileSink::new(device.clone())),
    }
}

fn refuse(device: &DeviceInfo, detail: String) -> AudioError {
    AudioError::FormatRefused {
        device: device.name.clone(),
        detail,
    }
}

fn negotiate_or_refuse(
    device: &DeviceInfo,
    fmt: PcmFormat,
    supported: &[Container],
) -> Result<Container> {
    negotiate(fmt.bits, supported).ok_or_else(|| {
        let labels: Vec<&str> = supported.iter().map(|c| c.label()).collect();
        refuse(
            device,
            format!(
                "{}-bit content (it only accepts {})",
                fmt.bits,
                if labels.is_empty() {
                    "no linear PCM format".to_string()
                } else {
                    labels.join(", ")
                }
            ),
        )
    })
}

// ---------------------------------------------------------------- ALSA

// errno values (positive, as reported by `alsa::Error::errno`).
const EAGAIN: i32 = 11;
const ENODEV: i32 = 19;
const EPIPE: i32 = 32;
const ESTRPIPE: i32 = 86;
const ESHUTDOWN: i32 = 108;

pub struct AlsaSink {
    device: DeviceInfo,
    pcm: Option<alsa::PCM>,
    fmt: Option<PcmFormat>,
    container: Option<Container>,
    dsd: Option<NativeFormat>,
    can_pause: bool,
    dropped: u64,
    bytes: Vec<u8>,
}

impl AlsaSink {
    pub fn new(device: DeviceInfo) -> AlsaSink {
        AlsaSink {
            device,
            pcm: None,
            fmt: None,
            container: None,
            dsd: None,
            can_pause: false,
            dropped: 0,
            bytes: Vec::new(),
        }
    }

    /// ALSA frames per frame of the engine (native DSD splits words).
    fn per_frame(&self) -> u64 {
        self.dsd.map_or(1, |d| d.frames_per_word() as u64)
    }

    fn err(&self, e: alsa::Error) -> AudioError {
        if matches!(e.errno(), ENODEV | ESHUTDOWN) {
            AudioError::DeviceGone {
                device: self.device.name.clone(),
            }
        } else {
            AudioError::Alsa {
                device: self.device.name.clone(),
                source: e,
            }
        }
    }

    /// Configure the PCM: a linear container for `fmt`, or with `dsd` the
    /// first DSD format the device takes, at its own rate.
    fn configure(
        &self,
        pcm: &alsa::PCM,
        fmt: PcmFormat,
        dsd: bool,
    ) -> Result<(Option<Container>, Option<NativeFormat>, bool)> {
        let err = |e| self.err(e);
        let h = alsa::pcm::HwParams::any(pcm).map_err(err)?;
        h.set_access(alsa::pcm::Access::RWInterleaved)
            .map_err(err)?;
        let (container, native, alsa_fmt, rate) = if dsd {
            let f = NativeFormat::ALL
                .into_iter()
                .find(|f| h.test_format(f.alsa()).is_ok())
                .ok_or_else(|| refuse(&self.device, "native DSD (no DSD format)".into()))?;
            let rate = fmt.sample_rate * f.frames_per_word() as u32;
            (None, Some(f), f.alsa(), rate)
        } else {
            let c = negotiate_or_refuse(&self.device, fmt, &supported_containers(&h))?;
            (Some(c), None, alsa_format(c), fmt.sample_rate)
        };
        h.set_format(alsa_fmt).map_err(err)?;
        h.set_channels(fmt.channels as u32)
            .map_err(|_| refuse(&self.device, format!("{} channels", fmt.channels)))?;
        if h.test_rate(rate).is_err() {
            return Err(refuse(&self.device, format!("{rate} Hz")));
        }
        h.set_rate(rate, alsa::ValueOr::Nearest).map_err(err)?;
        let period = (rate / 20).clamp(1024, 16384) as alsa::pcm::Frames;
        h.set_period_size_near(period, alsa::ValueOr::Nearest)
            .map_err(err)?;
        h.set_periods(4, alsa::ValueOr::Nearest).map_err(err)?;
        pcm.hw_params(&h).map_err(err)?;

        // Bit-perfect policy: what the device settled on must be exactly what
        // the track asked for — no silent resampling, ever.
        let cur = pcm.hw_params_current().map_err(err)?;
        let got = (
            cur.get_rate().map_err(err)?,
            cur.get_channels().map_err(err)?,
            cur.get_format().map_err(err)?,
        );
        if got != (rate, fmt.channels as u32, alsa_fmt) {
            return Err(AudioError::UnsupportedFormat(self.device.name.clone()));
        }
        let can_pause = cur.can_pause();
        let period_size = cur.get_period_size().map_err(err)?;
        let s = pcm.sw_params_current().map_err(err)?;
        s.set_start_threshold(period_size).map_err(err)?;
        s.set_avail_min(period_size).map_err(err)?;
        pcm.sw_params(&s).map_err(err)?;
        Ok((container, native, can_pause))
    }

    fn open_as(&mut self, fmt: PcmFormat, dsd: bool) -> Result<()> {
        self.close();
        let pcm = alsa::PCM::new(&self.device.name, alsa::Direction::Playback, false)
            .map_err(|e| self.err(e))?;
        let (container, native, can_pause) = self.configure(&pcm, fmt, dsd)?;
        self.pcm = Some(pcm);
        self.fmt = Some(fmt);
        self.container = container;
        self.dsd = native;
        self.can_pause = can_pause;
        Ok(())
    }
}

impl AudioSink for AlsaSink {
    fn device(&self) -> &DeviceInfo {
        &self.device
    }
    fn opened_format(&self) -> Option<PcmFormat> {
        self.fmt
    }
    fn opened_container(&self) -> Option<Container> {
        self.container
    }
    fn opened_dsd(&self) -> Option<NativeFormat> {
        self.dsd
    }

    fn open(&mut self, fmt: PcmFormat) -> Result<()> {
        self.open_as(fmt, false)
    }

    fn open_dsd(&mut self, fmt: PcmFormat) -> Result<()> {
        self.open_as(fmt, true)
    }

    fn write_i32(&mut self, samples: &[i32]) -> Result<()> {
        let (Some(pcm), Some(f)) = (&self.pcm, self.fmt) else {
            return Err(AudioError::UnsupportedSource("sink not open".into()));
        };
        self.bytes.clear();
        let sample_bytes = match (self.container, self.dsd) {
            (Some(c), _) => {
                append_container(&mut self.bytes, samples, c, f.bits);
                c.bytes_per_sample()
            }
            (None, Some(d)) => {
                native::append(&mut self.bytes, samples, f.channels as usize, d);
                d.bytes()
            }
            (None, None) => return Err(AudioError::UnsupportedSource("sink not open".into())),
        };
        let io = pcm.io_bytes();
        let frame_bytes = sample_bytes * f.channels as usize;
        let mut off = 0usize;
        let mut recoveries = 0;
        while off < self.bytes.len() {
            match io.writei(&self.bytes[off..]) {
                Ok(0) => std::thread::sleep(std::time::Duration::from_millis(2)),
                Ok(frames) => {
                    off += frames * frame_bytes;
                    recoveries = 0;
                }
                // Underrun / suspend / would-block are recoverable; give up if
                // recovery keeps failing rather than spinning forever.
                Err(e) if matches!(e.errno(), EPIPE | ESTRPIPE | EAGAIN) && recoveries < 8 => {
                    recoveries += 1;
                    if e.errno() != EAGAIN {
                        pcm.recover(e.errno(), true).map_err(|e| self.err(e))?;
                    }
                }
                Err(e) => return Err(self.err(e)),
            }
        }
        Ok(())
    }

    fn drain(&mut self) -> Result<()> {
        if let Some(pcm) = &self.pcm {
            pcm.drain().map_err(|e| self.err(e))?;
        }
        Ok(())
    }

    fn close(&mut self) {
        self.pcm = None;
        self.fmt = None;
        self.container = None;
        self.dsd = None;
        self.can_pause = false;
        self.dropped = 0;
    }

    fn pause(&mut self) -> Result<()> {
        use alsa::pcm::State;
        let Some(pcm) = &self.pcm else { return Ok(()) };
        if pcm.state() != State::Running {
            // Prepared (not started yet) cannot underrun; nothing to do.
            return Ok(());
        }
        // Hardware pause keeps the buffer; otherwise drop it (a few hundred
        // ms are lost) so the device stops cleanly instead of underrunning.
        if self.can_pause && pcm.pause(true).is_ok() {
            return Ok(());
        }
        let queued = pcm.delay().map_or(0, |d| d.max(0) as u64);
        pcm.drop().map_err(|e| self.err(e))?;
        self.dropped = queued / self.per_frame();
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        use alsa::pcm::State;
        let Some(pcm) = &self.pcm else { return Ok(()) };
        match pcm.state() {
            State::Paused => pcm.pause(false),
            State::Setup | State::XRun => pcm.prepare(),
            _ => Ok(()),
        }
        .map_err(|e| self.err(e))
    }

    fn discard(&mut self) -> Result<()> {
        if let Some(pcm) = &self.pcm {
            pcm.drop().map_err(|e| self.err(e))?;
            pcm.prepare().map_err(|e| self.err(e))?;
        }
        Ok(())
    }

    fn delay_frames(&self) -> u64 {
        self.pcm
            .as_ref()
            .and_then(|p| p.delay().ok())
            .map_or(0, |d| d.max(0) as u64)
            / self.per_frame()
    }

    fn take_dropped_frames(&mut self) -> u64 {
        std::mem::take(&mut self.dropped)
    }
}

// ---------------------------------------------------------------- file

/// `file:<path>[?formats=S32_LE,S24_3LE,DSD_U32_BE]`: the optional list
/// restricts the containers and DSD formats the sink accepts, emulating a
/// DAC's capabilities. Without it, it takes every container and DSD_U32_BE.
pub fn parse_file_spec(name: &str) -> (String, Vec<Container>, Vec<NativeFormat>) {
    let spec = name.strip_prefix("file:").unwrap_or(name);
    if let Some((path, list)) = spec.rsplit_once("?formats=") {
        let (mut pcm, mut dsd) = (Vec::new(), Vec::new());
        let known = list.split(',').all(|l| {
            if let Some(c) = Container::from_label(l) {
                pcm.push(c);
            } else if let Some(d) = NativeFormat::from_label(l) {
                dsd.push(d);
            } else {
                return false;
            }
            true
        });
        if known {
            return (path.to_string(), pcm, dsd);
        }
    }
    (
        spec.to_string(),
        Container::ALL.to_vec(),
        vec![NativeFormat::U32Be],
    )
}

/// Writes exactly the bytes that would be handed to ALSA for the negotiated
/// container, appended across tracks.
pub struct FileSink {
    device: DeviceInfo,
    path: String,
    supported: Vec<Container>,
    supported_dsd: Vec<NativeFormat>,
    fmt: Option<PcmFormat>,
    container: Option<Container>,
    dsd: Option<NativeFormat>,
    file: Option<std::io::BufWriter<std::fs::File>>,
    bytes: Vec<u8>,
}

impl FileSink {
    pub fn new(device: DeviceInfo) -> FileSink {
        let (path, supported, supported_dsd) = parse_file_spec(&device.name);
        FileSink {
            device,
            path,
            supported,
            supported_dsd,
            fmt: None,
            container: None,
            dsd: None,
            file: None,
            bytes: Vec::new(),
        }
    }
}

impl FileSink {
    fn open_file(&mut self) -> Result<()> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(AudioError::Io)?;
        self.file = Some(std::io::BufWriter::new(file));
        Ok(())
    }
}

impl AudioSink for FileSink {
    fn device(&self) -> &DeviceInfo {
        &self.device
    }
    fn opened_format(&self) -> Option<PcmFormat> {
        self.fmt
    }
    fn opened_container(&self) -> Option<Container> {
        self.container
    }
    fn opened_dsd(&self) -> Option<NativeFormat> {
        self.dsd
    }
    fn open(&mut self, fmt: PcmFormat) -> Result<()> {
        self.close();
        let container = negotiate_or_refuse(&self.device, fmt, &self.supported)?;
        self.open_file()?;
        self.container = Some(container);
        self.fmt = Some(fmt);
        Ok(())
    }
    fn open_dsd(&mut self, fmt: PcmFormat) -> Result<()> {
        self.close();
        let d = NativeFormat::ALL
            .into_iter()
            .find(|d| self.supported_dsd.contains(d))
            .ok_or_else(|| refuse(&self.device, "native DSD (no DSD format)".into()))?;
        self.open_file()?;
        self.dsd = Some(d);
        self.fmt = Some(fmt);
        Ok(())
    }
    fn write_i32(&mut self, samples: &[i32]) -> Result<()> {
        let (Some(file), Some(f)) = (&mut self.file, self.fmt) else {
            return Err(AudioError::UnsupportedSource("sink not open".into()));
        };
        self.bytes.clear();
        match (self.container, self.dsd) {
            (Some(c), _) => append_container(&mut self.bytes, samples, c, f.bits),
            (None, Some(d)) => native::append(&mut self.bytes, samples, f.channels as usize, d),
            (None, None) => return Err(AudioError::UnsupportedSource("sink not open".into())),
        }
        use std::io::Write;
        file.write_all(&self.bytes).map_err(AudioError::Io)
    }
    fn drain(&mut self) -> Result<()> {
        if let Some(f) = &mut self.file {
            use std::io::Write;
            f.flush().map_err(AudioError::Io)?;
        }
        Ok(())
    }
    fn close(&mut self) {
        if let Some(mut f) = self.file.take() {
            use std::io::Write;
            let _ = f.flush();
        }
        self.fmt = None;
        self.container = None;
        self.dsd = None;
    }
    fn pause(&mut self) -> Result<()> {
        // Make everything written so far observable while paused.
        self.drain()
    }
}

// ---------------------------------------------------------------- null

pub struct NullSink {
    device: DeviceInfo,
    fmt: Option<PcmFormat>,
    container: Option<Container>,
    dsd: Option<NativeFormat>,
    frames: u64,
}

impl NullSink {
    pub fn new(device: DeviceInfo) -> NullSink {
        NullSink {
            device,
            fmt: None,
            container: None,
            dsd: None,
            frames: 0,
        }
    }
    pub fn frames_written(&self) -> u64 {
        self.frames
    }
}

impl AudioSink for NullSink {
    fn device(&self) -> &DeviceInfo {
        &self.device
    }
    fn opened_format(&self) -> Option<PcmFormat> {
        self.fmt
    }
    fn opened_container(&self) -> Option<Container> {
        self.container
    }
    fn opened_dsd(&self) -> Option<NativeFormat> {
        self.dsd
    }
    fn open(&mut self, fmt: PcmFormat) -> Result<()> {
        self.container = Some(negotiate_or_refuse(&self.device, fmt, &Container::ALL)?);
        self.dsd = None;
        self.fmt = Some(fmt);
        self.frames = 0;
        Ok(())
    }
    fn open_dsd(&mut self, fmt: PcmFormat) -> Result<()> {
        self.container = None;
        self.dsd = Some(NativeFormat::U32Be);
        self.fmt = Some(fmt);
        self.frames = 0;
        Ok(())
    }
    fn write_i32(&mut self, samples: &[i32]) -> Result<()> {
        let Some(f) = self.fmt else {
            return Err(AudioError::UnsupportedSource("sink not open".into()));
        };
        self.frames += (samples.len() / f.channels.max(1) as usize) as u64;
        Ok(())
    }
    fn drain(&mut self) -> Result<()> {
        Ok(())
    }
    fn close(&mut self) {
        self.fmt = None;
        self.container = None;
        self.dsd = None;
    }
}

/// Sink selected by device string (`null`, `file:<path>`, else ALSA).
pub fn device_info(name: &str) -> DeviceInfo {
    DeviceInfo {
        name: name.into(),
        description: "user selected".into(),
        kind: classify(name),
        card_name: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Container::*;

    #[test]
    fn file_spec_parsing() {
        assert_eq!(
            parse_file_spec("file:/tmp/a.raw"),
            (
                "/tmp/a.raw".to_string(),
                Container::ALL.to_vec(),
                vec![NativeFormat::U32Be]
            )
        );
        assert_eq!(
            parse_file_spec("file:/tmp/a.raw?formats=S32_LE,S24_3LE"),
            ("/tmp/a.raw".to_string(), vec![S32, S24_3], vec![])
        );
        assert_eq!(
            parse_file_spec("file:/tmp/a.raw?formats=DSD_U16_LE"),
            ("/tmp/a.raw".to_string(), vec![], vec![NativeFormat::U16Le])
        );
        // Unknown labels: the whole thing is a path.
        assert_eq!(
            parse_file_spec("file:/tmp/a?formats=FLOAT").0,
            "/tmp/a?formats=FLOAT"
        );
    }

    #[test]
    fn file_sink_refuses_what_it_cannot_carry() {
        let mut s = FileSink::new(device_info("file:/nonexistent/x?formats=S16_LE"));
        let fmt = PcmFormat {
            sample_rate: 96000,
            channels: 2,
            bits: 24,
        };
        assert!(matches!(s.open(fmt), Err(AudioError::FormatRefused { .. })));
    }
}
