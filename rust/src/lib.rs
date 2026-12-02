// SPDX-License-Identifier: MIT

pub mod input;
pub mod manifest;

pub mod clipboard;
pub mod desktop;
pub mod drag_route;
pub mod file_transfer;
pub mod paired;
pub mod relay;
pub mod staging;
pub mod wire;

#[cfg(target_os = "macos")]
pub mod drag_socket;
