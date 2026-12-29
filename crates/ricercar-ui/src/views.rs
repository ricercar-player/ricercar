//! Page loaders and list/album/playlist actions.

use std::collections::HashSet;
use std::rc::Rc;

use ricercar_core::library::{AlbumSort, Track, TrackSort};
use ricercar_core::playlist_sort::{self, PlaylistSort};
use ricercar_core::plugin::Item;
use ricercar_core::{EnqueueAt, PlayContext, TrackInfo};
use slint::{Model, ModelRc, SharedString, VecModel};

use crate::app::{
    PendingPlAdd, Row, RowOpts, Rows, THUMB, TILE, Ui, album_card, artist_card, set_rows,
    track_rows, with_ui,
};
use crate::images::{Lookup, Source};
use crate::text::{long_duration, quality, t, tf};
use crate::{GenreCard, Page, PlaylistItem};

/// Genre tile colour: hues spread by the golden angle so neighbours never
/// look alike, at a saturation/lightness that keeps white text readable.
fn tint(index: usize) -> slint::Color {
    let h = (index as f64 * 137.508 + 18.0) % 360.0;
    let (s, l) = (0.42, 0.34);
    let c = (1.0 - (2.0 * l - 1.0_f64).abs()) * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = l - c / 2.0;
    let (r, g, b) = match (h / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let to = |v: f64| ((v + m) * 255.0).round() as u8;
    slint::Color::from_rgb_u8(to(r), to(g), to(b))
}

fn album_sort(i: i32) -> AlbumSort {
    match i {
        1 => AlbumSort::Artist,
        2 => AlbumSort::YearDesc,
        3 => AlbumSort::RecentlyAdded,
        _ => AlbumSort::Title,
    }
}

pub(crate) fn track_sort(i: i32) -> TrackSort {
    match i {
        1 => TrackSort::Title,
        2 => TrackSort::Album,
        3 => TrackSort::Duration,
        4 => TrackSort::RecentlyAdded,
        5 => TrackSort::MostPlayed,
        _ => TrackSort::Artist,
    }
}

fn opts(cover: bool) -> RowOpts {
    RowOpts {
        cover,
        eager: true,
        track_numbers: false,
        discs: false,
        album_artist: None,
        start: 0,
    }
}

pub fn load(ui: &Rc<Ui>, page: Page, arg: &str) {
    let lib = ui.ctx.lib.clone();
    let app = ui.app();
    let m = &ui.models;
    match page {
        Page::Home => {
            app.set_greeting(crate::text::greeting().into());
            let played: Vec<_> = lib
                .recently_played_albums(14)
                .iter()
                .map(|a| album_card(ui, a, true))
                .collect();
            set_rows(&m.home_played, played);
            let added: Vec<_> = lib
                .recently_added_albums(14)
                .iter()
                .map(|a| album_card(ui, a, true))
                .collect();
            set_rows(&m.home_added, added);
            let top: Vec<_> = lib
                .most_played_albums(14)
                .iter()
                .map(|a| album_card(ui, a, true))
                .collect();
            set_rows(&m.home_top, top);
            // Library files and plugin tracks, with their source badge.
            let recent = lib.recent_plays(6);
            set_rows(&m.home_recent, track_rows(ui, &recent, opts(true)));
            replace_list(ui, "home-recent", recent);
            let tracks = lib.most_played_tracks(6);
            set_rows(&m.home_tracks, track_rows(ui, &tracks, opts(true)));
            replace_list(ui, "home-tracks", tracks);
            refresh_stats(ui);
            crate::plugins::request_home_covers(ui);
        }
        Page::Albums => load_albums(ui),
        Page::Album => load_album(ui, arg),
        Page::Artists => load_artists(ui),
        Page::Artist => load_artist(ui, arg),
        Page::Tracks => load_tracks(ui),
        Page::Genres => {
            let rows: Vec<_> = lib
                .genres()
                .into_iter()
                .enumerate()
                .map(|(i, g)| GenreCard {
                    tint: tint(i),
                    name: g.name.into(),
                    albums: g.album_count as i32,
                })
                .collect();
            app.set_genres(ModelRc::new(VecModel::from(rows)));
        }
        Page::Genre => {
            app.set_ge_name(arg.into());
            let rows: Vec<_> = lib
                .genre_albums(arg)
                .iter()
                .map(|a| album_card(ui, a, true))
                .collect();
            set_rows(&m.ge_albums, rows);
        }
        Page::Composers => {
            let rows: Vec<_> = lib
                .composers()
                .iter()
                .map(|c| artist_card(ui, c, false))
                .collect();
            set_rows(&m.composers, rows);
            visible(ui, "composers", 0, 40);
        }
        Page::Composer => load_composer(ui, arg),
        Page::Favorites => {
            let albums: Vec<_> = lib
                .favorite_albums()
                .iter()
                .map(|a| album_card(ui, a, true))
                .collect();
            set_rows(&m.fav_albums, albums);
            let tracks = lib.favorite_tracks();
            set_rows(&m.fav_tracks, track_rows(ui, &tracks, opts(true)));
            replace_list(ui, "fav", tracks);
        }
        Page::Playlist => load_playlist(ui, arg.parse().unwrap_or(0)),
        Page::Search => run_search(ui, &app.get_search_text()),
        Page::Radio => crate::extras::load_radio(ui),
        Page::Browse => crate::plugins::load_browse(ui, arg),
        Page::Plugins => crate::plugins::load_page(ui),
        Page::Settings => crate::extras::load_settings(ui),
    }
}

/// Albums of the local library and of the plugins that share theirs, in
/// one sorted grid (plugin albums wear their plugin's name).
pub fn load_albums(ui: &Rc<Ui>) {
    let app = ui.app();
    let hires_only = app.get_albums_hires_only();
    let sort = album_sort(app.get_album_sort());
    let f = crate::plugins::source_filter(ui);
    let albums: Vec<_> = if f.local() {
        ui.ctx
            .lib
            .albums(sort)
            .into_iter()
            .filter(|a| !hires_only || a.is_hires())
            .collect()
    } else {
        Vec::new()
    };
    let mut extra = crate::plugins::plugin_albums(ui, &f);
    extra.retain(|(_, _, it)| {
        !hires_only
            || it
                .format
                .as_ref()
                .is_some_and(|f| ricercar_core::library::is_hires(f.sample_rate, f.bits))
    });
    let rows: Vec<_> = if extra.is_empty() {
        albums.iter().map(|a| album_card(ui, a, false)).collect()
    } else {
        use crate::merge::album_key;
        extra.sort_by_cached_key(|(_, _, it)| {
            album_key(
                sort,
                &it.title,
                it.artist.as_deref().unwrap_or(""),
                it.year,
                0,
            )
        });
        enum Entry {
            Local(ricercar_core::Album),
            Plugin(String, String, Box<ricercar_core::plugin::Item>),
        }
        let key = |e: &Entry| match e {
            Entry::Local(a) => album_key(sort, &a.title, &a.artist, a.year, a.added_at),
            Entry::Plugin(_, _, it) => album_key(
                sort,
                &it.title,
                it.artist.as_deref().unwrap_or(""),
                it.year,
                0,
            ),
        };
        crate::merge::merge_sorted(
            albums.into_iter().map(Entry::Local).collect(),
            extra
                .into_iter()
                .map(|(id, name, it)| Entry::Plugin(id, name, Box::new(it)))
                .collect(),
            key,
        )
        .iter()
        .map(|e| match e {
            Entry::Local(a) => album_card(ui, a, false),
            Entry::Plugin(id, name, it) => crate::plugins::album_card(ui, id, name, it, false),
        })
        .collect()
    };
    set_rows(&ui.models.albums, rows);
    visible(ui, "albums", 0, 36);
}

/// Artists of the local library and of the plugins, one entry per name
/// (case-insensitive); the artist page gathers their albums.
fn load_artists(ui: &Rc<Ui>) {
    let f = crate::plugins::source_filter(ui);
    let local = if f.local() {
        ui.ctx.lib.artists()
    } else {
        Vec::new()
    };
    let extra = crate::plugins::plugin_artists(ui, &f);
    let mut rows: Vec<(String, crate::ArtistCard)> = local
        .iter()
        .map(|a| (a.name.to_lowercase(), artist_card(ui, a, false)))
        .collect();
    if !extra.is_empty() {
        let extra: Vec<(String, Item)> = extra.into_iter().map(|(_, n, i)| (n, i)).collect();
        crate::plugins::merge_artist_cards(ui, &mut rows, &extra, false);
        rows.sort_by(|a, b| a.0.cmp(&b.0));
    }
    set_rows(
        &ui.models.artists,
        rows.into_iter().map(|(_, c)| c).collect(),
    );
    ui.st.borrow_mut().artists = local;
    visible(ui, "artists", 0, 40);
}

/// Rows built per event-loop turn on the Tracks page.
const TRACKS_CHUNK: usize = 2000;

fn tracks_opts(start: usize) -> RowOpts {
    RowOpts {
        eager: false,
        start,
        ..opts(true)
    }
}

/// The Tracks page shows its first rows at once; the rest is queried on a
/// worker thread and appended chunk by chunk, so the page opens instantly
/// and input stays responsive on very large libraries.
pub fn load_tracks(ui: &Rc<Ui>) {
    let sort = track_sort(ui.app().get_track_sort());
    let serial = {
        let mut st = ui.st.borrow_mut();
        st.tracks_serial += 1;
        st.tracks_serial
    };
    let lib = ui.ctx.lib.clone();
    let f = crate::plugins::source_filter(ui);
    let mut extra = crate::plugins::plugin_tracks(ui, &f);
    let key = move |t: &Track| crate::merge::track_key(t, sort);
    extra.sort_by_cached_key(key);
    let local_total = if f.local() { lib.count() as usize } else { 0 };
    ui.app()
        .set_tracks_total((local_total + extra.len()) as i32);
    let first_local = if f.local() {
        lib.tracks_range(sort, 0, TRACKS_CHUNK)
    } else {
        Vec::new()
    };
    let local_done = first_local.len() < TRACKS_CHUNK;
    // Plugin tracks merge in; the first page only needs the first local page.
    let mut first = crate::merge::merge_sorted(first_local.clone(), extra.clone(), key);
    let complete = local_done && first.len() <= TRACKS_CHUNK;
    first.truncate(TRACKS_CHUNK);
    set_rows(&ui.models.tracks, track_rows(ui, &first, tracks_opts(0)));
    let shown = first.len();
    replace_list(ui, "tracks", first);
    visible(ui, "tracks", 0, 30);
    if complete {
        return;
    }
    let started = std::time::Instant::now();
    std::thread::spawn(move || {
        let mut local = first_local;
        if !local_done {
            local.extend(lib.tracks_range(sort, TRACKS_CHUNK, usize::MAX));
        }
        let mut all = crate::merge::merge_sorted(local, extra, key);
        let rest = all.split_off(shown.min(all.len()));
        crate::app::post(move |ui| append_tracks(ui, serial, rest, started));
    });
}

fn append_tracks(ui: &Rc<Ui>, serial: u64, mut rest: Vec<Track>, started: std::time::Instant) {
    if ui.st.borrow().tracks_serial != serial {
        return;
    }
    let chunk: Vec<Track> = rest.drain(..TRACKS_CHUNK.min(rest.len())).collect();
    let rows = track_rows(ui, &chunk, tracks_opts(ui.models.tracks.row_count()));
    ui.models.tracks.extend(rows);
    if let Some(list) = ui.st.borrow_mut().lists.get_mut("tracks") {
        list.extend(chunk);
    }
    if rest.is_empty() {
        crate::profile::record("tracks page: all rows", started.elapsed());
        return;
    }
    slint::Timer::single_shot(std::time::Duration::ZERO, move || {
        with_ui(|ui| append_tracks(ui, serial, rest, started))
    });
}

fn load_album(ui: &Rc<Ui>, id: &str) {
    crate::details::clear_album(ui);
    if let Some((arg, true)) = crate::plugins::card_target(id) {
        return crate::plugins::load_album_page(ui, id, arg);
    }
    crate::plugin_favs::forget_album();
    ui.app().set_al_plugin(false);
    let lib = &ui.ctx.lib;
    let Some(a) = lib.album(id) else { return };
    let app = ui.app();
    let tracks = lib.album_tracks(id);
    app.set_al_id(a.id.clone().into());
    app.set_al_title(a.title.clone().into());
    app.set_al_artist(a.artist.clone().into());
    app.set_al_year(a.year.map(|y| y.to_string()).unwrap_or_default().into());
    app.set_al_genre(a.genre.clone().unwrap_or_default().into());
    app.set_al_count(a.track_count as i32);
    app.set_al_duration(long_duration(a.duration_ms).into());
    let q = quality(a.max_rate, a.max_bits, a.codec.as_deref(), None);
    app.set_al_quality(
        match (&a.codec, q.is_empty()) {
            (Some(c), false) => format!("{c} {q}"),
            (Some(c), true) => c.clone(),
            (None, _) => q,
        }
        .into(),
    );
    app.set_al_hires(a.is_hires());
    app.set_al_dac_unsupported(crate::extras::active_caps(ui).is_some_and(|c| {
        tracks
            .iter()
            .filter_map(|t| t.sample_rate)
            .any(|r| !c.supports_rate(r))
    }));
    app.set_al_fav(a.favorite);
    let roots = ui.ctx.config.read().unwrap().library.roots.clone();
    let shown = roots
        .iter()
        .find_map(|r| {
            let rel = std::path::Path::new(&a.dir).strip_prefix(r).ok()?;
            let name = r.file_name()?.to_string_lossy();
            Some(format!("{name}/{}", rel.display()))
        })
        .unwrap_or_else(|| a.dir.clone());
    app.set_al_path(shown.into());
    let src = Source::Track {
        key: a.id.clone(),
        path: a.cover_path.clone().into(),
    };
    let lookup = Some(Lookup {
        artist: a.artist.clone(),
        album: a.title.clone(),
    });
    app.set_al_cover(ui.cover(&a.id, src, lookup, crate::app::LARGE));
    let o = RowOpts {
        cover: false,
        eager: true,
        track_numbers: true,
        discs: true,
        album_artist: Some(a.artist.clone()),
        start: 0,
    };
    set_rows(&ui.models.al_tracks, track_rows(ui, &tracks, o));
    replace_list(ui, "album", tracks);
    let (own, _) = lib.artist_albums(&a.artist);
    let more: Vec<_> = own
        .iter()
        .filter(|x| x.id != a.id)
        .take(12)
        .map(|x| album_card(ui, x, true))
        .collect();
    set_rows(&ui.models.al_more, more);
}

fn load_artist(ui: &Rc<Ui>, name: &str) {
    let lib = &ui.ctx.lib;
    let app = ui.app();
    let (own, appears) = lib.artist_albums(name);
    let top = lib.artist_top_tracks(name, 5);
    crate::details::clear_artist(ui);
    let local = !own.is_empty() || !appears.is_empty();
    crate::plugins::begin_artist(ui, name, local);
    let show_local = crate::plugins::artist_shows_local(ui);
    app.set_ar_name(name.into());
    if show_local {
        app.set_ar_albums((own.len()) as i32);
        app.set_ar_tracks(own.iter().map(|a| a.track_count as i32).sum());
        let cover = own.first().or(appears.first()).map(|a| {
            ui.cover(
                &a.id,
                Source::Track {
                    key: a.id.clone(),
                    path: a.cover_path.clone().into(),
                },
                None,
                crate::app::LARGE,
            )
        });
        app.set_ar_cover(cover.unwrap_or_default());
        set_rows(&ui.models.ar_top, track_rows(ui, &top, opts(true)));
        replace_list(ui, "artist-top", top);
        let own_rows: Vec<_> = own.iter().map(|a| album_card(ui, a, true)).collect();
        set_rows(&ui.models.ar_own, own_rows);
        sort_artist_albums(ui);
        let app_rows: Vec<_> = appears.iter().map(|a| album_card(ui, a, true)).collect();
        set_rows(&ui.models.ar_appears, app_rows);
    } else {
        app.set_ar_albums(0);
        app.set_ar_tracks(0);
        app.set_ar_cover(Default::default());
        set_rows(&ui.models.ar_top, Vec::new());
        replace_list(ui, "artist-top", Vec::new());
        set_rows(&ui.models.ar_own, Vec::new());
        set_rows(&ui.models.ar_appears, Vec::new());
    }
    crate::plugins::add_artist_albums(ui, name);
}

/// Discography order: newest year first, then title. Albums with no year
/// sit after dated ones.
pub fn sort_artist_albums(ui: &Ui) {
    let model = &ui.models.ar_own;
    let mut cards: Vec<crate::AlbumCard> = (0..model.row_count())
        .filter_map(|i| model.row_data(i))
        .collect();
    cards.sort_by(|a, b| {
        album_year(&b.year)
            .cmp(&album_year(&a.year))
            .then_with(|| a.title.cmp(&b.title))
    });
    model.set(cards);
}

fn album_year(year: &str) -> i32 {
    year.parse().unwrap_or(0)
}

/// A composer's page: the albums with their works, then the works
/// themselves, grouped under the title of their album.
fn load_composer(ui: &Rc<Ui>, name: &str) {
    let lib = &ui.ctx.lib;
    let app = ui.app();
    let albums = lib.composer_albums(name);
    let tracks = lib.composer_tracks(name);
    app.set_cp_name(name.into());
    app.set_cp_albums(albums.len() as i32);
    app.set_cp_tracks(tracks.len() as i32);
    let cards: Vec<_> = albums.iter().map(|a| album_card(ui, a, true)).collect();
    set_rows(&ui.models.cp_albums, cards);
    let o = RowOpts {
        track_numbers: true,
        ..opts(false)
    };
    let mut rows = track_rows(ui, &tracks, o);
    let mut last = None;
    for (r, t) in rows.iter_mut().zip(&tracks) {
        if last != Some(&t.album_id) {
            last = Some(&t.album_id);
            r.disc = t.album.clone().unwrap_or_default().into();
        }
    }
    set_rows(&ui.models.cp_works, rows);
    replace_list(ui, "composer", tracks);
}

/// A local playlist's tracks in the chosen display order, and the stored
/// position of each.
pub fn sorted_playlist(ui: &Ui, id: i64) -> (Vec<Track>, Vec<usize>) {
    let (tracks, added): (Vec<Track>, Vec<Option<i64>>) =
        ui.ctx.lib.playlist_entries(id).into_iter().unzip();
    let sort = PlaylistSort::from_index(ui.app().get_playlist_sort());
    let order = playlist_sort::order(&tracks, &added, sort);
    let sorted = order.iter().map(|&i| tracks[i].clone()).collect();
    (sorted, order)
}

fn load_playlist(ui: &Rc<Ui>, id: i64) {
    let lib = &ui.ctx.lib;
    let app = ui.app();
    let Some(p) = lib.playlist(id) else { return };
    let (tracks, order) = sorted_playlist(ui, id);
    app.set_pl_id(id as i32);
    app.set_pl_card(format!("{PLAYLIST_CARD}{id}").into());
    app.set_pl_name(p.name.into());
    app.set_pl_count(tracks.len() as i32);
    let total: u64 = tracks.iter().map(|t| t.duration_ms).sum();
    app.set_pl_duration(
        if total > 0 {
            long_duration(total)
        } else {
            String::new()
        }
        .into(),
    );
    // The playlist's own first track, whatever the sort.
    let first = order
        .iter()
        .position(|&i| i == 0)
        .and_then(|i| tracks.get(i));
    let cover = first.map(|t| {
        ui.cover(
            &t.album_id,
            Source::Track {
                key: t.album_id.clone(),
                path: t.path.clone().into(),
            },
            None,
            crate::app::LARGE,
        )
    });
    app.set_pl_cover(cover.unwrap_or_default());
    set_rows(&ui.models.pl_tracks, track_rows(ui, &tracks, opts(true)));
    replace_list(ui, "playlist", tracks);
    ui.st.borrow_mut().pl_order = order;
}

pub fn refresh_playlists(ui: &Ui) {
    let rows: Vec<_> = ui
        .ctx
        .lib
        .playlists()
        .into_iter()
        .map(|p| PlaylistItem {
            id: p.id as i32,
            name: p.name.into(),
            tracks: p.track_count as i32,
            cover: Default::default(),
            ckey: Default::default(),
        })
        .collect();
    ui.app().set_playlists(ModelRc::new(VecModel::from(rows)));
}

pub fn refresh_stats(ui: &Rc<Ui>) {
    let s = ui.ctx.lib.stats();
    let app = ui.app();
    app.set_lib_tracks(s.tracks as i32);
    app.set_lib_albums(s.albums as i32);
    app.set_lib_artists(s.artists as i32);
    app.set_lib_hires(s.hires_tracks as i32);
    app.set_lib_duration(long_duration(s.duration_ms).into());
}

/// Prefix of the card ids of local playlists (search results).
pub const PLAYLIST_CARD: &str = "playlist\u{1f}";

/// A local playlist as a tile (search results).
fn playlist_card(ui: &Ui, p: &ricercar_core::library::Playlist) -> crate::AlbumCard {
    let (cover, ckey) = match &p.cover_path {
        Some(path) => {
            let key = format!("p:{path}");
            let src = Source::Track {
                key: key.clone(),
                path: path.clone().into(),
            };
            (ui.cover(&key, src, None, TILE), key)
        }
        None => (slint::Image::default(), String::new()),
    };
    crate::AlbumCard {
        id: format!("{PLAYLIST_CARD}{}", p.id).into(),
        title: p.name.clone().into(),
        artist: t("Playlist").into(),
        cover,
        ckey: ckey.into(),
        // no album or artist page behind it
        plugin: true,
        ..Default::default()
    }
}

/// Global search: the local library at once, plugins as they answer.
pub fn run_search(ui: &Rc<Ui>, q: &str) {
    let r = ui.ctx.lib.search(q);
    let words: Vec<String> = q.split_whitespace().map(str::to_lowercase).collect();
    let playlists = if words.is_empty() {
        Vec::new()
    } else {
        ui.ctx
            .lib
            .playlists()
            .into_iter()
            .filter(|p| {
                let name = p.name.to_lowercase();
                words.iter().all(|w| name.contains(w.as_str()))
            })
            .map(|p| playlist_card(ui, &p))
            .collect()
    };
    // Composers come from the library only: none when the search is
    // narrowed to one plugin.
    let composers = if ui.app().get_search_scope() >= 2 {
        Vec::new()
    } else {
        r.composers
            .iter()
            .map(|c| artist_card(ui, c, true))
            .collect()
    };
    set_rows(&ui.models.s_composers, composers);
    let local = crate::plugins::LocalResults {
        artists: r.artists.iter().map(|a| artist_card(ui, a, true)).collect(),
        albums: r.albums.iter().map(|a| album_card(ui, a, true)).collect(),
        playlists,
        tracks: r.tracks.into_iter().take(50).collect(),
    };
    crate::plugins::run_search(ui, q, local);
}

/// Load covers for the rows on screen (virtualized pages).
pub fn visible(ui: &Rc<Ui>, list: &str, first: usize, last: usize) {
    fn missing<T: Row>(m: &Rows<T>, first: usize, last: usize, size: u32) -> Vec<(String, u32)> {
        (first..last.min(m.row_count()))
            .filter_map(|i| m.row_data(i))
            .filter(|r| r.cover_missing())
            .map(|r| (r.ckey().to_string(), size))
            .collect()
    }
    let m = &ui.models;
    let keys: Vec<(String, u32)> = match list {
        "albums" => missing(&m.albums, first, last, TILE),
        "artists" => missing(&m.artists, first, last, TILE),
        "composers" => missing(&m.composers, first, last, TILE),
        "queue" => missing(&m.queue, first, last, THUMB),
        other => match m.track_model(other) {
            Some(m) => missing(m, first, last, THUMB),
            None => Vec::new(),
        },
    };
    tracing::debug!(target: "covers", "visible {list} {first}..{last}: {} to load", keys.len());
    if keys.is_empty() {
        return;
    }
    ui.loader.borrow_mut().cancel_pending();
    for (k, size) in keys {
        ui.request_cover(&k, size);
    }
    // Home's plugin shelves are not rebuilt: ask again for what was dropped.
    if ui.app().get_page() == Page::Home {
        crate::plugins::request_home_covers(ui);
    }
}

pub fn refill_page_covers(ui: &Ui) {
    let app = ui.app();
    let loader = ui.loader.borrow();
    let large = crate::app::LARGE;
    // A plugin album's cover is keyed by its art URL.
    let al_key = match ui.plugins.borrow().album_art.clone() {
        Some(url) if app.get_al_plugin() => url,
        _ => app.get_al_id().to_string(),
    };
    if app.get_al_cover().size().width == 0
        && let Some(i) = loader.peek(&al_key, large)
    {
        app.set_al_cover(i);
    }
    if app.get_ar_cover().size().width == 0
        && let Some(first) = ui
            .models
            .ar_own
            .row_data(0)
            .or(ui.models.ar_appears.row_data(0))
        && let Some(i) = loader.peek(&first.ckey, large)
    {
        app.set_ar_cover(i);
    }
    if app.get_pl_cover().size().width == 0
        && let Some(first) = ui.models.pl_tracks.row_data(0)
        && let Some(i) = loader.peek(&first.album_id, large)
    {
        app.set_pl_cover(i);
    }
}

// ------------------------------------------------------------------ actions

fn infos(tracks: &[Track]) -> Vec<TrackInfo> {
    tracks.iter().map(TrackInfo::from).collect()
}

pub fn list_tracks(ui: &Ui, list: &str) -> Vec<Track> {
    ui.st.borrow().lists.get(list).cloned().unwrap_or_default()
}

/// Replace the tracks behind a named list. Clears the Shift+click selection
/// when it was on this list — after a sort or reload those indices would
/// point at the wrong rows.
pub fn replace_list(ui: &Ui, list: &str, tracks: Vec<Track>) {
    if ui.app().get_sel_list().as_str() == list {
        ui.app().set_sel_list(Default::default());
    }
    ui.st.borrow_mut().lists.insert(list.into(), tracks);
}

fn context_for(ui: &Ui, list: &str) -> PlayContext {
    let app = ui.app();
    match list {
        "album" => PlayContext::Album(app.get_al_id().to_string()),
        "artist-top" => PlayContext::Artist(app.get_ar_name().to_string()),
        "composer" => PlayContext::Artist(app.get_cp_name().to_string()),
        "playlist" => PlayContext::Playlist(app.get_pl_id() as i64),
        _ => PlayContext::None,
    }
}

/// The track under a track menu has a composer to go to (library lists;
/// queue entries carry no composer).
pub fn menu_has_composer(ui: &Ui) -> bool {
    use slint::ComponentHandle;
    let tm = ui.window.global::<crate::TrackMenu>();
    let list = tm.get_list();
    list != "queue"
        && list_tracks(ui, &list)
            .get(tm.get_index().max(0) as usize)
            .is_some_and(|t| t.composer.as_deref().is_some_and(|c| !c.is_empty()))
}

pub fn track_activate(ui: &Rc<Ui>, list: &str, index: usize) {
    let tracks = list_tracks(ui, list);
    if tracks.is_empty() {
        return;
    }
    let ctx = context_for(ui, list);
    // Huge lists (all tracks, search): queue a window after the pick.
    let (slice, start) = if tracks.len() > 500 {
        let end = (index + 500).min(tracks.len());
        (&tracks[index..end], 0)
    } else {
        (&tracks[..], index)
    };
    ui.ctx.ctl.play_library_tracks(slice, start, ctx);
}

/// Contiguous selection `anchor..=end` on `sel_list`, when it matches `list`
/// and contains `index`; otherwise just `index`. `n` is the list length.
pub fn selection_indices(
    sel_list: &str,
    list: &str,
    anchor: i32,
    end: i32,
    index: usize,
    n: usize,
) -> Vec<usize> {
    if sel_list != list || n == 0 {
        return vec![index];
    }
    let a = anchor.max(0) as usize;
    let b = end.max(0) as usize;
    let (lo, hi) = (a.min(b), a.max(b));
    if index < lo || index > hi || lo >= n {
        return vec![index];
    }
    (lo..=hi.min(n - 1)).collect()
}

/// Indices of the contiguous Shift+click selection on `list`, when `index`
/// sits inside it; otherwise just `index`.
pub fn action_indices(ui: &Ui, list: &str, index: usize) -> Vec<usize> {
    let app = ui.app();
    selection_indices(
        app.get_sel_list().as_str(),
        list,
        app.get_sel_anchor(),
        app.get_sel_end(),
        index,
        list_tracks(ui, list).len(),
    )
}

/// Tracks a menu action should apply to: the whole selection when the
/// right-clicked row is selected, else that one row.
fn action_tracks(ui: &Ui, list: &str, index: usize) -> Vec<Track> {
    let tracks = list_tracks(ui, list);
    action_indices(ui, list, index)
        .into_iter()
        .filter_map(|i| tracks.get(i).cloned())
        .collect()
}

pub fn track_action(ui: &Rc<Ui>, list: &str, index: usize, action: &str) {
    // Queue entries: the index is the entry's id.
    if list == "queue" {
        return crate::plugin_menu::queue_action(ui, index as u64, action);
    }
    let tracks = list_tracks(ui, list);
    let Some(tr) = tracks.get(index).cloned() else {
        return;
    };
    let ctl = &ui.ctx.ctl;
    // Entries of a plugin playlist, edited on the service.
    if list == "browse" && matches!(action, "pl-remove" | "pl-up" | "pl-down") {
        return crate::plugins::entry_action(ui, index, action);
    }
    // Plugin tracks have no folder; their album and artist open from the
    // plugin, and their favourite lives on the service.
    if tr.is_plugin() {
        match action {
            "album" | "artist" => return crate::plugin_menu::track_nav(ui, &tr, action == "album"),
            "folder" => return,
            "fav" => return crate::plugin_favs::toggle(ui, &tr.path),
            "radio" => return crate::details::track_radio(ui, list, index),
            _ => {}
        }
    }
    match action {
        "play" => {
            let picked = action_tracks(ui, list, index);
            if picked.is_empty() {
                return;
            }
            if picked.len() == 1 {
                track_activate(ui, list, index);
            } else {
                ui.ctx
                    .ctl
                    .play_library_tracks(&picked, 0, context_for(ui, list));
            }
        }
        "next" => {
            let picked = action_tracks(ui, list, index);
            let n = picked.len();
            ctl.enqueue(infos(&picked), EnqueueAt::Next);
            ui.toast(
                if n <= 1 {
                    t("Will play next").to_string()
                } else {
                    crate::text::queued(n, true)
                },
                false,
            );
        }
        "queue" => {
            let picked = action_tracks(ui, list, index);
            let n = picked.len();
            ctl.enqueue(infos(&picked), EnqueueAt::End);
            ui.toast(
                if n <= 1 {
                    t("Added to the queue").to_string()
                } else {
                    crate::text::queued(n, false)
                },
                false,
            );
        }
        "album" => ui.navigate(Page::Album, &tr.album_id, true),
        "artist" => {
            let name = tr
                .album_artist
                .clone()
                .or(tr.artist.clone())
                .unwrap_or_default();
            ui.navigate(Page::Artist, &name, true);
        }
        "composer" => {
            if let Some(name) = tr.composer.as_deref().filter(|c| !c.is_empty()) {
                ui.navigate(Page::Composer, name, true);
            }
        }
        "fav" => {
            let fav = !ui.ctx.lib.is_favorite(&tr.path);
            ui.ctx.lib.set_favorite(&tr.path, fav);
            mark_fav(ui, &tr.path, fav);
            ui.toast(
                if fav {
                    t("Added to favorites")
                } else {
                    t("Removed from favorites")
                },
                false,
            );
        }
        "folder" => show_in_folder(&tr.path),
        "pl-remove" => {
            let id = ui.app().get_pl_id() as i64;
            let order = ui.st.borrow().pl_order.clone();
            // The rows as shown; each one's place in the playlist when sorted.
            let positions: Vec<usize> = action_indices(ui, list, index)
                .into_iter()
                .map(|i| order.get(i).copied().unwrap_or(i))
                .collect();
            ui.ctx.lib.remove_from_playlist(id, &positions);
            load_playlist(ui, id);
            refresh_playlists(ui);
            ui.app().set_sel_list(Default::default());
            ui.toast(t("Removed from the playlist"), false);
        }
        a if a.starts_with("pl:") => {
            let picked = action_tracks(ui, list, index);
            add_to_playlist(ui, &a[3..], &picked);
        }
        _ => {}
    }
}

/// How a track is stored in a playlist: a library file path, or a
/// `plugin://` URI. Empty / radio streams have none and cannot match.
pub fn playlist_key(tr: &Track) -> Option<&str> {
    (!tr.path.is_empty()).then_some(tr.path.as_str())
}

/// Split `tracks` into ones not yet in the playlist (`fresh`) and ones
/// whose key is already there (`dups`). A second copy of the same track
/// inside `tracks` counts as a duplicate of the first.
pub fn split_playlist_adds<'a>(
    tracks: &'a [Track],
    existing: &HashSet<String>,
) -> (Vec<&'a Track>, Vec<&'a Track>) {
    let mut seen = existing.clone();
    let mut fresh = Vec::new();
    let mut dups = Vec::new();
    for tr in tracks {
        match playlist_key(tr) {
            Some(k) if !seen.insert(k.to_string()) => dups.push(tr),
            _ => fresh.push(tr),
        }
    }
    (fresh, dups)
}

