// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The GUI binary: one window with the settings of Smac (smac::gui), which
//! egui draws over the frames of the game, with the Metal renderer of the
//! command-line binary (smac::renderer, smac::egui_painter).
//!
//! ```text
//! smac-gui
//! ```
//!
//! The settings have a page for each player and a page for the games
//! folder, whose games run in the same window, with the amiibo on the NFC
//! reader. While a game runs, F1 shows
//! or hides the settings; the keys go to the game while the settings are
//! hidden. Closing the window ends Smac and its game. The mouse of the
//! game, if the input config connects it, follows the pointer, the
//! buttons and the wheel while the settings are hidden.
//!
//! While "press a button to bind" waits, Escape stops the wait, and F1 and
//! the left mouse button stay for the window: the other keys, mouse
//! buttons and gamepad inputs bind.

use std::process::ExitCode;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> ExitCode {
    match app::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("smac-gui: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() -> ExitCode {
    eprintln!("smac-gui: Smac runs only on macOS on Apple silicon");
    ExitCode::FAILURE
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod app {
    use std::cell::Cell;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex, PoisonError, mpsc};
    use std::thread;
    use std::time::Instant;

    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2_metal::MTLCommandBuffer;
    use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};
    use smac::config::Game;
    use smac::egui_input::EguiInput;
    use smac::egui_painter::{EguiFrame, EguiPainter};
    use smac::gamepads::{GamepadEvent, GamepadThread, Gamepads};
    use smac::gui::{Page, Settings};
    use smac::hid::{ControllerType, Input, PLAYERS};
    use smac::keyboard::{KeyEvent, Keyboard};
    use smac::mapping::{DeviceKind, HostInput, MouseButton, targets};
    use smac::mouse::Mouse;
    use smac::renderer::Renderer;
    use smac::run::{BackgroundRun, BoxError, Controllers};
    use smac::window::{START_SIZE, attach_layer, fit_layer, mouse_button};
    use winit::application::ApplicationHandler;
    use winit::event::{ButtonSource, ElementState, MouseScrollDelta, WindowEvent};
    use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
    use winit::keyboard::{KeyCode, PhysicalKey};
    use winit::window::{Window, WindowAttributes, WindowId};

    /// The controller types, with their names in the settings.
    const CONTROLLERS: [(ControllerType, &str); 5] = [
        (ControllerType::ProController, "Pro Controller"),
        (ControllerType::Handheld, "Handheld"),
        (ControllerType::JoyConPair, "Joy-Con pair"),
        (ControllerType::JoyConLeft, "Left Joy-Con"),
        (ControllerType::JoyConRight, "Right Joy-Con"),
    ];

    /// The state of the settings window around smac::gui::Settings.
    struct Panel {
        settings: Settings,
        /// The name that "Save" gives the profile on the editor.
        save_name: String,
        /// The text of the games folder field.
        folder_text: String,
        /// The last error.
        message: Option<String>,
        /// The names of the gamepads that are there.
        gamepads: Vec<String>,
        /// A game that the user chose to run.
        run: Option<Game>,
        /// The amiibo that the user put on the reader, or none, for the
        /// reader of the game that runs.
        amiibo: Option<Option<(smac::amiibo::Amiibo, smac::nfp::AmiiboFile)>>,
        /// The name of the game that runs.
        running: Option<String>,
    }

    impl Panel {
        fn report(&mut self, result: Result<(), String>) {
            if let Err(error) = result {
                self.message = Some(error);
            }
        }

        /// Loads the editor's name into the "Save" field after a change of
        /// player or profile.
        fn sync_save_name(&mut self) {
            self.save_name = self
                .settings
                .editor
                .as_ref()
                .map(|editor| editor.name.clone())
                .unwrap_or_default();
        }
    }

    /// Draws the settings.
    fn show(ui: &mut egui::Ui, panel: &mut Panel) {
        ui.horizontal(|ui| {
            for player in 0..PLAYERS {
                let open = panel.settings.page == Page::Player(player);
                if ui
                    .selectable_label(open, format!("Player {}", player + 1))
                    .clicked()
                {
                    let result = panel.settings.show_player(player);
                    panel.report(result);
                    panel.sync_save_name();
                }
            }
            let open = panel.settings.page == Page::Games;
            if ui.selectable_label(open, "Games").clicked() {
                panel.settings.page = Page::Games;
                panel.settings.cancel_capture();
            }
        });
        ui.separator();
        match panel.settings.page {
            Page::Player(player) => show_player(ui, panel, player),
            Page::Games => show_games(ui, panel),
        }
        ui.separator();
        if let Some(name) = &panel.running {
            ui.label(format!(
                "{name} runs. F1 shows or hides the settings; closing the window stops it."
            ));
        }
        if let Some(message) = panel.message.clone() {
            ui.horizontal(|ui| {
                ui.colored_label(egui::Color32::LIGHT_RED, message);
                if ui.small_button("OK").clicked() {
                    panel.message = None;
                }
            });
        }
    }

    fn show_player(ui: &mut egui::Ui, panel: &mut Panel, player: usize) {
        let profile = panel.settings.input.players[player]
            .as_ref()
            .map(|settings| settings.profile.clone());
        let mut chosen = profile.clone();
        egui::ComboBox::from_label("Profile")
            .selected_text(profile.clone().unwrap_or("None".into()))
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut chosen, None, "None");
                for name in &panel.settings.profile_names {
                    ui.selectable_value(&mut chosen, Some(name.clone()), name);
                }
            });
        if chosen != profile {
            let result = panel.settings.set_profile(chosen.as_deref());
            panel.report(result);
            panel.sync_save_name();
        }
        let mut docked = panel.settings.input.docked;
        if ui.checkbox(&mut docked, "Docked mode").changed() {
            let result = panel.settings.set_docked(docked);
            panel.report(result);
        }
        let mut mouse = panel.settings.input.mouse;
        if ui.checkbox(&mut mouse, "Mouse for the game").changed() {
            let result = panel.settings.set_mouse(mouse);
            panel.report(result);
        }
        let Some(editor) = &panel.settings.editor else {
            ui.label("This player has no controller.");
            return;
        };
        let controller = editor.profile.controller;
        let kind = editor.profile.mapping.kind;
        let mut chosen = controller;
        let name_of = |controller| {
            CONTROLLERS
                .iter()
                .find(|(c, _)| *c == controller)
                .unwrap()
                .1
        };
        egui::ComboBox::from_label("Controller")
            .selected_text(name_of(controller))
            .show_ui(ui, |ui| {
                for (controller, name) in CONTROLLERS {
                    ui.selectable_value(&mut chosen, controller, name);
                }
            });
        if chosen != controller {
            let result = panel.settings.set_controller(chosen);
            panel.report(result);
        }
        if kind == DeviceKind::Gamepad {
            let device = panel.settings.input.players[player]
                .as_ref()
                .and_then(|settings| settings.device.clone());
            let mut chosen = device.clone();
            egui::ComboBox::from_label("Gamepad")
                .selected_text(device.clone().unwrap_or("Any gamepad".into()))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut chosen, None, "Any gamepad");
                    let mut names = panel.gamepads.clone();
                    names.extend(device.clone().filter(|name| !names.contains(name)));
                    for name in names {
                        ui.selectable_value(&mut chosen, Some(name.clone()), name);
                    }
                });
            if chosen != device {
                let result = panel.settings.set_device(chosen);
                panel.report(result);
            }
        }
        let capture = panel.settings.capture;
        let what = match kind {
            DeviceKind::Keyboard => "a key or a mouse button",
            DeviceKind::Gamepad => "a button or a stick",
        };
        egui::ScrollArea::vertical()
            .max_height(320.0)
            .show(ui, |ui| {
                egui::Grid::new("bindings").striped(true).show(ui, |ui| {
                    for target in targets() {
                        let binding = panel.settings.editor.as_ref().and_then(|editor| {
                            editor
                                .profile
                                .mapping
                                .bindings
                                .get(&target)
                                .map(ToString::to_string)
                        });
                        ui.label(target.to_string());
                        ui.label(binding.unwrap_or("-".into()));
                        if capture == Some(target) {
                            if ui.button(format!("Press {what}...")).clicked() {
                                panel.settings.cancel_capture();
                            }
                        } else if ui.button("Bind").clicked() {
                            let result = panel.settings.start_capture(target);
                            panel.report(result);
                        }
                        if ui.button("Clear").clicked() {
                            let result = panel.settings.unbind(target);
                            panel.report(result);
                        }
                        ui.end_row();
                    }
                });
            });
        let changed = panel
            .settings
            .editor
            .as_ref()
            .is_some_and(|editor| editor.changed);
        ui.horizontal(|ui| {
            ui.label("Profile name");
            ui.text_edit_singleline(&mut panel.save_name);
            let label = if changed { "Save changes" } else { "Save" };
            if ui.button(label).clicked() {
                let name = panel.save_name.trim().to_string();
                let result = panel.settings.save_profile(&name);
                panel.report(result);
            }
            if ui.button("Delete profile").clicked() {
                let name = panel.save_name.trim().to_string();
                let result = panel.settings.delete_profile(&name);
                panel.report(result);
            }
        });
    }

    fn show_games(ui: &mut egui::Ui, panel: &mut Panel) {
        ui.horizontal(|ui| {
            ui.label("Games folder");
            ui.text_edit_singleline(&mut panel.folder_text);
            if ui.button("Set").clicked() {
                let text = panel.folder_text.trim();
                let folder = (!text.is_empty()).then(|| PathBuf::from(text));
                let result = panel.settings.set_games_folder(folder);
                panel.report(result);
            }
        });
        if panel.settings.games.is_empty() {
            ui.label("No games: set a folder with NRO files, NUP files or ExeFS folders.");
        }
        let chosen = panel.settings.input.amiibo.clone();
        let mut amiibo = chosen.clone();
        ui.horizontal(|ui| {
            egui::ComboBox::from_label("Amiibo on the reader")
                .selected_text(chosen.clone().unwrap_or("None".into()))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut amiibo, None, "None");
                    for name in &panel.settings.amiibo_names {
                        ui.selectable_value(&mut amiibo, Some(name.clone()), name);
                    }
                });
            if ui.button("Read the amiibo folder").clicked() {
                let result = panel.settings.read_amiibo_names();
                panel.report(result);
            }
        });
        if amiibo != chosen {
            match panel.settings.set_amiibo(amiibo.as_deref()) {
                Ok(placed) => panel.amiibo = Some(placed),
                Err(error) => panel.message = Some(error),
            }
        }
        let running = panel.running.is_some();
        egui::ScrollArea::vertical()
            .max_height(400.0)
            .show(ui, |ui| {
                egui::Grid::new("games").striped(true).show(ui, |ui| {
                    for game in panel.settings.games.clone() {
                        ui.label(&game.name);
                        ui.label(format!("{:?}", game.kind));
                        if ui.add_enabled(!running, egui::Button::new("Run")).clicked() {
                            panel.run = Some(game);
                        }
                        ui.end_row();
                    }
                });
            });
    }

    /// A game that runs, and the keyboards of its players.
    struct RunningGame {
        run: BackgroundRun,
        keyboards: Vec<Keyboard>,
        mappings: Vec<(usize, smac::mapping::Mapping)>,
        mouse: Option<Mouse>,
        /// The NFC reader of the game.
        reader: Option<smac::nfp::Reader>,
    }

    impl RunningGame {
        /// All keys and mouse buttons go up for the game.
        fn release_all(&mut self) {
            for keyboard in &mut self.keyboards {
                keyboard.release_all();
            }
            if let Some(mouse) = &mut self.mouse {
                mouse.release_all();
            }
        }
    }

    struct App {
        data_dir: PathBuf,
        panel: Panel,
        renderer: Renderer,
        painter: EguiPainter,
        egui: egui::Context,
        input: Option<EguiInput>,
        window: Option<(Box<dyn Window>, Retained<CAMetalLayer>)>,
        /// The last command buffer, which can read the textures of egui.
        last: Option<Retained<ProtocolObject<dyn MTLCommandBuffer>>>,
        proxy: EventLoopProxy,
        gamepads: Arc<Mutex<Gamepads>>,
        gamepad_events: mpsc::Receiver<GamepadEvent>,
        _gamepad_thread: GamepadThread,
        game: Option<RunningGame>,
        show_settings: bool,
        /// When egui asks for the next repaint.
        repaint_at: Option<Instant>,
        error: Rc<Cell<Option<String>>>,
    }

    impl App {
        fn fail(&mut self, event_loop: &dyn ActiveEventLoop, error: String) {
            self.error.set(Some(error));
            event_loop.exit();
        }

        fn request_redraw(&self) {
            if let Some((window, _)) = &self.window {
                window.request_redraw();
            }
        }

        fn keys_go_to_the_game(&self) -> bool {
            self.game.is_some() && !self.show_settings
        }

        /// Puts the amiibo that the user chose on the reader of the game
        /// that runs, or takes it away. A game that starts later gets the
        /// amiibo of the input config; a game whose reader has not come
        /// yet gets the choice when it comes.
        fn place_amiibo(&mut self) {
            let Some(game) = &self.game else {
                self.panel.amiibo = None;
                return;
            };
            let Some(reader) = &game.reader else {
                return;
            };
            let Some(amiibo) = self.panel.amiibo.take() else {
                return;
            };
            match amiibo {
                Some((amiibo, file)) => reader.place(amiibo, Some(file)),
                None => reader.remove(),
            }
        }

        /// Starts the game that the user chose, if any.
        fn start_game(&mut self) {
            let Some(game) = self.panel.run.take() else {
                return;
            };
            let started = (|| -> Result<RunningGame, BoxError> {
                let program = smac::program::load(&game.path)?;
                let controllers = Controllers::load(&self.data_dir, program.program_id)?;
                let mappings = controllers.keyboards();
                let players = controllers.gamepads();
                let gamepads = Arc::clone(&self.gamepads);
                let proxy = self.proxy.clone();
                let run = smac::run::start(
                    program,
                    None,
                    controllers,
                    Arc::new(move || proxy.wake_up()),
                    move |input| {
                        let mut gamepads = gamepads.lock().unwrap_or_else(PoisonError::into_inner);
                        gamepads.set_players(input.clone(), players);
                        Ok(Box::new(()))
                    },
                );
                Ok(RunningGame {
                    run,
                    keyboards: Vec::new(),
                    mouse: None,
                    reader: None,
                    mappings,
                })
            })();
            match started {
                Ok(running) => {
                    self.game = Some(running);
                    self.panel.running = Some(game.name);
                    self.show_settings = false;
                }
                Err(error) => self.panel.message = Some(format!("{}: {error}", game.name)),
            }
        }

        /// Takes the events of the gamepads and of the game.
        fn poll(&mut self) {
            for event in self.gamepad_events.try_iter() {
                let input = match event {
                    GamepadEvent::Button {
                        button,
                        pressed: true,
                        ..
                    } => Some((HostInput::Button(button), 1.0)),
                    GamepadEvent::Axis { axis, value, .. } => {
                        let positive = value > 0;
                        let half = f32::from(value).abs() / 32767.0;
                        Some((HostInput::Axis(axis, positive), half))
                    }
                    _ => None,
                };
                if let Some((input, value)) = input
                    && !self.keys_go_to_the_game()
                {
                    self.panel.settings.host_input(input, value);
                }
            }
            self.panel.gamepads = self
                .gamepads
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .names();
            let Some(game) = &mut self.game else {
                return;
            };
            if let Ok(input) = game.run.inputs.try_recv() {
                game.keyboards = (game.mappings.iter())
                    .map(|(player, mapping)| {
                        Keyboard::with_mapping(input.clone(), *player, mapping.clone())
                    })
                    .collect();
                game.mouse = Some(Mouse::new(input));
            }
            if let Ok(reader) = game.run.readers.try_recv() {
                game.reader = Some(reader);
            }
            if game.run.ended.load(Ordering::Acquire) {
                let game = self.game.take().unwrap();
                let result = game.run.thread.join().expect("the run does not panic");
                let name = self.panel.running.take().unwrap_or_default();
                self.panel.message = Some(match result {
                    Ok(()) => format!("{name} ended."),
                    Err(error) => format!("{name}: {error}"),
                });
                self.show_settings = true;
                // The last frame of the game does not stay behind the
                // settings.
                self.renderer.clear_frame();
                let mut gamepads = self.gamepads.lock().unwrap_or_else(PoisonError::into_inner);
                gamepads.set_players(Input::default(), Vec::new());
            }
        }

        fn redraw(&mut self) -> Result<(), String> {
            if self.window.is_none() {
                return Ok(());
            }
            if let Some(frame) = self.game.as_ref().and_then(|game| game.run.mailbox.take()) {
                let pixels = frame.rgba();
                self.renderer
                    .set_frame(frame.width, frame.height, &pixels)
                    .map_err(|error| error.to_string())?;
            }
            let context = self.egui.clone();
            let raw = self
                .input
                .as_mut()
                .expect("the window has its input")
                .take();
            let show_settings = self.show_settings || self.game.is_none();
            let panel = &mut self.panel;
            let mut output = context.run_ui(raw, |ui| {
                if show_settings {
                    egui::Window::new("Smac")
                        .default_size([560.0, 600.0])
                        .show(ui.ctx(), |ui| show(ui, panel));
                }
            });
            let primitives =
                context.tessellate(std::mem::take(&mut output.shapes), output.pixels_per_point);
            let drawn = self.draw(&mut output, &primitives);
            // egui requires its deltas handled before they drop, also after
            // an error.
            output.textures_delta.clear();
            drawn?;
            // egui gives Duration::MAX when it needs no repaint.
            self.repaint_at = output
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .and_then(|viewport| Instant::now().checked_add(viewport.repaint_delay));
            self.place_amiibo();
            self.start_game();
            Ok(())
        }

        /// Draws the game frame and the `primitives` of egui into the next
        /// drawable of the layer.
        fn draw(
            &mut self,
            output: &mut egui::FullOutput,
            primitives: &[egui::ClippedPrimitive],
        ) -> Result<(), String> {
            if !output.textures_delta.set.is_empty()
                && let Some(last) = self.last.take()
            {
                // The textures of egui can be in use.
                last.waitUntilCompleted();
            }
            self.painter
                .set_textures(self.renderer.device(), &mut output.textures_delta)
                .map_err(|error| error.to_string())?;
            let Some((window, layer)) = &self.window else {
                return Ok(());
            };
            let frame = EguiFrame {
                primitives,
                pixels_per_point: output.pixels_per_point,
            };
            if let Some(drawable) = layer.nextDrawable() {
                let buffer = self
                    .renderer
                    .draw(&drawable.texture(), Some((&mut self.painter, &frame)))
                    .map_err(|error| error.to_string())?;
                window.pre_present_notify();
                buffer.presentDrawable(ProtocolObject::from_ref(&*drawable));
                buffer.commit();
                self.last = Some(buffer);
            }
            self.painter.free_textures(&mut output.textures_delta);
            Ok(())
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
                Ok(layer) => {
                    self.input = Some(EguiInput::new(window.surface_size(), window.scale_factor()));
                    self.window = Some((window, layer));
                }
                Err(error) => self.fail(event_loop, error),
            }
        }

        fn about_to_wait(&mut self, event_loop: &dyn ActiveEventLoop) {
            // egui asks for a later repaint, for example to blink the text
            // cursor.
            match self.repaint_at {
                Some(at) if at <= Instant::now() => {
                    self.repaint_at = None;
                    self.request_redraw();
                }
                Some(at) => event_loop.set_control_flow(ControlFlow::WaitUntil(at)),
                None => event_loop.set_control_flow(ControlFlow::Wait),
            }
        }

        fn proxy_wake_up(&mut self, _: &dyn ActiveEventLoop) {
            self.poll();
            self.request_redraw();
        }

        fn window_event(
            &mut self,
            event_loop: &dyn ActiveEventLoop,
            _: WindowId,
            event: WindowEvent,
        ) {
            match &event {
                WindowEvent::CloseRequested => {
                    event_loop.exit();
                    return;
                }
                WindowEvent::RedrawRequested => {
                    if let Err(error) = self.redraw() {
                        self.fail(event_loop, error);
                    }
                    return;
                }
                WindowEvent::SurfaceResized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                    if let Some((window, layer)) = &self.window {
                        fit_layer(layer, &**window);
                    }
                }
                WindowEvent::Focused(false) => {
                    if let Some(game) = &mut self.game {
                        game.release_all();
                    }
                }
                WindowEvent::PointerMoved { position, .. } if self.keys_go_to_the_game() => {
                    let size = self
                        .window
                        .as_ref()
                        .map(|(window, _)| window.surface_size());
                    let mouse = self.game.as_mut().and_then(|game| game.mouse.as_mut());
                    if let (Some(mouse), Some(size)) = (mouse, size) {
                        mouse.moved((position.x, position.y), (size.width, size.height));
                    }
                }
                WindowEvent::MouseWheel {
                    delta: MouseScrollDelta::LineDelta(x, y),
                    ..
                } if self.keys_go_to_the_game() => {
                    if let Some(mouse) = self.game.as_mut().and_then(|game| game.mouse.as_mut()) {
                        mouse.wheel((*x, *y));
                    }
                    return;
                }
                WindowEvent::KeyboardInput { event: key, .. } => {
                    let pressed = key.state == ElementState::Pressed;
                    let PhysicalKey::Code(code) = key.physical_key else {
                        return;
                    };
                    if code == KeyCode::F1 {
                        if pressed && self.game.is_some() {
                            self.show_settings = !self.show_settings;
                            // Keys and buttons that are down when the
                            // settings show go up for the game: their
                            // releases go to egui.
                            if let Some(game) = &mut self.game {
                                game.release_all();
                            }
                            self.request_redraw();
                        }
                        return;
                    }
                    if self.keys_go_to_the_game() {
                        if !key.repeat {
                            let event = KeyEvent::new(&code.to_string(), pressed);
                            for keyboard in
                                self.game.iter_mut().flat_map(|game| &mut game.keyboards)
                            {
                                keyboard.handle(&event);
                            }
                        }
                        return;
                    }
                    if pressed && self.panel.settings.capture.is_some() {
                        // F1 returns above, so it never binds.
                        if code == KeyCode::Escape {
                            self.panel.settings.cancel_capture();
                            self.request_redraw();
                            return;
                        }
                        if self
                            .panel
                            .settings
                            .host_input(HostInput::Key(code.to_string()), 1.0)
                        {
                            self.request_redraw();
                            return;
                        }
                    }
                }
                WindowEvent::PointerButton {
                    state,
                    button: ButtonSource::Mouse(button),
                    ..
                } => {
                    let pressed = *state == ElementState::Pressed;
                    let Some(mouse) = mouse_button(*button) else {
                        return;
                    };
                    if self.keys_go_to_the_game() {
                        if let Some(game) = &mut self.game {
                            for keyboard in &mut game.keyboards {
                                keyboard.mouse(mouse, pressed);
                            }
                            if let Some(host_mouse) = &mut game.mouse {
                                host_mouse.button(mouse, pressed);
                            }
                        }
                        return;
                    }
                    // The left button stays for the settings, so a click on
                    // the button of a capture can stop it.
                    if pressed
                        && mouse != MouseButton::Left
                        && self.panel.settings.capture.is_some()
                        && self.panel.settings.host_input(HostInput::Mouse(mouse), 1.0)
                    {
                        self.request_redraw();
                        return;
                    }
                }
                _ => {}
            }
            if let Some(input) = &mut self.input {
                // Points follow the zoom of egui (Cmd+= and Cmd+-).
                input.set_zoom(self.egui.zoom_factor());
                input.handle(&event, || None);
            }
            self.request_redraw();
        }
    }

    /// Runs the settings window until the user closes it.
    pub fn run() -> Result<(), BoxError> {
        let data_dir = smac::data_dir::data_dir()?;
        let settings = Settings::load(&data_dir)?;
        let event_loop = EventLoop::new()?;
        let proxy = event_loop.create_proxy();
        let gamepads = Arc::new(Mutex::new(Gamepads::new(Input::default(), Vec::new())));
        let (observer, events) = mpsc::channel();
        let gamepad_thread = smac::gamepads::spawn(Arc::clone(&gamepads), Some(observer))?;
        // Gamepad events wake the window, for "press a button to bind".
        let (forward, gamepad_events) = mpsc::channel();
        let waker = proxy.clone();
        thread::spawn(move || {
            for event in events {
                if forward.send(event).is_err() {
                    return;
                }
                waker.wake_up();
            }
        });
        let renderer = Renderer::new()?;
        let painter = EguiPainter::new(renderer.device())?;
        let folder_text = settings
            .config
            .games_folder
            .as_ref()
            .map(|folder| folder.display().to_string())
            .unwrap_or_default();
        let mut panel = Panel {
            settings,
            save_name: String::new(),
            folder_text,
            message: None,
            gamepads: Vec::new(),
            run: None,
            amiibo: None,
            running: None,
        };
        panel.message = panel.settings.start_error.take();
        panel.sync_save_name();
        let error = Rc::new(Cell::new(None));
        let app = App {
            data_dir,
            panel,
            renderer,
            painter,
            egui: egui::Context::default(),
            input: None,
            window: None,
            last: None,
            proxy,
            gamepads,
            gamepad_events,
            _gamepad_thread: gamepad_thread,
            game: None,
            show_settings: true,
            repaint_at: None,
            error: Rc::clone(&error),
        };
        event_loop.run_app(app)?;
        match error.take() {
            Some(error) => Err(error.into()),
            None => Ok(()),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The settings draw both pages without a window: egui gives
        /// shapes for each.
        #[test]
        fn the_settings_draw_their_pages() {
            let folder = std::env::temp_dir().join(format!("smac-gui-app-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&folder);
            let mut panel = Panel {
                settings: Settings::load(&folder).unwrap(),
                save_name: String::new(),
                folder_text: String::new(),
                message: Some("a message".into()),
                gamepads: vec!["Pad".into()],
                run: None,
                amiibo: None,
                running: None,
            };
            panel.sync_save_name();
            assert_eq!(panel.save_name, "keyboard");
            let context = egui::Context::default();
            let draw = |panel: &mut Panel| {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(800.0, 700.0),
                    )),
                    ..egui::RawInput::default()
                };
                let mut output = context.run_ui(input, |ui| {
                    egui::Window::new("Smac").show(ui.ctx(), |ui| show(ui, panel));
                });
                output.textures_delta.clear();
                output.shapes.len()
            };
            assert!(draw(&mut panel) > 0);
            panel.settings.set_profile(Some("gamepad")).unwrap();
            assert!(draw(&mut panel) > 0);
            panel.settings.page = Page::Games;
            assert!(draw(&mut panel) > 0);
        }
    }
}
