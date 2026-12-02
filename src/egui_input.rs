// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The input of egui from the events of a winit window, as egui-winit
//! gives it (egui-winit 0.38 src/lib.rs, State::on_window_event; MIT OR
//! Apache-2.0), for winit 0.31:
//!
//! - positions in points: physical pixels divided by the scale factor
//!   times the zoom factor of egui (egui-winit pixels_per_point), which the
//!   caller gives with `set_zoom`, as egui changes it with Cmd+= and Cmd+-;
//! - Cmd is the command key, as on macOS;
//! - a key event gives the egui key of its logical key, or else of its
//!   physical key, and the text that it types when no command key is
//!   down and every character prints;
//! - Cmd+X, Cmd+C and Cmd+V give Cut, Copy and Paste, with the text of the
//!   clipboard that the caller gives.
//!
//! The keys of egui have the W3C names of winit 0.31 (egui Key::from_name
//! accepts "KeyA", "Digit1" and "ArrowUp").

use std::time::Instant;

use egui::{
    Event, Modifiers, MouseWheelSource, MouseWheelUnit, PointerButton, Pos2, RawInput, Rect,
    ViewportId, vec2,
};
use winit::dpi::PhysicalSize;
use winit::event::{
    ButtonSource, ElementState, MouseButton, MouseScrollDelta, TouchPhase, WindowEvent,
};
use winit::keyboard::{Key, PhysicalKey};

/// The input of egui since the last frame.
pub struct EguiInput {
    events: Vec<Event>,
    modifiers: Modifiers,
    /// The pointer, in points, while it is in the window.
    pointer: Option<Pos2>,
    size: PhysicalSize<u32>,
    scale_factor: f64,
    /// The zoom factor of egui.
    zoom: f32,
    focused: bool,
    start: Instant,
}

/// The egui button of a mouse button of winit (egui-winit
/// translate_mouse_button).
fn pointer_button(button: MouseButton) -> Option<PointerButton> {
    Some(match button {
        MouseButton::Left => PointerButton::Primary,
        MouseButton::Right => PointerButton::Secondary,
        MouseButton::Middle => PointerButton::Middle,
        MouseButton::Back => PointerButton::Extra1,
        MouseButton::Forward => PointerButton::Extra2,
        _ => return None,
    })
}

/// True for a character that egui can type: not a control character and
/// not in a private use area (egui-winit is_printable_char).
fn printable(character: char) -> bool {
    let private_use = ('\u{e000}'..='\u{f8ff}').contains(&character)
        || ('\u{f0000}'..='\u{ffffd}').contains(&character)
        || ('\u{100000}'..='\u{10fffd}').contains(&character);
    !private_use && !character.is_ascii_control()
}

fn logical_key(key: &Key) -> Option<egui::Key> {
    match key {
        Key::Named(named) => egui::Key::from_name(&format!("{named:?}")),
        Key::Character(text) => egui::Key::from_name(text),
        _ => None,
    }
}

fn physical_key(key: PhysicalKey) -> Option<egui::Key> {
    match key {
        PhysicalKey::Code(code) => egui::Key::from_name(&code.to_string()),
        PhysicalKey::Unidentified(_) => None,
    }
}

impl EguiInput {
    /// The input of a window of `size` pixels at `scale_factor` pixels per
    /// point.
    pub fn new(size: PhysicalSize<u32>, scale_factor: f64) -> EguiInput {
        EguiInput {
            events: Vec::new(),
            modifiers: Modifiers::default(),
            pointer: None,
            size,
            scale_factor,
            zoom: 1.0,
            focused: true,
            start: Instant::now(),
        }
    }

    /// Sets the zoom factor of egui (egui Context::zoom_factor), before
    /// the events of the next frame.
    pub fn set_zoom(&mut self, zoom: f32) {
        self.zoom = zoom;
    }

    /// The pixels of one point.
    fn pixels_per_point(&self) -> f64 {
        self.scale_factor * f64::from(self.zoom)
    }

    fn points(&self, x: f64, y: f64) -> Pos2 {
        Pos2::new(
            (x / self.pixels_per_point()) as f32,
            (y / self.pixels_per_point()) as f32,
        )
    }

