//! A UPnP MediaRenderer on the network as an output: the queue stays the
//! player's; the renderer is handed the current (and next) item to fetch
//! over HTTP, and its state is reported back as engine events.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use ricercar_audio::player::{ChainInfo, EndReason, EngineCommand, EngineEvent, TransportStatus};
use ricercar_audio::{DeviceKind, External, PcmFormat, PlayerHandle};
use ricercar_core::{Controller, QueueItem, Repeat, TrackInfo};

use crate::control::{self, SoapError};
use crate::didl;
use crate::disco::{AV_TRANSPORT, CONNECTION_MANAGER, Device, RENDERING_CONTROL, Service};
use crate::gena::{Listener, Subscription};
use crate::media;

/// How often the renderer is asked where it is.
const POLL: Duration = Duration::from_secs(1);
/// How long a renderer may take to ask for a library file.
const FETCH_TIMEOUT: Duration = Duration::from_secs(8);
/// How long a renderer may stay silent while it plays.
const LOST_AFTER: Duration = Duration::from_secs(20);
/// Stopped with more than this left to play: someone stopped it.
const END_MARGIN_MS: u64 = 10_000;
/// Longest wait between `Play` and the first sound.
const START_TIMEOUT: Duration = Duration::from_secs(20);

/// What a renderer needs from our HTTP server: its port, and the set of
/// addresses allowed to fetch library files while the media server is off.
#[derive(Clone)]
pub struct Serve {
    pub port: u16,
    pub targets: Arc<Mutex<HashSet<IpAddr>>>,
    /// Set once a library file has been asked for.
    pub reached: Arc<AtomicBool>,
}

/// A connected renderer: the output handle for the controller, and the
/// volume it reported (`None`: it has no volume control we can use).
pub struct Remote {
    pub handle: PlayerHandle,
    pub volume: Option<(u32, bool)>,
}

/// Whether a renderer's sink list (`protocol:network:mime:additional`)
/// takes `mime`. An empty list is a renderer that did not say: accepted.
pub fn sink_accepts(sink: &[String], mime: &str) -> bool {
    const GROUPS: [&[&str]; 5] = [
        &["audio/flac", "audio/x-flac"],
        &["audio/wav", "audio/x-wav", "audio/wave", "audio/vnd.wave"],
        &["audio/aiff", "audio/x-aiff"],
        &["audio/mpeg", "audio/mp3", "audio/mpeg3"],
        &["audio/mp4", "audio/x-m4a", "audio/m4a"],
    ];
    if sink.is_empty() || mime == "audio/*" {
        return true;
    }
    let mime = mime.to_ascii_lowercase();
    let same = |a: &str, b: &str| a == b || GROUPS.iter().any(|g| g.contains(&a) && g.contains(&b));
    sink.iter().any(|p| {
        let mut f = p.split(':');
        let (proto, ct) = (f.next().unwrap_or(""), f.nth(1).unwrap_or(""));
        let ct = ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        proto.eq_ignore_ascii_case("http-get") && (ct == "*" || ct == "*/*" || same(&ct, &mime))
    })
}

/// `H:MM:SS` for a position (REL_TIME).
fn hms(ms: u64) -> String {
    let s = ms / 1000;
    format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}

/// The local address the renderer at `host` reaches us on.
fn local_ip_for(bind: Option<Ipv4Addr>, host: &str) -> Option<Ipv4Addr> {
    let s = UdpSocket::bind((bind.unwrap_or(Ipv4Addr::UNSPECIFIED), 0)).ok()?;
    s.connect((host, 9)).ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(ip) => Some(ip),
        _ => None,
    }
}

/// What is sent to the renderer for an item.
struct Plan {
    /// Served by us, not by a server on the network.
    library: bool,
    url: String,
    didl: String,
    format: Option<PcmFormat>,
}

struct Cur {
    uri: String,
    plan: Plan,
    /// Set from `Play` until the renderer plays.
    starting: Option<Instant>,
    /// Consecutive polls that found the renderer stopped.
    stopped: u8,
    /// When it was handed over.
    since: Instant,
    /// Set while the renderer does not answer.
    silent: Option<Instant>,
    /// Last (position, duration) seen while it played.
    at: Option<(u64, u64)>,
}

impl Cur {
    fn new(uri: String, plan: Plan) -> Cur {
        Cur {
            uri,
            plan,
            starting: Some(Instant::now()),
            stopped: 0,
            since: Instant::now(),
            silent: None,
            at: None,
        }
    }

