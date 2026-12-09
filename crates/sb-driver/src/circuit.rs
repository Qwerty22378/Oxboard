//! The circuits an endpoint exposes: render (a speaker) and capture (a mic). Port of
//! the minimum of RenderCircuit.cpp:346 and CaptureCircuit.cpp:440 onwards: no
//! volume, mute or jack elements. A cable child has one of each.
//!
//! Ownership, as two explicit error paths (same idea as endpoint.rs):
//! - Until AcxCircuitCreate succeeds we own the PACXCIRCUIT_INIT: any failure
//!   (including AcxCircuitCreate's) calls AcxCircuitInitFree.
//! - After that we own the circuit until AcxDeviceAddCircuit succeeds: any
//!   failure calls WdfObjectDelete(circuit). Pins and formats are parented to
//!   the circuit, so they go with it.

use core::ptr::null_mut;

use wdk::{nt_success, println};
use wdk_sys::{
    call_unsafe_wdf_function_binding, GUID, NTSTATUS, STATUS_INSUFFICIENT_RESOURCES, STATUS_SUCCESS, WDFDEVICE,
};

use crate::stream::{evt_create_capture_stream, evt_create_render_stream};
use crate::{
    acx::{
        _ACX_CIRCUIT_TYPE, _ACX_PIN_COMMUNICATION, _ACX_PIN_TYPE, ACXCIRCUIT, ACXDATAFORMAT, ACXPIN,
        PACXCIRCUIT_INIT, PFN_ACX_CIRCUIT_CREATE_STREAM,
    },
    acx_call,
    ks::{self, KSCATEGORY_AUDIO, KSNODETYPE_MICROPHONE, KSNODETYPE_SPEAKER},
    ustr::OwnedUnicode,
    wdf_init,
};

/// Which way audio flows through a circuit (and its streams).
/// `#[repr(u32)]` with Render = 0, so a zero-filled context holds a valid value.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub enum Flow {
    /// An app plays into it: a speaker.
    Render = 0,
    /// An app records from it: a mic.
    Capture = 1,
}

/// The render circuit's name = the KS reference string of the child's interfaces.
/// Must equal `KSNAME_Speaker` in sb_driver.inx. The same for every slot: each
/// child is its own device, so its interfaces never collide with another's.
pub const SPEAKER_CIRCUIT_NAME: &str = "Speaker0";
/// The capture circuit's name; must equal `KSNAME_Microphone` in sb_driver.inx.
pub const MIC_CIRCUIT_NAME: &str = "Microphone0";

/// This driver's render circuit component ID. Randomly generated.
/// {7780ab76-adf5-493f-a687-70a379560e2c}
const RENDER_COMPONENT_ID: GUID = GUID {
    Data1: 0x7780_ab76,
    Data2: 0xadf5,
    Data3: 0x493f,
    Data4: [0xa6, 0x87, 0x70, 0xa3, 0x79, 0x56, 0x0e, 0x2c],
};

/// This driver's capture circuit component ID. Randomly generated.
/// {3c1d6e2a-8f4b-4c71-9a35-b0e6d2f81c47}
const CAPTURE_COMPONENT_ID: GUID = GUID {
    Data1: 0x3c1d_6e2a,
    Data2: 0x8f4b,
    Data3: 0x4c71,
    Data4: [0x9a, 0x35, 0xb0, 0xe6, 0xd2, 0xf8, 0x1c, 0x47],
};

/// Everything that differs between a render and a capture circuit.
struct CircuitSpec {
    name: &'static str,
    circuit_type: _ACX_CIRCUIT_TYPE::Type,
    component_id: &'static GUID,
    /// Host pin: where audiodg connects. Sink for render (data flows in), Source for capture.
    host_pin_type: _ACX_PIN_TYPE::Type,
    /// Bridge pin: the "hardware" end. Its category names the endpoint (Speakers / Microphone).
    bridge_pin_type: _ACX_PIN_TYPE::Type,
    bridge_category: &'static GUID,
    create_stream: PFN_ACX_CIRCUIT_CREATE_STREAM,
}

impl Flow {
    #[must_use]
    pub const fn circuit_name(self) -> &'static str {
        match self {
            Flow::Render => SPEAKER_CIRCUIT_NAME,
            Flow::Capture => MIC_CIRCUIT_NAME,
        }
    }

    fn spec(self) -> CircuitSpec {
        match self {
            Flow::Render => CircuitSpec {
                name: SPEAKER_CIRCUIT_NAME,
                circuit_type: _ACX_CIRCUIT_TYPE::AcxCircuitTypeRender,
                component_id: &RENDER_COMPONENT_ID,
                host_pin_type: _ACX_PIN_TYPE::AcxPinTypeSink,
                bridge_pin_type: _ACX_PIN_TYPE::AcxPinTypeSource,
                bridge_category: &KSNODETYPE_SPEAKER,
                create_stream: Some(evt_create_render_stream),
            },
            Flow::Capture => CircuitSpec {
                name: MIC_CIRCUIT_NAME,
                circuit_type: _ACX_CIRCUIT_TYPE::AcxCircuitTypeCapture,
                component_id: &CAPTURE_COMPONENT_ID,
                host_pin_type: _ACX_PIN_TYPE::AcxPinTypeSource,
                bridge_pin_type: _ACX_PIN_TYPE::AcxPinTypeSink,
                bridge_category: &KSNODETYPE_MICROPHONE,
                create_stream: Some(evt_create_capture_stream),
            },
        }
    }
}

