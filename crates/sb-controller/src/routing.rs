//! Interface 2: sending an app to outputs of its own, through a driver endpoint.
//!
//! Routing an app touches three systems, so `Command::RouteApp` is a small state machine
//! in the actor, advanced by worker results (see `Controller Notes` → Multi-step commands):
//!
//! 1. **Pick** a free endpoint slot of the driver (one per app) and reserve it.
//! 2. **Create** a speaker endpoint in it, named after the app (driver worker). Windows
//!    builds its audio endpoint a moment later; the state links it by instance path.
//! 3. **Point** the app's running processes at its Windows endpoint, their per-app default
//!    output (COM thread, `IAudioPolicyConfigFactory`). Skipped if the app isn't running:
//!    that happens when it starts.
//! 4. **Commit** to desired state; the next graph reads the endpoint into the outputs.
//!
//! A step that fails undoes the ones before it (step 3 failing destroys the endpoint again)
//! and the command fails with the reason; desired state only changes at the commit. Sending
//! an app back to the Windows default runs the other way: point it back, destroy, commit.
//!
//! Afterwards [`Routing::sync`] keeps it true: an app routed while it wasn't running (or
//! whose Windows endpoint wasn't built yet) is pointed at its endpoint when both are there;
//! an endpoint the driver lost (a driver restart) is created again in the same slot, so it
//! gets the same Windows endpoint ID back; the system input's endpoint is created if
//! missing; and endpoints nothing wants (left by an earlier run) are destroyed.
//!
//! `Completed` doesn't mean the app moved: apps only switch when they open a new stream, and
//! apps with their own device setting never do. The view says `Pending` until a session of
//! the app is on its endpoint, then `Active`.

use crate::driver::DriverJob;
use crate::hub::ClientId;
use crate::loops;
use crate::state::{AppState, DriverStatus};
use crate::watch::WinMsg;
use sb_ring::control;
use sb_shared::ui::{AppKey, DeviceKey, ErrorInfo, ErrorKind, Flow, RequestId, UiMessage};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::Sender;

/// What starting a command led to.
#[derive(Debug, PartialEq)]
pub enum Started {
    /// Finished on the spot.
    Done(Result<(), ErrorInfo>),
    /// Running; the reply comes when its last step does.
    Later,
}

#[derive(Debug)]
enum Stage {
    Creating,
    Pointing,
    /// Undoing after a failed step: destroying the endpoint, then failing with `why`.
    Undoing {
        why: ErrorInfo,
    },
    Releasing,
    Destroying,
}

#[derive(Debug)]
struct Op {
    client: ClientId,
    id: RequestId,
    app: AppKey,
    outputs: BTreeSet<DeviceKey>,
    endpoint: u32,
    stage: Stage,
}

#[derive(Default)]
pub struct Routing {
    driver: Option<Sender<DriverJob>>,
    windows: Option<Sender<WinMsg>>,
    ops: BTreeMap<u64, Op>,
    last_op: u64,
    /// Processes already pointed at their app's endpoint.
    pointed: BTreeSet<(AppKey, u32)>,
    /// Endpoints being created again by `sync` (once each until the driver says so).
    recreating: BTreeSet<u32>,
    /// Stray endpoints being destroyed by `sync` (once each until they're gone).
    destroying: BTreeSet<u32>,
}

fn err(kind: ErrorKind, msg: impl Into<String>) -> ErrorInfo {
    ErrorInfo::new(kind, msg)
}

impl Routing {
    pub fn set_driver(&mut self, driver: Sender<DriverJob>) {
        self.driver = Some(driver);
    }

    pub fn set_windows(&mut self, windows: Sender<WinMsg>) {
        self.windows = Some(windows);
    }

    /// Whether a multi-step command is running.
    pub fn busy(&self) -> bool {
        !self.ops.is_empty()
    }

    fn op_id(&mut self) -> u64 {
        self.last_op += 1;
        self.last_op
    }

