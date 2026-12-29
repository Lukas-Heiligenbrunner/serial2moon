//! Execute a `gcode/script` payload: intercept Klipper-specific commands, translate
//! Klipper-isms to Marlin, forward standard G-code to the printer.
//!
//! Invariant (the load-bearing one): **every command must complete with success** so the
//! Klipper API call returns and Moonraker never hangs. Unknown extended commands are
//! acked-and-logged rather than dropped silently.

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};
use tracing::{debug, info, warn};

use crate::app::App;
use crate::state::{KlippyState, PrinterState, StateHandle, sheet_macro_name};

/// Run a (possibly multi-line) script to completion.
pub async fn execute(app: &App, script: &str) -> Result<()> {
    for raw in script.split('\n') {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        execute_line(app, line).await?;
    }
    Ok(())
}

async fn execute_line(app: &App, line: &str) -> Result<()> {
    let word = line
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();

    match word.as_str() {
        // ---- Print control (handled by the print job manager) ----
        "SDCARD_PRINT_FILE" => {
            let filename = param_str(line, "FILENAME").unwrap_or_default();
            if let Err(e) = app.print.start(app, &filename).await {
                // Make the failure visible: a quiet error here looks like "nothing happens"
                // in the UI. The usual cause is a gcode-dir mismatch with Moonraker.
                let dir = app.config.gcode_dir.display();
                warn!(%filename, gcode_dir = %dir, error = %e, "failed to start print");
                let _ = app.console.send(format!(
                    "!! Cannot start '{filename}': {e}. Searched gcode dir: {dir}"
                ));
                return Err(e);
            }
        }
        "PAUSE" => app.print.pause(&app.state).await?,
        "RESUME" => app.print.resume(&app.state).await?,
        "CANCEL_PRINT" => app.print.cancel().await?,
        "SDCARD_RESET_FILE" => app.print.reset_file(&app.state).await?,

        // ---- Restart (also reachable via the gcode/restart API endpoints) ----
        "RESTART" => app.serial.restart().await?,
        "FIRMWARE_RESTART" => app.serial.firmware_restart().await?,

        // ---- Host power control (handled by a host-side watcher; see config) ----
        "HOST_REBOOT" => host_control(app, "reboot").await?,
        "HOST_SHUTDOWN" => host_control(app, "shutdown").await?,

        // ---- Console help ----
        "HELP" => help(app),

        // ---- Console message, like Klipper's [respond] module ----
        "RESPOND" => {
            let _ = app.console.send(respond_line(line));
        }

        // ---- Steel-sheet profiles (Prusa M850) ----
        name if name.starts_with("SHEET_") => select_sheet(app, name).await?,

        // ---- Emergency stop ----
        "M112" => emergency_stop(app).await?,

        // ---- Klipper-isms translated to Marlin ----
        "SET_HEATER_TEMPERATURE" => {
            let heater = param_str(line, "HEATER").unwrap_or_else(|| "extruder".into());
            let target = param_f64(line, "TARGET").unwrap_or(0.0);
            if heater.eq_ignore_ascii_case("heater_bed") {
                set_bed_target(app, target).await?;
            } else {
                set_ext_target(app, target).await?;
            }
        }
        "TURN_OFF_HEATERS" => {
            set_ext_target(app, 0.0).await?;
            set_bed_target(app, 0.0).await?;
        }
        "SET_FAN_SPEED" => {
            let speed = param_f64(line, "SPEED").unwrap_or(0.0).clamp(0.0, 1.0);
            forward_fan(app, speed).await?;
        }

        // ---- Layer info from the slicer (also intercepted in print files) ----
        PRINT_STATS_INFO => {
            apply_print_stats_info(&app.state, line);
        }

        // ---- No-op Klipper features (ack only) ----
        w if NOOP_COMMANDS.contains(&w) => {
            debug!(command = w, "acked Klipper-only command as no-op");
        }

        // ---- Standard G/M codes ----
        w if is_marlin_code(w) => {
            optimistic_update(app, line, w);
            app.serial.send_high(line.to_string()).await?;
        }

        // ---- Unknown extended command: ack and log, never hang ----
        other => {
            info!(command = other, "unknown command acked as no-op");
        }
    }
    Ok(())
}

