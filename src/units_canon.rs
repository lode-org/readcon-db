//! Canonical unit spellings (same preferred-atom table as
//! `readcon_core::units::canonicalize_unit_expression` on core git main).
//! crates.io `readcon-core` 0.14 has the SI parser but not that symbol,
//! so this crate keeps the rewrite here. Callers may write `A`, `ev`,
//! `femtosecond`; metadata stores `angstrom`, `eV`, `fs`.

#[cfg(any(test, feature = "python"))]
use std::collections::BTreeMap;

use crate::error::{Error, Result};

use readcon_core::types::meta;

/// Natural time unit eOn and ASE write: sqrt(amu * Angstrom^2 / eV).
///
/// readcon-core 0.16.2 parses this as a time (about 10.180505710759414 fs).
/// eOn hard-codes 10.1805055 fs. D10.
///
/// R. Goswami, MethodsX 2026, doi:10.1016/j.mex.2026.103899.
/// R. Goswami, MethodsX 2026, doi:10.1016/j.mex.2026.103851.
/// R. Goswami et al., J. Chem. Theory Comput. 2025, doi:10.1021/acs.jctc.5c00866.
/// S. T. Chill et al., Modelling and Simulation in Materials Science and Engineering 22 (2014) 055002, doi:10.1088/0965-0393/22/5/055002.
pub const NATURAL_TIME_UNIT: &str = "(amu*angstrom^2/eV)^0.5";

/// Minor from line 2. Absent means v3.0 when `spec_version` is 3 (D10, D15).
#[cfg(test)]
pub fn con_spec_minor(header: &readcon_core::types::FrameHeader) -> Option<u64> {
    header
        .metadata
        .get("con_spec_minor")
        .and_then(|v| v.as_u64())
}

/// Time unit of the velocities and of the clock.
///
/// [`readcon_core::units::velocity_file_time_unit`] is the rule. A major
/// below 4 is the natural unit, label or not. Major 4 uses `units.time`.
pub fn file_time_unit(
    header: &readcon_core::types::FrameHeader,
    override_unit: Option<&str>,
) -> Result<String> {
    let map = metadata_map(header);
    readcon_core::units::velocity_file_time_unit(header.spec_version, &map, override_unit)
        .map_err(|e| Error::Message(e.to_string()))
}

fn metadata_map(
    header: &readcon_core::types::FrameHeader,
) -> serde_json::Map<String, serde_json::Value> {
    header.metadata.to_map().into_iter().collect()
}

/// Origin of a frame being ingested into a corpus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrameIngestOrigin {
    /// Raw CON text (`append_trajectory_str`, `extend_trajectory_str`,
    /// `append_trajectory_path` without unit override). Stored bytes stay the
    /// verbatim source span; spec, clock numbers, and `units.time` stay as
    /// written in the file.
    RawText,
    /// Caller `readcon.ConFrame` serialized through `write_con_string`
    /// (`append_trajectory_frames` on a list, tuple, iterator, or `read_con`
    /// `ConFrameList`).
    #[cfg(any(test, feature = "python"))]
    BindingRewrite,
}

/// Caller header fields relevant to clock and spec resolution for one frame.
#[derive(Clone, Debug, PartialEq)]
#[cfg(any(test, feature = "python"))]
pub(crate) struct CallerFrameInfo {
    pub spec_version: u32,
    pub con_spec_minor: Option<serde_json::Value>,
    pub con_spec_patch: Option<serde_json::Value>,
    pub has_clock: bool,
    pub time_unit: Option<String>,
}

