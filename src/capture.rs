//! Screen capture through DXGI Desktop Duplication.
//!
//! The capturer keeps one duplication per monitor alive between captures. DXGI only
//! hands out a new frame when the screen changed since the last one we acquired, so
//! the composite buffer is updated in place and stays valid when nothing changed.

use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_ROTATE90,
    DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutput5,
    IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::UI::WindowsAndMessaging::{SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE};
use windows::core::{Interface, Result};

/// A rectangle in virtual-desktop pixels (physical, not DPI scaled).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct PixelRect {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

impl PixelRect {
    pub fn from_edges(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left: left.min(right),
            top: top.min(bottom),
            width: (right - left).abs(),
            height: (bottom - top).abs(),
        }
    }

    pub fn right(&self) -> i32 {
        self.left + self.width
    }

    pub fn bottom(&self) -> i32 {
        self.top + self.height
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right() && y >= self.top && y < self.bottom()
    }

    pub fn intersect(&self, other: &PixelRect) -> Option<PixelRect> {
        let left = self.left.max(other.left);
        let top = self.top.max(other.top);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        if right <= left || bottom <= top {
            return None;
        }
        Some(PixelRect::from_edges(left, top, right, bottom))
    }

    pub fn is_empty(&self) -> bool {
        self.width <= 0 || self.height <= 0
    }
}

/// The whole virtual desktop as one BGRA image, plus where each monitor sits in it.
pub struct Screenshot {
    pub bounds: PixelRect,
    pub monitors: Vec<PixelRect>,
    /// BGRA rows, `bounds.width * 4` bytes each, alpha forced to 255.
    pub pixels: Vec<u8>,
}

impl Screenshot {
    pub fn stride(&self) -> usize {
        self.bounds.width as usize * 4
    }

    pub fn monitor_at(&self, x: i32, y: i32) -> Option<PixelRect> {
        self.monitors.iter().copied().find(|monitor| monitor.contains(x, y))
    }

    pub fn pixel_at(&self, x: i32, y: i32) -> Option<[u8; 3]> {
        if !self.bounds.contains(x, y) {
            return None;
        }
        let column = (x - self.bounds.left) as usize;
        let row = (y - self.bounds.top) as usize;
        let offset = row * self.stride() + column * 4;
        let blue = self.pixels[offset];
        let green = self.pixels[offset + 1];
        let red = self.pixels[offset + 2];
        Some([red, green, blue])
    }
}

struct MonitorDuplication {
    context: ID3D11DeviceContext,
    device: ID3D11Device,
    duplication: IDXGIOutputDuplication,
    /// The latest desktop image, kept in video memory between snips.
    latest_frame: Option<ID3D11Texture2D>,
    /// Reused across recording frames, sized only to the recorded portion of this monitor.
    staging: Option<ID3D11Texture2D>,
    desktop_rect: PixelRect,
    rotation: DXGI_MODE_ROTATION,
    device_name: [u16; 32],
}

pub struct Capturer {
    monitors: Vec<MonitorDuplication>,
    screenshot: Screenshot,
}

impl Capturer {
    pub fn new() -> Result<Self> {
        let monitors = open_all_monitors()?;
        let bounds = union_of(monitors.iter().map(|monitor| monitor.desktop_rect));
        let monitor_rects = monitors.iter().map(|monitor| monitor.desktop_rect).collect();
        let screenshot = Screenshot {
            bounds,
            monitors: monitor_rects,
            pixels: Vec::new(),
        };
        let mut capturer = Self { monitors, screenshot };
        // Take the first frames now: DXGI hands out a frame only when the screen changes,
        // so a frame not taken here might never come while the screen sits still.
        capturer.update_frames()?;
        Ok(capturer)
    }

