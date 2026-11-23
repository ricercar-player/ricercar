//! A DLNA MediaServer as a browsable source of the player: its own tree,
//! page by page, answering the plugin protocol's browse and resolve calls
//! in process (`ricercar_core::plugin::Builtin`).

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::Mutex;

use serde_json::{Value, json};

use ricercar_core::TrackInfo;
use ricercar_core::plugin::{Builtin, Format, Item, ItemKind, PluginError};

use crate::control::SoapError;
use crate::disco::{CONTENT_DIRECTORY, Device, Service};
use crate::dlna::{self, Container, Entry};

pub struct ServerSource {
    cd: Service,
    bind: Option<Ipv4Addr>,
    /// Per container: (items listed so far, the server's index after them).
    /// Video and pictures are not listed, so the two differ.
    cursor: Mutex<HashMap<String, (usize, u32)>>,
}

impl ServerSource {
    pub fn new(dev: &Device) -> Option<ServerSource> {
        Some(ServerSource {
            cd: dev.service(CONTENT_DIRECTORY)?.clone(),
            bind: dev.via,
            cursor: Mutex::new(HashMap::new()),
        })
    }
}

/// Id of the source for a server: valid as a plugin id, stable across runs.
pub fn source_id(udn: &str) -> String {
    let tail: String = udn
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .take(16)
        .collect();
    format!("dlna-{tail}")
}

fn kind_of(class: &str) -> ItemKind {
    if class.contains("musicAlbum") {
        ItemKind::Album
    } else if class.contains("playlistContainer") {
        ItemKind::Playlist
    } else if class.contains("musicArtist") {
        ItemKind::Artist
    } else {
        ItemKind::Folder
    }
}

fn container_item(c: &Container) -> Item {
    Item {
        reference: c.id.clone(),
        kind: kind_of(&c.class),
        title: c.title.clone(),
        track_count: c.child_count,
        art: c.art.clone(),
        ..Default::default()
    }
}

fn track_item(id: &str, t: &TrackInfo) -> Item {
    Item {
        reference: id.to_string(),
        kind: ItemKind::Track,
        title: t.title.clone(),
        artist: t.artist.clone(),
        album: t.album.clone(),
        album_artist: t.album_artist.clone(),
        track_no: t.track_no,
        year: t.year,
        genre: t.genre.clone(),
        duration_ms: (t.duration_ms > 0).then_some(t.duration_ms),
        art: t.cover.clone(),
        format: Some(Format {
            sample_rate: t.sample_rate,
            bits: t.bits,
            channels: None,
            codec: t.codec.clone(),
        }),
        ..Default::default()
    }
}

fn item_of(e: &Entry) -> Item {
    match e {
        Entry::Container(c) => container_item(c),
        Entry::Track { id, info } => track_item(id, info),
    }
}

fn fail(e: SoapError) -> PluginError {
    match e {
        // 701 no such object, 710 no such container.
        SoapError::Upnp {
            code: 701 | 710, ..
        } => PluginError::NotFound,
        SoapError::Io(_) | SoapError::Http(_) => PluginError::Network,
        e => PluginError::Other {
            code: -32603,
            message: e.to_string(),
        },
    }
}

fn param<'a>(p: &'a Value, k: &str) -> &'a str {
    p.get(k).and_then(Value::as_str).unwrap_or("")
}

impl ServerSource {
    fn list(&self, id: &str, offset: usize, limit: usize) -> Result<Value, PluginError> {
        let start = match offset {
            0 => 0,
            _ => self
                .cursor
                .lock()
                .unwrap()
                .get(id)
                .filter(|c| c.0 == offset)
                .map_or(offset as u32, |c| c.1),
        };
        let count = (limit as u32).clamp(1, dlna::PAGE);
        let page = dlna::children(self.bind, &self.cd, id, start, count).map_err(fail)?;
        let next = start + page.returned;
        let items: Vec<Item> = page.entries.iter().map(item_of).collect();
        let more = page.returned > 0 && next < page.total;
        {
            let mut cur = self.cursor.lock().unwrap();
            if cur.len() > 64 {
                cur.clear();
            }
            cur.insert(id.to_string(), (offset + items.len(), next));
        }
        Ok(json!({"items": items, "total": page.total, "has_more": more}))
    }

    fn entry(&self, id: &str) -> Result<Entry, PluginError> {
        dlna::metadata(self.bind, &self.cd, id)
            .map_err(fail)?
            .ok_or(PluginError::NotFound)
    }
}

