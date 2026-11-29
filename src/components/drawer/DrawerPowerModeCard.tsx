import React, { useMemo } from 'react';
import { HardwareState, PowerMode } from '../../types/hardware';
import { ModelCapabilities } from '../../plugins/plugin_manifest';
import { Zap, Shield, Flame, Sliders } from 'lucide-react';

interface DrawerPowerModeCardProps {
  status: HardwareState;
  capabilities?: ModelCapabilities;
  onSetPowerMode: (mode: PowerMode) => void;
  checkOemGuard: (action: () => void) => void;
  onExpandDashboard: (tab?: 'overview' | 'fan' | 'gpu' | 'tuning' | 'lighting' | 'system' | 'custom_tuning') => void;
}

export const DrawerPowerModeCard: React.FC<DrawerPowerModeCardProps> = ({
  status,
  capabilities,
  onSetPowerMode,
  checkOemGuard,
  onExpandDashboard,
}) => {
  const isThinLight = capabilities?.form_factor === 'thin_light' || capabilities?.discrete_gpu === false;
  const hasCustomMode = capabilities?.power_modes ? capabilities.power_modes.includes('custom') : !isThinLight;
  const isEcoStandby = Boolean(status.eco_standby);
  const activeMode = isEcoStandby ? 0 : status.power_mode;
  const selectedModeId = status.selected_power_mode ?? status.power_mode;

  // Current power mode description
  const modeDesc = useMemo(() => {
    const labelFor = (m: number) => {
      switch (m) {
        case 1:
          return '办公';
        case 2:
          return '均衡';
        case 3:
          return '狂暴';
        case 4:
          return hasCustomMode ? '自定义' : '均衡';
        default:
          return '均衡';
      }
    };
    if (isEcoStandby) {
      return `节能待机（原选：${labelFor(selectedModeId)}）`;
    }
    return `${labelFor(status.power_mode)}模式`;
  }, [status.power_mode, selectedModeId, isEcoStandby, hasCustomMode]);

  const activeStyle = {
    background: 'var(--theme-pwr-dim)',
    borderColor: 'var(--theme-pwr-border)',
    color: 'var(--theme-pwr)',
    boxShadow: '0 0 12px var(--theme-pwr-glow)',
  };

  return (
    <div className="m-card">
      <div className="m-card-header">
        <div className="m-header-left">
          <Zap size={13} style={{ color: isEcoStandby ? 'var(--accent-cool)' : 'var(--theme-pwr)' }} />
          <span>性能模式:</span>
          <span style={{ color: isEcoStandby ? 'var(--accent-cool)' : 'var(--theme-pwr)', fontWeight: 700 }}>{modeDesc}</span>
        </div>
        <div className="m-header-right" style={{ color: 'var(--theme-pwr)' }}>
          CPU: {status.cpu_temp > 0 ? `${status.cpu_temp}°C` : '--'} · Fan: {status.cpu_fan_rpm > 0 ? `${status.cpu_fan_rpm} RPM` : '静音'}
        </div>
      </div>

      <div className={hasCustomMode ? "m-grid-4" : "m-grid-3"}>
        <button
          className={`m-btn-action ${isEcoStandby && selectedModeId === 1 ? 'suspended' : ''}`}
          style={activeMode === 1 ? activeStyle : {}}
          title={isEcoStandby ? '退出节能待机并切换到办公模式' : '办公模式'}
          onClick={() => checkOemGuard(() => onSetPowerMode(1))}
        >
          <Shield size={14} />
          <span style={{ fontSize: '10.5px', fontWeight: 600 }}>办公</span>
        </button>

        <button
          className={`m-btn-action ${isEcoStandby && selectedModeId === 2 ? 'suspended' : ''}`}
          style={activeMode === 2 ? activeStyle : {}}
          title={isEcoStandby ? '退出节能待机并切换到均衡模式' : '均衡模式'}
          onClick={() => checkOemGuard(() => onSetPowerMode(2))}
        >
          <Zap size={14} />
          <span style={{ fontSize: '10.5px', fontWeight: 600 }}>均衡</span>
        </button>

        {(() => {
          const isRestricted = !isThinLight && status.is_dc_online === false && !status.unlock_battery_power_limit;
          return (
            <>
              <button
                className={`m-btn-action ${isEcoStandby && selectedModeId === 3 ? 'suspended' : ''}`}
                disabled={isRestricted}
                style={{
                  ...(activeMode === 3 ? activeStyle : {}),
                  ...(isRestricted
                    ? {
                      opacity: 0.45,
                      cursor: 'not-allowed',
                      filter: 'grayscale(0.6)',
                    }
                    : {}),
                }}
                title={isRestricted ? '电池供电或受限供电下不可用，需接入原装电源适配器' : isEcoStandby ? '退出节能待机并切换到狂暴模式' : '狂暴模式'}
                onClick={() => {
                  if (isRestricted) return;
                  checkOemGuard(() => onSetPowerMode(3));
                }}
              >
                <Flame size={14} />
                <span style={{ fontSize: '10.5px', fontWeight: 600 }}>
                  {isRestricted ? '狂暴 (需圆口DC)' : '狂暴'}
                </span>
              </button>

              {hasCustomMode && (
                <button
                  className={`m-btn-action ${isEcoStandby && selectedModeId === 4 ? 'suspended' : ''}`}
                  disabled={isRestricted}
                  style={{
                    ...(activeMode === 4 ? activeStyle : {}),
                    ...(isRestricted
                      ? {
                        opacity: 0.45,
                        cursor: 'not-allowed',
                        filter: 'grayscale(0.6)',
                      }
                      : {}),
                  }}
                  title={
                    isRestricted
                      ? '电池供电或受限供电下不可用，需接入原装电源适配器'
                      : activeMode === 4
                      ? '已激活自定义模式，再次点击打开调校大面板'
                      : isEcoStandby
                      ? '退出节能待机并恢复自定义模式'
                      : '切换为自定义模式'
                  }
                  onClick={() => {
                    if (isRestricted) return;
                    checkOemGuard(() => {
                      if (activeMode === 4) {
                        onExpandDashboard('custom_tuning');
                      } else {
                        onSetPowerMode(4);
                      }
                    });
                  }}
                >
                  <Sliders size={14} />
                  <span style={{ fontSize: '10.5px', fontWeight: 600 }}>
                    {isRestricted ? '自定义 (需圆口DC)' : '自定义'}
                  </span>
                </button>
              )}
            </>
          );
        })()}
      </div>
    </div>
  );
};
