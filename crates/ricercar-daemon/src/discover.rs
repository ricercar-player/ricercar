//! Devices found on the network: DLNA media servers (browsable sources) and
//! UPnP renderers (outputs).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::Duration;

use ricercar_core::plugin::PluginHost;
use ricercar_core::{Controller, config::Config};
use ricercar_upnp::Device;

use crate::Network;

/// Pause between two searches.
const EVERY: Duration = Duration::from_secs(30);
/// Searches a device may miss before it is dropped (UDP gets lost).
const GRACE: u8 = 2;

/// A renderer found, as the output list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RendererInfo {
    /// The device name (`audio.device`) that selects it.
    pub output: String,
    pub name: String,
    /// Maker and model.
    pub detail: String,
}

pub struct Discovery {
    /// Devices of the last searches, with the searches missed since.
    found: RwLock<Vec<(Device, u8)>>,
    rev: AtomicU64,
    /// Renderers shown without a device behind them (the headless tours).
    seeded: RwLock<Vec<RendererInfo>>,
    wake: (Mutex<bool>, Condvar),
    ctl: Arc<Controller>,
    plugins: PluginHost,
    config: Arc<RwLock<Config>>,
    network: Arc<Network>,
    /// A renderer is being connected.
    connecting: AtomicBool,
    quit: Arc<AtomicBool>,
    disabled: bool,
}

impl Discovery {
    pub(crate) fn start(
        ctl: Arc<Controller>,
        plugins: PluginHost,
        config: Arc<RwLock<Config>>,
        network: Arc<Network>,
        quit: Arc<AtomicBool>,
        disabled: bool,
    ) -> Arc<Discovery> {
        let d = Arc::new(Discovery {
            found: RwLock::new(Vec::new()),
            rev: AtomicU64::new(0),
            seeded: RwLock::new(Vec::new()),
            wake: (Mutex::new(false), Condvar::new()),
            ctl,
            plugins,
            config,
            network,
            connecting: AtomicBool::new(false),
            quit,
            disabled,
        });
        let me = d.clone();
        let _ = std::thread::Builder::new()
            .name("ricercar-discovery".into())
            .spawn(move || me.run());
        d
    }

    /// Search again now.
    pub fn refresh(&self) {
        *self.wake.0.lock().unwrap() = true;
        self.wake.1.notify_all();
    }

    /// Renderers found, in the order of their names.
    pub fn renderers(&self) -> Vec<RendererInfo> {
        let mut v = self.seeded.read().unwrap().clone();
        v.extend(self.devices().iter().map(|d| {
            RendererInfo {
                output: ricercar_upnp::renderer_output(d),
                name: d.name.clone(),
                detail: [d.manufacturer.as_str(), d.model.as_str()]
                    .iter()
                    .filter(|p| !p.is_empty())
                    .copied()
                    .collect::<Vec<_>>()
                    .join(" "),
            }
        }));
        v
    }

    /// Show these renderers though no device answers (the headless tours).
    pub fn seed(&self, renderers: Vec<RendererInfo>) {
        *self.seeded.write().unwrap() = renderers;
        self.rev.fetch_add(1, Ordering::SeqCst);
    }

    fn devices(&self) -> Vec<Device> {
        let mut v: Vec<Device> = self
            .found
            .read()
            .unwrap()
            .iter()
            .filter(|(d, _)| d.is_renderer())
            .map(|(d, _)| d.clone())
            .collect();
        v.sort_by_key(|d| d.name.to_lowercase());
        v
    }

    /// Changes whenever the list of devices does.
    pub fn revision(&self) -> u64 {
        self.rev.load(Ordering::SeqCst)
    }

    fn run(self: Arc<Self>) {
        while !self.quit.load(Ordering::Relaxed) {
            let net = self.config.read().unwrap().network.clone();
            let devices = if self.disabled || !net.discover {
                Vec::new()
            } else {
                ricercar_upnp::scan(&net.interface, &net.devices).unwrap_or_else(|e| {
                    tracing::info!("device search: {e}");
                    Vec::new()
                })
            };
            if self.merge(devices) {
                let servers: Vec<Device> = self
                    .found
                    .read()
                    .unwrap()
                    .iter()
                    .map(|(d, _)| d.clone())
                    .collect();
                self.plugins
                    .set_builtin(ricercar_upnp::server_sources(&servers));
                self.rev.fetch_add(1, Ordering::SeqCst);
            }
            self.connect_chosen();
            let (lock, cv) = &self.wake;
            let mut woken = lock.lock().unwrap();
            if !*woken {
                woken = cv.wait_timeout(woken, EVERY).unwrap().0;
            }
            *woken = false;
        }
    }

    /// Fold a search into the list; whether the list changed.
    fn merge(&self, now: Vec<Device>) -> bool {
        let mut list = self.found.write().unwrap();
        let before: Vec<Device> = list.iter().map(|(d, _)| d.clone()).collect();
        let mut next: Vec<(Device, u8)> = now.into_iter().map(|d| (d, 0)).collect();
        for (d, missed) in list.iter() {
            if !next.iter().any(|(n, _)| n.udn == d.udn) && *missed < GRACE {
                next.push((d.clone(), missed + 1));
            }
        }
        // Answers come in any order: the same devices are the same list.
        next.sort_by_key(|(d, _)| (d.name.to_lowercase(), d.udn.clone()));
        let after: Vec<Device> = next.iter().map(|(d, _)| d.clone()).collect();
        *list = next;
        before != after
    }

    /// The output chosen in the settings is a renderer: play on it once it
    /// is found (at start, or when it is switched on).
    fn connect_chosen(self: &Arc<Self>) {
        let wanted = self.config.read().unwrap().audio.device.clone();
        if wanted.starts_with("upnp:") {
            self.use_output(&wanted);
        }
    }

    /// Make the controller play on the renderer called `output`
    /// (`upnp:<udn>`), off the calling thread. Nothing happens when it is
    /// already the output or has not been found.
    pub fn use_output(self: &Arc<Self>, output: &str) {
        if self.ctl.device_name() == output {
            return;
        }
        let Some(dev) = self
            .devices()
            .into_iter()
            .find(|d| ricercar_upnp::renderer_output(d) == output)
        else {
            return;
        };
        let serve = self
            .network
            .handle
            .read()
            .unwrap()
            .as_ref()
            .map(|h| h.serve());
        let Some(serve) = serve else {
            tracing::warn!("{}: the UPnP services are not running", dev.name);
            return;
        };
        if self.connecting.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = self.clone();
        let output = output.to_string();
        let spawned = std::thread::Builder::new()
            .name("ricercar-upnp-connect".into())
            .spawn(move || {
                match ricercar_upnp::connect_renderer(&dev, &me.ctl, serve) {
                    Ok(r) => {
                        tracing::info!("playing on {}", dev.name);
                        me.ctl.set_device_with(&output, r.handle, r.volume);
                    }
                    Err(e) => tracing::warn!("{}: {e}", dev.name),
                }
                me.connecting.store(false, Ordering::SeqCst);
            });
        if spawned.is_err() {
            self.connecting.store(false, Ordering::SeqCst);
        }
    }
}
