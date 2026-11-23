//! ContentDirectory client: browse a MediaServer's own tree.

use std::net::Ipv4Addr;

use quick_xml::Reader;
use quick_xml::events::Event;
use ricercar_core::TrackInfo;

use crate::control::{self, SoapError};
use crate::didl;
use crate::disco::Service;
use crate::xml;

/// Entries asked per `Browse` (servers may return fewer).
pub const PAGE: u32 = 100;

#[derive(Debug, Clone, PartialEq)]
pub struct Container {
    pub id: String,
    pub title: String,
    /// `upnp:class`, e.g. `object.container.album.musicAlbum`.
    pub class: String,
    pub child_count: Option<u32>,
    pub art: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    Container(Container),
    /// An audio item: `info.uri` is the `res` of the original file.
    Track {
        id: String,
        info: Box<TrackInfo>,
    },
}

/// One answer of `Browse`.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub entries: Vec<Entry>,
    /// Items the server returned (video and pictures included, they are
    /// not in `entries`): the next `StartingIndex` is this much further.
    pub returned: u32,
    pub total: u32,
}

fn class_of(fragment: &str) -> String {
    fragment
        .split_once("class>")
        .and_then(|(_, r)| r.split('<').next())
        .unwrap_or("")
        .trim()
        .to_string()
}

