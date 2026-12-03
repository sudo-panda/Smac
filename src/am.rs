// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The applet manager services of an application: "appletOE" and the
//! interfaces that it gives.
//!
//! The commands are those of the Switchbrew Applet_Manager_services page,
//! with the [S2] rows of the Switch 2. Where the page gives no values or
//! behavior, each command names its source, mostly Eden
//! (src/core/hle/service/am).

use std::sync::{Arc, Mutex, MutexGuard};

use crate::account::Account;
use crate::event::EventId;
use crate::gsv::{Graphics, GraphicsSupervisor};
use crate::hv::Error;
use crate::ipc::{Reply, Request, auto_select};
use crate::kernel::{PROCESS_ID, RESULT_SUCCESS};
use crate::service::{Command, Context, Registry, STUB_REPLY_ZEROED_SIZE, Service, undocumented};

/// AppletMessage FocusStateChanged (Switchbrew Applet_Manager_services
/// page, AppletMessage; libnx AppletMessage_FocusStateChanged).
const MESSAGE_FOCUS_STATE_CHANGED: u32 = 15;

/// FocusState InFocus (libnx AppletFocusState_InFocus).
const FOCUS_STATE_IN_FOCUS: u8 = 1;

/// The modes of the console. Docked: OperationMode Console (libnx
/// AppletOperationMode_Console) and PerformanceMode Boost (libnx
/// ApmPerformanceMode_Boost). Handheld: Handheld and Normal. Eden gives
/// them from its docked setting (common_state_getter.cpp,
/// apm_controller.cpp).
const OPERATION_MODE_HANDHELD: u8 = 0;
const OPERATION_MODE_CONSOLE: u8 = 1;
const PERFORMANCE_MODE_NORMAL: u32 = 0;
const PERFORMANCE_MODE_BOOST: u32 = 1;

/// The Result code of ReceiveMessage when no message waits (Switchbrew
/// Applet_Manager_services page, ReceiveMessage; libnx applet.c).
const RESULT_NO_MESSAGES: u32 = 0x680;

/// NoDataInChannel of AM (module 128, description 2): a channel of launch
/// parameters has no data (Eden am_results.h, ResultNoDataInChannel).
const RESULT_NO_DATA_IN_CHANNEL: u32 = 2 << 9 | 128;

/// The display version of an application without a NACP (Eden
/// application_functions.cpp, GetDisplayVersion).
const DEFAULT_DISPLAY_VERSION: &str = "1.0.0";

/// The launch parameter kinds of the user channel and of the preselected
/// user (Eden am_types.h, LaunchParameterKind).
const LAUNCH_PARAMETER_USER_CHANNEL: u32 = 1;
const LAUNCH_PARAMETER_PRESELECTED_USER: u32 = 2;

/// IStorage (Switchbrew Applet_Manager_services): data that applets give
/// each other, here a launch parameter.
pub struct Storage {
    data: Arc<Mutex<Vec<u8>>>,
}

impl Storage {
    fn new(data: Vec<u8>) -> Storage {
        Storage {
            data: Arc::new(Mutex::new(data)),
        }
    }

    /// Open (0): an IStorageAccessor of the data.
    fn open(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        context.output_object(Box::new(StorageAccessor {
            data: Arc::clone(&self.data),
        }));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for Storage {
    const NAME: &'static str = "IStorage";
    const COMMANDS: &'static [Command<Self>] = &[Command {
        id: 0,
        name: "Open",
        handler: Storage::open,
    }];
}

/// InvalidOffset of AM (module 128, description 503): a read or a write
/// outside the data of a storage (Eden am_results.h; library_applet_
/// storage.cpp, ValidateOffset).
const RESULT_INVALID_OFFSET: u32 = 503 << 9 | 128;

/// IStorageAccessor (Switchbrew Applet_Manager_services): reads and writes
/// the data of an IStorage.
pub struct StorageAccessor {
    data: Arc<Mutex<Vec<u8>>>,
}

impl StorageAccessor {
    fn data(&self) -> MutexGuard<'_, Vec<u8>> {
        self.data
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// GetSize (0): the s64 size of the data.
    fn get_size(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply {
            data: (self.data().len() as u64).to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }

    /// Read (11): takes an s64 offset and an auto-select output buffer, and
    /// fills the buffer with the data from the offset. As in Eden
    /// (library_applet_storage.cpp, ValidateOffset), a negative offset, or
    /// an offset and a buffer that reach past the data, give InvalidOffset.
    fn read(&mut self, context: &mut dyn Context, request: &Request) -> Result<Reply, Error> {
        let offset = request
            .bytes::<8>(0)
            .map(i64::from_le_bytes)
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "IStorageAccessor Read with {} bytes of input, not 8",
                    request.data.len()
                ))
            })?;
        let buffer = auto_select(&request.receives, &request.receive_list, 0)
            .ok_or_else(|| Error::Unsupported("IStorageAccessor Read without a buffer".into()))?;
        let data = self.data();
        let range = usize::try_from(offset)
            .ok()
            .and_then(|start| Some(start..start.checked_add(buffer.size as usize)?))
            .filter(|range| range.end <= data.len());
        let Some(range) = range else {
            return Ok(Reply::with_result(RESULT_INVALID_OFFSET));
        };
        context.write(buffer.address, &data[range])?;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for StorageAccessor {
    const NAME: &'static str = "IStorageAccessor";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "GetSize",
            handler: StorageAccessor::get_size,
        },
        Command {
            id: 11,
            name: "Read",
            handler: StorageAccessor::read,
        },
    ];
}

/// The magic of the launch parameter of the preselected user (Eden
/// applet_manager.cpp, LaunchParameterAccountPreselectedUserMagic).
const PRESELECTED_USER_MAGIC: u32 = 0xc794_97ca;

/// The size of the launch parameter of the preselected user (Eden
/// applet_manager.cpp, LaunchParameterAccountPreselectedUser).
const PRESELECTED_USER_SIZE: usize = 0x88;

/// The state of the applet of the application, which all its interfaces
/// share, as the Applet of Eden (src/core/hle/service/am/applet.h).
///
/// The application is the only applet, and it stays in the foreground, so
/// it is always in focus. Its messages follow the LifecycleManager of Eden
/// (lifecycle_manager.cpp) for an application in focus: the focus state
/// changes once when it starts, so its first message is FocusStateChanged.
#[derive(Clone)]
pub struct Applet {
    state: Arc<Mutex<AppletState>>,
    /// What the graphics supervisor of the applet shares with the kernel.
    graphics: Graphics,
    /// The user of the console.
    account: Account,
}

