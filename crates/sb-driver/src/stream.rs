//! Render and capture streams: ACX's create-stream callbacks, the stream and RT
//! callbacks, the packets `audiodg` writes into (render) or reads from (capture), and
//! the timer that plays or records them in real time.
//! Port of the sample's RenderCircuit.cpp / CaptureCircuit.cpp (EvtAcxCircuitCreateStream)
//! and Common/StreamEngine.cpp (CStreamEngine, CRenderStreamEngine, CCaptureStreamEngine).
//!
//! Where the audio goes: if the engine has attached a ring to this half of the endpoint
//! (attach.rs), into or out of that ring, and the engine's event is signaled each pass.
//! Otherwise the fallback the controller set for the endpoint: silence (render audio
//! dropped, capture silent), or for a cable, loopback: its render audio comes out of its
//! capture side through the child's [`LoopbackRing`](crate::endpoint::LoopbackRing).
//!
//! Concurrency: the timer runs at DISPATCH_LEVEL while ACX calls the other callbacks
//! at PASSIVE_LEVEL, so what they share is reached through `&StreamContext` only:
//! - `running`, `current_packet`, `last_packet_start` and `timer` are atomics,
//! - the clock sits behind `clock_lock` (see [`StreamContext::with_clock`]).
//!
//! A `&mut StreamContext` is made only where the timer can't exist: in
//! `evt_create_stream`, and in AllocateRtPackets / FreeRtPackets, which ACX calls
//! while the stream is stopped.

use core::{
    cell::UnsafeCell,
    mem::size_of,
    ptr::{self, null_mut},
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering},
};

use wdk::{nt_success, println};
use wdk_sys::{ntddk::*, *};

use crate::acx::{
    ACX_RTPACKET, ACXCIRCUIT, ACXDATAFORMAT, ACXOBJECTBAG, ACXPIN, ACXSTREAM, PACX_RTPACKET,
    PACXSTREAM_INIT,
};
use crate::attach::{RingSide, slot_index};
use crate::circuit::Flow;
use crate::clock::Clock;
use crate::endpoint::EndpointContext;
use crate::pcm::{self, PcmFrame};
use crate::wdf_init::{self, acx_rt_stream_callbacks, acx_stream_callbacks};
use crate::{acx_call, wdf_context};

const PAGE_SIZE: u32 = 0x1000;
pub const MAX_PACKET_COUNT: usize = 2;
/// The most packets one late timer pass completes before counting the rest as glitch.
pub const MAX_CATCH_UP: u32 = 4;
/// A cable's capture side keeps at most this many packets of its render side queued
/// (≈20 ms): older audio is skipped rather than played late.
const LOOPBACK_MAX_LATENCY_PACKETS: u64 = 2;

/// GetHwLatency: FIFO size and delay, as in the sample.
const HW_FIFO_SIZE: u32 = 128;
const HW_DELAY: u32 = 0;

// Shows up as "RtPk" in !poolused / poolmon.
const TAG: u32 = u32::from_le_bytes(*b"RtPk");

/// {9E90EA20-B493-4FD1-A1A8-7E1361A956CF}
const AUDIO_SIGNALPROCESSINGMODE_RAW: GUID = GUID {
    Data1: 0x9e90_ea20,
    Data2: 0xb493,
    Data3: 0x4fd1,
    Data4: [0xa1, 0xa8, 0x7e, 0x13, 0x61, 0xa9, 0x56, 0xcf],
};

/// Everything a stream keeps. Lives in WDF's context memory on the stream, so it
/// is zero-filled at creation and freed with the stream, without Drop.
pub struct StreamContext {
    /// Render or capture: which RT callbacks it has and what a timer pass does.
    pub flow: Flow,
    /// The endpoint child's context: its loopback ring (cables) and the engine's
    /// attachments. The child outlives its circuits' streams.
    pub endpoint: *const EndpointContext,
    pub format: ACXDATAFORMAT,
    pub avg_bytes_per_sec: u32,
    pub block_align: u32,
    pub packet_count: u32,
    pub packet_size: u32,
    pub first_packet_offset: u32,
    pub packet_offsets: [u32; MAX_PACKET_COUNT],
    /// Where each packet's audio starts (buffer + offset). Non-paged, so the timer
    /// can touch it at DISPATCH_LEVEL.
    pub packet_bufs: [*mut u8; MAX_PACKET_COUNT],
    /// Created in PrepareHardware, deleted in ReleaseHardware; null otherwise.
    pub timer: AtomicPtr<WDFTIMER__>,
    /// Between Run and Pause/ReleaseHardware. A timer pass that finds it false does nothing.
    pub running: AtomicBool,
    /// The packet the "hardware" is playing now; packets before it are complete.
    pub current_packet: AtomicU64,
    /// Capture: the QPC time the newest full packet (`current_packet - 1`) started.
    pub last_packet_start: AtomicU64,
    /// All zero is an initialized spin lock (KeInitializeSpinLock just writes 0).
    clock_lock: UnsafeCell<KSPIN_LOCK>,
    /// Only touched under `clock_lock`, through `with_clock`.
    clock: UnsafeCell<Clock>,
}
wdf_context!(StreamContext);

