// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The window of the command-line binary. It shows the frames of the
//! compositor with the Metal renderer in a CAMetalLayer, and gives the keys
//! of the host keyboard to the controller of player 1 (smac::keyboard).
//!
//! The window runs on the main thread, as AppKit needs; the program runs on
//! other threads. They share a mailbox with the last frame, and the
//! program's side wakes the event loop after each change.

use std::cell::Cell;
use std::error::Error;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::NSView;
use objc2_foundation::NSSize;
use objc2_metal::MTLCommandBuffer;
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Window, WindowAttributes, WindowId};

use crate::compositor::Frame;
use crate::hid;
use crate::keyboard::{self, Key, Keyboard};
use crate::renderer::{Renderer, TARGET_FORMAT};

/// The size of the window at the start, in points: the size of the frames
/// of a libnx framebuffer and of Ryujinx's window.
const START_SIZE: LogicalSize<f64> = LogicalSize::new(1280.0, 720.0);

/// The last frame that the compositor showed, until the window draws it.
/// Clones share it.
#[derive(Clone, Default)]
pub struct Mailbox(Arc<Mutex<Option<Frame>>>);

impl Mailbox {
    /// Puts `frame` in the place of a frame that the window did not draw.
    pub fn put(&self, frame: Frame) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(frame);
    }

    pub fn take(&self) -> Option<Frame> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

/// The key of the keyboard mapping on the host key `code`, if there is one.
pub fn key(code: KeyCode) -> Option<Key> {
    Some(match code {
        KeyCode::KeyA => Key::A,
        KeyCode::KeyC => Key::C,
        KeyCode::KeyD => Key::D,
        KeyCode::KeyE => Key::E,
        KeyCode::KeyF => Key::F,
        KeyCode::KeyH => Key::H,
        KeyCode::KeyI => Key::I,
        KeyCode::KeyJ => Key::J,
        KeyCode::KeyK => Key::K,
        KeyCode::KeyL => Key::L,
        KeyCode::KeyO => Key::O,
        KeyCode::KeyQ => Key::Q,
        KeyCode::KeyS => Key::S,
        KeyCode::KeyU => Key::U,
        KeyCode::KeyV => Key::V,
        KeyCode::KeyW => Key::W,
        KeyCode::KeyX => Key::X,
        KeyCode::KeyZ => Key::Z,
        KeyCode::ArrowUp => Key::Up,
        KeyCode::ArrowDown => Key::Down,
        KeyCode::ArrowLeft => Key::Left,
        KeyCode::ArrowRight => Key::Right,
        KeyCode::Minus => Key::Minus,
        KeyCode::Equal => Key::Equal,
        _ => return None,
    })
}

/// What the program's side gives the window.
pub struct Program {
    /// The last frame.
    pub mailbox: Mailbox,
    /// The input of the controller, once the kernel exists.
    pub inputs: mpsc::Receiver<hid::Input>,
    /// True when the run of the program ended.
    pub ended: Arc<AtomicBool>,
}

/// How the window closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Closed {
    /// The user closed the window.
    ByUser,
    /// The run of the program ended.
    Ended,
}

/// The NSView of a window from its handle.
fn view_of(pointer: NonNull<c_void>) -> Retained<NSView> {
    // SAFETY: winit gives the pointer of the NSView of its window, which is
    // valid while the window exists; retaining it keeps it alive.
    unsafe { Retained::retain(pointer.as_ptr().cast()) }.expect("winit gives an NSView")
}

/// Makes a CAMetalLayer the layer of the view of `window`, for the device
/// of `renderer`.
fn attach_layer(
    window: &dyn Window,
    renderer: &Renderer,
) -> Result<Retained<CAMetalLayer>, String> {
    let handle = window
        .window_handle()
        .map_err(|error| format!("the window has no handle: {error}"))?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return Err("the window is not an AppKit window".into());
    };
    let view = view_of(handle.ns_view);
    let layer = CAMetalLayer::new();
    layer.setDevice(Some(renderer.device()));
    layer.setPixelFormat(TARGET_FORMAT);
    // A layer-hosting view: the layer first, then wantsLayer (Apple: NSView
    // wantsLayer).
    view.setLayer(Some(&layer));
    view.setWantsLayer(true);
    fit_layer(&layer, window);
    Ok(layer)
}

/// Gives `layer` the scale and the size in pixels of the surface of
/// `window`.
fn fit_layer(layer: &CAMetalLayer, window: &dyn Window) {
    let size = window.surface_size();
    layer.setContentsScale(window.scale_factor());
    layer.setDrawableSize(NSSize::new(f64::from(size.width), f64::from(size.height)));
}

