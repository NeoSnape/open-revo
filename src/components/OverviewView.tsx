import React, { useState, useEffect, useCallback } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { HardwareState, PowerMode, POWER_MODES } from '../types/hardware';
import { ModelCapabilities } from '../plugins/plugin_manifest';
import { ModeSelector } from './ModeSelector';
import { OsdConfig } from './SystemSettingsView';
import { HardwareStatCards } from './overview/HardwareStatCards';
import { QuickActionCards } from './overview/QuickActionCards';
import { HardwareQuickSwitches, QuickSwitchesState } from './overview/HardwareQuickSwitches';

export type { QuickSwitchesState };

export interface OverviewViewProps {
  status: HardwareState;
  osdConfig: OsdConfig;
  capabilities?: ModelCapabilities;
  onUpdateOsdConfig: (cfg: OsdConfig) => void;
  onSetPowerMode: (mode: PowerMode) => void;
  onToggleFanBoost: () => void;
  onToggleBatteryLimit: () => void;
  onSwitchRefreshRate: (hz: number, invokeBackend?: boolean) => void;
  onOpenCustomTuning: () => void;
  checkOemGuard: (action: () => void) => void;
  profileVersion?: number;
}

export const OverviewView: React.FC<OverviewViewProps> = ({
  status,
  osdConfig,
  capabilities,
  onUpdateOsdConfig: handleUpdateOsdConfig,
  onSetPowerMode,
  onToggleFanBoost,
  onToggleBatteryLimit,
  onSwitchRefreshRate,
  onOpenCustomTuning,
  checkOemGuard,
  profileVersion = 0,
}) => {
  const [activeCustomProfile, setActiveCustomProfile] = useState<{
    cpu_pl1_watts: number;
    gpu_super_perf?: boolean;
    gpu_ctgp_enabled: boolean;
    gpu_ctgp_watts: number;
    gpu_db_enabled: boolean;
    gpu_db_watts: number;
  } | null>(null);

  const fetchActiveCustomProfile = useCallback(async () => {
    try {
      const [list, activeId] = await Promise.all([
        invoke<any[]>('get_profiles_list'),
        invoke<string>('get_active_profile_id'),
      ]);
      const matched = list.find((p) => p.id === activeId) || list[0];
      if (matched?.profile) {
        setActiveCustomProfile(matched.profile);
      }
    } catch (_) {}
  }, []);

  useEffect(() => {
    fetchActiveCustomProfile();
  }, [profileVersion, fetchActiveCustomProfile]);

  const isEcoStandby = Boolean(status.eco_standby);
  const selectedModeId = status.selected_power_mode ?? status.power_mode;
  const currentModeInfo = POWER_MODES.find((m) => m.id === status.power_mode) || POWER_MODES[1];
  const selectedModeInfo = POWER_MODES.find((m) => m.id === selectedModeId) || POWER_MODES[1];

  const getDisplayPowerTarget = () => {
    if (isEcoStandby && status.eco_target) {
      return {
        label: '节能待机',
        pl1: status.eco_target.pl1_w,
        tgp: status.eco_target.tgp_w,
      };
    }

    const presets = status.power_presets;
    const isCustom = !isEcoStandby && status.power_mode === 4;

    if (isCustom) {
      const pl1 = activeCustomProfile?.cpu_pl1_watts ?? (presets?.balance_pl1 ? presets.balance_pl1 : currentModeInfo.pl1);
      let tgp = currentModeInfo.tgp;
      if (activeCustomProfile) {
        const base = presets?.base_tgp && presets.base_tgp > 0 ? presets.base_tgp : currentModeInfo.tgp;
        if (activeCustomProfile.gpu_super_perf) {
          tgp = base + (presets?.max_db || 25);
        } else if (activeCustomProfile.gpu_ctgp_enabled && activeCustomProfile.gpu_ctgp_watts > 0) {
          tgp = activeCustomProfile.gpu_ctgp_watts + (activeCustomProfile.gpu_db_enabled ? (activeCustomProfile.gpu_db_watts || 0) : 0);
        } else {
          tgp = base + (activeCustomProfile.gpu_db_enabled ? (activeCustomProfile.gpu_db_watts || 0) : 0);
        }
      } else if (presets?.base_tgp && presets.base_tgp > 0) {
        tgp = presets.base_tgp + (presets.max_db || 0);
      }

      return {
        label: '当前设定',
        pl1,
        tgp,
      };
    }

    const effectivePresetMode = isEcoStandby ? 1 : status.power_mode;
    const effectiveModeInfo = POWER_MODES.find((m) => m.id === effectivePresetMode) || POWER_MODES[0];
    let pl1 = effectiveModeInfo.pl1;
    let tgp = effectiveModeInfo.tgp;

    if (capabilities?.power_mode_watts) {
      const modeKey = effectivePresetMode === 1 ? 'office' : effectivePresetMode === 3 ? 'turbo' : 'balance';
      const pl1Val = capabilities.power_mode_watts[modeKey];
      if (pl1Val !== undefined) {
        return {
          label: isEcoStandby ? '节能待机 · 办公' : '原厂目标',
          pl1: pl1Val,
          tgp: 0,
        };
      }
    }

    const isPureIgpu = capabilities?.discrete_gpu === false || capabilities?.form_factor === 'thin_light';

    if (isPureIgpu) {
      const thinLightPl1 = effectivePresetMode === 1 ? 35 : effectivePresetMode === 3 ? 54 : 45;
      return {
        label: isEcoStandby ? '节能待机 · 办公' : '原厂目标',
        pl1: thinLightPl1,
        tgp: 0,
      };
    }

    if (presets && presets.hardware_read) {
      switch (effectivePresetMode) {
        case 1: // Office: 65W floor, no cTGP/DB (matches machine::preset_gpu_state)
          pl1 = presets.office_pl1 > 0 ? presets.office_pl1 : effectiveModeInfo.pl1;
          tgp = effectiveModeInfo.tgp;
          break;
        case 2: // Balance: 115W base, no DB (matches machine::preset_gpu_state)
          pl1 = presets.balance_pl1 > 0 ? presets.balance_pl1 : effectiveModeInfo.pl1;
          tgp = presets.base_tgp > 0 ? presets.base_tgp : effectiveModeInfo.tgp;
          break;
        case 3: // Beast: 115W base + 25W DB = 140W
          pl1 = presets.turbo_pl1 > 0 ? presets.turbo_pl1 : effectiveModeInfo.pl1;
          tgp = presets.base_tgp > 0 ? presets.base_tgp + (presets.max_db || 0) : effectiveModeInfo.tgp;
          break;
        default:
          break;
      }
    }

    return {
      label: isEcoStandby
        ? '节能待机 · 办公'
        : presets?.hardware_read
        ? '原厂目标'
        : '参考值 (读取预设值失败)',
      pl1,
      tgp,
    };
  };

  const powerTarget = getDisplayPowerTarget();

  return (
    <div className="overview-slot-grid" data-slot="overview-grid">
      {/* 1. 顶部 4 块硬件监控对称卡片 (CPU / GPU / 风扇散热 / 显存时钟) */}
      <div className="overview-slot-telemetry" data-slot="telemetry">
        <HardwareStatCards status={status} capabilities={capabilities} />
      </div>

      {/* 2. 性能释放模式 (Power Profiles) */}
      <div className="glass-card overview-slot-power" data-slot="power" style={{ padding: '16px' }}>
        <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginBottom: '12px' }}>
          <div>
            <h3 style={{ fontSize: '14px', fontWeight: 700, fontFamily: 'var(--font-mech)' }}>
              性能释放模式 (Power Profiles)
            </h3>
            <p style={{ fontSize: '11px', color: 'var(--text-muted)' }}>
              {isEcoStandby
                ? `当前配置：节能待机 (ECO STANDBY) - Windows 最佳能效 · ${status.eco_target ? '15% 低速静音风扇' : '办公静音曲线'}（原选：${selectedModeInfo.name}）`
                : `当前配置：${currentModeInfo.name} (${currentModeInfo.nameEn}) - ${currentModeInfo.desc}`}
            </p>
          </div>
          <div
            className={`power-target-pill ${isEcoStandby ? 'eco' : ''}`}
            style={
              isEcoStandby
                ? undefined
                : {
                    background: `${currentModeInfo.color}20`,
                    border: `1px solid ${currentModeInfo.color}60`,
                    color: currentModeInfo.color,
                  }
            }
          >
            {powerTarget.label} PL1: {powerTarget.pl1}W{capabilities?.discrete_gpu !== false ? ` | TGP: ${powerTarget.tgp > 0 ? `${powerTarget.tgp}W` : '--'}` : ''}
          </div>
        </div>
        <ModeSelector
          currentMode={isEcoStandby ? 0 : status.power_mode}
          suspendedMode={isEcoStandby ? selectedModeId : undefined}
          capabilities={capabilities}
          isDcOnline={status.is_dc_online}
          unlockBatteryLimit={status.unlock_battery_power_limit}
          onSelectMode={(mode) => checkOemGuard(() => onSetPowerMode(mode))}
          onOpenCustomTuning={() => checkOemGuard(onOpenCustomTuning)}
        />
      </div>

      {/* 3. 中部高频功能微调 (一键强冷 / 拔电自动低刷 / 屏幕多屏刷新率) */}
      <div className="overview-slot-quickactions" data-slot="quickactions">
        <QuickActionCards
          status={status}
          capabilities={capabilities}
          onToggleFanBoost={onToggleFanBoost}
          onToggleBatteryLimit={onToggleBatteryLimit}
          onSwitchRefreshRate={onSwitchRefreshRate}
          checkOemGuard={checkOemGuard}
        />
      </div>

      {/* 4. 底部 9 联原厂电竞级热键与外设直控开关卡片网格 */}
      <div className="overview-slot-switches" data-slot="switches">
        <HardwareQuickSwitches
          status={status}
          osdConfig={osdConfig}
          onUpdateOsdConfig={handleUpdateOsdConfig}
        />
      </div>

      {status.takeover_oem && status.autostart === false && (
        <div className="overview-autostart-alert">
          <strong>开机自启未开启</strong>
          <span>官方后台已被接管并改为手动启动，重启后将没有程序管理风扇与功耗。请到「系统」页打开开机自动启动。</span>
        </div>
      )}
    </div>
  );
};