    fn pids(state: &AppState, app: &AppKey) -> Vec<u32> {
        state
            .observed
            .sessions
            .get(app)
            .map(|s| s.pids.iter().copied().collect())
            .unwrap_or_default()
    }

    /// The app's endpoint's Windows device, if it has one and it's enabled.
    pub fn endpoint_device(state: &AppState, app: &AppKey) -> Option<DeviceKey> {
        let id = state.desired.app_endpoints.get(app)?;
        let e = state.observed.endpoints.get(id).filter(|e| e.enabled)?;
        e.device.clone()
    }

    pub fn route_app(
        &mut self,
        state: &mut AppState,
        client: ClientId,
        id: RequestId,
        app: AppKey,
        outputs: BTreeSet<DeviceKey>,
    ) -> Started {
        let Some(app_name) = state.app_name(&app).map(str::to_owned) else {
            return Started::Done(Err(err(ErrorKind::NotFound, format!("no app {}", app.0))));
        };
        if self.ops.values().any(|o| o.app == app) {
            return Started::Done(Err(err(
                ErrorKind::Unavailable,
                format!("{app_name} is still being routed"),
            )));
        }
        for out in &outputs {
            match state.device(out) {
                None => return Started::Done(Err(err(ErrorKind::NotFound, format!("no device {}", out.0)))),
                Some(d) if d.flow != Flow::Render => {
                    return Started::Done(Err(err(ErrorKind::Invalid, format!("{} is an input", d.name))));
                }
                Some(_) => {}
            }
        }
        let current = state.desired.app_endpoints.get(&app).copied();

        // Back to the Windows default.
        if outputs.is_empty() {
            let Some(endpoint) = current else {
                state.desired.app_routes.remove(&app);
                state.desired.prune_known();
                return Started::Done(Ok(()));
            };
            let op = self.op_id();
            let mut o = Op {
                client,
                id,
                app,
                outputs,
                endpoint,
                stage: Stage::Releasing,
            };
            match (&self.windows, Self::pids(state, &o.app)) {
                (Some(w), pids) if !pids.is_empty() => {
                    let _ = w.send(WinMsg::SetAppOutput {
                        op,
                        app: o.app.clone(),
                        pids,
                        device: None,
                    });
                }
                _ => {
                    o.stage = Stage::Destroying;
                    self.destroy(op, endpoint);
                }
            }
            self.ops.insert(op, o);
            return Started::Later;
        }

        // Already has its endpoint: only where it goes changes.
        if let Some(endpoint) = current {
            return Started::Done(Self::commit(state, &app, endpoint, outputs));
        }

        // A new route: check everything before touching anything.
        match &state.observed.driver {
            DriverStatus::Ready => {}
            DriverStatus::Missing(why) => {
                return Started::Done(Err(err(ErrorKind::Unavailable, format!("no app endpoints: {why}"))));
            }
            DriverStatus::Unknown => {
                return Started::Done(Err(err(ErrorKind::Unavailable, "the driver isn't ready yet")));
            }
        }
        if state.observed.app_routing == Some(false) {
            return Started::Done(Err(err(
                ErrorKind::Unsupported,
                "this version of Windows doesn't let apps be sent to another output",
            )));
        }
        if self.driver.is_none() {
            return Started::Done(Err(err(ErrorKind::Unavailable, "no driver worker")));
        }
        let taken: BTreeSet<u32> = state
            .desired
            .app_endpoints
            .values()
            .copied()
            .chain(self.ops.values().map(|o| o.endpoint))
            .chain(match &state.desired.system_input {
                Some(sb_shared::ui::SystemInput::Endpoint(e)) => Some(*e),
                _ => None,
            })
            .collect();
        // A free slot: nothing wants it and the driver has nothing in it.
        let slots = state.observed.driver_slots;
        let Some(endpoint) =
            (0..slots).find(|id| !taken.contains(id) && !state.observed.endpoints.contains_key(id))
        else {
            return Started::Done(Err(err(
                ErrorKind::Unavailable,
                format!("all {slots} app endpoints are in use"),
            )));
        };
        let mut trial = state.clone();
        if let Err(e) = Self::commit(&mut trial, &app, endpoint, outputs.clone()) {
            return Started::Done(Err(e));
        }
        let op = self.op_id();
        if let Some(driver) = &self.driver {
            let _ = driver.send(DriverJob::Create {
                op,
                id: endpoint,
                kind: control::KIND_SPEAKER,
                name: app_name,
            });
        }
        self.ops.insert(
            op,
            Op {
                client,
                id,
                app,
                outputs,
                endpoint,
                stage: Stage::Creating,
            },
        );
        Started::Later
    }

