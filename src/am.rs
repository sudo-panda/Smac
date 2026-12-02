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

use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::kernel::RESULT_SUCCESS;
use crate::service::{Command, Context, Service};

/// appletOE (IApplicationProxyService).
#[derive(Default)]
pub struct ApplicationProxyService;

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
        context.output_object(Box::new(ApplicationProxy));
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
pub struct ApplicationProxy;

/// A command of `S` that gives a new `T`.
fn give<T: Service + Default, S>(
    _: &mut S,
    context: &mut dyn Context,
    _: &Request,
) -> Result<Reply, Error> {
    context.output_object(Box::new(T::default()));
    Ok(Reply::with_result(RESULT_SUCCESS))
}

impl Service for ApplicationProxy {
    const NAME: &'static str = "IApplicationProxy";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "GetCommonStateGetter",
            handler: give::<CommonStateGetter, Self>,
        },
        Command {
            id: 1,
            name: "GetSelfController",
            handler: give::<SelfController, Self>,
        },
        Command {
            id: 2,
            name: "GetWindowController",
            handler: give::<WindowController, Self>,
        },
        Command {
            id: 3,
            name: "GetAudioController",
            handler: give::<AudioController, Self>,
        },
        Command {
            id: 4,
            name: "GetDisplayController",
            handler: give::<DisplayController, Self>,
        },
        Command {
            id: 11,
            name: "GetLibraryAppletCreator",
            handler: give::<LibraryAppletCreator, Self>,
        },
        Command {
            id: 20,
            name: "GetApplicationFunctions",
            handler: give::<ApplicationFunctions, Self>,
        },
        Command {
            id: 40,
            name: "GetPerformanceFunctions",
            handler: give::<PerformanceFunctions, Self>,
        },
        Command {
            id: 60,
            name: "GetGraphicsScalingParametersFunctions",
            handler: give::<GraphicsScalingParametersFunctions, Self>,
        },
        Command {
            id: 1000,
            name: "GetDebugFunctions",
            handler: give::<DebugFunctions, Self>,
        },
    ];
}

/// Declares interfaces that have no commands yet: a command to one of them
/// is an error that names it.
macro_rules! interfaces {
    ($($(#[$doc:meta])* $name:ident = $text:literal;)*) => {
        $(
            $(#[$doc])*
            #[derive(Default)]
            pub struct $name;

            impl Service for $name {
                const NAME: &'static str = $text;
                const COMMANDS: &'static [Command<Self>] = &[];
            }
        )*
    };
}

interfaces! {
    CommonStateGetter = "ICommonStateGetter";
    SelfController = "ISelfController";
    WindowController = "IWindowController";
    AudioController = "IAudioController";
    DisplayController = "IDisplayController";
    LibraryAppletCreator = "ILibraryAppletCreator";
    ApplicationFunctions = "IApplicationFunctions";
    /// [S2]: IsCpuOverclockEnabled and SetCpuOverclockEnabled.
    PerformanceFunctions = "IPerformanceFunctions";
    /// [S2]: GetGraphicsScalingParameters and debug commands.
    GraphicsScalingParametersFunctions = "IGraphicsScalingParametersFunctions";
    DebugFunctions = "IDebugFunctions";
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::Session;
    use crate::service::testing::TestContext;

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
                &mut ApplicationProxyService,
                &mut context,
                &request(command),
            )
            .unwrap();
            assert_eq!(reply.result, RESULT_SUCCESS);
            assert_eq!(context.objects.len(), 1);
            assert_eq!(context.objects[0].service_name(), "IApplicationProxy");
        }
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
            Session::invoke(&mut ApplicationProxy, &mut context, &request(command)).unwrap();
            assert_eq!(context.objects[0].service_name(), name);
        }
        let error = Session::invoke(
            &mut ApplicationProxy,
            &mut TestContext::default(),
            &request(10),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "unimplemented IApplicationProxy command 10"
        );
    }
}
