// RivaTuner Statistics Server (RTSS) in-game OSD feed.
// OpenRevo writes its own sensor text into an RTSS OSD slot (shared memory "RTSSSharedMemoryV2",
// protocol as in RTSS SDK RTSSSharedMemorySample::UpdateOSD); RTSS renders it and adds <FR>/<FT>.
// Nothing is injected into games by OpenRevo itself.

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use parking_lot::Mutex;
use std::time::Duration;

use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Memory::{
    MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS,
};

const OWNER: &str = "OpenRevo";
const RTSS_SIGNATURE: u32 = 0x5254_5353; // 'RTSS'

// RTSS_SHARED_MEMORY header offsets (v2.x)
const OFF_SIGNATURE: usize = 0;
const OFF_VERSION: usize = 4;
const OFF_APP_ENTRY_SIZE: usize = 8;
const OFF_APP_ARR_OFFSET: usize = 12;
const OFF_APP_ARR_SIZE: usize = 16;
const OFF_OSD_ENTRY_SIZE: usize = 20;
const OFF_OSD_ARR_OFFSET: usize = 24;
const OFF_OSD_ARR_SIZE: usize = 28;
const OFF_OSD_FRAME: usize = 32;
const OFF_BUSY: usize = 36; // v2.14+

// RTSS_SHARED_MEMORY_OSD_ENTRY offsets
const OSD_TEXT: usize = 0; // char[256]
const OSD_OWNER: usize = 256; // char[256]
const OSD_TEXT_EX: usize = 512; // char[4096], v2.7+

// RTSS_SHARED_MEMORY_APP_ENTRY offsets
const APP_PID: usize = 0;
const APP_FLAGS: usize = 4 + 260;
const APPFLAG_API_USAGE_MASK: u32 = 0x0000_FFFF;

static SLOT_HELD: AtomicBool = AtomicBool::new(false);

struct Mapping {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

impl Mapping {
    fn open() -> Option<Self> {
        unsafe {
            let handle = OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, w!("RTSSSharedMemoryV2")).ok()?;
            let view = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, 0);
            if view.Value.is_null() {
                let _ = CloseHandle(handle);
                return None;
            }
            let m = Mapping { handle, view };
            if m.u32_at(OFF_SIGNATURE) != RTSS_SIGNATURE || m.u32_at(OFF_VERSION) < 0x0002_0000 {
                return None;
            }
            Some(m)
        }
    }

    fn base(&self) -> *mut u8 {
        self.view.Value as *mut u8
    }

    fn u32_at(&self, off: usize) -> u32 {
        unsafe { (self.base().add(off) as *const u32).read_volatile() }
    }

    fn is_valid(&self) -> bool {
        self.u32_at(OFF_SIGNATURE) == RTSS_SIGNATURE && self.u32_at(OFF_VERSION) >= 0x0002_0000
    }

    fn version(&self) -> u32 {
        self.u32_at(OFF_VERSION)
    }

    fn osd_entry(&self, index: u32) -> *mut u8 {
        let off = self.u32_at(OFF_OSD_ARR_OFFSET) as usize + index as usize * self.u32_at(OFF_OSD_ENTRY_SIZE) as usize;
        unsafe { self.base().add(off) }
    }

    fn bump_frame(&self) {
        unsafe {
            let p = self.base().add(OFF_OSD_FRAME) as *mut u32;
            p.write_volatile(p.read_volatile().wrapping_add(1));
        }
    }

    /// True while RTSS has hooked at least one process that is rendering through a 3D API.
    fn any_3d_app(&self) -> bool {
        let size = self.u32_at(OFF_APP_ENTRY_SIZE) as usize;
        let arr = self.u32_at(OFF_APP_ARR_OFFSET) as usize;
        (0..self.u32_at(OFF_APP_ARR_SIZE) as usize).any(|i| {
            let e = arr + i * size;
            self.u32_at(e + APP_PID) != 0 && (self.u32_at(e + APP_FLAGS) & APPFLAG_API_USAGE_MASK) != 0
        })
    }

    /// Find our slot (pass 0) or claim the first free one (pass 1). Slot 0 belongs to Afterburner.
    fn our_slot(&self, claim: bool) -> Option<*mut u8> {
        let count = self.u32_at(OFF_OSD_ARR_SIZE);
        for pass in 0..(if claim { 2 } else { 1 }) {
            for i in 1..count {
                let e = self.osd_entry(i);
                let owner = unsafe { read_cstr(e.add(OSD_OWNER), 256) };
                if pass == 1 && owner.is_empty() {
                    unsafe { write_cstr(e.add(OSD_OWNER), 256, OWNER) };
                    return Some(e);
                }
                if owner == OWNER {
                    return Some(e);
                }
            }
        }
        None
    }

    fn update(&self, text: &str) -> bool {
        let Some(e) = self.our_slot(true) else { return false };
        unsafe {
            if self.version() >= 0x0002_0007 {
                if self.version() >= 0x0002_000E {
                    let busy = &*(self.base().add(OFF_BUSY) as *const AtomicI32);
                    if busy.fetch_or(1, Ordering::SeqCst) & 1 != 0 {
                        return true; // renderer holds the lock; try again next tick
                    }
                    write_cstr(e.add(OSD_TEXT_EX), 4096, text);
                    busy.store(0, Ordering::SeqCst);
                } else {
                    write_cstr(e.add(OSD_TEXT_EX), 4096, text);
                }
            } else {
                write_cstr(e.add(OSD_TEXT), 256, text);
            }
        }
        self.bump_frame();
        true
    }

    fn release(&self) {
        if let Some(e) = self.our_slot(false) {
            let size = self.u32_at(OFF_OSD_ENTRY_SIZE) as usize;
            unsafe { std::ptr::write_bytes(e, 0, size) };
            self.bump_frame();
        }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.handle);
        }
    }
}

