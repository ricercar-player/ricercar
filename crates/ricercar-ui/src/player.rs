//! Player bar, now-playing view, queue, lyrics and the periodic sync with
//! the controller.

use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use ricercar_audio::dsd::DsdMode;
use ricercar_audio::{DeviceKind, TransportStatus};
use ricercar_core::{CtlEvent, CtlState, Origin, PlayContext, Repeat, TrackInfo, TrackSort};
use ricercar_online::lyrics::{LyricLine as Line, LyricsSource};
use slint::{ModelRc, VecModel};

use crate::app::{LARGE, THUMB, Ui, post, with_ui};
use crate::images::{Lookup, Source};
use crate::text::{khz, long_duration, mmss, quality, t, tf};
use crate::{BufferedPart, ChainHop, LyricLine, Page, QueueRow};

/// A wait shorter than this shows no loading state.
const LOADING_SHOWN_AFTER: Duration = Duration::from_millis(300);
/// Lines turn current this much early, so the scroll lands on time.
const LINE_LEAD_MS: u64 = 250;
/// Words light up this much early: half a tick, so on time on average.
const WORD_LEAD_MS: u64 = 60;

#[derive(Default)]
pub struct PlayerView {
    /// Queue item id of the track shown in the bar.
    now_id: Option<u64>,
    now_title: Option<String>,
    /// Lyrics as found.
    found_lyrics: Vec<Line>,
    /// Lyrics as shown: the found ones, with estimated words when the
    /// setting is on.
    lyrics: Vec<Line>,
    synced: bool,
    /// The word estimate setting `lyrics` was built with.
    estimated: bool,
    lyric_index: i32,
    /// Word being sung in the current line, -1 when none (or no words).
    lyric_word: i32,
    chain_sig: String,
    lib_rev_seen: u64,
    plays_rev_seen: u64,
    lib_rev_changed_at: Option<Instant>,
    last_reload: Option<Instant>,
    was_scanning: bool,
    notif_id: u32,
    /// What the last notification showed (path or title, live title):
    /// now-playing refreshes of the same track do not notify again.
    notified: Option<(String, Option<String>)>,
    events: Option<std::sync::mpsc::Receiver<CtlEvent>>,
    /// Since when the track is awaited (URL, then data), while it is.
    loading_since: Option<Instant>,
    buffered: Vec<(f32, f32)>,
}

/// Start of the current wait: kept while waiting, reset once it is over.
fn wait_start(waiting: bool, since: Option<Instant>, now: Instant) -> Option<Instant> {
    waiting.then(|| since.unwrap_or(now))
}

fn loading_shown(since: Option<Instant>, now: Instant) -> bool {
    since.is_some_and(|t| now.duration_since(t) >= LOADING_SHOWN_AFTER)
}

fn cover_source(info: &TrackInfo) -> Option<(String, Source)> {
    let hint = info.cover.clone()?;
    if hint.starts_with("http://") || hint.starts_with("https://") {
        return Some((hint.clone(), Source::Url(hint)));
    }
    let key = info.album_id.clone().unwrap_or_else(|| format!("p:{hint}"));
    Some((
        key.clone(),
        Source::Track {
            key,
            path: hint.into(),
        },
    ))
}

pub fn wire(ui: &Rc<Ui>) {
    let app = ui.app();
    app.on_play_pause(|| with_ui(|ui| ui.ctx.ctl.toggle()));
    app.on_next(|| with_ui(|ui| ui.ctx.ctl.next()));
    app.on_prev(|| with_ui(|ui| ui.ctx.ctl.prev()));
    app.on_seek(|ms| {
        with_ui(|ui| {
            ui.ctx.ctl.seek_ms(ms.max(0) as u64);
            ui.app().set_pos_ms(ms.max(0));
        })
    });
    app.on_set_volume(|v| {
        with_ui(|ui| {
            // Fixed volume: the controller ignores it; keep showing 100 %.
            if ui.ctx.ctl.volume_fixed() {
                return;
            }
            let pct = (v.clamp(0.0, 1.0) * 100.0).round() as u32;
            ui.ctx.ctl.set_volume(pct);
            if ui.ctx.ctl.lock().muted && pct > 0 {
                ui.ctx.ctl.set_muted(false);
            }
            ui.app().set_volume(pct as f32 / 100.0);
        })
    });
    app.on_toggle_mute(|| {
        with_ui(|ui| {
            let m = ui.ctx.ctl.lock().muted;
            ui.ctx.ctl.set_muted(!m);
        })
    });
    app.on_toggle_shuffle(|| {
        with_ui(|ui| {
            let s = ui.ctx.ctl.lock().shuffle;
            ui.ctx.ctl.set_shuffle(!s);
        })
    });
    app.on_cycle_repeat(|| {
        with_ui(|ui| {
            let r = ui.ctx.ctl.lock().repeat;
            ui.ctx.ctl.set_repeat(r.cycle());
        })
    });
    app.on_toggle_fav(|| {
        with_ui(|ui| {
            let path = ui.st.borrow().now_path.clone();
            // Plugin tracks: their favourite on the service, when known.
            let uri = ui.ctx.ctl.lock().current_uri();
            if path.is_none()
                && let Some(uri) = uri.filter(|u| ricercar_core::plugin::is_plugin_uri(u))
            {
                crate::plugin_favs::toggle_now(ui, &uri);
                return;
            }
            if let Some(p) = path {
                let fav = !ui.ctx.lib.is_favorite(&p);
                ui.ctx.lib.set_favorite(&p, fav);
                ui.app().set_fav(fav);
                ui.toast(
                    if fav {
                        t("Added to favorites")
                    } else {
                        t("Removed from favorites")
                    },
                    false,
                );
            }
        })
    });
    app.on_go_to_album(|| {
        with_ui(|ui| {
            let id = ui.app().get_album_id();
            if !id.is_empty() {
                ui.navigate(Page::Album, &id, true);
                return;
            }
            let info = ui.ctx.ctl.lock().track();
            if let Some(info) = info {
                crate::plugin_menu::go_to_album(ui, &info);
            }
        })
    });
    app.on_go_to_artist(|| {
        with_ui(|ui| {
            let info = ui.ctx.ctl.lock().track();
            if let Some(i) = info {
                crate::plugin_menu::go_to_artist(ui, &i);
            }
        })
    });
    app.on_queue_play(|id| with_ui(|ui| ui.ctx.ctl.play_id(id as u64)));
    app.on_queue_remove(|id| with_ui(|ui| ui.ctx.ctl.remove_ids(&[id as u64])));
    app.on_queue_move(|from, to| {
        with_ui(|ui| {
            ui.ctx
                .ctl
                .move_item(from.max(0) as usize, to.max(0) as usize)
        })
    });
    app.on_queue_clear(|| with_ui(|ui| ui.ctx.ctl.clear_upcoming()));

    ui.player.borrow_mut().events = Some(ui.ctx.ctl.subscribe());
    ui.player.borrow_mut().lib_rev_seen = ui.ctx.lib.revision();
    ui.player.borrow_mut().plays_rev_seen = ui.ctx.lib.plays_revision();

    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(120),
        || with_ui(tick),
    );
    ui.timers.borrow_mut().push(timer);
    tick(ui);
    rebuild_queue(ui, &ui.ctx.ctl.lock().clone());
}

