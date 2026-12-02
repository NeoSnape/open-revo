//! The one place that changes the power mode.
//!
//! Two values exist and both are written only here:
//!   * the **selected** mode: what the user chose, persisted as `config.power_mode`;
//!   * the **effective** mode: what the EC is in right now (`EcBridge` cache). It equals the selected
//!     mode unless a temporary override is active (screen blank, sleep-to-Office).
//!
//! Every entry point (panel, `orv`, tray, Q-key, shortcut, power-line watcher, startup restore) calls
//! `select`. Features that borrow the machine for a while call `begin_override` / `end_override` and
//! never touch the config. Each of them used to carry its own copy of "update the EC cache, save the
//! config, tick the tray, emit three events"; the copies had drifted apart.

use parking_lot::Mutex;
use tauri::{AppHandle, Emitter};

use crate::driver::ec_bridge::SharedEcBridge;

/// Who asks for the mode change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Panel button or `orv mode`.
    Panel,
    /// Applying or picking a custom profile (re-applies Custom mode; no OSD pop-up per tweak).
    Profile,
    Tray,
    /// The physical mode key on the chassis.
    QKey,
    Shortcut,
    /// The charger was plugged in or pulled.
    PowerLine,
    /// Restoring the saved mode when the app starts.
    Startup,
    /// Forced step down when a high mode is no longer allowed on battery.
    BatteryGuard,
}

impl Origin {
    /// A choice made by the user: checked against the battery rule and remembered per power source.
    fn is_user(self) -> bool {
        matches!(self, Origin::Panel | Origin::Profile | Origin::Tray | Origin::QKey | Origin::Shortcut)
    }
}

/// A temporary mode that is not the user's choice and is never persisted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Override {
    EcoStandby,
    Sleep,
}

impl Override {
    pub fn label(self) -> &'static str {
        match self {
            Override::EcoStandby => "eco_standby",
            Override::Sleep => "sleep",
        }
    }
}

/// Hardware target applied by an active override. Distinguishes Eco Standby's synthetic low-power
/// Custom EC profile from the user's own Mode 4 profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverrideTarget {
    Preset(u8),
    EcoCustom,
}

impl OverrideTarget {
    pub fn ec_mode_num(self) -> u8 {
        match self {
            OverrideTarget::Preset(m) => m,
            OverrideTarget::EcoCustom => 4,
        }
    }
}

struct Center {
    app: Option<AppHandle>,
    ec: Option<SharedEcBridge>,
    /// Active overrides, oldest first; the last one is in effect.
    overrides: Vec<(Override, OverrideTarget)>,
    /// Last applied hardware target (lets EcoCustom vs user Preset(4) always re-apply cleanly).
    effective_target: Option<OverrideTarget>,
}

static CENTER: Mutex<Center> = Mutex::new(Center {
    app: None,
    ec: None,
    overrides: Vec::new(),
    effective_target: None,
});
/// Serialises whole operations (decide, persist, apply) so two requests cannot interleave.
static OPERATION: Mutex<()> = Mutex::new(());

pub const BATTERY_BLOCK_MESSAGE: &str = "在电池或 Type-C 供电下，狂暴模式与自定义模式不可用。请连接 DC 圆口电源适配器，或在【系统】设置中开启“解除离电限制”。";

pub fn init(app: AppHandle, ec: SharedEcBridge) {
    let mut c = CENTER.lock();
    c.app = Some(app);
    c.ec = Some(ec);
}

fn handles() -> (Option<AppHandle>, Option<SharedEcBridge>) {
    let c = CENTER.lock();
    (c.app.clone(), c.ec.clone())
}

fn valid(mode: u8) -> bool {
    (1..=4).contains(&mode)
}

pub fn mode_label(mode: u8) -> &'static str {
    match mode {
        1 => "Office",
        2 => "Balance",
        3 => "Beast",
        4 => "Custom",
        _ => "Unknown",
    }
}

/// The mode the user chose (persisted).
pub fn selected() -> u8 {
    let m = crate::system::config::load_config().power_mode;
    if valid(m) {
        m
    } else {
        2
    }
}

