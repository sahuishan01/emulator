//! Original `set` (ISettingsServer) and `set:sys` (ISystemSettingsServer)
//! implementations. The two interfaces number their commands differently;
//! numbers and formats follow the public description on switchbrew.org.
use crate::{payload, BufferWrite};
use emulator_ipc::Request;
use emulator_kernel::service::{Service, ServiceContext, ServiceError, ServiceReply};
use emulator_memory::MemoryView;

/// Language codes in the order of the Language enumeration.
const LANGUAGES: [&str; 18] = [
    "ja", "en-US", "fr", "de", "it", "es", "zh-CN", "ko", "nl", "pt", "ru", "zh-TW", "en-GB",
    "fr-CA", "es-419", "zh-Hans", "zh-Hant", "pt-BR",
];
/// GetAvailableLanguageCodes and its count stop at LatinAmericanSpanish.
const FIRST_LANGUAGES: usize = 15;
const AMERICAN_ENGLISH: usize = 1;
/// RegionCode Usa.
const REGION_USA: u32 = 1;
const NICKNAME_SIZE: usize = 0x80;
const FIRMWARE_VERSION_SIZE: usize = 0x100;

fn language_code(index: usize) -> [u8; 8] {
    let mut code = [0; 8];
    let name = LANGUAGES[index].as_bytes();
    code[..name.len()].copy_from_slice(name);
    code
}

fn data(bytes: &[u8]) -> Result<ServiceReply, ServiceError> {
    Ok(ServiceReply {
        data: bytes.to_vec(),
        ..ServiceReply::default()
    })
}

/// Fills `view` with as many whole language codes as fit and returns the count.
fn languages(view: Option<MemoryView>, available: usize) -> Result<ServiceReply, ServiceError> {
    let count = view.as_ref().map_or(0, |v| v.len() / 8).min(available);
    let mut reply = data(&(count as u32).to_le_bytes())?;
    if let Some(view) = view.filter(|_| count != 0) {
        let bytes: Vec<u8> = (0..count).flat_map(language_code).collect();
        let view = view.slice(0, bytes.len()).map_err(ServiceError::Memory)?;
        reply.effect = Some(Box::new(BufferWrite::new(view, bytes)));
    }
    Ok(reply)
}

/// Writes a structure of fixed size to the reply's pointer buffer.
fn structure(context: &ServiceContext<'_>, bytes: Vec<u8>) -> Result<ServiceReply, ServiceError> {
    context.require_exact_buffers(0, 0, 0, 1)?;
    let view = context.pointer_receive(0)?;
    let Some(view) = view.filter(|v| v.len() >= bytes.len()) else {
        return Err(ServiceError::InvalidPayload {
            expected: bytes.len(),
            actual: context.pointer_receive(0)?.map_or(0, |v| v.len()),
        });
    };
    let view = view.slice(0, bytes.len()).map_err(ServiceError::Memory)?;
    Ok(ServiceReply {
        effect: Some(Box::new(BufferWrite::new(view, bytes))),
        ..ServiceReply::default()
    })
}

fn nickname() -> Vec<u8> {
    let mut name = vec![0; NICKNAME_SIZE];
    name[..6].copy_from_slice(b"Switch");
    name
}

/// FirmwareVersion: numbers, platform, version hash (left empty), display
/// version and display title.
fn firmware_version() -> Vec<u8> {
    let mut version = vec![0; FIRMWARE_VERSION_SIZE];
    version[..3].copy_from_slice(&[18, 1, 0]);
    for (at, text) in [
        (0x08, "NX"),
        (0x68, "18.1.0"),
        (0x80, "NintendoSDK Firmware for NX 18.1.0"),
    ] {
        version[at..at + text.len()].copy_from_slice(text.as_bytes());
    }
    version
}

/// `set`: what every program may read.
#[derive(Clone, Debug, Default)]
pub struct SettingsService;

impl Service for SettingsService {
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
            // GetAvailableLanguageCodes: pointer buffer
            1 => {
                payload(request, 0)?;
                context.require_exact_buffers(0, 0, 0, 1)?;
                languages(context.pointer_receive(0)?, FIRST_LANGUAGES)
            }
            // GetAvailableLanguageCodes2: mapped buffer
            5 => {
                payload(request, 0)?;
                context.require_exact_buffers(0, 1, 0, 0)?;
                languages(Some(context.receive_buffer(0)?), LANGUAGES.len())
            }
            // GetDeviceNickName
            11 => {
                payload(request, 0)?;
                structure(context, nickname())
            }
            _ => {
                context.require_buffers(0, 0)?;
                self.dispatch(request)
            }
        }
    }
    fn dispatch(&mut self, request: &Request) -> Result<ServiceReply, ServiceError> {
        if request.command_id == 2 {
            // MakeLanguageCode(Language)
            payload(request, 4)?;
            let index = u32::from_le_bytes(request.data[..4].try_into().expect("checked"));
            let index = usize::try_from(index).unwrap_or(usize::MAX);
            if index >= LANGUAGES.len() {
                return Err(ServiceError::DeviceFault(format!("language {index}")));
            }
            return data(&language_code(index));
        }
        let reply = match request.command_id {
            // GetLanguageCode
            0 => data(&language_code(AMERICAN_ENGLISH)),
            // GetAvailableLanguageCodeCount, GetAvailableLanguageCodeCount2
            3 => data(&(FIRST_LANGUAGES as u32).to_le_bytes()),
            6 => data(&(LANGUAGES.len() as u32).to_le_bytes()),
            // GetRegionCode
            4 => data(&REGION_USA.to_le_bytes()),
            // GetQuestFlag: whether this is a shop display unit. Programs may
            // play by themselves on one.
            8 => data(&[0]),
            command => Err(ServiceError::UnsupportedCommand {
                service: "set",
                command,
            }),
        }?;
        payload(request, 0)?;
        Ok(reply)
    }
}

/// `set:sys`: settings of the console itself.
#[derive(Clone, Debug, Default)]
pub struct SetSysService;

impl Service for SetSysService {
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
            // GetFirmwareVersion, GetFirmwareVersion2
            3 | 4 => {
                payload(request, 0)?;
                structure(context, firmware_version())
            }
            // GetDeviceNickName
            77 => {
                payload(request, 0)?;
                structure(context, nickname())
            }
            _ => {
                context.require_buffers(0, 0)?;
                self.dispatch(request)
            }
        }
    }
    fn dispatch(&mut self, request: &Request) -> Result<ServiceReply, ServiceError> {
        let reply = match request.command_id {
            // GetColorSetId: basic white
            23 => data(&0u32.to_le_bytes()),
            // GetQuestFlag: not a shop display unit
            47 => data(&[0]),
            // GetPrimaryAlbumStorage: SD card
            63 => data(&1u32.to_le_bytes()),
            // GetProductModel: Nx
            79 => data(&1u32.to_le_bytes()),
            command => Err(ServiceError::UnsupportedCommand {
                service: "set:sys",
                command,
            }),
        }?;
        payload(request, 0)?;
        Ok(reply)
    }
}