impl StreamContext {
    /// Runs `f` with the clock, holding `clock_lock` (at DISPATCH_LEVEL meanwhile).
    /// `f` must not call `with_clock` again: the lock isn't recursive.
    pub fn with_clock<R>(&self, f: impl FnOnce(&mut Clock) -> R) -> R {
        // SAFETY: `clock_lock` is a valid spin lock that lives as long as the
        // context; UnsafeCell makes the kernel writing to it through `&self` sound.
        let irql = unsafe { KeAcquireSpinLockRaiseToDpc(self.clock_lock.get()) };
        // SAFETY: we hold `clock_lock`, and all access to `clock` goes through
        // here, so this is the only reference to it until we release the lock.
        let r = f(unsafe { &mut *self.clock.get() });
        // SAFETY: acquired above, at `irql`.
        unsafe { KeReleaseSpinLock(self.clock_lock.get(), irql) };
        r
    }

    fn timer(&self) -> WDFTIMER {
        self.timer.load(Ordering::Acquire)
    }
}

/// The stream's context, shared (see the module docs for why not `&mut`).
///
/// # Safety
/// `stream` must be a live stream created by [`create_stream`].
unsafe fn context<'a>(stream: ACXSTREAM) -> &'a StreamContext {
    // SAFETY: the caller guarantees `stream` is live and carries a StreamContext;
    // WDF keeps the context for as long as the stream exists.
    unsafe { &*wdf_context::get::<StreamContext, _>(stream) }
}

// ---- Create ---------------------------------------------------------------------

/// EvtAcxCircuitCreateStream of render circuits.
pub extern "C" fn evt_create_render_stream(
    device: WDFDEVICE,
    circuit: ACXCIRCUIT,
    pin: ACXPIN,
    stream_init: PACXSTREAM_INIT,
    format: ACXDATAFORMAT,
    signal_processing_mode: *const GUID,
    var_arguments: ACXOBJECTBAG,
) -> NTSTATUS {
    create_stream(Flow::Render, device, circuit, pin, stream_init, format, signal_processing_mode, var_arguments)
}

/// EvtAcxCircuitCreateStream of capture circuits.
pub extern "C" fn evt_create_capture_stream(
    device: WDFDEVICE,
    circuit: ACXCIRCUIT,
    pin: ACXPIN,
    stream_init: PACXSTREAM_INIT,
    format: ACXDATAFORMAT,
    signal_processing_mode: *const GUID,
    var_arguments: ACXOBJECTBAG,
) -> NTSTATUS {
    create_stream(Flow::Capture, device, circuit, pin, stream_init, format, signal_processing_mode, var_arguments)
}