    /// Brings the screenshot up to date and returns it. When that fails (ACCESS_LOST after a
    /// resolution change, secure desktop or driver reset, or another one-frame error), the
    /// duplications are rebuilt.
    pub fn capture(&mut self) -> Result<&Screenshot> {
        if let Err(first_error) = self.update_frames().and_then(|()| self.read_back()) {
            crate::log::write(&format!("capture failed once, rebuilding: {}", first_error.message()));
            self.rebuild()?;
        }
        Ok(&self.screenshot)
    }

    /// Captures only `area` straight into `destination` (`area.width * area.height * 4` BGRA bytes),
    /// touching only monitors that overlap `area` and reusing a staging texture sized to that overlap.
    /// Returns `Ok(false)` when `area` is no longer inside the desktop bounds.
    pub fn capture_area(&mut self, area: PixelRect, destination: &mut [u8]) -> Result<bool> {
        if !rect_inside(area, self.screenshot.bounds) {
            return Ok(false);
        }
        if let Err(first_error) = self.capture_area_once(area, destination) {
            crate::log::write(&format!("capture failed once, rebuilding: {}", first_error.message()));
            self.rebuild_duplications()?;
            if !rect_inside(area, self.screenshot.bounds) {
                return Ok(false);
            }
            self.capture_area_once(area, destination)?;
        }
        Ok(true)
    }

    fn capture_area_once(&mut self, area: PixelRect, destination: &mut [u8]) -> Result<()> {
        for monitor in &mut self.monitors {
            let Some(overlap) = monitor.desktop_rect.intersect(&area) else {
                continue;
            };
            monitor.update_frame()?;
            monitor.read_back_area(overlap, area, destination)?;
        }
        Ok(())
    }

    /// The old duplications are released first: a process may hold only one per output, and
    /// DuplicateOutput answers a second one with E_INVALIDARG. Right after a display or
    /// desktop switch the new ones can fail for a moment, so a few tries are spaced out.
    fn rebuild(&mut self) -> Result<()> {
        self.rebuild_duplications()?;
        self.read_back()
    }