const PRINT_STATS_INFO: &str = "SET_PRINT_STATS_INFO";

/// If `line` is Klipper's `SET_PRINT_STATS_INFO [TOTAL_LAYER=<n>] [CURRENT_LAYER=<n>]`, apply
/// it to the state and return true. Slicers put it into the print file at every layer change,
/// so the print job calls this too: Marlin doesn't know the command. A value that isn't a
/// whole number is treated as not given.
pub fn apply_print_stats_info(state: &StateHandle, line: &str) -> bool {
    let is_command = line
        .split_whitespace()
        .next()
        .is_some_and(|word| word.eq_ignore_ascii_case(PRINT_STATS_INFO));
    if is_command {
        let layer = |key| param_str(line, key).and_then(|v| v.parse::<u64>().ok());
        let (total, current) = (layer("TOTAL_LAYER"), layer("CURRENT_LAYER"));
        state.update(move |s| s.set_print_stats_info(total, current));
    }
    is_command
}

/// Klipper macros/commands we accept but don't forward to a Marlin printer.
const NOOP_COMMANDS: &[&str] = &[
    "SET_PRESSURE_ADVANCE",
    "SET_VELOCITY_LIMIT",
    "SET_GCODE_OFFSET",
    "SET_GCODE_VARIABLE",
    "BED_MESH_CALIBRATE",
    "BED_MESH_PROFILE",
    "BED_MESH_CLEAR",
    "Z_TILT_ADJUST",
    "QUAD_GANTRY_LEVEL",
    "SAVE_CONFIG",
    "STATUS",
    "CLEAR_PAUSE",
    "SET_DISPLAY_GROUP",
];

/// True for `G<digit...>` / `M<digit...>` style codes.
fn is_marlin_code(word: &str) -> bool {
    let mut chars = word.chars();
    matches!(chars.next(), Some('G') | Some('M') | Some('T'))
        && chars.next().is_some_and(|c| c.is_ascii_digit())
}

/// Print a summary of recognized commands to the console (Klipper's `HELP` equivalent).
fn help(app: &App) {
    const LINES: &[&str] = &[
        "serial2moon bridge — recognized control commands:",
        "  PAUSE / RESUME / CANCEL_PRINT          control the active print",
        "  SDCARD_PRINT_FILE FILENAME=\"x.gcode\"   start a print",
        "  SET_HEATER_TEMPERATURE HEATER=extruder|heater_bed TARGET=<C>",
        "  TURN_OFF_HEATERS                       all heaters off",
        "  SET_FAN_SPEED SPEED=<0..1>             part-cooling fan",
        "  M112                                   emergency stop",
        "Standard Marlin G-code (G0/G1/G28/M104/M105/M115/...) is sent to the printer.",
        "Other Klipper macros are accepted and ignored.",
    ];
    for line in LINES {
        let _ = app.console.send((*line).to_string());
    }
}

