//! The driver's control plane: creating and destroying the driver's endpoints, through its
//! control device (`\\.\SoundboardControl`, see `sb_ring::control::CONTROL_PATH`), control ABI 2.
//!
//! - [`ControlClient`] speaks the ABI in `sb_ring::control` over any [`Transport`].
//! - [`FakeDriver`] is a transport that *is* a driver: it parses and validates requests the
//!   way the kernel side does (the same `sb_ring::control` rules), keeps slots, and makes up
//!   instance paths. Tests and `--fake-driver` use it.
//! - `DeviceTransport` (Windows) opens the control device by path and calls `DeviceIoControl`.
//! - [`spawn`] runs a client on a worker thread: IOCTLs can block, the actor never waits.
//!   Each job reports the endpoints as they are afterwards (observations), then its result.
//!
//! The control device has no device interface, so nothing announces the driver arriving.
//! The worker keeps **retrying the open** with backoff while the driver is missing, and while
//! connected it **checks on the driver** every few seconds (`GET_INFO`). Any failed check means
//! the driver is going away (it purges its queues on removal): the worker closes its handle at
//! once, since the control device is exclusive and the old driver can't unload while we hold
//! it, reports the endpoints gone, and goes back to retrying. A reinstalled driver starts with
//! no endpoints; routing creates them again.
//!
//! The driver can't know Windows' endpoint IDs: it reports each endpoint's device instance
//! path, and the controller matches Windows' audio endpoint to it (`AppState::relink`).

use crate::actor::{Inbox, Msg};
use crate::state::{DriverStatus, Observation, PoolEndpoint};
use sb_ring::control::{
    self, CreateEndpoint, DriverInfo, EndpointId, EndpointInfo, INSTANCE_TEXT, SetFallback, TEXT,
};
use sb_shared::ui::{DeviceKey, Flow};
use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// One `DeviceIoControl`. Returns how many bytes of `output` were written.
pub trait Transport: Send {
    fn ioctl(&mut self, code: u32, input: &[u8], output: &mut [u8]) -> Result<usize, String>;
}

/// An endpoint of the driver, as the controller sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub id: u32,
    /// `control::KIND_*`.
    pub kind: u32,
    /// `Render`: apps play into it (the engine reads it). `Capture`: a virtual mic. (A cable
    /// is reported as `Render`: that's the half the controller uses.)
    pub flow: Flow,
    /// `control::STATE_*`.
    pub state: u32,
    pub loopback_fallback: bool,
    pub name: String,
    /// The child's device instance path, empty until it's ready.
    pub instance: String,
}

/// The bytes of a `repr(C)` record (no padding in the ABI's records).
fn bytes_of<T: Copy>(v: &T) -> &[u8] {
    unsafe { std::slice::from_raw_parts((v as *const T).cast::<u8>(), size_of::<T>()) }
}

/// A `repr(C)` record from bytes, if there are enough. Every bit pattern is a valid record
/// (integers and integer arrays only); the fields are checked by whoever reads them.
fn read<T: Copy>(b: &[u8]) -> Option<T> {
    (b.len() >= size_of::<T>()).then(|| unsafe { std::ptr::read_unaligned(b.as_ptr().cast::<T>()) })
}

fn text_of<const N: usize>(t: &[u16; N]) -> String {
    String::from_utf16_lossy(control::text(t))
}

/// A name the driver accepts: control characters become spaces, it's cut to fit (to what
/// Windows shows anyway), and an empty one becomes "Soundboard".
fn driver_name(name: &str) -> [u16; TEXT] {
    let clean: String = name
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(TEXT / 2)
        .collect();
    let clean = if clean.trim().is_empty() { "Soundboard".to_owned() } else { clean };
    let mut out = [0; TEXT];
    control::set_text(&mut out, &clean);
    out
}

pub struct ControlClient {
    t: Box<dyn Transport>,
    pub info: DriverInfo,
}

impl ControlClient {
    /// Check the driver speaks this ABI.
    pub fn open(mut t: Box<dyn Transport>) -> Result<Self, String> {
        let mut out = [0u8; size_of::<DriverInfo>()];
        let n = t.ioctl(control::IOCTL_SB_GET_INFO, &[], &mut out)?;
        let info: DriverInfo = read(&out[..n]).ok_or("short GET_INFO reply")?;
        if info.abi_version != control::CONTROL_ABI {
            return Err(format!(
                "the driver speaks control ABI {}, this controller {}",
                info.abi_version,
                control::CONTROL_ABI
            ));
        }
        Ok(Self { t, info })
    }

