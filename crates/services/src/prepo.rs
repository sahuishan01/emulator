//! Original `prepo:u` (play reports): statistics about play that a game hands
//! to the console, which uploads them if its owner agreed.
//!
//! This console never uploads anything. A report is checked for the parts
//! that every save command has and then **dropped**: it is neither stored,
//! logged nor sent, and nothing about its contents is judged.
//!
//! Command names are public, exact layouts are not. What is known is a short
//! terminated event name, the report itself and the program, and for the
//! variants with a user a user id that is not zero. Anything else fails.

use emulator_ipc::Request;
use emulator_kernel::service::{Service, ServiceContext, ServiceError, ServiceReply};
use emulator_memory::MemoryView;

use crate::{csrng::host_random, payload};

const MAX_EVENT: usize = 0x20;
/// Far above what fits into one report.
const MAX_REPORT: usize = 0x10000;
/// Longest set of plain arguments accepted.
const MAX_ARGUMENTS: usize = 64;

#[derive(Clone, Debug, Default)]
pub struct PlayReportService;

/// The parts of one report, in whichever kind of descriptor they came.
fn inputs(
    request: &Request,
    context: &ServiceContext<'_>,
) -> Result<(MemoryView, Option<MemoryView>), ServiceError> {
    let mut views = Vec::new();
    for i in 0..request.pointer_send.len() {
        views.extend(context.pointer_send(i)?.filter(|v| !v.is_empty()));
    }
    for i in 0..request.send_buffers.len() {
        // An unused half of a pair is empty.
        views.extend(context.send_buffer(i).ok().filter(|v| !v.is_empty()));
    }
    let mut views = views.into_iter();
    match (views.next(), views.next(), views.next()) {
        (Some(event), report, None) => Ok((event, report)),
        _ => Err(ServiceError::BufferLimit),
    }
}

impl Service for PlayReportService {
    fn clone_for_request(&self) -> Box<dyn Service> {
        Box::new(self.clone())
    }
    fn prepare(
        &mut self,
        request: &Request,
        context: &ServiceContext<'_>,
    ) -> Result<ServiceReply, ServiceError> {
        context.require_copy_handles(0)?;
        match request.command_id {
            // SaveReport and SaveReportWithUser, one pair for every
            // generation of the system.
            command @ 10100..=10107 => {
                let user = command % 2 == 1;
                let expected = if user { 24 } else { 8 };
                let actual = request.data.len();
                let nobody = user && request.data.iter().all(|&b| b == 0);
                if !(expected..=MAX_ARGUMENTS).contains(&actual) || nobody {
                    return Err(ServiceError::InvalidPayload { expected, actual });
                }
                if !request.receive_buffers.is_empty() {
                    return Err(ServiceError::BufferLimit);
                }
                let (event, report) = inputs(request, context)?;
                if event.len() > MAX_EVENT || report.is_some_and(|r| r.len() > MAX_REPORT) {
                    return Err(ServiceError::BufferLimit);
                }
                Ok(ServiceReply::default())
            }
            // RequestImmediateTransmission: there is nothing to send.
            10200 => {
                payload(request, 0)?;
                context.require_exact_buffers(0, 0, 0, 0)?;
                Ok(ServiceReply::default())
            }
            // GetSystemSessionId: a random number that names this run.
            10400 => {
                payload(request, 0)?;
                context.require_exact_buffers(0, 0, 0, 0)?;
                static SESSION: std::sync::OnceLock<[u8; 8]> = std::sync::OnceLock::new();
                let mut fresh = [0; 8];
                host_random(&mut fresh)?;
                Ok(ServiceReply {
                    data: SESSION.get_or_init(|| fresh).to_vec(),
                    ..ServiceReply::default()
                })
            }
            _ => self.dispatch(request),
        }
    }
    fn dispatch(&mut self, request: &Request) -> Result<ServiceReply, ServiceError> {
        Err(ServiceError::UnsupportedCommand {
            service: "prepo:u",
            command: request.command_id,
        })
    }
}
