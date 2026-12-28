//! The driver behind WPT's `test_driver`: the mouse and the keys of a test.
//!
//! `testdriver-vendor.js`, which the test server hands out in the place of the one of
//! the suite, asks for steps through a binding. They are taken here, between two turns of
//! the page, through the same calls a protocol client's input goes through.

use std::time::Duration;

use oxidepage_page::{
    KeyEventKind, KeyInput, Modifiers, MouseEventKind, MouseInput, Page, WheelInput,
};
use serde_json::Value;

/// Served as `/resources/testdriver-vendor.js`.
pub const VENDOR_SCRIPT: &str = include_str!("testdriver-vendor.js");

/// The binding that the script asks through.
const BINDING: &str = "__wpt_driver";

/// What is held down, and where the pointer is: both last from one request to the next.
#[derive(Default)]
pub struct Driver {
    x: f32,
    y: f32,
    buttons: u16,
    modifiers: Modifiers,
}

impl Driver {
    /// Lets `page` ask. To be called before it navigates.
    pub fn attach(page: &Page) -> Result<Driver, String> {
        page.add_binding(BINDING)?;
        Ok(Driver::default())
    }

    /// Does what the page has asked for since the last time. `false` if that is nothing.
    pub fn serve(&mut self, page: &Page) -> bool {
        let calls = page.drain_binding_calls();
        for call in &calls {
            let request: Value = serde_json::from_str(&call.payload).unwrap_or_default();
            let mut outcome = Ok(());
            for step in request["steps"].as_array().into_iter().flatten() {
                outcome = outcome.and_then(|()| self.take(page, step));
            }
            let error = match outcome {
                Ok(()) => Value::Null,
                Err(error) => Value::String(error),
            };
            // The page that asked may be gone by now.
            let done = "typeof __wpt_driver_done === 'function' && __wpt_driver_done";
            let _ = page.eval(&format!("{done}({}, {error})", request["id"]));
        }
        !calls.is_empty()
    }

    fn take(&mut self, page: &Page, step: &Value) -> Result<(), String> {
        let number = |name: &str| step[name].as_f64().unwrap_or(0.0);
        match step["type"].as_str().unwrap_or_default() {
            "move" => {
                self.go_to(step);
                self.mouse(page, MouseEventKind::Move, 0);
            }
            "down" => {
                let button = number("button") as i16;
                self.buttons |= held(button);
                self.mouse(page, MouseEventKind::Down, button);
            }
            "up" => {
                let button = number("button") as i16;
                self.buttons &= !held(button);
                self.mouse(page, MouseEventKind::Up, button);
            }
            "wheel" => {
                self.go_to(step);
                page.dispatch_wheel(WheelInput {
                    x: self.x,
                    y: self.y,
                    delta_x: number("dx"),
                    delta_y: number("dy"),
                    modifiers: self.modifiers,
                });
            }
            kind @ ("keyDown" | "keyUp") => {
                let key = step["key"].as_str().unwrap_or_default();
                let down = kind == "keyDown";
                match key {
                    "Shift" => self.modifiers.shift = down,
                    "Control" => self.modifiers.ctrl = down,
                    "Alt" => self.modifiers.alt = down,
                    "Meta" => self.modifiers.meta = down,
                    _ => {}
                }
                page.dispatch_key(KeyInput {
                    kind: if down {
                        KeyEventKind::Down
                    } else {
                        KeyEventKind::Up
                    },
                    key,
                    modifiers: self.modifiers,
                    repeat: false,
                    text: None,
                    code: None,
                    location: 0,
                });
            }
            "pause" => page.settle(Duration::from_millis(number("ms") as u64)),
            other => return Err(format!("the runner has no step {other:?}")),
        }
        Ok(())
    }

    fn go_to(&mut self, step: &Value) {
        let of = |name: &str| step[name].as_f64().unwrap_or(0.0) as f32;
        let (x, y) = (of("x"), of("y"));
        if step["relative"] == true {
            (self.x, self.y) = (self.x + x, self.y + y);
        } else {
            (self.x, self.y) = (x, y);
        }
    }

    fn mouse(&self, page: &Page, kind: MouseEventKind, button: i16) {
        page.dispatch_mouse(MouseInput {
            kind,
            x: self.x,
            y: self.y,
            button,
            buttons: self.buttons,
            modifiers: self.modifiers,
            click_count: i32::from(kind != MouseEventKind::Move),
        });
    }
}

/// The bit of `MouseEvent.buttons` for a `MouseEvent.button`: the middle one and the
/// right one have changed places.
fn held(button: i16) -> u16 {
    match button {
        0 => 1,
        1 => 4,
        2 => 2,
        3 => 8,
        4 => 16,
        _ => 0,
    }
}