fn tick(ui: &Rc<Ui>) {
    let started = Instant::now();
    tick_inner(ui);
    crate::profile::add("player tick", started.elapsed());
}

fn tick_inner(ui: &Rc<Ui>) {
    let st = ui.ctx.ctl.lock().clone();
    let app = ui.app();

    // ---- controller events
    let events: Vec<CtlEvent> = {
        let pv = ui.player.borrow();
        pv.events
            .as_ref()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default()
    };
    let mut queue_changed = false;
    for ev in events {
        match ev {
            CtlEvent::QueueChanged => queue_changed = true,
            CtlEvent::Error(msg) => ui.toast(error_text(ui, &msg), true),
            CtlEvent::Played(_) if app.get_page() == Page::Home => {
                ui.st.borrow_mut().lib_rev = 0;
            }
            _ => {}
        }
    }

    // ---- transport
    let playing = st.status == TransportStatus::Playing;
    let tray_dirty = app.get_playing() != playing;
    app.set_playing(playing);
    app.set_pos_ms(st.pos_ms.min(i32::MAX as u64) as i32);
    app.set_dur_ms(st.dur_ms.min(i32::MAX as u64) as i32);
    app.set_volume(st.volume as f32 / 100.0);
    app.set_muted(st.muted);
    app.set_fixed_volume(st.fixed_volume);
    app.set_shuffle(st.shuffle);
    app.set_repeat(match st.repeat {
        Repeat::Off => 0,
        Repeat::All => 1,
        Repeat::One => 2,
    });
    app.set_can_next(st.has_next());
    app.set_queue_radio_pending(st.radio_pending);

    // ---- loading: the plugin URL, then the stream's data (also after a
    // seek or on underrun)
    let now = Instant::now();
    let (loading, buffered) = {
        let mut pv = ui.player.borrow_mut();
        let waiting = st.resolving.is_some() || st.buffering;
        pv.loading_since = wait_start(waiting, pv.loading_since, now);
        let buffered = (pv.buffered != st.buffered).then(|| {
            pv.buffered = st.buffered.clone();
            st.buffered
                .iter()
                .map(|&(start, end)| BufferedPart { start, end })
                .collect::<Vec<_>>()
        });
        (loading_shown(pv.loading_since, now), buffered)
    };
    if app.get_loading() != loading {
        app.set_loading(loading);
    }
    if let Some(parts) = buffered {
        app.set_buffered(ModelRc::new(VecModel::from(parts)));
    }

    let item = st.current_item().cloned();
    let now_id = item.as_ref().map(|q| q.id);
    let title_now = st.stream_title.clone();
    let changed = {
        let pv = ui.player.borrow();
        pv.now_id != now_id || pv.now_title != title_now
    };
    if changed {
        on_track_changed(ui, &st, item.as_ref().map(|q| &q.info));
        let mut pv = ui.player.borrow_mut();
        pv.now_id = now_id;
        pv.now_title = title_now;
    }
    update_chain(ui, &st);
    if tray_dirty || changed {
        crate::app::sync_tray(ui);
    }

    if queue_changed || st.queue_rev != ui.st.borrow().queue_rev || changed {
        rebuild_queue(ui, &st);
    }

    // ---- lyrics line
    let idx = {
        let pv = ui.player.borrow();
        if pv.synced {
            ricercar_online::lyrics::line_at(&pv.lyrics, st.pos_ms + LINE_LEAD_MS)
                .map(|i| i as i32)
                .unwrap_or(-1)
        } else {
            -1
        }
    };
    tracing::trace!(target: "lyrics", idx, pos = st.pos_ms, "lyric line");
    if idx != ui.player.borrow().lyric_index {
        let mut pv = ui.player.borrow_mut();
        pv.lyric_index = idx;
        if pv.lyric_word != -1 {
            pv.lyric_word = -1;
            app.set_lyric_sung(Default::default());
        }
        app.set_lyric_index(idx);
    }
    // ---- lyrics word (lines that time their words)
    {
        let mut pv = ui.player.borrow_mut();
        let line = usize::try_from(idx).ok().and_then(|i| pv.lyrics.get(i));
        let word = line
            .and_then(|l| ricercar_online::lyrics::word_at(&l.words, st.pos_ms + WORD_LEAD_MS))
            .map_or(-1, |w| w as i32);
        if word != pv.lyric_word {
            let sung = match (line, usize::try_from(word)) {
                (Some(l), Ok(w)) => l.sung(w).into(),
                _ => Default::default(),
            };
            app.set_lyric_sung(sung);
            pv.lyric_word = word;
        }
    }

    crate::extras::poll_network_status(ui);
    crate::extras::poll_discovery(ui);
    crate::plugins::poll(ui);

    // ---- library changes & scan progress
    let lib = &ui.ctx.lib;
    let scanning = lib.progress.running.load(Ordering::Relaxed);
    app.set_scanning(scanning);
    app.set_scan_done(lib.progress.done.load(Ordering::Relaxed) as i32);
    app.set_scan_total(lib.progress.total.load(Ordering::Relaxed) as i32);
    let rev = lib.revision();
    let reload = {
        let mut pv = ui.player.borrow_mut();
        let forced = ui.st.borrow().lib_rev == 0;
        if rev != pv.lib_rev_seen || forced {
            pv.lib_rev_seen = rev;
            pv.lib_rev_changed_at.get_or_insert(Instant::now());
            ui.st.borrow_mut().lib_rev = rev;
        }
        let settled = pv.lib_rev_changed_at.is_some_and(|t| {
            t.elapsed() > Duration::from_millis(if scanning { 3000 } else { 600 })
        });
        let scan_finished = pv.was_scanning && !scanning;
        pv.was_scanning = scanning;
        if settled || scan_finished {
            pv.lib_rev_changed_at = None;
            pv.last_reload = Some(Instant::now());
            true
        } else {
            false
        }
    };
    if reload {
        crate::views::refresh_stats(ui);
        crate::views::refresh_playlists(ui);
        // Pages that depend on the library; not while the user types a search.
        if app.get_page() != Page::Search && app.get_page() != Page::Settings {
            ui.reload_page();
        }
        if scanning || app.get_page() == Page::Settings {
            crate::extras::refresh_library_rows(ui);
        }
    }
    // A play counted: only the pages that show play counts or history.
    // Others, plugin pages above all, keep their place.
    let plays = lib.plays_revision();
    if std::mem::replace(&mut ui.player.borrow_mut().plays_rev_seen, plays) != plays
        && !reload
        && shows_plays(app.get_page(), app.get_track_sort())
    {
        ui.reload_page();
    }
}