    /// Is the driver still there (and still the one we checked)?
    pub fn ping(&mut self) -> Result<(), String> {
        let mut out = [0u8; size_of::<DriverInfo>()];
        let n = self.t.ioctl(control::IOCTL_SB_GET_INFO, &[], &mut out)?;
        let info: DriverInfo = read(&out[..n]).ok_or("short GET_INFO reply")?;
        if info != self.info {
            return Err("the driver changed under us".into());
        }
        Ok(())
    }

    /// Slots the driver has: endpoint IDs are `0..slots()`.
    pub fn slots(&self) -> u32 {
        self.info.max_endpoints.min(control::MAX_ENDPOINTS as u32)
    }

    pub fn list(&mut self) -> Result<Vec<Endpoint>, String> {
        let mut out = vec![0u8; control::MAX_ENDPOINTS * size_of::<EndpointInfo>()];
        let n = self.t.ioctl(control::IOCTL_SB_LIST_ENDPOINTS, &[], &mut out)?;
        let records = out[..n.min(out.len())].chunks_exact(size_of::<EndpointInfo>());
        Ok(records
            .filter_map(read::<EndpointInfo>)
            .filter(|e| control::valid_kind(e.kind))
            .map(|e| Endpoint {
                id: e.id,
                kind: e.kind,
                flow: if e.kind == control::KIND_MIC { Flow::Capture } else { Flow::Render },
                state: e.state,
                loopback_fallback: e.fallback == control::FALLBACK_LOOPBACK,
                name: text_of(&e.name),
                instance: text_of(&e.instance_id),
            })
            .collect())
    }

    /// Create an endpoint of `kind` in slot `id` (`None`: any free slot), named `name`
    /// (cleaned up and cut to fit). Returns the slot it got.
    pub fn create(&mut self, id: Option<u32>, kind: u32, loopback: bool, name: &str) -> Result<u32, String> {
        let req = CreateEndpoint {
            id: id.unwrap_or(control::ID_ANY),
            kind,
            fallback: if loopback {
                control::FALLBACK_LOOPBACK
            } else {
                control::FALLBACK_SILENCE
            },
            _reserved: 0,
            name: driver_name(name),
        };
        let mut out = [0u8; size_of::<EndpointId>()];
        let n = self.t.ioctl(control::IOCTL_SB_CREATE_ENDPOINT, bytes_of(&req), &mut out)?;
        let reply: EndpointId = read(&out[..n]).ok_or("short CREATE_ENDPOINT reply")?;
        Ok(reply.id)
    }

    /// Destroy an endpoint. Returns at once; it's listed as removing until it's gone.
    pub fn destroy(&mut self, id: u32) -> Result<(), String> {
        self.t
            .ioctl(control::IOCTL_SB_DESTROY_ENDPOINT, bytes_of(&EndpointId { id }), &mut [])
            .map(drop)
    }

    pub fn set_fallback(&mut self, id: u32, loopback: bool) -> Result<(), String> {
        let req = SetFallback {
            id,
            fallback: if loopback {
                control::FALLBACK_LOOPBACK
            } else {
                control::FALLBACK_SILENCE
            },
        };
        self.t
            .ioctl(control::IOCTL_SB_SET_FALLBACK, bytes_of(&req), &mut [])
            .map(drop)
    }
}

/// A driver in user mode: `slots` endpoint slots, behind the same ABI and the same
/// validation. Created endpoints are ready at once; destroyed ones are gone at once.
#[derive(Clone)]
pub struct FakeDriver {
    inner: Arc<Mutex<FakePool>>,
}

struct FakePool {
    slots: u32,
    endpoints: BTreeMap<u32, EndpointInfo>,
    /// Fail every create and destroy with this (tests).
    fail: Option<String>,
    /// Removed (tests): every request fails, like a driver purging its queues on the way out.
    removed: bool,
}

impl FakeDriver {
    pub fn new(slots: u32) -> Self {
        Self {
            inner: Arc::new(Mutex::new(FakePool {
                slots: slots.min(control::MAX_ENDPOINTS as u32),
                endpoints: BTreeMap::new(),
                fail: None,
                removed: false,
            })),
        }
    }

    /// Take the driver away (`true`): every request fails until it's back. Coming back is a
    /// fresh load: no endpoints (the real driver forgets everything).
    pub fn set_removed(&self, removed: bool) {
        let mut pool = self.lock();
        if pool.removed && !removed {
            pool.endpoints.clear();
        }
        pool.removed = removed;
    }

    pub fn is_removed(&self) -> bool {
        self.lock().removed
    }