impl Builtin for ServerSource {
    fn call(&self, method: &str, params: Value) -> Result<Value, PluginError> {
        match method {
            "browse.root" => {
                let page = dlna::children(self.bind, &self.cd, "0", 0, dlna::PAGE).map_err(fail)?;
                let sections: Vec<Item> = page
                    .entries
                    .iter()
                    .filter(|e| matches!(e, Entry::Container(_)))
                    .map(item_of)
                    .collect();
                Ok(json!({ "sections": sections }))
            }
            "browse.list" => {
                let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(100);
                let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0);
                self.list(param(&params, "ref"), offset as usize, limit as usize)
            }
            "item.get" => Ok(json!(item_of(&self.entry(param(&params, "ref"))?))),
            "track.resolve" => match self.entry(param(&params, "ref"))? {
                Entry::Track { info, .. } => Ok(json!({
                    "url": info.uri,
                    "duration_ms": (info.duration_ms > 0).then_some(info.duration_ms),
                    "format": {"sample_rate": info.sample_rate, "bits": info.bits, "codec": info.codec},
                })),
                Entry::Container(_) => Err(PluginError::Unavailable),
            },
            _ => Err(PluginError::Other {
                code: -32601,
                message: format!("{method}: method not found"),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::soap;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// A MediaServer on loopback with a folder of `n` audio items and a
    /// video in the middle (index 2), `PAGE`-independent paging.
    fn fake_server(n: usize) -> (Service, std::thread::JoinHandle<()>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let svc = Service {
            kind: "urn:schemas-upnp-org:service:ContentDirectory:1".into(),
            control: format!("http://{}/ctl", l.local_addr().unwrap()),
            events: String::new(),
        };
        let t = std::thread::spawn(move || {
            // Objects of the folder: audio items, a video at index 2.
            let objects: Vec<String> = (0..n)
                .map(|i| {
                    if i == 2 {
                        "<item id=\"v\"><dc:title>clip</dc:title><upnp:class>object.item.videoItem</upnp:class><res protocolInfo=\"http-get:*:video/mp4:*\">http://h/v.mp4</res></item>".to_string()
                    } else {
                        format!("<item id=\"t{i}\"><dc:title>Track {i}</dc:title><upnp:class>object.item.audioItem.musicTrack</upnp:class><res protocolInfo=\"http-get:*:audio/flac:*\">http://h/{i}.flac</res></item>")
                    }
                })
                .collect();
            for _ in 0..3 {
                let Ok((mut c, _)) = l.accept() else { return };
                let mut buf = vec![0u8; 8192];
                let k = c.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..k]).into_owned();
                let (_, args) =
                    soap::parse(req.split("\r\n\r\n").nth(1).unwrap().as_bytes()).unwrap();
                let a = soap::Args(args);
                let (s, cnt): (usize, usize) = (
                    a.num("StartingIndex").unwrap(),
                    a.num("RequestedCount").unwrap(),
                );
                let slice = &objects[s.min(n)..(s + cnt.min(3)).min(n)];
                let didl = format!("<DIDL-Lite>{}</DIDL-Lite>", slice.concat());
                let body = soap::response_body(
                    "Browse",
                    "urn:schemas-upnp-org:service:ContentDirectory:1",
                    &[
                        ("Result", &didl),
                        ("NumberReturned", &slice.len().to_string()),
                        ("TotalMatches", &n.to_string()),
                    ],
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                c.write_all(resp.as_bytes()).unwrap();
            }
        });
        (svc, t)
    }

    #[test]
    fn paging_follows_the_servers_index_past_skipped_video() {
        let (cd, t) = fake_server(7);
        let src = ServerSource {
            cd,
            bind: None,
            cursor: Mutex::new(HashMap::new()),
        };
        let titles = |v: &Value| -> Vec<String> {
            v["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["title"].as_str().unwrap().to_string())
                .collect()
        };
        // The server hands out three objects a page, whatever is asked.
        let p1 = src.list("f", 0, 100).unwrap();
        assert_eq!(titles(&p1), ["Track 0", "Track 1"]);
        assert_eq!(p1["has_more"], true);
        // The player asks from the number of items it holds (2): the
        // server's index is 3, not 2 (the video was skipped).
        let p2 = src.list("f", 2, 100).unwrap();
        assert_eq!(titles(&p2), ["Track 3", "Track 4", "Track 5"]);
        let p3 = src.list("f", 5, 100).unwrap();
        assert_eq!(titles(&p3), ["Track 6"]);
        assert_eq!(p3["has_more"], false);
        t.join().unwrap();
    }

    #[test]
    fn ids_are_valid_plugin_ids() {
        let id = source_id("4D696E69-444C-164E-9D41-001122334455");
        assert_eq!(id, "dlna-4d696e69444c164e");
        assert!(ricercar_core::config::PluginConfig::valid_id(&id));
    }
}