#[cfg(any(test, feature = "python"))]
impl CallerFrameInfo {
    pub(crate) fn from_metadata(
        spec_version: u32,
        meta: &BTreeMap<String, serde_json::Value>,
    ) -> Self {
        let time_unit = meta
            .get(meta::UNITS)
            .and_then(|units| units.get("time"))
            .and_then(|unit| unit.as_str())
            .map(str::trim)
            .filter(|unit| !unit.is_empty())
            .map(str::to_string);
        Self {
            spec_version,
            con_spec_minor: meta.get(meta::CON_SPEC_MINOR).cloned(),
            con_spec_patch: meta.get(meta::CON_SPEC_PATCH).cloned(),
            has_clock: metadata_has_clock(meta),
            time_unit,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_header(header: &readcon_core::types::FrameHeader) -> Self {
        Self {
            spec_version: header.spec_version,
            con_spec_minor: header.metadata.get(meta::CON_SPEC_MINOR).cloned(),
            con_spec_patch: header.metadata.get(meta::CON_SPEC_PATCH).cloned(),
            has_clock: frame_has_clock(header),
            time_unit: declared_time_unit(header).map(str::to_string),
        }
    }
}

/// Placeholder for non-python/non-test builds where only `RawText` is passed.
#[cfg(not(any(test, feature = "python")))]
pub(crate) struct CallerFrameInfo;

/// Pure per-frame decision for stored spec, clock numbers, and `units.time`.
///
/// Clock scaling and the `units.time` label update are always decided together
/// so a scaled clock never retains a stale pre-scale label.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct IngestedClockDecision {
    pub spec_version: u32,
    pub con_spec_minor: Option<serde_json::Value>,
    pub con_spec_patch: Option<serde_json::Value>,
    pub time: Option<f64>,
    pub timestep: Option<f64>,
    pub time_unit_label: Option<String>,
}

/// Decide the stored spec, clock numbers, and `units.time` label for one
/// ingested frame.
///
/// Every ingest path calls this per frame:
/// - [`FrameIngestOrigin::RawText`] keeps the raw frame unchanged so stored
///   spans keep their exact bytes and content hash.
/// - Binding rewrites (`append_trajectory_frames` on lists, iterators, and
///   `read_con` `ConFrameList`) keep a pre-3.1 clock on the caller's spec
///   without scaling, move a v3.1 (`spec == 3, minor >= 1`) clock into the
///   natural unit assigned by [`file_time_unit`] while updating `units.time`
///   together with the numbers, and keep major 4 on `units.time`.
pub(crate) fn decide_ingested_frame_clock(
    written: &readcon_core::types::ConFrame,
    caller: Option<&CallerFrameInfo>,
    origin: FrameIngestOrigin,
) -> Result<IngestedClockDecision> {
    let decision = IngestedClockDecision {
        spec_version: written.header.spec_version,
        con_spec_minor: written.header.metadata.get(meta::CON_SPEC_MINOR).cloned(),
        con_spec_patch: written.header.metadata.get(meta::CON_SPEC_PATCH).cloned(),
        time: written.header.time(),
        timestep: written.header.timestep(),
        time_unit_label: None,
    };

    match origin {
        FrameIngestOrigin::RawText => {
            let _ = caller;
            Ok(decision)
        }
        #[cfg(any(test, feature = "python"))]
        FrameIngestOrigin::BindingRewrite => {
            let mut decision = decision;
            let has_clock = frame_has_clock(&written.header);
            let has_vel = frame_has_velocities(written);

            if let Some(caller) = caller {
                if caller.spec_version < 4 && (caller.has_clock || has_clock) {
                    decision.spec_version = caller.spec_version;
                    decision.con_spec_minor = caller.con_spec_minor.clone();
                    decision.con_spec_patch = caller.con_spec_patch.clone();
                }
            }

            if has_clock || has_vel {
                let mut projected = written.header.clone();
                projected.spec_version = decision.spec_version;
                match &decision.con_spec_minor {
                    Some(minor) => {
                        projected
                            .metadata
                            .insert(meta::CON_SPEC_MINOR.to_string(), minor.clone());
                    }
                    None => {
                        projected.metadata.remove(meta::CON_SPEC_MINOR);
                    }
                }
                let file_unit = file_time_unit(&projected, None)?;

                let caller_minor = decision
                    .con_spec_minor
                    .as_ref()
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0);
                if has_clock && decision.spec_version == 3 && caller_minor >= 1 {
                    let caller_time_unit = match caller {
                        Some(c) => c.time_unit.as_deref(),
                        None => declared_time_unit(&written.header),
                    };
                    if let Some(caller_unit) = caller_time_unit
                        .map(str::trim)
                        .filter(|unit| !unit.is_empty())
                    {
                        let factor =
                            readcon_core::units::unit_conversion_factor(caller_unit, &file_unit)
                                .map_err(|e| Error::Message(e.to_string()))?;
                        if !factor.is_finite() || factor == 0.0 {
                            return Err(Error::Message(format!(
                                "time unit '{caller_unit}' has a zero scale"
                            )));
                        }
                        if (factor - 1.0).abs() >= 1e-15 {
                            decision.time = decision.time.map(|t| t * factor);
                            decision.timestep = decision.timestep.map(|dt| dt * factor);
                            decision.time_unit_label = Some(NATURAL_TIME_UNIT.to_string());
                        }
                    } else if let Some(written_unit) = declared_time_unit(&written.header) {
                        let differs =
                            readcon_core::units::unit_conversion_factor(written_unit, &file_unit)
                                .map(|f| !f.is_finite() || (f - 1.0).abs() >= 1e-15)
                                .unwrap_or(true);
                        if differs {
                            decision.time_unit_label = Some(NATURAL_TIME_UNIT.to_string());
                        }
                    }
                }
            }

            Ok(decision)
        }
    }
}