impl Default for Applet {
    fn default() -> Applet {
        Applet::new(Graphics::default())
    }
}

impl Applet {
    /// An applet whose graphics supervisor uses `graphics`.
    pub fn new(graphics: Graphics) -> Applet {
        Applet {
            graphics,
            account: Account::default(),
            state: Arc::new(Mutex::new(AppletState {
                focus_state_changed: true,
                handheld: false,
                ..AppletState::default()
            })),
        }
    }
}

#[derive(Default)]
struct AppletState {
    /// The events of the applet, which their first use creates.
    suspended_tick_changed: Option<EventId>,
    gpu_error_detected: Option<EventId>,
    operation_mode_refresh: Option<EventId>,
    /// The event that is signaled while a message waits.
    message: Option<EventId>,
    /// True until ReceiveMessage gives FocusStateChanged.
    focus_state_changed: bool,
    /// False if the application turned off the FocusStateChanged message.
    focus_notification_disabled: bool,
    /// True if the console is in handheld mode, not docked: the docked
    /// setting of the input config (`crate::profile::InputConfig`), which
    /// hid also follows. Docked by default, as on Eden on desktops
    /// (settings.h, use_docked_mode).
    handheld: bool,
    /// True after PopLaunchParameter gave the preselected user.
    preselected_user_popped: bool,
    /// The IdleTimeDetectionExtension: 0 disabled, 1 extended, 2 extended
    /// unsafe (Eden am_types.h); disabled until the application sets it.
    idle_time_detection_extension: u32,
}

impl AppletState {
    /// The next message, which leaves the queue.
    fn pop_message(&mut self) -> Option<u32> {
        if !self.has_message() {
            return None;
        }
        self.focus_state_changed = false;
        Some(MESSAGE_FOCUS_STATE_CHANGED)
    }

    fn has_message(&self) -> bool {
        self.focus_state_changed && !self.focus_notification_disabled
    }

    /// Signals the message event if a message waits, and clears it if
    /// not, as SignalSystemEventIfNeeded of Eden.
    fn update_message_event(&self, context: &mut dyn Context) {
        if let Some(event) = self.message {
            match self.has_message() {
                true => context.signal_event(event),
                false => context.clear_event(event),
            }
        }
    }
}

/// The `N` bytes of input of `request` to `command`.
fn input<const N: usize>(request: &Request, command: &str) -> Result<[u8; N], Error> {
    request.bytes::<N>(0).ok_or_else(|| {
        Error::Unsupported(format!(
            "{command} with {} bytes of input, not {N}",
            request.data.len()
        ))
    })
}

/// A reply with a copy handle to the event in `slot`, which this call
/// creates if the slot is empty.
fn event_reply(context: &mut dyn Context, slot: &mut Option<EventId>) -> Result<Reply, Error> {
    let event = *slot.get_or_insert_with(|| context.create_event());
    Ok(Reply {
        copy_handles: vec![context.event_handle(event)?],
        ..Reply::default()
    })
}

impl Applet {
    /// What the graphics supervisor of the applet shares with the kernel.
    pub fn graphics(&self) -> &Graphics {
        &self.graphics
    }

    /// The user of the console, which the account service shares.
    pub fn account(&self) -> &Account {
        &self.account
    }

    /// Puts the console in docked mode, or in handheld mode.
    pub fn set_docked(&self, docked: bool) {
        self.lock().handheld = !docked;
    }

    /// True in docked mode.
    pub fn docked(&self) -> bool {
        !self.lock().handheld
    }

    fn lock(&self) -> MutexGuard<'_, AppletState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

/// Registers appletOE with the state of the applet.
pub fn register(registry: &mut Registry, applet: &Applet) {
    let applet = applet.clone();
    registry.register_with(move || ApplicationProxyService {
        applet: applet.clone(),
    });
}

/// An interface of the applet.
trait Interface: Service {
    fn new(applet: Applet) -> Self;
}

/// appletOE (IApplicationProxyService).
pub struct ApplicationProxyService {
    applet: Applet,
}

impl ApplicationProxyService {
    /// OpenApplicationProxy (0): takes a reserved u64, the process ID and a
    /// copy handle to the process, and gives an IApplicationProxy.
    /// OpenApplicationProxy2 (10, [S2]) also takes a u32 first, whose
    /// meaning Switchbrew does not give. The proxy needs none of them.
    fn open_application_proxy(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        context.output_object(Box::new(ApplicationProxy {
            applet: self.applet.clone(),
        }));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for ApplicationProxyService {
    const NAME: &'static str = "appletOE";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "OpenApplicationProxy",
            handler: ApplicationProxyService::open_application_proxy,
        },
        Command {
            id: 10,
            name: "OpenApplicationProxy2",
            handler: ApplicationProxyService::open_application_proxy,
        },
    ];
}

/// IApplicationProxy. Each command gives an interface.
pub struct ApplicationProxy {
    applet: Applet,
}

/// A command of IApplicationProxy that gives a new `T`.
fn give<T: Interface>(
    proxy: &mut ApplicationProxy,
    context: &mut dyn Context,
    _: &Request,
) -> Result<Reply, Error> {
    context.output_object(Box::new(T::new(proxy.applet.clone())));
    Ok(Reply::with_result(RESULT_SUCCESS))
}

impl Service for ApplicationProxy {
    const NAME: &'static str = "IApplicationProxy";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "GetCommonStateGetter",
            handler: give::<CommonStateGetter>,
        },
        Command {
            id: 1,
            name: "GetSelfController",
            handler: give::<SelfController>,
        },
        Command {
            id: 2,
            name: "GetWindowController",
            handler: give::<WindowController>,
        },
        Command {
            id: 3,
            name: "GetAudioController",
            handler: give::<AudioController>,
        },
        Command {
            id: 4,
            name: "GetDisplayController",
            handler: give::<DisplayController>,
        },
        Command {
            id: 11,
            name: "GetLibraryAppletCreator",
            handler: give::<LibraryAppletCreator>,
        },
        Command {
            id: 20,
            name: "GetApplicationFunctions",
            handler: give::<ApplicationFunctions>,
        },
        Command {
            id: 40,
            name: "GetPerformanceFunctions",
            handler: give::<PerformanceFunctions>,
        },
        Command {
            id: 60,
            name: "GetGraphicsScalingParametersFunctions",
            handler: give::<GraphicsScalingParametersFunctions>,
        },
        Command {
            id: 1000,
            name: "GetDebugFunctions",
            handler: give::<DebugFunctions>,
        },
    ];
}

