//! Offline utilisation estimates for scheduled classic CAN data frames.
//!
//! Project entries name exact DBC messages. Virtual devices supply the same
//! wire metadata directly, so a schedule can run without a project.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::{CanFrameFormat, CanRuntimeModel, CanSkippedScriptDto};

const INTERMISSION_BITS: u16 = 3;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Schedule {
    buses: Vec<Bus>,
    #[serde(default)]
    messages: BTreeMap<String, Timing>,
    #[serde(default)]
    virtual_messages: Vec<VirtualMessage>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bus {
    bus: u32,
    bitrate_bps: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VirtualMessage {
    device: String,
    name: String,
    bus: u32,
    can_id: u32,
    format: CanFrameFormat,
    dlc: u8,
    rate_hz: Option<f64>,
    period_ms: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Timing {
    rate_hz: Option<f64>,
    period_ms: Option<f64>,
}

impl Timing {
    fn rate(self, name: &str) -> Result<f64, String> {
        let rate = match (self.rate_hz, self.period_ms) {
            (Some(hz), None) => hz,
            (None, Some(ms)) => 1000.0 / ms,
            _ => {
                return Err(format!(
                    "{name}: supply exactly one of rate_hz or period_ms"
                ));
            }
        };
        if !rate.is_finite() || rate <= 0.0 {
            return Err(format!(
                "{name}: rate_hz or period_ms must give a finite, positive rate"
            ));
        }
        Ok(rate)
    }
}

/// Load for the declared traffic only. Unresolved entries never contribute
/// guessed values to a bus total.
#[derive(Debug, Serialize)]
pub struct LoadReport {
    /// All scheduled messages resolved and all Init scripts were inspected.
    pub schedule_complete: bool,
    /// Already included in both per-frame bit counts.
    pub intermission_bits_per_frame: u16,
    /// One row per configured bus in ascending bus number order.
    pub buses: Vec<BusLoad>,
    /// Scheduled entries excluded from the totals.
    pub unresolved: Vec<UnresolvedMessage>,
    /// Project frames outside this schedule. No rate was assumed for them.
    pub unscheduled_project_messages: Vec<String>,
    /// Missing Init calls may change even a seemingly resolved binding.
    pub skipped_scripts: Vec<CanSkippedScriptDto>,
}

/// A scheduled message for which no bus load could be assigned.
#[derive(Debug, Serialize)]
pub struct UnresolvedMessage {
    pub name: String,
    pub reason: String,
}

/// Offered traffic. Percentages can exceed 100 when the schedule cannot fit.
#[derive(Debug, Default, Serialize)]
pub struct BusLoad {
    pub bus: u32,
    pub bitrate_bps: u32,
    pub frames_per_second: f64,
    pub unstuffed_bps: f64,
    pub conservative_bps: f64,
    pub unstuffed_percent: f64,
    pub conservative_percent: f64,
    pub messages: Vec<MessageLoad>,
}

/// Cost of one scheduled message, including the three-bit intermission.
#[derive(Debug, Serialize)]
pub struct MessageLoad {
    pub name: String,
    /// Absent for an exact project message path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub virtual_device: Option<String>,
    /// A retune can move this traffic to another bus.
    pub bus_calibrated: bool,
    pub can_id: u32,
    pub format: CanFrameFormat,
    pub dlc: u8,
    pub rate_hz: f64,
    pub unstuffed_bits: u16,
    /// Upper bound on inserted bits, independent of payload and CRC values.
    pub max_stuff_bits: u16,
    /// Sum of `unstuffed_bits` and `max_stuff_bits`.
    pub conservative_bits: u16,
    pub unstuffed_bps: f64,
    pub conservative_bps: f64,
}

impl MessageLoad {
    fn new(
        name: String,
        virtual_device: Option<String>,
        bus_calibrated: bool,
        can_id: u32,
        format: CanFrameFormat,
        dlc: u8,
        rate_hz: f64,
    ) -> Result<Self, String> {
        if dlc > 8 {
            return Err(format!("{name}: classic CAN DLC must be 0..=8, got {dlc}"));
        }
        if can_id > format.max_id() {
            return Err(format!(
                "{name}: CAN ID 0x{can_id:X} exceeds the {format:?} identifier range"
            ));
        }
        // Stuffing applies from SOF through the last CRC sequence bit. The
        // first insert needs five equal bits. Each later run can start with
        // the previous insert, so it needs only four more source bits.
        let stuffable = match format {
            CanFrameFormat::Standard => 34,
            CanFrameFormat::Extended => 54,
        } + 8 * u16::from(dlc);
        // The CRC delimiter, two ACK bits, seven EOF bits and intermission
        // follow the stuffable region.
        let unstuffed_bits = stuffable + 10 + INTERMISSION_BITS;
        let max_stuff_bits = (stuffable - 1) / 4;
        let conservative_bits = unstuffed_bits + max_stuff_bits;
        let unstuffed_bps = rate_hz * f64::from(unstuffed_bits);
        let conservative_bps = rate_hz * f64::from(conservative_bits);
        if !conservative_bps.is_finite() {
            return Err(format!("{name}: bit rate overflows at {rate_hz} Hz"));
        }
        Ok(Self {
            name,
            virtual_device,
            bus_calibrated,
            can_id,
            format,
            dlc,
            rate_hz,
            unstuffed_bits,
            max_stuff_bits,
            conservative_bits,
            unstuffed_bps,
            conservative_bps,
        })
    }
}

/// Read a standalone TOML schedule and, when supplied, an M1 project snapshot.
/// Invalid declarations are errors. Missing bindings and bitrates produce a
/// partial report so the remaining traffic can still be reviewed.
pub fn estimate(schedule_path: &Path, project_path: Option<&Path>) -> Result<LoadReport, String> {
    let text = m1_workspace::read_text(schedule_path)
        .map_err(|e| format!("{}: {e}", schedule_path.display()))?;
    let schedule: Schedule =
        toml::from_str(&text).map_err(|e| format!("{}: {e}", schedule_path.display()))?;
    let model = project_path
        .map(crate::loader::load_runtime_model)
        .transpose()?;
    calculate(schedule, model).map_err(|e| format!("{}: {e}", schedule_path.display()))
}

fn configured_buses(declared: Vec<Bus>) -> Result<BTreeMap<u32, BusLoad>, String> {
    let mut buses = BTreeMap::new();
    for Bus { bus, bitrate_bps } in declared {
        if bitrate_bps == 0 {
            return Err(format!("bus {bus}: bitrate_bps must be positive"));
        }
        let load = BusLoad {
            bus,
            bitrate_bps,
            ..BusLoad::default()
        };
        if buses.insert(bus, load).is_some() {
            return Err(format!("duplicate bitrate declaration for bus {bus}"));
        }
    }
    if buses.is_empty() {
        return Err("declare at least one bus and its bitrate_bps".to_string());
    }
    Ok(buses)
}

fn calculate(schedule: Schedule, model: Option<CanRuntimeModel>) -> Result<LoadReport, String> {
    if schedule.messages.is_empty() && schedule.virtual_messages.is_empty() {
        return Err("declare at least one project or virtual message".to_string());
    }
    if !schedule.messages.is_empty() && model.is_none() {
        return Err("[messages] requires --project".to_string());
    }
    let buses = configured_buses(schedule.buses)?;
    let mut unresolved = Vec::new();
    let mut unscheduled_project_messages = Vec::new();
    let mut skipped_scripts = Vec::new();
    let mut frames = Vec::new();
    let mut rates = BTreeMap::new();
    for (path, timing) in schedule.messages {
        if path.trim().is_empty() {
            return Err("empty project message path".to_string());
        }
        let rate = timing.rate(&path)?;
        rates.insert(path, rate);
    }
    if let Some(model) = model {
        skipped_scripts = model.skipped_scripts;
        for module in model.modules {
            for message in module.messages {
                let Some(rate) = rates.remove(&message.path) else {
                    unscheduled_project_messages.push(message.path);
                    continue;
                };
                let frame = MessageLoad::new(
                    message.path,
                    None,
                    module.bus_calibrated,
                    message.frame_id,
                    message.format,
                    message.dlc,
                    rate,
                )?;
                let Some(bus) = module.bus_value else {
                    let reason = match module.bus_kind.as_str() {
                        "none" => "no Init call found".to_string(),
                        "conflicting-init" => "conflicting Init calls".to_string(),
                        _ => format!(
                            "unresolved Init bus '{}'",
                            module.bus.as_deref().unwrap_or_default()
                        ),
                    };
                    unresolved.push(UnresolvedMessage {
                        name: frame.name,
                        reason,
                    });
                    continue;
                };
                let bus =
                    u32::try_from(bus).map_err(|_| format!("{}: invalid bus {bus}", frame.name))?;
                frames.push((bus, frame));
            }
        }
    }
    for path in rates.into_keys() {
        unresolved.push(UnresolvedMessage {
            name: path,
            reason: "no matching project frame with a CANId".to_string(),
        });
    }
    for msg in schedule.virtual_messages {
        frames.push(msg.into_load()?);
    }
    let buses = total_buses(buses, frames, &mut unresolved)?;
    unscheduled_project_messages.sort();
    unresolved.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(LoadReport {
        schedule_complete: unresolved.is_empty() && skipped_scripts.is_empty(),
        intermission_bits_per_frame: INTERMISSION_BITS,
        buses,
        unresolved,
        unscheduled_project_messages,
        skipped_scripts,
    })
}

impl VirtualMessage {
    fn into_load(self) -> Result<(u32, MessageLoad), String> {
        if self.device.trim().is_empty() || self.name.trim().is_empty() {
            return Err("virtual messages require a non-empty device and name".to_string());
        }
        let name = format!("{}.{}", self.device, self.name);
        let rate = Timing {
            rate_hz: self.rate_hz,
            period_ms: self.period_ms,
        }
        .rate(&name)?;
        let frame = MessageLoad::new(
            name,
            Some(self.device),
            false,
            self.can_id,
            self.format,
            self.dlc,
            rate,
        )?;
        Ok((self.bus, frame))
    }
}

fn total_buses(
    mut buses: BTreeMap<u32, BusLoad>,
    mut frames: Vec<(u32, MessageLoad)>,
    unresolved: &mut Vec<UnresolvedMessage>,
) -> Result<Vec<BusLoad>, String> {
    // Check identities even for a bus still missing its bitrate. A receiver
    // and its transmitter describe one wire stream, counted only once.
    frames.sort_by_key(|(bus, m)| (*bus, m.can_id, m.format == CanFrameFormat::Extended));
    for pair in frames.windows(2) {
        let ((bus, a), (other, b)) = (&pair[0], &pair[1]);
        if bus == other && a.can_id == b.can_id && a.format == b.format {
            return Err(format!(
                "bus {bus}: {} and {} both schedule {:?} ID 0x{:X}, count each stream once",
                a.name, b.name, a.format, a.can_id,
            ));
        }
    }
    for (bus, frame) in frames {
        let Some(load) = buses.get_mut(&bus) else {
            unresolved.push(UnresolvedMessage {
                name: frame.name,
                reason: format!("no bitrate_bps for bus {bus}"),
            });
            continue;
        };
        load.messages.push(frame);
    }
    for load in buses.values_mut() {
        load.total()?;
    }
    Ok(buses.into_values().collect())
}

impl BusLoad {
    fn total(&mut self) -> Result<(), String> {
        for frame in &self.messages {
            self.frames_per_second += frame.rate_hz;
            self.unstuffed_bps += frame.unstuffed_bps;
            self.conservative_bps += frame.conservative_bps;
        }
        let one_percent = f64::from(self.bitrate_bps) / 100.0;
        self.unstuffed_percent = self.unstuffed_bps / one_percent;
        self.conservative_percent = self.conservative_bps / one_percent;
        if !self.conservative_percent.is_finite() {
            return Err(format!("bus {}: total utilisation overflows", self.bus));
        }
        Ok(())
    }
}

impl fmt::Display for LoadReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Classic CAN scheduled load, including {} intermission bits per frame",
            self.intermission_bits_per_frame
        )?;
        if !self.schedule_complete {
            writeln!(
                f,
                "Incomplete schedule. Check unresolved messages and skipped scripts below."
            )?;
        }
        for bus in &self.buses {
            writeln!(
                f,
                "Bus {} at {} bit/s, {} frames/s",
                bus.bus, bus.bitrate_bps, bus.frames_per_second
            )?;
            writeln!(
                f,
                "  Unstuffed     {:.3}% ({} bit/s)",
                bus.unstuffed_percent, bus.unstuffed_bps
            )?;
            writeln!(
                f,
                "  Conservative  {:.3}% ({} bit/s)",
                bus.conservative_percent, bus.conservative_bps
            )?;
            for msg in &bus.messages {
                let caveat = if msg.bus_calibrated {
                    " [a retune can change this bus]"
                } else {
                    ""
                };
                writeln!(
                    f,
                    "  {}  {:?} 0x{:X}  DLC {}  {} Hz  {} bits + up to {} stuff bits = {} bits{}",
                    msg.name,
                    msg.format,
                    msg.can_id,
                    msg.dlc,
                    msg.rate_hz,
                    msg.unstuffed_bits,
                    msg.max_stuff_bits,
                    msg.conservative_bits,
                    caveat,
                )?;
            }
        }
        for UnresolvedMessage { name, reason } in &self.unresolved {
            writeln!(f, "Unresolved {name}: {reason}")?;
        }
        for skipped in &self.skipped_scripts {
            writeln!(f, "Skipped {}: {}", skipped.script, skipped.reason)?;
        }
        for name in &self.unscheduled_project_messages {
            writeln!(f, "Outside schedule: {name}")?;
        }
        Ok(())
    }
}