/// Apply an [`IngestedClockDecision`] unconditionally to `fr`.
///
/// Returns `true` when any header field changed.
pub(crate) fn apply_ingested_clock_decision(
    fr: &mut readcon_core::types::ConFrame,
    decision: &IngestedClockDecision,
) -> bool {
    let mut changed = false;

    if fr.header.spec_version != decision.spec_version {
        fr.header.spec_version = decision.spec_version;
        changed = true;
    }

    if fr.header.metadata.get(meta::CON_SPEC_MINOR) != decision.con_spec_minor.as_ref() {
        match &decision.con_spec_minor {
            Some(minor) => {
                fr.header
                    .metadata
                    .insert(meta::CON_SPEC_MINOR.to_string(), minor.clone());
            }
            None => {
                fr.header.metadata.remove(meta::CON_SPEC_MINOR);
            }
        }
        changed = true;
    }

    if fr.header.metadata.get(meta::CON_SPEC_PATCH) != decision.con_spec_patch.as_ref() {
        match &decision.con_spec_patch {
            Some(patch) => {
                fr.header
                    .metadata
                    .insert(meta::CON_SPEC_PATCH.to_string(), patch.clone());
            }
            None => {
                fr.header.metadata.remove(meta::CON_SPEC_PATCH);
            }
        }
        changed = true;
    }

    if fr.header.time() != decision.time {
        if let Some(t) = decision.time {
            fr.header.set_time(t);
            changed = true;
        }
    }

    if fr.header.timestep() != decision.timestep {
        if let Some(dt) = decision.timestep {
            fr.header.set_timestep(dt);
            changed = true;
        }
    }

    if let Some(label) = &decision.time_unit_label {
        if declared_time_unit(&fr.header) != Some(label.as_str()) {
            let mut units = match fr.header.units().cloned() {
                Some(serde_json::Value::Object(map)) => map,
                _ => default_con_units().as_object().cloned().unwrap_or_default(),
            };
            units.insert("time".to_string(), serde_json::Value::String(label.clone()));
            fr.header.set_units(serde_json::Value::Object(units));
            changed = true;
        }
    }

    changed
}

fn preferred_atom(alias: &str) -> Option<&'static str> {
    Some(match alias.trim().to_ascii_lowercase().as_str() {
        "a" | "å" | "angstrom" | "ångstrom" => "angstrom",
        "nm" | "nanometer" | "nanometre" => "nm",
        "m" | "meter" | "metre" => "m",
        "bohr" | "a0" => "bohr",
        "fs" | "femtosecond" | "femtoseconds" => "fs",
        "ps" | "picosecond" | "picoseconds" => "ps",
        "ns" | "nanosecond" | "nanoseconds" => "ns",
        "s" | "sec" | "second" | "seconds" => "s",
        "ev" => "eV",
        "mev" => "meV",
        "hartree" | "ha" => "hartree",
        "j" | "joule" => "J",
        "kj" => "kJ",
        "kcal" => "kcal",
        "amu" | "u" | "dalton" | "da" => "amu",
        "kg" | "kilogram" => "kg",
        "mol" => "mol",
        _ => return None,
    })
}

