//! `AppState`: everything the controller knows, owned by the actor alone.
//!
//! - [`Desired`] is what the user asked for. It's the part that gets saved ([`crate::persist`]), and it
//!   survives devices and apps coming and going: an unplugged output stays selected and plays
//!   again when it's back.
//! - [`Observed`] is what's true right now, rebuilt at runtime from Windows (C4), the driver
//!   (C5) and the engine (C3). Never persisted.
//!
//! Keys are the stable ones from `sb_shared::ui` (endpoint IDs, executable paths), never
//! names, indices or PIDs.

use sb_shared::ui::{
    AppKey, ClipId, ClipSettings, DeviceKey, EngineStatus, Flow, Level, SettingsView, Sink, Source, SystemInput,
};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

#[derive(Debug, Clone, Default)]
pub struct AppState {
    pub desired: Desired,
    pub observed: Observed,
    /// Version of the last graph compiled from this state; bumped when the graph's shape
    /// changes (a param change keeps it).
    pub graph_version: u64,
}

/// What the user wants.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Desired {
    /// Where the PC's sound enters the mix.
    pub system_input: Option<SystemInput>,
    /// Interface 1: leave Windows' default output alone. Normally (`false`) the controller makes
    /// the device feeding the system input (the cable's input) the default while the engine
    /// runs, so the PC's sound comes in; see [`crate::defaults`].
    pub keep_windows_default: bool,
    /// Interface 1: every output the system input plays to.
    pub outputs: BTreeSet<DeviceKey>,
    pub master: Level,
    /// Per-app levels set here (Windows session volumes, so 0 to 1): applied to the app's
    /// sessions, now and at its next launch. A change made in Windows is followed. Apps without
    /// an entry keep whatever Windows has.
    pub app_levels: BTreeMap<AppKey, Level>,
    /// Interface 2: each app's outputs. Only apps with an endpoint (`app_endpoints`) play.
    pub app_routes: BTreeMap<AppKey, BTreeSet<DeviceKey>>,
    /// The driver endpoint each app is routed into (Windows sends the app there; C5).
    pub app_endpoints: BTreeMap<AppKey, u32>,
    /// Interface 3: the routing matrix, gain per connection.
    pub matrix: BTreeMap<(Source, Sink), f32>,
    pub clips: BTreeMap<ClipId, ClipDef>,
    /// The next clip id handed out (ids are never reused).
    pub next_clip: u32,
    /// Devices referred to above, as last seen, so an absent one still has a name and a flow.
    pub known_devices: BTreeMap<DeviceKey, DeviceInfo>,
    /// Apps referred to above, by last seen name.
    pub known_apps: BTreeMap<AppKey, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClipDef {
    pub path: String,
    pub settings: ClipSettings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub name: String,
    pub flow: Flow,
}

/// What's true right now.
#[derive(Debug, Clone, PartialEq)]
pub struct Observed {
    /// Devices plugged in and enabled.
    pub devices: BTreeMap<DeviceKey, DeviceInfo>,
    /// Running apps with audio sessions, by app; an app can have several.
    pub sessions: BTreeMap<AppKey, AppSessions>,
    pub engine: EngineStatus,
    /// Clips with voices playing (from the engine's `ClipEnded` and our triggers, C3).
    pub playing: BTreeSet<ClipId>,
    /// The driver, and its endpoints by id (slot) (C5, D7).
    pub driver: DriverStatus,
    pub endpoints: BTreeMap<u32, PoolEndpoint>,
    /// Endpoint slots the driver has: IDs are `0..driver_slots` (0 until it's connected).
    pub driver_slots: u32,
    /// The device instance path behind each Windows audio endpoint that has one (the
    /// driver's endpoints do): how an endpoint is matched to its Windows device.
    pub device_parents: BTreeMap<DeviceKey, String>,
    /// Whether Windows lets the controller pick an app's output (`IAudioPolicyConfigFactory`);
    /// `None` until the COM thread has looked.
    pub app_routing: Option<bool>,
    /// Render devices whose sound comes back in somewhere: a cable's input reappears on its
    /// output, a driver endpoint in the mix. Playing into one from its own source loops.
    pub loopbacks: BTreeMap<DeviceKey, Loopback>,
    /// Devices Windows lists but the engine couldn't keep open (`DeviceLost`): left out of
    /// the graph until `retry_at`, then tried again.
    pub failed: BTreeMap<DeviceKey, Failed>,
    /// Trouble reading or writing the settings file (C6).
    pub settings: SettingsView,
    /// Windows' default render device per role (M6).
    pub defaults: BTreeMap<Role, DeviceKey>,
    /// Interface 1's hold on the default output, as `crate::defaults` reports it.
    pub default_output: sb_shared::ui::DefaultOutputView,
}

