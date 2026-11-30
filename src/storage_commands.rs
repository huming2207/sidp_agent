//! Storage commands: where the device keeps jobs and the log, and setting up
//! its SD card.
use crate::commands::{Connection, read_line};
use sidp_agent::{
    manage::proto::{CardLoss, CardState, FormatResult, StorageInfo, StorageMedium},
    session::Error,
};
use std::error::Error as StdError;
use std::thread::sleep;
use std::time::{Duration, Instant};

type CommandResult = Result<(), Box<dyn StdError>>;

/// How long a restart and a format may take before `storage format` gives up
/// waiting. A large card takes a few seconds to clear its FAT.
const FORMAT_WAIT: Duration = Duration::from_secs(120);
const FORMAT_POLL: Duration = Duration::from_secs(2);

/// `storage show`.
pub fn show(connection: &Connection) -> CommandResult {
    let mut session = connection.open()?;
    let info = session.storage_info().map_err(describe)?;
    print_info(&info);
    Ok(())
}

/// `storage format`: erases the SD card and sets it up for this device. The
/// card's serial number must be typed, or given as `confirm`.
pub fn format(connection: &Connection, confirm: Option<String>) -> CommandResult {
    if connection.is_network() {
        return Err("the SD card can only be formatted over USB".into());
    }
    let mut session = connection.open()?;
    let info = session.storage_info().map_err(describe)?;
    if info.format_token == 0 {
        return Err(match info.card() {
            CardState::CardAbsent => "no SD card was found when the Soul Injector started".into(),
            _ => format!("this SD card can't be formatted: {}", card_problem(&info)).into(),
        });
    }

    let serial = format!("{:08X}", info.card_serial);
    println!(
        "SD card {} ({}, serial {serial}) will be ERASED: jobs, logs and anything else on it.",
        name_or_unknown(&info.card_name),
        size_text(info.card_bytes)
    );
    let typed = match confirm {
        Some(value) => value,
        None => read_line(&format!("Type the card serial {serial} to go on: "))?,
    };
    if !typed.trim().eq_ignore_ascii_case(&serial) {
        return Err("the serial doesn't match: nothing was changed".into());
    }

    session
        .storage_format(info.format_token)
        .map_err(describe)?;
    drop(session);
    println!("The Soul Injector restarts and sets up the card. Keep the card in and the power on.");

    let info = wait_for_device(connection)?;
    match info.last_format() {
        FormatResult::FormatDone => println!("The SD card is set up."),
        FormatResult::FormatFailed => {
            return Err(format!(
                "the format failed: {}",
                esp_err_text(info.last_format_error)
            )
            .into());
        }
        FormatResult::FormatCardChanged => {
            return Err("another card, or none, was in when the Soul Injector restarted: nothing was formatted".into());
        }
        FormatResult::FormatInterrupted => {
            return Err("the Soul Injector restarted during the format: try again".into());
        }
        FormatResult::FormatNone => return Err("the Soul Injector didn't format the card".into()),
    }
    print_info(&info);
    Ok(())
}

/// Reconnects after the restart and reads the storage state.
fn wait_for_device(connection: &Connection) -> Result<StorageInfo, Box<dyn StdError>> {
    let started = Instant::now();
    // The port goes away during the restart; until then the old device answers nothing
    sleep(FORMAT_POLL);
    loop {
        let last_error = match connection.open() {
            Ok(mut session) => match session.storage_info() {
                Ok(info) => return Ok(info),
                Err(error) => error.to_string(),
            },
            Err(error) => error.to_string(),
        };
        if started.elapsed() > FORMAT_WAIT {
            return Err(format!(
                "the Soul Injector didn't come back within {} s ({last_error})",
                FORMAT_WAIT.as_secs()
            )
            .into());
        }
        sleep(FORMAT_POLL);
    }
}