    /// Make creates and destroys fail (or succeed again with `None`).
    pub fn fail_jobs(&self, reason: Option<&str>) {
        self.lock().fail = reason.map(str::to_owned);
    }

    /// The instance path the fake gives an endpoint, shaped like the real driver's.
    pub fn instance_id(id: u32, kind: u32) -> String {
        let kind = match kind {
            control::KIND_MIC => "MIC",
            control::KIND_CABLE => "CABLE",
            _ => "SPEAKER",
        };
        format!(r"SOUNDBOARD\{kind}\1&5B0A1D&0&{id}")
    }

    /// A Windows endpoint ID for a fake endpoint (tests pair it with the instance path, the
    /// way Windows' endpoint builder would).
    pub fn windows_id(id: u32, flow: Flow) -> DeviceKey {
        let f = (flow == Flow::Capture) as u8;
        DeviceKey(format!(
            "{{0.0.{f}.00000000}}.{{5b0a{id:04x}-0000-4000-8000-50756e64626f}}"
        ))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FakePool> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// `T` from exactly its size of input, or why not.
fn exact<T: Copy>(input: &[u8], what: &str) -> Result<T, String> {
    read(input)
        .filter(|_| input.len() == size_of::<T>())
        .ok_or(format!("bad {what} size"))
}

/// Write a record into `output`, or refuse.
fn reply<T: Copy>(output: &mut [u8], v: &T) -> Result<usize, String> {
    let b = bytes_of(v);
    if output.len() < b.len() {
        return Err("buffer too small".into());
    }
    output[..b.len()].copy_from_slice(b);
    Ok(b.len())
}

impl Transport for FakeDriver {
    fn ioctl(&mut self, code: u32, input: &[u8], output: &mut [u8]) -> Result<usize, String> {
        let mut pool = self.lock();
        if pool.removed {
            return Err("the device has been removed".into());
        }
        match code {
            control::IOCTL_SB_GET_INFO => reply(
                output,
                &DriverInfo {
                    abi_version: control::CONTROL_ABI,
                    driver_version: 0,
                    max_endpoints: pool.slots,
                    _reserved: 0,
                },
            ),
            control::IOCTL_SB_LIST_ENDPOINTS => {
                let size = size_of::<EndpointInfo>();
                let mut n = 0;
                for e in pool.endpoints.values().take(output.len() / size) {
                    output[n..n + size].copy_from_slice(bytes_of(e));
                    n += size;
                }
                Ok(n)
            }
            control::IOCTL_SB_CREATE_ENDPOINT => {
                let req: CreateEndpoint = exact(input, "CREATE_ENDPOINT")?;
                if output.len() < size_of::<EndpointId>() {
                    return Err("buffer too small".into());
                }
                if !control::valid_kind(req.kind) {
                    return Err(format!("bad kind {}", req.kind));
                }
                if !control::fallback_allowed(req.kind, req.fallback) {
                    return Err(format!("fallback {} not allowed for kind {}", req.fallback, req.kind));
                }
                if !control::valid_name(&req.name) {
                    return Err("bad name".into());
                }
                if let Some(why) = &pool.fail {
                    return Err(why.clone());
                }
                let id = if req.id == control::ID_ANY {
                    (0..pool.slots)
                        .find(|i| !pool.endpoints.contains_key(i))
                        .ok_or("all endpoint slots are in use")?
                } else if req.id >= pool.slots {
                    return Err(format!("no slot {}", req.id));
                } else if pool.endpoints.contains_key(&req.id) {
                    return Err(format!("slot {} is busy", req.id));
                } else {
                    req.id
                };
                let mut instance_id = [0u16; INSTANCE_TEXT];
                control::set_text(&mut instance_id, &Self::instance_id(id, req.kind));
                pool.endpoints.insert(
                    id,
                    EndpointInfo {
                        id,
                        kind: req.kind,
                        state: control::STATE_READY,
                        fallback: req.fallback,
                        name: req.name,
                        instance_id,
                    },
                );
                reply(output, &EndpointId { id })
            }
            control::IOCTL_SB_DESTROY_ENDPOINT => {
                let req: EndpointId = exact(input, "DESTROY_ENDPOINT")?;
                if let Some(why) = &pool.fail {
                    return Err(why.clone());
                }
                pool.endpoints
                    .remove(&req.id)
                    .map(drop)
                    .ok_or(format!("no endpoint {}", req.id))?;
                Ok(0)
            }
            control::IOCTL_SB_SET_FALLBACK => {
                let req: SetFallback = exact(input, "SET_FALLBACK")?;
                let e = pool
                    .endpoints
                    .get_mut(&req.id)
                    .ok_or(format!("no endpoint {}", req.id))?;
                if !control::fallback_allowed(e.kind, req.fallback) {
                    return Err(format!("fallback {} not allowed for kind {}", req.fallback, e.kind));
                }
                e.fallback = req.fallback;
                Ok(0)
            }
            other => Err(format!("unknown IOCTL {other:#x}")),
        }
    }
}

/// The real driver: its control device, opened by path (`sb_ring::control::CONTROL_PATH`).
#[cfg(windows)]
pub struct DeviceTransport {
    handle: windows::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
unsafe impl Send for DeviceTransport {}

#[cfg(windows)]
impl DeviceTransport {
    pub fn open() -> Result<Self, String> {
        use windows::Win32::Foundation::{
            ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, GENERIC_READ, GENERIC_WRITE,
        };
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE, OPEN_EXISTING,
        };
        use windows::core::HSTRING;
        let path = HSTRING::from(control::CONTROL_PATH);
        let handle = unsafe {
            CreateFileW(
                &path,
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        }
        .map_err(|e| {
            let code = e.code();
            if code == ERROR_FILE_NOT_FOUND.to_hresult() || code == ERROR_PATH_NOT_FOUND.to_hresult() {
                "the soundboard driver isn't installed".to_string()
            } else if code == ERROR_ACCESS_DENIED.to_hresult() {
                // The driver's control device is exclusive and SDDL-protected.
                "the soundboard driver refused the controller: another controller has it open, \
                 or this account isn't allowed to"
                    .to_string()
            } else {
                format!("open the soundboard driver: {e}")
            }
        })?;
        Ok(Self { handle })
    }
}

#[cfg(windows)]
impl Transport for DeviceTransport {
    fn ioctl(&mut self, code: u32, input: &[u8], output: &mut [u8]) -> Result<usize, String> {
        use windows::Win32::System::IO::DeviceIoControl;
        let mut returned = 0u32;
        unsafe {
            DeviceIoControl(
                self.handle,
                code,
                (!input.is_empty()).then_some(input.as_ptr().cast()),
                input.len() as u32,
                (!output.is_empty()).then_some(output.as_mut_ptr().cast()),
                output.len() as u32,
                Some(&mut returned),
                None,
            )
        }
        .map_err(|e| e.to_string())?;
        Ok(returned as usize)
    }
}

#[cfg(windows)]
impl Drop for DeviceTransport {
    fn drop(&mut self) {
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.handle) };
    }
}

/// Work for the driver worker.
#[derive(Debug, Clone, PartialEq)]
pub enum DriverJob {
    /// Create an endpoint of `kind` (`control::KIND_*`) in slot `id`, named `name`;
    /// answered with `Msg::DriverDone { op }`.
    Create {
        op: u64,
        id: u32,
        kind: u32,
        name: String,
    },
    /// Destroy the endpoint in slot `id`; answered with `Msg::DriverDone { op }`.
    Destroy { op: u64, id: u32 },
    Stop,
}

impl DriverJob {
    fn op(&self) -> Option<u64> {
        match self {
            DriverJob::Create { op, .. } | DriverJob::Destroy { op, .. } => Some(*op),
            DriverJob::Stop => None,
        }
    }
}

impl From<&Endpoint> for PoolEndpoint {
    fn from(e: &Endpoint) -> Self {
        PoolEndpoint {
            // Being created or ready: it's there (Windows' endpoint follows when ready).
            enabled: e.state != control::STATE_REMOVING,
            flow: e.flow,
            name: e.name.clone(),
            // Linked to Windows' endpoint by the state, through `instance`.
            device: None,
            instance: e.instance.clone(),
        }
    }
}

/// How the worker waits for the driver.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// First wait after a failed open; doubles up to `retry_max`.
    pub retry_first: Duration,
    pub retry_max: Duration,
    /// How often a connected worker checks the driver is still there.
    pub heartbeat: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            retry_first: Duration::from_millis(250),
            retry_max: Duration::from_secs(5),
            heartbeat: Duration::from_secs(2),
        }
    }
}

