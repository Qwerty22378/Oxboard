//! WDF object context types, written out by hand.
//!
//! In C, `WDF_DECLARE_CONTEXT_TYPE(T)` produces three things:
//!   1. a static `WDF_OBJECT_CONTEXT_TYPE_INFO` whose `UniqueType` points at itself,
//!   2. a getter that calls `WdfObjectGetTypedContextWorker`,
//!   3. (with `WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE`) attributes that attach it.
//!
//! Here:
//!   1. `wdf_context!(T);` emits the static and implements [`WdfContext`] for `T`.
//!   2. [`get::<T>(handle)`](get) is the getter.
//!   3. [`attributes::<T>()`](attributes) builds the `WDF_OBJECT_ATTRIBUTES`.
//!
//! Usage:
//! ```ignore
//! pub struct DeviceContext { pub circuit: ACXCIRCUIT }
//! wdf_context!(DeviceContext);
//!
//! let mut attrs = wdf_context::attributes::<DeviceContext>();
//! // ... WdfDeviceCreate(&mut device_init, &mut attrs, &mut device) ...
//! let ctx: *mut DeviceContext = unsafe { wdf_context::get(device) };
//! ```

use wdk_sys::{
    call_unsafe_wdf_function_binding, PCWDF_OBJECT_CONTEXT_TYPE_INFO, WDFOBJECT,
    WDF_OBJECT_ATTRIBUTES, WDF_OBJECT_CONTEXT_TYPE_INFO, _WDF_EXECUTION_LEVEL,
    _WDF_SYNCHRONIZATION_SCOPE,
};

/// `WDF_OBJECT_CONTEXT_TYPE_INFO` holds raw pointers, so it isn't `Sync` and
/// can't sit in a `static` on its own. This wrapper makes it `Sync`.
#[repr(transparent)]
pub struct ContextTypeInfo(pub WDF_OBJECT_CONTEXT_TYPE_INFO);

// SAFETY: the info is built once at compile time and never written afterwards.
// Its pointers point at a `'static` string and at the static itself, so sharing
// it between threads is sound. WDF only ever reads it.
unsafe impl Sync for ContextTypeInfo {}

/// A type that can be stored as a WDF object context.
///
/// # Safety
/// Implement this only through [`wdf_context!`]. The macro checks the
/// requirements at compile time:
/// - WDF zero-fills the context memory, so an all-zero `Self` must be a valid value.
/// - WDF frees the memory without running `Drop`, so `Self` must not need drop.
/// - WDF aligns contexts to `MEMORY_ALLOCATION_ALIGNMENT` (16 on x64), so
///   `align_of::<Self>()` must be at most 16.
pub unsafe trait WdfContext: Sized {
    /// The type's unique info, from the static emitted by `wdf_context!`.
    fn type_info() -> &'static ContextTypeInfo;
}

/// Implements [`WdfContext`] for a type. Equivalent to `WDF_DECLARE_CONTEXT_TYPE`.
#[macro_export]
macro_rules! wdf_context {
    ($ty:ty) => {
        const _: () = {
            // Compile-time checks of the `WdfContext` safety requirements
            // (all except "all-zero is valid", which the reviewer has to check).
            assert!(
                !::core::mem::needs_drop::<$ty>(),
                "WDF frees contexts without running Drop"
            );
            assert!(
                ::core::mem::align_of::<$ty>() <= 16,
                "WDF aligns contexts to 16 bytes"
            );
            assert!(
                ::core::mem::size_of::<::wdk_sys::WDF_OBJECT_CONTEXT_TYPE_INFO>()
                    <= ::wdk_sys::ULONG::MAX as usize
            );

            static INFO: $crate::wdf_context::ContextTypeInfo =
                $crate::wdf_context::ContextTypeInfo(::wdk_sys::WDF_OBJECT_CONTEXT_TYPE_INFO {
                    // Fits: checked by the assert above.
                    #[allow(clippy::cast_possible_truncation)]
                    Size: ::core::mem::size_of::<::wdk_sys::WDF_OBJECT_CONTEXT_TYPE_INFO>()
                        as ::wdk_sys::ULONG,
                    ContextName: concat!(stringify!($ty), "\0")
                        .as_ptr()
                        .cast::<::core::ffi::c_char>()
                        .cast_mut(),
                    ContextSize: ::core::mem::size_of::<$ty>(),
                    // Points at this static, as the C macro does.
                    UniqueType: &raw const INFO.0,
                    EvtDriverGetUniqueContextType: None,
                });

            // SAFETY: the asserts above check the drop and alignment rules.
            // The all-zero rule is the caller's: only use plain types
            // (handles, integers, raw pointers, Option<fn>).
            unsafe impl $crate::wdf_context::WdfContext for $ty {
                fn type_info() -> &'static $crate::wdf_context::ContextTypeInfo {
                    &INFO
                }
            }
        };
    };
}

/// Equivalent to `WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attrs, T)`.
///
/// Zero-fills the struct, then sets `Size`, both "inherit from parent" fields
/// and `ContextTypeInfo`. The inherit fields are not 0, which is why
/// `Default` / zeroing alone would be wrong.
#[must_use]
pub fn attributes<T: WdfContext>() -> WDF_OBJECT_ATTRIBUTES {
    // SAFETY: WDF_OBJECT_ATTRIBUTES is a plain C struct of integers, pointers
    // and Option<fn>; all-zero is a valid value (C's RtlZeroMemory does the same).
    let mut attrs: WDF_OBJECT_ATTRIBUTES = unsafe { core::mem::zeroed() };

    const _: () = assert!(core::mem::size_of::<WDF_OBJECT_ATTRIBUTES>() <= u32::MAX as usize);
    // Fits: checked by the assert above.
    #[allow(clippy::cast_possible_truncation)]
    {
        attrs.Size = core::mem::size_of::<WDF_OBJECT_ATTRIBUTES>() as u32;
    }
    attrs.ExecutionLevel = _WDF_EXECUTION_LEVEL::WdfExecutionLevelInheritFromParent;
    attrs.SynchronizationScope =
        _WDF_SYNCHRONIZATION_SCOPE::WdfSynchronizationScopeInheritFromParent;
    attrs.ContextTypeInfo = T::type_info().0.UniqueType;
    attrs
}

/// Equivalent to the getter `WDF_DECLARE_CONTEXT_TYPE` generates.
///
/// Returns a raw pointer to the context; dereferencing it is up to the caller.
/// Accepts any WDF handle type (`WDFDEVICE`, `ACXCIRCUIT`, ...).
///
/// # Safety
/// `handle` must be a live WDF object that was created with
/// [`attributes::<T>()`](attributes) (or had a `T` context added later).
/// Otherwise WDF returns null, or bugchecks under the verifier.
#[must_use]
pub unsafe fn get<T: WdfContext, H>(handle: *mut H) -> *mut T {
    let unique: PCWDF_OBJECT_CONTEXT_TYPE_INFO = T::type_info().0.UniqueType;

    // SAFETY: the caller guarantees `handle` is a live WDF object carrying a
    // `T` context. `unique` points at T's 'static type info.
    let ctx = unsafe {
        call_unsafe_wdf_function_binding!(
            WdfObjectGetTypedContextWorker,
            handle.cast::<core::ffi::c_void>() as WDFOBJECT,
            unique,

        )
    };
    ctx.cast::<T>()
}