/// The containers and audio items of a DIDL-Lite listing, in order, and how
/// many objects it held.
pub fn parse_listing(didl_text: &str) -> (Vec<Entry>, u32) {
    let mut reader = Reader::from_str(didl_text);
    let mut out = Vec::new();
    let mut objects = 0u32;
    // (is container, id, childCount, start offset) of the open object.
    let mut open: Option<(bool, String, Option<u32>, usize)> = None;
    loop {
        let before = reader.buffer_position() as usize;
        match reader.read_event() {
            Ok(ev @ (Event::Start(_) | Event::Empty(_))) => {
                let (empty, e) = match &ev {
                    Event::Start(e) => (false, e),
                    Event::Empty(e) => (true, e),
                    _ => continue,
                };
                if !matches!(e.local_name().as_ref(), "item" | "container") {
                    continue;
                }
                let container = e.local_name().as_ref() == "container";
                let attr = |k: &str| {
                    e.attributes()
                        .flatten()
                        .find(|a| a.key.local_name().as_ref() == k)
                        .map(|a| xml::attr_value(&a))
                };
                let (id, count) = (
                    attr("id").unwrap_or_default(),
                    attr("childCount").and_then(|c| c.parse().ok()),
                );
                if !empty {
                    open = Some((container, id, count, before));
                } else {
                    objects += 1;
                    if container {
                        out.push(Entry::Container(Container {
                            id,
                            title: String::new(),
                            class: String::new(),
                            child_count: count,
                            art: None,
                        }));
                    }
                }
            }
            Ok(Event::End(e)) if matches!(e.local_name().as_ref(), "item" | "container") => {
                let end = reader.buffer_position() as usize;
                if let Some((container, id, count, start)) = open.take() {
                    objects += 1;
                    let frag = &didl_text[start..end];
                    let class = class_of(frag);
                    let Some(info) = didl::parse_didl("", frag) else {
                        continue;
                    };
                    if container {
                        out.push(Entry::Container(Container {
                            id,
                            title: info.title,
                            class,
                            child_count: count,
                            art: info.cover,
                        }));
                    } else if class.starts_with("object.item.audioItem") && !info.uri.is_empty() {
                        out.push(Entry::Track {
                            id,
                            info: Box::new(info),
                        });
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    (out, objects)
}

fn page_of(out: &[(String, String)]) -> Page {
    let (entries, objects) = parse_listing(control::out(out, "Result"));
    let num = |k: &str| control::out(out, k).trim().parse().unwrap_or(0);
    Page {
        entries,
        // A server that does not say how many it returned: what we found.
        returned: control::out(out, "NumberReturned")
            .trim()
            .parse()
            .unwrap_or(objects),
        total: num("TotalMatches"),
    }
}

/// `Browse` with `BrowseDirectChildren`: `count` children of `id` from `start`.
pub fn children(
    bind: Option<Ipv4Addr>,
    cd: &Service,
    id: &str,
    start: u32,
    count: u32,
) -> Result<Page, SoapError> {
    let (start, count) = (start.to_string(), count.to_string());
    let out = control::call(
        bind,
        cd,
        "Browse",
        &[
            ("ObjectID", id),
            ("BrowseFlag", "BrowseDirectChildren"),
            ("Filter", "*"),
            ("StartingIndex", &start),
            ("RequestedCount", &count),
            ("SortCriteria", ""),
        ],
    )?;
    Ok(page_of(&out))
}

/// `Browse` with `BrowseMetadata`: the object `id` itself.
pub fn metadata(
    bind: Option<Ipv4Addr>,
    cd: &Service,
    id: &str,
) -> Result<Option<Entry>, SoapError> {
    let out = control::call(
        bind,
        cd,
        "Browse",
        &[
            ("ObjectID", id),
            ("BrowseFlag", "BrowseMetadata"),
            ("Filter", "*"),
            ("StartingIndex", "0"),
            ("RequestedCount", "1"),
            ("SortCriteria", ""),
        ],
    )?;
    Ok(page_of(&out).entries.into_iter().next())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LISTING: &str = r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" xmlns:dlna="urn:schemas-dlna-org:metadata-1-0/"><container id="1$5" parentID="1" restricted="1" childCount="12"><dc:title>Abbey &amp; Road</dc:title><upnp:class>object.container.album.musicAlbum</upnp:class><upnp:albumArtURI dlna:profileID="JPEG_TN">http://h:8200/AlbumArt/1-1.jpg</upnp:albumArtURI></container><container id="64$2" parentID="64" restricted="1" childCount="0"/><item id="1$5$1" parentID="1$5" restricted="1"><dc:title>Come Together</dc:title><upnp:artist>The Beatles</upnp:artist><upnp:album>Abbey Road</upnp:album><upnp:class>object.item.audioItem.musicTrack</upnp:class><res size="1000" duration="0:04:20.000" sampleFrequency="44100" bitsPerSample="16" protocolInfo="http-get:*:audio/L16;rate=44100;channels=2:DLNA.ORG_PN=LPCM;DLNA.ORG_CI=1">http://h:8200/MediaItems/1.lpcm</res><res size="30000000" duration="0:04:20.000" sampleFrequency="96000" bitsPerSample="24" protocolInfo="http-get:*:audio/x-flac:DLNA.ORG_OP=01;DLNA.ORG_CI=0">http://h:8200/MediaItems/1.flac</res></item><item id="3$1" parentID="3"><dc:title>Holiday</dc:title><upnp:class>object.item.videoItem</upnp:class><res protocolInfo="http-get:*:video/mp4:*">http://h:8200/MediaItems/9.mp4</res></item></DIDL-Lite>"#;

    #[test]
    fn listing_keeps_containers_and_audio_and_counts_everything() {
        let (entries, objects) = parse_listing(LISTING);
        assert_eq!(objects, 4);
        assert_eq!(entries.len(), 3);
        let Entry::Container(c) = &entries[0] else {
            panic!()
        };
        assert_eq!(
            (c.id.as_str(), c.title.as_str(), c.child_count),
            ("1$5", "Abbey & Road", Some(12))
        );
        assert_eq!(c.art.as_deref(), Some("http://h:8200/AlbumArt/1-1.jpg"));
        assert_eq!(c.class, "object.container.album.musicAlbum");
        assert!(matches!(&entries[1], Entry::Container(c) if c.id == "64$2"));
        let Entry::Track { id, info } = &entries[2] else {
            panic!()
        };
        assert_eq!(id, "1$5$1");
        // The original file, not the LPCM conversion listed first.
        assert_eq!(info.uri, "http://h:8200/MediaItems/1.flac");
        assert_eq!(info.codec.as_deref(), Some("FLAC"));
        assert_eq!((info.sample_rate, info.bits), (Some(96_000), Some(24)));
        assert_eq!(info.artist.as_deref(), Some("The Beatles"));
        assert_eq!(info.duration_ms, 260_000);
    }

    #[test]
    fn res_choice_ignores_conversions() {
        let item = |res: &str| {
            format!(
                "<DIDL-Lite><item id=\"1\"><dc:title>t</dc:title><upnp:class>object.item.audioItem.musicTrack</upnp:class>{res}</item></DIDL-Lite>"
            )
        };
        let pick = |res: &str| match parse_listing(&item(res)).0.remove(0) {
            Entry::Track { info, .. } => info.uri,
            _ => panic!(),
        };
        // Only a conversion listed: still playable.
        assert_eq!(
            pick("<res protocolInfo=\"http-get:*:audio/mpeg:DLNA.ORG_CI=1\">http://h/a.mp3</res>"),
            "http://h/a.mp3"
        );
        // Raw PCM beside the original, whatever the order.
        assert_eq!(
            pick(
                "<res protocolInfo=\"http-get:*:audio/L16;rate=44100:*\">http://h/a.l16</res><res protocolInfo=\"http-get:*:audio/flac:*\">http://h/a.flac</res>"
            ),
            "http://h/a.flac"
        );
        // Not an HTTP resource: skipped for one that is.
        assert_eq!(
            pick(
                "<res protocolInfo=\"rtsp-rtp-udp:*:audio/mpeg:*\">rtsp://h/a</res><res protocolInfo=\"http-get:*:audio/flac:*\">http://h/a.flac</res>"
            ),
            "http://h/a.flac"
        );
    }
}