    fn rebuild_duplications(&mut self) -> Result<()> {
        const ATTEMPTS: u32 = 3;
        const PAUSE_BETWEEN_ATTEMPTS: std::time::Duration = std::time::Duration::from_millis(150);
        self.monitors.clear();
        let mut attempt = 1;
        loop {
            match Capturer::new() {
                Ok(capturer) => {
                    *self = capturer;
                    return Ok(());
                }
                Err(error) if attempt < ATTEMPTS => {
                    crate::log::write(&format!("rebuild {attempt} of {ATTEMPTS} failed: {}", error.message()));
                    std::thread::sleep(PAUSE_BETWEEN_ATTEMPTS);
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    pub fn screenshot(&self) -> &Screenshot {
        &self.screenshot
    }

    /// Frees the CPU copy and any recording staging textures between snips; the frames stay in video memory.
    pub fn release_cpu_memory(&mut self) {
        self.screenshot.pixels = Vec::new();
        for monitor in &mut self.monitors {
            monitor.staging = None;
        }
    }

    fn update_frames(&mut self) -> Result<()> {
        for monitor in &mut self.monitors {
            monitor.update_frame()?;
        }
        Ok(())
    }

    fn read_back(&mut self) -> Result<()> {
        let bounds = self.screenshot.bounds;
        let byte_count = bounds.width as usize * bounds.height as usize * 4;
        if self.screenshot.pixels.len() != byte_count {
            self.screenshot.pixels = vec![0; byte_count];
        }
        for monitor in &self.monitors {
            monitor.read_back(&mut self.screenshot)?;
        }
        Ok(())
    }
}

impl MonitorDuplication {
    fn update_frame(&mut self) -> Result<()> {
        // Before the first desktop image arrives, keep asking: the first frames can carry
        // only a pointer move, whose texture is not the desktop (it reads back black).
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        loop {
            let waiting_for_first = self.latest_frame.is_none();
            let timeout_ms = if waiting_for_first { 200 } else { 0 };
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            let acquired =
                unsafe { self.duplication.AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource) };
            if let Err(error) = acquired {
                // No new frame means the one we hold is still what is on screen.
                if error.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    if !waiting_for_first {
                        return Ok(());
                    }
                    if std::time::Instant::now() < deadline {
                        continue;
                    }
                }
                return Err(error);
            }
            let has_desktop_image = frame_info.LastPresentTime != 0;
            let copy_result = if has_desktop_image { self.keep_frame(resource) } else { Ok(()) };
            unsafe { self.duplication.ReleaseFrame()? };
            copy_result?;
            if self.latest_frame.is_some() || std::time::Instant::now() >= deadline {
                return Ok(());
            }
        }
    }

    fn keep_frame(&mut self, resource: Option<IDXGIResource>) -> Result<()> {
        let Some(resource) = resource else {
            return Ok(());
        };
        let frame_texture: ID3D11Texture2D = resource.cast()?;
        let mut frame_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { frame_texture.GetDesc(&mut frame_desc) };
        let kept_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            ..frame_desc
        };
        let latest = self.texture_like(&self.latest_frame, &kept_desc)?;
        unsafe { self.context.CopyResource(&latest, &frame_texture) };
        self.latest_frame = Some(latest);
        Ok(())
    }

    fn read_back(&self, screenshot: &mut Screenshot) -> Result<()> {
        let Some(latest) = &self.latest_frame else {
            return Ok(());
        };
        let mut latest_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { latest.GetDesc(&mut latest_desc) };
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..latest_desc
        };
        // Created per snip and dropped after it, so it holds no memory while idle.
        let staging = self.texture_like(&None, &staging_desc)?;
        unsafe { self.context.CopyResource(&staging, latest) };

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { self.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))? };
        let source = MappedFrame {
            data: mapped.pData as *const u8,
            row_pitch: mapped.RowPitch as usize,
            width: latest_desc.Width as usize,
            height: latest_desc.Height as usize,
        };
        let mut converted = Vec::new();
        let source = self.as_bgra(source, latest_desc.Format, &mut converted);
        write_into_screenshot(&source, self.desktop_rect, self.rotation, screenshot);
        unsafe { self.context.Unmap(&staging, 0) };
        Ok(())
    }

    fn read_back_area(&mut self, overlap: PixelRect, area: PixelRect, destination: &mut [u8]) -> Result<()> {
        let Some(latest) = &self.latest_frame else {
            return Ok(());
        };
        let mut latest_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { latest.GetDesc(&mut latest_desc) };
        let Some(src_box) = source_box(overlap, self.desktop_rect, self.rotation, latest_desc.Width, latest_desc.Height) else {
            return Ok(());
        };
        let box_width = src_box.right - src_box.left;
        let box_height = src_box.bottom - src_box.top;
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: box_width,
            Height: box_height,
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..latest_desc
        };
        let staging = self.texture_like(&self.staging, &staging_desc)?;
        self.staging = Some(staging.clone());
        unsafe {
            self.context.CopySubresourceRegion(&staging, 0, 0, 0, 0, latest, 0, Some(&src_box));
        }

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { self.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))? };
        let source = MappedFrame {
            data: mapped.pData as *const u8,
            row_pitch: mapped.RowPitch as usize,
            width: box_width as usize,
            height: box_height as usize,
        };
        let mut converted = Vec::new();
        let source = self.as_bgra(source, latest_desc.Format, &mut converted);
        write_subregion_into_area(&source, overlap, area, self.rotation, destination);
        unsafe { self.context.Unmap(&staging, 0) };
        Ok(())
    }

    /// The frame as 8-bit BGRA. An HDR frame is converted into `converted`, which must outlive
    /// the returned frame; any other frame is returned as it is.
    fn as_bgra(&self, source: MappedFrame, format: DXGI_FORMAT, converted: &mut Vec<u8>) -> MappedFrame {
        if format != DXGI_FORMAT_R16G16B16A16_FLOAT {
            return source;
        }
        // Asked every time: the brightness slider moves it without a new duplication.
        let white = crate::hdr::sdr_white(&self.device_name).unwrap_or(1.0);
        let byte_count = source.row_pitch * (source.height - 1) + source.width * crate::hdr::BYTES_PER_HDR_PIXEL;
        let hdr_bytes = unsafe { std::slice::from_raw_parts(source.data, byte_count) };
        *converted = crate::hdr::to_bgra(hdr_bytes, source.row_pitch, source.width, source.height, white);
        MappedFrame { data: converted.as_ptr(), row_pitch: source.width * 4, ..source }
    }

    /// Reuses `existing` when it already has the size and usage asked for.
    fn texture_like(&self, existing: &Option<ID3D11Texture2D>, desc: &D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D> {
        if let Some(existing) = existing {
            let mut existing_desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { existing.GetDesc(&mut existing_desc) };
            if existing_desc.Width == desc.Width && existing_desc.Height == desc.Height && existing_desc.Usage == desc.Usage {
                return Ok(existing.clone());
            }
        }
        let mut texture: Option<ID3D11Texture2D> = None;
        unsafe { self.device.CreateTexture2D(desc, None, Some(&mut texture))? };
        Ok(texture.expect("CreateTexture2D returned no texture"))
    }
}