fn dup_dialog_body(name: &str, tracks: &[Track], dups: &[&Track]) -> String {
    let n = dups.len();
    let total = tracks.len();
    if total == 1 {
        let title = dups
            .first()
            .map(|t| t.title.as_str())
            .filter(|t| !t.is_empty())
            .unwrap_or("…");
        return tf(
            "“{title}” is already in “{name}”. Choose whether to add it again.",
            &[("title", title), ("name", name)],
        );
    }
    if n == total {
        return tf(
            "All {n} tracks are already in “{name}”. Choose whether to add them again.",
            &[("n", &n.to_string()), ("name", name)],
        );
    }
    tf(
        "{dup} of {total} tracks are already in “{name}”. Choose whether to skip them or add them again.",
        &[
            ("dup", &n.to_string()),
            ("total", &total.to_string()),
            ("name", name),
        ],
    )
}

/// Open the duplicate dialog, or commit at once when nothing overlaps.
pub fn offer_playlist_add(
    ui: &Ui,
    target: &str,
    name: &str,
    tracks: &[Track],
    existing: &HashSet<String>,
) {
    if tracks.is_empty() {
        return;
    }
    let (fresh, dups) = split_playlist_adds(tracks, existing);
    if dups.is_empty() {
        return commit_playlist_add(ui, target, tracks, name);
    }
    let body = dup_dialog_body(name, tracks, &dups);
    *ui.pending_pl_add.borrow_mut() = Some(PendingPlAdd {
        target: target.to_string(),
        name: name.to_string(),
        fresh: fresh.into_iter().cloned().collect(),
        all: tracks.to_vec(),
    });
    let app = ui.app();
    app.set_dup_dialog_body(body.into());
    app.set_dup_dialog_choice(0);
    app.set_dup_dialog_open(true);
}

