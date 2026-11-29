use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED,
    ES_SYSTEM_REQUIRED,
};

/// Start dedicated background watcher for Bluetooth, Wi-Fi, Camera, WinLock, and FnLock states
/// Polls every 600ms (direct EC & WinRT in-process COM call, ~0.5ms execution, 0.0% CPU)
/// and emits events to Tauri whenever external keyboard hotkeys or control center changes occur.
pub fn start_hardware_state_watcher(
    app: tauri::AppHandle,
    _ec_bridge: std::sync::Arc<parking_lot::Mutex<crate::driver::ec_bridge::EcBridge>>,
) {
    std::thread::spawn(move || {
        crate::log_info!("DEVICE_SWITCH", "Starting hardware state watcher (Bluetooth, Wi-Fi, Camera, WinLock, FnLock)...");
        let supports_legacy_ec_switches = crate::hal::platform_probe::is_tongfang_family();
        let cfg = crate::system::config::load_config();
        if cfg.keep_awake_enabled {
            super::set_keep_awake(true);
        }
        if !cfg.wifi_enabled {
            let _ = super::radio::set_wifi_radio_state_native(false);
        }
        if !cfg.bluetooth_enabled {
            let _ = super::radio::set_native_bluetooth_radio_state(false);
        }
        if supports_legacy_ec_switches {
            crate::driver::wmi_ec::wmi_modify_ec_mask(
                crate::driver::wmi_ec::ADDR_FN_LOCK,
                0x10,
                cfg.fn_lock_enabled,
            );
            crate::driver::wmi_ec::wmi_modify_ec_mask(
                crate::driver::wmi_ec::ADDR_STATUS_BYTE,
                crate::driver::wmi_ec::STATUS_WINLOCK,
                cfg.win_key_locked,
            );
        }
        crate::system::hooks::set_win_key_locked(cfg.win_key_locked);

        if supports_legacy_ec_switches && !cfg.touchpad_enabled {
            crate::driver::wmi_ec::wmi_modify_ec_mask(
                crate::driver::wmi_ec::ADDR_BATTERY_PROTECTION_MODE,
                crate::driver::wmi_ec::TOUCHPAD_BITMASK,
                false,
            );
            super::touchpad::write_ptp_registry_enabled(false);
        }

        if !cfg.mic_enabled {
            let _ = super::audio::set_microphone_state(false);
        }

        let mut last_bt = Some(cfg.bluetooth_enabled);
        let mut last_wifi = Some(cfg.wifi_enabled);
        let mut last_fn_lock = Some(cfg.fn_lock_enabled);
        let has_ec_switches = super::has_ec_device_switches();
        let mut last_cam = Some(super::camera::get_realtime_camera_state(has_ec_switches, cfg.camera_enabled));
        let mut last_mic = super::audio::get_microphone_state();
        let mut last_ac_line: Option<bool> = None;
        let mut last_dc_line: Option<bool> = None;
        let mut last_win_lock = Some(cfg.win_key_locked);
        let mut last_win_toggle_time = std::time::Instant::now() - std::time::Duration::from_secs(10);
        let mut last_fn_toggle_time = std::time::Instant::now() - std::time::Duration::from_secs(10);
        let mut custom_trace_ticks: u32 = 0;
        let mut last_was_throttled = false;
        let mut last_custom_trace: Option<(u8, u8, u8, u8, u8, u8)> = None;
        let mut tick_count: u32 = 0;
        let mut last_color_profiles: std::collections::HashMap<String, Option<String>> = std::collections::HashMap::new();

        #[derive(Copy, Clone, PartialEq, Eq, Debug)]
        enum ActivePowerLock {
            Normal,
            KeepAwake,
            ScreenOffSystemOnly,
            ScreenOffKeepDisplay,
        }
        let mut current_power_lock = ActivePowerLock::Normal;

        loop {
            // Guard: completely freeze watcher if system is rebooting
            if crate::driver::uefi_nvram::is_reboot_in_progress() {
                std::thread::sleep(std::time::Duration::from_millis(2000));
                continue;
            }

            // Runs in step with the EC sampler (250 ms) and reads its snapshot; this thread no longer
            // touches the EC for its periodic checks.
            let ec = crate::system::ec_sampler::wait_next(std::time::Duration::from_millis(300));

            // Fast Track: Watch Win Key Lock & Fn Lock for instantaneous, responsive keyboard hotkey reaction
            // 1. Win Key Lock (Instant OSD feedback & tracking with 180ms debounce to filter contact chatter)
            let current_win = if supports_legacy_ec_switches {
                ec.win_key_locked().unwrap_or_else(crate::system::hooks::is_win_key_locked)
            } else {
                crate::system::hooks::is_win_key_locked()
            };
            if last_win_lock != Some(current_win) {
                if last_win_toggle_time.elapsed() >= std::time::Duration::from_millis(180) {
                    crate::log_info!("DEVICE_SWITCH", "External Win Key lock state change: {:?} -> {}", last_win_lock, current_win);
                    last_win_lock = Some(current_win);
                    last_win_toggle_time = std::time::Instant::now();
                    crate::system::hooks::set_win_key_locked(current_win);
                    crate::system::config::modify_config(|c| c.win_key_locked = current_win);
                    use tauri::Emitter;
                    crate::system::osd_window::wake_osd_if_enabled(&app);
                    let _ = app.emit("win-lock-state-changed", current_win);
                } else {
                    crate::log_debug!("DEVICE_SWITCH", "Win Key lock rapid transition suppressed by debounce (<180ms)");
                }
            }

            // 2. Fn Lock (Bit 4: 0x10 with 180ms debounce)
            if supports_legacy_ec_switches {
                if let Some(current_fn) = ec.fn_locked() {
                    if last_fn_lock != Some(current_fn) {
                        if last_fn_toggle_time.elapsed() >= std::time::Duration::from_millis(180) {
                            crate::log_info!("DEVICE_SWITCH", "External Fn Lock state change: {:?} -> {}", last_fn_lock, current_fn);
                            last_fn_lock = Some(current_fn);
                            last_fn_toggle_time = std::time::Instant::now();
                            crate::system::config::modify_config(|c| c.fn_lock_enabled = current_fn);
                            use tauri::Emitter;
                            crate::system::osd_window::wake_osd_if_enabled(&app);
                            let _ = app.emit("fn-lock-state-changed", current_fn);
                        } else {
                            crate::log_debug!("DEVICE_SWITCH", "Fn Lock rapid transition suppressed by debounce (<180ms)");
                        }
                    }
                }
            }

            // 4. Fast Track: Centralized Power Execution State Machine
            // All SetThreadExecutionState calls are strictly bound to this dedicated watcher thread
            // to eliminate cross-thread lock leaks and ensure complete two-way state release.
            let keep_awake = super::is_keep_awake();
            let screen_off_mode = super::screen_off_lock_mode();
            let desired_lock = match screen_off_mode {
                super::SCREEN_OFF_LOCK_SYSTEM_ONLY => ActivePowerLock::ScreenOffSystemOnly,
                super::SCREEN_OFF_LOCK_KEEP_DISPLAY => ActivePowerLock::ScreenOffKeepDisplay,
                _ if keep_awake => ActivePowerLock::KeepAwake,
                _ => ActivePowerLock::Normal,
            };

            if desired_lock != current_power_lock {
                unsafe {
                    match desired_lock {
                        ActivePowerLock::Normal => {
                            SetThreadExecutionState(ES_CONTINUOUS);
                            crate::log_info!("POWER_STATE", "Power lock released: Normal system sleep and display idle timers restored.");
                        }
                        ActivePowerLock::KeepAwake => {
                            SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
                            crate::log_info!("POWER_STATE", "Power lock acquired: Keep-awake active (display and system kept awake).");
                        }
                        ActivePowerLock::ScreenOffSystemOnly => {
                            // Hold ES_SYSTEM_REQUIRED only so Windows VIDEOIDLE can power off the panel
                            // into Modern Standby ScreenOff (SleepEntered=false) without suspending apps.
                            SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
                            crate::log_info!("POWER_STATE", "Power lock acquired: True screen-off active (system kept awake, display allowed to power off).");
                        }
                        ActivePowerLock::ScreenOffKeepDisplay => {
                            // Fallback overlay mode: another app blocked VIDEOIDLE, keep display awake with black overlay.
                            SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
                            crate::log_info!("POWER_STATE", "Power lock acquired: Fallback screen blank (system + display kept on, black overlay shown).");
                        }
                    }
                }
                current_power_lock = desired_lock;
            }

            // Slow Track: Heavy peripherals (Bluetooth, Wi-Fi, Camera, Mic, AC/DC)
            tick_count = tick_count.wrapping_add(1);
            let slow_mod = 2; // ~500 ms
            if !tick_count.is_multiple_of(slow_mod) {
                continue;
            }

            // Peripheral states only mirror the UI toggles. Skip while screen-blanked; poll every 5 s
            // while the panel is visible, and throttle to every 30 s when hidden (avoids spawning
            // pnputil.exe ~17,280 times/day while idle).
            let periph_mod = if crate::system::telemetry::is_telemetry_active() { 20 } else { 120 };
            if !crate::system::screen_blank::is_active() && tick_count.is_multiple_of(periph_mod) {
                // 1-2. Watch Bluetooth & Wi-Fi in a single WinRT GetRadiosAsync() query
                let (bt_state, wifi_state) = super::radio::get_bt_and_wifi_states();
                if let Some(current_bt) = bt_state {
                    if last_bt != Some(current_bt) {
                        crate::log_info!("DEVICE_SWITCH", "External Bluetooth state change: {:?} -> {}", last_bt, current_bt);
                        last_bt = Some(current_bt);
                        crate::system::config::modify_config(|c| c.bluetooth_enabled = current_bt);
                        use tauri::Emitter;
                        crate::system::osd_window::wake_osd_if_enabled(&app);
                        let _ = app.emit("bluetooth-state-changed", current_bt);
                    }
                }

                if let Some(current_wifi) = wifi_state {
                    if last_wifi != Some(current_wifi) {
                        crate::log_info!("DEVICE_SWITCH", "External Wi-Fi state change: {:?} -> {}", last_wifi, current_wifi);
                        last_wifi = Some(current_wifi);
                        crate::system::config::modify_config(|c| c.wifi_enabled = current_wifi);
                        use tauri::Emitter;
                        crate::system::osd_window::wake_osd_if_enabled(&app);
                        let _ = app.emit("wifi-state-changed", current_wifi);
                    }
                }

                // 3. Watch Camera
                let current_cam = super::camera::get_realtime_camera_state(has_ec_switches, true);
                if last_cam != Some(current_cam) {
                    crate::log_info!("DEVICE_SWITCH", "External Camera state change: {:?} -> {}", last_cam, current_cam);
                    last_cam = Some(current_cam);
                    crate::system::config::modify_config(|c| c.camera_enabled = current_cam);
                    use tauri::Emitter;
                    crate::system::osd_window::wake_osd_if_enabled(&app);
                    let _ = app.emit("camera-state-changed", current_cam);
                }

                // 4. Watch Microphone Mute State
                if let Some(current_mic) = super::audio::get_microphone_state() {
                    if last_mic != Some(current_mic) {
                        crate::log_info!("DEVICE_SWITCH", "External Microphone state change: {:?} -> {}", last_mic, current_mic);
                        last_mic = Some(current_mic);
                        crate::system::config::modify_config(|c| c.mic_enabled = current_mic);
                        use tauri::Emitter;
                        crate::system::osd_window::wake_osd_if_enabled(&app);
                        let _ = app.emit("mic-state-changed", current_mic);
                    }
                }
            }

            // 7. Watch AC Power Transition for Auto Min Refresh Rate on Battery
            let (_, is_ac, _) = crate::commands::hardware_cmd::get_live_power_status();
            let is_dc = crate::commands::power_cmd::is_dc_round_plugged_in_sampled();

            let is_thin_light = crate::commands::power_cmd::is_thin_and_light_or_pure_igpu();

            if is_thin_light {
                // Pure iGPU / Thin & Light Laptops:
                // Completely respect user's manual power mode choice!
                // Never force switch to Beast on AC plug, and never force Balance on battery.
                if let Some(last_dc) = last_dc_line {
                    if last_dc != is_dc {
                        use tauri::Emitter;
                        let _ = app.emit("dc-status-changed", is_dc);
                    }
                }
            } else {
                // Dual-parameter AC/Battery safety & persistence guard for Gaming Laptops:
                // Gaming laptops must not run in Beast (3) or Custom (4) on battery/Type-C to prevent battery overcurrent.
                // Startup mode restoration is owned exclusively by `system::power::spawn_hardware_state_restore`;
                // the first iteration here only records the `last_dc_line` baseline (fixes G5 duplicate select).
                if let Some(last_dc) = last_dc_line {
                    if last_dc && !is_dc {
                        // DC round adapter unplugged (Transition: DC Online -> On Battery/Type-C)
                        let mut updated_cfg = crate::system::config::load_config();
                        let cur_mode = updated_cfg.power_mode;
                        if (1..=4).contains(&cur_mode) {
                            updated_cfg.power_mode_ac = cur_mode;
                        }
                        if !updated_cfg.unlock_battery_power_limit {
                            let target_mode = if updated_cfg.power_mode_battery == 1 { 1 } else { 2 };
                            crate::log_info!("POWER_WATCHER", "DC round adapter unplugged: safely switching power mode {} -> {} (Battery mode) on Battery/Type-C", cur_mode, target_mode);
                            let remembered = updated_cfg.power_mode_ac;
                            crate::system::config::modify_config(|c| c.power_mode_ac = remembered);
                            let _ = crate::system::mode::select(target_mode, crate::system::mode::Origin::PowerLine);
                        } else {
                            crate::log_info!("POWER_WATCHER", "DC round adapter unplugged: unlock_battery_power_limit enabled, keeping current power mode {}", cur_mode);
                            let remembered = updated_cfg.power_mode_ac;
                            crate::system::config::modify_config(|c| c.power_mode_ac = remembered);
                        }
                        use tauri::Emitter;
                        let _ = app.emit("dc-status-changed", false);
                    } else if !last_dc && is_dc {
                        // DC round adapter plugged back in (Transition: On Battery/Type-C -> DC Online)
                        let cfg = crate::system::config::load_config();
                        let target_mode = match cfg.power_mode_ac {
                            1..=4 => cfg.power_mode_ac,
                            _ => 3, // Default Beast on AC
                        };
                        crate::log_info!(
                            "POWER_WATCHER",
                            "DC round adapter plugged in: restoring AC power mode -> {} ({})",
                            target_mode,
                            crate::system::mode::mode_label(target_mode),
                        );
                        let _ = crate::system::mode::select(target_mode, crate::system::mode::Origin::PowerLine);
                        use tauri::Emitter;
                        let _ = app.emit("dc-status-changed", true);
                    }
                }
            }
            last_dc_line = Some(is_dc);


            if let Some(last_ac) = last_ac_line {
                if last_ac && !is_ac {
                    // Transition: Plugged -> Unplugged
                    let cfg = crate::system::config::load_config();
                    if cfg.auto_min_refresh_on_battery {
                        let monitors = crate::system::display::get_all_monitors();
                        if let Some(target_mon) = monitors.iter().find(|m| m.is_internal).or_else(|| monitors.first()) {
                            if let Some(&min_rate) = target_mon.supported_rates.first() {
                                if target_mon.current_hz != min_rate {
                                    crate::log_info!("POWER_WATCHER", "AC unplugged: auto-switching internal screen ({}) refresh rate {}Hz -> {}Hz", target_mon.friendly_name, target_mon.current_hz, min_rate);
                                    let _ = crate::system::display::set_monitor_refresh_rate(&target_mon.device_name, min_rate);
                                    crate::system::config::modify_config(|c| c.refresh_rate = min_rate);
                                    use tauri::Emitter;
                                    let _ = app.emit("refresh-rate-changed", min_rate);
                                }
                            }
                        }
                    }

                    // Auto-fallback keyboard engine to factory hardware mode on battery (Gaming laptops only)
                    if cfg.auto_fallback_kb_on_battery {
                        let lighting = crate::driver::ite_lighting::get_global_lighting();
                        if lighting.has_keyboard_device() {
                            let current_engine = {
                                let st = lighting.state.lock();
                                st.kb_engine.clone()
                            };
                            if current_engine == "streamer" {
                                crate::log_info!("POWER_WATCHER", "AC unplugged: auto-fallback keyboard lighting to factory hardware mode (0% CPU)");
                                let streamer = crate::driver::ite_streamer::get_global_streamer();
                                streamer.stop();
                                let st_snapshot = {
                                    let mut st = lighting.state.lock();
                                    st.kb_engine = "hardware".to_string();
                                    st.clone()
                                };
                                crate::driver::ite_lighting::save_lighting_state(&st_snapshot);
                                lighting.apply_keyboard(
                                    st_snapshot.kb_enabled,
                                    st_snapshot.kb_effect,
                                    st_snapshot.kb_brightness,
                                    st_snapshot.kb_speed,
                                    st_snapshot.kb_direction,
                                    &st_snapshot.kb_color,
                                );
                                use tauri::Emitter;
                                let _ = app.emit("kb-engine-changed", "hardware");
                            }
                        }
                    }
                } else if !last_ac && is_ac {
                    // Transition: Unplugged -> Plugged back in
                    let cfg = crate::system::config::load_config();
                    if cfg.auto_min_refresh_on_battery {
                        let monitors = crate::system::display::get_all_monitors();
                        if let Some(target_mon) = monitors.iter().find(|m| m.is_internal).or_else(|| monitors.first()) {
                            if let Some(&max_rate) = target_mon.supported_rates.last() {
                                if target_mon.current_hz != max_rate {
                                    crate::log_info!("POWER_WATCHER", "AC plugged in: restoring high refresh rate ({}) {}Hz -> {}Hz", target_mon.friendly_name, target_mon.current_hz, max_rate);
                                    let _ = crate::system::display::set_monitor_refresh_rate(&target_mon.device_name, max_rate);
                                    crate::system::config::modify_config(|c| c.refresh_rate = max_rate);
                                    use tauri::Emitter;
                                    let _ = app.emit("refresh-rate-changed", max_rate);
                                }
                            }
                        }
                    }

                    {
                        // Auto-restore BetterRGB streamer on AC plug-in
                        let lighting = crate::driver::ite_lighting::get_global_lighting();
                        if cfg.auto_fallback_kb_on_battery && lighting.has_keyboard_device() {
                            let st_snapshot = {
                                let mut st = lighting.state.lock();
                                st.kb_engine = "streamer".to_string();
                                st.clone()
                            };
                            crate::driver::ite_lighting::save_lighting_state(&st_snapshot);
                            crate::log_info!("POWER_WATCHER", "AC plugged in: auto-restoring BetterRGB 60FPS streamer engine");
                            let streamer = crate::driver::ite_streamer::get_global_streamer();
                            let brightness_pct = match st_snapshot.kb_brightness {
                                0 => 0, 1 => 20, 2 => 45, 3 => 75, 4 => 100, _ => 75,
                            };
                            let sp = crate::driver::ite_streamer::StreamerParams {
                                enabled: st_snapshot.kb_enabled,
                                effect: st_snapshot.streamer_effect,
                                fps: st_snapshot.kb_fps,
                                brightness_pct,
                                speed: st_snapshot.kb_speed,
                                direction: st_snapshot.kb_direction,
                                color_hex: st_snapshot.kb_color.clone(),
                            };
                            streamer.update_params(sp);
                            streamer.start();
                            use tauri::Emitter;
                            let _ = app.emit("kb-engine-changed", "streamer");
                        }

                        // Auto-restore lighting on AC plug-in (Wake from EC power cut / sleep lock)
                        std::thread::spawn(|| {
                            // Sleep 300ms to allow power line voltage & USB rail to settle
                            std::thread::sleep(std::time::Duration::from_millis(300));
                            crate::log_info!("POWER_WATCHER", "AC power reconnected! Re-arming keyboard and lighting...");
                            crate::driver::ite_lighting::get_global_lighting().resume_after_wake();
                        });
                    }
                }
            }
            last_ac_line = Some(is_ac);

            // 8. Custom Mode (Mode 4) Live Telemetry & Throttle Diagnostics (Gaming Laptops Only)
            // The mode the EC is actually in, not the saved one: while the screen is blanked the
            // machine sits in Office mode with Custom still in the config, and the self-heal below
            // must never write Custom-mode registers then.
            let cur_mode = crate::system::mode::effective();
            if cur_mode != 4 {
                last_custom_trace = None;
            }
            if cur_mode == 4 && supports_legacy_ec_switches {
                custom_trace_ticks = custom_trace_ticks.wrapping_add(1);
                if let Some((curr_mhz, max_mhz, limit_mhz)) = crate::system::power_mode::get_cpu_frequency_info() {
                    let is_throttled = curr_mhz < 1000 && is_dc;
                    if is_throttled {
                        if !last_was_throttled || custom_trace_ticks.is_multiple_of(5) {
                            let addrs = [
                                crate::driver::wmi_ec::ADDR_CUSTOM_PL1,
                                crate::driver::wmi_ec::ADDR_CUSTOM_PL2,
                                crate::driver::wmi_ec::ADDR_CUSTOM_PL4,
                                crate::driver::wmi_ec::ADDR_CUSTOM_TCC,
                                crate::driver::wmi_ec::ADDR_FAN_BOOST_CLAMP,
                                crate::driver::wmi_ec::ADDR_POWER_STATUS,
                                crate::driver::wmi_ec::ADDR_TURBO_TRIGGER_1115,
                            ];
                            let vals = crate::driver::wmi_ec::wmi_batch_read_ec(&addrs)
                                .filter(|v| v.len() == addrs.len())
                                .unwrap_or_else(|| vec![0; addrs.len()]);
                            let (raw_pl1, raw_pl2, raw_pl4, raw_tcc, raw_fan_clamp, raw_power_status, raw_turbo_flag) =
                                (vals[0], vals[1], vals[2], vals[3], vals[4], vals[5], vals[6]);
                            crate::log_warn!(
                                "CUSTOM_TRACE",
                                "[THROTTLE ANOMALY DETECTED] CPU Frequency collapsed to {}MHz (Max: {}MHz, Limit: {}MHz)! EC Diagnostic Dump: PL1={}W, PL2={}W, PL4={}W, Tcc=0x{:02X}, Boost=0x{:02X}, Power=0x{:02X}, Silent={}",
                                curr_mhz, max_mhz, limit_mhz,
                                raw_pl1, raw_pl2, raw_pl4, raw_tcc, raw_fan_clamp, raw_power_status, raw_turbo_flag
                            );

                            // SELF-HEALING GUARD: If Tcc in EC is 0x00 while in Custom Mode,
                            // EC triggers BD PROCHOT (0C wall). Instantly self-heal to 95C!
                            if raw_tcc == 0 {
                                crate::log_warn!("CUSTOM_TRACE", "[SELF-HEALING ACTIVATED] EC TCC was 0x00 causing BD PROCHOT 0.8GHz freeze! Re-asserting safe 95C thermal wall...");
                                crate::driver::wmi_ec::set_cpu_temp_target(true, 95);
                                let cur_trig = crate::driver::wmi_ec::wmi_read_ec(crate::driver::wmi_ec::ADDR_TRIGGER_BYTE).unwrap_or(0);
                                crate::driver::wmi_ec::wmi_write_ec(crate::driver::wmi_ec::ADDR_TRIGGER_BYTE, (cur_trig & 0x10) | 0x20);
                            }
                        }
                        last_was_throttled = true;
                    } else {
                        last_was_throttled = false;
                        if custom_trace_ticks.is_multiple_of(8) {
                            // Checked every ~4 seconds in a single batched EC read; logged only on change.
                            let addrs = [
                                crate::driver::wmi_ec::ADDR_CUSTOM_PL1,
                                crate::driver::wmi_ec::ADDR_CUSTOM_PL2,
                                crate::driver::wmi_ec::ADDR_CUSTOM_PL4,
                                crate::driver::wmi_ec::ADDR_CUSTOM_TCC,
                                crate::driver::wmi_ec::ADDR_GPU_DB_MAX,
                                crate::driver::wmi_ec::ADDR_POWER_STATUS,
                            ];
                            if let Some(vals) = crate::driver::wmi_ec::wmi_batch_read_ec(&addrs).filter(|v| v.len() == addrs.len()) {
                                let (raw_pl1, raw_pl2, raw_pl4, raw_tcc, raw_db_watts, raw_power_status) =
                                    (vals[0], vals[1], vals[2], vals[3], vals[4], vals[5]);
                                let snapshot = (raw_pl1, raw_pl2, raw_pl4, raw_tcc, raw_db_watts, raw_power_status);
                                if last_custom_trace != Some(snapshot) {
                                    last_custom_trace = Some(snapshot);
                                    crate::log_info!(
                                        "CUSTOM_TRACE",
                                        "Custom Mode Runtime: CPU Freq={}MHz (Max={}MHz), PL1={}W, PL2={}W, PL4={}W, Tcc=0x{:02X}, DB={}W, Power=0x{:02X} (DC_Online={})",
                                        curr_mhz, max_mhz,
                                        raw_pl1, raw_pl2, raw_pl4, raw_tcc, raw_db_watts, raw_power_status, is_dc
                                    );
                                }
                            }
                        }
                    }
                }
            } else {
                last_was_throttled = false;
            }

            // 9. Watch Windows Color Management / Active ICM Profile Changes (every ~8s, skipped while blanked)
            if !crate::system::screen_blank::is_active() && tick_count.is_multiple_of(32) {
                let device_names = crate::system::display::get_active_display_device_names();
                let cfg = crate::system::color_calibration::load_calibration_config();
                let mut changed = false;

                for device_name in &device_names {
                    // Only query registry snapshot (real user-assigned profile, avoiding GDI fallback to OEM default)
                    let cur_icm = crate::system::color_calibration::get_registry_active_icm_for_device(device_name);

                    let mon_setting = cfg.monitors.get(device_name);
                    let is_configured_uncalibrated = mon_setting.map(|s| !s.enabled || s.selected_profile_id == "default_native").unwrap_or(false);

                    // If user in OpenRevo explicitly chose default_native, do NOT auto-restore!
                    if is_configured_uncalibrated && cur_icm.is_none() {
                        last_color_profiles.insert(device_name.clone(), None);
                        continue;
                    }

                    let prev_icm = last_color_profiles.get(device_name).cloned();
                    if let Some(prev) = prev_icm {
                        if prev != cur_icm {
                            crate::log_info!(
                                "COLOR_WATCHER",
                                "External Windows color profile changed on {}: {:?} -> {:?}",
                                device_name,
                                prev,
                                cur_icm
                            );
                            changed = true;
                        }
                    }
                    last_color_profiles.insert(device_name.clone(), cur_icm);
                }
                if changed {
                    use tauri::Emitter;
                    let _ = app.emit("color-calibration-changed", ());
                }
            }
        }
    });
}