/// Extended commands with real behavior, answered by the `gcode/help` endpoint as
/// `{command: description}` like Klipper. Moonraker relays it as `/printer/gcode/help`:
/// Mainsail completes console commands from it and Home Assistant creates a macro button
/// per entry. It must never be empty — Moonraker turns an empty result into `"ok"`.
/// Accepted-but-ignored [`NOOP_COMMANDS`] are left out on purpose.
pub fn help_map(state: &PrinterState) -> Map<String, Value> {
    // Wording follows Klipper's own help strings where the command behaves the same.
    const BUILTIN: &[(&str, &str)] = &[
        (
            "HELP",
            "Report the list of available extended G-Code commands",
        ),
        ("PAUSE", "Pauses the current print"),
        ("RESUME", "Resumes the print from a pause"),
        ("CANCEL_PRINT", "Cancel the current print"),
        (
            "SDCARD_PRINT_FILE",
            "Loads a SD file and starts the print. May include files in subdirectories.",
        ),
        (
            "SDCARD_RESET_FILE",
            "Clears the finished print's state (refused while printing)",
        ),
        ("SET_HEATER_TEMPERATURE", "Sets a heater temperature"),
        ("TURN_OFF_HEATERS", "Turn off all heaters"),
        ("SET_FAN_SPEED", "Sets the speed of the part-cooling fan"),
        (
            PRINT_STATS_INFO,
            "Pass slicer info like the current and total layer",
        ),
        (
            "RESTART",
            "Re-initialize the printer over the existing serial link",
        ),
        (
            "FIRMWARE_RESTART",
            "Drop and reopen the serial connection to the printer",
        ),
    ];
    let mut m: Map<String, Value> = BUILTIN
        .iter()
        .map(|(cmd, desc)| ((*cmd).to_string(), Value::from(*desc)))
        .collect();
    for sheet in &state.sheets {
        m.insert(
            sheet_macro_name(&sheet.label),
            format!(
                "Activate steel sheet '{}' with its stored live-Z",
                sheet.label
            )
            .into(),
        );
    }
    if state.host_control {
        m.insert("HOST_REBOOT".into(), "Reboot the host computer".into());
        m.insert("HOST_SHUTDOWN".into(), "Shut down the host computer".into());
    }
    m
}

/// Activate a steel sheet (Prusa `M850`), applying its stored live-Z. Includes the known
/// Z so it's a definite "set + activate" (M850 only reports when Z/L are omitted).
async fn select_sheet(app: &App, macro_name: &str) -> Result<()> {
    let sheets = app.state.snapshot().sheets.clone();
    let sheet = sheets
        .iter()
        .find(|s| sheet_macro_name(&s.label) == macro_name);
    match sheet {
        Some(s) => {
            info!(macro_name, id = s.id, z = ?s.z, "selecting steel sheet");
            let cmd = match s.z {
                Some(z) => format!("M850 S{} Z{z:.4} A1", s.id),
                None => format!("M850 S{} A1", s.id),
            };
            app.serial.send_high(cmd).await?;
            // Reflect the selection in the status line (Mainsail can't highlight the button).
            let label = s.label.clone();
            app.state
                .update(move |st| st.display_message = format!("Active sheet: {label}"));
            Ok(())
        }
        None => bail!("unknown steel sheet '{macro_name}'"),
    }
}

/// Format a Klipper `RESPOND [TYPE=echo|command|error] [PREFIX=..] MSG=..` as a console
/// line, e.g. `RESPOND MSG="hi"` -> `echo: hi`, `RESPOND TYPE=error MSG="no"` -> `!! no`.
fn respond_line(line: &str) -> String {
    let msg = param_str(line, "MSG").unwrap_or_default();
    let prefix = param_str(line, "PREFIX").unwrap_or_else(|| {
        match param_str(line, "TYPE")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "error" => "!!".into(),
            "command" => "//".into(),
            _ => "echo:".into(),
        }
    });
    format!("{prefix} {msg}")
}

/// Request a host power action by dropping a marker file (`reboot`/`shutdown`) into the
/// configured host-control dir, where a privileged host-side systemd path unit picks it up
/// and runs `systemctl reboot`/`poweroff`. serial2moon itself is unprivileged and never
/// touches the host directly.
async fn host_control(app: &App, action: &str) -> Result<()> {
    let Some(dir) = &app.config.host_control_dir else {
        let _ = app
            .console
            .send("!! Host power control is not enabled on this install".into());
        bail!("host control requested but S2M_HOST_CONTROL_DIR is unset");
    };
    let path = dir.join(action);
    tokio::fs::write(&path, b"1")
        .await
        .with_context(|| format!("writing host-control request {}", path.display()))?;
    info!(action, path = %path.display(), "host power request written");
    let _ = app.console.send(format!("// Host {action} requested"));
    Ok(())
}