/// Write `tracks` into the playlist named by `target` (local id, `new`, or
/// a plugin target key) with no further prompts. `empty_name` is shown when
/// `tracks` is empty after skipping duplicates.
pub fn commit_playlist_add(ui: &Ui, target: &str, tracks: &[Track], empty_name: &str) {
    if tracks.is_empty() {
        ui.toast(
            if empty_name.is_empty() {
                t("Nothing new to add").to_string()
            } else {
                tf("Nothing new to add to “{name}”", &[("name", empty_name)])
            },
            false,
        );
        return;
    }
    if let Some(t) = target.strip_prefix(crate::plugins::PL_TARGET) {
        return crate::plugins::commit_plugin_playlist_add(ui, t, tracks);
    }
    let lib = &ui.ctx.lib;
    let id = if target == "new" {
        lib.playlists()
            .into_iter()
            .max_by_key(|p| p.id)
            .map(|p| p.id)
    } else {
        target.parse().ok()
    };
    let Some(id) = id else { return };
    lib.add_infos_to_playlist(id, &infos(tracks));
    refresh_playlists(ui);
    let name = lib.playlist(id).map(|p| p.name).unwrap_or_default();
    ui.toast(format!("+ {name}"), false);
}

fn finish_dup_dialog(ui: &Ui, add_anyway: bool) {
    let Some(pending) = ui.pending_pl_add.borrow_mut().take() else {
        ui.app().set_dup_dialog_open(false);
        return;
    };
    ui.app().set_dup_dialog_open(false);
    let tracks = if add_anyway {
        pending.all.as_slice()
    } else {
        pending.fresh.as_slice()
    };
    commit_playlist_add(ui, &pending.target, tracks, &pending.name);
}