/// Create the `flow` circuit and add it to `device`. On success returns the
/// circuit handle, which the device now owns (remove it with
/// AcxDeviceRemoveCircuit in ReleaseHardware).
///
/// Its name (`Flow::circuit_name`) must match the reference string on the INF's
/// AddInterface lines exactly.
pub fn create_circuit(device: WDFDEVICE, flow: Flow) -> Result<ACXCIRCUIT, NTSTATUS> {
    let spec = flow.spec();
    let Some(name_u) = OwnedUnicode::new(spec.name) else {
        return Err(wdk_sys::STATUS_INVALID_PARAMETER);
    };

    let circuit_init_allocate = acx_fn!(AcxCircuitInitAllocateTableIndex as PFN_ACXCIRCUITINITALLOCATE);
    // SAFETY: `device` is a live ACX device; PrepareHardware is at PASSIVE_LEVEL.
    let init = unsafe { circuit_init_allocate(acx_call::globals(), device) };
    if init.is_null() {
        return Err(STATUS_INSUFFICIENT_RESOURCES);
    }

    // Error path 1: we own `init`.
    let status = configure_circuit_init(init, &spec, &name_u);
    if !nt_success(status) {
        free_circuit_init(init);
        return Err(status);
    }

    let mut attributes = wdf_init::object_attributes();
    let mut init_in_out = init; // AcxCircuitCreate nulls this on success.
    let mut circuit: ACXCIRCUIT = null_mut();
    let circuit_create = acx_fn!(AcxCircuitCreateTableIndex as PFN_ACXCIRCUITCREATE);
    // SAFETY: `init_in_out` is our unconsumed circuit init; `attributes` is
    // initialized; `circuit` is a valid output location.
    let status = unsafe {
        circuit_create(acx_call::globals(), device, &mut attributes, &mut init_in_out, &mut circuit)
    };
    if !nt_success(status) {
        println!("soundboard-vad: AcxCircuitCreate failed {status:#010x}");
        free_circuit_init(init);
        return Err(status);
    }

    // Error path 2: we own `circuit` until AcxDeviceAddCircuit succeeds.
    let status = add_pins(device, circuit, &spec);
    if !nt_success(status) {
        println!("soundboard-vad: adding pins failed {status:#010x}");
        delete_circuit(circuit);
        return Err(status);
    }

    let device_add_circuit = acx_fn!(AcxDeviceAddCircuitTableIndex as PFN_ACXDEVICEADDCIRCUIT);
    // SAFETY: `device` and `circuit` are live; the circuit has its pins.
    let status = unsafe { device_add_circuit(acx_call::globals(), device, circuit) };
    if !nt_success(status) {
        println!("soundboard-vad: AcxDeviceAddCircuit failed {status:#010x}");
        delete_circuit(circuit);
        return Err(status);
    }

    Ok(circuit)
}

/// Component ID, name, type, create-stream callback.
fn configure_circuit_init(init: PACXCIRCUIT_INIT, spec: &CircuitSpec, name: &OwnedUnicode) -> NTSTATUS {
    let set_component_id =
        acx_fn!(AcxCircuitInitSetComponentIdTableIndex as PFN_ACXCIRCUITINITSETCOMPONENTID);
    // SAFETY: `init` is live; the GUID is 'static.
    unsafe { set_component_id(acx_call::globals(), init, spec.component_id) };

    let name_u = name.as_unicode();
    let assign_name = acx_fn!(AcxCircuitInitAssignNameTableIndex as PFN_ACXCIRCUITINITASSIGNNAME);
    // SAFETY: `init` is live; `name_u` points into `name`, alive for this fn.
    check!(unsafe { assign_name(acx_call::globals(), init, &name_u) });

    let set_circuit_type =
        acx_fn!(AcxCircuitInitSetCircuitTypeTableIndex as PFN_ACXCIRCUITINITSETCIRCUITTYPE);
    // SAFETY: `init` is live.
    unsafe {
        set_circuit_type(acx_call::globals(), init, spec.circuit_type);
    }

    let assign_create_stream = acx_fn!(
        AcxCircuitInitAssignAcxCreateStreamCallbackTableIndex
            as PFN_ACXCIRCUITINITASSIGNACXCREATESTREAMCALLBACK
    );
    // SAFETY: `init` is live; the callback is a 'static fn.
    check!(unsafe { assign_create_stream(acx_call::globals(), init, spec.create_stream) });

    STATUS_SUCCESS
}