/// Pages whose content depends on play counts and history.
fn shows_plays(page: Page, track_sort: i32) -> bool {
    match page {
        Page::Home | Page::Artist => true,
        Page::Tracks => crate::views::track_sort(track_sort) == TrackSort::MostPlayed,
        _ => false,
    }
}

/// A refused rate is told with what the DAC accepts, when known.
fn error_text(ui: &Ui, msg: &str) -> String {
    match crate::dac::refused_rate(msg) {
        Some(rate) => {
            let accepts = crate::extras::active_caps(ui)
                .map(|c| crate::dac::rates_summary(&c.rates))
                .filter(|s| !s.is_empty());
            crate::text::dac_refuses(rate, accepts.as_deref())
        }
        None => short_error(msg),
    }
}

fn short_error(msg: &str) -> String {
    let m = msg.rsplit(": ").next().unwrap_or(msg);
    let mut s = m.to_string();
    if s.len() > 140 {
        s.truncate(140);
        s.push('…');
    }
    s
}

fn on_track_changed(ui: &Rc<Ui>, st: &CtlState, info: Option<&TrackInfo>) {
    let app = ui.app();
    let Some(info) = info else {
        app.set_has_track(false);
        app.set_title("".into());
        app.set_artist("".into());
        app.set_album("".into());
        app.set_album_id("".into());
        app.set_cover(Default::default());
        app.set_cover_large(Default::default());
        app.set_backdrop(Default::default());
        ui.st.borrow_mut().cover_rgb = None;
        crate::extras::apply_cover_accent(ui);
        set_lyrics(ui, Vec::new(), false, t("Nothing is playing"), "");
        ui.st.borrow_mut().now_path = None;
        mark_playing(ui, None);
        return;
    };
    app.set_has_track(true);
    let live_title = st.stream_title.clone().filter(|_| info.live);
    match &live_title {
        Some(song) => {
            app.set_title(song.clone().into());
            app.set_artist(info.title.clone().into());
        }
        None => {
            app.set_title(info.title.clone().into());
            app.set_artist(
                info.artist
                    .clone()
                    .unwrap_or_else(|| crate::app::unknown_artist().into())
                    .into(),
            );
        }
    }
    app.set_album(info.album.clone().unwrap_or_default().into());
    app.set_album_id(
        info.path
            .as_ref()
            .and(info.album_id.clone())
            .unwrap_or_default()
            .into(),
    );
    app.set_live(info.live);
    let plugin = ui.ctx.ctl.plugin_name(&info.uri);
    app.set_origin(
        match (&st.origin, info.live, &plugin) {
            (_, true, _) => t("Internet radio").to_string(),
            (_, _, Some(name)) => name.clone(),
            (Origin::Remote, _, _) => t("UPnP").to_string(),
            _ => String::new(),
        }
        .into(),
    );
    let context = match &st.origin {
        Origin::Plugin(id) => ui
            .ctx
            .ctl
            .plugin_name(&format!("plugin://{id}/x"))
            .map(|n| format!("{} {n}", t("Playing from")))
            .unwrap_or_default(),
        _ => context_label(ui, &st.context),
    };
    app.set_context_label(context.into());
    let fav = match &info.path {
        Some(p) => ui.ctx.lib.is_favorite(p),
        None => crate::plugin_favs::known(&info.uri).unwrap_or(false),
    };
    app.set_fav(fav);

    let same_track = ui.st.borrow().now_path.as_deref() == info.path.as_deref()
        && info.path.is_some()
        && ui.player.borrow().now_id.is_some()
        && live_title.is_some();
    ui.st.borrow_mut().now_path = info.path.clone();
    // Rows are keyed by file path, or by `plugin://` URI for plugin tracks.
    let row_key = info
        .path
        .clone()
        .or_else(|| ricercar_core::plugin::is_plugin_uri(&info.uri).then(|| info.uri.clone()));
    mark_playing(ui, row_key.as_deref());

    // Covers: small one through the shared loader; large/backdrop/accent here.
    let src = cover_source(info);
    ui.st.borrow_mut().now_key = src.as_ref().map(|(k, _)| k.clone());
    match &src {
        Some((key, s)) => {
            let lookup = info
                .album
                .clone()
                .zip(info.artist.clone())
                .map(|(al, ar)| Lookup {
                    artist: info.album_artist.clone().unwrap_or(ar),
                    album: al,
                });
            app.set_cover(ui.cover(key, s.clone(), lookup, THUMB));
            if !same_track {
                app.set_cover_large(ui.loader.borrow().peek(key, LARGE).unwrap_or_default());
                let covers = ui.ctx.covers.clone();
                let s = s.clone();
                let key = key.clone();
                std::thread::spawn(move || {
                    let art = crate::images::now_art(&covers, &s);
                    post(move |ui| {
                        if ui.st.borrow().now_key.as_deref() != Some(key.as_str()) {
                            return;
                        }
                        let app = ui.app();
                        if let Some(b) = art.large {
                            app.set_cover_large(slint::Image::from_rgba8(b));
                        }
                        app.set_backdrop(
                            art.backdrop
                                .map(slint::Image::from_rgba8)
                                .unwrap_or_default(),
                        );
                        ui.st.borrow_mut().cover_rgb = art.accent;
                        crate::extras::apply_cover_accent(ui);
                    });
                });
            }
        }
        None => {
            app.set_cover(Default::default());
            app.set_cover_large(Default::default());
            app.set_backdrop(Default::default());
            ui.st.borrow_mut().cover_rgb = None;
            crate::extras::apply_cover_accent(ui);
        }
    }

    if !same_track {
        fetch_lyrics(ui, info, live_title.as_deref());
    }
    notify(ui, info, live_title.as_deref());
}