    /// The route into desired state, unless it would loop.
    fn commit(
        state: &mut AppState,
        app: &AppKey,
        endpoint: u32,
        outputs: BTreeSet<DeviceKey>,
    ) -> Result<(), ErrorInfo> {
        let before = state.desired.clone();
        for out in &outputs {
            state.remember_device(out);
        }
        state.remember_app(app);
        state.desired.app_endpoints.insert(app.clone(), endpoint);
        state.desired.app_routes.insert(app.clone(), outputs);
        if let Some(l) = loops::find(state) {
            let why = format!(
                "that would loop the sound back into itself: {}",
                loops::describe(state, &l)
            );
            state.desired = before;
            return Err(err(ErrorKind::Invalid, why));
        }
        state.desired.prune_known();
        Ok(())
    }

    fn destroy(&self, op: u64, endpoint: u32) {
        if let Some(d) = &self.driver {
            let _ = d.send(DriverJob::Destroy { op, id: endpoint });
        }
    }

    /// A driver job finished: the next step, or the reply.
    pub fn driver_done(
        &mut self,
        state: &mut AppState,
        op: u64,
        result: Result<(), String>,
    ) -> Option<(ClientId, UiMessage)> {
        let mut o = self.ops.remove(&op)?;
        match (&o.stage, result) {
            (Stage::Creating, Err(e)) => Some(Self::fail(
                &o,
                err(
                    ErrorKind::Unavailable,
                    format!("couldn't create app endpoint {}: {e}", o.endpoint),
                ),
            )),
            (Stage::Creating, Ok(())) => {
                let device = state.observed.endpoints.get(&o.endpoint).and_then(|e| e.device.clone());
                let pids = Self::pids(state, &o.app);
                match (&self.windows, device) {
                    (Some(w), Some(device)) if !pids.is_empty() => {
                        let _ = w.send(WinMsg::SetAppOutput {
                            op,
                            app: o.app.clone(),
                            pids,
                            device: Some(device),
                        });
                        o.stage = Stage::Pointing;
                        self.ops.insert(op, o);
                        None
                    }
                    // Not running, its Windows endpoint not built yet, or no Windows side:
                    // pointed by `sync` once both are there.
                    _ => Some(self.finish_route(state, o)),
                }
            }
            (Stage::Undoing { why }, result) => {
                if let Err(e) = result {
                    eprintln!("routing: couldn't destroy endpoint {} again: {e}", o.endpoint);
                }
                Some(Self::fail(&o, why.clone()))
            }
            (Stage::Destroying, result) => {
                if let Err(e) = result {
                    // The app is back on the default already; `sync` destroys the stray later.
                    eprintln!("routing: couldn't destroy endpoint {}: {e}", o.endpoint);
                }
                state.desired.app_endpoints.remove(&o.app);
                state.desired.app_routes.remove(&o.app);
                state.desired.prune_known();
                self.pointed.retain(|(a, _)| *a != o.app);
                Some((o.client, UiMessage::Completed(o.id)))
            }
            (stage, _) => {
                eprintln!("routing: a driver result for op {op} at {stage:?}");
                None
            }
        }
    }