pub(crate) fn app_handle() -> Option<AppHandle> {
    CENTER.lock().app.clone()
}

/// Active temporary override (if any), returning `(override_kind, override_target)`.
pub fn active_override() -> Option<(Override, OverrideTarget)> {
    CENTER.lock().overrides.last().copied()
}

/// The mode the hardware is in right now.
pub fn effective() -> u8 {
    match handles().1 {
        Some(ec) => ec.lock().get_power_mode(),
        None => selected(),
    }
}

pub fn current_target() -> OverrideTarget {
    CENTER
        .lock()
        .effective_target
        .unwrap_or_else(|| OverrideTarget::Preset(effective()))
}

/// Beast and Custom need the barrel-jack charger unless the user lifted the limit.
pub fn blocked_on_battery(mode: u8) -> bool {
    if mode != 3 && mode != 4 {
        return false;
    }
    if crate::commands::power_cmd::is_thin_and_light_or_pure_igpu() {
        return false;
    }
    !crate::commands::power_cmd::is_dc_round_plugged_in()
        && !crate::system::config::load_config().unlock_battery_power_limit
}

/// Tick the tray, wake the OSD and broadcast to all webviews.
fn announce(app: &Option<AppHandle>, mode: u8, with_osd: bool) {
    crate::update_tray_power_mode(mode);
    if let Some(app) = app {
        if with_osd {
            crate::system::osd_window::wake_osd_if_enabled(app);
        }
        let _ = app.emit("physical-mode-switched", mode);
    }
}

/// Make `mode` the selected mode: persist it, apply it to the hardware and announce it.
/// User-initiated choices preempt Eco Standby (restoring Windows overlay first); automatic
/// `PowerLine` / `BatteryGuard` updates preserve an active Eco Standby override and only update
/// the persisted selection so exiting Eco Standby later returns to the right power-source mode.
pub fn select(mode: u8, origin: Origin) -> Result<(), String> {
    if !valid(mode) {
        return Err(format!("invalid power mode {}", mode));
    }
    let _op = OPERATION.lock();
    let is_dc = crate::commands::power_cmd::is_dc_round_plugged_in();
    if origin.is_user() && blocked_on_battery(mode) {
        crate::log_warn!("MODE", "{} blocked for {:?}: not on the barrel-jack charger", mode_label(mode), origin);
        // The tray ticks its item before asking; put the tick back on the user's selected mode.
        crate::update_tray_power_mode(selected());
        if let Some(app) = handles().0 {
            let _ = app.emit("power-mode-rejected", BATTERY_BLOCK_MESSAGE);
        }
        return Err(BATTERY_BLOCK_MESSAGE.to_string());
    }

    let previous = selected();
    let remember_for_source = origin.is_user();

    // Automatic AC/DC or battery-guard updates while Eco Standby is active: remember the target
    // mode in config, but leave Eco Standby in control of the hardware.
    if matches!(origin, Origin::PowerLine | Origin::BatteryGuard) {
        let eco_active = CENTER.lock().overrides.iter().any(|(k, _)| *k == Override::EcoStandby);
        if eco_active {
            crate::system::config::modify_config(|c| {
                c.power_mode = mode;
            });
            crate::log_info!(
                "MODE",
                "Deferred {:?} selection {} ({}) <- {} while Eco Standby is active",
                origin,
                mode,
                mode_label(mode),
                previous
            );
            return Ok(());
        }
    }

    let (app, ec, had_eco) = {
        let mut c = CENTER.lock();
        let had_eco = c.overrides.iter().any(|(k, _)| *k == Override::EcoStandby);
        c.overrides.clear();
        c.effective_target = Some(OverrideTarget::Preset(mode));
        (c.app.clone(), c.ec.clone(), had_eco)
    };

    // Restore Windows overlay BEFORE applying the user's newly chosen mode, but defer emitting
    // `eco-standby-state-changed(false)` until after `announce` so the UI transitions cleanly.
    let preempted_eco = if had_eco {
        crate::system::eco_standby::on_preempted()
    } else {
        false
    };

    crate::system::config::modify_config(|c| {
        c.power_mode = mode;
        if remember_for_source {
            if is_dc {
                c.power_mode_ac = mode;
            } else {
                c.power_mode_battery = mode;
            }
        }
    });
    crate::log_info!("MODE", "Selected {} ({}) <- {} by {:?} (charger={})", mode, mode_label(mode), previous, origin, is_dc);
    if let Some(ec) = ec {
        ec.lock().set_power_mode(mode);
    }
    announce(&app, mode, !matches!(origin, Origin::Startup | Origin::Profile));
    if preempted_eco {
        crate::system::eco_standby::announce_state(false);
    }
    Ok(())
}

