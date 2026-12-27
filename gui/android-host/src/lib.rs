//! Android services shared by the Slint and Rune hosts.
//!
//! Each front end keeps its own Activity, event loop and presentation. This crate reaches the
//! Java classes in `gui/android/java` through one [`Bridge`], and has no UI toolkit dependency.
#![cfg(target_os = "android")]

mod bridge;
pub use bridge::Bridge;

#[cfg(feature = "foreground")]
mod clipboard;
#[cfg(feature = "foreground")]
mod device_key;
#[cfg(feature = "foreground")]
mod files;
#[cfg(feature = "foreground")]
mod push;
#[cfg(feature = "foreground")]
mod reason;
#[cfg(feature = "foreground")]
pub use {
    device_key::{DeviceKey, DeviceKeys, UnconfirmedKeyAbsence},
    files::{FileEvent, Files, PickedFile},
    push::Push,
};