    /// A COM-thread job finished: the next step, or the reply.
    pub fn win_done(
        &mut self,
        state: &mut AppState,
        op: u64,
        result: Result<(), String>,
    ) -> Option<(ClientId, UiMessage)> {
        let mut o = self.ops.remove(&op)?;
        match (&o.stage, result) {
            (Stage::Pointing, Ok(())) => {
                for pid in Self::pids(state, &o.app) {
                    self.pointed.insert((o.app.clone(), pid));
                }
                Some(self.finish_route(state, o))
            }
            (Stage::Pointing, Err(e)) => {
                let why = err(
                    ErrorKind::Unavailable,
                    format!("Windows wouldn't send the app there: {e}"),
                );
                o.stage = Stage::Undoing { why };
                self.destroy(op, o.endpoint);
                self.ops.insert(op, o);
                None
            }
            (Stage::Releasing, Ok(())) => {
                o.stage = Stage::Destroying;
                self.destroy(op, o.endpoint);
                self.ops.insert(op, o);
                None
            }
            (Stage::Releasing, Err(e)) => Some(Self::fail(
                &o,
                err(
                    ErrorKind::Unavailable,
                    format!("Windows wouldn't send the app back: {e}"),
                ),
            )),
            (stage, _) => {
                eprintln!("routing: a Windows result for op {op} at {stage:?}");
                None
            }
        }
    }

    fn finish_route(&mut self, state: &mut AppState, o: Op) -> (ClientId, UiMessage) {
        match Self::commit(state, &o.app, o.endpoint, o.outputs.clone()) {
            Ok(()) => (o.client, UiMessage::Completed(o.id)),
            // Something changed meanwhile so that it loops now: undo the endpoint too.
            Err(why) => {
                self.destroy(0, o.endpoint);
                Self::fail(&o, why)
            }
        }
    }

    fn fail(o: &Op, why: ErrorInfo) -> (ClientId, UiMessage) {
        (o.client, UiMessage::Failed(o.id, why))
    }

    /// Keep routes true after the fact: point new processes of routed apps at their
    /// endpoints, and enable endpoints the driver lost.
    pub fn sync(&mut self, state: &AppState) {
        let busy: BTreeSet<&AppKey> = self.ops.values().map(|o| &o.app).collect();
        let running: BTreeSet<(AppKey, u32)> = state
            .observed
            .sessions
            .iter()
            .flat_map(|(a, s)| s.pids.iter().map(move |p| (a.clone(), *p)))
            .collect();
        self.pointed.retain(|k| running.contains(k));
        if let Some(w) = &self.windows {
            for app in state.desired.app_endpoints.keys().filter(|a| !busy.contains(a)) {
                let Some(device) = Self::endpoint_device(state, app) else {
                    continue;
                };
                let new: Vec<u32> = running
                    .iter()
                    .filter(|(a, p)| a == app && !self.pointed.contains(&(a.clone(), *p)))
                    .map(|(_, p)| *p)
                    .collect();
                if !new.is_empty() {
                    let _ = w.send(WinMsg::SetAppOutput {
                        op: 0,
                        app: app.clone(),
                        pids: new.clone(),
                        device: Some(device),
                    });
                    self.pointed.extend(new.into_iter().map(|p| (app.clone(), p)));
                }
            }
        }
        if state.observed.driver == DriverStatus::Ready
            && let Some(d) = &self.driver
        {
            // What should exist: each routed app's endpoint, and the system input's.
            let mut wanted: BTreeMap<u32, String> = state
                .desired
                .app_endpoints
                .iter()
                .filter(|(app, _)| !busy.contains(app))
                .map(|(app, id)| (*id, state.app_name(app).unwrap_or(&app.0).to_owned()))
                .collect();
            if let Some(sb_shared::ui::SystemInput::Endpoint(id)) = &state.desired.system_input {
                wanted.entry(*id).or_insert_with(|| "Soundboard".to_owned());
            }
            let in_ops: BTreeSet<u32> = self.ops.values().map(|o| o.endpoint).collect();
            let present = |id: &u32| state.observed.endpoints.contains_key(id);

            // Lost ones (a driver restart): created again, once until the driver reports it.
            self.recreating.retain(|id| !present(id));
            for (id, name) in &wanted {
                if !present(id) && !in_ops.contains(id) && self.recreating.insert(*id) {
                    let _ = d.send(DriverJob::Create {
                        op: 0,
                        id: *id,
                        kind: control::KIND_SPEAKER,
                        name: name.clone(),
                    });
                }
            }
            // Strays (from an earlier run, or a failed undo): destroyed, once until gone.
            self.destroying.retain(|id| present(id));
            for id in state.observed.endpoints.keys() {
                if !wanted.contains_key(id) && !in_ops.contains(id) && !self.has_route(state, *id) {
                    if self.destroying.insert(*id) {
                        let _ = d.send(DriverJob::Destroy { op: 0, id: *id });
                    }
                }
            }
        }
    }

