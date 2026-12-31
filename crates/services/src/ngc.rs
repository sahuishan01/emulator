//! Original `ngc:u` (NGC service, 16.0.0+): the console's check of text that
//! a player typed against lists of unwanted words.
//!
//! The lists are system data of a real console and are not available here, so
//! this is a filter with **no list**: every text passes. That is a real gap,
//! not a check: nothing this service accepts has been judged acceptable.
//!
//! The commands are undocumented beyond their names. `Check` is modelled on
//! the one request shape seen from a game: 24 bytes of options and one input
//! buffer holding the text. A result of zero let that game continue.

use crate::payload;
use emulator_ipc::Request;
use emulator_kernel::service::{Service, ServiceContext, ServiceError, ServiceReply};

#[derive(Clone, Debug, Default)]
pub struct TextFilterService;

/// Longest text accepted, far above what the software keyboard can return.
const MAX_TEXT: usize = 0x10000;

impl Service for TextFilterService {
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
            // GetContentVersion: no list is installed.
            0 => {
                payload(request, 0)?;
                context.require_exact_buffers(0, 0, 0, 0)?;
            }
            // Check: no word of an empty list occurs in the text.
            1 => {
                payload(request, 24)?;
                context.require_exact_buffers(1, 0, 0, 0)?;
                if context.send_buffer(0)?.len() > MAX_TEXT {
                    return Err(ServiceError::BufferLimit);
                }
            }
            // Mask rewrites the text in a way nobody has described yet.
            _ => return self.dispatch(request),
        }
        Ok(ServiceReply {
            data: 0u32.to_le_bytes().to_vec(),
            ..ServiceReply::default()
        })
    }
    fn dispatch(&mut self, request: &Request) -> Result<ServiceReply, ServiceError> {
        Err(ServiceError::UnsupportedCommand {
            service: "ngc:u",
            command: request.command_id,
        })
    }
}
