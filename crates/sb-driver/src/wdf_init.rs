//! Rust versions of the C `*_INIT` macros this driver needs.
//!
//! Each one does what the C macro does: zero the struct, set `Size`, then set
//! any fields the macro gives non-zero defaults. Callers fill in the rest.

use wdk_sys::{
    PFN_WDF_DEVICE_FILE_CREATE, PFN_WDF_FILE_CLEANUP, PFN_WDF_FILE_CLOSE, PFN_WDF_TIMER, PMDL, ULONG,
    USHORT, WDF_FILEOBJECT_CONFIG, WDF_IO_QUEUE_CONFIG, WDF_MEMORY_DESCRIPTOR, WDF_OBJECT_ATTRIBUTES,
    WDF_PNPPOWER_EVENT_CALLBACKS, WDF_REQUEST_PARAMETERS, WDF_TIMER_CONFIG, _WDF_EXECUTION_LEVEL,
    _WDF_FILEOBJECT_CLASS, _WDF_IO_QUEUE_CONFIG__bindgen_ty_1, _WDF_IO_QUEUE_CONFIG__bindgen_ty_1__bindgen_ty_1,
    _WDF_IO_QUEUE_DISPATCH_TYPE, _WDF_MEMORY_DESCRIPTOR_TYPE,
    _WDF_MEMORY_DESCRIPTOR__bindgen_ty_1__bindgen_ty_2, _WDF_SYNCHRONIZATION_SCOPE, _WDF_TRI_STATE,
};

use crate::acx::{
    ACX_DATAFORMAT_CONFIG, ACX_DEVICEINIT_CONFIG, ACX_DEVICE_CONFIG, ACX_DRIVER_CONFIG,
    ACX_PIN_CONFIG, ACX_RTPACKET, ACX_RT_STREAM_CALLBACKS, ACX_STREAM_CALLBACKS,
    _ACX_DATAFORMAT_TYPE,
};

/// `sizeof(T)` as the `ULONG` every WDF/ACX `Size` field expects.
pub const fn size_u32<T>() -> ULONG {
    assert!(core::mem::size_of::<T>() <= ULONG::MAX as usize);
    // Fits: checked by the assert above.
    #[allow(clippy::cast_possible_truncation)]
    {
        core::mem::size_of::<T>() as ULONG
    }
}

/// `WDF_OBJECT_ATTRIBUTES_INIT`.
#[must_use]
pub fn object_attributes() -> WDF_OBJECT_ATTRIBUTES {
    // SAFETY: plain C struct of integers, pointers and Option<fn>; all-zero is
    // valid (the C macro starts with RtlZeroMemory).
    let mut a: WDF_OBJECT_ATTRIBUTES = unsafe { core::mem::zeroed() };
    a.Size = size_u32::<WDF_OBJECT_ATTRIBUTES>();
    a.ExecutionLevel = _WDF_EXECUTION_LEVEL::WdfExecutionLevelInheritFromParent;
    a.SynchronizationScope = _WDF_SYNCHRONIZATION_SCOPE::WdfSynchronizationScopeInheritFromParent;
    a
}

/// `WDF_PNPPOWER_EVENT_CALLBACKS_INIT`.
#[must_use]
pub fn pnp_power_callbacks() -> WDF_PNPPOWER_EVENT_CALLBACKS {
    // SAFETY: plain C struct; all-zero is valid (every callback None).
    let mut c: WDF_PNPPOWER_EVENT_CALLBACKS = unsafe { core::mem::zeroed() };
    c.Size = size_u32::<WDF_PNPPOWER_EVENT_CALLBACKS>();
    c
}

/// `WDF_TIMER_CONFIG_INIT` (one-shot: Period = 0).
///
/// Same as C, including `AutomaticSerialization = TRUE`; callers that need
/// something else override it where they create the timer. Not set by the
/// macro (and so left 0 here): `UseHighResolutionTimer`. A stream timer sets
/// it to 1, which also means its callback runs at DISPATCH_LEVEL.
#[must_use]
pub fn timer_config(func: PFN_WDF_TIMER) -> WDF_TIMER_CONFIG {
    // SAFETY: plain C struct; all-zero is valid.
    let mut c: WDF_TIMER_CONFIG = unsafe { core::mem::zeroed() };
    c.Size = size_u32::<WDF_TIMER_CONFIG>();
    c.EvtTimerFunc = func;
    c.Period = 0;
    c.AutomaticSerialization = 1;
    c.TolerableDelay = 0;
    c
}

/// `WDF_REL_TIMEOUT_IN_MS`: relative due time in 100 ns units (negative = relative).
#[must_use]
pub const fn rel_timeout_ms(ms: i64) -> i64 {
    -(ms * 10_000)
}

