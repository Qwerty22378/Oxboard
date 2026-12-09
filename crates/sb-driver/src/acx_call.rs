//! Calling ACX functions.
//!
//! In C, every Acx* function is a FORCEINLINE wrapper in the headers:
//!     ((PFN_ACXFOO) AcxFunctions[AcxFooTableIndex])(AcxDriverGlobals, args...)
//! bindgen doesn't emit inline functions, so this module does the same lookup.
//!
//! Usage:
//! ```ignore
//! let f = acx_fn!(AcxDeviceInitializeTableIndex as PFN_ACXDEVICEINITIALIZE);
//! // SAFETY: ...
//! let status = unsafe { f(acx_call::globals(), device, &mut cfg) };
//! ```

use crate::acx::{AcxDriverGlobals, AcxFunctions, ACXFUNC, PACX_DRIVER_GLOBALS};

/// `AcxDriverGlobals`: the first argument of every ACX call.
#[must_use]
pub fn globals() -> PACX_DRIVER_GLOBALS {
    // SAFETY: acxstub writes this once when it binds the driver to ACX,
    // before DriverEntry runs; it is only read afterwards. Copying the
    // pointer out creates no reference to the `static mut`.
    unsafe { AcxDriverGlobals }
}

/// Entry `index` of the ACX function table.
#[must_use]
pub fn table_entry(index: usize) -> ACXFUNC {
    // The header declares `ACXFUNC AcxFunctions[]` (bindgen: `[ACXFUNC; 0]`),
    // so the symbol *is* the table. Take its address; don't read it.
    let table: *const ACXFUNC = (&raw const AcxFunctions).cast();
    // SAFETY: `index` always comes from `_ACXFUNCENUM` via `acx_fn!`, so it
    // is inside the table, which has one entry per enum value.
    let slot = unsafe { table.add(index) };
    // SAFETY: `slot` is in bounds (above) and the table is initialized.
    unsafe { *slot }
}

/// Look up an ACX function and cast it to its real type.
/// Panics (= bugcheck) if the entry is empty, which means a binding problem.
#[macro_export]
macro_rules! acx_fn {
    ($index:ident as $pfn:ident) => {{
        #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
        let entry = $crate::acx_call::table_entry($crate::acx::_ACXFUNCENUM::$index as usize);
        // SAFETY: ACXFUNC and every PFN_ACX* are `Option<unsafe extern fn>`,
        // so the sizes match, and the entry at `$index` has type `$pfn`:
        // that is the cast the C inline wrapper performs.
        let f: $crate::acx::$pfn = unsafe { ::core::mem::transmute(entry) };
        f.expect(concat!(stringify!($index), " is missing from the ACX function table"))
    }};
}
