//! Eco Standby ("节能待机") mode:
//!
//! Designed for unattended AC background operation (Tailscale, CLIProxy, AI agents, downloads)
//! while Windows' native display-idle timeout handles physical DPMS screen-off without sleep:
//! - Switches Windows Power Mode overlay slider to Best Power Efficiency (`GUID_OFFICE_SAVER`),
//!   independently of `config.high_perf_scheme`, saving and restoring the original AC/DC overlay.
//! - On AC barrel power (or when battery power limit is unlocked): applies a synthetic Custom EC
//!   profile (`ADDR_CUSTOM_MODE=65`) with Office-class power limits (45W CPU / 65W GPU, no OC/DB)
//!   and a steady 15% low-RPM fan table (avoids Office mode's EC 0 <-> 1700 rpm start/stop cycling
//!   while safely ramping up to 100% under unexpected load).
//! - On battery: falls back to native Office mode (`Preset(1)`).
//! - Does NOT touch display brightness, refresh rate, VIDEOIDLE, keyboard hooks, or
//!   `SetThreadExecutionState` locks, and does NOT auto-resume after a reboot.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::Emitter;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct EcoTarget {
    pub pl1_w: u16,
    pub tgp_w: u16,
}

use crate::system::config::{CustomProfileConfig, FanCurvePoint};
use crate::system::mode::{Override, OverrideTarget};
use crate::system::power::{
    format_overlay_guid, get_actual_overlay_scheme, parse_overlay_guid,
    read_overlay_registry_slots, set_overlay_unconditional, GUID, GUID_BALANCED, GUID_OFFICE_SAVER,
};