/// ICommonStateGetter.
pub struct CommonStateGetter {
    applet: Applet,
}

impl Interface for CommonStateGetter {
    fn new(applet: Applet) -> Self {
        CommonStateGetter { applet }
    }
}

impl CommonStateGetter {
    /// GetEventHandle (0): a copy handle to the event that is signaled
    /// while a message waits.
    fn get_event_handle(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let mut state = self.applet.lock();
        let reply = event_reply(context, &mut state.message)?;
        state.update_message_event(context);
        Ok(reply)
    }

    /// ReceiveMessage (1): the next AppletMessage (u32), or the Result code
    /// RESULT_NO_MESSAGES.
    fn receive_message(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let mut state = self.applet.lock();
        let message = state.pop_message();
        state.update_message_event(context);
        Ok(match message {
            Some(message) => Reply {
                data: message.to_le_bytes().to_vec(),
                ..Reply::default()
            },
            None => Reply::with_result(RESULT_NO_MESSAGES),
        })
    }

    /// GetOperationMode (5): the OperationMode (u8) of the console.
    fn get_operation_mode(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let mode = match self.applet.lock().handheld {
            true => OPERATION_MODE_HANDHELD,
            false => OPERATION_MODE_CONSOLE,
        };
        Ok(Reply {
            data: vec![mode],
            ..Reply::default()
        })
    }