fn context_label(ui: &Ui, ctx: &PlayContext) -> String {
    let lib = &ui.ctx.lib;
    let what = match ctx {
        PlayContext::Album(id) => lib.album(id).map(|a| a.title),
        PlayContext::Artist(name) => Some(name.clone()),
        PlayContext::Playlist(id) => lib.playlist(*id).map(|p| p.name),
        PlayContext::Radio => Some(t("Internet radio").into()),
        PlayContext::Mix => Some(t("Library mix").into()),
        PlayContext::None => None,
    };
    what.map(|w| format!("{} {w}", t("Playing from")))
        .unwrap_or_default()
}

fn mark_playing(ui: &Ui, path: Option<&str>) {
    let started = Instant::now();
    let old = ui.st.borrow_mut().marked_playing.take();
    for m in ui.models.track_models() {
        if let Some(old) = &old {
            m.update_path(old, |r| std::mem::replace(&mut r.playing, false));
        }
        if let Some(p) = path {
            m.update_path(p, |r| !std::mem::replace(&mut r.playing, true));
        }
    }
    ui.st.borrow_mut().marked_playing = path.map(str::to_string);
    crate::profile::add("mark playing", started.elapsed());
}

pub fn sync_fav(ui: &Ui) {
    let path = ui.st.borrow().now_path.clone();
    if let Some(p) = path {
        ui.app().set_fav(ui.ctx.lib.is_favorite(&p));
    }
}

pub fn refill_now_cover(ui: &Ui) {
    let key = ui.st.borrow().now_key.clone();
    let app = ui.app();
    if let Some(k) = key
        && app.get_cover().size().width == 0
        && let Some(i) = ui.loader.borrow().peek(&k, THUMB)
    {
        app.set_cover(i);
    }
}