/// Append tracks (library files, or plugin tracks with their metadata).
pub fn add_to_playlist(ui: &Rc<Ui>, target: &str, tracks: &[Track]) {
    if let Some(t) = target.strip_prefix(crate::plugins::PL_TARGET) {
        return crate::plugins::add_to_playlist(ui, t, tracks);
    }
    let lib = &ui.ctx.lib;
    let id = if target == "new" {
        // The dialog just created it: the most recent playlist.
        lib.playlists()
            .into_iter()
            .max_by_key(|p| p.id)
            .map(|p| p.id)
    } else {
        target.parse().ok()
    };
    let Some(id) = id else { return };
    let name = lib.playlist(id).map(|p| p.name).unwrap_or_default();
    // A brand-new playlist is empty: no prompt.
    if target == "new" {
        return commit_playlist_add(ui, target, tracks, &name);
    }
    let existing = lib.playlist_entry_keys(id);
    offer_playlist_add(ui, target, &name, tracks, &existing);
}

fn mark_fav(ui: &Ui, path: &str, fav: bool) {
    for m in ui.models.track_models() {
        m.update_path(path, |r| std::mem::replace(&mut r.fav, fav) != fav);
    }
    crate::player::sync_fav(ui);
}

pub fn show_in_folder(path: &str) {
    // A cue track shows its audio file, a SACD track its image.
    let path = ricercar_core::meta::on_disk(std::path::Path::new(path)).to_path_buf();
    // A D-Bus round trip (and a file manager starting up) must not freeze
    // the window: talk to it from a thread.
    std::thread::spawn(move || {
        let dir = path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        // Prefer the FileManager1 service (selects the file), fall back to xdg-open.
        let uri = ricercar_core::meta::file_uri(&path);
        let ok = zbus::blocking::Connection::session()
            .and_then(|c| {
                c.call_method(
                    Some("org.freedesktop.FileManager1"),
                    "/org/freedesktop/FileManager1",
                    Some("org.freedesktop.FileManager1"),
                    "ShowItems",
                    &(vec![uri.as_str()], ""),
                )
            })
            .is_ok();
        if !ok {
            crate::sys::xdg_open(dir);
        }
    });
}