/// Host pin (with the one format) + bridge pin (speaker or mic), then AcxCircuitAddPins.
fn add_pins(device: WDFDEVICE, circuit: ACXCIRCUIT, spec: &CircuitSpec) -> NTSTATUS {
    let pin_create = acx_fn!(AcxPinCreateTableIndex as PFN_ACXPINCREATE);

    // ---- host pin: Sink (render) or Source (capture) / Sink, KSCATEGORY_AUDIO ----
    let mut host_cfg = wdf_init::acx_pin_config();
    host_cfg.Type = spec.host_pin_type;
    host_cfg.Communication = _ACX_PIN_COMMUNICATION::AcxPinCommunicationSink;
    host_cfg.Category = &KSCATEGORY_AUDIO;
    let mut host_attrs = wdf_init::object_attributes();
    host_attrs.ParentObject = circuit.cast();
    let mut host_pin: ACXPIN = null_mut();
    // SAFETY: `circuit` is live; config and attributes are initialized;
    // `host_pin` is a valid output location.
    check!(unsafe { pin_create(acx_call::globals(), circuit, &mut host_attrs, &mut host_cfg, &mut host_pin) });

    check!(add_format(device, circuit, host_pin));

    // ---- bridge pin: Source (render) or Sink (capture) / None, speaker or mic ----
    let mut bridge_cfg = wdf_init::acx_pin_config();
    bridge_cfg.Type = spec.bridge_pin_type;
    bridge_cfg.Communication = _ACX_PIN_COMMUNICATION::AcxPinCommunicationNone;
    bridge_cfg.Category = spec.bridge_category;
    let mut bridge_attrs = wdf_init::object_attributes();
    bridge_attrs.ParentObject = circuit.cast();
    let mut bridge_pin: ACXPIN = null_mut();
    // SAFETY: as for the host pin.
    check!(unsafe {
        pin_create(acx_call::globals(), circuit, &mut bridge_attrs, &mut bridge_cfg, &mut bridge_pin)
    });

    // Host pin first, bridge second: pin IDs follow this order (0, 1).
    let mut pins = [host_pin, bridge_pin];
    let circuit_add_pins = acx_fn!(AcxCircuitAddPinsTableIndex as PFN_ACXCIRCUITADDPINS);
    // SAFETY: `pins` holds two live pins of `circuit`; the count matches.
    check!(unsafe { circuit_add_pins(acx_call::globals(), circuit, pins.as_mut_ptr(), 2) });

    STATUS_SUCCESS
}

/// `ks::endpoint_format()` on the host pin's raw format list.
fn add_format(device: WDFDEVICE, circuit: ACXCIRCUIT, pin: ACXPIN) -> NTSTATUS {
    // ACX copies the format, so a stack value is fine.
    let mut wave = ks::endpoint_format();
    let mut format_cfg = wdf_init::acx_data_format_config_ks((&raw mut wave).cast());
    let mut format_attrs = wdf_init::object_attributes();
    format_attrs.ParentObject = circuit.cast();
    let mut format: ACXDATAFORMAT = null_mut();
    let data_format_create = acx_fn!(AcxDataFormatCreateTableIndex as PFN_ACXDATAFORMATCREATE);
    // SAFETY: `device` is live; config points at `wave`, alive for the call;
    // `format` is a valid output location.
    check!(unsafe {
        data_format_create(acx_call::globals(), device, &mut format_attrs, &mut format_cfg, &mut format)
    });

    let get_raw_list = acx_fn!(AcxPinGetRawDataFormatListTableIndex as PFN_ACXPINGETRAWDATAFORMATLIST);
    // SAFETY: `pin` is live.
    let list = unsafe { get_raw_list(acx_call::globals(), pin) };
    if list.is_null() {
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    let list_add = acx_fn!(AcxDataFormatListAddDataFormatTableIndex as PFN_ACXDATAFORMATLISTADDDATAFORMAT);
    // SAFETY: `list` and `format` are live.
    unsafe { list_add(acx_call::globals(), list, format) }
}

/// Error path 1.
fn free_circuit_init(init: PACXCIRCUIT_INIT) {
    let circuit_init_free = acx_fn!(AcxCircuitInitFreeTableIndex as PFN_ACXCIRCUITINITFREE);
    // SAFETY: `init` came from AcxCircuitInitAllocate and was not consumed by
    // a successful AcxCircuitCreate.
    unsafe { circuit_init_free(acx_call::globals(), init) };
}

/// Error path 2.
fn delete_circuit(circuit: ACXCIRCUIT) {
    // SAFETY: `circuit` is ours and was never added to the device.
    unsafe { call_unsafe_wdf_function_binding!(WdfObjectDelete, circuit.cast()) };
}