/// Put the hardware into `target` now and wait until it is applied. Does not touch the config.
fn apply_target(target: OverrideTarget) {
    if let Some(ec) = handles().1 {
        ec.lock().set_power_mode_cache(target.ec_mode_num());
    }
    CENTER.lock().effective_target = Some(target);
    match target {
        OverrideTarget::Preset(mode) => crate::system::power_mode::apply_full_power_mode(mode),
        OverrideTarget::EcoCustom => crate::system::power_mode::apply_eco_custom_power_mode(),
    }
}

/// Temporarily run in `target` without changing the user's selection. Blocks until applied.
pub fn begin_override(kind: Override, target: OverrideTarget) {
    let _op = OPERATION.lock();
    let current = current_target();
    {
        let mut c = CENTER.lock();
        c.overrides.retain(|(k, _)| *k != kind);
        c.overrides.push((kind, target));
    }
    if current == target {
        crate::log_info!("MODE", "Override {:?}: already at {:?} (selected stays {})", kind, target, selected());
        return;
    }
    crate::log_info!("MODE", "Override {:?}: {:?} -> {:?} (selected stays {})", kind, current, target, selected());
    apply_target(target);
}

/// Update an already-active override's hardware target (e.g. AC <-> battery while Eco Standby stays on).
pub fn update_override_target(kind: Override, target: OverrideTarget) {
    let _op = OPERATION.lock();
    let is_top = {
        let mut c = CENTER.lock();
        let mut found = false;
        for (k, t) in c.overrides.iter_mut() {
            if *k == kind {
                *t = target;
                found = true;
            }
        }
        found && c.overrides.last().map(|(k, _)| *k) == Some(kind)
    };
    if is_top {
        let current = current_target();
        if current != target {
            crate::log_info!("MODE", "Override {:?} target updated: {:?} -> {:?}", kind, current, target);
            apply_target(target);
        }
    }
}

/// End a temporary override and go back to the selected mode (or to an older override still active).
/// Does nothing if the override is no longer there: a `select` in the meantime already replaced it.
pub fn end_override(kind: Override) {
    let _op = OPERATION.lock();
    let (ended, still_active) = {
        let mut c = CENTER.lock();
        let ended = c.overrides.iter().find(|(k, _)| *k == kind).map(|(_, t)| *t);
        c.overrides.retain(|(k, _)| *k != kind);
        (ended, c.overrides.last().map(|(_, t)| *t))
    };
    let Some(override_target) = ended else { return };
    let current = current_target();
    if current != override_target {
        crate::log_info!("MODE", "Override {:?} ended; target is {:?} now (changed meanwhile), keeping it", kind, current);
        return;
    }
    let target = still_active.unwrap_or_else(|| OverrideTarget::Preset(selected()));
    if still_active.is_none() {
        if let OverrideTarget::Preset(sel) = target {
            if blocked_on_battery(sel) {
                crate::log_info!(
                    "MODE",
                    "Override {:?} ended on battery; not returning to {}, falling back to Office",
                    kind,
                    mode_label(sel)
                );
                let fallback = OverrideTarget::Preset(1);
                if current != fallback {
                    apply_target(fallback);
                }
                return;
            }
        }
    }
    if target == current {
        return;
    }
    crate::log_info!("MODE", "Override {:?} ended: {:?} -> {:?}", kind, current, target);
    apply_target(target);
}