fn update_chain(ui: &Ui, st: &CtlState) {
    let app = ui.app();
    let info = st.track();
    let chain = ui.ctx.ctl.engine_chain();
    let c = &chain;
    let fmt = c.format;
    // A PipeWire node may be gone: PipeWire then plays to its default sink.
    crate::outputs::poll(&c.device, st.status == TransportStatus::Playing);
    let sig = format!(
        "{:?}{:?}{:?}{}{}{}{}{}{:?}{:?}{}",
        c.dsd,
        fmt,
        c.container,
        c.bit_perfect,
        st.volume,
        st.muted,
        st.fixed_volume,
        c.device,
        info.as_ref().map(|i| &i.uri),
        st.delivery,
        crate::outputs::rev()
    );
    if ui.player.borrow().chain_sig == sig {
        return;
    }
    ui.player.borrow_mut().chain_sig = sig;
    let Some(info) = info else {
        app.set_quality("".into());
        app.set_codec("".into());
        app.set_chain(ModelRc::default());
        app.set_chain_short(ModelRc::default());
        app.set_chain_known(false);
        return;
    };
    // Prefer what the decoder actually produced over tag hints; DSD is
    // labelled by its own rate, not by what carries it.
    let dsd = c.dsd;
    let (rate, bits) = match dsd {
        Some(d) => (Some(d.source.rate), Some(1)),
        None => (
            fmt.map(|f| f.sample_rate).or(info.sample_rate),
            fmt.map(|f| f.bits).or(info.bits),
        ),
    };
    let lossy = matches!(
        info.codec.as_deref(),
        Some("MP3" | "AAC" | "Vorbis" | "Opus")
    );
    let q = if lossy {
        quality(rate, None, None, None)
    } else {
        quality(rate, bits, info.codec.as_deref(), None)
    };
    app.set_quality(q.into());
    app.set_codec(info.codec.clone().unwrap_or_default().into());
    app.set_hires(!lossy && ricercar_core::library::is_hires(rate, bits));
    app.set_chain_known(fmt.is_some());
    // Bit-perfect means untouched samples reaching a real DAC: a null or
    // shared device never qualifies, whatever the engine's own flag says.
    let hardware = c.device_kind == DeviceKind::Hardware;
    app.set_bitperfect(fmt.is_some() && c.bit_perfect && hardware);
    let output = crate::outputs::describe(ui, &c.device);
    app.set_device_label(output.playing.clone().into());

    let mut hops = Vec::new();
    // The queue plays on a UPnP renderer: the file goes over HTTP as it is,
    // the device decodes it.
    let network = c.device_kind == DeviceKind::Network;
    // A plugin hands over a URL; what follows is decoded and played as is.
    let plugin = ui.ctx.ctl.plugin_name(&info.uri);
    let dlna = ricercar_core::plugin::parse_plugin_uri(&info.uri)
        .is_some_and(|(id, _)| ui.ctx.plugins.is_builtin(&id));
    // The plugin may relay the stream itself: the original codec,
    // unchanged, so bit-perfect still holds; say so all the same.
    let relayed = st.delivery == Some(ricercar_core::plugin::Delivery::Proxied);
    if let Some(name) = &plugin {
        hops.push(ChainHop {
            label: t("Source").into(),
            value: if relayed {
                format!(
                    "{name} ({})",
                    t("relayed locally, original codec unchanged")
                )
            } else if dlna {
                format!("{name} · {}", t("DLNA server"))
            } else {
                format!("{name} · {}", t("plugin"))
            }
            .into(),
            state: 0,
        });
    }
    let src_val = match (info.codec.as_deref(), fmt, dsd) {
        // "DSF · DSD64 · 2.8224 MHz · 2 ch"
        (codec, Some(_), Some(d)) => format!(
            "{}{} · {} MHz · {} ch",
            codec.map(|c| format!("{c} · ")).unwrap_or_default(),
            ricercar_audio::dsd::rate_label(d.source.rate),
            d.source.rate as f64 / 1e6,
            d.source.channels
        ),
        (codec, Some(f), None) => format!(
            "{}{} kHz · {} ch{}",
            codec.map(|c| format!("{c} · ")).unwrap_or_default(),
            khz(f.sample_rate),
            f.channels,
            if lossy { " · lossy" } else { "" }
        ),
        (codec, None, None) if network && rate.is_some() => format!(
            "{}{} kHz{}",
            codec.map(|c| format!("{c} · ")).unwrap_or_default(),
            khz(rate.unwrap_or(0)),
            if lossy { " · lossy" } else { "" }
        ),
        (Some(c), None, _) => c.to_string(),
        _ => "—".into(),
    };
    // A track cut from a whole-disc file by its cue sheet.
    let cue = info
        .path
        .as_deref()
        .and_then(ricercar_core::cue::split_key)
        .map(|(_, n)| tf("CUE track {n}", &[("n", &n.to_string())]));
    // A track of a SACD image: "SACD · DSD64 · … · track 2".
    let sacd = info
        .path
        .as_deref()
        .and_then(ricercar_core::sacd::split_key)
        .map(|(_, n)| tf("track {n}", &[("n", &n.to_string())]));
    let src_val = match cue.or(sacd) {
        Some(c) => format!("{src_val} · {c}"),
        None => src_val,
    };
    hops.push(ChainHop {
        label: if plugin.is_some() {
            t("Stream")
        } else {
            t("Source")
        }
        .into(),
        value: src_val.into(),
        state: if lossy { 1 } else { 0 },
    });
    match (fmt, dsd) {
        (Some(f), Some(d)) => {
            let rate = khz(f.sample_rate);
            let (value, state) = match d.mode {
                DsdMode::Dop => (tf("DoP {rate} kHz / 24-bit → DAC", &[("rate", &rate)]), 0),
                DsdMode::Native => (
                    tf(
                        "Native DSD ({format}) → DAC",
                        &[("format", c.container.unwrap_or("DSD"))],
                    ),
                    0,
                ),
                DsdMode::Pcm => (
                    tf(
                        "Converted to PCM 24-bit / {rate} kHz, not bit-perfect",
                        &[("rate", &rate)],
                    ),
                    1,
                ),
            };
            hops.push(ChainHop {
                label: t("DSD").into(),
                value: value.into(),
                state,
            });
        }
        (Some(f), None) => hops.push(ChainHop {
            label: t("Decoder").into(),
            value: tf(
                "Decoded to {bits}-bit integer PCM",
                &[("bits", &f.bits.to_string())],
            )
            .into(),
            state: if lossy { 1 } else { 0 },
        }),
        _ => {}
    }
    // DoP and native DSD go out at unity gain, whatever the settings.
    let gain_locked = dsd.is_some_and(|d| d.gain_locked());
    if gain_locked {
        hops.push(ChainHop {
            label: t("Volume").into(),
            value: t("Bypassed for DSD: volume, mute and ReplayGain do not apply").into(),
            state: 0,
        });
    }
    // Volume only appears when it changes the samples.
    let gain_touch = !gain_locked
        && !network
        && (st.muted
            || st.volume < 100
            || (!c.bit_perfect && hardware && c.volume == 100 && dsd.is_none()));
    if gain_touch {
        let value = if st.muted {
            t("Muted").to_string()
        } else if st.volume < 100 {
            format!("{} {} %", t("Software volume"), st.volume)
        } else {
            t("ReplayGain / preamp").to_string()
        };
        hops.push(ChainHop {
            label: t("Processing").into(),
            value: value.into(),
            state: 1,
        });
    }
    // Fixed at 100 %: no volume processing, said explicitly.
    if st.fixed_volume && !gain_locked && !network {
        hops.push(ChainHop {
            label: t("Volume").into(),
            value: t("Volume fixed at 100 %").into(),
            state: 0,
        });
    }
    if let Some(f) = fmt {
        hops.push(ChainHop {
            label: t("Output format").into(),
            value: format!(
                "{} · {} kHz · {} ch",
                c.container.unwrap_or("?"),
                khz(f.sample_rate),
                f.channels
            )
            .into(),
            state: 0,
        });
    }
    let (dev_desc, dev_state) = match c.device_kind {
        DeviceKind::Hardware => {
            // "BIG KNOB STUDIO (hw:3,0)": the card's name, then the device.
            let shown = if output.label != c.device {
                format!("{} ({})", output.label, c.device)
            } else {
                c.device.clone()
            };
            (format!("{shown} · {}", t("exclusive, no mixer")), 0)
        }
        DeviceKind::Virtual => (
            format!(
                "{} · {}",
                output.absent.as_deref().unwrap_or(&output.label),
                t("shared: may resample or mix")
            ),
            1,
        ),
        DeviceKind::Null => (t("Null sink: audio discarded").to_string(), 1),
        DeviceKind::File => (format!("{} · {}", c.device, t("written to a file")), 1),
        DeviceKind::Network => (
            format!(
                "{} · {}",
                output.playing,
                t("decoded and played by the device, not bit-perfect")
            ),
            1,
        ),
    };
    if network {
        hops.push(ChainHop {
            label: t("Transport").into(),
            value: if info.path.is_some() {
                t("HTTP (ricercar)")
            } else {
                t("HTTP")
            }
            .into(),
            state: 0,
        });
    }
    hops.push(ChainHop {
        label: t("Device").into(),
        value: dev_desc.into(),
        state: dev_state,
    });
    app.set_chain(ModelRc::new(VecModel::from(hops)));

    // Compact form for the player bar: FLAC 24/96 → Vol 73 % → S24_LE → hw:1,0
    let mut short: Vec<ChainHop> = plugin
        .iter()
        .map(|name| ChainHop {
            label: "".into(),
            value: if relayed {
                format!("{name} · {}", t("relayed"))
            } else {
                name.clone()
            }
            .into(),
            state: 0,
        })
        .collect();
    short.push(ChainHop {
        label: "".into(),
        value: match info.codec.as_deref() {
            Some(c) => format!("{c} {}", app.get_quality()),
            None => app.get_quality().to_string(),
        }
        .trim()
        .to_string()
        .into(),
        state: if lossy { 1 } else { 0 },
    });
    if gain_touch {
        short.push(ChainHop {
            label: "".into(),
            value: if st.muted {
                t("Muted").to_string()
            } else if st.volume < 100 {
                format!("{} %", st.volume)
            } else {
                "ReplayGain".to_string()
            }
            .into(),
            state: 1,
        });
    }
    if fmt.is_some() {
        short.push(ChainHop {
            label: "".into(),
            value: c.container.unwrap_or("?").into(),
            state: 0,
        });
    }
    if network {
        short.push(ChainHop {
            label: "".into(),
            value: if info.path.is_some() {
                t("HTTP (ricercar)")
            } else {
                t("HTTP")
            }
            .into(),
            state: 0,
        });
    }
    short.push(ChainHop {
        label: "".into(),
        value: match c.device_kind {
            DeviceKind::Null => t("Null sink").into(),
            _ => output.playing.into(),
        },
        state: dev_state,
    });
    app.set_chain_short(ModelRc::new(VecModel::from(short)));
}

