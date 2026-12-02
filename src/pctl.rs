// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The parental control services, "pctl", "pctl:a", "pctl:r" and "pctl:s"
//! (IParentalControlServiceFactory on the Switchbrew
//! Parental_Control_services page). They have the same commands, with other
//! capabilities in Eden (pctl.cpp); Smac gives all of them the same
//! answers.

use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::kernel::RESULT_SUCCESS;
use crate::service::{Command, Context, Service};

/// The names of the services: `ParentalControlServiceFactory<N>` is
/// `NAMES[N]`.
pub const NAMES: [&str; 4] = ["pctl", "pctl:a", "pctl:r", "pctl:s"];

/// One of the services of `NAMES` (IParentalControlServiceFactory).
#[derive(Default)]
pub struct ParentalControlServiceFactory<const N: usize>;

impl<const N: usize> ParentalControlServiceFactory<N> {
    /// CreateService (0) and CreateServiceWithoutInitialize (1): take the
    /// process ID of the client, and give an IParentalControlService, as
    /// in Eden (parental_control_service_factory.cpp).
    fn create_service(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        context.output_object(Box::new(ParentalControlService));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl<const N: usize> Service for ParentalControlServiceFactory<N> {
    const NAME: &'static str = NAMES[N];
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "CreateService",
            handler: Self::create_service,
        },
        Command {
            id: 1,
            name: "CreateServiceWithoutInitialize",
            handler: Self::create_service,
        },
    ];
}

/// IParentalControlService. Smac has no parental control settings: no
/// restriction applies.
pub struct ParentalControlService;

impl ParentalControlService {
    /// Initialize (1): no input or output. Eden reads the age rating of the
    /// application from its NACP for later commands
    /// (parental_control_service.cpp). With no restriction, Smac needs
    /// nothing from it.
    fn initialize(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for ParentalControlService {
    const NAME: &'static str = "IParentalControlService";
    const COMMANDS: &'static [Command<Self>] = &[Command {
        id: 1,
        name: "Initialize",
        handler: ParentalControlService::initialize,
    }];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::Session;
    use crate::service::testing::TestContext;

    #[test]
    fn both_create_commands_give_a_parental_control_service() {
        for command in [0, 1] {
            let mut context = TestContext::default();
            let request = Request {
                message_type: 4,
                command,
                ..Request::default()
            };
            let mut user = ParentalControlServiceFactory::<0>;
            let reply = Session::invoke(&mut user, &mut context, &request).unwrap();
            assert_eq!(reply.result, RESULT_SUCCESS);
            let mut system = ParentalControlServiceFactory::<3>;
            Session::invoke(&mut system, &mut context, &request).unwrap();
            for object in &context.objects {
                assert_eq!(object.service_name(), "IParentalControlService");
            }
            assert_eq!(user.service_name(), "pctl");
            assert_eq!(system.service_name(), "pctl:s");
        }
    }

    #[test]
    fn initialize_succeeds() {
        let request = Request {
            message_type: 4,
            command: 1,
            ..Request::default()
        };
        let reply = Session::invoke(
            &mut ParentalControlService,
            &mut TestContext::default(),
            &request,
        )
        .unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
    }
}