struct App {
    program: Program,
    renderer: Renderer,
    keyboard: Option<Keyboard>,
    window: Option<(Box<dyn Window>, Retained<CAMetalLayer>)>,
    closed: Rc<Cell<Option<Closed>>>,
    error: Rc<Cell<Option<String>>>,
}

impl App {
    fn fail(&mut self, event_loop: &dyn ActiveEventLoop, error: String) {
        self.error.set(Some(error));
        event_loop.exit();
    }

    /// Draws the last frame into the next drawable of the layer.
    fn redraw(&mut self) -> Result<(), String> {
        let Some((window, layer)) = &self.window else {
            return Ok(());
        };
        if let Some(frame) = self.program.mailbox.take() {
            let pixels = frame.rgba();
            self.renderer
                .set_frame(frame.width, frame.height, &pixels)
                .map_err(|error| error.to_string())?;
        }
        // No drawable is free: the next frame draws again.
        let Some(drawable) = layer.nextDrawable() else {
            return Ok(());
        };
        let buffer = self
            .renderer
            .draw(&drawable.texture())
            .map_err(|error| error.to_string())?;
        window.pre_present_notify();
        buffer.presentDrawable(ProtocolObject::from_ref(&*drawable));
        buffer.commit();
        Ok(())
    }

    fn key_event(&mut self, event: &winit::event::KeyEvent) {
        let (Some(keyboard), PhysicalKey::Code(code)) = (&mut self.keyboard, event.physical_key)
        else {
            return;
        };
        if let (Some(key), false) = (key(code), event.repeat) {
            keyboard.handle(keyboard::KeyEvent {
                key,
                pressed: event.state == ElementState::Pressed,
            });
        }
    }
}

impl ApplicationHandler for App {
    fn can_create_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attributes = WindowAttributes::default()
            .with_title("Smac")
            .with_surface_size(START_SIZE);
        let window = match event_loop.create_window(attributes) {
            Ok(window) => window,
            Err(error) => return self.fail(event_loop, format!("no window: {error}")),
        };
        match attach_layer(&*window, &self.renderer) {
            Ok(layer) => self.window = Some((window, layer)),
            Err(error) => self.fail(event_loop, error),
        }
    }

    fn proxy_wake_up(&mut self, event_loop: &dyn ActiveEventLoop) {
        if let Ok(input) = self.program.inputs.try_recv() {
            self.keyboard = Some(Keyboard::new(input));
        }
        if let Some((window, _)) = &self.window {
            window.request_redraw();
        }
        if self.program.ended.load(Ordering::Acquire) {
            self.closed.set(Some(Closed::Ended));
            event_loop.exit();
        }
    }

    fn window_event(&mut self, event_loop: &dyn ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                self.closed.set(Some(Closed::ByUser));
                event_loop.exit();
            }
            WindowEvent::SurfaceResized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                if let Some((window, layer)) = &self.window {
                    fit_layer(layer, &**window);
                    window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                if let Err(error) = self.redraw() {
                    self.fail(event_loop, error);
                }
            }
            WindowEvent::KeyboardInput { event, .. } => self.key_event(&event),
            // Keys that go up while the window has no focus send no event.
            WindowEvent::Focused(false) => {
                if let Some(keyboard) = &mut self.keyboard {
                    keyboard.release_all();
                }
            }
            _ => {}
        }
    }
}

/// Runs the window on the main thread with `event_loop`, until the user
/// closes it or the run of `program` ends.
pub fn run(
    event_loop: EventLoop,
    program: Program,
) -> Result<Closed, Box<dyn Error + Send + Sync>> {
    let closed = Rc::new(Cell::new(None));
    let error = Rc::new(Cell::new(None));
    let app = App {
        program,
        renderer: Renderer::new()?,
        keyboard: None,
        window: None,
        closed: Rc::clone(&closed),
        error: Rc::clone(&error),
    };
    event_loop.run_app(app)?;
    if let Some(error) = error.take() {
        return Err(error.into());
    }
    Ok(closed.get().unwrap_or(Closed::ByUser))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_keys_have_the_keys_of_the_mapping() {
        assert_eq!(key(KeyCode::KeyW), Some(Key::W));
        assert_eq!(key(KeyCode::ArrowLeft), Some(Key::Left));
        assert_eq!(key(KeyCode::Equal), Some(Key::Equal));
        assert_eq!(key(KeyCode::KeyB), None);
        assert_eq!(key(KeyCode::Space), None);
    }

    #[test]
    fn the_mailbox_keeps_the_last_frame() {
        let mailbox = Mailbox::default();
        assert!(mailbox.take().is_none());
        for number in 1..=2 {
            mailbox.put(crate::compositor::tests::frame(number));
        }
        assert_eq!(mailbox.take().map(|frame| frame.number), Some(2));
        assert!(mailbox.take().is_none());
    }
}