/// ACX wants a `flow` stream on our host pin in `format`. `device` is the endpoint
/// child the circuit belongs to.
#[allow(clippy::too_many_arguments)]
fn create_stream(
    flow: Flow,
    device: WDFDEVICE,
    circuit: ACXCIRCUIT,
    _pin: ACXPIN,
    stream_init: PACXSTREAM_INIT,
    format: ACXDATAFORMAT,
    signal_processing_mode: *const GUID,
    _var_arguments: ACXOBJECTBAG,
) -> NTSTATUS {
    println!("soundboard-vad: EvtAcxCircuitCreateStream ({flow:?})");

    debug_assert!(!circuit.is_null());
    // Our pin only lists RAW formats, so ACX only asks for RAW.
    debug_assert!(
        signal_processing_mode.is_null()
            // SAFETY: checked non-null just before; ACX passes a valid GUID.
            || guid_eq(unsafe { &*signal_processing_mode }, &AUDIO_SIGNALPROCESSINGMODE_RAW)
    );

    // 1. Read and check the format first, so a bad one never creates a stream.
    let get_bps =
        acx_fn!(AcxDataFormatGetAverageBytesPerSecTableIndex as PFN_ACXDATAFORMATGETAVERAGEBYTESPERSEC);
    let get_align = acx_fn!(AcxDataFormatGetBlockAlignTableIndex as PFN_ACXDATAFORMATGETBLOCKALIGN);
    // SAFETY: `format` is the live ACXDATAFORMAT ACX passed for this stream.
    let avg_bytes_per_sec = unsafe { get_bps(acx_call::globals(), format) };
    // SAFETY: same handle.
    let block_align = unsafe { get_align(acx_call::globals(), format) };
    if block_align == 0 || avg_bytes_per_sec == 0 {
        println!("soundboard-vad: bad format: {avg_bytes_per_sec} B/s, block {block_align}");
        return STATUS_INVALID_PARAMETER;
    }

    let mut freq = LARGE_INTEGER { QuadPart: 0 };
    // SAFETY: `freq` is a valid out-parameter; the kernel writes the QPC frequency into it.
    let _ = unsafe { KeQueryPerformanceCounter(&mut freq) };
    // SAFETY: every bit pattern of the union is a valid i64.
    let Some(clock) = Clock::new(unsafe { freq.QuadPart }, avg_bytes_per_sec) else {
        return STATUS_INVALID_PARAMETER;
    };

    // 2. Stream callbacks (state changes).
    let mut cb = acx_stream_callbacks();
    cb.EvtAcxStreamPrepareHardware = Some(evt_stream_prepare_hardware);
    cb.EvtAcxStreamReleaseHardware = Some(evt_stream_release_hardware);
    cb.EvtAcxStreamRun = Some(evt_stream_run);
    cb.EvtAcxStreamPause = Some(evt_stream_pause);
    let assign_cb = acx_fn!(
        AcxStreamInitAssignAcxStreamCallbacksTableIndex as PFN_ACXSTREAMINITASSIGNACXSTREAMCALLBACKS
    );
    // SAFETY: `stream_init` is live and not yet consumed by AcxRtStreamCreate;
    // `cb` is initialized and sized, and ACX copies it.
    check!("AcxStreamInitAssignAcxStreamCallbacks", unsafe {
        assign_cb(acx_call::globals(), stream_init, &mut cb)
    });

    // 3. RT stream callbacks (packets and position).
    let mut rt = acx_rt_stream_callbacks();
    rt.EvtAcxStreamGetHwLatency = Some(evt_stream_get_hw_latency);
    rt.EvtAcxStreamAllocateRtPackets = Some(evt_stream_allocate_rt_packets);
    rt.EvtAcxStreamFreeRtPackets = Some(evt_stream_free_rt_packets);
    match flow {
        Flow::Render => rt.EvtAcxStreamSetRenderPacket = Some(evt_stream_set_render_packet),
        Flow::Capture => rt.EvtAcxStreamGetCapturePacket = Some(evt_stream_get_capture_packet),
    }
    rt.EvtAcxStreamGetCurrentPacket = Some(evt_stream_get_current_packet);
    rt.EvtAcxStreamGetPresentationPosition = Some(evt_stream_get_presentation_position);
    let assign_rt = acx_fn!(
        AcxStreamInitAssignAcxRtStreamCallbacksTableIndex as PFN_ACXSTREAMINITASSIGNACXRTSTREAMCALLBACKS
    );
    // SAFETY: as above; `rt` is initialized and sized, and ACX copies it.
    check!("AcxStreamInitAssignAcxRtStreamCallbacks", unsafe {
        assign_rt(acx_call::globals(), stream_init, &mut rt)
    });

    // 4. Event-driven mode: lets the timer wake audiodg (AcxRtStreamNotifyPacketComplete).
    let set_notif = acx_fn!(
        AcxStreamInitSetAcxRtStreamSupportsNotificationsTableIndex
            as PFN_ACXSTREAMINITSETACXRTSTREAMSUPPORTSNOTIFICATIONS
    );
    // SAFETY: `stream_init` is live and not yet consumed by AcxRtStreamCreate.
    unsafe { set_notif(acx_call::globals(), stream_init) };

    // 5. Create the stream with a StreamContext on it.
    let mut attrs = wdf_context::attributes::<StreamContext>();
    let mut init = stream_init;
    let mut stream: ACXSTREAM = null_mut();
    let rt_stream_create = acx_fn!(AcxRtStreamCreateTableIndex as PFN_ACXRTSTREAMCREATE);
    // SAFETY: `device` and `circuit` are the handles ACX passed in; `attrs` is
    // initialized and names StreamContext; `init` is a pointer *to* the
    // PACXSTREAM_INIT, as the API requires (it may null it out); `stream` is a
    // valid out-slot.
    check!("AcxRtStreamCreate", unsafe {
        rt_stream_create(acx_call::globals(), device, circuit, &mut attrs, &mut init, &mut stream)
    });

    // SAFETY: AcxRtStreamCreate succeeded, so `stream` is live and carries a
    // zero-filled StreamContext. ACX calls none of its callbacks before this
    // returns, so this is the only reference.
    let ctx: &mut StreamContext = unsafe { &mut *wdf_context::get(stream) };
    // SAFETY: circuits are only created on endpoint children (endpoint.rs), and every
    // child carries an EndpointContext, filled before the child can start.
    let endpoint: *const EndpointContext = unsafe { wdf_context::get::<EndpointContext, _>(device) };
    // SAFETY: as above; `loopback` doesn't change until the child is destroyed.
    let loopback = unsafe { (*endpoint).loopback };
    ctx.flow = flow;
    ctx.endpoint = endpoint;
    // ACX keeps `format` for the stream's whole life (the sample stores it too).
    ctx.format = format;
    ctx.avg_bytes_per_sec = avg_bytes_per_sec;
    ctx.block_align = block_align;
    *ctx.clock.get_mut() = clock;

    let looped = if loopback.is_null() { "" } else { ", looped back" };
    println!("soundboard-vad: {flow:?} stream {avg_bytes_per_sec} B/s, block {block_align}{looped}");
    STATUS_SUCCESS
}