fn rebuild_queue(ui: &Rc<Ui>, st: &CtlState) {
    let started = Instant::now();
    ui.st.borrow_mut().queue_rev = st.queue_rev;
    let cur = st.current;
    // Past items are not shown; upcoming covers load as rows scroll in.
    let row = |i: usize, q: &ricercar_core::QueueItem, eager: bool| {
        let (cover, ckey) = match cover_source(&q.info) {
            Some((k, s)) if eager => (ui.cover(&k, s, None, THUMB), k),
            Some((k, s)) => (ui.cover_lazy(&k, s, None, THUMB), k),
            None => (Default::default(), String::new()),
        };
        QueueRow {
            id: q.id as i32,
            index: i as i32,
            title: q.info.title.clone().into(),
            artist: q.info.artist.clone().unwrap_or_default().into(),
            dur: if q.info.duration_ms > 0 {
                mmss(q.info.duration_ms)
            } else {
                String::new()
            }
            .into(),
            cover,
            ckey: ckey.into(),
            current: Some(i) == cur,
            past: cur.is_some_and(|c| i < c),
        }
    };
    let first = cur.map(|c| c + 1).unwrap_or(0);
    let rows: Vec<QueueRow> = st
        .queue
        .iter()
        .enumerate()
        .skip(first)
        .map(|(i, q)| row(i, q, false))
        .collect();
    let now = cur.and_then(|c| st.queue.get(c).map(|q| row(c, q, true)));
    let upcoming = &st.queue[first.min(st.queue.len())..];
    let dur: u64 = upcoming.iter().map(|q| q.info.duration_ms).sum();
    let app = ui.app();
    app.set_queue_has_now(now.is_some());
    app.set_queue_now(now.unwrap_or_default());
    app.set_queue_meta(
        format!(
            "{}{}",
            crate::text::count(upcoming.len(), "track", "tracks"),
            if dur > 0 {
                format!(" · {}", long_duration(dur))
            } else {
                String::new()
            }
        )
        .into(),
    );
    app.set_queue_current(cur.map(|c| c as i32).unwrap_or(-1));
    ui.models.queue.set(rows);
    crate::profile::add("rebuild queue", started.elapsed());
}