    /// Takes an event of the window. `clipboard` gives the text of the
    /// clipboard for a paste.
    pub fn handle(&mut self, event: &WindowEvent, clipboard: impl FnOnce() -> Option<String>) {
        match event {
            WindowEvent::SurfaceResized(size) => self.size = *size,
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.scale_factor = *scale_factor;
            }
            WindowEvent::Focused(focused) => {
                self.focused = *focused;
                self.events.push(Event::WindowFocused(*focused));
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                let state = modifiers.state();
                self.modifiers = Modifiers {
                    alt: state.alt_key(),
                    ctrl: state.control_key(),
                    shift: state.shift_key(),
                    mac_cmd: state.meta_key(),
                    command: state.meta_key(),
                };
                self.events.push(Event::ModifiersChanged(self.modifiers));
            }
            WindowEvent::PointerMoved { position, .. } => {
                let pointer = self.points(position.x, position.y);
                self.pointer = Some(pointer);
                self.events.push(Event::PointerMoved(pointer));
            }
            WindowEvent::PointerLeft { .. } => {
                self.pointer = None;
                self.events.push(Event::PointerGone);
            }
            WindowEvent::PointerButton {
                state,
                position,
                button: ButtonSource::Mouse(button),
                ..
            } => {
                if let Some(button) = pointer_button(*button) {
                    self.events.push(Event::PointerButton {
                        pos: self.points(position.x, position.y),
                        button,
                        pressed: *state == ElementState::Pressed,
                        modifiers: self.modifiers,
                    });
                }
            }
            WindowEvent::MouseWheel { delta, phase, .. } => {
                let (unit, delta, source) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => {
                        (MouseWheelUnit::Line, vec2(*x, *y), MouseWheelSource::Wheel)
                    }
                    MouseScrollDelta::PixelDelta(position) => {
                        let delta = self.points(position.x, position.y).to_vec2();
                        (MouseWheelUnit::Point, delta, MouseWheelSource::Trackpad)
                    }
                    // MouseScrollDelta is non_exhaustive: other kinds do nothing.
                    _ => return,
                };
                let phase = match phase {
                    TouchPhase::Started => egui::TouchPhase::Start,
                    TouchPhase::Moved => egui::TouchPhase::Move,
                    TouchPhase::Ended => egui::TouchPhase::End,
                    TouchPhase::Cancelled => egui::TouchPhase::Cancel,
                };
                self.events.push(Event::MouseWheel {
                    unit,
                    delta,
                    phase,
                    source,
                    modifiers: self.modifiers,
                });
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let pressed = event.state == ElementState::Pressed;
                let physical = physical_key(event.physical_key);
                if let Some(key) = logical_key(&event.logical_key).or(physical) {
                    let command = self.modifiers.command_only();
                    let clipboard_event = match key {
                        egui::Key::X if pressed && command => Some(Some(Event::Cut)),
                        egui::Key::C if pressed && command => Some(Some(Event::Copy)),
                        egui::Key::V if pressed && command => Some(clipboard().map(Event::Paste)),
                        _ => None,
                    };
                    if let Some(event) = clipboard_event {
                        self.events.extend(event);
                        return;
                    }
                    self.events.push(Event::Key {
                        key,
                        physical_key: physical,
                        pressed,
                        // egui works out repeats itself.
                        repeat: false,
                        modifiers: self.modifiers,
                    });
                }
                let command = self.modifiers.ctrl || self.modifiers.command;
                if let Some(text) = &event.text
                    && pressed
                    && !command
                    && !text.is_empty()
                    && text.chars().all(printable)
                {
                    self.events.push(Event::Text(text.to_string()));
                }
            }
            _ => {}
        }
    }

    /// The input of the next frame of egui: the events since the last one.
    pub fn take(&mut self) -> RawInput {
        let points =
            vec2(self.size.width as f32, self.size.height as f32) / self.pixels_per_point() as f32;
        let mut input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, points)),
            time: Some(self.start.elapsed().as_secs_f64()),
            focused: self.focused,
            events: std::mem::take(&mut self.events),
            ..RawInput::default()
        };
        input
            .viewports
            .entry(ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(self.scale_factor as f32);
        input
    }
}

#[cfg(test)]
mod tests {
    use winit::dpi::PhysicalPosition;
    use winit::event::{KeyEvent, PointerKind, PointerSource};
    use winit::keyboard::{KeyCode, KeyLocation, ModifiersState, NamedKey};

    use super::*;

    fn input() -> EguiInput {
        EguiInput::new(PhysicalSize::new(2560, 1440), 2.0)
    }

