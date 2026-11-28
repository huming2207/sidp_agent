//! Compiles target.yaml and procedure YAML files into a programming job.
//!
//! The firmware no longer parses YAML. Every check it used to make is done
//! here instead, together with the nanopb size limits from [`crate::job`].
mod images;
mod procedure;
mod source;
mod target;

pub use images::{ImageHashes, used as used_images};

use crate::job::{Job, MAX_NAME_LEN, Procedure, RunEnd, SchemaVersion, Script};
use serde::de::DeserializeOwned;

/// A compile error describing which YAML input or field is wrong.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct CompileError(pub String);

type Result<T> = std::result::Result<T, CompileError>;

/// YAML text and image hashes for one job.
pub struct Sources<'a> {
    /// Job name shown by the device; defaults to the variant name.
    pub name: Option<&'a str>,
    /// target.yaml contents.
    pub target: &'a str,
    /// Variant to select when target.yaml lists several.
    pub variant: Option<&'a str>,
    /// pre_prog.yaml contents, if any.
    pub pre_program: Option<&'a str>,
    /// post_prog.yaml contents, if any.
    pub post_program: Option<&'a str>,
    /// SHA-256 of each image the job programs, by device asset name.
    pub images: &'a ImageHashes,
    /// Script run instead of the pre/post procedures, if any.
    pub script: Option<ScriptRef<'a>>,
    /// What a run leaves the target doing.
    pub run_end: RunEnds,
}

/// What a run leaves the target doing when it passes and when it fails.
/// `RunEnd::Default` lets the device choose: reset after a pass, as it is
/// after a failure.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RunEnds {
    /// After a passed run.
    pub on_pass: RunEnd,
    /// After a failed or cancelled run.
    pub on_fail: RunEnd,
}

/// The job's script, compiled by [`crate::script`] and uploaded beside it.
pub struct ScriptRef<'a> {
    /// Device asset name of the bytecode container.
    pub asset: &'a str,
    /// Pinned container hash; `None` lets the file be replaced without a new job.
    pub sha256: Option<[u8; 32]>,
    /// Limit per hook; 0 for the firmware default.
    pub hook_timeout_ms: u32,
    /// The script may use the network (esp:ws).
    pub network: bool,
}

/// A compiled job plus non-fatal notes such as skipped legacy steps.
pub struct Compiled {
    /// The job to encode and copy to the device.
    pub job: Job,
    /// Human-readable warnings.
    pub warnings: Vec<String>,
}

/// Compiles the YAML sources into a job the firmware can decode.
pub fn compile(sources: &Sources) -> Result<Compiled> {
    let mut warnings = Vec::new();
    let file: source::TargetFile = parse_yaml(sources.target, "target")?;
    let target = target::convert(&file, sources.variant, &mut warnings)?;
    let pre_program = optional_procedure(sources.pre_program, "pre-program", &mut warnings)?;
    let post_program = optional_procedure(sources.post_program, "post-program", &mut warnings)?;
    let name = sources.name.unwrap_or(&target.variant_name).to_owned();
    check_len(&name, MAX_NAME_LEN, "job name")?;
    let script = sources
        .script
        .as_ref()
        .map(|s| script_field(s, sources))
        .transpose()?;
    let run_end = sources.run_end;
    if target.esp32.is_some() && run_end != RunEnds::default() {
        return Err(CompileError(
            "an ESP32 target is always reset at the end of a run; --on-pass/--on-fail are for Cortex-M"
                .into(),
        ));
    }
    let mut job = Job {
        schema_version: SchemaVersion::Current as i32,
        target: Some(target),
        pre_program,
        post_program,
        name,
        script,
        on_pass: run_end.on_pass as i32,
        on_fail: run_end.on_fail as i32,
    };
    images::pin(&mut job, sources.images, &mut warnings)?;
    Ok(Compiled { job, warnings })
}

fn script_field(script: &ScriptRef, sources: &Sources) -> Result<Script> {
    if sources.pre_program.is_some() || sources.post_program.is_some() {
        return Err(CompileError(
            "a job has a script or pre/post procedures, not both".into(),
        ));
    }
    // As the device checks it, and not a name its own files use
    if !crate::manage::is_valid_asset_name(script.asset) {
        return Err(CompileError(format!(
            "script asset '{}' is not a valid device file name ({})",
            script.asset,
            crate::manage::ASSET_NAME_RULE
        )));
    }
    if [
        crate::manage::FIRMWARE_NAME,
        "job.pb",
        crate::manage::STAGED_JOB_NAME,
    ]
    .contains(&script.asset)
    {
        return Err(CompileError(format!(
            "script asset '{}' is a reserved name",
            script.asset
        )));
    }
    if sources.images.contains_key(script.asset) {
        return Err(CompileError(format!(
            "the script and an image are both named '{}'",
            script.asset
        )));
    }
    Ok(Script {
        asset: script.asset.to_owned(),
        sha256: script.sha256.map(|h| h.to_vec()).unwrap_or_default(),
        hook_timeout_ms: script.hook_timeout_ms,
        network: script.network,
    })
}

fn optional_procedure(
    text: Option<&str>,
    what: &str,
    warnings: &mut Vec<String>,
) -> Result<Option<Procedure>> {
    let Some(text) = text else {
        return Ok(None);
    };
    let file: source::ProcedureFile = parse_yaml(text, what)?;
    procedure::convert(&file, what, warnings).map(Some)
}

fn parse_yaml<T: DeserializeOwned>(text: &str, what: &str) -> Result<T> {
    yaml_serde::from_str(text).map_err(|e| CompileError(format!("{what} YAML: {e}")))
}

/// Narrows a YAML integer to the 32-bit range the firmware uses.
fn to_u32(value: u64, what: &str) -> Result<u32> {
    u32::try_from(value)
        .map_err(|_| CompileError(format!("{what} 0x{value:x} does not fit in 32 bits")))
}

/// Narrows an optional YAML integer to 32 bits.
fn optional_u32(value: Option<u64>, what: &str) -> Result<Option<u32>> {
    value.map(|v| to_u32(v, what)).transpose()
}

/// Rejects strings longer than the firmware's fixed buffer.
fn check_len(value: &str, max: usize, what: &str) -> Result<()> {
    if value.len() > max {
        return Err(CompileError(format!(
            "{what} '{value}' is longer than {max} bytes"
        )));
    }
    Ok(())
}

/// Rejects lists longer than the firmware's fixed array.
fn check_count(count: usize, max: usize, what: &str) -> Result<()> {
    if count > max {
        return Err(CompileError(format!(
            "{count} {what} exceed the limit of {max}"
        )));
    }
    Ok(())
}
