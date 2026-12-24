use std::io::Read;
use std::process::{Child, ChildStdout};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use log::{error, warn};
use serde_json::Value;

use super::imp::{POSITIONS, VIRTUAL_SINKS, warn_silent_sink};
use super::{MAPPING, Request, SAMPLE_RATE, Sample};
use crate::display_power;

/// Runs an audio command in the desktop session the machine host serves. Errors are its stderr.
fn run(arguments: &[&str]) -> Result<String, String> {
    let output = spawn(arguments, true)
        .and_then(Child::wait_with_output)
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

fn spawn(arguments: &[&str], stderr: bool) -> std::io::Result<Child> {
    let mut command = vec!["/usr/libexec/vibeshine/vibeshine-session-exec"];
    command.extend(arguments);
    display_power::spawn(&command, stderr)
}

fn format_mapping(mapping: &[u8]) -> Option<String> {
    let is_valid = !mapping.is_empty()
        && mapping.len() <= POSITIONS.len()
        && mapping
            .iter()
            .all(|channel| usize::from(*channel) < mapping.len());
    is_valid.then(|| {
        mapping
            .iter()
            .map(u8::to_string)
            .collect::<Vec<_>>()
            .join(",")
    })
}

fn is_sink_available(sink: &str) -> bool {
    run(&["audio-list-sinks"]).is_ok_and(|sinks| {
        sinks
            .lines()
            .any(|line| line.split('\t').nth(1) == Some(sink))
    })
}

pub fn set_sink(sink: &str) -> bool {
    run(&["audio-set-default", sink])
        .inspect_err(|e| error!("Couldn't set session default sink [{sink}]: {e}"))
        .is_ok()
}

/// Whether the sink is muted and whether it's at zero volume, by pactl's JSON with PulseAudio's
/// raw channel volumes. Unknown state isn't a muted sink.
fn find_silence(sinks: &str, sink: &str) -> Option<(bool, bool)> {
    let sinks: Vec<Value> = serde_json::from_str(sinks).ok()?;
    let sink = sinks.iter().find(|entry| entry["name"] == sink)?;
    let volumes = sink["volume"].as_object()?;
    let volumes: Option<Vec<u64>> = volumes.values().map(|v| v["value"].as_u64()).collect();
    let volumes = volumes.filter(|volumes| !volumes.is_empty())?;
    Some((
        sink["mute"].as_bool()?,
        volumes.iter().all(|volume| *volume == 0),
    ))
}

/// Only a diagnostic: a late or unknown reply doesn't delay the capture past the deadline
fn warn_if_silent() {
    let deadline = Instant::now() + Duration::from_millis(250);
    let query = |arguments: &[&str]| {
        if Instant::now() >= deadline {
            return None;
        }
        let reply = display_power::communicate(spawn(arguments, true).ok()?, deadline, true);
        reply.success.then_some(reply.stdout)
    };
    let silence = query(&["audio-get-default"])
        .map(|sink| sink.trim().to_owned())
        .filter(|sink| !sink.is_empty())
        .and_then(|sink| {
            let sinks = query(&["audio-list-sinks", "details"])?;
            let (muted, zero_volume) = find_silence(&sinks, &sink)?;
            Some((sink, muted, zero_volume))
        });
    if let Some((sink, muted, zero_volume)) = silence {
        warn_silent_sink(&sink, muted, zero_volume);
    }
}

pub fn open_microphone(request: &Request) -> Option<Capture> {
    let Some(mapping) = format_mapping(request.mapping) else {
        error!("Refusing invalid session audio channel mapping");
        return None;
    };
    warn_if_silent();
    let mut child = spawn(
        &[
            "audio-capture",
            &SAMPLE_RATE.to_string(),
            &request.mapping.len().to_string(),
            &request.frame_size.to_string(),
            &mapping,
        ],
        false,
    )
    .inspect_err(|e| error!("Couldn't start session audio capture: {e}"))
    .ok()?;
    let output = child.stdout.take();
    Some(Capture {
        output,
        child,
        bytes: vec![0; request.frame_size * request.mapping.len() * size_of::<f32>()],
    })
}

#[derive(Default)]
pub struct Control {
    /// The modules of the virtual sinks we created
    modules: Mutex<Vec<String>>,
}

impl Control {
    pub fn get_sinks(&self) -> Option<Vec<String>> {
        let host = run(&["audio-get-default"])
            .inspect_err(|e| error!("Couldn't read session default sink: {e}"))
            .ok()?;
        let mut sinks = vec![host.trim().to_owned()];
        for (name, layout, channels) in VIRTUAL_SINKS {
            if !is_sink_available(name) {
                let mapping = format_mapping(&MAPPING[..channels])?;
                match run(&["audio-create-null", layout, &mapping]) {
                    Err(e) => {
                        warn!("Couldn't create session virtual sink [{name}]: {e}");
                        continue;
                    }
                    Ok(module) => {
                        let module = module.trim();
                        if module.parse::<u32>().is_ok_and(|index| index != u32::MAX) {
                            self.modules.lock().unwrap().push(module.into());
                        } else {
                            continue;
                        }
                    }
                }
            }
            sinks.push(name.into());
        }
        if sinks.len() != 1 + VIRTUAL_SINKS.len() {
            sinks.truncate(1);
        }
        Some(sinks)
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        for module in self.modules.get_mut().unwrap() {
            let _ = run(&["audio-remove-null", module]);
        }
    }
}

pub struct Capture {
    output: Option<ChildStdout>,
    child: Child,
    bytes: Vec<u8>,
}

impl Capture {
    pub fn sample(&mut self) -> Sample {
        let Some(output) = &mut self.output else {
            return Sample::Stop;
        };
        if let Err(e) = output.read_exact(&mut self.bytes) {
            error!("Session audio capture ended: {e}");
            return Sample::Stop;
        }
        let (samples, _) = self.bytes.as_chunks();
        Sample::Frame(
            samples
                .iter()
                .map(|bytes| f32::from_ne_bytes(*bytes))
                .collect(),
        )
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // Its pipe closes first, so it ends even if it can't be killed
        drop(self.output.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
