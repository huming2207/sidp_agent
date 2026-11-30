//! Management and job-compile commands of the command-line tool.
use clap::Args;
use prost::Message;
use sidp_agent::compile::{self, ImageHashes, RunEnds, ScriptRef, Sources};
use sidp_agent::job::RunEnd;
use sidp_agent::manage::{
    self, hex, proto::Outcome, proto::RunResult, proto::Stage, proto::Trigger,
};
use sidp_agent::{
    listener::is_device_id,
    ntp,
    script::{self, Strip},
    session::Session,
    transport::{Transport, UsbCdc, WEBSOCKET_PORT, WebSocket},
};
use std::{
    error::Error,
    fs::OpenOptions,
    io::{BufWriter, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

type CommandResult = Result<(), Box<dyn Error>>;
/// An open connection to a device, over USB or WiFi.
pub type DeviceSession = Session<Box<dyn Transport + Send>>;

/// How often `job run --wait` polls the device.
const RUN_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// How long to wait for each NTP server address.
const NTP_TIMEOUT: Duration = Duration::from_secs(2);
/// How long to wait for a Soul Injector to connect over WiFi.
const DEVICE_WAIT: Duration = Duration::from_secs(30);

/// Connection options shared by every device command.
#[derive(Args, Clone)]
pub struct Connection {
    /// USB CDC path, e.g. /dev/ttyACM0 or COM3. Over WiFi:
    /// ws://127.0.0.1/DEVICE_ID uses a device held by `sidp-agent serve` or
    /// the desktop app; ws://0.0.0.0 waits for a device to connect to this
    /// command. Port 80 unless given.
    #[arg(long)]
    port: String,
    /// CDC line coding; does not set SWD speed.
    #[arg(long, default_value_t = 115200)]
    baud: u32,
    /// Per-operation timeout in milliseconds (no automatic retries).
    #[arg(long,default_value_t=5000,value_parser=clap::value_parser!(u64).range(1..=60000))]
    timeout_ms: u64,
    /// Wait after DTR assertion for the firmware to accept the connection.
    #[arg(long,default_value_t=250,value_parser=clap::value_parser!(u64).range(0..=60000))]
    settle_ms: u64,
    /// Skip DTR modem control for PTY testing only; real hardware requires DTR.
    #[arg(long)]
    no_dtr: bool,
    /// NTP server that gives the device its UTC clock.
    #[arg(long, default_value = ntp::DEFAULT_SERVER)]
    ntp_server: String,
    /// Leave the device's clock as it is: no NTP query.
    #[arg(long)]
    no_ntp: bool,
    /// Device password, for ws:// ports; otherwise SIDP_PASSWORD, or asked for.
    #[arg(long)]
    password: Option<String>,
}

impl Connection {
    /// Whether the device is reached over the network rather than USB.
    pub fn is_network(&self) -> bool {
        self.port.starts_with("ws://") || self.port.starts_with("wss://")
    }

    /// Whether [`Connection::open`] would ask for the device password on stdin.
    pub fn would_ask_password(&self) -> bool {
        self.port.starts_with("ws://")
            && self.password.is_none()
            && std::env::var_os("SIDP_PASSWORD").is_none()
    }

    /// Opens a fresh SIDP connection, and logs in over the network.
    pub fn open(&self) -> Result<DeviceSession, Box<dyn Error>> {
        let timeout = Duration::from_millis(self.timeout_ms);
        if self.port.starts_with("wss://") {
            return Err("--port wss://: the device speaks plain WebSocket only; use ws://".into());
        }
        let Some(address) = self.port.strip_prefix("ws://") else {
            let settle = Duration::from_millis(self.settle_ms);
            let usb = UsbCdc::open(&self.port, self.baud, settle, !self.no_dtr)?;
            return Ok(Session::new(Box::new(usb), timeout));
        };
        let (host, id) = address.split_once('/').unwrap_or((address, ""));
        let host = with_default_port(host);
        // Accept a MAC address written with separators or in lower case.
        let id: String = id
            .chars()
            .filter(|c| !matches!(c, ':' | '-' | '/'))
            .map(|c| c.to_ascii_uppercase())
            .collect();
        if !id.is_empty() && !is_device_id(&id) {
            return Err(format!("--port {}: the device ID is 12 hex digits", self.port).into());
        }
        let password = match &self.password {
            Some(password) => password.clone(),
            None => match std::env::var("SIDP_PASSWORD") {
                Ok(password) => password,
                // Set, so would_ask_password() said there'd be no question
                Err(std::env::VarError::NotUnicode(_)) => {
                    return Err("SIDP_PASSWORD is not valid UTF-8".into());
                }
                Err(std::env::VarError::NotPresent) => {
                    read_line("Device password (shown as typed): ")?
                }
            },
        };
        let ws = if id.is_empty() {
            let address: SocketAddr = host
                .parse()
                .map_err(|e| format!("--port {}: {e}; expected ws://ADDRESS[:PORT]", self.port))?;
            eprintln!("Waiting for a Soul Injector to connect to {address}");
            let ws = WebSocket::accept(address, DEVICE_WAIT)?;
            eprintln!("Connected from {}", ws.peer());
            ws
        } else {
            WebSocket::connect(&host, &id)?
        };
        let mut session: DeviceSession = Session::new(Box::new(ws), timeout);
        // Every request crosses WiFi, so cache flash reads within a stop.
        session.set_flash_cache(true);
        session.login(&password)?;
        Ok(session)
    }
}

/// `HOST[:PORT]` with port 80, the `ws://` default, when none is given.
fn with_default_port(host: &str) -> String {
    // A bare IPv6 address (::1, fe80::2) has colons of its own and no port
    if host.matches(':').count() > 1 && !host.starts_with('[') {
        return format!("[{host}]:{WEBSOCKET_PORT}");
    }
    let has_port = host
        .rsplit_once(':')
        .is_some_and(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
    if has_port {
        host.to_owned()
    } else {
        format!("{host}:{WEBSOCKET_PORT}")
    }
}

/// Inputs of one programming job.
#[derive(Args)]
pub struct JobSource {
    /// probe-rs style target description.
    #[arg(long)]
    target: PathBuf,
    /// Variant to select when target.yaml lists several.
    #[arg(long)]
    variant: Option<String>,
    /// Procedure run before target detection (pre_prog.yaml).
    #[arg(long, conflicts_with = "script")]
    pre: Option<PathBuf>,
    /// Procedure run after self tests (post_prog.yaml).
    #[arg(long, conflicts_with = "script")]
    post: Option<PathBuf>,
    /// JavaScript job script (docs/en/job-scripts.md), run instead of
    /// --pre/--post. A .js file is compiled here; a .qbc container from
    /// qjs_esp_bc.py is sent as it is.
    #[arg(long)]
    script: Option<PathBuf>,
    /// Device file name of the compiled script; defaults to the script's
    /// file name with .qbc.
    #[arg(long, requires = "script")]
    script_name: Option<String>,
    /// Don't pin the script's SHA-256 in the job, so `asset push` can
    /// replace it without pushing the job again.
    #[arg(long, requires = "script")]
    script_unpinned: bool,
    /// Time limit per script hook in milliseconds; 0 for the firmware default (30 s).
    #[arg(long, default_value_t = 0, requires = "script")]
    hook_timeout_ms: u32,
    /// Let the script use the network (esp:ws); the firmware must be built with it.
    #[arg(long, requires = "script")]
    script_network: bool,
    /// What to leave out of the script's bytecode: `source` keeps line
    /// numbers in errors, `debug` drops them too.
    #[arg(long, value_enum, default_value_t = StripArg::Source, requires = "script")]
    script_strip: StripArg,
    /// Job name shown by the device; defaults to the variant name.
    #[arg(long)]
    name: Option<String>,
    /// What a passed run leaves the target doing (Cortex-M); default `reset`.
    #[arg(long, value_enum)]
    on_pass: Option<RunEndArg>,
    /// What a failed or cancelled run leaves the target doing (Cortex-M); default `as-is`.
    #[arg(long, value_enum)]
    on_fail: Option<RunEndArg>,
    /// Image the job programs, as DEVICE_NAME=FILE (e.g. firmware.bin=build/app.bin).
    #[arg(long = "image", value_name = "NAME=FILE")]
    images: Vec<String>,
}

/// End-of-run choices of `--on-pass` and `--on-fail`.
#[derive(Clone, Copy, clap::ValueEnum)]
pub enum RunEndArg {
    /// Clear the vector catch and debug enable, then pulse nRST: the firmware boots.
    Reset,
    /// Clear the vector catch and debug enable: the core goes on from where it is.
    Resume,
    /// Only release the SWD pins: a halted core stays halted.
    AsIs,
}

impl From<RunEndArg> for RunEnd {
    fn from(arg: RunEndArg) -> Self {
        match arg {
            RunEndArg::Reset => RunEnd::Reset,
            RunEndArg::Resume => RunEnd::Resume,
            RunEndArg::AsIs => RunEnd::AsIs,
        }
    }
}

/// What starts a run besides `job run` (`--trigger`).
#[derive(Clone, Copy, clap::ValueEnum)]
pub enum TriggerArg {
    /// Nothing: runs only on `job run`.
    Manual,
    /// The detect input falls (a button or harness pulling it to GND).
    Falling,
    /// The detect input rises.
    Rising,
    /// A target starts answering on SWD (polled); again only after it went away.
    Swd,
}

impl From<TriggerArg> for Trigger {
    fn from(arg: TriggerArg) -> Self {
        match arg {
            TriggerArg::Manual => Trigger::Manual,
            TriggerArg::Falling => Trigger::DetectFalling,
            TriggerArg::Rising => Trigger::DetectRising,
            TriggerArg::Swd => Trigger::DetectSwd,
        }
    }
}

/// Bytecode stripping levels of `--script-strip`.
#[derive(Clone, Copy, clap::ValueEnum)]
pub enum StripArg {
    /// Keep the source text.
    None,
    /// Drop the source text.
    Source,
    /// Drop the source text and line numbers.
    Debug,
}

impl From<StripArg> for Strip {
    fn from(arg: StripArg) -> Self {
        match arg {
            StripArg::None => Strip::None,
            StripArg::Source => Strip::Source,
            StripArg::Debug => Strip::Debug,
        }
    }
}

/// A compiled job with the images it pins.
struct BuiltJob {
    bytes: Vec<u8>,
    name: String,
    /// Images and the compiled script, uploaded before the job.
    images: Vec<(String, Vec<u8>)>,
    /// The script needs network support on the device; `None` without a script.
    script_network: Option<bool>,
    /// A Cortex-M target, which GDB can debug (not an ESP32).
    cortex_m: bool,
}

/// Reads one line from standard input after printing `prompt`. The end of
/// the input is an error, not an empty answer: an empty WiFi password means
/// an open network.
pub fn read_line(prompt: &str) -> std::io::Result<String> {
    eprint!("{prompt}");
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line)? == 0 {
        eprintln!();
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "no answer: the input ended",
        ));
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

fn read_optional(path: Option<&Path>) -> std::io::Result<Option<String>> {
    path.map(std::fs::read_to_string).transpose()
}

fn read_image(spec: &str) -> Result<(String, Vec<u8>), Box<dyn Error>> {
    let Some((name, file)) = spec.split_once('=') else {
        return Err(format!("--image '{spec}' must be NAME=FILE").into());
    };
    if !manage::is_valid_asset_name(name) {
        return Err(format!(
            "--image name '{name}' is not a valid device file name ({})",
            manage::ASSET_NAME_RULE
        )
        .into());
    }
    if name == "job.pb" || name == manage::STAGED_JOB_NAME {
        return Err(format!("--image name '{name}' is the device's job file").into());
    }
    let data = std::fs::read(file).map_err(|e| format!("{file}: {e}"))?;
    if data.is_empty() {
        return Err(format!("--image {name}: {file} is empty").into());
    }
    Ok((name.to_owned(), data))
}

fn build_job(source: &JobSource) -> Result<BuiltJob, Box<dyn Error>> {
    let mut images = Vec::new();
    let mut hashes = ImageHashes::new();
    for spec in &source.images {
        let (name, data) = read_image(spec)?;
        if hashes.insert(name.clone(), manage::sha256(&data)).is_some() {
            return Err(format!("--image {name} is given twice").into());
        }
        images.push((name, data));
    }

    let script = source
        .script
        .as_deref()
        .map(|path| {
            script::load(
                path,
                source.script_name.as_deref(),
                source.script_strip.into(),
            )
        })
        .transpose()?;

    let target_text = std::fs::read_to_string(&source.target)?;
    let pre_text = read_optional(source.pre.as_deref())?;
    let post_text = read_optional(source.post.as_deref())?;
    let sources = Sources {
        name: source.name.as_deref(),
        target: &target_text,
        variant: source.variant.as_deref(),
        pre_program: pre_text.as_deref(),
        post_program: post_text.as_deref(),
        images: &hashes,
        script: script.as_ref().map(|s| ScriptRef {
            asset: &s.asset,
            sha256: (!source.script_unpinned).then(|| script::sha256(s)),
            hook_timeout_ms: source.hook_timeout_ms,
            network: source.script_network,
        }),
        run_end: RunEnds {
            on_pass: source.on_pass.map_or(RunEnd::Default, RunEnd::from),
            on_fail: source.on_fail.map_or(RunEnd::Default, RunEnd::from),
        },
    };
    let compiled = compile::compile(&sources)?;
    for warning in &compiled.warnings {
        eprintln!("warning: {warning}");
    }

    // An image the job doesn't program would only take the device's space
    let used = compile::used_images(&compiled.job);
    images.retain(|(name, _)| used.contains(name));
    let script_network = script.as_ref().map(|_| source.script_network);
    if let Some(script) = script {
        images.push((script.asset, script.container));
    }
    let cortex_m = compiled
        .job
        .target
        .as_ref()
        .is_some_and(|t| t.cortex_m.is_some());
    Ok(BuiltJob {
        bytes: compiled.job.encode_to_vec(),
        name: compiled.job.name,
        images,
        script_network,
        cortex_m,
    })
}

/// `compile`: writes the job file without talking to a device.
pub fn compile_job(source: &JobSource, output: &Path) -> CommandResult {
    let job = build_job(source)?;
    // The script's container goes next to the job, under its asset name
    let script = job
        .script_network
        .and(job.images.last())
        .map(|(asset, container)| (output.with_file_name(asset), container));
    if script.as_ref().is_some_and(|(path, _)| path == output) {
        return Err(format!(
            "--output {} is the script's own file name; name the job file otherwise",
            output.display()
        )
        .into());
    }
    std::fs::write(output, &job.bytes)?;
    println!(
        "Wrote {} ({} bytes, sha256 {})",
        output.display(),
        job.bytes.len(),
        hex(&manage::sha256(&job.bytes))
    );
    if let Some((path, container)) = script {
        std::fs::write(&path, container)?;
        println!(
            "Wrote {} ({} bytes); upload it with `asset push` before the job",
            path.display(),
            container.len()
        );
    }
    Ok(())
}

/// "2026.11.0 (58b55e2)", "2026.11.0 (58b55e2, modified)", or the bare version
/// from firmware that doesn't report its commit.
fn firmware_line(info: &sidp_agent::manage::proto::DeviceInfo) -> String {
    match (info.firmware_commit.is_empty(), info.firmware_modified) {
        (true, false) => info.firmware_version.clone(),
        (true, true) => format!("{} (modified)", info.firmware_version),
        (false, false) => format!("{} ({})", info.firmware_version, info.firmware_commit),
        (false, true) => format!(
            "{} ({}, modified)",
            info.firmware_version, info.firmware_commit
        ),
    }
}

/// `device info`.
pub fn device_info(connection: &Connection) -> CommandResult {
    let info = connection.open()?.device_info()?;
    println!("Serial:   {}", info.serial);
    println!("Firmware: {}", firmware_line(&info));
    if !info.hardware.is_empty() {
        println!("Hardware: Rev {}", info.hardware);
    }
    if info.js_version.is_empty() {
        println!("Scripts:  not supported");
    } else {
        println!(
            "Scripts:  QuickJS-NG {}, {} KiB, network {}",
            info.js_version,
            info.js_arena_kb,
            if info.js_network { "allowed" } else { "off" }
        );
    }
    println!(
        "Storage:  {} KiB free of {} KiB",
        info.storage_free_kb, info.storage_total_kb
    );
    if info.log_full {
        println!(
            "Log:      runs refused; `sidp-agent log pull`, or restart the device if it still shows LOG ERROR, \
             or put its SD card back (`sidp-agent storage show`)"
        );
    } else if info.log_newest_id > info.log_acked_id {
        println!("Log:      has entries not yet pulled");
    } else {
        println!("Log:      all entries pulled");
    }
    Ok(())
}

/// Sets the device clock to UTC from the NTP server so log entries get UTC
/// times. This computer's clock is not used: it may be wrong.
///
/// Without NTP, older firmware without SET_TIME, or a refused time, entries
/// only lose their UTC times; a later command can still set the clock.
/// The time for the device's clock, asked for before the connection opens:
/// with no NTP server reachable the query takes seconds.
fn network_time(connection: &Connection) -> Option<ntp::NtpTime> {
    if connection.no_ntp {
        return None;
    }
    let server = &connection.ntp_server;
    match ntp::query(server, NTP_TIMEOUT) {
        Ok(time) => Some(time),
        Err(error) => {
            eprintln!("warning: cannot get the time from {server}: {error}; device clock not set");
            None
        }
    }
}

fn set_device_time(session: &mut DeviceSession, time: Option<ntp::NtpTime>) {
    if let Some(time) = time
        && let Err(error) = session.set_time(time.now_ms())
    {
        eprintln!("warning: cannot set the device clock: {error}");
    }
}

/// `log pull`: appends new production log entries to `output` as JSON
/// Lines, then marks them collected unless `no_ack`.
pub fn log_pull(connection: &Connection, output: &Path, no_ack: bool) -> CommandResult {
    let time = network_time(connection);
    let mut session = connection.open()?;
    set_device_time(&mut session, time);
    let info = session.device_info()?;
    let entries = manage::read_log(&mut session, info.log_acked_id)?;
    let Some(last) = entries.last() else {
        println!("No new log entries");
        return Ok(());
    };

    // The entries must be on disk before the device may overwrite them.
    let file = OpenOptions::new().create(true).append(true).open(output)?;
    let mut writer = BufWriter::new(file);
    for entry in &entries {
        writeln!(writer, "{}", manage::log_entry_json(&info.serial, entry))?;
    }
    writer
        .into_inner()
        .map_err(|e| e.into_error())?
        .sync_all()?;

    if no_ack {
        println!(
            "Wrote {} entries to {} (not acknowledged)",
            entries.len(),
            output.display()
        );
        return Ok(());
    }
    session.log_ack(last.id)?;
    println!("Wrote {} entries to {}", entries.len(), output.display());
    Ok(())
}

/// `asset push`.
pub fn asset_push(connection: &Connection, file: &Path, name: Option<&str>) -> CommandResult {
    let file_name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let name = name.unwrap_or(file_name);
    if !manage::is_valid_asset_name(name) {
        return Err(format!(
            "'{name}' is not a valid device file name ({}); use --name",
            manage::ASSET_NAME_RULE
        )
        .into());
    }
    let data = std::fs::read(file)?;
    let mut session = connection.open()?;
    if manage::push_asset(&mut session, name, &data)? {
        println!("Uploaded {name} ({} bytes)", data.len());
    } else {
        println!("{name} is already on the device");
    }
    Ok(())
}

/// Uploads the job's files and activates it, after checking that the
/// device can run its script.
fn push_built_job(session: &mut DeviceSession, job: &BuiltJob, trigger: Trigger) -> CommandResult {
    if let Some(network) = job.script_network {
        script::check_device(&session.device_info()?, network)?;
    }
    manage::push_job(session, &job.bytes, &job.images, trigger)?;
    Ok(())
}

/// `job push`: compiles, uploads missing files and activates the job.
pub fn job_push(connection: &Connection, source: &JobSource, trigger: Trigger) -> CommandResult {
    let job = build_job(source)?;
    let time = network_time(connection);
    let mut session = connection.open()?;
    set_device_time(&mut session, time);
    push_built_job(&mut session, &job, trigger)?;
    println!(
        "Job '{}' active (sha256 {}), trigger {}",
        job.name,
        hex(&manage::sha256(&job.bytes)),
        trigger_name(trigger)
    );
    Ok(())
}

/// `job run`.
pub fn job_run(connection: &Connection, wait: bool) -> CommandResult {
    let time = network_time(connection);
    let mut session = connection.open()?;
    set_device_time(&mut session, time);
    let run_id = session.job_run_once()?;
    println!("Run {run_id} started");
    if !wait {
        return Ok(());
    }
    wait_for_pass(&mut session, run_id)
}

fn wait_for_pass(session: &mut DeviceSession, run_id: u32) -> CommandResult {
    let result = manage::wait_for_run(session, run_id, RUN_POLL_INTERVAL)?;
    println!("{}", describe_result(&result));
    if result.outcome != Outcome::Pass as i32 {
        return Err(format!("run {run_id} did not pass").into());
    }
    Ok(())
}

/// Compiles and activates the job, programs the target once and returns the
/// open connection so that the caller can attach to it.
pub fn program_target(
    connection: &Connection,
    source: &JobSource,
) -> Result<DeviceSession, Box<dyn Error>> {
    let job = build_job(source)?;
    if !job.cortex_m {
        // Found out at attach otherwise: after the device's job was replaced
        // and the target programmed
        return Err("debugging needs a Cortex-M target; this job is for an ESP32".into());
    }
    let time = network_time(connection);
    let mut session = connection.open()?;
    set_device_time(&mut session, time);
    push_built_job(&mut session, &job, Trigger::Manual)?;
    println!("Job '{}' active, programming", job.name);
    let run_id = session.job_run_once()?;
    wait_for_pass(&mut session, run_id)?;
    Ok(session)
}

/// `job status`.
pub fn job_status(connection: &Connection) -> CommandResult {
    let status = connection.open()?.job_get()?;
    if status.has_job {
        println!("Job:      {} (sha256 {})", status.name, hex(&status.sha256));
    } else {
        println!("Job:      none");
    }
    match Trigger::try_from(status.trigger) {
        Ok(trigger) => println!("Trigger:  {}", trigger_name(trigger)),
        // From newer firmware: a manual one it is not, perhaps
        Err(_) => println!("Trigger:  unknown ({})", status.trigger),
    }
    if status.current_run_id != 0 {
        println!("State:    running (run {})", status.current_run_id);
    } else {
        println!("State:    idle");
    }
    match status.last_result {
        Some(result) if result.run_id != 0 => println!("Last run: {}", describe_result(&result)),
        _ => println!("Last run: none since boot"),
    }
    Ok(())
}

/// `job cancel`.
pub fn job_cancel(connection: &Connection, run_id: u32) -> CommandResult {
    connection.open()?.job_cancel(run_id)?;
    println!("Cancel requested");
    Ok(())
}

fn trigger_name(trigger: Trigger) -> &'static str {
    match trigger {
        Trigger::Manual => "manual",
        Trigger::DetectFalling => "detect input falling",
        Trigger::DetectRising => "detect input rising",
        Trigger::DetectSwd => "target answering on SWD",
    }
}

fn describe_result(result: &RunResult) -> String {
    let seconds = f64::from(result.duration_ms) / 1000.0;
    let outcome = Outcome::try_from(result.outcome).unwrap_or(Outcome::None);
    let stage = Stage::try_from(result.failed_stage).unwrap_or(Stage::None);
    match outcome {
        Outcome::Pass => format!("run {} passed in {seconds:.1} s", result.run_id),
        Outcome::Cancelled => format!(
            "run {} cancelled during {} after {seconds:.1} s",
            result.run_id,
            stage_name(stage)
        ),
        _ => format!(
            "run {} failed at {} after {seconds:.1} s",
            result.run_id,
            stage_name(stage)
        ),
    }
}

fn stage_name(stage: Stage) -> &'static str {
    match stage {
        Stage::None => "an unknown stage",
        Stage::Load => "load (job or images)",
        Stage::PreProgram => "pre-program steps",
        Stage::Detect => "target detect",
        Stage::Erase => "erase",
        Stage::Program => "program",
        Stage::Verify => "verify",
        Stage::SelfTest => "self test",
        Stage::PostProgram => "post-program steps",
        Stage::CurrentTest => "current test",
    }
}