/// Run the driver worker: open with `open` (again and again while it fails), report the
/// pool, then take jobs.
pub fn spawn(
    open: impl FnMut() -> Result<Box<dyn Transport>, String> + Send + 'static,
    inbox: Inbox,
) -> (Sender<DriverJob>, std::thread::JoinHandle<()>) {
    spawn_with(open, Timing::default(), inbox)
}

pub fn spawn_with(
    mut open: impl FnMut() -> Result<Box<dyn Transport>, String> + Send + 'static,
    timing: Timing,
    inbox: Inbox,
) -> (Sender<DriverJob>, std::thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    let thread = std::thread::Builder::new()
        .name("sb-driver".into())
        .spawn(move || {
            // What the actor was last told is wrong, so a retry that fails the same way is quiet.
            let mut missing: Option<String> = None;
            let mut wait = timing.retry_first;
            loop {
                match open().and_then(ControlClient::open) {
                    Ok(client) => {
                        wait = timing.retry_first;
                        match connected(client, &rx, &inbox, timing.heartbeat) {
                            Gone::Stopped => return,
                            Gone::Lost(why) => {
                                eprintln!("driver: {why}");
                                missing = Some(why);
                            }
                        }
                    }
                    Err(e) => {
                        if missing.as_ref() != Some(&e) {
                            let _ = inbox.send(Msg::Observed(Observation::Driver(DriverStatus::Missing(e.clone()))));
                            missing = Some(e);
                        }
                    }
                }
                let why = missing.clone().unwrap_or_default();
                if !refuse_until(Instant::now() + wait, &rx, &inbox, &why) {
                    return;
                }
                wait = (wait * 2).min(timing.retry_max);
            }
        })
        .expect("spawn the driver worker");
    (tx, thread)
}