struct MappedFrame {
    data: *const u8,
    row_pitch: usize,
    width: usize,
    height: usize,
}

fn rect_inside(area: PixelRect, bounds: PixelRect) -> bool {
    area.left >= bounds.left && area.top >= bounds.top && area.right() <= bounds.right() && area.bottom() <= bounds.bottom()
}

/// The region of a monitor's raw DXGI texture that corresponds to `overlap` in desktop pixels.
fn source_box(
    overlap: PixelRect,
    desktop_rect: PixelRect,
    rotation: DXGI_MODE_ROTATION,
    texture_width: u32,
    texture_height: u32,
) -> Option<D3D11_BOX> {
    let x0 = (overlap.left - desktop_rect.left).max(0) as u32;
    let y0 = (overlap.top - desktop_rect.top).max(0) as u32;
    let w = overlap.width.max(0) as u32;
    let h = overlap.height.max(0) as u32;
    let (left, top, right, bottom) = if rotation == DXGI_MODE_ROTATION_ROTATE90 {
        (y0, texture_height.saturating_sub(x0 + w), y0 + h, texture_height.saturating_sub(x0))
    } else if rotation == DXGI_MODE_ROTATION_ROTATE180 {
        (
            texture_width.saturating_sub(x0 + w),
            texture_height.saturating_sub(y0 + h),
            texture_width.saturating_sub(x0),
            texture_height.saturating_sub(y0),
        )
    } else if rotation == DXGI_MODE_ROTATION_ROTATE270 {
        (texture_width.saturating_sub(y0 + h), x0, texture_width.saturating_sub(y0), x0 + w)
    } else {
        (x0, y0, x0 + w, y0 + h)
    };
    let right = right.min(texture_width);
    let bottom = bottom.min(texture_height);
    if right <= left || bottom <= top {
        return None;
    }
    Some(D3D11_BOX { left, top, front: 0, right, bottom, back: 1 })
}