fn play_or_queue(ui: &Ui, tracks: &[Track], ctx: PlayContext, action: &str) {
    play_or_queue_infos(ui, infos(tracks), ctx, action);
}

/// Play, shuffle or queue (`next`, else at the end) a whole collection;
/// queuing says how many tracks went in.
pub fn play_or_queue_infos(ui: &Ui, infos: Vec<TrackInfo>, ctx: PlayContext, action: &str) {
    let ctl = &ui.ctx.ctl;
    let n = infos.len();
    match action {
        "play" => ctl.play_tracks(infos, 0, ctx),
        "shuffle" => ctl.play_shuffled(infos, ctx),
        "next" => {
            ctl.enqueue(infos, EnqueueAt::Next);
            ui.toast(crate::text::queued(n, true), false);
        }
        _ => {
            ctl.enqueue(infos, EnqueueAt::End);
            ui.toast(crate::text::queued(n, false), false);
        }
    }
}

pub fn album_action(ui: &Rc<Ui>, id: &str, action: &str) {
    if let Some((arg, _)) = crate::plugins::card_target(id) {
        return crate::plugins::card_action(ui, arg, action);
    }
    let lib = ui.ctx.lib.clone();
    let ctl = &ui.ctx.ctl;
    match action {
        "artist-radio" => return crate::details::artist_radio(ui),
        // The albums the artist page lists, plugin ones included.
        a if a.starts_with("artist-") && a != "artist-radio" => {
            return crate::plugins::artist_action(ui, id, &a["artist-".len()..]);
        }
        "genre-shuffle" => {
            let tracks: Vec<Track> = lib
                .genre_albums(id)
                .iter()
                .flat_map(|a| lib.album_tracks(&a.id))
                .collect();
            ctl.play_shuffled(infos(&tracks), PlayContext::Mix);
            return;
        }
        "composer-play" | "composer-shuffle" | "composer-queue" => {
            let tracks = lib.composer_tracks(id);
            if !tracks.is_empty() {
                let ctx = PlayContext::Artist(id.to_string());
                play_or_queue(ui, &tracks, ctx, &action["composer-".len()..]);
            }
            return;
        }
        _ => {}
    }
    // A local playlist (its page's header, a search tile): all its tracks,
    // from the library.
    if let Some(pid) = id.strip_prefix(PLAYLIST_CARD) {
        let pid: i64 = pid.parse().unwrap_or(0);
        if action == "export" {
            return export_playlist(ui, pid);
        }
        let (tracks, _) = sorted_playlist(ui, pid);
        if tracks.is_empty() {
            return;
        }
        return match action {
            "play" | "shuffle" | "next" | "queue" => {
                play_or_queue(ui, &tracks, PlayContext::Playlist(pid), action)
            }
            a if a.starts_with("pl:") => add_to_playlist(ui, &a[3..], &tracks),
            _ => {}
        };
    }
    let tracks = lib.album_tracks(id);
    if tracks.is_empty() {
        return;
    }
    let ctx = PlayContext::Album(id.to_string());
    if matches!(action, "play" | "shuffle" | "next" | "queue") {
        return play_or_queue(ui, &tracks, ctx, action);
    }
    match action {
        "artist" => {
            let name = lib.album(id).map(|a| a.artist).unwrap_or_default();
            ui.navigate(Page::Artist, &name, true);
        }
        "fav" => {
            let fav = !lib.album(id).map(|a| a.favorite).unwrap_or(false);
            lib.set_album_favorite(id, fav);
            if ui.app().get_al_id() == id {
                ui.app().set_al_fav(fav);
            }
            ui.toast(
                if fav {
                    t("Added to favorites")
                } else {
                    t("Removed from favorites")
                },
                false,
            );
        }
        "folder" => show_in_folder(&tracks[0].path),
        a if a.starts_with("pl:") => add_to_playlist(ui, &a[3..], &tracks),
        _ => {}
    }
}