#[derive(Debug, Default)]
struct EcoState {
    active: bool,
    saved_ac: Option<GUID>,
    saved_dc: Option<GUID>,
    touched_ac: bool,
    touched_dc: bool,
    /// Deferred restore for the non-current power source slot if AC/DC switched while active.
    pending_restore: Option<(bool, GUID)>,
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<EcoState> = Mutex::new(EcoState {
    active: false,
    saved_ac: None,
    saved_dc: None,
    touched_ac: false,
    touched_dc: false,
    pending_restore: None,
});

/// Synthetic low-power quiet EC profile used on AC during Eco Standby.
pub fn eco_profile() -> CustomProfileConfig {
    CustomProfileConfig {
        cpu_temp_target_enabled: true,
        cpu_temp_target: 85,
        cpu_pl1_watts: 45,
        cpu_pl2_watts: 45,
        cpu_pl4_watts: 100,
        bios_oc_enabled: false,
        gpu_super_perf: false,
        gpu_ctgp_enabled: true,
        gpu_ctgp_watts: 65,
        gpu_db_enabled: false,
        gpu_db_watts: 5,
        gpu_core_offset_mhz: 0,
        gpu_mem_offset_mhz: 0,
        fan_ramp_rate: true,
        fan_ramp_speed_ms: 500,
        fan_isolated_output: true,
        fan_curve_enabled: true,
        fan_curve_linked: false,
        // Steady 15% (~1500-1800 rpm) across idle/light agent workloads; smooth thermal safety ramp.
        cpu_fan_curve: vec![
            FanCurvePoint { temp: 30, duty: 15 },
            FanCurvePoint { temp: 60, duty: 15 },
            FanCurvePoint { temp: 68, duty: 22 },
            FanCurvePoint { temp: 75, duty: 32 },
            FanCurvePoint { temp: 82, duty: 48 },
            FanCurvePoint { temp: 88, duty: 70 },
            FanCurvePoint { temp: 95, duty: 100 },
        ],
        gpu_fan_curve: vec![
            FanCurvePoint { temp: 30, duty: 15 },
            FanCurvePoint { temp: 55, duty: 15 },
            FanCurvePoint { temp: 63, duty: 22 },
            FanCurvePoint { temp: 70, duty: 32 },
            FanCurvePoint { temp: 78, duty: 48 },
            FanCurvePoint { temp: 84, duty: 70 },
            FanCurvePoint { temp: 90, duty: 100 },
        ],
    }
}

pub fn is_active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

/// Hardware power target enforced by Eco Standby when running on AC (`EcoCustom`).
/// Returns `None` when inactive or running native Office mode on battery (`Preset(1)`).
pub fn display_target() -> Option<EcoTarget> {
    if !is_active() {
        return None;
    }
    match crate::system::mode::active_override() {
        Some((Override::EcoStandby, OverrideTarget::EcoCustom)) => {
            let p = eco_profile();
            let env = crate::machine::GPU;
            let base = if p.gpu_ctgp_enabled && p.gpu_ctgp_watts > 0 {
                p.gpu_ctgp_watts.clamp(env.floor_w, env.base_max_w)
            } else {
                env.base_max_w
            };
            let db = if p.gpu_db_enabled || p.gpu_super_perf {
                p.gpu_db_watts.min(env.max_db_w)
            } else {
                0
            };
            Some(EcoTarget {
                pl1_w: p.cpu_pl1_watts,
                tgp_w: u16::from(base) + u16::from(db),
            })
        }
        _ => None,
    }
}

fn marker_path() -> PathBuf {
    PathBuf::from(std::env::var("APPDATA").unwrap_or_default())
        .join(r"OpenRevo\eco_standby.marker")
}

fn legacy_blank_marker_path() -> PathBuf {
    PathBuf::from(std::env::var("APPDATA").unwrap_or_default())
        .join(r"OpenRevo\screen_blank.marker")
}

fn write_marker(ac: GUID, dc: GUID, tac: bool, tdc: bool) {
    let content = format!(
        "v1;ac={};dc={};tac={};tdc={}",
        format_overlay_guid(&ac),
        format_overlay_guid(&dc),
        if tac { 1 } else { 0 },
        if tdc { 1 } else { 0 },
    );
    if let Err(e) = std::fs::write(marker_path(), content) {
        crate::log_warn!("ECO", "Could not write eco_standby.marker: {}", e);
    }
}

fn remove_marker() {
    let _ = std::fs::remove_file(marker_path());
}

fn parse_marker(text: &str) -> Option<(GUID, GUID, bool, bool)> {
    let trimmed = text.trim();
    if !trimmed.starts_with("v1;") {
        return None;
    }
    let mut ac = GUID_BALANCED;
    let mut dc = GUID_BALANCED;
    let mut tac = false;
    let mut tdc = false;
    for part in trimmed.split(';').skip(1) {
        if let Some(v) = part.strip_prefix("ac=") {
            ac = parse_overlay_guid(v)?;
        } else if let Some(v) = part.strip_prefix("dc=") {
            dc = parse_overlay_guid(v)?;
        } else if let Some(v) = part.strip_prefix("tac=") {
            tac = v == "1";
        } else if let Some(v) = part.strip_prefix("tdc=") {
            tdc = v == "1";
        }
    }
    Some((ac, dc, tac, tdc))
}

fn current_ac_status() -> bool {
    let (_, is_ac, _) = crate::commands::hardware_cmd::get_live_power_status();
    is_ac
}

fn target_for_power(is_dc_round: bool) -> OverrideTarget {
    let unlock = crate::system::config::load_config().unlock_battery_power_limit;
    let thin_light = crate::commands::power_cmd::is_thin_and_light_or_pure_igpu();
    if !thin_light && (is_dc_round || unlock) {
        OverrideTarget::EcoCustom
    } else {
        OverrideTarget::Preset(1)
    }
}

pub(crate) fn announce_state(enabled: bool) {
    crate::system::tray::update_tray_eco_standby(enabled);
    if let Some(app) = crate::system::mode::app_handle() {
        let _ = app.emit("eco-standby-state-changed", enabled);
    }
}

fn apply_windows_efficiency_overlay() {
    match set_overlay_unconditional(&GUID_OFFICE_SAVER) {
        Ok(()) => {
            let actual = get_actual_overlay_scheme()
                .map(|g| format_overlay_guid(&g))
                .unwrap_or_else(|| "unknown".into());
            crate::log_info!(
                "ECO",
                "Windows Power Mode overlay -> Best Power Efficiency (actual={})",
                actual
            );
        }
        Err(code) => {
            crate::log_warn!("ECO", "Failed to set Windows Best Power Efficiency overlay (err={})", code);
        }
    }
}

fn restore_overlay_slots(st: &mut EcoState) {
    let is_ac = current_ac_status();
    let (cur_touched, cur_saved, other_touched, other_saved) = if is_ac {
        (st.touched_ac, st.saved_ac, st.touched_dc, st.saved_dc)
    } else {
        (st.touched_dc, st.saved_dc, st.touched_ac, st.saved_ac)
    };

    if cur_touched {
        if let Some(orig) = cur_saved {
            match set_overlay_unconditional(&orig) {
                Ok(()) => {
                    crate::log_info!(
                        "ECO",
                        "Restored Windows Power Mode overlay ({} slot) -> {}",
                        if is_ac { "AC" } else { "DC" },
                        format_overlay_guid(&orig)
                    );
                }
                Err(code) => {
                    crate::log_warn!(
                        "ECO",
                        "Failed to restore Windows Power Mode overlay ({} slot, err={})",
                        if is_ac { "AC" } else { "DC" },
                        code
                    );
                }
            }
        }
    }

    if other_touched {
        if let Some(orig) = other_saved {
            st.pending_restore = Some((!is_ac, orig));
            crate::log_info!(
                "ECO",
                "Queued deferred overlay restore for {} slot -> {}",
                if !is_ac { "AC" } else { "DC" },
                format_overlay_guid(&orig)
            );
        }
    } else {
        st.pending_restore = None;
    }

    st.saved_ac = None;
    st.saved_dc = None;
    st.touched_ac = false;
    st.touched_dc = false;
    remove_marker();
}

/// Enable or disable Eco Standby explicitly.
pub fn set_enabled(enable: bool) -> Result<bool, String> {
    if enable {
        enable_eco()?;
        Ok(true)
    } else {
        disable_eco("command");
        Ok(false)
    }
}

pub fn toggle() -> Result<bool, String> {
    set_enabled(!is_active())
}

fn enable_eco() -> Result<(), String> {
    let target = {
        let mut st = STATE.lock();
        if st.active {
            return Ok(());
        }
        let is_ac = current_ac_status();
        let is_dc_round = crate::commands::power_cmd::is_dc_round_plugged_in();
        let (reg_ac, reg_dc) = read_overlay_registry_slots();
        // If a previous session queued a deferred restore on one of the slots, preserve that true original.
        let saved_ac = match st.pending_restore {
            Some((true, g)) => g,
            _ => reg_ac,
        };
        let saved_dc = match st.pending_restore {
            Some((false, g)) => g,
            _ => reg_dc,
        };
        st.pending_restore = None;
        st.saved_ac = Some(saved_ac);
        st.saved_dc = Some(saved_dc);
        st.touched_ac = is_ac;
        st.touched_dc = !is_ac;
        st.active = true;
        ACTIVE.store(true, Ordering::SeqCst);

        write_marker(saved_ac, saved_dc, st.touched_ac, st.touched_dc);
        apply_windows_efficiency_overlay();
        target_for_power(is_dc_round)
    };

    crate::system::mode::begin_override(Override::EcoStandby, target);
    announce_state(true);
    crate::log_info!("ECO", "Eco Standby ENABLED (target={:?})", target);
    Ok(())
}

fn disable_eco(reason: &str) {
    let was_active = {
        let mut st = STATE.lock();
        if !st.active {
            return;
        }
        st.active = false;
        ACTIVE.store(false, Ordering::SeqCst);
        // Restore Windows overlay BEFORE end_override so if high_perf_scheme=true, the restored
        // mode's own overlay wins; if high_perf_scheme=false, the user's original overlay persists.
        restore_overlay_slots(&mut st);
        true
    };

    if was_active {
        crate::system::mode::end_override(Override::EcoStandby);
        announce_state(false);
        crate::log_info!("ECO", "Eco Standby DISABLED ({})", reason);
    }
}

/// Called by `mode::select` when the user explicitly selects a mode while Eco Standby is active.
/// Restores Windows overlay and clears active state BEFORE `mode::select` applies the new mode.
/// Returns `true` if Eco Standby was active; the caller emits `announce_state(false)` AFTER
/// announcing the new power mode so the frontend never flashes the stale mode during preemption.
pub fn on_preempted() -> bool {
    let was_active = {
        let mut st = STATE.lock();
        if !st.active {
            return false;
        }
        st.active = false;
        ACTIVE.store(false, Ordering::SeqCst);
        restore_overlay_slots(&mut st);
        true
    };
    if was_active {
        crate::log_info!("ECO", "Eco Standby preempted by manual mode selection");
    }
    was_active
}

/// Called by the power watcher when AC/DC power state transitions.
pub fn on_power_source_changed(is_ac: bool, is_dc_round: bool) {
    let new_target = {
        let mut st = STATE.lock();
        if st.active {
            if is_ac {
                st.touched_ac = true;
            } else {
                st.touched_dc = true;
            }
            if let (Some(ac), Some(dc)) = (st.saved_ac, st.saved_dc) {
                write_marker(ac, dc, st.touched_ac, st.touched_dc);
            }
            apply_windows_efficiency_overlay();
            Some(target_for_power(is_dc_round))
        } else {
            if let Some((slot_is_ac, orig)) = st.pending_restore {
                if slot_is_ac == is_ac {
                    let _ = set_overlay_unconditional(&orig);
                    st.pending_restore = None;
                    crate::log_info!(
                        "ECO",
                        "Completed deferred Windows Power Mode overlay restore ({} slot -> {})",
                        if is_ac { "AC" } else { "DC" },
                        format_overlay_guid(&orig)
                    );
                }
            }
            None
        }
    };

    if let Some(target) = new_target {
        crate::system::mode::update_override_target(Override::EcoStandby, target);
        crate::log_info!(
            "ECO",
            "Power source changed (ac={}, dc_round={}); Eco Standby kept active with target={:?}",
            is_ac,
            is_dc_round,
            target
        );
    }
}

/// Synchronous cleanup on app exit (`RunEvent::Exit`).
pub fn disable_on_exit() {
    if !is_active() {
        return;
    }
    let session_ending = crate::system::power_listener::is_session_ending();
    {
        let mut st = STATE.lock();
        if !st.active {
            return;
        }
        st.active = false;
        ACTIVE.store(false, Ordering::SeqCst);
        restore_overlay_slots(&mut st);
    }
    if !session_ending {
        crate::system::mode::end_override(Override::EcoStandby);
    }
    crate::log_info!(
        "ECO",
        "Eco Standby cleaned up on exit (session_ending={})",
        session_ending
    );
}

/// Startup crash recovery: if a previous run died while Eco Standby was active, restore the
/// Windows Power Mode overlay and remove the marker. Does NOT auto-re-enable Eco Standby.
pub fn recover_after_crash() {
    let path = marker_path();
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Some((ac, dc, tac, tdc)) = parse_marker(&text) {
            let mut st = STATE.lock();
            st.saved_ac = Some(ac);
            st.saved_dc = Some(dc);
            st.touched_ac = tac;
            st.touched_dc = tdc;
            restore_overlay_slots(&mut st);
            crate::log_warn!(
                "ECO",
                "Previous run ended while Eco Standby was active; restored Windows Power Mode overlay"
            );
        } else {
            remove_marker();
        }
    }

    // One-version compatibility: remove any stray legacy screen_blank.marker if present.
    let legacy = legacy_blank_marker_path();
    if legacy.exists() {
        let _ = crate::system::display::set_brightness(80);
        let _ = std::fs::remove_file(&legacy);
        crate::log_warn!("ECO", "Cleaned up legacy screen_blank.marker from previous version");
    }
}