    fn key(logical: Key, code: KeyCode, text: Option<&str>, pressed: bool) -> WindowEvent {
        let state = if pressed {
            ElementState::Pressed
        } else {
            ElementState::Released
        };
        WindowEvent::KeyboardInput {
            device_id: None,
            event: KeyEvent {
                physical_key: PhysicalKey::Code(code),
                logical_key: logical.clone(),
                text: text.map(Into::into),
                location: KeyLocation::Standard,
                state,
                repeat: false,
                text_with_all_modifiers: text.map(Into::into),
                key_without_modifiers: logical,
            },
            is_synthetic: false,
        }
    }

    fn no_clipboard() -> Option<String> {
        None
    }

    #[test]
    fn pointer_events_are_in_points() {
        let mut input = input();
        input.handle(
            &WindowEvent::PointerMoved {
                device_id: None,
                position: PhysicalPosition::new(200.0, 100.0),
                primary: true,
                source: PointerSource::Mouse,
            },
            no_clipboard,
        );
        input.handle(
            &WindowEvent::PointerButton {
                device_id: None,
                state: ElementState::Pressed,
                position: PhysicalPosition::new(200.0, 100.0),
                primary: true,
                button: ButtonSource::Mouse(MouseButton::Left),
                is_macos_activation_click: false,
            },
            no_clipboard,
        );
        input.handle(
            &WindowEvent::PointerLeft {
                device_id: None,
                position: None,
                primary: true,
                kind: PointerKind::Mouse,
            },
            no_clipboard,
        );
        let raw = input.take();
        assert_eq!(
            raw.screen_rect,
            Some(Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0)))
        );
        assert_eq!(
            raw.events,
            [
                Event::PointerMoved(Pos2::new(100.0, 50.0)),
                Event::PointerButton {
                    pos: Pos2::new(100.0, 50.0),
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::default(),
                },
                Event::PointerGone,
            ]
        );
        assert!(input.take().events.is_empty());
    }

    /// With a zoom factor, points are larger: the pointer and the screen
    /// are in fewer points.
    #[test]
    fn the_zoom_factor_scales_points() {
        let mut input = input();
        input.set_zoom(2.0);
        input.handle(
            &WindowEvent::PointerMoved {
                device_id: None,
                position: PhysicalPosition::new(200.0, 100.0),
                primary: true,
                source: PointerSource::Mouse,
            },
            no_clipboard,
        );
        let raw = input.take();
        assert_eq!(raw.events, [Event::PointerMoved(Pos2::new(50.0, 25.0))]);
        assert_eq!(
            raw.screen_rect,
            Some(Rect::from_min_size(Pos2::ZERO, vec2(640.0, 360.0)))
        );
        // The scale of the screen does not change with the zoom.
        assert_eq!(
            raw.viewports[&ViewportId::ROOT].native_pixels_per_point,
            Some(2.0)
        );
    }

    #[test]
    fn keys_type_text_and_name_their_keys() {
        let mut input = input();
        input.handle(
            &key(Key::Character("a".into()), KeyCode::KeyA, Some("a"), true),
            no_clipboard,
        );
        input.handle(
            &key(
                Key::Named(NamedKey::Enter),
                KeyCode::Enter,
                Some("\r"),
                true,
            ),
            no_clipboard,
        );
        let events = input.take().events;
        assert_eq!(
            events,
            [
                Event::Key {
                    key: egui::Key::A,
                    physical_key: Some(egui::Key::A),
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::default(),
                },
                Event::Text("a".into()),
                // Enter types no text: "\r" is a control character.
                Event::Key {
                    key: egui::Key::Enter,
                    physical_key: Some(egui::Key::Enter),
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::default(),
                },
            ]
        );
    }

    /// With Cmd down, keys type no text, and Cmd+V pastes the clipboard.
    #[test]
    fn cmd_gives_the_clipboard_commands() {
        let mut input = input();
        let cmd = ModifiersState::META;
        input.handle(&WindowEvent::ModifiersChanged(cmd.into()), no_clipboard);
        input.handle(
            &key(Key::Character("v".into()), KeyCode::KeyV, Some("v"), true),
            || Some("/Games".into()),
        );
        input.handle(
            &key(Key::Character("c".into()), KeyCode::KeyC, Some("c"), true),
            no_clipboard,
        );
        let events = input.take().events;
        let command = Modifiers {
            mac_cmd: true,
            command: true,
            ..Modifiers::default()
        };
        assert_eq!(
            events,
            [
                Event::ModifiersChanged(command),
                Event::Paste("/Games".into()),
                Event::Copy,
            ]
        );
    }
}