/// Copies a staged subregion of one monitor into its place in `area`'s BGRA buffer.
fn write_subregion_into_area(
    source: &MappedFrame,
    overlap: PixelRect,
    area: PixelRect,
    rotation: DXGI_MODE_ROTATION,
    destination: &mut [u8],
) {
    let stride = area.width as usize * 4;
    let origin_x = (overlap.left - area.left) as usize;
    let origin_y = (overlap.top - area.top) as usize;
    let out_width = overlap.width as usize;
    let out_height = overlap.height as usize;

    for out_y in 0..out_height {
        let row_start = (origin_y + out_y) * stride + origin_x * 4;
        let out_row = &mut destination[row_start..row_start + out_width * 4];
        if rotation == DXGI_MODE_ROTATION_ROTATE90
            || rotation == DXGI_MODE_ROTATION_ROTATE180
            || rotation == DXGI_MODE_ROTATION_ROTATE270
        {
            for out_x in 0..out_width {
                let (source_x, source_y) = rotated_source(out_x, out_y, source, rotation);
                let source_pixel = unsafe {
                    std::slice::from_raw_parts(source.data.add(source_y * source.row_pitch + source_x * 4), 4)
                };
                out_row[out_x * 4..out_x * 4 + 4].copy_from_slice(source_pixel);
            }
        } else {
            let copy_width = out_width.min(source.width) * 4;
            let source_row =
                unsafe { std::slice::from_raw_parts(source.data.add(out_y * source.row_pitch), copy_width) };
            out_row[..copy_width].copy_from_slice(source_row);
        }
        force_opaque(out_row);
    }
}

/// Copies one monitor's frame into its place in the composite, undoing display rotation.
fn write_into_screenshot(
    source: &MappedFrame,
    desktop_rect: PixelRect,
    rotation: DXGI_MODE_ROTATION,
    screenshot: &mut Screenshot,
) {
    let stride = screenshot.stride();
    let origin_x = (desktop_rect.left - screenshot.bounds.left) as usize;
    let origin_y = (desktop_rect.top - screenshot.bounds.top) as usize;
    let out_width = desktop_rect.width as usize;
    let out_height = desktop_rect.height as usize;

    for out_y in 0..out_height {
        let row_start = (origin_y + out_y) * stride + origin_x * 4;
        let out_row = &mut screenshot.pixels[row_start..row_start + out_width * 4];
        if rotation == DXGI_MODE_ROTATION_ROTATE90
            || rotation == DXGI_MODE_ROTATION_ROTATE180
            || rotation == DXGI_MODE_ROTATION_ROTATE270
        {
            for out_x in 0..out_width {
                let (source_x, source_y) = rotated_source(out_x, out_y, source, rotation);
                let source_pixel = unsafe {
                    std::slice::from_raw_parts(source.data.add(source_y * source.row_pitch + source_x * 4), 4)
                };
                out_row[out_x * 4..out_x * 4 + 4].copy_from_slice(source_pixel);
            }
        } else {
            let copy_width = out_width.min(source.width) * 4;
            let source_row =
                unsafe { std::slice::from_raw_parts(source.data.add(out_y * source.row_pitch), copy_width) };
            out_row[..copy_width].copy_from_slice(source_row);
        }
        force_opaque(out_row);
    }
}

fn rotated_source(out_x: usize, out_y: usize, source: &MappedFrame, rotation: DXGI_MODE_ROTATION) -> (usize, usize) {
    if rotation == DXGI_MODE_ROTATION_ROTATE90 {
        (out_y, source.height - 1 - out_x)
    } else if rotation == DXGI_MODE_ROTATION_ROTATE180 {
        (source.width - 1 - out_x, source.height - 1 - out_y)
    } else {
        (source.width - 1 - out_y, out_x)
    }
}

fn force_opaque(row: &mut [u8]) {
    for pixel in row.chunks_exact_mut(4) {
        pixel[3] = 255;
    }
}

fn open_all_monitors() -> Result<Vec<MonitorDuplication>> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut monitors = Vec::new();
    let mut adapter_index = 0;
    loop {
        let adapter: IDXGIAdapter1 = match unsafe { factory.EnumAdapters1(adapter_index) } {
            Ok(adapter) => adapter,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(error) => return Err(error),
        };
        adapter_index += 1;
        open_adapter_monitors(&adapter, &mut monitors)?;
    }
    if monitors.is_empty() {
        return Err(windows::core::Error::new(DXGI_ERROR_NOT_FOUND, "no monitor to capture"));
    }
    Ok(monitors)
}

