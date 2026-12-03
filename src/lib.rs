// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Smac is a Nintendo Switch 2 emulator for macOS on Apple silicon.

pub mod syndrome;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod hv;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod kernel;

pub mod mmu;

pub mod vectors;

pub mod boot;

pub mod nro;

pub mod lz4;

pub mod zstd;

pub mod nso;
pub mod symbols;

pub mod npdm;

pub mod console;

pub mod program;

pub mod nup;

pub mod png;

pub mod romfs;

pub mod layout;

pub mod loader;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod process;

pub mod memory_map;

pub mod ipc;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod service;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod sm;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod lm;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod am;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod aoc;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod acc;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod audio;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod audio_device_manager;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod sysmix;

pub mod audio_update;

pub mod audio_work_buffer;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod hwopus;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod gsv;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod ectx;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod pctl;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod bsd;
pub mod gpu_capture;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod nifm;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod nsd;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod prepo;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod ssl;
pub mod texture_header;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod handle_table;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod sessions;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod shared_memory;

pub mod event;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod parcel;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod buffer_queue;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod vi;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod compositor;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod metal_draw;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod metal_gpu;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod renderer;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod egui_painter;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod egui_input;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod gui;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod run;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod window;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod time;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod pl;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod set_sys;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod hid;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod mapping;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod keyboard;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod profile;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod gamepads;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod dsu;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod mouse;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod nfp;

pub mod data_dir;

pub mod amiibo;

pub mod config;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod nvdrv;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod null_gpu;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod mme;

pub mod gpu_vm;

pub mod shader;

pub mod account;

pub mod syncpoint;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod fsp;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod save_data;

pub mod version;

pub mod clock;

pub mod tzdata;

pub mod tz;

pub mod shared_font;

pub mod tiling;

pub mod copy_engine;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod context;

pub mod scheduler;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod cores;