async fn emergency_stop(app: &App) -> Result<()> {
    let _ = app.serial.send_high("M112").await;
    app.state.update(|s| {
        s.klippy_state = KlippyState::Shutdown;
        s.state_message = "Emergency stop (M112)".to_string();
    });
    Ok(())
}

async fn set_ext_target(app: &App, target: f64) -> Result<()> {
    app.state.update(move |s| s.extruder_target = target);
    app.serial.send_high(format!("M104 S{target:.0}")).await
}

async fn set_bed_target(app: &App, target: f64) -> Result<()> {
    app.state.update(move |s| s.bed_target = target);
    app.serial.send_high(format!("M140 S{target:.0}")).await
}

async fn forward_fan(app: &App, speed: f64) -> Result<()> {
    app.state.update(move |s| s.fan_speed = speed);
    if speed <= 0.0 {
        app.serial.send_high("M107").await
    } else {
        app.serial
            .send_high(format!("M106 S{:.0}", speed * 255.0))
            .await
    }
}

/// Reflect a forwarded standard command in state immediately (the UI shouldn't wait for
/// the next temperature report to see a new target).
fn optimistic_update(app: &App, line: &str, word: &str) {
    match word {
        "M104" | "M109" => {
            if let Some(s) = axis_f64(line, 'S') {
                app.state.update(move |st| st.extruder_target = s);
            }
        }
        "M140" | "M190" => {
            if let Some(s) = axis_f64(line, 'S') {
                app.state.update(move |st| st.bed_target = s);
            }
        }
        "M106" => {
            let s = axis_f64(line, 'S').unwrap_or(255.0) / 255.0;
            app.state.update(move |st| st.fan_speed = s.clamp(0.0, 1.0));
        }
        "M107" => app.state.update(|st| st.fan_speed = 0.0),
        "M220" => {
            if let Some(s) = axis_f64(line, 'S') {
                app.state.update(move |st| st.speed_factor = s / 100.0);
            }
        }
        "M221" => {
            if let Some(s) = axis_f64(line, 'S') {
                app.state.update(move |st| st.extrude_factor = s / 100.0);
            }
        }
        "G90" => app.state.update(|st| st.absolute_coordinates = true),
        "G91" => app.state.update(|st| st.absolute_coordinates = false),
        "M117" => {
            let msg = line["M117".len()..].trim().to_string();
            app.state.update(move |st| st.display_message = msg);
        }
        _ => {}
    }
}

/// Extract `KEY=VALUE` (Klipper style) as a string. A quoted value may contain spaces
/// (e.g. `FILENAME="Shelly Mini Lid.gcode"`), so we cannot split on whitespace first.
fn param_str(line: &str, key: &str) -> Option<String> {
    let upper = line.to_ascii_uppercase();
    let needle = format!("{}=", key.to_ascii_uppercase());
    let mut from = 0;
    loop {
        let idx = from + upper[from..].find(&needle)?;
        // Require a token boundary before the key so we don't match inside a word.
        if idx == 0 || line.as_bytes()[idx - 1].is_ascii_whitespace() {
            return Some(parse_value(&line[idx + needle.len()..]));
        }
        from = idx + needle.len();
    }
}

/// Parse a parameter value: a quoted run (single or double) including spaces, else a
/// single whitespace-delimited token.
fn parse_value(after: &str) -> String {
    match after.chars().next() {
        Some(q @ ('"' | '\'')) => {
            let rest = &after[q.len_utf8()..];
            match rest.find(q) {
                Some(end) => rest[..end].to_string(),
                None => rest.to_string(),
            }
        }
        _ => {
            let end = after.find(char::is_whitespace).unwrap_or(after.len());
            after[..end].to_string()
        }
    }
}

fn param_f64(line: &str, key: &str) -> Option<f64> {
    param_str(line, key).and_then(|v| v.parse().ok())
}