    /// GetPerformanceMode (6): the PerformanceMode (u32) of the console.
    fn get_performance_mode(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let mode = match self.applet.lock().handheld {
            true => PERFORMANCE_MODE_NORMAL,
            false => PERFORMANCE_MODE_BOOST,
        };
        Ok(Reply {
            data: mode.to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }

    /// GetCurrentFocusState (9): the FocusState (u8), always InFocus.
    fn get_current_focus_state(
        &mut self,
        _: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        Ok(Reply {
            data: vec![FOCUS_STATE_IN_FOCUS],
            ..Reply::default()
        })
    }

    /// SetCpuBoostMode (66, [6.0.0+]): a u32 CpuBoostMode (libnx
    /// ApmCpuBoostMode: normal, fast load, or power saving). Eden passes it
    /// to apm:sys, which changes the clocks of the console
    /// (common_state_getter.cpp). Smac does not emulate the clocks, so the
    /// mode changes nothing.
    fn set_cpu_boost_mode(
        &mut self,
        _: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        input::<4>(request, "ICommonStateGetter SetCpuBoostMode")?;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// SetRequestExitToLibraryAppletAtExecuteNextProgramEnabled (900,
    /// [11.0.0+]): no input or output. Eden keeps the setting for the next
    /// program that the application starts (common_state_getter.cpp).
    /// Smac starts no other program, so the setting changes nothing.
    fn set_request_exit_to_library_applet_at_execute_next_program_enabled(
        &mut self,
        _: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for CommonStateGetter {
    const NAME: &'static str = "ICommonStateGetter";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "GetEventHandle",
            handler: CommonStateGetter::get_event_handle,
        },
        Command {
            id: 1,
            name: "ReceiveMessage",
            handler: CommonStateGetter::receive_message,
        },
        Command {
            id: 5,
            name: "GetOperationMode",
            handler: CommonStateGetter::get_operation_mode,
        },
        Command {
            id: 6,
            name: "GetPerformanceMode",
            handler: CommonStateGetter::get_performance_mode,
        },
        Command {
            id: 9,
            name: "GetCurrentFocusState",
            handler: CommonStateGetter::get_current_focus_state,
        },
        Command {
            id: 66,
            name: "SetCpuBoostMode",
            handler: CommonStateGetter::set_cpu_boost_mode,
        },
        Command {
            id: 900,
            name: "SetRequestExitToLibraryAppletAtExecuteNextProgramEnabled",
            handler:
                CommonStateGetter::set_request_exit_to_library_applet_at_execute_next_program_enabled,
        },
    ];
}

/// IWindowController.
pub struct WindowController {
    _applet: Applet,
}

impl Interface for WindowController {
    fn new(applet: Applet) -> Self {
        WindowController { _applet: applet }
    }
}

impl WindowController {
    /// GetAppletResourceUserId (1): the u64 ID of the applet resources of
    /// the application, which hid and other services take. Eden gives the
    /// process ID (src/core/hle/service/am/applet.cpp and
    /// service/window_controller.cpp).
    fn get_applet_resource_user_id(
        &mut self,
        _: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        Ok(Reply {
            data: PROCESS_ID.to_le_bytes().to_vec(),
            ..Reply::default()
        })
    }
}

impl WindowController {
    /// AcquireForegroundRights (10): no input or output. The application
    /// is the only applet and stays in the foreground. Eden succeeds
    /// (window_controller.cpp).
    fn acquire_foreground_rights(
        &mut self,
        _: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for WindowController {
    const NAME: &'static str = "IWindowController";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 1,
            name: "GetAppletResourceUserId",
            handler: WindowController::get_applet_resource_user_id,
        },
        Command {
            id: 10,
            name: "AcquireForegroundRights",
            handler: WindowController::acquire_foreground_rights,
        },
    ];
}

/// ISelfController.
pub struct SelfController {
    applet: Applet,
}

impl Interface for SelfController {
    fn new(applet: Applet) -> Self {
        SelfController { applet }
    }
}

impl SelfController {
    /// SetIdleTimeDetectionExtension (62): takes a u32
    /// IdleTimeDetectionExtension, which Eden keeps
    /// (am/service/self_controller.cpp). Smac has no idle detection.
    fn set_idle_time_detection_extension(
        &mut self,
        _: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let extension = request.bytes::<4>(0).map(u32::from_le_bytes);
        let Some(extension @ 0..=2) = extension else {
            return Err(Error::Unsupported(format!(
                "ISelfController SetIdleTimeDetectionExtension with {extension:?}"
            )));
        };
        self.applet.lock().idle_time_detection_extension = extension;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// GetIdleTimeDetectionExtension (63): the u32 that the application
    /// set.
    fn idle_time_detection_extension(
        &mut self,
        _: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        let extension = self.applet.lock().idle_time_detection_extension;
        Ok(Reply {
            data: extension.to_le_bytes().to_vec(),
            ..Reply::with_result(RESULT_SUCCESS)
        })
    }

    /// GetGraphicsSupervisor (2000, [S2]): a handle to a new TIPC session
    /// of the graphics supervisor (Switchbrew Applet_Manager_services page;
    /// `crate::gsv`): a session, not an output object. Switchbrew does not
    /// say how the reply holds the handle; Lichii gives it as a copy handle
    /// (nx2_gsv.h, ReturnRawSession), which the program reads.
    fn get_graphics_supervisor(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        let supervisor = GraphicsSupervisor::new(self.applet.graphics.clone());
        let handle = context.open_session(Box::new(supervisor))?;
        Ok(Reply {
            copy_handles: vec![handle],
            ..Reply::default()
        })
    }

    /// SetRtcScreenSharingAudioEnabled (2400, [S2]): Switchbrew gives the
    /// name and no arguments, so the meaning of the arguments and of the
    /// output is unknown. Lichii and Eglantine give success and 32 zero
    /// words (self_controller.cpp, StubReplyZeroed).
    fn set_rtc_screen_sharing_audio_enabled(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        undocumented(
            context,
            "ISelfController SetRtcScreenSharingAudioEnabled (2400)",
            vec![0; STUB_REPLY_ZEROED_SIZE],
        )
    }

    /// SetOperationModeChangedNotification (11) and
    /// SetPerformanceModeChangedNotification (12): a u8 bool that turns the
    /// OperationModeChanged or PerformanceModeChanged message on or off
    /// (Eden self_controller.cpp and lifecycle_manager.h). Smac does not
    /// change the operation mode or the performance mode, so no such
    /// message comes, and the settings change nothing.
    fn set_mode_changed_notification(
        &mut self,
        _: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        input::<1>(request, "ISelfController mode changed notification")?;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// SetRestartMessageEnabled (14): a u8 bool that turns the Resume
    /// message on or off (Eden self_controller.cpp and lifecycle_manager.h,
    /// SetResumeNotificationEnabled). The application gets Resume after a
    /// suspension; Smac does not suspend it, so the setting changes
    /// nothing.
    fn set_restart_message_enabled(
        &mut self,
        _: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        input::<1>(request, "ISelfController SetRestartMessageEnabled")?;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// SetOutOfFocusSuspendingEnabled (16, [2.0.0+]): a u8 bool that
    /// chooses if the application is suspended out of focus (Eden
    /// lifecycle_manager.cpp, SetOutOfFocusSuspendingEnabled). Smac does
    /// not suspend the application, so it changes nothing.
    fn set_out_of_focus_suspending_enabled(
        &mut self,
        _: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        input::<1>(request, "ISelfController SetOutOfFocusSuspendingEnabled")?;
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// SetFocusHandlingMode (13): three u8 bools. The first turns the
    /// FocusStateChanged message on or off, as in Eden (self_controller.cpp
    /// and lifecycle_manager.h, SetFocusStateChangedNotificationEnabled).
    /// The others choose when the application is suspended. Smac does not
    /// suspend it, so they change nothing.
    fn set_focus_handling_mode(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let [notify, _, _] = input::<3>(request, "ISelfController SetFocusHandlingMode")?;
        let mut state = self.applet.lock();
        state.focus_notification_disabled = notify == 0;
        state.update_message_event(context);
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// GetAccumulatedSuspendedTickChangedEvent (91): a copy handle to the
    /// event that the applet signals when the time that it was suspended
    /// changes (Eden self_controller.cpp; one event for the applet). Smac
    /// does not suspend the application, so the event stays clear.
    fn get_accumulated_suspended_tick_changed_event(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        event_reply(context, &mut self.applet.lock().suspended_tick_changed)
    }
}

impl Service for SelfController {
    const NAME: &'static str = "ISelfController";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 62,
            name: "SetIdleTimeDetectionExtension",
            handler: SelfController::set_idle_time_detection_extension,
        },
        Command {
            id: 63,
            name: "GetIdleTimeDetectionExtension",
            handler: SelfController::idle_time_detection_extension,
        },
        Command {
            id: 11,
            name: "SetOperationModeChangedNotification",
            handler: SelfController::set_mode_changed_notification,
        },
        Command {
            id: 12,
            name: "SetPerformanceModeChangedNotification",
            handler: SelfController::set_mode_changed_notification,
        },
        Command {
            id: 13,
            name: "SetFocusHandlingMode",
            handler: SelfController::set_focus_handling_mode,
        },
        Command {
            id: 14,
            name: "SetRestartMessageEnabled",
            handler: SelfController::set_restart_message_enabled,
        },
        Command {
            id: 16,
            name: "SetOutOfFocusSuspendingEnabled",
            handler: SelfController::set_out_of_focus_suspending_enabled,
        },
        Command {
            id: 91,
            name: "GetAccumulatedSuspendedTickChangedEvent",
            handler: SelfController::get_accumulated_suspended_tick_changed_event,
        },
        Command {
            id: 2000,
            name: "GetGraphicsSupervisor",
            handler: SelfController::get_graphics_supervisor,
        },
        Command {
            id: 2400,
            name: "SetRtcScreenSharingAudioEnabled",
            handler: SelfController::set_rtc_screen_sharing_audio_enabled,
        },
    ];
}

/// IApplicationFunctions.
pub struct ApplicationFunctions {
    applet: Applet,
}

impl Interface for ApplicationFunctions {
    fn new(applet: Applet) -> Self {
        ApplicationFunctions { applet }
    }
}

/// The LanguageCode of American English: the ASCII "en-US" with zeros
/// after it, in a u64 (Switchbrew Settings_services page, LanguageCode).
const LANGUAGE_CODE_EN_US: [u8; 8] = *b"en-US\0\0\0";

impl ApplicationFunctions {
    /// NotifyRunning (40): a bool, true when the application became
    /// running; Eden gives true (am/service/application_functions.cpp).
    fn notify_running(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply {
            data: vec![1],
            ..Reply::with_result(RESULT_SUCCESS)
        })
    }

    /// PopLaunchParameter (1): takes a u32 LaunchParameterKind and gives an
    /// IStorage with the next launch parameter of the kind. Eden gives the
    /// user channel data of the application that launched this one, and
    /// NoDataInChannel when the channel is empty (application_functions.cpp
    /// and applet_manager.cpp). Smac starts the application from the
    /// frontend, so its user channel is empty.
    ///
    /// The channel of the preselected user has one parameter, as Eden gives
    /// it to every application (applet_manager.cpp; its comment says that
    /// the NACP should tell whether the application needs it): the magic
    /// 0xC79497CA, a u32 1 (a user is selected) and the user ID, then zeros
    /// up to 0x88 bytes. Other kinds give an error.
    fn pop_launch_parameter(
        &mut self,
        context: &mut dyn Context,
        request: &Request,
    ) -> Result<Reply, Error> {
        let kind = request
            .bytes::<4>(0)
            .map(u32::from_le_bytes)
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "IApplicationFunctions PopLaunchParameter with {} bytes of input, not 4",
                    request.data.len()
                ))
            })?;
        match kind {
            LAUNCH_PARAMETER_USER_CHANNEL => Ok(Reply::with_result(RESULT_NO_DATA_IN_CHANNEL)),
            LAUNCH_PARAMETER_PRESELECTED_USER => {
                if std::mem::replace(&mut self.applet.lock().preselected_user_popped, true) {
                    return Ok(Reply::with_result(RESULT_NO_DATA_IN_CHANNEL));
                }
                let mut data = vec![0; PRESELECTED_USER_SIZE];
                data[0..4].copy_from_slice(&PRESELECTED_USER_MAGIC.to_le_bytes());
                data[4..8].copy_from_slice(&1_u32.to_le_bytes());
                data[8..24].copy_from_slice(&self.applet.account().user().uid);
                context.output_object(Box::new(Storage::new(data)));
                Ok(Reply::with_result(RESULT_SUCCESS))
            }
            _ => Err(Error::Unimplemented(format!(
                "IApplicationFunctions PopLaunchParameter of the kind {kind}"
            ))),
        }
    }

    /// GetDisplayVersion (23, [3.0.0+]): the DisplayVersion of the NACP, a
    /// NUL-terminated string of 0x10 bytes (Switchbrew
    /// Applet_Manager_services). Eden gives "1.0.0" for an application
    /// without a NACP (application_functions.cpp, GetDisplayVersion); Smac
    /// reads no NACP, so it gives the same.
    fn get_display_version(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let mut data = vec![0; 0x10];
        data[..DEFAULT_DISPLAY_VERSION.len()].copy_from_slice(DEFAULT_DISPLAY_VERSION.as_bytes());
        Ok(Reply {
            data,
            ..Reply::default()
        })
    }

    /// GetDesiredLanguage (21): the LanguageCode (u64) of the language that
    /// the application uses. Eden gives the system language if the NACP of
    /// the application supports it, and allows all languages with no NACP
    /// (application_functions.cpp). Smac reads no NACP and has no language
    /// setting yet: it gives American English, the default system language
    /// of Eden (settings.h, language_index).
    fn get_desired_language(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply {
            data: LANGUAGE_CODE_EN_US.to_vec(),
            ..Reply::default()
        })
    }