// ------------------------------------------------------------------ lyrics

fn set_lyrics(ui: &Ui, lines: Vec<Line>, synced: bool, status: &str, source: &str) {
    let app = ui.app();
    app.set_lyrics_synced(synced);
    app.set_lyrics_status(status.into());
    app.set_lyrics_source(source.into());
    {
        let mut pv = ui.player.borrow_mut();
        pv.found_lyrics = lines;
        pv.synced = synced;
    }
    show_lyrics(ui);
}

/// Shows the found lyrics, with estimated words on synced lines that do
/// not time theirs when the setting is on (never cached: display only).
fn show_lyrics(ui: &Ui) {
    let estimate = ui.ctx.config.read().unwrap().ui.estimate_word_timing;
    let rows: Vec<LyricLine> = {
        let mut pv = ui.player.borrow_mut();
        pv.lyrics = if pv.synced && estimate {
            ricercar_online::lyrics::with_estimated_words(&pv.found_lyrics)
        } else {
            pv.found_lyrics.clone()
        };
        pv.estimated = estimate;
        pv.lyric_index = -1;
        pv.lyric_word = -1;
        pv.lyrics
            .iter()
            .map(|l| LyricLine {
                text: l.text.clone().into(),
                ms: l.time_ms.min(i32::MAX as u64) as i32,
                karaoke: pv.synced && !l.words.is_empty(),
            })
            .collect()
    };
    let app = ui.app();
    app.set_lyrics(ModelRc::new(VecModel::from(rows)));
    app.set_lyric_index(-1);
    app.set_lyric_sung(Default::default());
}

/// After a settings change: the lyrics shown follow the word estimate
/// setting at once.
pub fn word_estimate_changed(ui: &Ui) {
    let estimate = ui.ctx.config.read().unwrap().ui.estimate_word_timing;
    if estimate != ui.player.borrow().estimated {
        show_lyrics(ui);
    }
}

fn plain_lines(text: &str) -> Vec<Line> {
    text.lines()
        .map(|l| Line {
            time_ms: 0,
            text: l.trim().to_string(),
            words: Vec::new(),
        })
        .collect()
}

/// Source line of lyrics found for a plugin track: "Lyrics from <plugin
/// name>" when the plugin gave them, else the usual online source.
fn plugin_lyrics_label(host: &ricercar_core::plugin::PluginHost, source: &LyricsSource) -> String {
    match source {
        LyricsSource::Plugin(id) => {
            let name = host
                .status(id)
                .map(|s| s.name)
                .unwrap_or_else(|| id.clone());
            tf("Lyrics from {name}", &[("name", &name)])
        }
        LyricsSource::Lrclib => t("Lyrics from lrclib.net").to_string(),
        _ => t("Lyrics from the file").to_string(),
    }
}

fn fetch_lyrics(ui: &Rc<Ui>, info: &TrackInfo, live_title: Option<&str>) {
    set_lyrics(ui, Vec::new(), false, t("Searching for lyrics…"), "");
    let online = ui.ctx.config.read().unwrap().online.lyrics;
    let path = info.path.clone();
    let (artist, title) = match live_title {
        // "Artist - Title" is the usual ICY convention.
        Some(s) => match s.split_once(" - ") {
            Some((a, b)) => (Some(a.trim().to_string()), b.trim().to_string()),
            None => (None, s.to_string()),
        },
        None => (info.artist.clone(), info.title.clone()),
    };
    let album = if live_title.is_some() {
        None
    } else {
        info.album.clone()
    };
    let dur = (info.duration_ms > 0).then_some((info.duration_ms / 1000) as u32);
    let uri = info.uri.clone();
    let cache_dir = ricercar_core::config::cache_dir().join("lyrics");
    // Plugin tracks: the plugin first (when it declares `lyrics`), then LRCLIB.
    let plugin =
        ricercar_core::plugin::is_plugin_uri(&uri).then(|| (ui.ctx.plugins.clone(), info.clone()));
    std::thread::spawn(move || {
        let mut found: Option<(Vec<Line>, bool, String)> = None;
        if let Some(p) = &path {
            let p = std::path::Path::new(p);
            if let Some(text) = ricercar_core::meta::local_lyrics(p) {
                let synced = ricercar_online::lyrics::parse_lrc(&text);
                let from_lrc = p.with_extension("lrc").exists();
                let src = if from_lrc {
                    "Lyrics from the .lrc file"
                } else {
                    "Lyrics from the file"
                };
                let src = t(src).to_string();
                found = Some(if synced.is_empty() {
                    (plain_lines(&text), false, src)
                } else {
                    (synced, true, src)
                });
            }
        }
        let mut status = "No lyrics for this track";
        if let Some((host, info)) = &plugin {
            match ricercar_daemon::lyrics::for_plugin_track(host, &cache_dir, info, online) {
                Ok(Some(l)) if l.instrumental => status = "Instrumental",
                Ok(Some(l)) => {
                    let src = plugin_lyrics_label(host, &l.source);
                    found = match (l.synced, l.plain) {
                        (Some(s), _) if !s.is_empty() => Some((s, true, src)),
                        (_, Some(p)) => Some((plain_lines(&p), false, src)),
                        _ => None,
                    };
                }
                Ok(None) if !online => status = "Online lyrics are turned off in Settings",
                Ok(None) => {}
                Err(e) => tracing::debug!("lyrics: {e}"),
            }
        } else if found.is_none() {
            match (&artist, online) {
                (Some(a), true) => {
                    let cache = ricercar_online::lyrics::LyricsCache::new(cache_dir);
                    match ricercar_online::lyrics::fetch_cached(
                        &cache,
                        a,
                        &title,
                        album.as_deref(),
                        dur,
                    ) {
                        Ok(Some(l)) if l.instrumental => status = "Instrumental",
                        Ok(Some(l)) => {
                            let src = t(match l.source {
                                LyricsSource::Lrclib => "Lyrics from lrclib.net",
                                _ => "Lyrics from the file",
                            })
                            .to_string();
                            found = match (l.synced, l.plain) {
                                (Some(s), _) if !s.is_empty() => Some((s, true, src)),
                                (_, Some(p)) => Some((plain_lines(&p), false, src)),
                                _ => None,
                            };
                        }
                        Ok(None) => {}
                        Err(e) => tracing::debug!("lyrics: {e}"),
                    }
                }
                (_, false) => status = "Online lyrics are turned off in Settings",
                _ => {}
            }
        }
        post(move |ui| {
            // Ignore answers for a track that is no longer playing.
            if ui.ctx.ctl.lock().current_uri().as_deref() != Some(uri.as_str()) {
                return;
            }
            match found {
                Some((lines, synced, src)) => set_lyrics(ui, lines, synced, "", &src),
                None => set_lyrics(ui, Vec::new(), false, t(status), ""),
            }
        });
    });
}