/// Windows' default-device roles (`ERole`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    /// Games, system sounds.
    Console,
    /// Music, video.
    Multimedia,
    /// Voice chat.
    Communications,
}

impl Role {
    pub const ALL: [Role; 3] = [Role::Console, Role::Multimedia, Role::Communications];

    pub fn name(self) -> &'static str {
        match self {
            Role::Console => "console",
            Role::Multimedia => "multimedia",
            Role::Communications => "communications",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.name() == s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Failed {
    /// Times lost since Windows last (re)added it; the wait doubles with each.
    pub attempts: u32,
    /// Out of the graph until then; `None` while it's being tried again.
    pub retry_at: Option<Instant>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolEndpoint {
    /// It exists in the driver and isn't being removed.
    pub enabled: bool,
    /// `Render`: apps play into it and the engine reads it. `Capture`: a virtual mic.
    pub flow: Flow,
    pub name: String,
    /// Its Windows endpoint, once Windows has built it. Derived from `instance` by
    /// [`AppState::relink`] (left alone when `instance` is empty).
    pub device: Option<DeviceKey>,
    /// The driver's device instance path for it (empty until it's ready).
    pub instance: String,
}

impl Default for PoolEndpoint {
    fn default() -> Self {
        Self {
            enabled: false,
            flow: Flow::Render,
            name: String::new(),
            device: None,
            instance: String::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum DriverStatus {
    /// Not looked for yet.
    #[default]
    Unknown,
    /// Not installed, or not usable (the reason).
    Missing(String),
    Ready,
}

/// Where what's played into a render device comes back in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Loopback {
    /// On a capture device (VB-Cable: "CABLE Input" → "CABLE Output").
    Capture(DeviceKey),
    /// On one of the driver's endpoints, as the engine reads it.
    Endpoint(u32),
}

impl Default for Observed {
    fn default() -> Self {
        Self {
            devices: BTreeMap::new(),
            sessions: BTreeMap::new(),
            engine: EngineStatus::Down,
            playing: BTreeSet::new(),
            driver: DriverStatus::Unknown,
            endpoints: BTreeMap::new(),
            driver_slots: 0,
            device_parents: BTreeMap::new(),
            app_routing: None,
            loopbacks: BTreeMap::new(),
            failed: BTreeMap::new(),
            settings: SettingsView::default(),
            defaults: BTreeMap::new(),
            default_output: Default::default(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppSessions {
    /// Display name, from the session (or the executable's file name).
    pub name: String,
    /// One entry per open session, by its owner's PID.
    pub pids: BTreeSet<u32>,
    /// The app's session volume, as Windows last reported it.
    pub level: Option<Level>,
    /// The render devices the app has sessions on.
    pub devices: BTreeSet<DeviceKey>,
}

/// A change in the world, posted by whoever watches it (the COM thread, C4; tests).
#[derive(Debug, Clone, PartialEq)]
pub enum Observation {
    DeviceAdded {
        key: DeviceKey,
        info: DeviceInfo,
    },
    DeviceRemoved {
        key: DeviceKey,
    },
    SessionAdded {
        app: AppKey,
        name: String,
        pid: u32,
    },
    SessionRemoved {
        app: AppKey,
        pid: u32,
    },
    /// A driver endpoint appeared, changed or (`None`) went away (C5).
    Endpoint {
        id: u32,
        state: Option<PoolEndpoint>,
    },
    /// A render device loops back (`None`: not any more). From device properties or the
    /// driver (C4/C5).
    Loopback {
        render: DeviceKey,
        into: Option<Loopback>,
    },
    /// An app's session volume, first seen or changed outside the controller.
    AppLevel {
        app: AppKey,
        level: Level,
    },
    /// The render devices an app has sessions on now.
    AppDevices {
        app: AppKey,
        devices: BTreeSet<DeviceKey>,
    },
    Driver(DriverStatus),
    /// How many endpoint slots the driver has (on connecting).
    DriverSlots(u32),
    /// The device instance path behind a Windows audio endpoint (`None`: it has none, or it's
    /// gone). Driver endpoints are matched to their Windows devices through it.
    DeviceParent {
        key: DeviceKey,
        parent: Option<String>,
    },
    /// Whether per-app routing works on this Windows.
    AppRouting(bool),
    /// Windows' default render devices, by role (all of them, whenever one changes).
    Defaults(BTreeMap<Role, DeviceKey>),
}

impl Desired {
    /// Whether anything still refers to the device.
    fn uses_device(&self, key: &DeviceKey) -> bool {
        self.outputs.contains(key)
            || self.system_input == Some(SystemInput::Device(key.clone()))
            || self.app_routes.values().any(|outs| outs.contains(key))
            || self.matrix.keys().any(|(from, to)| {
                matches!(from, Source::Device(d) if d == key) || matches!(to, Sink::Device(d) if d == key)
            })
    }

    fn uses_app(&self, key: &AppKey) -> bool {
        self.app_levels.contains_key(key)
            || self.app_routes.contains_key(key)
            || self.app_endpoints.contains_key(key)
            || self
                .matrix
                .keys()
                .any(|(from, _)| matches!(from, Source::App(a) if a == key))
    }

    /// Forget devices and apps nothing refers to any more.
    pub fn prune_known(&mut self) {
        let devices = std::mem::take(&mut self.known_devices);
        self.known_devices = devices.into_iter().filter(|(k, _)| self.uses_device(k)).collect();
        let apps = std::mem::take(&mut self.known_apps);
        self.known_apps = apps.into_iter().filter(|(k, _)| self.uses_app(k)).collect();
    }
}

impl AppState {
    /// A device as known now: observed if present, else as last seen.
    pub fn device(&self, key: &DeviceKey) -> Option<&DeviceInfo> {
        self.observed
            .devices
            .get(key)
            .or_else(|| self.desired.known_devices.get(key))
    }

    /// An app's display name, if the controller has ever seen it or kept settings for it.
    pub fn app_name(&self, key: &AppKey) -> Option<&str> {
        self.observed
            .sessions
            .get(key)
            .map(|s| s.name.as_str())
            .or_else(|| self.desired.known_apps.get(key).map(String::as_str))
    }

    /// The way into a cable whose output is `capture`: where apps must play (the default output
    /// takeover) and where "clips into the mic" go. A cable can have several (VB-Cable 4.5:
    /// "CABLE Input" and "CABLE In 16ch"); the one named like "CABLE Input" is it, else the
    /// first, so only one gets the sound.
    pub fn feed_of(&self, capture: &DeviceKey) -> Option<DeviceKey> {
        let feeds = self
            .observed
            .loopbacks
            .iter()
            .filter(|(_, l)| **l == Loopback::Capture(capture.clone()))
            .map(|(render, _)| render);
        let name = |k: &DeviceKey| self.device(k).map_or(String::new(), |d| d.name.to_lowercase());
        let mut best: Option<&DeviceKey> = None;
        for f in feeds {
            if best.is_none()
                || (name(f).contains("cable input") && !best.is_some_and(|b| name(b).contains("cable input")))
            {
                best = Some(f);
            }
        }
        best.cloned()
    }

    /// Whether the graph can use the device: present, of that flow, and not failed.
    pub fn usable(&self, key: &DeviceKey, flow: Flow) -> bool {
        self.observed.devices.get(key).is_some_and(|i| i.flow == flow)
            && self.observed.failed.get(key).is_none_or(|f| f.retry_at.is_none())
    }

    /// Remember the device (and its current name) because desired state now refers to it.
    pub fn remember_device(&mut self, key: &DeviceKey) {
        if let Some(info) = self.observed.devices.get(key) {
            self.desired.known_devices.insert(key.clone(), info.clone());
        }
    }

    pub fn remember_app(&mut self, key: &AppKey) {
        if let Some(s) = self.observed.sessions.get(key) {
            self.desired.known_apps.insert(key.clone(), s.name.clone());
        }
    }

    /// Match each driver endpoint to its Windows device (same instance path, same flow), and
    /// keep the loopbacks they make true: a render endpoint is a Windows device whose sound
    /// comes back in through the engine, for the loop check. Endpoints without an instance
    /// path keep whatever device they were given.
    pub fn relink(&mut self) {
        let o = &mut self.observed;
        for e in o.endpoints.values_mut().filter(|e| !e.instance.is_empty()) {
            e.device = o
                .device_parents
                .iter()
                .find(|(key, parent)| {
                    parent.eq_ignore_ascii_case(&e.instance) && o.devices.get(*key).is_some_and(|d| d.flow == e.flow)
                })
                .map(|(key, _)| key.clone());
        }
        o.loopbacks.retain(|_, l| !matches!(l, Loopback::Endpoint(_)));
        for (id, e) in &o.endpoints {
            if let (true, Some(dev), Flow::Render) = (e.enabled, &e.device, e.flow) {
                o.loopbacks.insert(dev.clone(), Loopback::Endpoint(*id));
            }
        }
    }

    pub fn observe(&mut self, o: Observation) {
        match o {
            Observation::DeviceAdded { key, info } => {
                // A remembered device that came back may have been renamed.
                if let Some(known) = self.desired.known_devices.get_mut(&key) {
                    *known = info.clone();
                }
                // Back from Windows' point of view: a fresh start for the engine too.
                if self.observed.devices.insert(key.clone(), info).is_none() {
                    self.observed.failed.remove(&key);
                }
                // Its parent may have been reported first.
                if self.observed.device_parents.contains_key(&key) {
                    self.relink();
                }
            }
            Observation::DeviceRemoved { key } => {
                self.observed.devices.remove(&key);
                self.observed.failed.remove(&key);
                if self.observed.device_parents.remove(&key).is_some() {
                    self.relink();
                }
            }
            Observation::DriverSlots(n) => self.observed.driver_slots = n,
            Observation::DeviceParent { key, parent } => {
                match parent {
                    Some(p) => self.observed.device_parents.insert(key, p),
                    None => self.observed.device_parents.remove(&key),
                };
                self.relink();
            }
            Observation::SessionAdded { app, name, pid } => {
                if let Some(known) = self.desired.known_apps.get_mut(&app) {
                    known.clone_from(&name);
                }
                let s = self.observed.sessions.entry(app).or_default();
                s.name = name;
                s.pids.insert(pid);
            }
            Observation::SessionRemoved { app, pid } => {
                if let Some(s) = self.observed.sessions.get_mut(&app) {
                    s.pids.remove(&pid);
                    if s.pids.is_empty() {
                        self.observed.sessions.remove(&app);
                    }
                }
            }
            Observation::Endpoint { id, state } => {
                match state {
                    Some(e) => self.observed.endpoints.insert(id, e),
                    None => self.observed.endpoints.remove(&id),
                };
                self.relink();
            }
            Observation::AppDevices { app, devices } => {
                if let Some(s) = self.observed.sessions.get_mut(&app) {
                    s.devices = devices;
                }
            }
            Observation::Driver(d) => self.observed.driver = d,
            Observation::AppRouting(ok) => self.observed.app_routing = Some(ok),
            Observation::Defaults(d) => self.observed.defaults = d,
            Observation::Loopback { render, into } => {
                match into {
                    Some(l) => self.observed.loopbacks.insert(render, l),
                    None => self.observed.loopbacks.remove(&render),
                };
            }
            Observation::AppLevel { app, level } => {
                if let Some(s) = self.observed.sessions.get_mut(&app) {
                    s.level = Some(level);
                }
                // Option A: the session volume *is* the app's level, so a change made in
                // Windows (the mixer, the app's own slider) is the user's latest word.
                if let Some(l) = self.desired.app_levels.get_mut(&app) {
                    *l = level;
                }
            }
        }
    }
}