    /// Command 320 ([20.0.0+]): Switchbrew gives no name and no arguments.
    /// Lichii and Eglantine give a u16 of 0 and say that the meaning is
    /// unknown (src/core/hle/service/am/service/application_functions.cpp,
    /// Unknown320). Switch 2 programs call it in nn::oe::Initialize.
    fn unknown_320(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        undocumented(context, "IApplicationFunctions 320", vec![0; 2])
    }

    /// Command 321 ([S2][20.0.0+]): Switchbrew gives no name and no
    /// arguments. Lichii and Eglantine give a u8 of 0 and say that the
    /// meaning is unknown (application_functions.cpp, Unknown321).
    fn unknown_321(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        undocumented(context, "IApplicationFunctions 321", vec![0])
    }

    /// Command 210 ([20.0.0+]): Switchbrew gives no name and no arguments.
    /// Lichii and Eglantine give a copy handle to an event of the applet,
    /// which they call GetOperationModeRefreshEvent as a guess, and Lichii
    /// signals it when the operation or performance mode changes
    /// (application_functions.cpp, lifecycle_manager.cpp). Smac does not
    /// change the modes, so the event stays clear.
    fn unknown_210(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        context.warn(
            "IApplicationFunctions 210 has no public documentation of its arguments and output; \
             Smac gives an event that stays clear, as Lichii and Eglantine do"
                .to_string(),
        );
        event_reply(context, &mut self.applet.lock().operation_mode_refresh)
    }

    /// GetGpuErrorDetectedSystemEvent (130, [8.0.0+]): a copy handle to the
    /// event that the applet signals when the GPU finds an error (Eden
    /// application_functions.cpp; one event for the applet). Smac does not
    /// detect GPU errors, so the event stays clear.
    fn get_gpu_error_detected_system_event(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        event_reply(context, &mut self.applet.lock().gpu_error_detected)
    }
}

impl Service for ApplicationFunctions {
    const NAME: &'static str = "IApplicationFunctions";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 1,
            name: "PopLaunchParameter",
            handler: ApplicationFunctions::pop_launch_parameter,
        },
        Command {
            id: 40,
            name: "NotifyRunning",
            handler: ApplicationFunctions::notify_running,
        },
        Command {
            id: 21,
            name: "GetDesiredLanguage",
            handler: ApplicationFunctions::get_desired_language,
        },
        Command {
            id: 23,
            name: "GetDisplayVersion",
            handler: ApplicationFunctions::get_display_version,
        },
        Command {
            id: 130,
            name: "GetGpuErrorDetectedSystemEvent",
            handler: ApplicationFunctions::get_gpu_error_detected_system_event,
        },
        Command {
            id: 210,
            name: "Unknown210",
            handler: ApplicationFunctions::unknown_210,
        },
        Command {
            id: 320,
            name: "Unknown320",
            handler: ApplicationFunctions::unknown_320,
        },
        Command {
            id: 321,
            name: "Unknown321",
            handler: ApplicationFunctions::unknown_321,
        },
    ];
}

/// IGraphicsScalingParametersFunctions ([S2]). Switchbrew names its
/// commands and gives no arguments.
pub struct GraphicsScalingParametersFunctions {
    _applet: Applet,
}