/// `IsEqualGUID`.
const fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.Data1 == b.Data1
        && a.Data2 == b.Data2
        && a.Data3 == b.Data3
        && u64::from_ne_bytes(a.Data4) == u64::from_ne_bytes(b.Data4)
}

// ---- Packets (StreamEngine.cpp:75-210) -------------------------------------------

pub extern "C" fn evt_stream_allocate_rt_packets(
    s: ACXSTREAM,
    count: u32,
    size: u32,
    packets: *mut PACX_RTPACKET,
) -> NTSTATUS {
    // SAFETY: ACX only calls this on a stream from create_stream.
    let flow = unsafe { context(s) }.flow;
    println!("soundboard-vad: AllocateRtPackets ({flow:?}): count={count} size={size}");

    if packets.is_null() || count == 0 || count as usize > MAX_PACKET_COUNT || size == 0 {
        return STATUS_INVALID_PARAMETER;
    }

    // Round PacketSize up to whole pages. Whole-page buffers mean no unrelated
    // kernel memory shares a page with what gets mapped into user space.
    let Some(alloc_len) = size.checked_add(PAGE_SIZE - 1).map(|n| n & !(PAGE_SIZE - 1)) else {
        return STATUS_INTEGER_OVERFLOW;
    };

    // Packet 0 ends exactly on a page boundary, so packet 1 (offset 0) begins on one.
    let first_offset = alloc_len - size;

    // The array itself. count <= MAX_PACKET_COUNT, so this multiply can't overflow.
    // ExAllocatePool2 zero-fills, so entries we haven't filled yet have a null MDL,
    // which free_packets skips. That makes the error path safe to share.
    let array_bytes = count as usize * size_of::<ACX_RTPACKET>();
    // SAFETY: plain non-paged allocation at PASSIVE_LEVEL.
    let array = unsafe { ExAllocatePool2(POOL_FLAG_NON_PAGED, array_bytes as _, TAG) } as PACX_RTPACKET;
    if array.is_null() {
        return STATUS_NO_MEMORY;
    }

    let mut offsets = [0u32; MAX_PACKET_COUNT];
    let mut bufs = [null_mut::<u8>(); MAX_PACKET_COUNT];

    for i in 0..count as usize {
        // 1. Page-rounded non-paged buffer.
        // SAFETY: as above.
        let buf = unsafe { ExAllocatePool2(POOL_FLAG_NON_PAGED, alloc_len as _, TAG) };
        if buf.is_null() {
            // SAFETY: `array` is ours, zero-filled, with entries 0..i filled.
            unsafe { free_packets(array, count) };
            return STATUS_NO_MEMORY;
        }

        // 2. MDL describing it. SecondaryBuffer = FALSE, ChargeQuota = TRUE (as in the sample).
        // SAFETY: `buf` is a live allocation of `alloc_len` bytes; no IRP to attach to.
        let mdl = unsafe { IoAllocateMdl(buf, alloc_len, 0, 1, ptr::null_mut()) };
        if mdl.is_null() {
            // SAFETY: `buf` came from ExAllocatePool2 with TAG and isn't in the array
            // yet, so free_packets won't free it as well.
            unsafe { ExFreePoolWithTag(buf, TAG) };
            // SAFETY: `array` is ours, zero-filled, with entries 0..i filled.
            unsafe { free_packets(array, count) };
            return STATUS_NO_MEMORY;
        }
        // SAFETY: `mdl` describes `buf`, which is non-paged pool.
        unsafe { MmBuildMdlForNonPagedPool(mdl) };

        // 3. Fill the element (the helper sets Size, the MDL descriptor, offset and length).
        let offset = if i == 0 { first_offset } else { 0 };
        // SAFETY: `i < count`, so the slot is inside the array.
        unsafe { array.add(i).write(wdf_init::acx_rtpacket(mdl, alloc_len, offset, size)) };
        offsets[i] = offset;
        // SAFETY: `offset + size <= alloc_len`, inside `buf`.
        bufs[i] = unsafe { buf.cast::<u8>().add(offset as usize) };
    }

    // SAFETY: ACX calls this while the stream is stopped (no timer exists), and
    // calls the stream's callbacks one at a time, so this is the only reference.
    let ctx: &mut StreamContext = unsafe { &mut *wdf_context::get(s) };
    ctx.packet_count = count;
    ctx.packet_size = size;
    ctx.first_packet_offset = first_offset;
    ctx.packet_offsets = offsets;
    ctx.packet_bufs = bufs;

    // SAFETY: `packets` is ACX's valid out-slot (checked non-null above).
    unsafe { *packets = array };
    STATUS_SUCCESS
}

