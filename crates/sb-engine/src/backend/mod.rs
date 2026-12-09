//! Device I/O: WASAPI devices (Windows), and the driver's virtual endpoints over shared rings
//! (`driver` feature; platform-independent apart from the real driver link).

#[cfg(feature = "driver")]
pub mod driver;
#[cfg(all(windows, feature = "driver"))]
pub mod driver_ioctl;
#[cfg(windows)]
pub mod wasapi;
