// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use super::{Error, Exit, Reg, SysReg, Vcpu};
use crate::syndrome::{Syndrome, SystemRegisterAccess};
use crate::vectors;

/// What the run loop does after a host call or a supervisor call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Continue,
    Stop,
}

/// Handles the host calls (`hvc #immediate`) and the supervisor calls from
/// EL0 (`svc #number`) of a guest.
pub trait HostCallHandler {
    /// Handles one host call. PC already points to the instruction after the
    /// HVC. A handler that does not know `immediate` returns
    /// [`Error::UnimplementedHostCall`].
    fn host_call(&mut self, vcpu: &mut Vcpu<'_>, immediate: u16) -> Result<Control, Error>;

    /// Handles `svc #number` from EL0. The arguments and the results are in
    /// the guest registers. With [`Control::Continue`], the guest continues
    /// at the instruction after the svc. A handler that does not implement
    /// the SVC returns [`Error::UnimplementedSvc`], as this default does.
    fn supervisor_call(&mut self, vcpu: &mut Vcpu<'_>, number: u16) -> Result<Control, Error> {
        let _ = vcpu;
        Err(Error::UnimplementedSvc { number })
    }

    /// Handles an MSR or MRS from EL0 that trapped to EL1 (EC 0x18).
    /// ELR_EL1 points to the instruction, so a handler that emulates it
    /// moves ELR_EL1 past it. `None` means that the handler does not
    /// handle the access: the run ends with a guest exception, as this
    /// default does.
    fn system_register_trap(
        &mut self,
        vcpu: &mut Vcpu<'_>,
        access: SystemRegisterAccess,
    ) -> Result<Option<Control>, Error> {
        let _ = (vcpu, access);
        Ok(None)
    }

    /// The places of the guest at an exception that ends the run, for
    /// [`Error::GuestException`]. The default names none.
    fn exception_places(&mut self, vcpu: &Vcpu<'_>) -> Result<Vec<String>, Error> {
        let _ = vcpu;
        Ok(Vec::new())
    }

    /// Handles a stop of the vCPU with `Canceler::cancel`. The default is
    /// an error, `Error::UnexpectedExit` with `Exit::Canceled`.
    fn canceled(&mut self, vcpu: &mut Vcpu<'_>) -> Result<Control, Error> {
        Err(Error::UnexpectedExit {
            exit: Exit::Canceled,
            pc: vcpu.reg(Reg::PC)?,
        })
    }
}

/// Runs the vCPU until a host call or a supervisor call returns
/// [`Control::Stop`]. Each HVC exit goes to `handler`, except an HVC from
/// the vector table (see `crate::vectors`). From there, an SVC or a trapped
/// MSR or MRS from EL0 goes to `handler`, and any other exception is an
/// [`Error::GuestException`]. A stop with `Canceler::cancel` goes to
/// `handler.canceled`.
/// Any other exit is an error.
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
                        let syndrome = vcpu.sys_reg(SysReg::ESR_EL1)?;
                        let svc = Syndrome(syndrome).svc_immediate();
                        let access = Syndrome(syndrome).system_register_access();
                        if entry == vectors::LOWER_EL_AARCH64_SYNCHRONOUS {
                            // The vector entry continues with eret.
                            let control = if let Some(number) = svc {
                                Some(handler.supervisor_call(vcpu, number)?)
                            } else if let Some(access) = access {
                                handler.system_register_trap(vcpu, access)?
                            } else {
                                None
                            };
                            match control {
                                Some(Control::Stop) => return Ok(()),
                                Some(Control::Continue) => continue,
                                None => {}
                            }
                        }
                        return Err(Error::GuestException {
                            entry,
                            syndrome,
                            address: vcpu.sys_reg(SysReg::FAR_EL1)?,
                            pc: vcpu.sys_reg(SysReg::ELR_EL1)?,
                            places: handler.exception_places(vcpu)?,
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
            Exit::Canceled => {
                if handler.canceled(vcpu)? == Control::Stop {
                    return Ok(());
                }
            }
            exit => {
                return Err(Error::UnexpectedExit {
                    exit,
                    pc: vcpu.reg(Reg::PC)?,
                });
            }
        }
    }
}