pub extern "C" fn evt_stream_free_rt_packets(s: ACXSTREAM, packets: PACX_RTPACKET, count: u32) {
    if !packets.is_null() {
        // SAFETY: `packets` is the array AllocateRtPackets handed out, with `count` entries.
        unsafe { free_packets(packets, count) };
    }

    // SAFETY: as in AllocateRtPackets: the stream is stopped, so no timer exists.
    let ctx: &mut StreamContext = unsafe { &mut *wdf_context::get(s) };
    ctx.packet_count = 0;
    ctx.packet_size = 0;
    ctx.first_packet_offset = 0;
    ctx.packet_offsets = [0; MAX_PACKET_COUNT];
    ctx.packet_bufs = [null_mut(); MAX_PACKET_COUNT];
}

/// Frees every filled packet in reverse order (MDL, then its buffer), then the array.
/// Entries with a null MDL (never filled) are skipped.
///
/// # Safety
/// `array` must come from AllocateRtPackets (ExAllocatePool2 with TAG, zero-filled)
/// and hold `count` entries, each either filled by it or still zero.
unsafe fn free_packets(array: PACX_RTPACKET, count: u32) {
    for i in (0..count as usize).rev() {
        // SAFETY: `i < count`, inside the array; nothing else holds a reference to it.
        let p = unsafe { &mut *array.add(i) };
        // SAFETY: AllocateRtPackets fills the descriptor as an MDL (or leaves it zero),
        // so the MdlType member is the one in use.
        let mdl = unsafe { p.RtPacketBuffer.u.MdlType.Mdl };
        if mdl.is_null() {
            continue;
        }

        // MmGetMdlVirtualAddress is a macro, so do it by hand, and *before* IoFreeMdl.
        // SAFETY: `mdl` is live (freed just below).
        let va = unsafe { (*mdl).StartVa.cast::<u8>().add((*mdl).ByteOffset as usize) };

        // SAFETY: `mdl` came from IoAllocateMdl and is freed once.
        unsafe { IoFreeMdl(mdl) };
        // SAFETY: `va` is the buffer the MDL described: ExAllocatePool2 with TAG.
        unsafe { ExFreePoolWithTag(va.cast(), TAG) };
        p.RtPacketBuffer.u.MdlType.Mdl = null_mut();
    }
    // SAFETY: the array itself came from ExAllocatePool2 with TAG.
    unsafe { ExFreePoolWithTag(array.cast(), TAG) };
}

// ---- State changes (StreamEngine.cpp:215-440) -------------------------------------

/// Stop → Pause: create the timer (one pass per packet).
pub extern "C" fn evt_stream_prepare_hardware(s: ACXSTREAM) -> NTSTATUS {
    // SAFETY: ACX only calls this on a stream from evt_create_stream.
    let ctx = unsafe { context(s) };
    if !ctx.timer().is_null() {
        return STATUS_SUCCESS; // already prepared
    }

    let mut cfg = wdf_init::timer_config(Some(evt_stream_timer));
    cfg.UseHighResolutionTimer = 1; // WdfTrue. Runs at DISPATCH_LEVEL.

    // No ExecutionLevel = Passive here: the timer runs at DISPATCH_LEVEL.
    let mut attrs = wdf_init::object_attributes();
    attrs.ParentObject = s.cast(); // the timer dies with the stream at the latest

    let mut timer: WDFTIMER = null_mut();
    // SAFETY: `cfg` and `attrs` are initialized; `timer` is a valid out-slot.
    check!("WdfTimerCreate", unsafe {
        call_unsafe_wdf_function_binding!(WdfTimerCreate, &mut cfg, &mut attrs, &mut timer)
    });
    ctx.timer.store(timer, Ordering::Release);
    STATUS_SUCCESS
}

/// Pause → Stop: stop and delete the timer, and rewind to the start.
pub extern "C" fn evt_stream_release_hardware(s: ACXSTREAM) -> NTSTATUS {
    // SAFETY: ACX only calls this on a stream from evt_create_stream.
    let ctx = unsafe { context(s) };

    // First, so a pass that starts from now on returns without re-arming.
    ctx.running.store(false, Ordering::Release);

    let timer = ctx.timer.swap(null_mut(), Ordering::AcqRel);
    if !timer.is_null() {
        // The first stop waits for a pass that's running. That pass may have re-armed
        // the timer just before it saw `running == false`; the second stop cancels
        // that one (or waits for it, and it then returns without re-arming). After it,
        // the timer is idle and can't fire again.
        for _ in 0..2 {
            // SAFETY: `timer` is live (we only delete it below); Wait = TRUE is
            // allowed here, at PASSIVE_LEVEL.
            let _ = unsafe { call_unsafe_wdf_function_binding!(WdfTimerStop, timer, u8::from(true)) };
        }
        // SAFETY: `timer` is ours, idle, and no longer reachable from the context.
        unsafe { call_unsafe_wdf_function_binding!(WdfObjectDelete, timer.cast()) };
    }

    ctx.current_packet.store(0, Ordering::Release);
    ctx.last_packet_start.store(0, Ordering::Release);
    ctx.with_clock(Clock::reset);
    STATUS_SUCCESS
}