fn open_adapter_monitors(adapter: &IDXGIAdapter1, monitors: &mut Vec<MonitorDuplication>) -> Result<()> {
    let mut device_and_context: Option<(ID3D11Device, ID3D11DeviceContext)> = None;
    let mut output_index = 0;
    loop {
        let output = match unsafe { adapter.EnumOutputs(output_index) } {
            Ok(output) => output,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(error) => return Err(error),
        };
        output_index += 1;
        let output_desc = unsafe { output.GetDesc()? };
        if !output_desc.AttachedToDesktop.as_bool() {
            continue;
        }
        if device_and_context.is_none() {
            device_and_context = Some(create_device(adapter)?);
        }
        let (device, context) = device_and_context.clone().expect("device was just created");
        let duplication = duplicate_output(&output, &device)?;
        let coordinates: RECT = output_desc.DesktopCoordinates;
        monitors.push(MonitorDuplication {
            context,
            device,
            duplication,
            latest_frame: None,
            staging: None,
            desktop_rect: PixelRect::from_edges(coordinates.left, coordinates.top, coordinates.right, coordinates.bottom),
            rotation: output_desc.Rotation,
            device_name: output_desc.DeviceName,
        });
    }
    Ok(())
}

fn create_device(adapter: &IDXGIAdapter1) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?
    };
    Ok((device.expect("no D3D11 device"), context.expect("no D3D11 context")))
}

fn duplicate_output(output: &windows::Win32::Graphics::Dxgi::IDXGIOutput, device: &ID3D11Device) -> Result<IDXGIOutputDuplication> {
    // 8-bit frames of an HDR display come with everything above 80 nits clipped, so those are
    // taken as floats and converted in `hdr`.
    let format = if crate::hdr::is_hdr(output) { DXGI_FORMAT_R16G16B16A16_FLOAT } else { DXGI_FORMAT_B8G8R8A8_UNORM };
    if let Ok(output5) = output.cast::<IDXGIOutput5>() {
        if let Ok(duplication) = unsafe { output5.DuplicateOutput1(device, 0, &[format]) } {
            return Ok(duplication);
        }
    }
    let output1: IDXGIOutput1 = output.cast()?;
    unsafe { output1.DuplicateOutput(device) }
}

/// Keeps one of our own windows (the card, the recording bar) out of every screen capture,
/// ours included, so a snip taken while it is still on screen does not show it. Windows 10
/// before 2004 refuses this, and the window then shows up as before.
pub fn exclude_from_capture(hwnd: HWND) {
    unsafe {
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
    }
}

/// Asks the GPU scheduler to run this process's work ahead of normal apps. A snip is a few
/// milliseconds of GPU work, but behind a render that fills the card it waits its turn.
/// The function is in gdi32 without a header in the SDK, so it is looked up by name; when
/// it is missing or refused, the process stays at the normal class.
pub fn raise_gpu_priority() {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::Win32::System::Threading::GetCurrentProcess;
    use windows::core::{s, w};

    type SetSchedulingPriorityClass = unsafe extern "system" fn(HANDLE, i32) -> i32;
    // D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH. Realtime, one above, needs a privilege.
    const HIGH_PRIORITY_CLASS: i32 = 4;

    let Ok(gdi32) = (unsafe { LoadLibraryW(w!("gdi32.dll")) }) else {
        return;
    };
    let Some(address) = (unsafe { GetProcAddress(gdi32, s!("D3DKMTSetProcessSchedulingPriorityClass")) }) else {
        return;
    };
    let set_priority_class: SetSchedulingPriorityClass = unsafe { std::mem::transmute(address) };
    let status = unsafe { set_priority_class(GetCurrentProcess(), HIGH_PRIORITY_CLASS) };
    if status != 0 {
        crate::log::write(&format!("GPU priority stays normal: status {status:#x}"));
    }
}

fn union_of(rects: impl Iterator<Item = PixelRect>) -> PixelRect {
    let mut left = i32::MAX;
    let mut top = i32::MAX;
    let mut right = i32::MIN;
    let mut bottom = i32::MIN;
    for rect in rects {
        left = left.min(rect.left);
        top = top.min(rect.top);
        right = right.max(rect.right());
        bottom = bottom.max(rect.bottom());
    }
    PixelRect::from_edges(left, top, right, bottom)
}