// ------------------------------------------------------------------ notifications

/// A small file of a cover given by URL (plugin tracks), for the
/// notification: downloaded once into the cover cache.
fn url_thumb(covers: &ricercar_core::covers::CoverCache, url: &str) -> Option<std::path::PathBuf> {
    use std::hash::{Hash, Hasher};
    use std::io::Read;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut h);
    let key = format!("url-{:016x}", h.finish());
    if let Some(p) = covers.cached_thumb(&key, 128) {
        return Some(p);
    }
    let resp = ureq::get(url)
        .set("User-Agent", ricercar_online::USER_AGENT)
        .timeout(std::time::Duration::from_secs(5))
        .call()
        .ok()?;
    let mut bytes = Vec::new();
    resp.into_reader()
        .take(8 * 1024 * 1024)
        .read_to_end(&mut bytes)
        .ok()?;
    covers.put_original(&key, &bytes).ok()?;
    covers.thumb(&key, std::path::Path::new(""), 128)
}

fn notify(ui: &Rc<Ui>, info: &TrackInfo, live_title: Option<&str>) {
    if !ui.ctx.config.read().unwrap().ui.notifications {
        return;
    }
    let summary = live_title.unwrap_or(&info.title).to_string();
    let body = if live_title.is_some() {
        info.title.clone()
    } else {
        [info.artist.clone(), info.album.clone()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" — ")
    };
    let shown = (
        info.path.clone().unwrap_or_else(|| info.title.clone()),
        live_title.map(str::to_string),
    );
    if ui.player.borrow().notified.as_ref() == Some(&shown) {
        return;
    }
    ui.player.borrow_mut().notified = Some(shown);
    let cover = info.cover.clone();
    let album_key = info.album_id.clone();
    let covers = ui.ctx.covers.clone();
    let replace = ui.player.borrow().notif_id;
    std::thread::spawn(move || {
        let icon = cover
            .and_then(|c| {
                if c.starts_with("http://") || c.starts_with("https://") {
                    url_thumb(&covers, &c)
                } else {
                    let key = album_key.unwrap_or_else(|| format!("p:{c}"));
                    covers.thumb(&key, std::path::Path::new(&c), 128)
                }
            })
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "ricercar".into());
        let Ok(conn) = zbus::blocking::Connection::session() else {
            return;
        };
        let hints: std::collections::HashMap<&str, zbus::zvariant::Value> = [
            ("desktop-entry", zbus::zvariant::Value::from("ricercar")),
            ("transient", zbus::zvariant::Value::from(true)),
            ("category", zbus::zvariant::Value::from("x-gnome.music")),
        ]
        .into_iter()
        .collect();
        let r = conn.call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                "ricercar",
                replace,
                icon.as_str(),
                summary.as_str(),
                body.as_str(),
                Vec::<&str>::new(),
                hints,
                4000i32,
            ),
        );
        if let Ok(m) = r
            && let Ok((id,)) = m.body().deserialize::<(u32,)>()
        {
            post(move |ui| ui.player.borrow_mut().notif_id = id);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_play_reloads_only_pages_that_show_plays() {
        assert!(shows_plays(Page::Home, 0));
        assert!(shows_plays(Page::Artist, 0));
        assert!(shows_plays(Page::Tracks, 5));
        assert!(!shows_plays(Page::Tracks, 0));
        for p in [Page::Browse, Page::Playlist, Page::Album, Page::Search] {
            assert!(!shows_plays(p, 5), "{p:?}");
        }
    }

    #[test]
    fn loading_shows_after_a_lasting_wait_only() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let since = wait_start(true, None, t0);
        assert_eq!(since, Some(t0));
        assert!(!loading_shown(since, at(299)));
        // Still waiting: the start is kept.
        let since = wait_start(true, since, at(250));
        assert_eq!(since, Some(t0));
        assert!(loading_shown(since, at(300)));
        // Over: hidden at once, and a new wait starts from zero.
        let since = wait_start(false, since, at(400));
        assert!(!loading_shown(since, at(400)));
        let since = wait_start(true, since, at(500));
        assert!(!loading_shown(since, at(700)));
        assert!(loading_shown(since, at(800)));
    }
}