#[cfg(test)]
mod tests {
    use super::{firmware_line, with_default_port};
    use sidp_agent::manage::proto::DeviceInfo;

    fn info(commit: &str, modified: bool) -> DeviceInfo {
        DeviceInfo {
            firmware_version: "2026.11.0".into(),
            firmware_commit: commit.into(),
            firmware_modified: modified,
            ..Default::default()
        }
    }

    #[test]
    fn firmware_line_shows_commit_and_changes() {
        assert_eq!(
            firmware_line(&info("58b55e2", false)),
            "2026.11.0 (58b55e2)"
        );
        assert_eq!(
            firmware_line(&info("58b55e2", true)),
            "2026.11.0 (58b55e2, modified)"
        );
        assert_eq!(firmware_line(&info("", true)), "2026.11.0 (modified)");
        // Firmware from before the commit field.
        assert_eq!(firmware_line(&info("", false)), "2026.11.0");
    }

    #[test]
    fn hosts_get_the_default_port() {
        assert_eq!(with_default_port("127.0.0.1"), "127.0.0.1:80");
        assert_eq!(with_default_port("127.0.0.1:8080"), "127.0.0.1:8080");
        assert_eq!(with_default_port("[::1]"), "[::1]:80");
        assert_eq!(with_default_port("[::1]:8080"), "[::1]:8080");
        assert_eq!(with_default_port("::1"), "[::1]:80"); // not host ":" port 1
        assert_eq!(with_default_port("fe80::2"), "[fe80::2]:80");
    }
}