fn print_info(info: &StorageInfo) {
    let medium = match info.medium() {
        StorageMedium::StorageSdCard => "SD card",
        StorageMedium::StorageInternalFlash => "internal flash",
    };
    println!("Jobs and log on: {medium}");
    match info.card() {
        CardState::CardAbsent => println!("SD card:         none found at the last start"),
        state => {
            println!(
                "SD card:         {} ({}, serial {:08X}, manufacturer 0x{:02X})",
                name_or_unknown(&info.card_name),
                size_text(info.card_bytes),
                info.card_serial,
                info.card_manufacturer
            );
            let text = match state {
                CardState::CardReady if info.medium() == StorageMedium::StorageSdCard => {
                    match info.card_loss() {
                        CardLoss::LossNone => "in use".to_owned(),
                        CardLoss::LossRemoved => {
                            "REMOVED: it doesn't answer; put it back in (runs are refused until then)"
                                .to_owned()
                        }
                        CardLoss::LossOtherCard => {
                            "ANOTHER CARD is in its place: put the first one back, or restart"
                                .to_owned()
                        }
                        CardLoss::LossWritesLost => {
                            "back, but writes failed while it was out: restart the Soul Injector"
                                .to_owned()
                        }
                    }
                }
                CardState::CardReady if info.flash_log_unacked => {
                    "set up, but the internal flash log holds runs not collected: \
                     collect the log (`sidp-agent log pull`), then restart"
                        .to_owned()
                }
                CardState::CardReady => "set up: used from the next restart".to_owned(),
                _ => card_problem(info),
            };
            println!("Card state:      {text}");
        }
    }
    match info.last_format() {
        FormatResult::FormatNone => {}
        FormatResult::FormatDone => println!("Last format:     done"),
        FormatResult::FormatFailed => println!(
            "Last format:     failed: {}",
            esp_err_text(info.last_format_error)
        ),
        FormatResult::FormatCardChanged => {
            println!("Last format:     not done: the card was changed")
        }
        FormatResult::FormatInterrupted => println!("Last format:     interrupted by a restart"),
    }
}

fn card_problem(info: &StorageInfo) -> String {
    let reason = match info.card() {
        CardState::CardNotSetUp => {
            "not set up for a Soul Injector: `sidp-agent storage format` sets it up"
        }
        CardState::CardOtherProbe => {
            "set up by another Soul Injector: `sidp-agent storage format` erases it for this one"
        }
        CardState::CardFailed => "can't be used",
        CardState::CardReady | CardState::CardAbsent => return String::new(),
    };
    if info.card_error == 0 {
        reason.to_owned()
    } else {
        format!("{reason} ({})", esp_err_text(info.card_error))
    }
}

fn name_or_unknown(name: &str) -> &str {
    if name.is_empty() { "(no name)" } else { name }
}

fn size_text(bytes: u64) -> String {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else {
        format!("{} MiB", bytes / MIB)
    }
}

/// The ESP-IDF error codes the card steps report.
fn esp_err_text(code: i32) -> String {
    let name = match code {
        -1 => "ESP_FAIL",
        0x101 => "ESP_ERR_NO_MEM",
        0x102 => "ESP_ERR_INVALID_ARG",
        0x103 => "ESP_ERR_INVALID_STATE",
        0x104 => "ESP_ERR_INVALID_SIZE",
        0x105 => "ESP_ERR_NOT_FOUND",
        0x106 => "ESP_ERR_NOT_SUPPORTED",
        0x107 => "ESP_ERR_TIMEOUT",
        0x108 => "ESP_ERR_INVALID_RESPONSE",
        0x109 => "ESP_ERR_INVALID_CRC",
        _ => return format!("error 0x{code:x}"),
    };
    format!("{name} (0x{code:x})")
}

fn describe(error: Error) -> Box<dyn StdError> {
    match error {
        Error::Status(2) => {
            "the device refused: the card changed, or the Soul Injector restarted since it was read"
                .into()
        }
        Error::Status(3) => {
            "not supported: older firmware, or a format asked over the network".into()
        }
        Error::Status(4) => "the device is busy: a run, GDB or an agent session has it".into(),
        Error::Status(sidp_agent::agent::STATUS_TRAP_ARMED) => {
            "a trap is armed: disarm it first (`sidp-agent trap disarm`); the card won't have it"
                .into()
        }
        other => other.into(),
    }
}
