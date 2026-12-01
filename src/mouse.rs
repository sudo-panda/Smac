// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The host mouse as the mouse of hid, as Ryujinx gives it (NpadManager.cs,
//! Update; IMouse.cs, GetScreenPosition): the position on a screen of 1280
//! by 720 points in the middle of the window, the buttons, and the moves
//! of the wheel in lines, as a mouse wheel gives them.

use crate::hid::{Input, MouseState};
use crate::mapping::MouseButton;

/// The size of the screen of the mouse (Ryujinx IMouse, SwitchPanelWidth
/// and SwitchPanelHeight).
pub const SCREEN: (i32, i32) = (1280, 720);

/// The position on the screen of the mouse of `position`, in the pixels of
/// a window of `size` pixels, as Ryujinx computes it: the screen is the
/// largest 16:9 rectangle in the middle of the window, and positions
/// outside it are (0, 0).
pub fn screen_position(position: (f64, f64), size: (u32, u32)) -> (i32, i32) {
    let (width, height) = (SCREEN.0 as i64, SCREEN.1 as i64);
    let (window_width, window_height) = (i64::from(size.0), i64::from(size.1));
    let (mut screen_width, mut screen_height) = (window_width, window_height);
    if window_width * height > window_height * width {
        screen_width = window_height * width / height;
    } else {
        screen_height = window_width * height / width;
    }
    let start = (
        (window_width - screen_width) / 2,
        (window_height - screen_height) / 2,
    );
    let end = (start.0 + screen_width, start.1 + screen_height);
    let inside = |value: f64, start: i64, end: i64| value >= start as f64 && value < end as f64;
    if !inside(position.0, start.0, end.0) || !inside(position.1, start.1, end.1) {
        return (0, 0);
    }
    let (x, y) = (position.0 as i64 - start.0, position.1 as i64 - start.1);
    (
        (x * width / screen_width) as i32,
        (y * height / screen_height) as i32,
    )
}

/// The bit of `button` in the buttons of hid (libnx HidMouseButton).
fn bit(button: MouseButton) -> u32 {
    match button {
        MouseButton::Left => 1 << 0,
        MouseButton::Right => 1 << 1,
        MouseButton::Middle => 1 << 2,
        MouseButton::Forward => 1 << 3,
        MouseButton::Back => 1 << 4,
    }
}

/// The host mouse, which changes the mouse of `Input` while the input
/// config connects it.
pub struct Mouse {
    input: Input,
    /// The sums of the moves of the wheel, in lines.
    wheel: (f32, f32),
}

impl Mouse {
    pub fn new(input: Input) -> Mouse {
        Mouse {
            input,
            wheel: (0.0, 0.0),
        }
    }

    /// The pointer moved to `position`, in the pixels of a window of `size`
    /// pixels.
    pub fn moved(&mut self, position: (f64, f64), size: (u32, u32)) {
        let (x, y) = screen_position(position, size);
        self.input.update_mouse(|mouse| (mouse.x, mouse.y) = (x, y));
    }

    pub fn button(&mut self, button: MouseButton, pressed: bool) {
        self.input.update_mouse(|mouse| match pressed {
            true => mouse.buttons |= bit(button),
            false => mouse.buttons &= !bit(button),
        });
    }

    /// The wheel moved by `lines` (x, y); a whole line is a move of 1.
    pub fn wheel(&mut self, lines: (f32, f32)) {
        self.wheel.0 += lines.0;
        self.wheel.1 += lines.1;
        let wheel = (self.wheel.0 as i32, self.wheel.1 as i32);
        self.input.update_mouse(|mouse| mouse.wheel = wheel);
    }

    /// All buttons go up, for example when the window loses the focus.
    pub fn release_all(&mut self) {
        self.input.update_mouse(|mouse| mouse.buttons = 0);
    }

    /// The state of the mouse, if the input config connects it.
    pub fn state(&self) -> Option<MouseState> {
        self.input.mouse()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window of 1280 by 720 pixels is the screen. A wider window has
    /// bars on the left and the right, and a taller one at the top and the
    /// bottom; positions on the bars are (0, 0).
    #[test]
    fn windows_map_to_the_screen() {
        assert_eq!(screen_position((640.0, 360.0), (1280, 720)), (640, 360));
        assert_eq!(screen_position((1279.9, 719.9), (1280, 720)), (1279, 719));
        // 2560 by 720: the screen is 1280 wide from x = 640.
        assert_eq!(screen_position((640.0, 0.0), (2560, 720)), (0, 0));
        assert_eq!(screen_position((1280.0, 360.0), (2560, 720)), (640, 360));
        assert_eq!(screen_position((100.0, 360.0), (2560, 720)), (0, 0));
        // 640 by 720: the screen is 640 by 360 from y = 180.
        assert_eq!(screen_position((320.0, 360.0), (640, 720)), (640, 360));
        assert_eq!(screen_position((320.0, 100.0), (640, 720)), (0, 0));
    }

    /// Buttons, moves and the wheel change a connected mouse; a mouse that
    /// is not connected stays away.
    #[test]
    fn the_mouse_changes_the_mouse_of_hid() {
        let input = Input::default();
        let mut mouse = Mouse::new(input.clone());
        mouse.button(MouseButton::Left, true);
        assert_eq!(mouse.state(), None);
        input.connect_mouse(true);
        mouse.moved((640.0, 360.0), (1280, 720));
        mouse.button(MouseButton::Right, true);
        mouse.button(MouseButton::Back, true);
        mouse.wheel((0.0, 0.5));
        mouse.wheel((0.0, 0.5));
        mouse.wheel((-1.0, 0.0));
        let expected = MouseState {
            x: 640,
            y: 360,
            buttons: 0b1_0010,
            wheel: (-1, 1),
        };
        assert_eq!(mouse.state(), Some(expected));
        mouse.release_all();
        assert_eq!(mouse.state().unwrap().buttons, 0);
    }
}