/// Pause → Run: start the clock and schedule the first pass.
pub extern "C" fn evt_stream_run(s: ACXSTREAM) -> NTSTATUS {
    // SAFETY: ACX only calls this on a stream from evt_create_stream.
    let ctx = unsafe { context(s) };
    let timer = ctx.timer();
    if timer.is_null() {
        return STATUS_INVALID_STATE_TRANSITION; // PrepareHardware never ran
    }
    if ctx.running.load(Ordering::Acquire) {
        return STATUS_SUCCESS; // already running
    }

    // Clock first, then `running`: a pass never sees `running` with a stopped clock.
    let now = qpc_now();
    let packet = ctx.current_packet.load(Ordering::Acquire);
    let size = ctx.packet_size;
    let (due, freq) = ctx.with_clock(|c| {
        c.start(now);
        (c.next_packet_due(packet, size), c.qpc_freq())
    });
    // A mic starting up hears from now on, not whatever queued while it was off: the
    // cable's loopback, and the engine's ring (which the engine keeps feeding while no app
    // records), keep at most the usual latency.
    if ctx.flow == Flow::Capture {
        // SAFETY: see StreamContext::endpoint: the child outlives the stream.
        let ep = unsafe { &*ctx.endpoint };
        // SAFETY: as above; the ring lives until the child is destroyed.
        if let Some(ring) = unsafe { ep.loopback.as_ref() } {
            ring.with(|r| r.drain());
        }
        let keep = LOOPBACK_MAX_LATENCY_PACKETS as usize * (ctx.packet_size as usize / FRAME_BYTES);
        ep.attach[slot_index(Flow::Capture)].with_side(|side| {
            if let RingSide::Consume(c) = side {
                c.skip_to(keep);
            }
        });
    }
    ctx.running.store(true, Ordering::Release);

    // WdfTimerStart wants 100 ns units, negative = relative; `due - now` is in QPC ticks.
    let rel_100ns = qpc_ticks_to_100ns(due - now, freq).max(1);
    // SAFETY: `timer` is live: deleted only in ReleaseHardware, which ACX never runs
    // at the same time as Run.
    let _ = unsafe { call_unsafe_wdf_function_binding!(WdfTimerStart, timer, -rel_100ns) };
    STATUS_SUCCESS
}

/// Run → Pause: stop the timer and freeze the position.
pub extern "C" fn evt_stream_pause(s: ACXSTREAM) -> NTSTATUS {
    // SAFETY: ACX only calls this on a stream from evt_create_stream.
    let ctx = unsafe { context(s) };
    if !ctx.running.swap(false, Ordering::AcqRel) {
        return STATUS_SUCCESS; // already paused
    }

    let timer = ctx.timer();
    if !timer.is_null() {
        // A pass that re-arms just before it sees `running == false` fires once more
        // and returns at its `running` check, so one stop is enough here.
        // SAFETY: `timer` is live (see Run); Wait = TRUE at PASSIVE_LEVEL.
        let _ = unsafe { call_unsafe_wdf_function_binding!(WdfTimerStop, timer, u8::from(true)) };
    }

    let now = qpc_now();
    ctx.with_clock(|c| c.rebase(now));
    STATUS_SUCCESS
}

// ---- What audiodg polls ----------------------------------------------------------

pub extern "C" fn evt_stream_get_hw_latency(_s: ACXSTREAM, fifo: *mut u32, delay: *mut u32) -> NTSTATUS {
    // SAFETY: ACX passes valid, writable out-pointers.
    unsafe { *fifo = HW_FIFO_SIZE };
    // SAFETY: as above.
    unsafe { *delay = HW_DELAY };
    STATUS_SUCCESS
}

pub extern "C" fn evt_stream_get_presentation_position(
    s: ACXSTREAM,
    pos: *mut u64,
    qpc: *mut u64,
) -> NTSTATUS {
    // SAFETY: ACX only calls this on a stream from evt_create_stream.
    let ctx = unsafe { context(s) };
    let now = qpc_now();
    let bytes = ctx.with_clock(|c| c.position_bytes(now));

    // `block_align` is never 0: evt_create_stream rejects such formats.
    // SAFETY: ACX passes valid, writable out-pointers.
    unsafe { *pos = bytes / u64::from(ctx.block_align) };
    // SAFETY: as above. QPC values are never negative.
    unsafe { *qpc = now as u64 };
    STATUS_SUCCESS
}

pub extern "C" fn evt_stream_get_current_packet(s: ACXSTREAM, cur: *mut u32) -> NTSTATUS {
    // SAFETY: ACX only calls this on a stream from evt_create_stream.
    let ctx = unsafe { context(s) };
    // ACX's packet numbers are ULONG: wrapping after 2^32 packets (497 days) is what C does too.
    let current = ctx.current_packet.load(Ordering::Acquire) as u32;
    // SAFETY: ACX passes a valid, writable out-pointer.
    unsafe { *cur = current };
    STATUS_SUCCESS
}