/// Write a local playlist to `Playlists/<name>.m3u8` in the music folder.
fn export_playlist(ui: &Ui, id: i64) {
    let lib = ui.ctx.lib.clone();
    // Database reads and file writes stay off the UI thread.
    std::thread::spawn(move || {
        let name = lib.playlist(id).map(|p| p.name).unwrap_or_default();
        let dir = crate::sys::music_dir().join("Playlists");
        let safe: String = name
            .chars()
            .map(|c| if c == '/' { '-' } else { c })
            .collect();
        let dest = dir.join(format!("{safe}.m3u8"));
        let r = std::fs::create_dir_all(&dir).and_then(|()| lib.export_m3u(id, &dest));
        crate::app::post(move |ui| match r {
            Ok(()) => ui.toast(
                format!("{} {}", t("Playlist exported to"), dest.display()),
                false,
            ),
            Err(e) => ui.toast(e.to_string(), true),
        });
    });
}

pub fn wire(ui: &Rc<Ui>) {
    let app = ui.app();
    app.on_navigate(|page, arg| with_ui(|ui| ui.navigate(page, &arg, true)));
    app.on_back(|| with_ui(|ui| ui.back()));
    app.on_forward(|| with_ui(|ui| ui.forward()));
    app.on_album_activate(|id| {
        with_ui(|ui| {
            if let Some(pid) = id.strip_prefix(PLAYLIST_CARD) {
                return ui.navigate(Page::Playlist, pid, true);
            }
            match crate::plugins::card_target(&id) {
                Some((arg, false)) => ui.navigate(Page::Browse, arg, true),
                _ => ui.navigate(Page::Album, &id, true),
            }
        })
    });
    app.on_artist_activate(|name| with_ui(|ui| ui.navigate(Page::Artist, &name, true)));
    app.on_artist_browse(|arg| with_ui(|ui| crate::plugins::open_artist_arg(ui, &arg)));
    app.on_track_activate(|list, i| with_ui(|ui| track_activate(ui, &list, i.max(0) as usize)));
    app.on_track_action(|list, i, a| with_ui(|ui| track_action(ui, &list, i.max(0) as usize, &a)));
    app.on_album_action(|id, a| with_ui(|ui| album_action(ui, &id, &a)));
    app.on_visible(|list, first, last| {
        with_ui(|ui| visible(ui, &list, first.max(0) as usize, last.max(0) as usize))
    });
    app.on_albums_sort_changed(|| with_ui(load_albums));
    app.on_tracks_sort_changed(|| with_ui(|ui| load(ui, Page::Tracks, "")));
    app.on_playlist_sort_changed(|| {
        with_ui(|ui| {
            crate::app::save_state(ui);
            match ui.app().get_page() {
                Page::Playlist => {
                    let id = ui.app().get_pl_id() as i64;
                    load_playlist(ui, id);
                }
                Page::Browse => crate::plugins::sort_changed(ui),
                _ => {}
            }
        })
    });
    app.on_shuffle_all(|| {
        with_ui(|ui| {
            let tracks = ui.ctx.lib.random_tracks(300);
            ui.ctx.ctl.play_tracks(infos(&tracks), 0, PlayContext::Mix);
        })
    });
    app.on_search(|q: SharedString| {
        with_ui(|ui| {
            let q = q.trim().to_string();
            if q.is_empty() {
                if ui.app().get_page() == Page::Search {
                    ui.back();
                }
                return;
            }
            // Debounce: search after typing pauses for 150 ms.
            let serial = {
                let mut st = ui.st.borrow_mut();
                st.search_serial += 1;
                st.search_serial
            };
            slint::Timer::single_shot(std::time::Duration::from_millis(150), move || {
                with_ui(|ui| {
                    if ui.st.borrow().search_serial != serial {
                        return;
                    }
                    if ui.app().get_page() == Page::Search {
                        run_search(ui, &q);
                    } else {
                        ui.navigate(Page::Search, "", true);
                    }
                })
            });
        })
    });

    // playlists
    app.on_playlist_create(|name| {
        with_ui(|ui| {
            let name = name.trim();
            if name.is_empty() {
                return;
            }
            ui.ctx.lib.create_playlist(name);
            refresh_playlists(ui);
            ui.toast(t("Playlist created"), false);
        })
    });
    app.on_playlist_rename(|id, name| {
        with_ui(|ui| {
            ui.ctx.lib.rename_playlist(id as i64, name.trim());
            refresh_playlists(ui);
            load_playlist(ui, id as i64);
        })
    });
    app.on_playlist_delete(|id| {
        with_ui(|ui| {
            ui.ctx.lib.delete_playlist(id as i64);
            refresh_playlists(ui);
            ui.toast(t("Playlist deleted"), false);
            ui.navigate(Page::Home, "", true);
        })
    });
    app.on_playlist_play(|id, shuffle| {
        with_ui(|ui| {
            let (tracks, _) = sorted_playlist(ui, id as i64);
            let ctx = PlayContext::Playlist(id as i64);
            if shuffle {
                ui.ctx.ctl.play_shuffled(infos(&tracks), ctx);
            } else {
                ui.ctx.ctl.play_tracks(infos(&tracks), 0, ctx);
            }
        })
    });
    app.on_playlist_export(|id| with_ui(|ui| export_playlist(ui, id as i64)));
    app.on_playlist_import(|| {
        std::thread::spawn(|| {
            let file = rfd::FileDialog::new()
                .add_filter("M3U", &["m3u", "m3u8"])
                .pick_file();
            if let Some(f) = file {
                crate::app::post(move |ui| match ui.ctx.lib.import_m3u(&f) {
                    Ok(id) => {
                        refresh_playlists(ui);
                        ui.toast(t("Playlist imported"), false);
                        ui.navigate(Page::Playlist, &id.to_string(), true);
                    }
                    Err(e) => ui.toast(format!("{}: {e}", t("Could not open the file")), true),
                });
            }
        });
    });
    app.on_show_in_folder(|p| show_in_folder(&p));
    app.on_open_url(|u| crate::sys::xdg_open(u.as_str()));
    app.on_quit(|| {
        let _ = slint::quit_event_loop();
    });
    app.on_dup_dialog_confirm(|| {
        with_ui(|ui| {
            let add_anyway = ui.app().get_dup_dialog_choice() == 1;
            finish_dup_dialog(ui, add_anyway);
        })
    });
    app.on_dup_dialog_cancel(|| {
        with_ui(|ui| {
            ui.pending_pl_add.borrow_mut().take();
            ui.app().set_dup_dialog_open(false);
        })
    });
    refresh_playlists(ui);
    app.set_track_menu(ModelRc::default());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tr(path: &str, title: &str) -> Track {
        Track {
            path: path.into(),
            uri: path.into(),
            title: title.into(),
            ..Default::default()
        }
    }

    #[test]
    fn split_playlist_adds_keeps_only_new_keys() {
        let existing = HashSet::from(["/m/a.flac".into(), "plugin://demo/track%2F1".into()]);
        let tracks = [
            tr("/m/a.flac", "Old"),
            tr("/m/b.flac", "New"),
            tr("plugin://demo/track%2F1", "Demo"),
            tr("plugin://demo/track%2F2", "Other"),
            tr("/m/b.flac", "New again"),
        ];
        let (fresh, dups) = split_playlist_adds(&tracks, &existing);
        let fresh_titles: Vec<&str> = fresh.iter().map(|t| t.title.as_str()).collect();
        let dup_titles: Vec<&str> = dups.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(fresh_titles, ["New", "Other"]);
        assert_eq!(dup_titles, ["Old", "Demo", "New again"]);
    }

    #[test]
    fn local_playlists_blend_library_and_plugin_keys() {
        // A local playlist stores each source by its own key: the same
        // title from two services is not a duplicate of the other.
        let existing = HashSet::from(["plugin://alpha/track%2Fa".into()]);
        let tracks = [
            tr("plugin://alpha/track%2Fa", "Same title"),
            tr("plugin://beta/track%2Fa", "Same title"),
            tr("/m/same.flac", "Same title"),
        ];
        let (fresh, dups) = split_playlist_adds(&tracks, &existing);
        assert_eq!(dups.len(), 1);
        assert_eq!(fresh.len(), 2);
        assert!(fresh.iter().any(|t| t.path.starts_with("plugin://beta/")));
        assert!(fresh.iter().any(|t| t.path == "/m/same.flac"));
    }

    #[test]
    fn selection_is_the_range_when_the_row_is_inside() {
        assert_eq!(
            selection_indices("album", "album", 2, 5, 4, 10),
            [2, 3, 4, 5]
        );
        assert_eq!(
            selection_indices("album", "album", 5, 2, 3, 10),
            [2, 3, 4, 5]
        );
        assert_eq!(selection_indices("album", "album", 1, 1, 1, 3), [1]);
    }

    #[test]
    fn selection_falls_back_outside_the_range_or_list() {
        assert_eq!(selection_indices("album", "tracks", 0, 3, 1, 10), [1]);
        assert_eq!(selection_indices("album", "album", 0, 3, 7, 10), [7]);
        assert_eq!(selection_indices("", "album", 0, 3, 1, 10), [1]);
        assert_eq!(
            selection_indices("album", "album", 0, 9, 0, 4),
            [0, 1, 2, 3]
        );
    }

    #[test]
    fn discography_puts_the_newest_year_first() {
        let mut years = ["2019", "", "2024", "2021"];
        years.sort_by_key(|y| std::cmp::Reverse(album_year(y)));
        assert_eq!(years, ["2024", "2021", "2019", ""]);
    }
}