    /// Whether `id` is a routed app's endpoint (even one whose app is busy).
    fn has_route(&self, state: &AppState, id: u32) -> bool {
        state.desired.app_endpoints.values().any(|e| *e == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compile::{Continuity, compile};
    use crate::driver::FakeDriver;
    use crate::state::{DeviceInfo, Observation, PoolEndpoint};
    use crate::view::project;
    use sb_shared::graph::NodeKind;
    use sb_shared::ui::RouteStatus;
    use std::sync::mpsc::{self, Receiver};

    struct Rig {
        state: AppState,
        r: Routing,
        driver: Receiver<DriverJob>,
        win: Receiver<WinMsg>,
    }

    fn dev(name: &str) -> DeviceKey {
        DeviceKey(format!("{{0.0.0.00000000}}.{{{name}}}"))
    }

    fn app(name: &str) -> AppKey {
        AppKey(format!(r"C:\{name}.exe"))
    }

    /// The driver reports endpoint `id` (`false`: gone). Its Windows device is given directly
    /// (no instance path), as if Windows had built it already.
    fn endpoint(id: u32, exists: bool) -> Observation {
        Observation::Endpoint {
            id,
            state: exists.then(|| PoolEndpoint {
                enabled: true,
                flow: Flow::Render,
                name: format!("Soundboard {id}"),
                device: Some(FakeDriver::windows_id(id, Flow::Render)),
                instance: String::new(),
            }),
        }
    }

    /// Speakers and headphones, Discord running (pid 7), Game not; three endpoint slots.
    fn rig() -> Rig {
        let mut state = AppState::default();
        for d in ["speakers", "headphones"] {
            state.observe(Observation::DeviceAdded {
                key: dev(d),
                info: DeviceInfo {
                    name: d.into(),
                    flow: Flow::Render,
                },
            });
        }
        state.observe(Observation::SessionAdded {
            app: app("discord"),
            name: "Discord".into(),
            pid: 7,
        });
        state.desired.known_apps.insert(app("game"), "Game".into());
        state.observe(Observation::Driver(DriverStatus::Ready));
        state.observe(Observation::AppRouting(true));
        state.observe(Observation::DriverSlots(3));
        let (dtx, driver) = mpsc::channel();
        let (wtx, win) = mpsc::channel();
        let mut r = Routing::default();
        r.set_driver(dtx);
        r.set_windows(wtx);
        Rig { state, r, driver, win }
    }

    impl Rig {
        fn route(&mut self, a: &str, outs: &[&str]) -> Started {
            let outputs = outs.iter().map(|o| dev(o)).collect();
            self.r.route_app(&mut self.state, 1, 42, app(a), outputs)
        }

        /// The driver job sent, carried out (the worker's observation first): `(op, slot,
        /// created)`, `created` false for a destroy.
        fn drive(&mut self) -> (u64, u32, bool) {
            let (op, id, created) = match self.driver.try_recv().expect("a driver job") {
                DriverJob::Create { op, id, kind, .. } => {
                    assert_eq!(kind, control::KIND_SPEAKER);
                    (op, id, true)
                }
                DriverJob::Destroy { op, id } => (op, id, false),
                DriverJob::Stop => panic!("Stop"),
            };
            self.state.observe(endpoint(id, created));
            (op, id, created)
        }

        fn pointed(&mut self) -> (u64, Vec<u32>, Option<DeviceKey>) {
            match self.win.try_recv().expect("a Windows job") {
                WinMsg::SetAppOutput { op, pids, device, .. } => (op, pids, device),
                other => panic!("{other:?}"),
            }
        }

        fn status(&self, a: &str) -> Option<RouteStatus> {
            project(&self.state).apps[&app(a)].route.as_ref().map(|r| r.status)
        }
    }

    #[test]
    fn a_running_app_is_given_an_endpoint_pointed_at_it_and_then_committed() {
        let mut g = rig();
        assert_eq!(g.route("discord", &["headphones"]), Started::Later);
        assert!(g.state.desired.app_endpoints.is_empty(), "nothing committed yet");
        let (op, id, created) = g.drive();
        assert_eq!((id, created), (0, true));
        assert_eq!(g.r.driver_done(&mut g.state, op, Ok(())), None, "next step");
        let (op2, pids, device) = g.pointed();
        assert_eq!((op2, pids), (op, vec![7]));
        assert_eq!(device, Some(FakeDriver::windows_id(0, Flow::Render)));
        assert_eq!(
            g.r.win_done(&mut g.state, op, Ok(())),
            Some((1, UiMessage::Completed(42)))
        );
        assert_eq!(g.state.desired.app_endpoints[&app("discord")], 0);
        // The graph reads the endpoint into the headphones.
        let c = compile(&g.state, &mut Continuity::default()).unwrap();
        assert!(
            c.graph
                .nodes
                .iter()
                .any(|n| n.kind == NodeKind::VirtualSource { endpoint: 0 })
        );
        // Pending until Discord really plays through it.
        assert_eq!(g.status("discord"), Some(RouteStatus::Pending));
        g.state.observe(Observation::AppDevices {
            app: app("discord"),
            devices: [FakeDriver::windows_id(0, Flow::Render)].into(),
        });
        assert_eq!(g.status("discord"), Some(RouteStatus::Active));
        // Sync knows pid 7 is done: nothing more is sent.
        g.r.sync(&g.state);
        assert!(g.win.try_recv().is_err());
        // Changing its outputs is immediate: the endpoint stays.
        assert_eq!(g.route("discord", &["speakers", "headphones"]), Started::Done(Ok(())));
        assert!(g.driver.try_recv().is_err());
        assert_eq!(g.state.desired.app_routes[&app("discord")].len(), 2);
    }

    #[test]
    fn if_windows_refuses_the_endpoint_is_destroyed_again_and_nothing_changes() {
        let mut g = rig();
        let before = g.state.desired.clone();
        g.route("discord", &["headphones"]);
        let (op, ..) = g.drive();
        g.r.driver_done(&mut g.state, op, Ok(()));
        g.pointed();
        assert_eq!(g.r.win_done(&mut g.state, op, Err("access denied".into())), None);
        let (op2, id, created) = g.drive();
        assert_eq!((op2, id, created), (op, 0, false), "the compensation");
        let Some((1, UiMessage::Failed(42, e))) = g.r.driver_done(&mut g.state, op, Ok(())) else {
            panic!("fails")
        };
        assert!(e.message.contains("access denied"), "{}", e.message);
        assert_eq!(g.state.desired, before);
        assert!(!g.r.busy());
    }

    #[test]
    fn if_the_driver_refuses_nothing_else_happens() {
        let mut g = rig();
        g.route("discord", &["headphones"]);
        let DriverJob::Create { op, .. } = g.driver.try_recv().unwrap() else {
            unreachable!()
        };
        let Some((_, UiMessage::Failed(42, e))) = g.r.driver_done(&mut g.state, op, Err("pool locked".into())) else {
            panic!("fails")
        };
        assert!(e.message.contains("pool locked"));
        assert!(g.win.try_recv().is_err(), "Windows never asked");
        assert!(g.state.desired.app_endpoints.is_empty());
    }

    #[test]
    fn an_app_that_isnt_running_is_pointed_when_it_starts() {
        let mut g = rig();
        g.route("game", &["speakers"]);
        let (op, id, _) = g.drive();
        assert_eq!(id, 0);
        assert_eq!(
            g.r.driver_done(&mut g.state, op, Ok(())),
            Some((1, UiMessage::Completed(42))),
            "nothing to point yet"
        );
        assert!(g.win.try_recv().is_err());
        assert_eq!(g.status("game"), Some(RouteStatus::NotRunning));
        g.state.observe(Observation::SessionAdded {
            app: app("game"),
            name: "Game".into(),
            pid: 9,
        });
        g.r.sync(&g.state);
        assert_eq!(g.pointed(), (0, vec![9], Some(FakeDriver::windows_id(0, Flow::Render))));
        g.r.sync(&g.state);
        assert!(g.win.try_recv().is_err(), "once per process");
        assert_eq!(g.status("game"), Some(RouteStatus::Pending));
    }

    #[test]
    fn sending_an_app_back_points_it_back_destroys_and_forgets() {
        let mut g = rig();
        g.route("discord", &["headphones"]);
        let (op, ..) = g.drive();
        g.r.driver_done(&mut g.state, op, Ok(()));
        g.pointed();
        g.r.win_done(&mut g.state, op, Ok(()));

        assert_eq!(g.route("discord", &[]), Started::Later);
        let (op, pids, device) = g.pointed();
        assert_eq!((pids, device), (vec![7], None));
        assert_eq!(g.r.win_done(&mut g.state, op, Ok(())), None);
        let (op2, id, created) = g.drive();
        assert_eq!((op2, id, created), (op, 0, false));
        assert_eq!(
            g.r.driver_done(&mut g.state, op, Ok(())),
            Some((1, UiMessage::Completed(42)))
        );
        assert!(g.state.desired.app_endpoints.is_empty() && g.state.desired.app_routes.is_empty());
        assert_eq!(g.status("discord"), None);
    }

    #[test]
    fn refusals_before_anything_is_touched() {
        let mut g = rig();
        // Busy with the same app.
        g.route("discord", &["headphones"]);
        let Started::Done(Err(e)) = g.route("discord", &["speakers"]) else {
            panic!()
        };
        assert_eq!(e.kind, ErrorKind::Unavailable);
        // The slots run out: one reserved by the running op, two taken.
        g.state.desired.app_endpoints.insert(app("x"), 1);
        g.state.desired.app_endpoints.insert(app("y"), 2);
        let Started::Done(Err(e)) = g.route("game", &["speakers"]) else {
            panic!()
        };
        assert!(e.message.contains("all 3 app endpoints are in use"), "{}", e.message);
        // Not an output, not a device, not an app.
        let mut g = rig();
        g.state.observe(Observation::DeviceAdded {
            key: dev("mic"),
            info: DeviceInfo {
                name: "Mic".into(),
                flow: Flow::Capture,
            },
        });
        for (a, out, kind) in [
            ("discord", "mic", ErrorKind::Invalid),
            ("discord", "nowhere", ErrorKind::NotFound),
            ("nobody", "speakers", ErrorKind::NotFound),
        ] {
            let Started::Done(Err(e)) = g.route(a, &[out]) else {
                panic!("{a} → {out}")
            };
            assert_eq!(e.kind, kind, "{a} → {out}: {}", e.message);
        }
        // No driver; a Windows without per-app outputs.
        g.state.observe(Observation::Driver(DriverStatus::Missing(
            "the soundboard driver isn't installed".into(),
        )));
        let Started::Done(Err(e)) = g.route("discord", &["speakers"]) else {
            panic!()
        };
        assert!(e.message.contains("isn't installed"));
        g.state.observe(Observation::Driver(DriverStatus::Ready));
        g.state.observe(Observation::AppRouting(false));
        let Started::Done(Err(e)) = g.route("discord", &["speakers"]) else {
            panic!()
        };
        assert_eq!(e.kind, ErrorKind::Unsupported);
        assert!(g.driver.try_recv().is_err(), "the driver was never asked");
    }

    #[test]
    fn an_endpoint_the_driver_lost_is_created_again_once_in_its_slot() {
        let mut g = rig();
        g.route("discord", &["headphones"]);
        let (op, ..) = g.drive();
        g.r.driver_done(&mut g.state, op, Ok(()));
        g.pointed();
        g.r.win_done(&mut g.state, op, Ok(()));
        // The driver restarted: its endpoints are gone.
        g.state.observe(endpoint(0, false));
        g.r.sync(&g.state);
        let (op, id, created) = g.drive();
        assert_eq!((op, id, created), (0, 0, true), "the same slot: the same Windows endpoint");
        g.r.sync(&g.state);
        assert!(g.driver.try_recv().is_err(), "once");
        // Back, so Discord's processes are pointed again (pid 7 is still marked done).
        assert!(g.win.try_recv().is_err());
    }

    #[test]
    fn strays_are_destroyed_and_the_system_input_endpoint_created() {
        let mut g = rig();
        // An endpoint nothing wants (an earlier run's): destroyed once.
        g.state.observe(endpoint(2, true));
        g.r.sync(&g.state);
        assert_eq!(g.drive(), (0, 2, false));
        g.r.sync(&g.state);
        assert!(g.driver.try_recv().is_err(), "once");
        // The system input's endpoint is created in its slot.
        g.state.desired.system_input = Some(sb_shared::ui::SystemInput::Endpoint(1));
        g.r.sync(&g.state);
        let DriverJob::Create { id: 1, name, .. } = g.driver.try_recv().unwrap() else {
            panic!("creates slot 1")
        };
        assert_eq!(name, "Soundboard");
    }

    #[test]
    fn an_endpoint_is_linked_to_its_windows_device_by_instance_path() {
        let mut g = rig();
        let instance = FakeDriver::instance_id(0, control::KIND_SPEAKER);
        g.state.observe(Observation::Endpoint {
            id: 0,
            state: Some(PoolEndpoint {
                enabled: true,
                flow: Flow::Render,
                name: "Discord".into(),
                device: None,
                instance: instance.clone(),
            }),
        });
        assert_eq!(g.state.observed.endpoints[&0].device, None, "Windows hasn't built it yet");
        let win = FakeDriver::windows_id(0, Flow::Render);
        // Its parent first, then the device: linked either way.
        g.state.observe(Observation::DeviceParent {
            key: win.clone(),
            parent: Some(instance.to_lowercase()),
        });
        g.state.observe(Observation::DeviceAdded {
            key: win.clone(),
            info: DeviceInfo {
                name: "Speakers (Discord)".into(),
                flow: Flow::Render,
            },
        });
        assert_eq!(g.state.observed.endpoints[&0].device, Some(win.clone()));
        assert!(g.state.observed.loopbacks.contains_key(&win), "it loops back through the engine");
        g.state.observe(Observation::DeviceRemoved { key: win.clone() });
        assert_eq!(g.state.observed.endpoints[&0].device, None);
        assert!(!g.state.observed.loopbacks.contains_key(&win));
    }
}