impl Interface for GraphicsScalingParametersFunctions {
    fn new(applet: Applet) -> Self {
        GraphicsScalingParametersFunctions { _applet: applet }
    }
}

impl GraphicsScalingParametersFunctions {
    /// GetGraphicsScalingParameters (10): Lichii and Eglantine give 12
    /// bytes: a u32 scale of 10, then two u32 of 0 whose meaning is
    /// unknown (graphics_scale_controller.h and
    /// graphics_scaling_parameters_functions.h). Lichii's NX2_NOTES.md
    /// (row 15) gives 10, 20 and 30 as the scales that programs take.
    fn get_graphics_scaling_parameters(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        let mut data = 10_u32.to_le_bytes().to_vec();
        data.resize(12, 0);
        undocumented(
            context,
            "IGraphicsScalingParametersFunctions GetGraphicsScalingParameters (10)",
            data,
        )
    }

    /// SetGraphicsScaleChangedNotificationEnabled (1050): Lichii and
    /// Eglantine take a bool, and give success with no output: the scale
    /// never changes, so no message comes.
    fn set_graphics_scale_changed_notification_enabled(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        undocumented(
            context,
            "IGraphicsScalingParametersFunctions SetGraphicsScaleChangedNotificationEnabled (1050)",
            Vec::new(),
        )
    }
}

impl Service for GraphicsScalingParametersFunctions {
    const NAME: &'static str = "IGraphicsScalingParametersFunctions";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 10,
            name: "GetGraphicsScalingParameters",
            handler: GraphicsScalingParametersFunctions::get_graphics_scaling_parameters,
        },
        Command {
            id: 1050,
            name: "SetGraphicsScaleChangedNotificationEnabled",
            handler:
                GraphicsScalingParametersFunctions::set_graphics_scale_changed_notification_enabled,
        },
    ];
}