/// `ACX_DRIVER_CONFIG_INIT`.
#[must_use]
pub fn acx_driver_config() -> ACX_DRIVER_CONFIG {
    // SAFETY: plain C struct; all-zero is valid.
    let mut c: ACX_DRIVER_CONFIG = unsafe { core::mem::zeroed() };
    c.Size = size_u32::<ACX_DRIVER_CONFIG>();
    c
}

/// `ACX_DEVICEINIT_CONFIG_INIT`.
#[must_use]
pub fn acx_device_init_config() -> ACX_DEVICEINIT_CONFIG {
    // SAFETY: plain C struct; all-zero is valid.
    let mut c: ACX_DEVICEINIT_CONFIG = unsafe { core::mem::zeroed() };
    c.Size = size_u32::<ACX_DEVICEINIT_CONFIG>();
    // Not zero in C: 0 is the "Invalid" value of both enums, and ACX rejects
    // it with STATUS_INVALID_PARAMETER (0xC000000D).
    c.SynchronizationScope = _WDF_SYNCHRONIZATION_SCOPE::WdfSynchronizationScopeNone;
    c.ExecutionLevel = _WDF_EXECUTION_LEVEL::WdfExecutionLevelPassive;
    c
}

/// `AcxPinIdDefault`: `#define ... ((ULONG)(-1))`, which bindgen skips.
pub const ACX_PIN_ID_DEFAULT: ULONG = ULONG::MAX;
/// `AcxInstanceIndeterminate`: `#define ... ((ULONG)(-1))`, which bindgen skips.
pub const ACX_INSTANCE_INDETERMINATE: ULONG = ULONG::MAX;

/// `ACX_PIN_CONFIG_INIT` (= `ACX_PIN_CONFIG_INIT_ID(cfg, AcxPinIdDefault)`).
#[must_use]
pub fn acx_pin_config() -> ACX_PIN_CONFIG {
    // SAFETY: plain C struct; all-zero is valid.
    let mut c: ACX_PIN_CONFIG = unsafe { core::mem::zeroed() };
    c.Size = size_u32::<ACX_PIN_CONFIG>();
    // Not zero in C: "let ACX pick the pin ID" and "no stream limit".
    c.Id = ACX_PIN_ID_DEFAULT;
    c.MaxStreams = ACX_INSTANCE_INDETERMINATE;
    c
}

/// `ACX_DATAFORMAT_CONFIG_INIT_KS(&cfg, format)`. `format` points at a
/// KSDATAFORMAT (here a KSDATAFORMAT_WAVEFORMATEXTENSIBLE).
#[must_use]
pub fn acx_data_format_config_ks(format: *mut core::ffi::c_void) -> ACX_DATAFORMAT_CONFIG {
    // SAFETY: plain C struct; all-zero is valid.
    let mut c: ACX_DATAFORMAT_CONFIG = unsafe { core::mem::zeroed() };
    c.Size = size_u32::<ACX_DATAFORMAT_CONFIG>();
    c.Type = _ACX_DATAFORMAT_TYPE::AcxDataFormatKsFormat;
    // SAFETY: `u` is a C union that bindgen represents with zero-sized marker
    // fields over shared storage. `KsFormat` is the member the C macro writes
    // for the KS type set above, and the storage is large enough for a pointer.
    unsafe { *c.u.KsFormat.as_mut() = format };
    c
}

/// `ACX_DEVICE_CONFIG_INIT`.
#[must_use]
pub fn acx_device_config() -> ACX_DEVICE_CONFIG {
    // SAFETY: plain C struct; all-zero is valid.
    let mut c: ACX_DEVICE_CONFIG = unsafe { core::mem::zeroed() };
    c.Size = size_u32::<ACX_DEVICE_CONFIG>();
    c
}

/// `WDF_MEMORY_DESCRIPTOR_INIT_MDL(&desc, mdl, len)`.
///
/// `len` is the length of the whole buffer the MDL describes (for an RT packet:
/// the page-rounded allocation, not the packet size).
#[must_use]
pub fn memory_descriptor_mdl(mdl: PMDL, len: ULONG) -> WDF_MEMORY_DESCRIPTOR {
    // SAFETY: plain C struct (a tag plus a union of pointer/length pairs);
    // all-zero is valid.
    let mut d: WDF_MEMORY_DESCRIPTOR = unsafe { core::mem::zeroed() };
    // Not zero in C: the tag that says which union member is in use.
    d.Type = _WDF_MEMORY_DESCRIPTOR_TYPE::WdfMemoryDescriptorTypeMdl;
    // Writing a whole union member is safe (only reads are unsafe).
    d.u.MdlType = _WDF_MEMORY_DESCRIPTOR__bindgen_ty_1__bindgen_ty_2 { Mdl: mdl, BufferLength: len };
    d
}