    /// The renderer stopped well before the end: its own remote did it.
    fn cut_short(&self) -> bool {
        self.at
            .is_some_and(|(pos, dur)| dur > 0 && pos + END_MARGIN_MS < dur)
    }
}

struct Armed {
    uri: String,
    plan: Plan,
}

struct Driver {
    name: String,
    avt: Service,
    rcs: Option<Service>,
    bind: Option<Ipv4Addr>,
    my_ip: Ipv4Addr,
    serve: Serve,
    ctl: Weak<Controller>,
    ext: External,
    sink: Vec<String>,
    cur: Option<Cur>,
    next: Option<Armed>,
    /// Why the track armed next cannot be played (reported at its turn).
    refused_next: Option<String>,
    /// `SetNextAVTransportURI` was refused: tracks are switched at the end.
    no_next: bool,
    status: TransportStatus,
    last_volume: Option<(u32, bool)>,
    next_poll: Instant,
}

/// Connect to `dev` and return the output driving it. The driver runs until
/// the handle is dropped.
pub fn connect(
    dev: &Device,
    ctl: &Arc<Controller>,
    serve: Serve,
    name: &str,
) -> Result<Remote, String> {
    let avt = dev
        .service(AV_TRANSPORT)
        .ok_or("this device has no AVTransport service")?
        .clone();
    let rcs = dev.service(RENDERING_CONTROL).cloned();
    let host = url::Url::parse(&avt.control)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .ok_or("bad control URL")?;
    let my_ip = local_ip_for(dev.via, &host).ok_or("no route to the renderer")?;
    if let Ok(ip) = host.parse::<IpAddr>() {
        serve.targets.lock().unwrap().insert(ip);
    }
    serve.reached.store(false, Ordering::Relaxed);
    let sink = dev
        .service(CONNECTION_MANAGER)
        .and_then(|cm| control::call(dev.via, cm, "GetProtocolInfo", &[]).ok())
        .map(|o| {
            control::out(&o, "Sink")
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let (handle, ext) = ricercar_audio::spawn_external(ChainInfo {
        device: name.to_string(),
        device_kind: DeviceKind::Network,
        format: None,
        container: None,
        volume: 100,
        bit_perfect: false,
        dsd: None,
    });
    let mut d = Driver {
        name: dev.name.clone(),
        avt,
        rcs,
        bind: dev.via,
        my_ip,
        serve,
        ctl: Arc::downgrade(ctl),
        ext,
        sink,
        cur: None,
        next: None,
        refused_next: None,
        no_next: false,
        status: TransportStatus::Stopped,
        last_volume: None,
        next_poll: Instant::now(),
    };
    let volume = d.read_volume();
    d.last_volume = volume;
    std::thread::Builder::new()
        .name("ricercar-upnp-out".into())
        .spawn(move || d.run())
        .map_err(|e| e.to_string())?;
    Ok(Remote { handle, volume })
}

impl Driver {
    fn call(
        &self,
        svc: &Service,
        action: &str,
        args: &[(&str, &str)],
    ) -> Result<Vec<(String, String)>, SoapError> {
        control::call(self.bind, svc, action, args)
    }

    fn avt(&self, action: &str, args: &[(&str, &str)]) -> Result<Vec<(String, String)>, SoapError> {
        let mut a = vec![("InstanceID", "0")];
        a.extend_from_slice(args);
        self.call(&self.avt, action, &a)
    }

    fn publish(&self, ev: EngineEvent) {
        self.ext.hub.publish(ev);
    }

    fn set_status(&mut self, s: TransportStatus) {
        if self.status != s {
            self.status = s;
            self.ext.state.lock().unwrap().status = s;
            self.publish(EngineEvent::Status { status: s });
        }
    }

    fn error(&self, message: String, uri: Option<String>) {
        self.publish(EngineEvent::Error {
            message,
            uri,
            http_status: None,
        });
    }

    /// (volume, muted) of the renderer; `None` without a usable control.
    fn read_volume(&self) -> Option<(u32, bool)> {
        let rcs = self.rcs.as_ref()?;
        let v = self
            .call(
                rcs,
                "GetVolume",
                &[("InstanceID", "0"), ("Channel", "Master")],
            )
            .ok()?;
        let vol: u32 = control::out(&v, "CurrentVolume").trim().parse().ok()?;
        let muted = self
            .call(
                rcs,
                "GetMute",
                &[("InstanceID", "0"), ("Channel", "Master")],
            )
            .map(|m| matches!(control::out(&m, "CurrentMute").trim(), "1" | "true"))
            .unwrap_or(false);
        Some((vol.min(100), muted))
    }

    /// The queue item the engine means by `uri`: the current one, or the one
    /// after it for a successor. Plugin items load from a resolved URL, so
    /// the URI alone does not find them.
    fn item_for(&self, uri: &str, successor: bool) -> Option<QueueItem> {
        let ctl = self.ctl.upgrade()?;
        let st = ctl.lock();
        if let Some(q) = st.queue.iter().find(|q| q.info.uri == uri) {
            return Some(q.clone());
        }
        let i = st.current?;
        let at = match (successor, st.repeat) {
            (false, _) | (true, Repeat::One) => Some(i),
            (true, Repeat::All) if i + 1 >= st.queue.len() => Some(0),
            (true, _) => Some(i + 1),
        };
        at.and_then(|i| st.queue.get(i).cloned())
    }

    /// The URL and metadata to hand the renderer for `uri`, or why it
    /// cannot play it.
    fn plan(&self, uri: &str, item: Option<QueueItem>) -> Result<Plan, String> {
        let ctl = self.ctl.upgrade().ok_or("player is gone")?;
        let mut info = item.map(|q| q.info).unwrap_or_default();
        if info.title.is_empty() {
            info = TrackInfo::from_uri(uri);
        }
        let base = format!("http://{}:{}", self.my_ip, self.serve.port);
        let library = ricercar_core::meta::uri_to_path(uri)
            .filter(|p| ctl.lib.has_path(&p.to_string_lossy()));
        let (url, mime, protocol, art) = if let Some(p) = &library {
            if self.serve.port == 0 {
                return Err("ricercar's file server is not running".into());
            }
            let path = p.to_string_lossy();
            let converted = ricercar_core::cue::split_key(&path).is_some()
                || ricercar_core::sacd::split_key(&path).is_some();
            let mime = if converted {
                "audio/wav"
            } else {
                crate::mime_for(&info)
            };
            let protocol = if converted {
                media::cue_protocol_info()
            } else {
                media::protocol_info(mime)
            };
            (
                media::media_url(&base, uri),
                mime,
                protocol,
                Some(media::track_art_url(&base, uri)),
            )
        } else if uri.starts_with("http://") || uri.starts_with("https://") {
            let mime = crate::mime_for(&info);
            let art = info
                .cover
                .clone()
                .filter(|c| c.starts_with("http://") || c.starts_with("https://"));
            (uri.to_string(), mime, media::protocol_info(mime), art)
        } else {
            return Err("only library files and network streams can be sent".into());
        };
        if !sink_accepts(&self.sink, mime) {
            return Err(format!("{} does not accept {mime}", self.name));
        }
        let didl = didl::ItemXml {
            id: "0",
            parent: "-1",
            info: &info,
            res_url: &url,
            protocol_info: &protocol,
            size: None,
            channels: None,
            bitrate: None,
            art_url: art.as_deref(),
        }
        .document();
        let format = match (info.sample_rate, info.bits) {
            (Some(sample_rate), Some(bits)) => Some(PcmFormat {
                sample_rate,
                channels: 2,
                bits,
            }),
            _ => None,
        };
        Ok(Plan {
            library: library.is_some(),
            url,
            didl,
            format,
        })
    }

    fn load(&mut self, uri: String) {
        let plan = match self.plan(&uri, self.item_for(&uri, false)) {
            Ok(p) => p,
            Err(m) => return self.error(m, Some(uri)),
        };
        if let Some(old) = self.cur.take() {
            self.publish(EngineEvent::TrackEnded {
                uri: old.uri,
                reason: EndReason::Replaced,
            });
        }
        self.next = None;
        let started = self
            .avt(
                "SetAVTransportURI",
                &[
                    ("CurrentURI", &plan.url),
                    ("CurrentURIMetaData", &plan.didl),
                ],
            )
            .and_then(|_| self.avt("Play", &[("Speed", "1")]));
        if let Err(e) = started {
            self.set_status(TransportStatus::Stopped);
            return self.error(format!("{}: {e}", self.name), Some(uri));
        }
        self.publish(EngineEvent::Buffering {
            uri: uri.clone(),
            waiting: true,
        });
        self.ext.state.lock().unwrap().track_uri = Some(uri.clone());
        self.cur = Some(Cur::new(uri, plan));
        self.next_poll = Instant::now() + Duration::from_millis(300);
    }

    fn enqueue(&mut self, uri: String) {
        // The queue changed: the renderer forgets the track handed over.
        if self.next.take().is_some() && !self.no_next {
            let _ = self.avt(
                "SetNextAVTransportURI",
                &[("NextURI", ""), ("NextURIMetaData", "")],
            );
        }
        self.refused_next = None;
        if uri.is_empty() || self.cur.is_none() {
            return;
        }
        let plan = match self.plan(&uri, self.item_for(&uri, true)) {
            Ok(p) => p,
            // Reported when the renderer gets there (`ended`).
            Err(m) => {
                self.refused_next = Some(m);
                return;
            }
        };
        if !self.no_next {
            let r = self.avt(
                "SetNextAVTransportURI",
                &[("NextURI", &plan.url), ("NextURIMetaData", &plan.didl)],
            );
            if let Err(e) = r {
                tracing::info!("{}: no gapless hand-over: {e}", self.name);
                self.no_next = true;
            }
        }
        self.next = Some(Armed { uri, plan });
    }

    fn stop(&mut self) {
        let _ = self.avt("Stop", &[]);
        if let Some(c) = self.cur.take() {
            self.publish(EngineEvent::TrackEnded {
                uri: c.uri,
                reason: EndReason::Stopped,
            });
        }
        self.next = None;
        self.ext.state.lock().unwrap().track_uri = None;
        self.set_status(TransportStatus::Stopped);
    }

    fn seek(&mut self, ms: u64) {
        let t = hms(ms);
        if self
            .avt("Seek", &[("Unit", "REL_TIME"), ("Target", &t)])
            .is_err()
            && let Err(e) = self.avt("Seek", &[("Unit", "ABS_TIME"), ("Target", &t)])
        {
            self.error(format!("{}: cannot seek: {e}", self.name), None);
        }
        self.next_poll = Instant::now() + Duration::from_millis(300);
    }

    fn set_volume(&mut self, percent: u32) {
        let Some(rcs) = &self.rcs else { return };
        let v = percent.to_string();
        let r = self.call(
            rcs,
            "SetVolume",
            &[
                ("InstanceID", "0"),
                ("Channel", "Master"),
                ("DesiredVolume", &v),
            ],
        );
        if r.is_err() {
            self.refused();
        }
    }

    fn set_mute(&mut self, muted: bool) {
        let Some(rcs) = &self.rcs else { return };
        let v = if muted { "1" } else { "0" };
        let r = self.call(
            rcs,
            "SetMute",
            &[
                ("InstanceID", "0"),
                ("Channel", "Master"),
                ("DesiredMute", v),
            ],
        );
        if r.is_err() {
            self.refused();
        }
    }

    /// The renderer does not take volume changes (fixed-level output).
    fn refused(&mut self) {
        self.rcs = None;
        if let Some(ctl) = self.ctl.upgrade() {
            ctl.set_output_volume(None);
        }
    }

    fn handle(&mut self, cmd: EngineCommand) {
        match cmd {
            EngineCommand::Load { uri, .. } => self.load(uri),
            EngineCommand::EnqueueNext { uri, .. } => self.enqueue(uri),
            EngineCommand::Pause => {
                if self.avt("Pause", &[]).is_ok() {
                    self.set_status(TransportStatus::Paused);
                }
            }
            EngineCommand::Resume => {
                if self.avt("Play", &[("Speed", "1")]).is_ok() {
                    self.set_status(TransportStatus::Playing);
                }
            }
            EngineCommand::Stop => self.stop(),
            EngineCommand::Seek { ms } => self.seek(ms),
            EngineCommand::SetVolume { percent } => self.set_volume(percent),
            EngineCommand::SetMute { muted } => self.set_mute(muted),
            // Gain and DSD output are the renderer's own business.
            EngineCommand::SetGain { .. } | EngineCommand::SetDsdMode { .. } => {}
        }
    }

    /// The renderer's own idea of where it is, from a poll.
    fn poll(&mut self) {
        if self.cur.is_none() {
            return;
        }
        let state = self
            .avt("GetTransportInfo", &[])
            .map(|o| control::out(&o, "CurrentTransportState").to_string());
        let pos = self.avt("GetPositionInfo", &[]).ok();
        let Ok(state) = state else {
            // Unreachable for a moment: wait, then give up on it.
            let silent = self
                .cur
                .as_mut()
                .map(|c| c.silent.get_or_insert_with(Instant::now));
            if silent.is_some_and(|t| t.elapsed() > LOST_AFTER) {
                self.error(format!("{} does not answer", self.name), None);
                self.stop();
            }
            return;
        };
        let playing = state == "PLAYING";
        let (rel, dur, track_uri) = match &pos {
            Some(p) => (
                didl::parse_duration(control::out(p, "RelTime")),
                didl::parse_duration(control::out(p, "TrackDuration")),
                control::out(p, "TrackURI").to_string(),
            ),
            None => (None, None, String::new()),
        };
        // The renderer moved on by itself to the track handed over as next.
        if let Some(n) = &self.next
            && !track_uri.is_empty()
            && track_uri == n.plan.url
            && self.cur.as_ref().is_some_and(|c| c.plan.url != track_uri)
        {
            let n = self.next.take().unwrap();
            if let Some(old) = self.cur.take() {
                self.publish(EngineEvent::TrackEnded {
                    uri: old.uri,
                    reason: EndReason::Finished,
                });
            }
            self.cur = Some(Cur::new(n.uri, n.plan));
        }
        let Some(cur) = self.cur.as_mut() else { return };
        cur.silent = None;
        // It may well say it plays a file it never got.
        if cur.plan.library
            && cur.since.elapsed() > FETCH_TIMEOUT
            && !self.serve.reached.load(Ordering::Relaxed)
        {
            let uri = cur.uri.clone();
            let m = format!(
                "{} cannot fetch files from ricercar: let TCP port {} through the firewall",
                self.name, self.serve.port
            );
            self.error(m, Some(uri));
            return self.stop();
        }
        if let Some(t) = cur.starting {
            if playing {
                cur.starting = None;
                let (uri, format) = (cur.uri.clone(), cur.plan.format);
                self.ext.state.lock().unwrap().track_uri = Some(uri.clone());
                self.set_status(TransportStatus::Playing);
                self.publish(EngineEvent::TrackStarted { uri, format });
            } else if t.elapsed() > START_TIMEOUT {
                let uri = cur.uri.clone();
                self.error(format!("{} did not start playing", self.name), Some(uri));
                self.stop();
            }
            return;
        }
        if let Some(ms) = rel.filter(|_| playing) {
            cur.at = Some((ms, dur.unwrap_or(0)));
        }
        match state.as_str() {
            "PLAYING" => {
                cur.stopped = 0;
                self.set_status(TransportStatus::Playing);
            }
            "PAUSED_PLAYBACK" => {
                cur.stopped = 0;
                self.set_status(TransportStatus::Paused);
            }
            "STOPPED" | "NO_MEDIA_PRESENT" => {
                cur.stopped += 1;
                // Stopped twice in a row: the track ended (a stop in the
                // middle of a gapless hand-over is not).
                if cur.stopped >= 2 {
                    if cur.cut_short() {
                        return self.stop();
                    }
                    return self.ended();
                }
                return;
            }
            _ => {}
        }
        if let Some(ms) = rel {
            self.ext.state.lock().unwrap().pos_ms = ms;
            self.publish(EngineEvent::Position {
                pos_ms: ms,
                dur_ms: dur.filter(|d| *d > 0),
            });
        }
    }

    /// The renderer stopped by itself: the track is over. The armed
    /// successor is loaded now (the renderer could not take it ahead);
    /// without one the queue is done.
    fn ended(&mut self) {
        let Some(old) = self.cur.take() else { return };
        self.publish(EngineEvent::TrackEnded {
            uri: old.uri,
            reason: EndReason::Finished,
        });
        match self.next.take() {
            Some(n) => self.load(n.uri),
            None => {
                if let Some(m) = self.refused_next.take() {
                    self.error(m, None);
                }
                self.ext.state.lock().unwrap().track_uri = None;
                self.set_status(TransportStatus::Stopped);
            }
        }
    }

    fn run(mut self) {
        let listener = Listener::start(self.my_ip).ok();
        let mut subs: Vec<Subscription> = Vec::new();
        if let Some(l) = &listener {
            for (svc, name) in [(Some(&self.avt), "avt"), (self.rcs.as_ref(), "rcs")] {
                if let Some(s) = svc {
                    subs.push(Subscription::new(
                        self.bind, &s.events, self.my_ip, l.port, name,
                    ));
                }
            }
        }
        loop {
            match self.ext.commands.recv_timeout(Duration::from_millis(200)) {
                Ok(cmd) => self.handle(cmd),
                Err(e) if e.is_timeout() => {}
                Err(_) => break,
            }
            for s in &mut subs {
                s.renew();
            }
            if let Some(l) = &listener {
                while let Ok((svc, name, value)) = l.rx.try_recv() {
                    self.on_event(&svc, &name, &value);
                }
            }
            if Instant::now() >= self.next_poll {
                self.next_poll = Instant::now() + POLL;
                self.poll();
            }
        }
        for s in &mut subs {
            s.cancel();
        }
        self.ext.close();
    }

    /// A change the renderer announced.
    fn on_event(&mut self, svc: &str, name: &str, value: &str) {
        match (svc, name) {
            // Look at the transport now rather than at the next tick.
            ("avt", "TransportState" | "CurrentTrackURI") => self.next_poll = Instant::now(),
            ("rcs", "Volume") => {
                if let Ok(v) = value.parse::<u32>() {
                    let muted = self.last_volume.is_some_and(|l| l.1);
                    self.sync_volume((v.min(100), muted));
                }
            }
            ("rcs", "Mute") => {
                let vol = self.last_volume.map_or(100, |l| l.0);
                self.sync_volume((vol, matches!(value, "1" | "true")));
            }
            _ => {}
        }
    }

    fn sync_volume(&mut self, v: (u32, bool)) {
        if self.last_volume == Some(v) {
            return;
        }
        self.last_volume = Some(v);
        if let Some(ctl) = self.ctl.upgrade() {
            ctl.set_volume_shown(v.0, v.1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sink(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn protocol_info_matching() {
        let naim = sink(&[
            "http-get:*:audio/x-flac:*",
            "http-get:*:audio/L16;rate=44100;channels=2:*",
            "rtsp-rtp-udp:*:audio/mpeg:*",
        ]);
        // Aliases of one format match.
        assert!(sink_accepts(&naim, "audio/flac"));
        // Only over http-get.
        assert!(!sink_accepts(&naim, "audio/mpeg"));
        assert!(!sink_accepts(&naim, "audio/x-dsf"));
        assert!(sink_accepts(&sink(&["http-get:*:*:*"]), "audio/x-dsf"));
        // A renderer that did not list anything, or a stream of unknown type.
        assert!(sink_accepts(&[], "audio/x-dsf"));
        assert!(sink_accepts(&naim, "audio/*"));
    }

    /// What the fake renderer was asked and answers.
    #[derive(Default)]
    struct Fake {
        log: Vec<String>,
        state: String,
        uri: String,
        next: String,
        pos: String,
        volume: u32,
        refuse_next: bool,
        refuse_volume: bool,
    }

    /// A MediaRenderer on loopback: AVTransport, RenderingControl and
    /// ConnectionManager on one control URL each, speaking just enough.
    fn fake_renderer() -> (Device, Arc<Mutex<Fake>>) {
        use std::net::TcpListener;
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let fake = Arc::new(Mutex::new(Fake {
            state: "STOPPED".into(),
            pos: "0:00:00".into(),
            volume: 55,
            ..Default::default()
        }));
        let f = fake.clone();
        std::thread::spawn(move || {
            for conn in l.incoming() {
                let Ok(mut s) = conn else { return };
                let Some(req) = crate::http::read_request(&mut s) else {
                    continue;
                };
                if req.method != "POST" {
                    crate::http::write_response(&mut s, 200, "text/plain", b"");
                    continue;
                }
                let (action, args) = crate::soap::parse(&req.body).unwrap();
                let a = crate::soap::Args(args);
                let mut f = f.lock().unwrap();
                let mut out: Vec<(&str, String)> = Vec::new();
                let mut err = None;
                match action.as_str() {
                    "SetAVTransportURI" => {
                        f.log.push(format!(
                            "uri {} | {}",
                            a.get("CurrentURI"),
                            a.get("CurrentURIMetaData")
                        ));
                        f.uri = a.get("CurrentURI").to_string();
                    }
                    "SetNextAVTransportURI" if f.refuse_next => err = Some(401),
                    "SetNextAVTransportURI" => {
                        f.log.push(format!("next {}", a.get("NextURI")));
                        f.next = a.get("NextURI").to_string();
                    }
                    "Play" => f.state = "PLAYING".into(),
                    "Pause" => f.state = "PAUSED_PLAYBACK".into(),
                    "Stop" => f.state = "STOPPED".into(),
                    "Seek" => f
                        .log
                        .push(format!("seek {} {}", a.get("Unit"), a.get("Target"))),
                    "GetTransportInfo" => out.push(("CurrentTransportState", f.state.clone())),
                    "GetPositionInfo" => {
                        out.push(("RelTime", f.pos.clone()));
                        out.push(("TrackDuration", "0:03:00".into()));
                        out.push(("TrackURI", f.uri.clone()));
                    }
                    "GetProtocolInfo" => out.push((
                        "Sink",
                        "http-get:*:audio/flac:*,http-get:*:audio/wav:*".into(),
                    )),
                    "GetVolume" => out.push(("CurrentVolume", f.volume.to_string())),
                    "GetMute" => out.push(("CurrentMute", "0".into())),
                    "SetVolume" if f.refuse_volume => err = Some(701),
                    "SetVolume" => f.volume = a.get("DesiredVolume").parse().unwrap(),
                    _ => err = Some(401),
                }
                let body = match err {
                    Some(c) => crate::soap::fault(c, "no"),
                    None => {
                        let o: Vec<(&str, &str)> =
                            out.iter().map(|(k, v)| (*k, v.as_str())).collect();
                        crate::soap::response_body(&action, "urn:x", &o)
                    }
                };
                let status = if err.is_some() { 500 } else { 200 };
                crate::http::write_response(&mut s, status, "text/xml", body.as_bytes());
            }
        });
        let svc = |kind: &str, path: &str| Service {
            kind: format!("urn:schemas-upnp-org:service:{kind}:1"),
            control: format!("http://{addr}/{path}"),
            events: String::new(),
        };
        let dev = Device {
            udn: "fake".into(),
            name: "Fake Streamer".into(),
            kind: crate::disco::MEDIA_RENDERER.into(),
            manufacturer: String::new(),
            model: String::new(),
            location: format!("http://{addr}/d.xml"),
            services: vec![
                svc("AVTransport", "avt"),
                svc("RenderingControl", "rcs"),
                svc("ConnectionManager", "cms"),
            ],
            via: Some(Ipv4Addr::LOCALHOST),
        };
        (dev, fake)
    }

    fn wait(what: &str, mut ok: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !ok() {
            assert!(Instant::now() < end, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn track(n: u32, ext: &str) -> TrackInfo {
        TrackInfo {
            uri: format!("http://media.example/{n}.{ext}"),
            title: format!("Track {n}"),
            artist: Some("Band".into()),
            duration_ms: 180_000,
            sample_rate: Some(96_000),
            bits: Some(24),
            ..Default::default()
        }
    }

    #[test]
    fn plays_the_queue_on_a_renderer() {
        use ricercar_core::{Library, PlayContext};
        let (dev, fake) = fake_renderer();
        let ctl = Arc::new(Controller::new(
            Arc::new(Library::in_memory().unwrap()),
            "null",
        ));
        let serve = Serve {
            port: 0,
            targets: Default::default(),
            reached: Default::default(),
        };
        let remote = connect(&dev, &ctl, serve, "upnp:fake").unwrap();
        // It reported its own volume.
        assert_eq!(remote.volume, Some((55, false)));
        ctl.set_device_with("upnp:fake", remote.handle, remote.volume);
        // The controller listens to the new output from its next look.
        std::thread::sleep(Duration::from_millis(800));
        assert_eq!(ctl.lock().volume, 55);
        assert!(!ctl.volume_fixed());

        ctl.play_tracks(
            vec![track(1, "flac"), track(2, "flac"), track(3, "flac")],
            0,
            PlayContext::None,
        );
        wait("first track playing", || {
            ctl.lock().status == TransportStatus::Playing
        });
        {
            let f = fake.lock().unwrap();
            let sent = f.log.iter().find(|l| l.starts_with("uri ")).unwrap();
            assert!(sent.contains("http://media.example/1.flac"));
            // The metadata travels with it, original file described.
            assert!(
                sent.contains("&lt;dc:title&gt;Track 1&lt;/dc:title&gt;")
                    || sent.contains("<dc:title>Track 1</dc:title>")
            );
            assert!(sent.contains("audio/flac") && sent.contains("sampleFrequency=\"96000\""));
        }
        // The next track is handed over ahead, for a gapless change.
        wait("hand-over armed", || {
            fake.lock().unwrap().next == "http://media.example/2.flac"
        });
        // The renderer moves on by itself: the queue follows.
        fake.lock().unwrap().uri = "http://media.example/2.flac".into();
        wait("second track current", || ctl.lock().current == Some(1));

        // Position comes back.
        fake.lock().unwrap().pos = "0:01:07".into();
        wait("position", || ctl.lock().pos_ms == 67_000);

        // Transport and seek reach it.
        ctl.pause();
        wait("paused", || fake.lock().unwrap().state == "PAUSED_PLAYBACK");
        ctl.resume();
        ctl.seek_ms(42_000);
        wait("seek", || {
            fake.lock()
                .unwrap()
                .log
                .contains(&"seek REL_TIME 0:00:42".to_string())
        });

        // Volume goes to the renderer, not into our own processing.
        ctl.set_volume(30);
        wait("volume", || fake.lock().unwrap().volume == 30);

        // A track taken out of the queue is taken back from the renderer.
        wait("third track armed", || {
            fake.lock().unwrap().next == "http://media.example/3.flac"
        });
        let last = ctl.lock().queue[2].id;
        ctl.remove_ids(&[last]);
        wait("hand-over cancelled", || {
            fake.lock().unwrap().next.is_empty()
        });

        // Stopped on the device in the middle of a track: not its end.
        wait("position seen", || ctl.lock().pos_ms == 67_000);
        fake.lock().unwrap().state = "STOPPED".into();
        wait("stopped", || ctl.lock().status == TransportStatus::Stopped);
        assert_eq!(ctl.lock().current, Some(1));

        // Back on a sound card, its own volume comes back.
        ctl.set_device("null");
        assert_eq!(ctl.lock().volume, 100);
    }

    #[test]
    fn a_renderer_that_refuses_volume_and_gapless_still_plays() {
        use ricercar_core::{Library, PlayContext};
        let (dev, fake) = fake_renderer();
        {
            let mut f = fake.lock().unwrap();
            f.refuse_next = true;
            f.refuse_volume = true;
        }
        let ctl = Arc::new(Controller::new(
            Arc::new(Library::in_memory().unwrap()),
            "null",
        ));
        let remote = connect(
            &dev,
            &ctl,
            Serve {
                port: 0,
                targets: Default::default(),
                reached: Default::default(),
            },
            "upnp:fake",
        )
        .unwrap();
        ctl.set_device_with("upnp:fake", remote.handle, remote.volume);
        // The controller listens to the new output from its next look.
        std::thread::sleep(Duration::from_millis(800));
        ctl.play_tracks(
            vec![track(1, "flac"), track(2, "flac")],
            0,
            PlayContext::None,
        );
        wait("playing", || ctl.lock().status == TransportStatus::Playing);
        // The volume request is refused: the slider goes away.
        ctl.set_volume(20);
        wait("volume held", || ctl.volume_fixed());
        // The renderer cannot take the next track ahead: when it stops at
        // the end of the first, the second is sent.
        wait("next armed locally", || ctl.lock().current == Some(0));
        fake.lock().unwrap().pos = "0:02:59".into();
        std::thread::sleep(Duration::from_millis(1500));
        fake.lock().unwrap().state = "STOPPED".into();
        wait("second track loaded", || {
            ctl.lock().current == Some(1)
                && fake
                    .lock()
                    .unwrap()
                    .log
                    .iter()
                    .any(|l| l.starts_with("uri http://media.example/2.flac"))
        });
        wait("second track playing", || {
            ctl.lock().status == TransportStatus::Playing
        });
        ctl.stop();
    }

    #[test]
    fn a_format_the_renderer_does_not_list_is_refused() {
        use ricercar_core::{CtlEvent, Library, PlayContext};
        let (dev, fake) = fake_renderer();
        let ctl = Arc::new(Controller::new(
            Arc::new(Library::in_memory().unwrap()),
            "null",
        ));
        let events = ctl.subscribe();
        let remote = connect(
            &dev,
            &ctl,
            Serve {
                port: 0,
                targets: Default::default(),
                reached: Default::default(),
            },
            "upnp:fake",
        )
        .unwrap();
        ctl.set_device_with("upnp:fake", remote.handle, remote.volume);
        // The controller listens to the new output from its next look.
        std::thread::sleep(Duration::from_millis(800));
        ctl.play_tracks(vec![track(1, "dsf")], 0, PlayContext::None);
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            match events.recv_timeout(Duration::from_millis(200)) {
                Ok(CtlEvent::Error(m)) => {
                    assert!(
                        m.contains("Fake Streamer does not accept audio/x-dsf"),
                        "{m}"
                    );
                    break;
                }
                _ => assert!(Instant::now() < end, "no refusal reported"),
            }
        }
        // Nothing was sent: never a conversion.
        assert!(fake.lock().unwrap().log.is_empty());
    }

    #[test]
    fn positions() {
        assert_eq!(hms(0), "0:00:00");
        assert_eq!(hms(3_725_900), "1:02:05");
    }
}