unsafe fn read_cstr(p: *const u8, max: usize) -> String {
    let bytes = std::slice::from_raw_parts(p, max);
    let len = bytes.iter().position(|&b| b == 0).unwrap_or(max);
    String::from_utf8_lossy(&bytes[..len]).into_owned()
}

/// Copy ASCII text, always NUL-terminated within `max`.
unsafe fn write_cstr(p: *mut u8, max: usize, s: &str) {
    let src = s.as_bytes();
    let n = src.len().min(max - 1);
    std::ptr::copy_nonoverlapping(src.as_ptr(), p, n);
    *p.add(n) = 0;
}

fn mode_label(mode: u8, boost: bool) -> String {
    let m = if crate::system::eco_standby::is_active() {
        "ECO"
    } else {
        match mode {
            1 => "OFFICE",
            3 => "TURBO",
            4 => "CUSTOM",
            _ => "BALANCE",
        }
    };
    if boost { format!("{} +BOOST", m) } else { m.to_string() }
}

/// Only report a throttle reason once it has held for 3 consecutive samples (~3 s);
/// single-sample PWR flags at light load are driver power management, not a real limit.
fn sustained_throttle(label: &'static str) -> &'static str {
    static LAST: Mutex<(&'static str, u32)> = Mutex::new(("", 0));
    let mut l = LAST.lock();
    if label == l.0 {
        l.1 = l.1.saturating_add(1);
    } else {
        *l = (label, 1);
    }
    if l.1 >= 3 { label } else { "" }
}

/// (used GB, total GB) of physical RAM.
fn ram_gb() -> (f32, f32) {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut m = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    if unsafe { GlobalMemoryStatusEx(&mut m) }.is_ok() {
        let gb = 1024.0 * 1024.0 * 1024.0;
        ((m.ullTotalPhys - m.ullAvailPhys) as f32 / gb, m.ullTotalPhys as f32 / gb)
    } else {
        (0.0, 0.0)
    }
}

fn build_text(ec: &crate::driver::ec_bridge::SharedEcBridge, gpu: &crate::driver::gpu_bridge::SharedGpuBridge) -> String {
    let (mode, boost, cpu_rpm, gpu_rpm) = {
        let e = ec.lock();
        (e.get_power_mode(), e.is_fan_boost(), e.get_cpu_fan_rpm(), e.get_gpu_fan_rpm())
    };
    let cpu = crate::commands::system_cmd::get_cpu_monitor();
    let (g_temp, g_pow, g_clk, g_use, v_used, v_tot) = {
        let g = gpu.lock();
        (g.get_temp(0), g.get_power_w(0), g.get_core_freq(0), g.get_usage(0), g.get_vram_used_mb(0), g.get_vram_mb(0))
    };
    let nv = crate::driver::nvml::last_sample().unwrap_or_default();
    let (ram_used, _) = ram_gb();
    let (bat, _, _) = crate::commands::power_cmd::get_live_power_status();
    let on_ac = crate::commands::hardware_cmd::is_dc_round_plugged_in();

    // RTSS hypertext: <P=x,y> position, <Cn=RRGGBB> colour defs, <Sn=pct> size defs, <FR>/<FT> framerate/frametime.
    let mut t = String::with_capacity(1024);
    t.push_str("<P=0,0><C0=F59E0B><C1=8AB4F8><C2=76B900><C3=A3A3A3><C4=FFFFFF><C5=F87171><S0=60>");

    // 1. mode + framerate (avg / 1% low from the frametime pipe, RTSS tags as fallback)
    let (avg, low) = match crate::system::rtss_frametime::stats() {
        Some(f) => (format!("{:.0}", f.avg_fps), format!("{:.0}", f.low_1pct_fps)),
        None => ("<FRAVG>".to_string(), "<FR10L>".to_string()),
    };
    t.push_str(&format!(
        "<C0>{}<C>  <C4><FR><C><S0> FPS<S>  <C4><FT><C><S0> ms<S>  <C3>AVG<C> {}  <C3>1%<C> {}\n",
        mode_label(mode, boost),
        avg,
        low
    ));
    // 2. CPU + RAM in use
    t.push_str(&format!(
        "<C1>CPU<C>  {}<S0>C<S>  {:.0}<S0>W<S>  {}<S0>MHz<S>  {}<S0>%<S>  {:.1}<S0>G<S>\n",
        cpu.get_temp(),
        cpu.get_power_w(),
        cpu.get_current_mhz(),
        cpu.get_usage(),
        ram_used
    ));
    // 3. GPU (power / enforced limit, what is limiting it when sustained)
    let limit = if nv.power_limit_w > 0.0 { format!("/{:.0}", nv.power_limit_w) } else { String::new() };
    let why = sustained_throttle(crate::driver::nvml::throttle_label(nv.throttle_reasons));
    t.push_str(&format!(
        "<C2>GPU<C>  {}<S0>C<S>  {:.0}{}<S0>W<S>  {}<S0>MHz<S>  {}<S0>%<S>{}\n",
        g_temp,
        g_pow,
        limit,
        g_clk,
        g_use,
        if why.is_empty() { String::new() } else { format!("  <C5>{}<C>", why) }
    ));
    // 4. VRAM + fans (+ battery when unplugged)
    t.push_str(&format!(
        "<C3>VRAM<C> {:.1}/{:.0}<S0>G<S>  <C3>FAN<C> {}/{}<S0> rpm<S>",
        v_used as f32 / 1024.0,
        v_tot as f32 / 1024.0,
        cpu_rpm,
        gpu_rpm
    ));
    if !on_ac {
        t.push_str(&format!("  <C5>BAT {}%<C>", bat));
    }
    t
}

/// Background feeder: 1 Hz while RTSS runs and a 3D app is hooked, idle otherwise.
/// Keeps the RTSS shared-memory view mapped while valid instead of reopening/unmapping every second.
pub fn start(ec: crate::driver::ec_bridge::SharedEcBridge, gpu: crate::driver::gpu_bridge::SharedGpuBridge) {
    std::thread::Builder::new()
        .name("openrevo-rtss-osd".into())
        .spawn(move || {
            let mut logged_attach = false;
            let mut mapping: Option<Mapping> = None;
            loop {
                let enabled = crate::system::config::with_config(|c| c.rtss_osd_enabled);
                if !enabled {
                    if SLOT_HELD.swap(false, Ordering::SeqCst) {
                        if let Some(ref map) = mapping {
                            if map.is_valid() {
                                map.release();
                            }
                        }
                    }
                    mapping = None;
                    logged_attach = false;
                    std::thread::sleep(Duration::from_millis(3000));
                    continue;
                }

                // Drop stale view if RTSS exited and cleared the shared-memory signature.
                if mapping.as_ref().is_some_and(|m| !m.is_valid()) {
                    mapping = None;
                    SLOT_HELD.store(false, Ordering::SeqCst);
                    logged_attach = false;
                }

                if mapping.is_none() {
                    mapping = Mapping::open();
                }

                let Some(ref map) = mapping else {
                    SLOT_HELD.store(false, Ordering::SeqCst);
                    logged_attach = false;
                    std::thread::sleep(Duration::from_millis(5000));
                    continue;
                };

                if !map.any_3d_app() {
                    if SLOT_HELD.swap(false, Ordering::SeqCst) {
                        map.release();
                    }
                    std::thread::sleep(Duration::from_millis(2000));
                    continue;
                }

                crate::driver::gpu_bridge::GpuBridge::request_telemetry(3000);
                if map.update(&build_text(&ec, &gpu)) {
                    // Publish SLOT_HELD before waking cpu_monitor so it sees `is_feeding() == true`.
                    if !SLOT_HELD.swap(true, Ordering::SeqCst) {
                        crate::system::cpu_monitor::wake_cpu_monitor();
                    }
                    if !logged_attach {
                        crate::log_info!("RTSS_OSD", "Feeding OpenRevo sensors into RTSS OSD (shared memory v{:X})", map.version());
                        logged_attach = true;
                    }
                }
                std::thread::sleep(Duration::from_millis(1000));
            }
        })
        .ok();
}

/// True while the in-game OSD is being fed (RTSS running and a 3D app hooked).
pub fn is_feeding() -> bool {
    SLOT_HELD.load(Ordering::SeqCst)
}

/// Free our OSD slot (on exit or when the feature is turned off).
pub fn release_now() {
    if let Some(map) = Mapping::open() {
        map.release();
    }
    SLOT_HELD.store(false, Ordering::SeqCst);
}
