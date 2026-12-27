//! Android services of the mobile app.
//!
//! The app keeps its own Activity, event loop and presentation. This crate reaches the Java
//! classes in `gui/android/java` through one [`Bridge`], and has no UI toolkit dependency.
#![cfg(target_os = "android")]

mod bridge;
mod clipboard;
mod device_key;
mod files;
mod push;
mod reason;
mod widgets;

pub use {
    bridge::Bridge,
    device_key::{DeviceKey, DeviceKeys, UnconfirmedKeyAbsence},
    files::{FileEvent, Files, PickedFile},
    push::Push,
    widgets::Widgets,
};