/// Extract a `<Axis><number>` token (Marlin style), e.g. `S200` -> 200.0.
fn axis_f64(line: &str, axis: char) -> Option<f64> {
    line.split_whitespace()
        .find_map(|tok| tok.strip_prefix(axis).and_then(|v| v.parse::<f64>().ok()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_klipper_params() {
        let line = r#"SDCARD_PRINT_FILE FILENAME="benchy.gcode""#;
        assert_eq!(param_str(line, "FILENAME").as_deref(), Some("benchy.gcode"));
        let line = "SET_HEATER_TEMPERATURE HEATER=heater_bed TARGET=60";
        assert_eq!(param_str(line, "HEATER").as_deref(), Some("heater_bed"));
        assert_eq!(param_f64(line, "TARGET"), Some(60.0));
    }

    #[test]
    fn parses_quoted_filename_with_spaces() {
        let line = r#"SDCARD_PRINT_FILE FILENAME="Shelly Mini Lid_0.15mm_PETG_MK3S_3h47m.gcode""#;
        assert_eq!(
            param_str(line, "FILENAME").as_deref(),
            Some("Shelly Mini Lid_0.15mm_PETG_MK3S_3h47m.gcode")
        );
        // single quotes and a subdirectory path
        let line = "SDCARD_PRINT_FILE FILENAME='sub dir/My Part.gcode'";
        assert_eq!(
            param_str(line, "FILENAME").as_deref(),
            Some("sub dir/My Part.gcode")
        );
        // unquoted still works
        let line = "SDCARD_PRINT_FILE FILENAME=plain.gcode";
        assert_eq!(param_str(line, "FILENAME").as_deref(), Some("plain.gcode"));
    }

    #[test]
    fn parses_marlin_axes() {
        assert_eq!(axis_f64("M104 S200", 'S'), Some(200.0));
        assert_eq!(axis_f64("G1 X10 Y20.5 E1.2", 'Y'), Some(20.5));
        assert_eq!(axis_f64("G28", 'X'), None);
    }

    #[test]
    fn recognizes_marlin_codes() {
        assert!(is_marlin_code("M104"));
        assert!(is_marlin_code("G1"));
        assert!(is_marlin_code("T0"));
        assert!(!is_marlin_code("PAUSE"));
        assert!(!is_marlin_code("SET_HEATER_TEMPERATURE"));
    }

    fn state(sheets: Vec<(u8, String)>, host_control: bool) -> PrinterState {
        PrinterState::new(
            [220.0, 220.0, 250.0, 0.0],
            300.0,
            3000.0,
            300.0,
            120.0,
            "./gcodes".into(),
            sheets,
            host_control,
        )
    }

    #[test]
    fn help_map_lists_builtin_commands_with_descriptions() {
        let m = help_map(&state(vec![], false));
        for cmd in [
            "PAUSE",
            "RESUME",
            "CANCEL_PRINT",
            "SDCARD_PRINT_FILE",
            "SDCARD_RESET_FILE",
            "HELP",
            "SET_PRINT_STATS_INFO",
        ] {
            assert!(
                m.get(cmd)
                    .and_then(Value::as_str)
                    .is_some_and(|d| !d.is_empty()),
                "{cmd} missing a description"
            );
        }
        assert!(!m.contains_key("HOST_REBOOT"));
        assert!(
            !m.contains_key("SET_PRESSURE_ADVANCE"),
            "no-op commands stay unlisted"
        );
    }

    #[test]
    fn formats_respond_like_klipper() {
        assert_eq!(
            respond_line(r#"RESPOND MSG="Update done""#),
            "echo: Update done"
        );
        assert_eq!(
            respond_line(r#"RESPOND TYPE=error MSG="No network""#),
            "!! No network"
        );
        assert_eq!(respond_line("RESPOND TYPE=command MSG=hi"), "// hi");
        assert_eq!(respond_line(r#"RESPOND PREFIX=s2m: MSG="x y""#), "s2m: x y");
    }

    #[test]
    fn help_map_includes_sheet_and_host_macros() {
        let m = help_map(&state(vec![(1, "Smooth PEI".into())], true));
        assert!(m.contains_key("SHEET_SMOOTH_PEI"));
        assert!(m.contains_key("HOST_REBOOT"));
        assert!(m.contains_key("HOST_SHUTDOWN"));
    }
}
