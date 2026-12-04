// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The play report services, "prepo:a", "prepo:a2", "prepo:m", "prepo:s"
//! and "prepo:u" (IPrepoService on the Switchbrew BCAT_services page, which
//! lists prepo). Eden gives the five the same commands, and so does Smac
//! (src/core/hle/service/prepo/prepo.cpp). Smac sends no reports and keeps
//! none: it drops each report.

use crate::event::EventId;
use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::kernel::RESULT_SUCCESS;
use crate::service::{Command, Context, Service, undocumented_from};

/// The sources of the commands without public documentation.
const LICHII: &str = "Lichii (src/core/hle/service/prepo/prepo.cpp)";

/// The names of the services: `PlayReport<N>` is `NAMES[N]`.
pub const NAMES: [&str; 5] = ["prepo:a", "prepo:a2", "prepo:m", "prepo:s", "prepo:u"];

/// One of the services of `NAMES` (IPrepoService).
#[derive(Default)]
pub struct PlayReport<const N: usize>;

impl<const N: usize> PlayReport<N> {
    /// The SaveReport and SaveReportWithUser commands (10100 to 10107):
    /// take a report in a send buffer and its event ID in a pointer buffer,
    /// with the PID and, for the "WithUser" ones, a user ID (Eden
    /// prepo.cpp). Success without output; Smac drops the report.
    fn save_report(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// RequestImmediateTransmission (10200): success without output, as
    /// Eden gives it.
    fn request_immediate_transmission(
        &mut self,
        _: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        Ok(Reply::with_result(RESULT_SUCCESS))
    }

    /// Command 10500, which has no public documentation: Lichii gives an
    /// IAsyncContext whose event is signaled and whose task is done (see
    /// `AsyncContext`).
    fn command_10500(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let event = context.create_event();
        context.signal_event(event);
        context.output_object(Box::new(AsyncContext { event }));
        undocumented_from(context, &format!("{} 10500", NAMES[N]), Vec::new(), LICHII)
    }

    /// GetTransmissionStatus (10300): an s32 status of 0, as Eden gives it.
    fn transmission_status(&mut self, _: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        Ok(Reply {
            data: 0i32.to_le_bytes().to_vec(),
            ..Reply::with_result(RESULT_SUCCESS)
        })
    }
}

/// A SaveReport command of `id` and `name`.
const fn save<const N: usize>(id: u32, name: &'static str) -> Command<PlayReport<N>> {
    Command {
        id,
        name,
        handler: PlayReport::<N>::save_report,
    }
}

impl<const N: usize> Service for PlayReport<N> {
    const NAME: &'static str = NAMES[N];
    const COMMANDS: &'static [Command<Self>] = &[
        save(10100, "SaveReportOld"),
        save(10101, "SaveReportWithUserOld"),
        save(10102, "SaveReportOld2"),
        save(10103, "SaveReportWithUserOld2"),
        save(10104, "SaveReportOld3"),
        save(10105, "SaveReportWithUserOld3"),
        save(10106, "SaveReport"),
        save(10107, "SaveReportWithUser"),
        Command {
            id: 10200,
            name: "RequestImmediateTransmission",
            handler: Self::request_immediate_transmission,
        },
        Command {
            id: 10300,
            name: "GetTransmissionStatus",
            handler: Self::transmission_status,
        },
        Command {
            id: 10500,
            name: "Unknown10500",
            handler: Self::command_10500,
        },
    ];
}

/// The IAsyncContext of prepo command 10500, which has no public
/// documentation. Lichii's (prepo.cpp) has a completion event that is
/// signaled from the start, and its task is always done: 0 GetSystemEvent
/// gives the event, 1 Cancel does nothing, and 2 and 3 give a done flag of
/// 1 (Lichii does not know which of the two is HasDone).
pub struct AsyncContext {
    event: EventId,
}

impl AsyncContext {
    fn system_event(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        let handle = context.event_handle(self.event)?;
        let reply = undocumented_from(context, "prepo IAsyncContext 0", Vec::new(), LICHII)?;
        Ok(Reply {
            copy_handles: vec![handle],
            ..reply
        })
    }

    fn cancel(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        undocumented_from(context, "prepo IAsyncContext 1", Vec::new(), LICHII)
    }

    fn done(&mut self, context: &mut dyn Context, _: &Request) -> Result<Reply, Error> {
        undocumented_from(
            context,
            "prepo IAsyncContext 2 or 3",
            1u32.to_le_bytes().to_vec(),
            LICHII,
        )
    }
}

impl Service for AsyncContext {
    const NAME: &'static str = "prepo IAsyncContext";
    const COMMANDS: &'static [Command<Self>] = &[
        Command {
            id: 0,
            name: "GetSystemEvent",
            handler: Self::system_event,
        },
        Command {
            id: 1,
            name: "Cancel",
            handler: Self::cancel,
        },
        Command {
            id: 2,
            name: "Unknown2",
            handler: Self::done,
        },
        Command {
            id: 3,
            name: "Unknown3",
            handler: Self::done,
        },
    ];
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
            data: vec![0; 8],
            ..Request::default()
        }
    }

    /// Each SaveReport command and RequestImmediateTransmission succeed
    /// without output, and GetTransmissionStatus gives 0, on each service.
    #[test]
    fn reports_are_dropped() {
        let mut context = TestContext::default();
        let services: [&mut dyn Session; 5] = [
            &mut PlayReport::<0>,
            &mut PlayReport::<1>,
            &mut PlayReport::<2>,
            &mut PlayReport::<3>,
            &mut PlayReport::<4>,
        ];
        for service in services {
            for command in (10100..=10107).chain([10200]) {
                let reply = service.invoke(&mut context, &request(command)).unwrap();
                assert_eq!(reply, Reply::with_result(RESULT_SUCCESS), "{command}");
            }
            let reply = service.invoke(&mut context, &request(10300)).unwrap();
            assert_eq!(reply.data, 0i32.to_le_bytes());
        }
    }

    /// Command 10500 gives an IAsyncContext with a warning. Its event is
    /// signaled, and its task is done, as Lichii answers.
    #[test]
    fn command_10500_gives_a_context_that_is_done() {
        let mut context = TestContext::default();
        let reply = PlayReport::<4>
            .invoke(&mut context, &request(10500))
            .unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(context.events, [true]);
        let mut async_context = context.objects.remove(0);
        let reply = async_context.invoke(&mut context, &request(0)).unwrap();
        assert_eq!(reply.copy_handles.len(), 1);
        for command in [2, 3] {
            let reply = async_context
                .invoke(&mut context, &request(command))
                .unwrap();
            assert_eq!(reply.data, 1u32.to_le_bytes());
        }
        let reply = async_context.invoke(&mut context, &request(1)).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(context.warnings.len(), 5);
        assert!(
            context
                .warnings
                .iter()
                .all(|warning| warning.contains("Lichii"))
        );
    }
}