/// audiodg says it has filled `packet`. It must be the one after the packet that's
/// playing now (StreamEngine.cpp:819).
pub extern "C" fn evt_stream_set_render_packet(
    s: ACXSTREAM,
    packet: u32,
    _flags: u32,
    _eos_len: u32,
) -> NTSTATUS {
    // SAFETY: ACX only calls this on a stream from evt_create_stream.
    let ctx = unsafe { context(s) };
    let current = ctx.current_packet.load(Ordering::Acquire) as u32;

    if packet <= current {
        STATUS_DATA_LATE_ERROR // already played (or playing)
    } else if packet > current.wrapping_add(1) {
        STATUS_DATA_OVERRUN // further ahead than the ring holds
    } else {
        STATUS_SUCCESS
    }
}

/// Capture: which packet is the newest full one, and when it started
/// (StreamEngine.cpp:962). Before the first pass that's packet -1 (0xFFFFFFFF), as
/// in the sample.
pub extern "C" fn evt_stream_get_capture_packet(
    s: ACXSTREAM,
    last_packet: *mut u32,
    qpc_packet_start: *mut u64,
    more_data: *mut u8,
) -> NTSTATUS {
    // SAFETY: ACX only calls this on a stream from create_stream.
    let ctx = unsafe { context(s) };
    let last = (ctx.current_packet.load(Ordering::Acquire) as u32).wrapping_sub(1);
    let start = ctx.last_packet_start.load(Ordering::Acquire);
    // SAFETY: ACX passes valid, writable out-pointers.
    unsafe { *last_packet = last };
    // SAFETY: as above.
    unsafe { *qpc_packet_start = start };
    // SAFETY: as above.
    unsafe { *more_data = 0 };
    STATUS_SUCCESS
}

// ---- The timer: one pass per packet (StreamEngine.cpp:543-640) ---------------------

/// Completes the packet that just finished playing and re-arms for the next one.
/// Runs at DISPATCH_LEVEL: no paged memory, no waiting, no allocation.
extern "C" fn evt_stream_timer(timer: WDFTIMER) {
    // SAFETY: WDF passes our live timer, whose parent is the stream (PrepareHardware).
    let stream: ACXSTREAM =
        unsafe { call_unsafe_wdf_function_binding!(WdfTimerGetParentObject, timer) }.cast();
    // SAFETY: the parent stream outlives its child timer.
    let ctx = unsafe { context(stream) };

    // Paused or stopping: a pass that was already queued neither completes nor re-arms.
    if !ctx.running.load(Ordering::Acquire) {
        return;
    }

    let size = ctx.packet_size;
    let now = qpc_now();
    // Only this pass changes `current_packet` while the stream runs (Release resets
    // it with the timer stopped), so read once, publish once at the end.
    let first = ctx.current_packet.load(Ordering::Acquire);

    let (last, completion_qpc, last_start, due, freq) = ctx.with_clock(|clock| {
        // 1. The packet playing now (`first`) has ended.
        let mut last = first;
        let mut due = clock.next_packet_due(last + 1, size);

        // Slightly late: complete the packets whose end has already passed too.
        let mut caught_up = 0;
        while due <= now && caught_up < MAX_CATCH_UP {
            last += 1;
            due = clock.next_packet_due(last + 1, size);
            caught_up += 1;
        }

        // Far behind: count the time we can't deliver as glitch, so the clock
        // position falls back to the end of `last` and the next packet is due one
        // packet period from now.
        if due <= now {
            let delivered = (last + 1).saturating_mul(u64::from(size));
            let missed = clock.position_bytes(now).saturating_sub(delivered);
            clock.add_glitch(missed);
            due = clock.next_packet_due(last + 1, size);
        }

        // The packet's ideal end time: never in the future, and free of DPC jitter.
        let completion_qpc = clock.next_packet_due(last, size).min(now);
        (last, completion_qpc, clock.packet_start(last, size), due, clock.qpc_freq())
    });

    // 2. Move each completed packet's audio *before* ACX hears it's done: after the
    // notification audiodg refills a render packet, and reads a capture packet. In a
    // catch-up, only the newest `packet_count` packets still have their buffers.
    let count = u64::from(ctx.packet_count);
    if count > 0 {
        for packet in first.max((last + 1).saturating_sub(count))..=last {
            move_packet(ctx, packet);
        }
    }

    // 3. Publish: the packet after `last` is the one playing now. QPC values are never negative.
    ctx.last_packet_start.store(last_start as u64, Ordering::Release);
    ctx.current_packet.store(last + 1, Ordering::Release);

    // 4. Tell ACX (outside the locks). This is what wakes audiodg.
    let notify =
        acx_fn!(AcxRtStreamNotifyPacketCompleteTableIndex as PFN_ACXRTSTREAMNOTIFYPACKETCOMPLETE);
    // SAFETY: `stream` is live; notifications were enabled in create_stream;
    // callable at DISPATCH_LEVEL.
    let status = unsafe { notify(acx_call::globals(), stream, last, completion_qpc as u64) };
    debug_assert!(nt_success(status));

    // 5. Re-arm for the end of the next packet (negative = relative, 100 ns units).
    let rel_100ns = qpc_ticks_to_100ns(due - qpc_now(), freq).max(1);
    if ctx.running.load(Ordering::Acquire) {
        // SAFETY: `timer` is live: we're running in its callback.
        let _ = unsafe { call_unsafe_wdf_function_binding!(WdfTimerStart, timer, -rel_100ns) };
    }
}