/// A process may duplicate each output once, so tests that capture the real screen take
/// this first instead of running side by side.
#[cfg(test)]
pub static REAL_SCREEN_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_MODE_ROTATION_IDENTITY;

    #[test]
    fn subregion_readback_matches_full_readback_for_every_rotation() {
        let rotations = [
            (DXGI_MODE_ROTATION_IDENTITY, 12u32, 8u32, 12i32, 8i32),
            (DXGI_MODE_ROTATION_ROTATE90, 8u32, 12u32, 12i32, 8i32),
            (DXGI_MODE_ROTATION_ROTATE180, 12u32, 8u32, 12i32, 8i32),
            (DXGI_MODE_ROTATION_ROTATE270, 8u32, 12u32, 12i32, 8i32),
        ];
        for (rotation, tex_w, tex_h, desk_w, desk_h) in rotations {
            let mut raw = vec![0u8; (tex_w * tex_h * 4) as usize];
            for y in 0..tex_h {
                for x in 0..tex_w {
                    let offset = ((y * tex_w + x) * 4) as usize;
                    raw[offset] = (x * 17 + y) as u8;
                    raw[offset + 1] = (y * 23 + x) as u8;
                    raw[offset + 2] = (x + y * 7) as u8;
                    raw[offset + 3] = 42;
                }
            }
            let desktop = PixelRect { left: 10, top: 20, width: desk_w, height: desk_h };
            let mut full = Screenshot {
                bounds: desktop,
                monitors: vec![desktop],
                pixels: vec![0; (desk_w * desk_h * 4) as usize],
            };
            let full_source = MappedFrame {
                data: raw.as_ptr(),
                row_pitch: (tex_w * 4) as usize,
                width: tex_w as usize,
                height: tex_h as usize,
            };
            write_into_screenshot(&full_source, desktop, rotation, &mut full);

            let area = PixelRect { left: 13, top: 22, width: 6, height: 4 };
            let overlap = desktop.intersect(&area).unwrap();
            let src_box = source_box(overlap, desktop, rotation, tex_w, tex_h).unwrap();
            let box_w = (src_box.right - src_box.left) as usize;
            let box_h = (src_box.bottom - src_box.top) as usize;
            let mut staged = vec![0u8; box_w * box_h * 4];
            for row in 0..box_h {
                let src_start = ((src_box.top as usize + row) * tex_w as usize + src_box.left as usize) * 4;
                staged[row * box_w * 4..(row + 1) * box_w * 4].copy_from_slice(&raw[src_start..src_start + box_w * 4]);
            }
            let mut sub_out = vec![0u8; (area.width * area.height * 4) as usize];
            let sub_source = MappedFrame {
                data: staged.as_ptr(),
                row_pitch: box_w * 4,
                width: box_w,
                height: box_h,
            };
            write_subregion_into_area(&sub_source, overlap, area, rotation, &mut sub_out);

            let cropped = crate::output::crop(&full, area).unwrap();
            assert_eq!(sub_out, cropped.bgra, "mismatch for rotation {:?}", rotation);
        }
    }

    /// Needs a desktop: `cargo test -- --ignored`. A second duplication of a held output is
    /// refused, which is why a rebuild must let go of the old ones first.
    #[test]
    #[ignore]
    fn a_rebuild_releases_the_old_duplications_first() {
        let _one_at_a_time = REAL_SCREEN_TEST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut capturer = Capturer::new().unwrap();
        let refused = Capturer::new().err().expect("a second duplication of the same output was allowed");
        assert_eq!(refused.code(), windows::Win32::Foundation::E_INVALIDARG);
        capturer.rebuild().unwrap();
        let screenshot = capturer.capture().unwrap();
        assert!(!screenshot.pixels.is_empty());
    }
}