/// `ACX_STREAM_CALLBACKS_INIT`.
#[must_use]
pub fn acx_stream_callbacks() -> ACX_STREAM_CALLBACKS {
    // SAFETY: plain C struct; all-zero is valid (every callback None).
    let mut c: ACX_STREAM_CALLBACKS = unsafe { core::mem::zeroed() };
    c.Size = size_u32::<ACX_STREAM_CALLBACKS>();
    c
}

/// `ACX_RT_STREAM_CALLBACKS_INIT`.
#[must_use]
pub fn acx_rt_stream_callbacks() -> ACX_RT_STREAM_CALLBACKS {
    // SAFETY: plain C struct; all-zero is valid (every callback None).
    let mut c: ACX_RT_STREAM_CALLBACKS = unsafe { core::mem::zeroed() };
    c.Size = size_u32::<ACX_RT_STREAM_CALLBACKS>();
    c
}

/// `ACX_RTPACKET_INIT`, then the fields the sample fills right after it.
///
/// Every element of the packet array needs its own `Size`, or ACX rejects the
/// packets with STATUS_INVALID_PARAMETER. `alloc_len` is the page-rounded
/// buffer the MDL covers; `offset` and `size` locate the audio inside it.
#[must_use]
pub fn acx_rtpacket(mdl: PMDL, alloc_len: ULONG, offset: ULONG, size: ULONG) -> ACX_RTPACKET {
    // SAFETY: plain C struct; all-zero is valid.
    let mut p: ACX_RTPACKET = unsafe { core::mem::zeroed() };
    p.Size = size_u32::<ACX_RTPACKET>();
    p.RtPacketBuffer = memory_descriptor_mdl(mdl, alloc_len);
    p.RtPacketOffset = offset;
    p.RtPacketSize = size;
    p
}

/// `WDF_FILEOBJECT_CONFIG_INIT(&cfg, create, close, cleanup)`.
#[must_use]
pub fn fileobject_config(
    create: PFN_WDF_DEVICE_FILE_CREATE,
    close: PFN_WDF_FILE_CLOSE,
    cleanup: PFN_WDF_FILE_CLEANUP,
) -> WDF_FILEOBJECT_CONFIG {
    // SAFETY: plain C struct; all-zero is valid. (The C macro doesn't zero it, but sets
    // every field.)
    let mut c: WDF_FILEOBJECT_CONFIG = unsafe { core::mem::zeroed() };
    c.Size = size_u32::<WDF_FILEOBJECT_CONFIG>();
    c.EvtDeviceFileCreate = create;
    c.EvtFileClose = close;
    c.EvtFileCleanup = cleanup;
    // Not zero in C.
    c.FileObjectClass = _WDF_FILEOBJECT_CLASS::WdfFileObjectWdfCannotUseFsContexts;
    c.AutoForwardCleanupClose = _WDF_TRI_STATE::WdfUseDefault;
    c
}

/// `WDF_IO_QUEUE_CONFIG_INIT_DEFAULT_QUEUE(&cfg, WdfIoQueueDispatchParallel)`.
///
/// Same as C, including `PowerManaged = WdfUseDefault`. A control device's queue can't be
/// power-managed: its caller sets `WdfFalse`.
#[must_use]
pub fn io_queue_config_default_parallel() -> WDF_IO_QUEUE_CONFIG {
    // SAFETY: plain C struct; all-zero is valid.
    let mut c: WDF_IO_QUEUE_CONFIG = unsafe { core::mem::zeroed() };
    c.Size = size_u32::<WDF_IO_QUEUE_CONFIG>();
    // Not zero in C.
    c.PowerManaged = _WDF_TRI_STATE::WdfUseDefault;
    c.DefaultQueue = 1;
    c.DispatchType = _WDF_IO_QUEUE_DISPATCH_TYPE::WdfIoQueueDispatchParallel;
    // "(ULONG)-1": no limit on requests presented at once.
    c.Settings = _WDF_IO_QUEUE_CONFIG__bindgen_ty_1 {
        Parallel: _WDF_IO_QUEUE_CONFIG__bindgen_ty_1__bindgen_ty_1 { NumberOfPresentedRequests: ULONG::MAX },
    };
    c
}

/// `WDF_REQUEST_PARAMETERS_INIT`.
#[must_use]
pub fn request_parameters() -> WDF_REQUEST_PARAMETERS {
    // SAFETY: plain C struct (a union of parameter structs); all-zero is valid.
    let mut p: WDF_REQUEST_PARAMETERS = unsafe { core::mem::zeroed() };
    const _: () = assert!(core::mem::size_of::<WDF_REQUEST_PARAMETERS>() <= USHORT::MAX as usize);
    // Fits: checked above. (This Size is a USHORT.)
    #[allow(clippy::cast_possible_truncation)]
    {
        p.Size = core::mem::size_of::<WDF_REQUEST_PARAMETERS>() as USHORT;
    }
    p
}