/// Validate with the SI parser and rewrite aliases to preferred names.
pub fn canonicalize_unit(expr: &str) -> Result<String> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Err(Error::Message("empty unit".into()));
    }
    readcon_core::units::unit_conversion_factor(trimmed, trimmed)
        .map_err(|e| Error::Message(e.to_string()))?;
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    let mut out = String::new();
    let bytes = compact.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'*' | b'/' | b'(' | b')' | b'^') {
            if !out.is_empty() && !out.ends_with(' ') && b != b')' && b != b'^' {
                out.push(' ');
            }
            out.push(b as char);
            if b != b'(' && b != b'^' {
                out.push(' ');
            }
            i += 1;
            continue;
        }
        if b == b'-' || b.is_ascii_digit() || b == b'.' {
            out.push(b as char);
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphabetic() || bytes[i] > 127) {
            i += 1;
        }
        if start == i {
            return Err(Error::Message(format!("bad unit token in '{expr}'")));
        }
        let atom = &compact[start..i];
        let pref = preferred_atom(atom).unwrap_or(atom);
        out.push_str(pref);
    }
    Ok(out.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// Rewrite a units object so aliases become the canonical names stored in CON metadata.
pub fn canonicalize_units_object(units: serde_json::Value) -> Result<serde_json::Value> {
    let obj = units
        .as_object()
        .ok_or_else(|| Error::Message("units must be an object".into()))?;
    let mut out = serde_json::Map::new();
    for (k, v) in obj {
        let Some(s) = v.as_str() else {
            return Err(Error::Message(format!("units.{k} must be a string")));
        };
        out.insert(k.clone(), serde_json::Value::String(canonicalize_unit(s)?));
    }
    Ok(serde_json::Value::Object(out))
}

/// LODE CON defaults when a dimension is missing (spec v3).
///
/// `time: fs` is only a label default. Below major 4 the clock and the
/// velocities are the natural unit, including when `units.time` is absent.
pub fn default_con_units() -> serde_json::Value {
    serde_json::json!({
        "length": "angstrom",
        "energy": "eV",
        "mass": "amu",
        "time": "fs"
    })
}

fn dim_unit<'a>(u: &'a serde_json::Value, dim: &str, default: &'a str) -> &'a str {
    u.get(dim).and_then(|v| v.as_str()).unwrap_or(default)
}

fn dim_factor(
    old: &serde_json::Value,
    new: &serde_json::Value,
    dim: &str,
    default: &str,
) -> Result<f64> {
    let from = dim_unit(old, dim, default);
    let to = dim_unit(new, dim, from);
    if from == to {
        return Ok(1.0);
    }
    readcon_core::units::unit_conversion_factor(from, to).map_err(|e| Error::Message(e.to_string()))
}

/// Merge `new` onto existing (or CON default) units. Rewrites aliases.
pub fn merge_units(
    old: Option<&serde_json::Value>,
    new: serde_json::Value,
) -> Result<serde_json::Value> {
    let new = canonicalize_units_object(new)?;
    let mut out = match old.and_then(|v| v.as_object()) {
        Some(m) => m.clone(),
        None => default_con_units().as_object().cloned().unwrap_or_default(),
    };
    if let Some(n) = new.as_object() {
        for (k, v) in n {
            out.insert(k.clone(), v.clone());
        }
    }
    Ok(serde_json::Value::Object(out))
}

fn declared_time_unit(header: &readcon_core::types::FrameHeader) -> Option<&str> {
    header
        .unit_for("time")
        .map(str::trim)
        .filter(|unit| !unit.is_empty())
}

pub(crate) fn frame_has_clock(header: &readcon_core::types::FrameHeader) -> bool {
    if header.time().is_some() {
        return true;
    }
    matches!(header.timestep(), Some(dt) if dt.is_finite() && dt > 0.0)
}

/// `time`, or a finite `timestep` greater than zero. Same predicate as
/// [`frame_has_clock`].
#[cfg(any(test, feature = "python"))]
fn metadata_has_clock(metadata: &BTreeMap<String, serde_json::Value>) -> bool {
    if metadata
        .get(meta::TIME)
        .and_then(serde_json::Value::as_f64)
        .is_some()
    {
        return true;
    }
    matches!(
        metadata.get(meta::TIMESTEP).and_then(serde_json::Value::as_f64),
        Some(dt) if dt.is_finite() && dt > 0.0
    )
}

pub(crate) fn frame_has_velocities(fr: &readcon_core::types::ConFrame) -> bool {
    fr.velocities.nrows() > 0 || fr.atom_data.iter().any(|atom| atom.velocity().is_some())
}

/// Major 4 with a clock or velocities needs `units.time`.
///
/// A major below 4 does not: [`file_time_unit`] assigns the natural unit.
fn require_declared_v31_time(fr: &readcon_core::types::ConFrame) -> Result<()> {
    if !frame_has_clock(&fr.header) && !frame_has_velocities(fr) {
        return Ok(());
    }
    let _ = file_time_unit(&fr.header, None)?;
    Ok(())
}

/// Scale stored numbers so `new_units` is an honest label (not a relabel).
///
/// The clock and the velocities use [`file_time_unit`]. A major below 4
/// stays in the natural unit when the time label changes. Major 4 scales
/// both by `units.time`. A missing major-4 `units.time` is an error when
/// the frame has a clock or velocities.
pub fn rescale_frame_units(
    fr: &mut readcon_core::types::ConFrame,
    new_units: &serde_json::Value,
) -> Result<()> {
    require_declared_v31_time(fr)?;
    let old = fr.header.units().cloned().unwrap_or_else(default_con_units);
    let lf = dim_factor(&old, new_units, "length", "angstrom")?;
    let ef = dim_factor(&old, new_units, "energy", "eV")?;
    let mf = dim_factor(&old, new_units, "mass", "amu")?;
    let tf = if frame_has_clock(&fr.header) || frame_has_velocities(fr) {
        let old_clock = file_time_unit(&fr.header, None)?;
        let mut projected = fr.header.clone();
        projected.set_units(new_units.clone());
        let new_clock = file_time_unit(&projected, None)?;
        readcon_core::units::unit_conversion_factor(&old_clock, &new_clock)
            .map_err(|e| Error::Message(e.to_string()))?
    } else {
        1.0
    };
    let vel_tf = tf;
    let vf = lf / vel_tf;
    let ff = ef / lf;
    if lf != 1.0 {
        fr.header.boxl[0] *= lf;
        fr.header.boxl[1] *= lf;
        fr.header.boxl[2] *= lf;
        if let Some(mut arr) = fr.header.metadata.get("lattice_vectors").cloned() {
            if let Some(rows) = arr.as_array_mut() {
                for row in rows {
                    if let Some(cs) = row.as_array_mut() {
                        for c in cs {
                            if let Some(x) = c.as_f64() {
                                *c = serde_json::Value::from(x * lf);
                            }
                        }
                    }
                }
                fr.header.metadata.insert("lattice_vectors".into(), arr);
            }
        }
    }
    if tf != 1.0 {
        if let Some(t) = fr.header.time() {
            fr.header.set_time(t * tf);
        }
        if let Some(dt) = fr.header.timestep() {
            fr.header.set_timestep(dt * tf);
        }
    }
    if ef != 1.0 {
        if let Some(e) = fr.header.energy() {
            fr.header.set_energy(e * ef);
        }
    }
    let n = fr.positions.nrows();
    let has_vel = fr.velocities.nrows() == n;
    let has_frc = fr.forces.nrows() == n;
    let has_eng = fr.atom_energies.len() == n;
    for i in 0..n {
        if lf != 1.0 {
            let mut p = fr.positions.as_f64_row(i);
            p[0] *= lf;
            p[1] *= lf;
            p[2] *= lf;
            fr.positions.set_f64_row(i, p);
        }
        if has_vel && vf != 1.0 {
            let mut v = fr.velocities.as_f64_row(i);
            v[0] *= vf;
            v[1] *= vf;
            v[2] *= vf;
            fr.velocities.set_f64_row(i, v);
        }
        if has_frc && ff != 1.0 {
            let mut f = fr.forces.as_f64_row(i);
            f[0] *= ff;
            f[1] *= ff;
            f[2] *= ff;
            fr.forces.set_f64_row(i, f);
        }
        if has_eng && ef != 1.0 {
            let e = fr.atom_energies.get_f64(i);
            fr.atom_energies.set_f64(i, e * ef);
        }
        if fr.masses.len() == n && mf != 1.0 {
            let m = fr.masses.get_f64(i);
            fr.masses.set_f64(i, m * mf);
        }
        // A section the arrays do not hold is scaled on the atom itself.
        if let Some(a) = fr.atom_data.get_mut(i) {
            if let Some(mut v) = a.velocity().filter(|_| !has_vel) {
                if vf != 1.0 {
                    v[0] *= vf;
                    v[1] *= vf;
                    v[2] *= vf;
                    a.set_velocity(Some(v));
                }
            }
            if let Some(mut f) = a.force().filter(|_| !has_frc) {
                if ff != 1.0 {
                    f[0] *= ff;
                    f[1] *= ff;
                    f[2] *= ff;
                    a.set_force(Some(f));
                }
            }
            if let Some(e) = a.energy().filter(|_| !has_eng) {
                if ef != 1.0 {
                    a.set_energy(Some(e * ef));
                }
            }
        }
    }
    // A parsed frame's atoms can share storage with these arrays, so they
    // are copied from the arrays instead of being scaled a second time.
    fr.sync_atom_data_from_arrays();
    if mf != 1.0 {
        for m in &mut fr.header.masses_per_type {
            *m *= mf;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn aliases_to_preferred() {
        assert_eq!(canonicalize_unit("A").unwrap(), "angstrom");
        assert_eq!(canonicalize_unit("ev").unwrap(), "eV");
        assert_eq!(canonicalize_unit("femtosecond").unwrap(), "fs");
        assert_eq!(canonicalize_unit("eV/angstrom").unwrap(), "eV / angstrom");
        let u = canonicalize_units_object(serde_json::json!({"time": "femtosecond"})).unwrap();
        assert_eq!(u["time"], "fs");
        assert!(u.get("length").is_none());
    }

    fn load_fixture(name: &str) -> readcon_core::types::ConFrame {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("resources/test")
            .join(name);
        let text = std::fs::read_to_string(path).unwrap();
        readcon_core::iterators::ConFrameIterator::new(&text)
            .next()
            .unwrap()
            .unwrap()
    }

    fn mark_v31(fr: &mut readcon_core::types::ConFrame) {
        fr.header.spec_version = 3;
        fr.header
            .metadata
            .insert("con_spec_minor".into(), serde_json::json!(1));
    }

    #[test]
    fn v31_clock_without_time_is_not_femtoseconds() {
        let mut fr = load_fixture("tiny_cuh2.con");
        mark_v31(&mut fr);
        fr.header.set_time(12.5);
        fr.header
            .set_units(serde_json::json!({"length": "angstrom", "energy": "eV"}));
        let box0 = fr.header.boxl[0];
        rescale_frame_units(
            &mut fr,
            &serde_json::json!({"length": "nm", "energy": "eV", "time": "ps"}),
        )
        .unwrap();
        let lf = readcon_core::units::unit_conversion_factor("angstrom", "nm").unwrap();
        assert!((fr.header.time().unwrap() - 12.5).abs() < 1e-15);
        assert!((fr.header.boxl[0] - box0 * lf).abs() < 1e-9);
        assert!(fr.header.unit_for("time").is_none());
    }

    #[test]
    fn v31_timestep_without_time_is_not_femtoseconds() {
        let mut fr = load_fixture("tiny_cuh2.con");
        mark_v31(&mut fr);
        fr.header.metadata.remove("time");
        fr.header.set_timestep(10.0);
        fr.header
            .set_units(serde_json::json!({"length": "angstrom", "energy": "eV", "time": "  "}));
        rescale_frame_units(
            &mut fr,
            &serde_json::json!({"length": "angstrom", "energy": "eV", "time": "ps"}),
        )
        .unwrap();
        assert!((fr.header.timestep().unwrap() - 10.0).abs() < 1e-15);
    }

    #[test]
    fn v31_velocities_without_time_are_not_femtoseconds() {
        let mut fr = load_fixture("tiny_cuh2.convel");
        mark_v31(&mut fr);
        fr.header.metadata.remove("time");
        fr.header.set_units(serde_json::json!({
            "length": "angstrom",
            "energy": "eV",
            "mass": "amu"
        }));
        let vx = fr.velocities.as_f64_row(0)[0];
        rescale_frame_units(
            &mut fr,
            &serde_json::json!({"length": "nm", "energy": "eV", "time": "ps"}),
        )
        .unwrap();
        let lf = readcon_core::units::unit_conversion_factor("angstrom", "nm").unwrap();
        assert!((fr.velocities.as_f64_row(0)[0] - vx * lf).abs() < 1e-9);
    }

    #[test]
    fn v31_declared_time_still_converts() {
        let mut fr = load_fixture("tiny_cuh2.convel");
        mark_v31(&mut fr);
        fr.header.set_time(12.5);
        fr.header.set_units(serde_json::json!({
            "length": "angstrom",
            "energy": "eV",
            "mass": "amu",
            "time": "fs"
        }));
        let vx = fr.velocities.as_f64_row(0)[0];
        rescale_frame_units(
            &mut fr,
            &serde_json::json!({
                "length": "angstrom",
                "energy": "eV",
                "mass": "amu",
                "time": "ps"
            }),
        )
        .unwrap();
        assert!((fr.header.time().unwrap() - 12.5).abs() < 1e-12);
        assert!((fr.velocities.as_f64_row(0)[0] - vx).abs() < 1e-12);
    }

    #[test]
    fn major4_declared_time_converts_clock_and_velocities() {
        let mut fr = load_fixture("tiny_cuh2.convel");
        fr.header.spec_version = 4;
        fr.header.set_time(12.5);
        fr.header.set_units(serde_json::json!({
            "length": "angstrom",
            "energy": "eV",
            "mass": "amu",
            "time": "fs"
        }));
        let vx = fr.velocities.as_f64_row(0)[0];
        let tf = readcon_core::units::unit_conversion_factor("fs", "ps").unwrap();
        rescale_frame_units(
            &mut fr,
            &serde_json::json!({
                "length": "angstrom",
                "energy": "eV",
                "mass": "amu",
                "time": "ps"
            }),
        )
        .unwrap();
        assert!((fr.header.time().unwrap() - 12.5 * tf).abs() < 1e-12);
        assert!((fr.velocities.as_f64_row(0)[0] - vx / tf).abs() < 1e-9);
    }

    #[test]
    fn rescale_scales_each_view_once() {
        let mut fr = load_fixture("tiny_cuh2_vel_forces.con");
        let n = fr.atom_data.len();
        let pos: Vec<_> = (0..n).map(|i| fr.positions.as_f64_row(i)).collect();
        let vel: Vec<_> = (0..n).map(|i| fr.velocities.as_f64_row(i)).collect();
        let frc: Vec<_> = (0..n).map(|i| fr.forces.as_f64_row(i)).collect();
        let lf = readcon_core::units::unit_conversion_factor("angstrom", "nm").unwrap();
        rescale_frame_units(
            &mut fr,
            &serde_json::json!({"length": "nm", "energy": "eV", "mass": "amu", "time": "fs"}),
        )
        .unwrap();
        for i in 0..n {
            let p = pos[i].map(|c| c * lf);
            let v = vel[i].map(|c| c * lf);
            let f = frc[i].map(|c| c * (1.0 / lf));
            let a = &fr.atom_data[i];
            assert_eq!(fr.positions.as_f64_row(i), p, "positions row {i}");
            assert_eq!(fr.xyz_at(i), p, "atom {i} coordinates");
            assert_eq!(fr.velocities.as_f64_row(i), v, "velocities row {i}");
            assert_eq!(a.velocity(), Some(v), "atom {i} velocity");
            assert_eq!(fr.forces.as_f64_row(i), f, "forces row {i}");
            assert_eq!(a.force(), Some(f), "atom {i} force");
        }
    }

    #[test]
    fn v30_clock_without_time_stays_natural() {
        let mut fr = load_fixture("tiny_cuh2.con");
        fr.header.spec_version = 3;
        fr.header.metadata.remove("con_spec_minor");
        fr.header.set_time(12.5);
        fr.header
            .set_units(serde_json::json!({"length": "angstrom", "energy": "eV"}));
        rescale_frame_units(
            &mut fr,
            &serde_json::json!({"length": "angstrom", "energy": "eV", "time": "ps"}),
        )
        .unwrap();
        assert!((fr.header.time().unwrap() - 12.5).abs() < 1e-12);
    }

    fn meta_of(value: serde_json::Value) -> BTreeMap<String, serde_json::Value> {
        value.as_object().unwrap().clone().into_iter().collect()
    }

    fn binding_round_trip(fr: &readcon_core::types::ConFrame) -> readcon_core::types::ConFrame {
        let caller = CallerFrameInfo::from_header(&fr.header);
        let mut rewritten = readcon_core::writer::binding_rewrite_frame(fr).unwrap();
        let decision = decide_ingested_frame_clock(
            &rewritten,
            Some(&caller),
            FrameIngestOrigin::BindingRewrite,
        )
        .unwrap();
        apply_ingested_clock_decision(&mut rewritten, &decision);
        rewritten
    }

    #[test]
    fn pre31_clock_keeps_spec_and_leaves_clock_and_velocities_unscaled() {
        for (fixture, spec, minor, units) in [
            ("tiny_cuh2.convel", 2, None, None),
            (
                "tiny_cuh2.convel",
                2,
                None,
                Some(serde_json::json!({"length": "angstrom", "energy": "eV", "time": "ps"})),
            ),
            (
                "tiny_cuh2.con",
                2,
                None,
                Some(serde_json::json!({"length": "angstrom", "energy": "eV", "time": "fs"})),
            ),
            (
                "tiny_cuh2.convel",
                3,
                Some(0),
                Some(serde_json::json!({"length": "angstrom", "energy": "eV", "time": "ps"})),
            ),
            (
                "tiny_cuh2.convel",
                3,
                None,
                Some(serde_json::json!({"length": "angstrom", "energy": "eV", "time": "ps"})),
            ),
            (
                "tiny_cuh2.convel",
                3,
                None,
                Some(serde_json::json!({"length": "angstrom", "energy": "eV", "time": "fs"})),
            ),
        ] {
            let mut fr = load_fixture(fixture);
            fr.header.spec_version = spec;
            match minor {
                Some(m) => {
                    fr.header
                        .metadata
                        .insert(meta::CON_SPEC_MINOR.to_string(), serde_json::json!(m));
                }
                None => {
                    fr.header.metadata.remove(meta::CON_SPEC_MINOR);
                }
            }
            fr.header.set_time(12.5);
            fr.header.set_timestep(1.25);
            if let Some(u) = units {
                fr.header.set_units(u);
            } else {
                fr.header.metadata.remove(meta::UNITS);
            }
            let first = binding_round_trip(&fr);
            assert_eq!(first.header.spec_version, spec);
            assert_eq!(con_spec_minor(&first.header), minor);
            assert!(first.header.metadata.get(meta::CON_SPEC_PATCH).is_none());
            assert!((first.header.time().unwrap() - 12.5).abs() < 1e-15);
            assert!((first.header.timestep().unwrap() - 1.25).abs() < 1e-15);
            if frame_has_velocities(&fr) {
                assert!(
                    (first.velocities.as_f64_row(0)[0] - fr.velocities.as_f64_row(0)[0]).abs()
                        < 1e-15
                );
            }
            // Second pass is idempotent.
            let second = binding_round_trip(&first);
            assert_eq!(second.header.spec_version, spec);
            assert_eq!(con_spec_minor(&second.header), minor);
            assert!((second.header.time().unwrap() - 12.5).abs() < 1e-15);
            assert!((second.header.timestep().unwrap() - 1.25).abs() < 1e-15);
        }
    }

    #[test]
    fn v31_ps_clock_without_velocities_updates_label_and_is_idempotent() {
        let mut bare = load_fixture("tiny_cuh2.con");
        assert!(!frame_has_velocities(&bare));
        mark_v31(&mut bare);
        bare.header.set_time(12.5);
        bare.header.set_timestep(1.25);
        bare.header.set_units(serde_json::json!({
            "length": "angstrom",
            "energy": "eV",
            "mass": "amu",
            "time": "ps"
        }));
        let first = binding_round_trip(&bare);
        let factor = readcon_core::units::unit_conversion_factor("ps", NATURAL_TIME_UNIT).unwrap();
        assert_eq!(first.header.spec_version, 3);
        assert_eq!(con_spec_minor(&first.header), Some(1));
        assert_eq!(first.header.unit_for("time"), Some(NATURAL_TIME_UNIT));
        assert!((first.header.time().unwrap() - 12.5 * factor).abs() < 1e-9);
        assert!((first.header.timestep().unwrap() - 1.25 * factor).abs() < 1e-9);

        let second = binding_round_trip(&first);
        assert_eq!(second.header.spec_version, 3);
        assert_eq!(con_spec_minor(&second.header), Some(1));
        assert_eq!(second.header.unit_for("time"), Some(NATURAL_TIME_UNIT));
        assert!((second.header.time().unwrap() - 12.5 * factor).abs() < 1e-9);
        assert!((second.header.timestep().unwrap() - 1.25 * factor).abs() < 1e-9);
    }

    #[test]
    fn v31_ps_clock_with_velocities_updates_label_and_is_idempotent() {
        let mut v31 = load_fixture("tiny_cuh2.convel");
        mark_v31(&mut v31);
        v31.header.set_time(12.5);
        v31.header.set_timestep(1.25);
        v31.header.set_units(serde_json::json!({
            "length": "angstrom",
            "energy": "eV",
            "mass": "amu",
            "time": "ps"
        }));
        let vx = v31.velocities.as_f64_row(0)[0];
        let first = binding_round_trip(&v31);
        let factor = readcon_core::units::unit_conversion_factor("ps", NATURAL_TIME_UNIT).unwrap();
        assert_eq!(first.header.spec_version, 3);
        assert_eq!(con_spec_minor(&first.header), Some(1));
        assert_eq!(first.header.unit_for("time"), Some(NATURAL_TIME_UNIT));
        assert!((first.header.time().unwrap() - 12.5 * factor).abs() < 1e-9);
        assert!((first.header.timestep().unwrap() - 1.25 * factor).abs() < 1e-9);
        assert!((first.velocities.as_f64_row(0)[0] - vx).abs() < 1e-15);

        let second = binding_round_trip(&first);
        assert_eq!(second.header.unit_for("time"), Some(NATURAL_TIME_UNIT));
        assert!((second.header.time().unwrap() - 12.5 * factor).abs() < 1e-9);
        assert!((second.velocities.as_f64_row(0)[0] - vx).abs() < 1e-15);
    }

    #[test]
    fn v31_clock_without_time_is_not_relabelled_fs() {
        let mut fr = load_fixture("tiny_cuh2.con");
        mark_v31(&mut fr);
        fr.header.set_time(12.5);
        fr.header
            .set_units(serde_json::json!({"length": "angstrom", "energy": "eV"}));
        let first = binding_round_trip(&fr);
        assert_eq!(first.header.spec_version, 3);
        assert_eq!(con_spec_minor(&first.header), Some(1));
        assert!(first.header.unit_for("time").is_none());
        assert!((first.header.time().unwrap() - 12.5).abs() < 1e-15);
    }

    #[test]
    fn major4_clock_keeps_declared_unit_and_rejects_missing_unit() {
        let mut fr = load_fixture("tiny_cuh2.convel");
        fr.header.spec_version = 4;
        fr.header.set_time(12.5);
        fr.header.set_timestep(1.25);
        fr.header.set_units(serde_json::json!({
            "length": "angstrom",
            "energy": "eV",
            "mass": "amu",
            "time": "ps"
        }));
        let stored = binding_round_trip(&fr);
        assert_eq!(stored.header.spec_version, 4);
        assert_eq!(stored.header.unit_for("time"), Some("ps"));
        assert!((stored.header.time().unwrap() - 12.5).abs() < 1e-15);

        let mut missing = load_fixture("tiny_cuh2.convel");
        missing.header.spec_version = 4;
        missing.header.set_units(serde_json::json!({
            "length": "angstrom",
            "energy": "eV",
            "mass": "amu"
        }));
        let err = decide_ingested_frame_clock(&missing, None, FrameIngestOrigin::BindingRewrite)
            .unwrap_err()
            .to_string();
        assert!(err.contains("units.time"), "{err}");
    }

    #[test]
    fn raw_text_origin_keeps_frame_unchanged() {
        let mut fr = load_fixture("tiny_cuh2.con");
        mark_v31(&mut fr);
        fr.header.set_time(12.5);
        fr.header.set_units(serde_json::json!({
            "length": "angstrom",
            "energy": "eV",
            "time": "ps"
        }));
        let decision = decide_ingested_frame_clock(&fr, None, FrameIngestOrigin::RawText).unwrap();
        assert!(!apply_ingested_clock_decision(&mut fr, &decision));
        assert_eq!(fr.header.spec_version, 3);
        assert_eq!(fr.header.unit_for("time"), Some("ps"));
        assert!((fr.header.time().unwrap() - 12.5).abs() < 1e-15);
    }

    #[test]
    fn frame_without_clock_or_velocities_invents_no_time() {
        let fr = load_fixture("tiny_cuh2.con");
        let caller = CallerFrameInfo::from_metadata(2, &meta_of(serde_json::json!({})));
        let decision =
            decide_ingested_frame_clock(&fr, Some(&caller), FrameIngestOrigin::BindingRewrite)
                .unwrap();
        assert!(decision.time.is_none());
        assert!(decision.timestep.is_none());
        assert!(decision.time_unit_label.is_none());
    }
}