/// Bytes per frame of the one format (`ks::endpoint_format`): 16-bit PCM stereo.
const FRAME_BYTES: usize = size_of::<PcmFrame>();

/// One completed packet's audio, at DISPATCH_LEVEL. If the engine has attached this half of
/// the endpoint, its ring: render converts the packet to f32 frames into it, capture fills
/// the packet from it (silence on underrun), and the engine's event is signaled. Otherwise
/// the fallback the controller set (`EndpointContext::fallback`):
/// - render: into a cable's loopback (a cable set to loopback), or dropped;
/// - capture: from a cable's loopback (likewise), or silence.
fn move_packet(ctx: &StreamContext, packet: u64) {
    // `packet_count` is checked non-zero by the caller; the index is < MAX_PACKET_COUNT.
    let index = (packet % u64::from(ctx.packet_count)) as usize;
    let buf = ctx.packet_bufs[index];
    let len = ctx.packet_size as usize;
    if buf.is_null() || len == 0 {
        return;
    }
    // Packets hold whole frames, i16-aligned: buffers are page-aligned, and packet 0's
    // offset (alloc - size) is a multiple of the frame size.
    debug_assert!(len % FRAME_BYTES == 0 && (buf as usize) % align_of::<PcmFrame>() == 0);
    let frames = len / FRAME_BYTES;
    // SAFETY: see StreamContext::endpoint: the child outlives the stream.
    let ep = unsafe { &*ctx.endpoint };

    // The engine's ring, if attached. The packet is `len` bytes of non-paged memory that
    // audiodg doesn't touch while it's the packet being played or captured.
    // Converted in stack-sized chunks (pcm.rs).
    let engine = ep.attach[slot_index(ctx.flow)].pass(|side| {
        let mut scratch = [[0.0f32; 2]; pcm::CHUNK_FRAMES];
        match side {
            RingSide::Produce(p) => {
                // SAFETY: see above; `frames` whole frames, aligned.
                let src = unsafe { core::slice::from_raw_parts(buf.cast::<PcmFrame>(), frames) };
                for chunk in src.chunks(pcm::CHUNK_FRAMES) {
                    let out = &mut scratch[..chunk.len()];
                    pcm::pcm_to_float(chunk, out);
                    p.write(out); // a full ring drops the rest, and counts it (overruns)
                }
            }
            RingSide::Consume(c) => {
                // SAFETY: as above.
                let dst = unsafe { core::slice::from_raw_parts_mut(buf.cast::<PcmFrame>(), frames) };
                for chunk in dst.chunks_mut(pcm::CHUNK_FRAMES) {
                    let got = &mut scratch[..chunk.len()];
                    c.read_or_silence(got); // counts underruns
                    pcm::float_to_pcm(got, chunk);
                }
            }
        }
    });
    if engine {
        return;
    }

    // The fallback the controller chose: a cable's loopback only if it asked for it.
    let loop_back = ep.fallback.load(Ordering::Acquire) == sb_ring::control::FALLBACK_LOOPBACK;
    // SAFETY: the ring lives until the child is destroyed, after its streams.
    let ring = unsafe { ep.loopback.as_ref() }.filter(|_| loop_back);
    match (ctx.flow, ring) {
        (Flow::Render, Some(ring)) => ring.with(|r| {
            // SAFETY: see above.
            unsafe { r.write(buf, len) }
        }),
        (Flow::Render, None) => {}
        (Flow::Capture, Some(ring)) => {
            let max_latency = LOOPBACK_MAX_LATENCY_PACKETS * len as u64;
            // An underrun (nothing playing into the cable) fills silence.
            // SAFETY: as above.
            let _ = ring.with(|r| unsafe { r.read(buf, len, max_latency) });
        }
        (Flow::Capture, None) => {
            // SAFETY: as above.
            unsafe { ptr::write_bytes(buf, 0, len) };
        }
    }
}

#[inline]
fn qpc_now() -> i64 {
    // SAFETY: KeQueryPerformanceCounter accepts a null frequency pointer, at any IRQL.
    let qpc = unsafe { KeQueryPerformanceCounter(null_mut()) };
    // SAFETY: every bit pattern of the union is a valid i64.
    unsafe { qpc.QuadPart }
}

/// `freq` is never 0: Clock::new rejects it.
#[inline]
fn qpc_ticks_to_100ns(ticks: i64, freq: i64) -> i64 {
    ((i128::from(ticks) * 10_000_000) / i128::from(freq)) as i64
}
