// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use super::{Error, Exit, Reg, SysReg, Vcpu};
use crate::vectors;

/// What the run loop does after a host call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Continue,
    Stop,
}

/// Handles the host calls (`hvc #immediate`) of a guest.
pub trait HostCallHandler {
    /// Handles one host call. PC already points to the instruction after the
    /// HVC. A handler that does not know `immediate` returns
    /// [`Error::UnimplementedHostCall`].
    fn host_call(&mut self, vcpu: &mut Vcpu<'_>, immediate: u16) -> Result<Control, Error>;
}

/// Runs the vCPU until a host call returns [`Control::Stop`]. Each HVC exit
/// goes to `handler`, except an HVC from the vector table (see
/// `crate::vectors`): that is an [`Error::GuestException`]. Any other exit is
/// an error.
pub fn run_until_stop(
    vcpu: &mut Vcpu<'_>,
    handler: &mut impl HostCallHandler,
) -> Result<(), Error> {
    loop {
        match vcpu.run()? {
            Exit::Exception {
                syndrome,
                virtual_address,
                physical_address,
            } => match syndrome.hvc_immediate() {
                Some(immediate) => {
                    if let Some(entry) = vectors::entry(immediate) {
                        return Err(Error::GuestException {
                            entry,
                            syndrome: vcpu.sys_reg(SysReg::ESR_EL1)?,
                            address: vcpu.sys_reg(SysReg::FAR_EL1)?,
                            pc: vcpu.sys_reg(SysReg::ELR_EL1)?,
                        });
                    }
                    if handler.host_call(vcpu, immediate)? == Control::Stop {
                        return Ok(());
                    }
                }
                None => {
                    return Err(Error::Exception {
                        class: syndrome.exception_class(),
                        syndrome: syndrome.0,
                        pc: vcpu.reg(Reg::PC)?,
                        virtual_address,
                        physical_address,
                    });
                }
            },
            exit => {
                return Err(Error::UnexpectedExit {
                    exit,
                    pc: vcpu.reg(Reg::PC)?,
                });
            }
        }
    }
}