enum Gone {
    Stopped,
    /// The driver went away; its pool has been reported gone, and the actor told this.
    Lost(String),
}

/// No driver until `deadline`: jobs fail with `why`. `false` once told to stop.
fn refuse_until(deadline: Instant, rx: &Receiver<DriverJob>, inbox: &Inbox, why: &str) -> bool {
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(DriverJob::Stop) | Err(RecvTimeoutError::Disconnected) => return false,
            Ok(job) => {
                if let Some(op) = job.op() {
                    let _ = inbox.send(Msg::DriverDone {
                        op,
                        result: Err(why.to_owned()),
                    });
                }
            }
            Err(RecvTimeoutError::Timeout) => return true,
        }
    }
}

/// Serve jobs over an open driver until it goes away or the worker is stopped.
fn connected(mut client: ControlClient, rx: &Receiver<DriverJob>, inbox: &Inbox, heartbeat: Duration) -> Gone {
    let mut known: BTreeMap<u32, Endpoint> = BTreeMap::new();
    let mut report = |client: &mut ControlClient, first: bool| {
        let mut out = Vec::new();
        if first {
            out.push(Observation::Driver(DriverStatus::Ready));
            out.push(Observation::DriverSlots(client.slots()));
        }
        match client.list() {
            Ok(list) => {
                let now: BTreeMap<u32, Endpoint> = list.into_iter().map(|e| (e.id, e)).collect();
                for id in known.keys().filter(|id| !now.contains_key(id)) {
                    out.push(Observation::Endpoint { id: *id, state: None });
                }
                for (id, e) in &now {
                    if known.get(id) != Some(e) {
                        out.push(Observation::Endpoint {
                            id: *id,
                            state: Some(e.into()),
                        });
                    }
                }
                known = now;
            }
            Err(e) => eprintln!("driver: listing endpoints: {e}"),
        }
        if !out.is_empty() {
            let _ = inbox.send(Msg::ObservedAll(out));
        }
    };
    report(&mut client, true);
    let mut next_check = Instant::now() + heartbeat;
    let lost = loop {
        match rx.recv_timeout(next_check.saturating_duration_since(Instant::now())) {
            Ok(job @ (DriverJob::Create { .. } | DriverJob::Destroy { .. })) => {
                let op = job.op().unwrap_or_default();
                let result = match job {
                    DriverJob::Create { id, kind, name, .. } => client.create(Some(id), kind, false, &name).map(drop),
                    DriverJob::Destroy { id, .. } => client.destroy(id),
                    DriverJob::Stop => unreachable!(),
                };
                // A failure may be the driver leaving rather than a refusal: check before
                // reporting the pool.
                let gone = result.as_ref().err().and_then(|_| client.ping().err());
                if gone.is_none() {
                    report(&mut client, false);
                }
                let _ = inbox.send(Msg::DriverDone { op, result });
                if let Some(why) = gone {
                    break why;
                }
            }
            Ok(DriverJob::Stop) | Err(RecvTimeoutError::Disconnected) => return Gone::Stopped,
            Err(RecvTimeoutError::Timeout) => {
                if let Err(why) = client.ping() {
                    break why;
                }
                next_check = Instant::now() + heartbeat;
            }
        }
    };
    // Close the handle before anything else: the old driver can't unload while we hold it.
    drop(client);
    let why = format!("the soundboard driver went away ({lost})");
    let mut out: Vec<Observation> = known
        .keys()
        .map(|id| Observation::Endpoint { id: *id, state: None })
        .collect();
    out.push(Observation::Driver(DriverStatus::Missing(why.clone())));
    let _ = inbox.send(Msg::ObservedAll(out));
    Gone::Lost(why)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(d: &FakeDriver) -> ControlClient {
        ControlClient::open(Box::new(d.clone())).unwrap()
    }

    #[test]
    fn endpoints_through_the_abi() {
        let d = FakeDriver::new(4);
        let mut c = client(&d);
        assert_eq!(c.slots(), 4);
        assert!(c.list().unwrap().is_empty(), "nothing exists at boot");

        assert_eq!(c.create(Some(2), control::KIND_SPEAKER, false, "Discord").unwrap(), 2);
        assert_eq!(c.create(None, control::KIND_CABLE, true, "Cable").unwrap(), 0, "lowest free");
        let list = c.list().unwrap();
        assert_eq!(list.len(), 2);
        let e = list.iter().find(|e| e.id == 2).unwrap();
        assert_eq!((e.kind, e.flow, e.state), (control::KIND_SPEAKER, Flow::Render, control::STATE_READY));
        assert_eq!(e.name, "Discord");
        assert_eq!(e.instance, FakeDriver::instance_id(2, control::KIND_SPEAKER));
        assert!(list.iter().find(|e| e.id == 0).unwrap().loopback_fallback);

        // Refusals: a busy slot, a slot past the end, loopback on a speaker.
        assert!(c.create(Some(2), control::KIND_MIC, false, "x").unwrap_err().contains("busy"));
        assert!(c.create(Some(9), control::KIND_MIC, false, "x").is_err());
        assert!(c.create(None, control::KIND_SPEAKER, true, "x").unwrap_err().contains("not allowed"));
        assert!(c.set_fallback(2, true).is_err());
        c.set_fallback(0, false).unwrap();

        c.destroy(2).unwrap();
        assert!(c.list().unwrap().iter().all(|e| e.id != 2));
        assert!(c.destroy(2).unwrap_err().contains("no endpoint 2"));
        // A very long name is cut to fit, control characters become spaces, empty is named.
        let id = c.create(None, control::KIND_MIC, false, &"y".repeat(200)).unwrap();
        assert_eq!(c.list().unwrap().iter().find(|e| e.id == id).unwrap().name.len(), TEXT / 2);
        let id = c.create(None, control::KIND_MIC, false, "a\tb").unwrap();
        assert_eq!(c.list().unwrap().iter().find(|e| e.id == id).unwrap().name, "a b");
        c.destroy(id).unwrap();
        let id = c.create(None, control::KIND_MIC, false, "  ").unwrap();
        assert_eq!(c.list().unwrap().iter().find(|e| e.id == id).unwrap().name, "Soundboard");
        // Slots 0, 1, 2 are taken: 3 is the last, then it's full.
        assert_eq!(c.create(None, control::KIND_MIC, false, "x").unwrap(), 3);
        assert!(c.create(None, control::KIND_MIC, false, "x").unwrap_err().contains("in use"));
    }

    #[test]
    fn the_fake_refuses_what_the_driver_must_refuse() {
        let mut d = FakeDriver::new(2);
        let mut out = [0u8; 4];
        let good = CreateEndpoint {
            id: control::ID_ANY,
            kind: control::KIND_SPEAKER,
            fallback: control::FALLBACK_SILENCE,
            _reserved: 0,
            name: driver_name("ok"),
        };
        // Short, long and garbage requests.
        assert!(d.ioctl(control::IOCTL_SB_CREATE_ENDPOINT, &[1, 2, 3], &mut out).is_err());
        let mut big = bytes_of(&good).to_vec();
        big.push(0);
        assert!(d.ioctl(control::IOCTL_SB_CREATE_ENDPOINT, &big, &mut out).is_err());
        for bad in [
            CreateEndpoint { kind: 0, ..good },
            CreateEndpoint { kind: 7, ..good },
            CreateEndpoint { fallback: 5, ..good },
            CreateEndpoint { fallback: control::FALLBACK_LOOPBACK, ..good },
            CreateEndpoint { name: [b'a' as u16; TEXT], ..good },
            CreateEndpoint { name: [0; TEXT], ..good },
            CreateEndpoint { id: 2, ..good },
        ] {
            assert!(d.ioctl(control::IOCTL_SB_CREATE_ENDPOINT, bytes_of(&bad), &mut out).is_err(), "{bad:?}");
        }
        // No room for the reply: refused before anything is created.
        assert!(d.ioctl(control::IOCTL_SB_CREATE_ENDPOINT, bytes_of(&good), &mut [0u8; 2]).is_err());
        assert_eq!(d.ioctl(control::IOCTL_SB_CREATE_ENDPOINT, bytes_of(&good), &mut out).unwrap(), 4);
        assert!(d.ioctl(control::IOCTL_SB_DESTROY_ENDPOINT, &[0, 0], &mut []).is_err());
        assert!(d.ioctl(0x1234, &[], &mut out).is_err());
        // A list into a small buffer returns what fits.
        d.ioctl(control::IOCTL_SB_CREATE_ENDPOINT, bytes_of(&good), &mut out).unwrap();
        let mut one = vec![0u8; size_of::<EndpointInfo>() + 10];
        assert_eq!(
            d.ioctl(control::IOCTL_SB_LIST_ENDPOINTS, &[], &mut one).unwrap(),
            size_of::<EndpointInfo>()
        );
    }

    const FAST: Timing = Timing {
        retry_first: Duration::from_millis(5),
        retry_max: Duration::from_millis(20),
        heartbeat: Duration::from_millis(20),
    };

    /// The next message the worker sends, within a second.
    fn next(rx: &Receiver<Msg>) -> Msg {
        rx.recv_timeout(Duration::from_secs(1)).expect("a message from the driver worker")
    }

    /// Messages until one matches; panics after a second.
    fn until(rx: &Receiver<Msg>, mut want: impl FnMut(&Msg) -> bool) -> Vec<Msg> {
        let mut seen = Vec::new();
        loop {
            let m = next(rx);
            let done = want(&m);
            seen.push(m);
            if done {
                return seen;
            }
        }
    }

    fn says_ready(m: &Msg) -> bool {
        matches!(m, Msg::ObservedAll(all) if all.first() == Some(&Observation::Driver(DriverStatus::Ready)))
    }

    fn says_missing(m: &Msg) -> Option<&str> {
        fn missing(o: &Observation) -> Option<&str> {
            match o {
                Observation::Driver(DriverStatus::Missing(why)) => Some(why.as_str()),
                _ => None,
            }
        }
        match m {
            Msg::Observed(o) => missing(o),
            Msg::ObservedAll(all) => all.iter().find_map(missing),
            _ => None,
        }
    }

    /// A handle on a fake driver that counts itself, so tests see when the worker closes it.
    struct Handle {
        d: FakeDriver,
        open: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl Transport for Handle {
        fn ioctl(&mut self, code: u32, input: &[u8], output: &mut [u8]) -> Result<usize, String> {
            self.d.ioctl(code, input, output)
        }
    }
    impl Drop for Handle {
        fn drop(&mut self) {
            self.open.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Opens `d` like `DeviceTransport` would: fails while it's removed.
    fn opener(
        d: &FakeDriver,
        open: &Arc<std::sync::atomic::AtomicUsize>,
    ) -> impl FnMut() -> Result<Box<dyn Transport>, String> + Send + 'static {
        let (d, open) = (d.clone(), open.clone());
        move || {
            if d.is_removed() {
                return Err("the soundboard driver isn't installed".into());
            }
            open.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Box::new(Handle {
                d: d.clone(),
                open: open.clone(),
            }))
        }
    }

    fn create(op: u64, id: u32) -> DriverJob {
        DriverJob::Create {
            op,
            id,
            kind: control::KIND_SPEAKER,
            name: "Discord".into(),
        }
    }

    fn done(m: &Msg, want: u64) -> bool {
        matches!(m, Msg::DriverDone { op, .. } if *op == want)
    }

    #[test]
    fn a_driver_installed_later_is_found() {
        let d = FakeDriver::new(2);
        d.set_removed(true);
        let open = Arc::default();
        let (inbox, rx) = mpsc::channel();
        let (jobs, thread) = spawn_with(opener(&d, &open), FAST, inbox);

        assert_eq!(says_missing(&next(&rx)), Some("the soundboard driver isn't installed"));
        // Meanwhile jobs fail at once, with why.
        jobs.send(create(1, 1)).unwrap();
        let Msg::DriverDone { op: 1, result: Err(why) } = next(&rx) else { panic!() };
        assert!(why.contains("isn't installed"));
        // Several retries fail the same way: the actor isn't told again.
        std::thread::sleep(FAST.retry_max * 3);
        assert!(rx.try_recv().is_err(), "the same failure is reported once");

        d.set_removed(false);
        let seen = until(&rx, says_ready);
        assert!(seen.iter().all(|m| says_missing(m).is_none()));
        jobs.send(create(2, 0)).unwrap();
        let seen = until(&rx, |m| done(m, 2));
        assert!(matches!(seen.last(), Some(Msg::DriverDone { result: Ok(()), .. })));

        jobs.send(DriverJob::Stop).unwrap();
        thread.join().unwrap();
        assert_eq!(open.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn a_driver_that_goes_away_is_let_go_and_found_again() {
        use std::sync::atomic::Ordering::SeqCst;
        let d = FakeDriver::new(3);
        let open = Arc::default();
        let (inbox, rx) = mpsc::channel();
        let (jobs, thread) = spawn_with(opener(&d, &open), FAST, inbox);
        until(&rx, says_ready);
        jobs.send(create(1, 2)).unwrap();
        until(&rx, |m| done(m, 1));

        // The driver is being removed (an update): the heartbeat notices, and the handle is
        // closed before the actor hears, so the old driver can unload.
        d.set_removed(true);
        let seen = until(&rx, |m| says_missing(m).is_some());
        assert_eq!(open.load(SeqCst), 0, "the handle is closed");
        let Some(Msg::ObservedAll(all)) = seen.last() else { panic!() };
        assert!(all.contains(&Observation::Endpoint { id: 2, state: None }), "endpoint 2 gone");
        assert!(says_missing(seen.last().unwrap()).unwrap().contains("went away"));
        // Then it's simply not installed, until the new one is.
        assert_eq!(says_missing(&next(&rx)), Some("the soundboard driver isn't installed"));

        d.set_removed(false);
        let seen = until(&rx, says_ready);
        let Some(Msg::ObservedAll(all)) = seen.last() else { panic!() };
        // A fresh driver: no endpoints (routing creates them again), and its slot count.
        assert!(all.iter().all(|o| !matches!(o, Observation::Endpoint { .. })));
        assert!(all.contains(&Observation::DriverSlots(3)));
        assert_eq!(open.load(SeqCst), 1);

        jobs.send(DriverJob::Stop).unwrap();
        thread.join().unwrap();
    }

    #[test]
    fn a_refused_job_keeps_the_driver() {
        let d = FakeDriver::new(2);
        let open = Arc::default();
        let (inbox, rx) = mpsc::channel();
        let (jobs, thread) = spawn_with(opener(&d, &open), FAST, inbox);
        until(&rx, says_ready);
        d.fail_jobs(Some("busy"));
        jobs.send(create(1, 1)).unwrap();
        let seen = until(&rx, |m| done(m, 1));
        assert!(matches!(seen.last(), Some(Msg::DriverDone { result: Err(why), .. }) if why == "busy"));
        // Still connected through a few heartbeats.
        std::thread::sleep(FAST.heartbeat * 4);
        while let Ok(m) = rx.try_recv() {
            assert!(says_missing(&m).is_none(), "{m:?}");
        }
        d.fail_jobs(None);
        jobs.send(create(2, 0)).unwrap();
        let seen = until(&rx, |m| done(m, 2));
        assert!(matches!(seen.last(), Some(Msg::DriverDone { result: Ok(()), .. })));
        jobs.send(DriverJob::Stop).unwrap();
        thread.join().unwrap();
    }

    #[test]
    fn a_job_that_finds_the_driver_gone_fails_and_lets_go() {
        let d = FakeDriver::new(2);
        let open = Arc::default();
        let (inbox, rx) = mpsc::channel();
        // A heartbeat too slow to notice first: the job does.
        let slow = Timing {
            heartbeat: Duration::from_secs(60),
            ..FAST
        };
        let (jobs, thread) = spawn_with(opener(&d, &open), slow, inbox);
        until(&rx, says_ready);
        d.set_removed(true);
        jobs.send(create(1, 1)).unwrap();
        let seen = until(&rx, |m| says_missing(m).is_some());
        assert!(seen.iter().any(|m| matches!(m, Msg::DriverDone { op: 1, result: Err(_) })));
        assert_eq!(open.load(std::sync::atomic::Ordering::SeqCst), 0);
        jobs.send(DriverJob::Stop).unwrap();
        thread.join().unwrap();
    }

    #[test]
    fn a_driver_with_another_abi_is_refused() {
        struct Old;
        impl Transport for Old {
            fn ioctl(&mut self, _: u32, _: &[u8], out: &mut [u8]) -> Result<usize, String> {
                let info = DriverInfo {
                    abi_version: 99,
                    driver_version: 0,
                    max_endpoints: 0,
                    _reserved: 0,
                };
                out[..16].copy_from_slice(bytes_of(&info));
                Ok(16)
            }
        }
        assert!(ControlClient::open(Box::new(Old)).err().unwrap().contains("ABI 99"));
    }
}