/// Declares interfaces that have no commands yet: a command to one of them
/// is an error that names it.
macro_rules! interfaces {
    ($($(#[$doc:meta])* $name:ident = $text:literal;)*) => {
        $(
            $(#[$doc])*
            pub struct $name {
                _applet: Applet,
            }

            impl Interface for $name {
                fn new(applet: Applet) -> Self {
                    $name { _applet: applet }
                }
            }

            impl Service for $name {
                const NAME: &'static str = $text;
                const COMMANDS: &'static [Command<Self>] = &[];
            }
        )*
    };
}

interfaces! {
    AudioController = "IAudioController";
    DisplayController = "IDisplayController";
    LibraryAppletCreator = "ILibraryAppletCreator";
    /// [S2]: IsCpuOverclockEnabled and SetCpuOverclockEnabled.
    PerformanceFunctions = "IPerformanceFunctions";
    DebugFunctions = "IDebugFunctions";
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::Session;
    use crate::service::testing::{self, TestContext};

    fn proxy() -> ApplicationProxy {
        ApplicationProxy {
            applet: Applet::default(),
        }
    }

    fn request(command: u32) -> Request {
        Request {
            message_type: 4,
            command,
            ..Request::default()
        }
    }

    #[test]
    fn both_open_commands_give_an_application_proxy() {
        for command in [0, 10] {
            let mut context = TestContext::default();
            let reply = Session::invoke(
                &mut ApplicationProxyService {
                    applet: Applet::default(),
                },
                &mut context,
                &request(command),
            )
            .unwrap();
            assert_eq!(reply.result, RESULT_SUCCESS);
            assert_eq!(context.objects.len(), 1);
            assert_eq!(context.objects[0].service_name(), "IApplicationProxy");
        }
    }

    /// The first message is FocusStateChanged. The event is signaled
    /// while it waits, and clear after it.
    #[test]
    fn the_first_message_is_the_change_of_the_focus_state() {
        let applet = Applet::default();
        let mut context = TestContext::default();
        let mut getter = CommonStateGetter::new(applet.clone());
        let reply = Session::invoke(&mut getter, &mut context, &request(0)).unwrap();
        assert_eq!(reply.copy_handles, [testing::event_handle(EventId(0))]);
        assert_eq!(context.events, [true]);
        let mut other = CommonStateGetter::new(applet);
        let reply = Session::invoke(&mut other, &mut context, &request(1)).unwrap();
        assert_eq!(reply.result, RESULT_SUCCESS);
        assert_eq!(reply.data, 15_u32.to_le_bytes());
        assert_eq!(context.events, [false]);
        let reply = Session::invoke(&mut getter, &mut context, &request(1)).unwrap();
        assert_eq!(reply, Reply::with_result(0x680));
        let reply = Session::invoke(&mut getter, &mut context, &request(9)).unwrap();
        assert_eq!(reply.data, [1]);
    }

    /// A message that waits before the event exists signals the event when
    /// it is created; no message leaves it clear.
    #[test]
    fn a_new_message_event_shows_the_queue() {
        let applet = Applet::default();
        let mut context = TestContext::default();
        let mut getter = CommonStateGetter::new(applet);
        Session::invoke(&mut getter, &mut context, &request(1)).unwrap();
        Session::invoke(&mut getter, &mut context, &request(0)).unwrap();
        assert_eq!(context.events, [false]);
    }

    /// SetFocusHandlingMode with notify false holds back FocusStateChanged
    /// and clears the event; notify true gives it again.
    #[test]
    fn the_focus_handling_mode_turns_the_focus_message_off_and_on() {
        let applet = Applet::default();
        let mut context = TestContext::default();
        let mut getter = CommonStateGetter::new(applet.clone());
        let mut controller = SelfController::new(applet);
        Session::invoke(&mut getter, &mut context, &request(0)).unwrap();
        let mode = |notify: u8| Request {
            data: vec![notify, 0, 1],
            ..request(13)
        };
        let reply = Session::invoke(&mut controller, &mut context, &mode(0)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(context.events, [false]);
        let reply = Session::invoke(&mut getter, &mut context, &request(1)).unwrap();
        assert_eq!(reply.result, 0x680);
        Session::invoke(&mut controller, &mut context, &mode(1)).unwrap();
        assert_eq!(context.events, [true]);
        let reply = Session::invoke(&mut getter, &mut context, &request(1)).unwrap();
        assert_eq!(reply.data, 15_u32.to_le_bytes());
        let error = Session::invoke(&mut controller, &mut context, &request(13)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported: ISelfController SetFocusHandlingMode with 0 bytes of input, not 3"
        );
    }

    /// The idle time detection extension is disabled until the
    /// application sets it, and stays as it set it.
    #[test]
    fn the_idle_time_detection_extension_is_kept() {
        let mut controller = SelfController::new(Applet::default());
        let mut context = TestContext::default();
        let reply = Session::invoke(&mut controller, &mut context, &request(63)).unwrap();
        assert_eq!(reply.data, 0u32.to_le_bytes());
        for (extension, accepted) in [(1u32, true), (3, false)] {
            let set = Request {
                data: extension.to_le_bytes().to_vec(),
                ..request(62)
            };
            let reply = Session::invoke(&mut controller, &mut context, &set);
            assert_eq!(reply.is_ok(), accepted);
        }
        let reply = Session::invoke(&mut controller, &mut context, &request(63)).unwrap();
        assert_eq!(reply.data, 1u32.to_le_bytes());
    }

    #[test]
    fn notification_and_suspension_settings_take_a_bool() {
        let mut controller = SelfController::new(Applet::default());
        for command in [11, 12, 14, 16] {
            let enable = Request {
                data: vec![1],
                ..request(command)
            };
            let reply =
                Session::invoke(&mut controller, &mut TestContext::default(), &enable).unwrap();
            assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
            let empty = request(command);
            assert!(Session::invoke(&mut controller, &mut TestContext::default(), &empty).is_err());
        }
    }

    /// The console is docked by default, and handheld after
    /// set_docked(false).
    #[test]
    fn the_modes_follow_the_docked_setting() {
        let applet = Applet::default();
        let mut getter = CommonStateGetter::new(applet.clone());
        let mut modes = || {
            let operation = Session::invoke(&mut getter, &mut TestContext::default(), &request(5));
            let performance =
                Session::invoke(&mut getter, &mut TestContext::default(), &request(6));
            (operation.unwrap().data, performance.unwrap().data)
        };
        assert_eq!(modes(), (vec![1], 1_u32.to_le_bytes().to_vec()));
        applet.set_docked(false);
        assert_eq!(modes(), (vec![0], 0_u32.to_le_bytes().to_vec()));
    }

    #[test]
    fn the_cpu_boost_mode_takes_a_u32() {
        let mut getter = CommonStateGetter::new(Applet::default());
        let fast_load = Request {
            data: 1_u32.to_le_bytes().to_vec(),
            ..request(66)
        };
        let reply = Session::invoke(&mut getter, &mut TestContext::default(), &fast_load).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        let error = Session::invoke(&mut getter, &mut TestContext::default(), &request(66));
        assert!(error.is_err());
    }

    #[test]
    fn exit_to_library_applet_at_the_next_program_succeeds() {
        let reply = Session::invoke(
            &mut CommonStateGetter::new(Applet::default()),
            &mut TestContext::default(),
            &request(900),
        )
        .unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
    }

    /// The interfaces of one applet give one event.
    #[test]
    fn the_suspended_tick_event_belongs_to_the_applet() {
        let applet = Applet::default();
        let mut context = TestContext::default();
        let mut handles = Vec::new();
        for _ in 0..2 {
            let mut controller = SelfController::new(applet.clone());
            let reply = Session::invoke(&mut controller, &mut context, &request(91)).unwrap();
            assert_eq!(reply.result, RESULT_SUCCESS);
            handles.extend(reply.copy_handles);
        }
        // One event, not signaled.
        assert_eq!(context.events, [false]);
        let handle = testing::event_handle(EventId(0));
        assert_eq!(handles, [handle, handle]);
    }

    /// Each event of the applet is its own event.
    #[test]
    fn the_gpu_error_event_is_another_event_of_the_applet() {
        let applet = Applet::default();
        let mut context = TestContext::default();
        let mut controller = SelfController::new(applet.clone());
        Session::invoke(&mut controller, &mut context, &request(91)).unwrap();
        let mut functions = ApplicationFunctions::new(applet);
        for _ in 0..2 {
            let reply = Session::invoke(&mut functions, &mut context, &request(130)).unwrap();
            assert_eq!(reply.copy_handles, [testing::event_handle(EventId(1))]);
        }
        assert_eq!(context.events, [false, false]);
    }

    /// The undocumented commands 320 and 321 give the values of Lichii and
    /// Eglantine, and each call writes a warning.
    #[test]
    fn undocumented_application_functions_warn() {
        let mut context = TestContext::default();
        let mut functions = ApplicationFunctions::new(Applet::default());
        let reply = Session::invoke(&mut functions, &mut context, &request(320)).unwrap();
        assert_eq!((reply.result, reply.data), (RESULT_SUCCESS, vec![0, 0]));
        let reply = Session::invoke(&mut functions, &mut context, &request(321)).unwrap();
        assert_eq!((reply.result, reply.data), (RESULT_SUCCESS, vec![0]));
        assert_eq!(
            context.warnings,
            [
                "IApplicationFunctions 320 has no public documentation of its arguments and \
                 output; Smac gives 2 zero bytes, as Lichii and Eglantine do",
                "IApplicationFunctions 321 has no public documentation of its arguments and \
                 output; Smac gives 1 zero byte, as Lichii and Eglantine do",
            ]
        );
    }

    #[test]
    fn rtc_screen_sharing_audio_gives_the_zero_reply_of_lichii() {
        let mut context = TestContext::default();
        let mut controller = SelfController::new(Applet::default());
        let reply = Session::invoke(&mut controller, &mut context, &request(2400)).unwrap();
        assert_eq!(reply.result, RESULT_SUCCESS);
        assert_eq!(reply.data, [0; 128]);
        assert_eq!(
            context.warnings,
            [
                "ISelfController SetRtcScreenSharingAudioEnabled (2400) has no public documentation \
                 of its arguments and output; Smac gives 128 zero bytes, as Lichii and Eglantine do"
            ]
        );
    }

    #[test]
    fn the_graphics_scale_is_10_as_in_lichii() {
        let mut context = TestContext::default();
        let mut functions = GraphicsScalingParametersFunctions::new(Applet::default());
        let reply = Session::invoke(&mut functions, &mut context, &request(10)).unwrap();
        assert_eq!(reply.result, RESULT_SUCCESS);
        assert_eq!(reply.data, [10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let reply = Session::invoke(&mut functions, &mut context, &request(1050)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(context.warnings.len(), 2);
        assert!(context.warnings[1].ends_with("Smac gives no output, as Lichii and Eglantine do"));
    }

    /// The user channel is empty, and other kinds give an error.
    #[test]
    fn the_user_channel_has_no_launch_parameter() {
        let mut functions = ApplicationFunctions::new(Applet::default());
        let mut context = TestContext::default();
        let pop = |kind: u32| Request {
            data: kind.to_le_bytes().to_vec(),
            ..request(1)
        };
        let reply = Session::invoke(&mut functions, &mut context, &pop(1)).unwrap();
        assert_eq!(reply, Reply::with_result(0x480));
        let error = Session::invoke(&mut functions, &mut context, &pop(3)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unimplemented IApplicationFunctions PopLaunchParameter of the kind 3"
        );
        // The preselected user, once.
        let reply = Session::invoke(&mut functions, &mut context, &pop(2)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        let mut storage = context.objects.pop().unwrap();
        assert_eq!(storage.service_name(), "IStorage");
        let reply = Session::invoke(&mut functions, &mut context, &pop(2)).unwrap();
        assert_eq!(reply, Reply::with_result(0x480));
        // Its accessor gives the size and the data.
        storage.invoke(&mut context, &request(0)).unwrap();
        let mut accessor = context.objects.pop().unwrap();
        let reply = accessor.invoke(&mut context, &request(0)).unwrap();
        assert_eq!(reply.data, 0x88_u64.to_le_bytes());
        context.regions.push((0x1000, vec![0xee; 0x18]));
        let read = |offset: i64, size: u64| Request {
            data: offset.to_le_bytes().to_vec(),
            receives: vec![crate::ipc::Buffer {
                address: 0x1000,
                size,
            }],
            ..request(11)
        };
        let reply = accessor.invoke(&mut context, &read(0, 0x18)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        let bytes = &context.regions[0].1;
        assert_eq!(bytes[0..8], [0xca, 0x97, 0x94, 0xc7, 1, 0, 0, 0]);
        assert_eq!(bytes[8..24], crate::account::User::default().uid);
        for (offset, size) in [(0x80, 0x10), (-1, 1)] {
            let reply = accessor.invoke(&mut context, &read(offset, size)).unwrap();
            assert_eq!(reply, Reply::with_result(503 << 9 | 128));
        }
    }

    #[test]
    fn the_desired_language_is_american_english() {
        let mut functions = ApplicationFunctions::new(Applet::default());
        let reply =
            Session::invoke(&mut functions, &mut TestContext::default(), &request(21)).unwrap();
        assert_eq!(reply.result, RESULT_SUCCESS);
        assert_eq!(reply.data, b"en-US\0\0\0");
    }

    /// NotifyRunning gives true, as Eden gives it.
    #[test]
    fn notify_running_gives_true() {
        let mut functions = ApplicationFunctions::new(Applet::default());
        let reply =
            Session::invoke(&mut functions, &mut TestContext::default(), &request(40)).unwrap();
        assert_eq!(reply.result, RESULT_SUCCESS);
        assert_eq!(reply.data, [1]);
    }

    /// Without a NACP, the display version is "1.0.0", as in Eden.
    #[test]
    fn the_display_version_is_1_0_0() {
        let mut functions = ApplicationFunctions::new(Applet::default());
        let reply =
            Session::invoke(&mut functions, &mut TestContext::default(), &request(23)).unwrap();
        assert_eq!(reply.result, RESULT_SUCCESS);
        assert_eq!(reply.data, b"1.0.0\0\0\0\0\0\0\0\0\0\0\0");
    }

    #[test]
    fn command_210_gives_an_event_of_the_applet_with_a_warning() {
        let applet = Applet::default();
        let mut context = TestContext::default();
        for _ in 0..2 {
            let mut functions = ApplicationFunctions::new(applet.clone());
            let reply = Session::invoke(&mut functions, &mut context, &request(210)).unwrap();
            assert_eq!(reply.copy_handles, [testing::event_handle(EventId(0))]);
        }
        assert_eq!(context.events, [false]);
        assert_eq!(context.warnings.len(), 2);
    }

    /// The graphics supervisor is a TIPC session whose handle goes in the
    /// copy handles.
    #[test]
    fn the_graphics_supervisor_is_a_tipc_session() {
        let mut context = TestContext::default();
        let mut controller = SelfController::new(Applet::default());
        let reply = Session::invoke(&mut controller, &mut context, &request(2000)).unwrap();
        assert_eq!(reply.result, RESULT_SUCCESS);
        assert_eq!(reply.copy_handles, [testing::session_handle(0)]);
        assert_eq!(context.objects[0].service_name(), "GraphicsSupervisor");
        let tipc = Request {
            message_type: 16,
            command: 0,
            ..Request::default()
        };
        let error = context.objects[0]
            .invoke(&mut TestContext::default(), &tipc)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "unimplemented GraphicsSupervisor command 0"
        );
    }

    #[test]
    fn the_applet_resource_user_id_is_the_process_id() {
        let reply = Session::invoke(
            &mut WindowController::new(Applet::default()),
            &mut TestContext::default(),
            &request(1),
        )
        .unwrap();
        assert_eq!(reply.result, RESULT_SUCCESS);
        assert_eq!(reply.data, 0x51_u64.to_le_bytes());
    }

    #[test]
    fn the_application_acquires_the_foreground() {
        let reply = Session::invoke(
            &mut WindowController::new(Applet::default()),
            &mut TestContext::default(),
            &request(10),
        )
        .unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
    }

    #[test]
    fn the_proxy_gives_the_interfaces_of_the_switchbrew_page() {
        let names = [
            (0, "ICommonStateGetter"),
            (1, "ISelfController"),
            (2, "IWindowController"),
            (3, "IAudioController"),
            (4, "IDisplayController"),
            (11, "ILibraryAppletCreator"),
            (20, "IApplicationFunctions"),
            (40, "IPerformanceFunctions"),
            (60, "IGraphicsScalingParametersFunctions"),
            (1000, "IDebugFunctions"),
        ];
        for (command, name) in names {
            let mut context = TestContext::default();
            Session::invoke(&mut proxy(), &mut context, &request(command)).unwrap();
            assert_eq!(context.objects[0].service_name(), name);
        }
        let error =
            Session::invoke(&mut proxy(), &mut TestContext::default(), &request(10)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unimplemented IApplicationProxy command 10"
        );
    }
}
