// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The audio services: "aud:u", the entry of Switch 2 programs to the
//! audio interfaces (nn::audio::IUserClientSession, "(S2) aud:u" on the
//! Switchbrew Audio_services page), and the audio renderer manager that it
//! gives (IAudioRendererManager, the interface of audren:u).

use crate::hv::Error;
use crate::ipc::{Reply, Request};
use crate::kernel::RESULT_SUCCESS;
use crate::service::{Command, Context, Service};

/// aud:u (nn::audio::IUserClientSession).
#[derive(Default)]
pub struct UserClientSession;

impl UserClientSession {
    /// Cmd2: no input, gives an IAudioRendererManager (Switchbrew
    /// Audio_services).
    fn audio_renderer_manager(
        &mut self,
        context: &mut dyn Context,
        _: &Request,
    ) -> Result<Reply, Error> {
        context.output_object(Box::new(AudioRendererManager));
        Ok(Reply::with_result(RESULT_SUCCESS))
    }
}

impl Service for UserClientSession {
    const NAME: &'static str = "aud:u";
    const COMMANDS: &'static [Command<Self>] = &[Command {
        id: 2,
        name: "Cmd2 (gives IAudioRendererManager)",
        handler: UserClientSession::audio_renderer_manager,
    }];
}

/// IAudioRendererManager (nn::audio::detail::IAudioRendererManager,
/// audren:u on the Switchbrew Audio_services page).
pub struct AudioRendererManager;

impl Service for AudioRendererManager {
    const NAME: &'static str = "IAudioRendererManager";
    const COMMANDS: &'static [Command<Self>] = &[];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::Session;
    use crate::service::testing::TestContext;

    #[test]
    fn aud_u_gives_the_audio_renderer_manager() {
        let mut context = TestContext::default();
        let request = Request {
            message_type: 4,
            command: 2,
            ..Request::default()
        };
        let reply = Session::invoke(&mut UserClientSession, &mut context, &request).unwrap();
        assert_eq!(reply, Reply::with_result(RESULT_SUCCESS));
        assert_eq!(context.objects[0].service_name(), "IAudioRendererManager");
    }
}
